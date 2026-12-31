FROM rust:1.86-bookworm AS builder

WORKDIR /app
COPY Cargo.toml Cargo.lock rust-toolchain.toml ./
COPY crates ./crates

RUN cargo build --release --bin portal-api

FROM gcr.io/distroless/cc-debian12

COPY --from=builder /app/target/release/portal-api /usr/local/bin/portal-api

EXPOSE 8000
ENTRYPOINT ["/usr/local/bin/portal-api"]
