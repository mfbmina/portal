//! Pure-Rust gRPC-Web (`application/grpc-web*`) and gRPC-Web-Text (`application/grpc-web-text*`)
//! streaming frame and base64 codec.

use std::collections::VecDeque;
use std::fmt;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

use bytes::{BufMut, Bytes, BytesMut};
use http::{HeaderMap, HeaderName, HeaderValue};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt as _;

use crate::http_forwarder::{BodyError, ProxyBody};

/// Wire encoding variant for a gRPC-Web request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GrpcWebMode {
    /// Binary `application/grpc-web(+subformat)`.
    Binary,
    /// Base64-encoded `application/grpc-web-text(+subformat)`.
    Text,
}

/// Parsed `application/grpc-web*` media type specification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrpcWebSpec {
    pub mode: GrpcWebMode,
    pub subformat: Option<String>,
}

const PREFIX_TEXT_PLUS: &str = "application/grpc-web-text+";
const PREFIX_TEXT: &str = "application/grpc-web-text";
const PREFIX_BIN_PLUS: &str = "application/grpc-web+";
const PREFIX_BIN: &str = "application/grpc-web";

/// Parses an incoming `Content-Type` header into a [`GrpcWebSpec`] when it is `grpc-web` or `grpc-web-text`.
#[must_use]
pub fn parse_grpc_web_content_type(raw: &str) -> Option<GrpcWebSpec> {
    let media_type = raw.split(';').next()?.trim();
    if media_type.eq_ignore_ascii_case(PREFIX_TEXT) {
        return Some(GrpcWebSpec {
            mode: GrpcWebMode::Text,
            subformat: None,
        });
    }
    if let Some(prefix) = media_type.get(..PREFIX_TEXT_PLUS.len())
        && prefix.eq_ignore_ascii_case(PREFIX_TEXT_PLUS)
    {
        let sub = &media_type[PREFIX_TEXT_PLUS.len()..];
        if !sub.is_empty() {
            return Some(GrpcWebSpec {
                mode: GrpcWebMode::Text,
                subformat: Some(sub.to_ascii_lowercase()),
            });
        }
        return None;
    }
    if media_type.eq_ignore_ascii_case(PREFIX_BIN) {
        return Some(GrpcWebSpec {
            mode: GrpcWebMode::Binary,
            subformat: None,
        });
    }
    if let Some(prefix) = media_type.get(..PREFIX_BIN_PLUS.len())
        && prefix.eq_ignore_ascii_case(PREFIX_BIN_PLUS)
    {
        let sub = &media_type[PREFIX_BIN_PLUS.len()..];
        if !sub.is_empty() {
            return Some(GrpcWebSpec {
                mode: GrpcWebMode::Binary,
                subformat: Some(sub.to_ascii_lowercase()),
            });
        }
    }
    None
}

/// Returns the upstream `application/grpc(+subformat)` `Content-Type` for a [`GrpcWebSpec`].
#[must_use]
pub fn upstream_content_type(spec: &GrpcWebSpec) -> String {
    match &spec.subformat {
        Some(sub) => format!("application/grpc+{sub}"),
        None => "application/grpc".to_owned(),
    }
}

/// Returns the client-facing `application/grpc-web(-text)(+subformat)` `Content-Type`.
#[must_use]
pub fn response_content_type(spec: &GrpcWebSpec) -> String {
    let base = match spec.mode {
        GrpcWebMode::Binary => PREFIX_BIN,
        GrpcWebMode::Text => PREFIX_TEXT,
    };
    match &spec.subformat {
        Some(sub) => format!("{base}+{sub}"),
        None => base.to_owned(),
    }
}

/// Error returned when a `grpc-web-text` request body contains invalid base64.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidBase64Error;

impl fmt::Display for InvalidBase64Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("invalid base64 in grpc-web-text request body")
    }
}

impl std::error::Error for InvalidBase64Error {}

/// Returns `true` if `err` or any error in its `source()` chain is [`InvalidBase64Error`].
#[must_use]
pub fn is_invalid_base64_error(err: &(dyn std::error::Error + 'static)) -> bool {
    let mut cur: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(e) = cur {
        if e.is::<InvalidBase64Error>() {
            return true;
        }
        cur = e.source();
    }
    false
}

/// Streaming base64 decoder body for `application/grpc-web-text` requests.
pub struct Base64DecodeBody<B> {
    inner: Pin<Box<B>>,
    pending: [u8; 4],
    pending_len: usize,
    saw_padding: bool,
    inner_done: bool,
    invalid_flag: Option<Arc<AtomicBool>>,
}

impl<B> Base64DecodeBody<B> {
    /// Wraps an inbound base64-encoded request body.
    #[must_use]
    pub fn new(inner: B) -> Self {
        Self {
            inner: Box::pin(inner),
            pending: [0; 4],
            pending_len: 0,
            saw_padding: false,
            inner_done: false,
            invalid_flag: None,
        }
    }

    /// Attaches a shared flag set to `true` when malformed base64 is observed.
    ///
    /// Hyper's background HTTP/2 send task can wrap request-body errors in a way that
    /// obscures `InvalidBase64Error` in `error.source()`, so this flag guarantees
    /// deterministic `400 Bad Request` mapping.
    #[must_use]
    pub fn with_invalid_flag(mut self, flag: Arc<AtomicBool>) -> Self {
        self.invalid_flag = Some(flag);
        self
    }

    fn mark_invalid(&self) {
        if let Some(flag) = &self.invalid_flag {
            flag.store(true, Ordering::Release);
        }
    }

    fn decode_chunk(&mut self, input: &[u8]) -> Result<Bytes, InvalidBase64Error> {
        let mut out = BytesMut::with_capacity((input.len() + self.pending_len) * 3 / 4 + 3);
        for &b in input {
            if b.is_ascii_whitespace() {
                continue;
            }
            if self.saw_padding && b != b'=' {
                return Err(InvalidBase64Error);
            }
            if b == b'=' {
                self.saw_padding = true;
            }
            self.pending[self.pending_len] = b;
            self.pending_len += 1;
            if self.pending_len == 4 {
                decode_quantum(self.pending, &mut out)?;
                self.pending_len = 0;
            }
        }
        Ok(out.freeze())
    }

    fn finish(&mut self) -> Result<(), InvalidBase64Error> {
        if self.pending_len != 0 {
            return Err(InvalidBase64Error);
        }
        Ok(())
    }
}

impl<B> Body for Base64DecodeBody<B>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BodyError>,
{
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        loop {
            if self.inner_done {
                return Poll::Ready(None);
            }
            match self.inner.as_mut().poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => {
                    if let Ok(data) = frame.into_data() {
                        match self.decode_chunk(&data) {
                            Ok(decoded) if decoded.is_empty() => continue,
                            Ok(decoded) => return Poll::Ready(Some(Ok(Frame::data(decoded)))),
                            Err(err) => {
                                self.mark_invalid();
                                return Poll::Ready(Some(Err(Box::new(err))));
                            }
                        }
                    }
                    // Ignore non-data frames (trailers) on inbound request body.
                }
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err.into()))),
                Poll::Ready(None) => {
                    self.inner_done = true;
                    if let Err(err) = self.finish() {
                        self.mark_invalid();
                        return Poll::Ready(Some(Err(Box::new(err))));
                    }
                    return Poll::Ready(None);
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner_done
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

/// Streaming gRPC-Web response encoder: packs `Frame::Trailers` (or `Trailers-Only` headers)
/// into a `0x80` trailer frame, and optionally base64-encodes the output for `grpc-web-text`.
pub struct GrpcWebEncodeBody<B> {
    inner: Pin<Box<B>>,
    mode: GrpcWebMode,
    pending_trailers_only: Option<HeaderMap>,
    saw_trailers: bool,
    inner_done: bool,
    b64_rem: [u8; 3],
    b64_rem_len: usize,
    queue: VecDeque<Bytes>,
}

impl<B> GrpcWebEncodeBody<B> {
    /// Wraps an upstream gRPC response body for gRPC-Web translation.
    #[must_use]
    pub fn new(inner: B, mode: GrpcWebMode, trailers_only: Option<HeaderMap>) -> Self {
        Self {
            inner: Box::pin(inner),
            mode,
            pending_trailers_only: trailers_only,
            saw_trailers: false,
            inner_done: false,
            b64_rem: [0; 3],
            b64_rem_len: 0,
            queue: VecDeque::new(),
        }
    }

    fn push_output(&mut self, bytes: Bytes) {
        if bytes.is_empty() {
            return;
        }
        match self.mode {
            GrpcWebMode::Binary => self.queue.push_back(bytes),
            GrpcWebMode::Text => {
                let encoded = self.encode_b64_chunk(&bytes);
                if !encoded.is_empty() {
                    self.queue.push_back(encoded);
                }
            }
        }
    }

    fn encode_b64_chunk(&mut self, input: &[u8]) -> Bytes {
        let mut out = BytesMut::with_capacity(((self.b64_rem_len + input.len()) / 3 + 1) * 4);
        let mut idx = 0;
        if self.b64_rem_len > 0 {
            while self.b64_rem_len < 3 && idx < input.len() {
                self.b64_rem[self.b64_rem_len] = input[idx];
                self.b64_rem_len += 1;
                idx += 1;
            }
            if self.b64_rem_len == 3 {
                encode_triplet(self.b64_rem[0], self.b64_rem[1], self.b64_rem[2], &mut out);
                self.b64_rem_len = 0;
            }
        }
        while idx + 3 <= input.len() {
            encode_triplet(input[idx], input[idx + 1], input[idx + 2], &mut out);
            idx += 3;
        }
        while idx < input.len() {
            self.b64_rem[self.b64_rem_len] = input[idx];
            self.b64_rem_len += 1;
            idx += 1;
        }
        out.freeze()
    }

    fn flush_eof(&mut self) {
        if !self.saw_trailers
            && let Some(trailers) = self.pending_trailers_only.take()
        {
            self.push_output(encode_trailer_frame(&trailers));
        }
        if self.mode == GrpcWebMode::Text && self.b64_rem_len > 0 {
            let mut out = BytesMut::with_capacity(4);
            match self.b64_rem_len {
                1 => {
                    let b0 = self.b64_rem[0];
                    out.put_u8(B64_ALPHABET[(b0 >> 2) as usize]);
                    out.put_u8(B64_ALPHABET[((b0 & 0x03) << 4) as usize]);
                    out.put_slice(b"==");
                }
                2 => {
                    let (b0, b1) = (self.b64_rem[0], self.b64_rem[1]);
                    out.put_u8(B64_ALPHABET[(b0 >> 2) as usize]);
                    out.put_u8(B64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
                    out.put_u8(B64_ALPHABET[((b1 & 0x0f) << 2) as usize]);
                    out.put_u8(b'=');
                }
                _ => {}
            }
            self.b64_rem_len = 0;
            self.queue.push_back(out.freeze());
        }
    }
}

impl<B> Body for GrpcWebEncodeBody<B>
where
    B: Body<Data = Bytes>,
    B::Error: Into<BodyError>,
{
    type Data = Bytes;
    type Error = BodyError;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        loop {
            if let Some(chunk) = self.queue.pop_front() {
                return Poll::Ready(Some(Ok(Frame::data(chunk))));
            }
            if self.inner_done {
                return Poll::Ready(None);
            }
            match self.inner.as_mut().poll_frame(cx) {
                Poll::Ready(Some(Ok(frame))) => match frame.into_data() {
                    Ok(data) => self.push_output(data),
                    Err(frame) => {
                        if let Ok(trailers) = frame.into_trailers() {
                            self.saw_trailers = true;
                            self.push_output(encode_trailer_frame(&trailers));
                        }
                    }
                },
                Poll::Ready(Some(Err(err))) => return Poll::Ready(Some(Err(err.into()))),
                Poll::Ready(None) => {
                    self.inner_done = true;
                    self.flush_eof();
                }
                Poll::Pending => return Poll::Pending,
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.inner_done && self.queue.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        SizeHint::default()
    }
}

/// Encodes HTTP trailers into a gRPC-Web `0x80` length-prefixed trailer frame.
#[must_use]
pub fn encode_trailer_frame(trailers: &HeaderMap) -> Bytes {
    let mut payload = BytesMut::new();
    for (name, value) in trailers {
        if let Ok(val_str) = value.to_str() {
            payload.extend_from_slice(name.as_str().as_bytes());
            payload.extend_from_slice(b":");
            payload.extend_from_slice(val_str.as_bytes());
            payload.extend_from_slice(b"\r\n");
        }
    }
    let len = u32::try_from(payload.len()).unwrap_or(u32::MAX);
    let mut frame = BytesMut::with_capacity(5 + payload.len());
    frame.put_u8(0x80);
    frame.put_u32(len);
    frame.extend_from_slice(&payload);
    frame.freeze()
}

/// Rewrites outbound gRPC-Web headers (`content-type`, `te: trailers`, strip `content-length`)
/// and wraps `grpc-web-text` bodies in [`Base64DecodeBody`].
#[must_use]
pub fn prepare_grpc_web_request(
    spec: &GrpcWebSpec,
    headers: &mut HeaderMap,
    body: ProxyBody,
    invalid_b64: &Arc<AtomicBool>,
) -> ProxyBody {
    if let Ok(hv) = HeaderValue::from_str(&upstream_content_type(spec)) {
        headers.insert(http::header::CONTENT_TYPE, hv);
    }
    headers.insert(http::header::TE, HeaderValue::from_static("trailers"));
    headers.remove(http::header::CONTENT_LENGTH);
    match spec.mode {
        GrpcWebMode::Text => Base64DecodeBody::new(body)
            .with_invalid_flag(Arc::clone(invalid_b64))
            .boxed_unsync(),
        GrpcWebMode::Binary => body,
    }
}

/// Rewrites gRPC response headers back to `application/grpc-web*`, strips `content-length`,
/// extracts `Trailers-Only` `grpc-*` headers, and wraps the body in [`GrpcWebEncodeBody`].
pub fn wrap_grpc_web_response<B>(
    spec: &GrpcWebSpec,
    resp_headers: &mut Vec<(String, String)>,
    body: B,
) -> ProxyBody
where
    B: Body<Data = Bytes> + Send + 'static,
    B::Error: Into<BodyError>,
{
    let ct_val = response_content_type(spec);
    resp_headers.retain(|(name, _)| !name.eq_ignore_ascii_case("content-length"));
    if let Some((_, val)) = resp_headers
        .iter_mut()
        .find(|(name, _)| name.eq_ignore_ascii_case("content-type"))
    {
        *val = ct_val;
    } else {
        resp_headers.push(("content-type".to_owned(), ct_val));
    }
    let trailers_only = extract_trailers_only_headers(resp_headers);
    GrpcWebEncodeBody::new(body, spec.mode, trailers_only).boxed_unsync()
}

fn extract_trailers_only_headers(resp_headers: &mut Vec<(String, String)>) -> Option<HeaderMap> {
    let has_grpc_status = resp_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("grpc-status"));
    if !has_grpc_status {
        return None;
    }
    let mut trailers = HeaderMap::new();
    resp_headers.retain(|(name, val)| {
        let lower = name.to_ascii_lowercase();
        if lower == "grpc-status" || lower == "grpc-message" || lower == "grpc-status-details-bin" {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(lower.as_bytes()),
                HeaderValue::from_str(val),
            ) {
                trailers.append(hn, hv);
            }
            false
        } else {
            true
        }
    });
    (!trailers.is_empty()).then_some(trailers)
}

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

const fn decode_b64_char(b: u8) -> Result<u8, InvalidBase64Error> {
    match b {
        b'A'..=b'Z' => Ok(b - b'A'),
        b'a'..=b'z' => Ok(b - b'a' + 26),
        b'0'..=b'9' => Ok(b - b'0' + 52),
        b'+' => Ok(62),
        b'/' => Ok(63),
        _ => Err(InvalidBase64Error),
    }
}

fn decode_quantum(q: [u8; 4], out: &mut BytesMut) -> Result<(), InvalidBase64Error> {
    if q[0] == b'=' || q[1] == b'=' {
        return Err(InvalidBase64Error);
    }
    let a = decode_b64_char(q[0])?;
    let b = decode_b64_char(q[1])?;
    match (q[2], q[3]) {
        (b'=', b'=') => {
            out.put_u8((a << 2) | (b >> 4));
            Ok(())
        }
        (b'=', _) => Err(InvalidBase64Error),
        (c_byte, b'=') => {
            let c = decode_b64_char(c_byte)?;
            out.put_u8((a << 2) | (b >> 4));
            out.put_u8((b << 4) | (c >> 2));
            Ok(())
        }
        (c_byte, d_byte) => {
            let c = decode_b64_char(c_byte)?;
            let d = decode_b64_char(d_byte)?;
            out.put_u8((a << 2) | (b >> 4));
            out.put_u8((b << 4) | (c >> 2));
            out.put_u8((c << 6) | d);
            Ok(())
        }
    }
}

fn encode_triplet(b0: u8, b1: u8, b2: u8, out: &mut BytesMut) {
    out.put_u8(B64_ALPHABET[(b0 >> 2) as usize]);
    out.put_u8(B64_ALPHABET[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize]);
    out.put_u8(B64_ALPHABET[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize]);
    out.put_u8(B64_ALPHABET[(b2 & 0x3f) as usize]);
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use http::HeaderValue;
    use http_body_util::BodyExt;

    use super::*;

    struct ChunkBody(VecDeque<Result<Frame<Bytes>, Infallible>>);

    impl Body for ChunkBody {
        type Data = Bytes;
        type Error = Infallible;

        fn poll_frame(
            mut self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
        ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
            Poll::Ready(self.0.pop_front())
        }
    }

    #[test]
    fn parses_grpc_web_content_types_and_computes_rewrites() {
        let bin = parse_grpc_web_content_type("application/grpc-web").unwrap();
        assert_eq!(bin.mode, GrpcWebMode::Binary);
        assert_eq!(upstream_content_type(&bin), "application/grpc");
        assert_eq!(response_content_type(&bin), "application/grpc-web");

        let bin_proto =
            parse_grpc_web_content_type("application/grpc-web+proto; charset=utf-8").unwrap();
        assert_eq!(upstream_content_type(&bin_proto), "application/grpc+proto");
        assert_eq!(
            response_content_type(&bin_proto),
            "application/grpc-web+proto"
        );

        let text = parse_grpc_web_content_type("application/grpc-web-text+proto").unwrap();
        assert_eq!(text.mode, GrpcWebMode::Text);
        assert_eq!(upstream_content_type(&text), "application/grpc+proto");
        assert_eq!(
            response_content_type(&text),
            "application/grpc-web-text+proto"
        );

        assert!(parse_grpc_web_content_type("application/grpc").is_none());
        assert!(parse_grpc_web_content_type("application/grpc-web+").is_none());
    }

    #[tokio::test]
    async fn streams_base64_decode_across_arbitrary_chunks_and_rejects_malformed() {
        // "hello" -> "aGVsbG8=" split across 2-byte and 3-byte chunks.
        let body = ChunkBody(VecDeque::from([
            Ok(Frame::data(Bytes::from_static(b"aG"))),
            Ok(Frame::data(Bytes::from_static(b"Vsb"))),
            Ok(Frame::data(Bytes::from_static(b"G8="))),
        ]));
        let decoded = Base64DecodeBody::new(body)
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(&decoded[..], b"hello");

        for bad in [&b"aGVsb"[..], b"aG=s", b"!!!!", b"aGVs===="] {
            let err_body = ChunkBody(VecDeque::from([Ok(Frame::data(Bytes::copy_from_slice(
                bad,
            )))]));
            let err = Base64DecodeBody::new(err_body).collect().await.unwrap_err();
            assert!(
                is_invalid_base64_error(&*err),
                "expected InvalidBase64Error for {bad:?}"
            );
        }
    }

    #[tokio::test]
    async fn encodes_trailers_and_trailers_only_into_0x80_frames_for_binary_and_text() {
        let mut trailers = HeaderMap::new();
        trailers.insert("grpc-status", HeaderValue::from_static("0"));
        trailers.insert("grpc-message", HeaderValue::from_static("ok"));

        // Binary mode with Frame::Trailers
        let bin_in = ChunkBody(VecDeque::from([
            Ok(Frame::data(Bytes::from_static(b"\x00\x00\x00\x00\x02hi"))),
            Ok(Frame::trailers(trailers.clone())),
        ]));
        let bin_out = GrpcWebEncodeBody::new(bin_in, GrpcWebMode::Binary, None)
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(bin_out[0], 0x00);
        assert_eq!(bin_out[7], 0x80);
        let trailer_text = std::str::from_utf8(&bin_out[12..]).unwrap();
        assert!(trailer_text.contains("grpc-status:0\r\n"));
        assert!(trailer_text.contains("grpc-message:ok\r\n"));

        // Text mode with Trailers-Only
        let text_in = ChunkBody(VecDeque::new());
        let text_out = GrpcWebEncodeBody::new(text_in, GrpcWebMode::Text, Some(trailers))
            .collect()
            .await
            .unwrap()
            .to_bytes();
        let decoded = Base64DecodeBody::new(ChunkBody(VecDeque::from([Ok(Frame::data(text_out))])))
            .collect()
            .await
            .unwrap()
            .to_bytes();
        assert_eq!(decoded[0], 0x80);
        assert!(
            std::str::from_utf8(&decoded[5..])
                .unwrap()
                .contains("grpc-status:0\r\n")
        );
    }
}
