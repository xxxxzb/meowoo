//! Low-level HTTP/1.1 transport over Unix domain socket or loopback TCP.

use std::io::{self, Error, ErrorKind::PermissionDenied};
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::Path;

use bytes::Bytes;
use http::{HeaderValue, Method, Request, StatusCode, header};
use http_body_util::{BodyExt, Full, Limited};
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
#[cfg(unix)]
use tokio::net::UnixStream;

use crate::{ClientError, ClientResult, ControlEndpoint, CoreClient};

pub(crate) const MAX_HTTP_RESPONSE_BYTES: usize = 32 * 1024 * 1024;

/// Check the connected peer before sending control data to the core or its root helper.
#[cfg(unix)]
pub async fn connect_control_socket(path: &Path) -> io::Result<UnixStream> {
    let stream = UnixStream::connect(path).await?;
    let own = rustix::process::geteuid().as_raw();
    check_control_uid(stream.peer_cred()?.uid(), own)?;
    Ok(stream)
}

#[cfg(unix)]
fn check_control_uid(uid: u32, own: u32) -> io::Result<()> {
    if uid != own && uid != 0 {
        return Err(Error::new(
            PermissionDenied,
            "untrusted control socket peer",
        ));
    }
    Ok(())
}

async fn connect_loopback(addr: &SocketAddr) -> io::Result<TcpStream> {
    if !addr.ip().is_loopback() {
        return Err(Error::new(
            PermissionDenied,
            "control endpoint must be loopback",
        ));
    }
    TcpStream::connect(addr).await
}

pub(crate) fn bearer_header(secret: &str) -> Result<HeaderValue, header::InvalidHeaderValue> {
    let mut header = HeaderValue::from_str(&format!("Bearer {secret}"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub(crate) enum ControlStream {
    #[cfg(unix)]
    Unix(UnixStream),
    Tcp(TcpStream),
}

pub(crate) trait Socket: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> Socket for T {}

impl ControlStream {
    pub(crate) fn io(&mut self) -> &mut dyn Socket {
        match self {
            #[cfg(unix)]
            Self::Unix(socket) => socket,
            Self::Tcp(socket) => socket,
        }
    }
}

impl ControlEndpoint {
    pub(crate) async fn connect(&self) -> ClientResult<ControlStream> {
        match self {
            #[cfg(unix)]
            Self::Unix(path) => connect_control_socket(path)
                .await
                .map(ControlStream::Unix)
                .map_err(|e| ClientError::Connect(format!("{}: {e}", path.display()))),
            Self::Tcp(addr) => connect_loopback(addr)
                .await
                .map(ControlStream::Tcp)
                .map_err(|e| ClientError::Connect(format!("{addr}: {e}"))),
        }
    }
}

fn http_error(err: impl std::fmt::Display) -> ClientError {
    ClientError::Http(err.to_string())
}

pub(crate) async fn send_http(
    client: &CoreClient,
    method: Method,
    path: &str,
    body: Option<Vec<u8>>,
    max_response_bytes: usize,
) -> ClientResult<(StatusCode, Bytes)> {
    let mut socket = client.endpoint.connect().await?;
    let (mut sender, connection) = http1::handshake(TokioIo::new(socket.io()))
        .await
        .map_err(http_error)?;
    let mut req_builder = Request::builder()
        .method(method)
        .uri(path)
        .header(header::HOST, "localhost")
        .header(header::CONNECTION, "close");

    if body.is_some() {
        req_builder = req_builder.header(header::CONTENT_TYPE, "application/json");
    }
    let bytes = Bytes::from(body.unwrap_or_default());
    let mut req = req_builder.body(Full::new(bytes)).map_err(http_error)?;
    client.authorize(&mut req).map_err(ClientError::Http)?;

    let receive = async {
        let resp = sender.send_request(req).await.map_err(http_error)?;
        let status = resp.status();
        let body = Limited::new(resp.into_body(), max_response_bytes)
            .collect()
            .await
            .map_err(http_error)?;
        Ok((status, body.to_bytes()))
    };
    // The request deadline also owns the connection, including while reading the body.
    tokio::pin!(receive);
    tokio::select! {
        result = &mut receive => result,
        _ = connection => receive.await,
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::TcpListener;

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

        let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
        let err = send_http(&client, Method::GET, "/version", None, 64)
            .await
            .expect_err("oversized body must be rejected");
        assert!(matches!(err, ClientError::Http(_)), "got {err:?}");

        server.await.expect("join server");
    }

    #[tokio::test]
    async fn commands_delays_and_dns_preserve_wire_format() {
        use tokio::io::{AsyncBufReadExt as _, BufReader};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = crate::CoreClient::new(
            ControlEndpoint::Tcp(listener.local_addr().unwrap()),
            Some("local-test".into()),
        );
        let server = tokio::spawn(async move {
            let unicode = serde_json::json!({
                "payload": base64::Engine::encode(&base64::engine::general_purpose::STANDARD, "节点:\n\"a\\b\"")
            }).to_string();
            for (request, expected, response) in [
                ("PUT /proxies/A%20%2FB", r#"{"name":"N"}"#, ""),
                ("PATCH /rules/disable", r#"{"7":false}"#, ""),
                ("DELETE /connections/id%2B1", "", ""),
                ("PATCH /configs", "null", ""),
                ("POST /rules/reorder", r#"{"from":3,"to":1}"#, ""),
                ("POST /rules/append", r#"{"rule":"MATCH,DIRECT"}"#, ""),
                ("PUT /providers/rules/a%2Fb", "", ""),
                ("PUT /configs?force=true", r#"{"payload":"YWJj"}"#, ""),
                ("PUT /configs?force=true", r#"{"payload":""}"#, ""),
                ("PUT /configs?force=true", r#"{"payload":"YQ=="}"#, ""),
                ("PUT /configs?force=true", &unicode, ""),
                (
                    "GET /group/A%20B/delay?url=https%3A%2F%2Ft%2F%3Fx%3Da%2Bb&timeout=200",
                    "",
                    r#"{"n":22}"#,
                ),
                (
                    "GET /proxies/A%20B/delay?url=https%3A%2F%2Ft%2F%3Fx%3Da%2Bb&timeout=201",
                    "",
                    r#"{"delay":31}"#,
                ),
                ("GET /dns/results?limit=5&search=a+%26+b", "", "[]"),
                ("GET /dns/results?limit=6", "", "[]"),
            ] {
                let (stream, _) = listener.accept().await.unwrap();
                let mut reader = BufReader::new(stream);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                }
                assert!(
                    headers.starts_with(&format!("{request} HTTP/1.1\r\n")),
                    "{headers}"
                );
                let lower = headers.to_ascii_lowercase();
                assert!(lower.contains("authorization: bearer local-test\r\n"));
                assert_eq!(
                    lower.contains("content-type: application/json\r\n"),
                    !expected.is_empty()
                );
                let mut body = vec![0; expected.len()];
                reader.read_exact(&mut body).await.unwrap();
                assert_eq!(body, expected.as_bytes());
                let reply = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{response}",
                    response.len()
                );
                reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
            }
        });
        client.select_proxy("A /B", "N").await.unwrap();
        client.set_rules_disabled(&[]).await.unwrap();
        client
            .set_rules_disabled(&[(7, true), (7, false)])
            .await
            .unwrap();
        client.close_connection("id+1").await.unwrap();
        client.patch_configs(serde_json::Value::Null).await.unwrap();
        client.reorder_rule(3, 1).await.unwrap();
        client.append_rule("MATCH,DIRECT").await.unwrap();
        client.refresh_rule_provider("a/b").await.unwrap();
        for yaml in ["abc", "", "a", "节点:\n\"a\\b\""] {
            client.reload_config_yaml(yaml).await.unwrap();
        }
        let url = "https://t/?x=a+b";
        assert_eq!(client.group_delay("A B", url, 200).await.unwrap()["n"], 22);
        assert_eq!(client.proxy_delay("A B", url, 201).await.unwrap(), 31);
        assert!(
            client
                .dns_results(Some("a & b"), 5)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(client.dns_results(Some(""), 6).await.unwrap().is_empty());
        server.await.unwrap();
    }

    #[tokio::test]
    async fn timeout_closes_incomplete_response_and_releases_the_socket() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let budget = std::time::Duration::from_millis(200);
        let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None)
            .with_timeout(budget);
        let server = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 1024];
            assert!(socket.read(&mut request).await.unwrap() > 0);
            socket
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n{")
                .await
                .unwrap();
            assert_eq!(socket.read(&mut request).await.unwrap(), 0);
        };
        let ((), result) = tokio::time::timeout(std::time::Duration::from_secs(3), async {
            tokio::join!(server, client.version())
        })
        .await
        .unwrap();
        assert!(matches!(result, Err(ClientError::Timeout(d)) if d == budget));
    }

    #[tokio::test]
    async fn probes_are_concurrent_and_only_dns_statistics_require_valid_json() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
        let server = async {
            for stats in [r#"{"entries":7,"fakeip_used":null}"#, "invalid"] {
                let mut streams = Vec::new();
                for _ in 0..4 {
                    streams.push(listener.accept().await.unwrap().0);
                }
                for stream in streams {
                    let mut reader = BufReader::new(stream);
                    let mut headers = String::new();
                    while !headers.ends_with("\r\n\r\n") {
                        assert!(reader.read_line(&mut headers).await.unwrap() > 0);
                    }
                    let (status, body) = match headers.lines().next().unwrap() {
                        "GET /statistics HTTP/1.1" => ("200 OK", "unparsed"),
                        "GET /dns/results?limit=1 HTTP/1.1" => ("403 Forbidden", "forbidden"),
                        "PATCH /rules/disable HTTP/1.1" => {
                            let mut data = [0; 2];
                            reader.read_exact(&mut data).await.unwrap();
                            assert_eq!(&data, b"{}");
                            ("204 No Content", "")
                        }
                        "GET /dns/stats HTTP/1.1" => ("200 OK", stats),
                        other => panic!("unexpected probe {other}"),
                    };
                    let reply = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    reader.get_mut().write_all(reply.as_bytes()).await.unwrap();
                }
            }
        };
        let probe = async {
            for valid in [true, false] {
                let (caps, stats) = client.probe_capabilities().await;
                assert!(
                    caps.statistics
                        && caps.rules_disable
                        && caps.rules_reorder
                        && caps.rules_append
                );
                assert!(!caps.dns_results);
                assert_eq!(caps.dns_cache_stats, valid);
                assert_eq!(caps.dns_fakeip_pool_stats, valid);
                assert_eq!(
                    stats.map(|v| (v.entries, v.fakeip_used)),
                    valid.then_some((7, 0))
                );
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(probe, server)
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn invalid_bearer_never_reaches_the_wire() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Tcp(addr),
            Some("private\r\ninjected".into()),
        );
        let error = client.version().await.unwrap_err();
        assert!(matches!(error, ClientError::Http(_)));
        assert!(!error.to_string().contains("private"));
        let read = async {
            let (mut socket, _) = listener.accept().await.unwrap();
            socket.read(&mut [0; 1]).await.unwrap()
        };
        assert_eq!(
            tokio::time::timeout(std::time::Duration::from_secs(3), read)
                .await
                .unwrap(),
            0
        );
        let mut request = Request::new(());
        assert!(client.authorize(&mut request).is_err());
        assert!(!request.headers().contains_key(header::AUTHORIZATION));
        for secret in [None, Some(String::new())] {
            CoreClient::new(ControlEndpoint::Tcp(addr), secret)
                .authorize(&mut request)
                .unwrap();
            assert!(!request.headers().contains_key(header::AUTHORIZATION));
        }
    }

    #[tokio::test]
    async fn snapshot_getters_keep_their_routes_and_surface_http_errors_before_decoding() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
        let server = async {
            use tokio::io::{AsyncBufReadExt as _, BufReader};
            for path in [
                "/version",
                "/proxies",
                "/statistics",
                "/connections",
                "/rules",
                "/providers/rules",
                "/configs",
            ] {
                let mut stream = BufReader::new(listener.accept().await.unwrap().0);
                let mut headers = String::new();
                while !headers.ends_with("\r\n\r\n") {
                    assert!(stream.read_line(&mut headers).await.unwrap() > 0);
                }
                assert!(headers.starts_with(&format!("GET {path} HTTP/1.1\r\n")));
                stream.get_mut().write_all(b"HTTP/1.1 409 Conflict\r\nContent-Length: 4\r\nConnection: close\r\n\r\nbusy").await.unwrap();
            }
        };
        let requests = async {
            for error in [
                client.version().await.unwrap_err(),
                client.proxies().await.unwrap_err(),
                client.statistics().await.unwrap_err(),
                client.connections().await.unwrap_err(),
                client.rules().await.unwrap_err(),
                client.rule_providers().await.unwrap_err(),
                client.configs().await.unwrap_err(),
            ] {
                assert!(
                    matches!(error, ClientError::Api { status: 409, message } if message == "busy")
                );
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(server, requests)
        })
        .await
        .unwrap();
    }
}
