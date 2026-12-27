//! `-healthcheck`: a container health check without a shell or curl in the
//! image.

use std::time::Duration;

use gqlgate::config::Config;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const TIMEOUT: Duration = Duration::from_secs(3);

/// Where the gateway of this config listens, seen from the same machine.
/// Without a readable config (say, a hot reload just rejected an edit and the
/// previous config keeps serving) it is the default port.
pub fn target(cfg: Option<&Config>) -> (String, u16) {
    let Some(server) = cfg.map(|c| &c.server) else { return ("127.0.0.1".into(), 8080) };
    let host = match server.host.as_str() {
        "0.0.0.0" => "127.0.0.1",
        "::" => "::1",
        host => host,
    };
    (host.into(), u16::try_from(server.port).unwrap_or(8080))
}

/// Asks for /healthz.
pub async fn check(target: &(String, u16)) -> Result<(), String> {
    let (host, port) = target;
    match timeout(TIMEOUT, status_line(host, *port)).await {
        Ok(Ok(line)) if line.split(' ').nth(1) == Some("200") => Ok(()),
        Ok(Ok(line)) => Err(format!("unhealthy: {host}:{port} answered {line:?}")),
        Ok(Err(e)) => Err(format!("unhealthy: {host}:{port}: {e}")),
        Err(_) => Err(format!("unhealthy: {host}:{port} did not answer within {}s", TIMEOUT.as_secs())),
    }
}

async fn status_line(host: &str, port: u16) -> std::io::Result<String> {
    let mut conn = TcpStream::connect((host, port)).await?;
    conn.write_all(b"GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n").await?;
    let mut head = Vec::new();
    conn.take(4096).read_to_end(&mut head).await?;
    let head = String::from_utf8_lossy(&head);
    Ok(head.lines().next().unwrap_or_default().to_owned())
}

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;

    use super::*;

    async fn answer(response: &'static str) -> Result<(), String> {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            let n = conn.read(&mut request).await.unwrap();
            assert!(request[..n].starts_with(b"GET /healthz HTTP/1.1\r\n"));
            conn.write_all(response.as_bytes()).await.unwrap();
        };
        let target = ("127.0.0.1".to_owned(), port);
        tokio::join!(check(&target), server).0
    }

    #[tokio::test]
    async fn reports_the_status() {
        assert_eq!(answer("HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\nok").await, Ok(()));
        assert!(answer("HTTP/1.1 503 Service Unavailable\r\n\r\n").await.unwrap_err().contains("503"));
        assert!(answer("").await.is_err());
        assert!(check(&("127.0.0.1".into(), 1)).await.unwrap_err().starts_with("unhealthy: 127.0.0.1:1: "));
    }

    #[test]
    fn targets() {
        let mut cfg = Config::default();
        for (host, port, want) in
            [("0.0.0.0", 9000, ("127.0.0.1", 9000)), ("::", 9000, ("::1", 9000)), ("10.0.0.7", 80, ("10.0.0.7", 80))]
        {
            cfg.server.host = host.into();
            cfg.server.port = port;
            assert_eq!(target(Some(&cfg)), (want.0.into(), want.1));
        }
        assert_eq!(target(None), ("127.0.0.1".into(), 8080));
    }
}
