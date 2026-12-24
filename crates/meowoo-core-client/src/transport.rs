//! Low-level HTTP/1.1 transport over Unix domain socket or loopback TCP.

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{ClientError, ControlEndpoint};

const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Check the connected peer before sending control data to the core or its root helper.
#[cfg(unix)]
pub async fn connect_control_socket(
    path: &std::path::Path,
) -> std::io::Result<tokio::net::UnixStream> {
    let stream = tokio::net::UnixStream::connect(path).await?;
    check_control_uid(
        stream.peer_cred()?.uid(),
        rustix::process::geteuid().as_raw(),
    )?;
    Ok(stream)
}

#[cfg(unix)]
fn check_control_uid(uid: u32, own: u32) -> std::io::Result<()> {
    if uid != own && uid != 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "untrusted control socket peer",
        ));
    }
    Ok(())
}

pub(crate) async fn connect_loopback(
    addr: &std::net::SocketAddr,
) -> std::io::Result<tokio::net::TcpStream> {
    if !addr.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "control endpoint must be loopback",
        ));
    }
    tokio::net::TcpStream::connect(addr).await
}

pub(crate) fn bearer_header(
    secret: &str,
) -> Result<http::HeaderValue, http::header::InvalidHeaderValue> {
    let mut header = http::HeaderValue::from_str(&format!("Bearer {secret}"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub(crate) async fn send_http(
    endpoint: &ControlEndpoint,
    secret: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
) -> Result<(StatusCode, Bytes), ClientError> {
    match endpoint {
        #[cfg(unix)]
        ControlEndpoint::Unix(sock) => {
            let stream = connect_control_socket(sock)
                .await
                .map_err(|e| ClientError::Connect(format!("{}: {e}", sock.display())))?;
            send_over_stream_with_limit(stream, secret, method, path, body, MAX_HTTP_RESPONSE_BYTES)
                .await
        }
        ControlEndpoint::Tcp(addr) => {
            let stream = connect_loopback(addr)
                .await
                .map_err(|e| ClientError::Connect(format!("{addr}: {e}")))?;
            send_over_stream_with_limit(stream, secret, method, path, body, MAX_HTTP_RESPONSE_BYTES)
                .await
        }
    }
}

async fn send_over_stream_with_limit<S>(
    stream: S,
    secret: Option<&str>,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    max_response_bytes: usize,
) -> Result<(StatusCode, Bytes), ClientError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let io = TokioIo::new(stream);
    let (mut sender, conn) = http1::handshake(io)
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;

    tokio::spawn(async move {
        let _ = conn.await;
    });

    let mut req_builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close");

    if let Some(secret) = secret {
        let token = bearer_header(secret).map_err(|e| ClientError::Http(e.to_string()))?;
        req_builder = req_builder.header(header::AUTHORIZATION, token);
    }

    let bytes = match body {
        Some(b) => {
            req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
            Bytes::from(b)
        }
        None => Bytes::new(),
    };

    let req = req_builder
        .body(Full::new(bytes))
        .map_err(|e| ClientError::Http(e.to_string()))?;

    let resp = sender
        .send_request(req)
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;

    let status = resp.status();
    let collected = Limited::new(resp.into_body(), max_response_bytes)
        .collect()
        .await
        .map_err(|e| ClientError::Http(e.to_string()))?;

    Ok((status, collected.to_bytes()))
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};

    use super::*;

    #[cfg(unix)]
    #[test]
    fn only_current_uid_and_privileged_helper_are_trusted() {
        assert!(check_control_uid(0, 501).is_ok());
        assert!(check_control_uid(501, 501).is_ok());
        assert!(check_control_uid(502, 501).is_err());
        assert!(check_control_uid(501, 0).is_err());
    }

    #[tokio::test]
    async fn control_credentials_stay_local_and_out_of_debug_output() {
        let addr = ([192, 0, 2, 1], 8080).into();
        let token = "diagnostic-test-token";
        let client = crate::CoreClient::new(ControlEndpoint::Tcp(addr), Some(token.into()));
        assert!(!format!("{client:?}").contains(token));
        let header = bearer_header(token).unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains(token));
        assert_eq!(
            connect_loopback(&addr).await.unwrap_err().kind(),
            std::io::ErrorKind::PermissionDenied
        );
    }

    #[tokio::test]
    async fn send_over_stream_caps_response_body_and_sends_connection_close() {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");

        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.expect("accept");
            let mut req_buf = [0u8; 1024];
            let n = sock.read(&mut req_buf).await.expect("read req");
            let req_text = String::from_utf8_lossy(&req_buf[..n]).to_ascii_lowercase();
            assert!(
                req_text.contains("connection: close"),
                "expected Connection: close header, got: {req_text}"
            );
            let oversized = "x".repeat(256);
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                oversized.len(),
                oversized
            );
            sock.write_all(resp.as_bytes()).await.expect("write resp");
        });

        let stream = TcpStream::connect(addr).await.expect("connect");
        let err = send_over_stream_with_limit(stream, None, Method::GET, "/version", None, 64)
            .await
            .expect_err("oversized body must be rejected");
        assert!(matches!(err, ClientError::Http(_)), "got {err:?}");

        server.await.expect("join server");
    }
}
