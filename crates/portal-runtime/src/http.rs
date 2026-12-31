//! Shared HTTP listener binding.

use tokio::net::TcpListener;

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
}
