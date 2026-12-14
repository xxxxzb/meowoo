//! Low-level HTTP/1.1 transport over Unix domain socket or loopback TCP.

use bytes::Bytes;
use http::{Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};

use crate::{ClientError, ControlEndpoint};

const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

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
            let stream = tokio::net::UnixStream::connect(sock)
                .await
                .map_err(|e| ClientError::Connect(format!("{}: {e}", sock.display())))?;
            send_over_stream_with_limit(stream, secret, method, path, body, MAX_HTTP_RESPONSE_BYTES)
                .await
        }
        ControlEndpoint::Tcp(addr) => {
            let stream = tokio::net::TcpStream::connect(addr)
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
        req_builder = req_builder.header(header::AUTHORIZATION, format!("Bearer {secret}"));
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
