//! Shared HTTP listener binding.

use std::net::SocketAddr;

use axum::serve::Listener;
use tokio::net::{TcpListener, TcpStream};

use crate::config::HttpConfig;

/// Binds a TCP listener for `config.host:config.port`.
///
/// # Errors
///
/// Returns [`std::io::Error`] if the address cannot be bound.
pub async fn bind(config: &HttpConfig) -> Result<TcpListener, std::io::Error> {
    let addr = format!("{}:{}", config.host, config.port);
    TcpListener::bind(&addr).await
}

/// [`TcpListener`] wrapper that enables `TCP_NODELAY` on every accepted socket.
#[derive(Debug)]
pub struct NoDelayListener(TcpListener);

impl NoDelayListener {
    /// Wraps a bound [`TcpListener`].
    #[must_use]
    pub const fn new(listener: TcpListener) -> Self {
        Self(listener)
    }
}

impl Listener for NoDelayListener {
    type Io = TcpStream;
    type Addr = SocketAddr;

    async fn accept(&mut self) -> (Self::Io, Self::Addr) {
        let (stream, addr) = Listener::accept(&mut self.0).await;
        let _ = stream.set_nodelay(true);
        (stream, addr)
    }

    fn local_addr(&self) -> tokio::io::Result<Self::Addr> {
        self.0.local_addr()
    }
}

/// Remote peer socket address extracted from [`NoDelayListener`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerAddr(pub SocketAddr);

impl axum::extract::connect_info::Connected<axum::serve::IncomingStream<'_, NoDelayListener>>
    for PeerAddr
{
    fn connect_info(stream: axum::serve::IncomingStream<'_, NoDelayListener>) -> Self {
        Self(*stream.remote_addr())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn bind_accepts_ephemeral_localhost_port() {
        let listener = bind(&HttpConfig {
            host: "127.0.0.1".into(),
            port: 0,
        })
        .await
        .unwrap();
        assert_ne!(listener.local_addr().unwrap().port(), 0);
    }

    #[tokio::test]
    async fn no_delay_listener_enables_tcp_nodelay_on_accepted_streams() {
        use axum::serve::Listener as _;

        let inner = bind(&HttpConfig {
            host: "127.0.0.1".into(),
            port: 0,
        })
        .await
        .unwrap();
        let addr = inner.local_addr().unwrap();
        let mut listener = NoDelayListener::new(inner);
        assert_eq!(listener.local_addr().unwrap(), addr);

        let client =
            tokio::spawn(async move { tokio::net::TcpStream::connect(addr).await.unwrap() });
        let (stream, _peer) = listener.accept().await;
        assert!(stream.nodelay().unwrap());
        let _ = client.await.unwrap();
    }

    #[tokio::test]
    async fn no_delay_listener_works_with_axum_connect_info_peer_addr() {
        use axum::extract::ConnectInfo;
        use axum::routing::get;
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let inner = bind(&HttpConfig {
            host: "127.0.0.1".into(),
            port: 0,
        })
        .await
        .unwrap();
        let addr = inner.local_addr().unwrap();
        let listener = NoDelayListener::new(inner);

        let app = axum::Router::new().route(
            "/",
            get(
                |ConnectInfo(PeerAddr(peer)): ConnectInfo<PeerAddr>| async move {
                    peer.ip().to_string()
                },
            ),
        );
        let server = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<PeerAddr>(),
            )
            .await;
        });

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
            .await
            .unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        assert!(resp.contains("127.0.0.1"));
        server.abort();
    }
}
