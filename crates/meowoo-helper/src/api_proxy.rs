//! Peer-UID-authenticated, strict allowlisting HTTP/1.1 + WebSocket reverse proxy for `meowoo-helper`.
//!
//! Security boundary:
//! - Root `meow`'s raw `--ext-ctl-unix` socket (`<root>/priv/ctl.sock`) and bearer secret
//!   (`<root>/priv/secret`) stay strictly `0700`/`0600 root:wheel` and are NEVER exposed to
//!   unprivileged callers.
//! - Callers connect to `<root>/run/api.sock` (`0600 allow-uid`, plus per-connection kernel
//!   `peer_cred().uid()` verification).
//! - Processes strictly ONE HTTP/1.1 request per connection (rejecting `Transfer-Encoding`,
//!   duplicate `Content-Length`, HTTP pipelining, path traversal, and percent-encoded separators).
//! - Strictly allowlists ONLY the read-only, proxy/rule/DNS operational, WebSocket telemetry, and
//!   sanitized `PATCH /configs` (`mode` / `log-level` only) routes required by `meowoo-core-client`.
//! - Hard-rejects (`403 Forbidden`) `PUT /configs`, arbitrary `PATCH /configs` keys,
//!   `/api/subscriptions`, `/listeners`, `/ui`, and every unlisted method or path so all config
//!   mutations MUST traverse `HelperRequest::ApplyCore` and `verify_privileged_config`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use meowoo_helper_proto::{MAX_DELAY_TIMEOUT_MS, UrlPolicyError, validate_delay_probe_url};
use serde::de::{self, Deserializer, MapAccess, Visitor};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::{RwLock, Semaphore};
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::{PeerAuthPolicy, grant_socket_access};

const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;
const MAX_CONCURRENT_API_CONNS: usize = 64;
const MAX_WS_ERROR_BODY_BYTES: usize = 64 * 1024;
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const ERROR_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_FORWARD_TIMEOUT: Duration = Duration::from_secs(70);
const WS_NON_101_BODY_TIMEOUT: Duration = Duration::from_secs(5);
const ACCEPT_ERROR_BACKOFF: Duration = Duration::from_millis(75);

#[derive(Clone)]
pub struct InternalApiTarget {
    pub socket_path: PathBuf,
    pub secret: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ParsedHttpRequest {
    method: String,
    target: String,
    path: String,
    query: Option<String>,
    upgrade_ws: Option<WsUpgradeHeaders>,
    body: Vec<u8>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct WsUpgradeHeaders {
    key: String,
    version: String,
    protocol: Option<String>,
    extensions: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ForwardPlan {
    Http {
        method: String,
        target: String,
        body: Option<Vec<u8>>,
    },
    WebSocket {
        target: String,
        ws: WsUpgradeHeaders,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PolicyRejection {
    status: u16,
    reason: &'static str,
    message: &'static str,
}

impl PolicyRejection {
    const fn bad_request(message: &'static str) -> Self {
        Self {
            status: 400,
            reason: "Bad Request",
            message,
        }
    }

    const fn forbidden(message: &'static str) -> Self {
        Self {
            status: 403,
            reason: "Forbidden",
            message,
        }
    }

    const fn payload_too_large() -> Self {
        Self {
            status: 413,
            reason: "Payload Too Large",
            message: "request body exceeds helper API proxy limit",
        }
    }
}

#[cfg(unix)]
pub fn spawn_api_proxy(
    api_socket_path: PathBuf,
    peer_auth: Arc<PeerAuthPolicy>,
    target: Arc<RwLock<Option<InternalApiTarget>>>,
    cancel: CancellationToken,
) -> io::Result<tokio::task::JoinHandle<()>> {
    if let Some(parent) = api_socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(&api_socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&api_socket_path);
        }
    }

    let listener = tokio::net::UnixListener::bind(&api_socket_path)?;
    grant_socket_access(&api_socket_path, peer_auth.allow_uid()).map_err(io::Error::other)?;

    let conn_sem = Arc::new(Semaphore::new(MAX_CONCURRENT_API_CONNS));

    let handle = tokio::spawn(async move {
        loop {
            let permit = tokio::select! {
                _ = cancel.cancelled() => break,
                res = Arc::clone(&conn_sem).acquire_owned() => match res {
                    Ok(p) => p,
                    Err(_) => break,
                },
            };
            let (client, _) = tokio::select! {
                _ = cancel.cancelled() => break,
                accepted = listener.accept() => match accepted {
                    Ok(pair) => pair,
                    Err(e) => {
                        drop(permit);
                        warn!(error = %e, "helper API proxy accept failed; backing off");
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            _ = tokio::time::sleep(ACCEPT_ERROR_BACKOFF) => {}
                        }
                        continue;
                    }
                },
            };

            let peer_auth = Arc::clone(&peer_auth);
            let target = Arc::clone(&target);
            let conn_cancel = cancel.clone();
            tokio::spawn(async move {
                let _permit = permit;
                handle_client_connection(client, peer_auth, target, conn_cancel).await;
            });
        }
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(&api_socket_path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(&api_socket_path);
        }
    });

    Ok(handle)
}

#[cfg(unix)]
async fn handle_client_connection(
    mut client: tokio::net::UnixStream,
    peer_auth: Arc<PeerAuthPolicy>,
    target: Arc<RwLock<Option<InternalApiTarget>>>,
    cancel: CancellationToken,
) {
    if let Err(reason) = peer_auth.authorize_unix_stream(&client).await {
        warn!(reason = %reason, "rejected unauthorized helper API proxy peer");
        let _ = write_json_error(
            &mut client,
            403,
            "Forbidden",
            "unauthorized unix socket peer",
        )
        .await;
        crate::finish_peer_rejection(&mut client).await;
        return;
    }

    let read_res = tokio::select! {
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(HEAD_READ_TIMEOUT, read_single_http_request(&mut client)) => res,
    };
    let parsed = match read_res {
        Ok(Ok(req)) => req,
        Ok(Err(rej)) => {
            let _ = write_json_error(&mut client, rej.status, rej.reason, rej.message).await;
            return;
        }
        Err(_) => {
            let _ = write_json_error(
                &mut client,
                408,
                "Request Timeout",
                "timed out reading HTTP request",
            )
            .await;
            return;
        }
    };

    let plan = match authorize_request(&parsed) {
        Ok(plan) => plan,
        Err(rej) => {
            debug!(
                method = %parsed.method,
                path = %parsed.path,
                status = rej.status,
                reason = rej.message,
                "blocked disallowed request on helper API proxy"
            );
            let _ = write_json_error(&mut client, rej.status, rej.reason, rej.message).await;
            return;
        }
    };

    let Some(upstream_cfg) = target.read().await.clone() else {
        let _ = write_json_error(
            &mut client,
            503,
            "Service Unavailable",
            "supervised meow core is not running",
        )
        .await;
        return;
    };

    let connect_res = tokio::select! {
        _ = cancel.cancelled() => return,
        res = tokio::time::timeout(
            UPSTREAM_CONNECT_TIMEOUT,
            meowoo_core_client::connect_control_socket(&upstream_cfg.socket_path),
        ) => res,
    };
    let Ok(Ok(mut upstream)) = connect_res else {
        let _ = write_json_error(
            &mut client,
            503,
            "Service Unavailable",
            "internal meow control socket unavailable",
        )
        .await;
        return;
    };

    match plan {
        ForwardPlan::Http {
            method,
            target,
            body,
        } => {
            if let Err(e) = forward_http_request(
                &mut client,
                &mut upstream,
                &upstream_cfg.secret,
                &method,
                &target,
                body.as_deref(),
                &cancel,
            )
            .await
            {
                debug!(error = %e, "helper API proxy HTTP forward ended");
            }
        }
        ForwardPlan::WebSocket { target, ws } => {
            if let Err(e) = forward_websocket(
                &mut client,
                &mut upstream,
                &upstream_cfg.secret,
                &target,
                &ws,
                &cancel,
            )
            .await
            {
                debug!(error = %e, "helper API proxy WebSocket forward ended");
            }
        }
    }
}

async fn forward_http_request<C, U>(
    client: &mut C,
    upstream: &mut U,
    secret: &str,
    method: &str,
    target: &str,
    body: Option<&[u8]>,
    cancel: &CancellationToken,
) -> io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let mut raw = format!(
        "{method} {target} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Authorization: Bearer {secret}\r\n\
         Connection: close\r\n"
    );
    if let Some(bytes) = body {
        use std::fmt::Write as _;
        let _ = write!(
            raw,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        );
    } else if matches!(method, "POST" | "PUT" | "PATCH") {
        raw.push_str("Content-Length: 0\r\n");
    }
    raw.push_str("\r\n");

    let write_req = async {
        upstream.write_all(raw.as_bytes()).await?;
        if let Some(bytes) = body {
            upstream.write_all(bytes).await?;
        }
        upstream.flush().await
    };
    tokio::time::timeout(UPSTREAM_WRITE_TIMEOUT, write_req)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "upstream HTTP write timed out"))??;

    tokio::select! {
        _ = cancel.cancelled() => {}
        res = tokio::time::timeout(HTTP_FORWARD_TIMEOUT, tokio::io::copy(upstream, client)) => {
            match res {
                Ok(Ok(_)) => {}
                Ok(Err(e)) => return Err(e),
                Err(_) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "upstream HTTP response copy timed out",
                    ));
                }
            }
        }
    }
    let _ = tokio::time::timeout(ERROR_WRITE_TIMEOUT, client.shutdown()).await;
    Ok(())
}

async fn forward_websocket<C, U>(
    client: &mut C,
    upstream: &mut U,
    secret: &str,
    target: &str,
    ws: &WsUpgradeHeaders,
    cancel: &CancellationToken,
) -> io::Result<()>
where
    C: AsyncRead + AsyncWrite + Unpin,
    U: AsyncRead + AsyncWrite + Unpin,
{
    let mut raw = format!(
        "GET {target} HTTP/1.1\r\n\
         Host: localhost\r\n\
         Authorization: Bearer {secret}\r\n\
         Connection: Upgrade\r\n\
         Upgrade: websocket\r\n\
         Sec-WebSocket-Key: {}\r\n\
         Sec-WebSocket-Version: {}\r\n",
        ws.key, ws.version
    );
    if let Some(proto) = &ws.protocol {
        use std::fmt::Write as _;
        let _ = write!(raw, "Sec-WebSocket-Protocol: {proto}\r\n");
    }
    if let Some(ext) = &ws.extensions {
        use std::fmt::Write as _;
        let _ = write!(raw, "Sec-WebSocket-Extensions: {ext}\r\n");
    }
    raw.push_str("\r\n");

    let write_req = async {
        upstream.write_all(raw.as_bytes()).await?;
        upstream.flush().await
    };
    tokio::time::timeout(UPSTREAM_WRITE_TIMEOUT, write_req)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "upstream WebSocket upgrade write timed out",
            )
        })??;

    let deadline = Instant::now() + HEAD_READ_TIMEOUT;
    let mut resp_buf = Vec::with_capacity(512);
    let mut chunk = [0u8; 2048];
    let head_end = loop {
        if let Some(pos) = find_crlf_crlf(&resp_buf) {
            break pos + 4;
        }
        if resp_buf.len() >= MAX_HTTP_HEAD_BYTES {
            let _ = write_json_error(
                client,
                502,
                "Bad Gateway",
                "upstream WebSocket handshake head too large",
            )
            .await;
            return Ok(());
        }
        let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
            let _ = write_json_error(
                client,
                504,
                "Gateway Timeout",
                "upstream WebSocket handshake timed out",
            )
            .await;
            return Ok(());
        };
        let read_res = tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            res = tokio::time::timeout(remaining, upstream.read(&mut chunk)) => res,
        };
        let n = match read_res {
            Ok(Ok(0)) => {
                let _ = write_json_error(
                    client,
                    502,
                    "Bad Gateway",
                    "upstream closed connection before WebSocket handshake completed",
                )
                .await;
                return Ok(());
            }
            Ok(Ok(n)) => n,
            Ok(Err(e)) => return Err(e),
            Err(_) => {
                let _ = write_json_error(
                    client,
                    504,
                    "Gateway Timeout",
                    "upstream WebSocket handshake timed out",
                )
                .await;
                return Ok(());
            }
        };
        resp_buf.extend_from_slice(&chunk[..n]);
    };

    let status_line = resp_buf[..head_end]
        .split(|&b| b == b'\r')
        .next()
        .and_then(|s| std::str::from_utf8(s).ok())
        .unwrap_or("");
    let upgraded = status_line.starts_with("HTTP/1.1 101 ");

    if !upgraded {
        let max_total = head_end.saturating_add(MAX_WS_ERROR_BODY_BYTES);
        let initial = &resp_buf[..resp_buf.len().min(max_total)];
        let write_initial = async {
            client.write_all(initial).await?;
            client.flush().await
        };
        tokio::time::timeout(ERROR_WRITE_TIMEOUT, write_initial)
            .await
            .map_err(|_| {
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "client WebSocket error response write timed out",
                )
            })??;

        let already_body = initial.len().saturating_sub(head_end);
        let remaining_cap = MAX_WS_ERROR_BODY_BYTES.saturating_sub(already_body);
        if remaining_cap > 0 {
            let mut limited = upstream.take(remaining_cap as u64);
            tokio::select! {
                _ = cancel.cancelled() => {}
                _ = tokio::time::timeout(
                    WS_NON_101_BODY_TIMEOUT,
                    tokio::io::copy(&mut limited, client),
                ) => {}
            }
        }
        let _ = tokio::time::timeout(ERROR_WRITE_TIMEOUT, client.shutdown()).await;
        return Ok(());
    }

    let write_upgrade = async {
        client.write_all(&resp_buf).await?;
        client.flush().await
    };
    tokio::time::timeout(ERROR_WRITE_TIMEOUT, write_upgrade)
        .await
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::TimedOut,
                "client WebSocket 101 write timed out",
            )
        })??;

    tokio::select! {
        _ = cancel.cancelled() => {}
        _ = tokio::io::copy_bidirectional(client, upstream) => {}
    }
    Ok(())
}

async fn write_json_error<W: AsyncWrite + Unpin>(
    writer: &mut W,
    status: u16,
    reason: &str,
    message: &str,
) -> io::Result<()> {
    let body = serde_json::json!({ "message": message }).to_string();
    let resp = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: application/json\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\
         \r\n\
         {body}",
        body.len()
    );
    let write_fut = async {
        writer.write_all(resp.as_bytes()).await?;
        writer.flush().await?;
        let _ = writer.shutdown().await;
        Ok(())
    };
    tokio::time::timeout(ERROR_WRITE_TIMEOUT, write_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "error response write timed out"))?
}

async fn read_single_http_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> Result<ParsedHttpRequest, PolicyRejection> {
    let mut buf = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];

    let head_end = loop {
        if let Some(pos) = find_crlf_crlf(&buf) {
            break pos + 4;
        }
        if buf.len() > MAX_HTTP_HEAD_BYTES {
            return Err(PolicyRejection::bad_request("HTTP request head too large"));
        }
        let n = reader
            .read(&mut chunk)
            .await
            .map_err(|_| PolicyRejection::bad_request("failed reading HTTP request"))?;
        if n == 0 {
            return Err(PolicyRejection::bad_request("unexpected EOF in HTTP head"));
        }
        buf.extend_from_slice(&chunk[..n]);
    };

    if head_end > MAX_HTTP_HEAD_BYTES {
        return Err(PolicyRejection::bad_request("HTTP request head too large"));
    }

    let head_bytes = &buf[..head_end - 4];
    if head_bytes.contains(&0) {
        return Err(PolicyRejection::bad_request("NUL byte in HTTP head"));
    }
    let head_str = std::str::from_utf8(head_bytes)
        .map_err(|_| PolicyRejection::bad_request("HTTP head is not valid UTF-8"))?;

    // Reject bare CR or LF inside head lines to prevent smuggling.
    for line in head_str.split("\r\n") {
        if line.contains('\r') || line.contains('\n') {
            return Err(PolicyRejection::bad_request(
                "bare CR/LF forbidden in HTTP head",
            ));
        }
    }

    let mut lines = head_str.split("\r\n");
    let request_line = lines
        .next()
        .ok_or_else(|| PolicyRejection::bad_request("missing HTTP request line"))?;
    let mut parts = request_line.split(' ');
    let method = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PolicyRejection::bad_request("missing HTTP method"))?;
    let target = parts
        .next()
        .filter(|s| !s.is_empty())
        .ok_or_else(|| PolicyRejection::bad_request("missing HTTP request target"))?;
    let version = parts
        .next()
        .ok_or_else(|| PolicyRejection::bad_request("missing HTTP version"))?;
    if parts.next().is_some() || version != "HTTP/1.1" {
        return Err(PolicyRejection::bad_request(
            "only strict HTTP/1.1 request lines are permitted",
        ));
    }
    if !method.bytes().all(|b| b.is_ascii_uppercase()) {
        return Err(PolicyRejection::bad_request("invalid HTTP method"));
    }

    let (path, query) = parse_and_validate_target(target)?;

    let mut content_length: Option<usize> = None;
    let mut upgrade_val: Option<String> = None;
    let mut connection_upgrade = false;
    let mut ws_key: Option<String> = None;
    let mut ws_version: Option<String> = None;
    let mut ws_protocol: Option<String> = None;
    let mut ws_extensions: Option<String> = None;

    for header_line in lines {
        let Some((raw_name, raw_val)) = header_line.split_once(':') else {
            return Err(PolicyRejection::bad_request("malformed HTTP header"));
        };
        let name = raw_name.trim();
        let val = raw_val.trim();
        if name.is_empty()
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return Err(PolicyRejection::bad_request("invalid HTTP header name"));
        }
        if !val
            .bytes()
            .all(|b| (0x20..=0x7E).contains(&b) || b == b'\t')
        {
            return Err(PolicyRejection::bad_request("invalid HTTP header value"));
        }

        if name.eq_ignore_ascii_case("transfer-encoding") {
            return Err(PolicyRejection::bad_request(
                "Transfer-Encoding is forbidden on helper API proxy",
            ));
        } else if name.eq_ignore_ascii_case("content-length") {
            if content_length.is_some() {
                return Err(PolicyRejection::bad_request(
                    "duplicate Content-Length header",
                ));
            }
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(PolicyRejection::bad_request("invalid Content-Length"));
            }
            let len = val
                .parse::<usize>()
                .map_err(|_| PolicyRejection::bad_request("invalid Content-Length"))?;
            if len > MAX_HTTP_BODY_BYTES {
                return Err(PolicyRejection::payload_too_large());
            }
            content_length = Some(len);
        } else if name.eq_ignore_ascii_case("upgrade") {
            if upgrade_val.is_some() {
                return Err(PolicyRejection::bad_request("duplicate Upgrade header"));
            }
            upgrade_val = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("connection") {
            if val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"))
            {
                connection_upgrade = true;
            }
        } else if name.eq_ignore_ascii_case("sec-websocket-key") {
            if ws_key.is_some() {
                return Err(PolicyRejection::bad_request(
                    "duplicate Sec-WebSocket-Key header",
                ));
            }
            ws_key = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-version") {
            if ws_version.is_some() {
                return Err(PolicyRejection::bad_request(
                    "duplicate Sec-WebSocket-Version header",
                ));
            }
            ws_version = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-protocol") {
            ws_protocol = Some(val.to_string());
        } else if name.eq_ignore_ascii_case("sec-websocket-extensions") {
            ws_extensions = Some(val.to_string());
        }
    }

    let upgrade_ws = match upgrade_val {
        Some(upg) => {
            if !upg.eq_ignore_ascii_case("websocket") || !connection_upgrade {
                return Err(PolicyRejection::bad_request(
                    "unsupported HTTP Upgrade directive",
                ));
            }
            let key = ws_key
                .filter(|k| !k.is_empty())
                .ok_or_else(|| PolicyRejection::bad_request("missing Sec-WebSocket-Key"))?;
            let ver = ws_version
                .filter(|v| v == "13")
                .ok_or_else(|| PolicyRejection::bad_request("unsupported Sec-WebSocket-Version"))?;
            Some(WsUpgradeHeaders {
                key,
                version: ver,
                protocol: ws_protocol,
                extensions: ws_extensions,
            })
        }
        None => None,
    };

    let expected_body = content_length.unwrap_or(0);
    let already_read = &buf[head_end..];
    // Forbid HTTP pipelining (trailing bytes past declared Content-Length on non-WS requests).
    if upgrade_ws.is_none() && already_read.len() > expected_body {
        return Err(PolicyRejection::bad_request(
            "HTTP pipelining is forbidden on helper API proxy",
        ));
    }
    if upgrade_ws.is_some() && (expected_body > 0 || !already_read.is_empty()) {
        return Err(PolicyRejection::bad_request(
            "WebSocket upgrade request must not include a body",
        ));
    }

    let mut body = Vec::with_capacity(expected_body);
    body.extend_from_slice(already_read);
    while body.len() < expected_body {
        let remaining = expected_body - body.len();
        let to_read = remaining.min(chunk.len());
        let n = reader
            .read(&mut chunk[..to_read])
            .await
            .map_err(|_| PolicyRejection::bad_request("failed reading HTTP request body"))?;
        if n == 0 {
            return Err(PolicyRejection::bad_request("unexpected EOF in HTTP body"));
        }
        body.extend_from_slice(&chunk[..n]);
    }

    Ok(ParsedHttpRequest {
        method: method.to_string(),
        target: target.to_string(),
        path,
        query,
        upgrade_ws,
        body,
    })
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    buf.windows(4).position(|w| w == b"\r\n\r\n")
}

fn parse_and_validate_target(target: &str) -> Result<(String, Option<String>), PolicyRejection> {
    if !target.starts_with('/')
        || !target.bytes().all(|b| (0x21..=0x7E).contains(&b))
        || target.contains('#')
        || target.contains('\\')
    {
        return Err(PolicyRejection::bad_request("invalid HTTP request target"));
    }
    let (path, query) = match target.split_once('?') {
        Some((p, q)) => (p, Some(q.to_string())),
        None => (target, None),
    };
    if path.contains("//") {
        return Err(PolicyRejection::bad_request(
            "duplicate slashes forbidden in path",
        ));
    }
    // Validate percent escapes and globally forbid encoded NUL or `\` inside path.
    // Route-specific segment checks in `authorize_request` enforce strict `%2F`/`%2E` rejection
    // everywhere except proxy/group name segments (which still reject dot/traversal segments).
    let bytes = path.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            if i + 2 >= bytes.len() {
                return Err(PolicyRejection::bad_request(
                    "malformed percent escape in path",
                ));
            }
            let hi = from_hex_digit(bytes[i + 1])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let lo = from_hex_digit(bytes[i + 2])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let decoded = (hi << 4) | lo;
            if matches!(decoded, 0x00 | b'\\') {
                return Err(PolicyRejection::forbidden(
                    "encoded NUL or backslash forbidden on helper API proxy",
                ));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    for seg in path.split('/').skip(1) {
        if seg == "." || seg == ".." {
            return Err(PolicyRejection::forbidden(
                "dot path segments forbidden on helper API proxy",
            ));
        }
    }
    Ok((path.to_string(), query))
}

fn validate_strict_segment(seg: &str) -> Result<(), PolicyRejection> {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
        return Err(PolicyRejection::forbidden(
            "dot path segment forbidden on helper API proxy",
        ));
    }
    let bytes = seg.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = from_hex_digit(bytes[i + 1])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let lo = from_hex_digit(bytes[i + 2])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let decoded = (hi << 4) | lo;
            if matches!(decoded, 0x00 | b'/' | b'\\' | b'.') {
                return Err(PolicyRejection::forbidden(
                    "encoded path separator or dot segment forbidden",
                ));
            }
            i += 3;
        } else {
            i += 1;
        }
    }
    Ok(())
}

/// Validates the single proxy or group name segment on `GET /proxies/<seg>/delay`,
/// `GET /group/<seg>/delay`, and `PUT /proxies/<seg>`.
///
/// Permits `%2F` and non-dot-segment `%2E` (real subscriptions frequently include `/` or `.` in
/// node/group names), while rejecting literal `..`, control bytes, `\`, NUL, and any decoded `.`
/// or `..` path component so traversal/smuggling stays strictly forbidden.
fn validate_proxy_name_segment(seg: &str) -> Result<(), PolicyRejection> {
    if seg.is_empty() || seg == "." || seg == ".." || seg.contains("..") {
        return Err(PolicyRejection::forbidden(
            "dot path segment forbidden in proxy name",
        ));
    }
    let bytes = seg.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hi = from_hex_digit(bytes[i + 1])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let lo = from_hex_digit(bytes[i + 2])
                .ok_or_else(|| PolicyRejection::bad_request("malformed percent escape in path"))?;
            let b = (hi << 4) | lo;
            if b < 0x20 || b == 0x7F || b == b'\\' {
                return Err(PolicyRejection::forbidden(
                    "encoded control byte or backslash forbidden in proxy name",
                ));
            }
            decoded.push(b);
            i += 3;
        } else {
            decoded.push(bytes[i]);
            i += 1;
        }
    }
    if decoded.windows(2).any(|w| w == b"..")
        || decoded
            .split(|&b| b == b'/')
            .any(|part| part == b"." || part == b"..")
    {
        return Err(PolicyRejection::forbidden(
            "decoded dot or traversal segment forbidden in proxy name",
        ));
    }
    Ok(())
}

fn from_hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn authorize_request(req: &ParsedHttpRequest) -> Result<ForwardPlan, PolicyRejection> {
    if let Some(ws) = &req.upgrade_ws {
        if req.method != "GET" {
            return Err(PolicyRejection::forbidden(
                "only GET WebSocket upgrades are permitted",
            ));
        }
        let allowed_ws = matches!(
            (req.path.as_str(), req.query.as_deref()),
            ("/traffic" | "/memory", None) | ("/connections" | "/logs", _)
        );
        if !allowed_ws {
            return Err(PolicyRejection::forbidden(
                "WebSocket endpoint is forbidden by meowoo-helper policy",
            ));
        }
        return Ok(ForwardPlan::WebSocket {
            target: req.target.clone(),
            ws: ws.clone(),
        });
    }

    let trimmed_path = req.path.strip_prefix('/').unwrap_or("");
    let segments: Vec<&str> = if trimmed_path.is_empty() {
        Vec::new()
    } else {
        trimmed_path.split('/').collect()
    };

    let require_empty_body = |body: &[u8]| -> Result<(), PolicyRejection> {
        if body.is_empty() {
            Ok(())
        } else {
            Err(PolicyRejection::bad_request(
                "request body is not allowed for this endpoint",
            ))
        }
    };

    match (req.method.as_str(), segments.as_slice()) {
        ("GET", ["version" | "configs" | "proxies" | "statistics" | "rules"])
        | ("GET", ["providers", "rules"])
        | ("GET", ["dns", "stats"])
        | ("DELETE", ["connections"])
        | ("POST", ["cache", "dns" | "fakeip", "flush"])
            if req.query.is_none() =>
        {
            require_empty_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: None,
            })
        }
        ("GET", ["connections"]) | ("GET", ["dns", "results"]) => {
            require_empty_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: None,
            })
        }
        ("GET", ["group" | "proxies", seg, "delay"]) if !seg.is_empty() => {
            validate_proxy_name_segment(seg)?;
            require_empty_body(&req.body)?;
            let canonical_query = validate_delay_query(req.query.as_deref())?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: format!("{}?{canonical_query}", req.path),
                body: None,
            })
        }
        ("DELETE", ["connections", seg]) | ("PUT", ["providers", "rules", seg])
            if !seg.is_empty() && req.query.is_none() =>
        {
            validate_strict_segment(seg)?;
            require_empty_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: None,
            })
        }
        ("PATCH", ["configs"]) if req.query.is_none() => {
            let sanitized = sanitize_patch_configs_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        ("PUT", ["proxies", seg]) if !seg.is_empty() && req.query.is_none() => {
            validate_proxy_name_segment(seg)?;
            let sanitized = sanitize_single_string_field(&req.body, "name")?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        ("PATCH", ["rules", "disable"]) if req.query.is_none() => {
            let sanitized = sanitize_rules_disable_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        ("POST", ["rules", "reorder"]) if req.query.is_none() => {
            let sanitized = sanitize_rules_reorder_body(&req.body)?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        ("POST", ["rules", "append"]) if req.query.is_none() => {
            let sanitized = sanitize_single_string_field(&req.body, "rule")?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        ("POST", ["dns", "query"]) if req.query.is_none() => {
            let sanitized = sanitize_single_string_field(&req.body, "name")?;
            Ok(ForwardPlan::Http {
                method: req.method.clone(),
                target: req.target.clone(),
                body: Some(sanitized),
            })
        }
        _ => Err(PolicyRejection::forbidden(
            "endpoint is forbidden by meowoo-helper policy",
        )),
    }
}

fn percent_decode_query_component(raw: &str) -> Result<String, PolicyRejection> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                if i + 2 >= bytes.len() {
                    return Err(PolicyRejection::bad_request(
                        "malformed percent escape in query parameter",
                    ));
                }
                let hi = from_hex_digit(bytes[i + 1]).ok_or_else(|| {
                    PolicyRejection::bad_request("malformed percent escape in query parameter")
                })?;
                let lo = from_hex_digit(bytes[i + 2]).ok_or_else(|| {
                    PolicyRejection::bad_request("malformed percent escape in query parameter")
                })?;
                let decoded = (hi << 4) | lo;
                if decoded == 0 {
                    return Err(PolicyRejection::bad_request(
                        "NUL byte forbidden in query parameter",
                    ));
                }
                out.push(decoded);
                i += 3;
            }
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out)
        .map_err(|_| PolicyRejection::bad_request("query parameter is not valid UTF-8"))
}

fn validate_delay_query(query: Option<&str>) -> Result<String, PolicyRejection> {
    let Some(raw_q) = query.filter(|q| !q.is_empty()) else {
        return Err(PolicyRejection::bad_request(
            "delay endpoint requires url and timeout query parameters",
        ));
    };

    let mut url_val: Option<String> = None;
    let mut timeout_val: Option<u32> = None;

    for pair in raw_q.split('&') {
        let Some((raw_k, raw_v)) = pair.split_once('=') else {
            return Err(PolicyRejection::bad_request(
                "malformed query parameter on delay endpoint",
            ));
        };
        match raw_k {
            "url" => {
                if url_val.is_some() {
                    return Err(PolicyRejection::bad_request(
                        "duplicate url query parameter on delay endpoint",
                    ));
                }
                let decoded = percent_decode_query_component(raw_v)?;
                if let Err(err) = validate_delay_probe_url(&decoded) {
                    return Err(match err {
                        UrlPolicyError::Forbidden(_) => PolicyRejection::forbidden(
                            "delay probe URL is forbidden by helper policy",
                        ),
                        UrlPolicyError::InvalidSyntax(_) => {
                            PolicyRejection::bad_request("invalid delay probe URL")
                        }
                    });
                }
                url_val = Some(decoded);
            }
            "timeout" => {
                if timeout_val.is_some() {
                    return Err(PolicyRejection::bad_request(
                        "duplicate timeout query parameter on delay endpoint",
                    ));
                }
                if raw_v.is_empty() || !raw_v.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(PolicyRejection::bad_request(
                        "delay timeout must be a positive integer",
                    ));
                }
                let ms = raw_v
                    .parse::<u32>()
                    .map_err(|_| PolicyRejection::bad_request("delay timeout out of range"))?;
                if ms == 0 || ms > MAX_DELAY_TIMEOUT_MS {
                    return Err(PolicyRejection::bad_request(
                        "delay timeout must be within 1..=60000 ms",
                    ));
                }
                timeout_val = Some(ms);
            }
            _ => {
                return Err(PolicyRejection::bad_request(
                    "unknown query parameter on delay endpoint",
                ));
            }
        }
    }

    let Some(url) = url_val else {
        return Err(PolicyRejection::bad_request(
            "delay endpoint requires url query parameter",
        ));
    };
    let Some(timeout) = timeout_val else {
        return Err(PolicyRejection::bad_request(
            "delay endpoint requires timeout query parameter",
        ));
    };

    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("url", &url);
    ser.append_pair("timeout", &timeout.to_string());
    Ok(ser.finish())
}

/// Parses a JSON object while rejecting duplicate keys so parser differentials between helper and
/// upstream `meow` are impossible.
fn parse_json_object_no_dups(body: &[u8]) -> Result<BTreeMap<String, Value>, PolicyRejection> {
    struct StrictObject(BTreeMap<String, Value>);

    impl<'de> serde::Deserialize<'de> for StrictObject {
        fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
        where
            D: Deserializer<'de>,
        {
            struct StrictMapVisitor;
            impl<'de> Visitor<'de> for StrictMapVisitor {
                type Value = StrictObject;
                fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                    f.write_str("a JSON object with unique keys")
                }
                fn visit_map<A: MapAccess<'de>>(
                    self,
                    mut access: A,
                ) -> Result<Self::Value, A::Error> {
                    let mut map = BTreeMap::new();
                    while let Some((k, v)) = access.next_entry::<String, Value>()? {
                        if map.insert(k, v).is_some() {
                            return Err(de::Error::custom("duplicate JSON key"));
                        }
                    }
                    Ok(StrictObject(map))
                }
            }
            deserializer.deserialize_map(StrictMapVisitor)
        }
    }

    serde_json::from_slice::<StrictObject>(body)
        .map(|s| s.0)
        .map_err(|_| PolicyRejection::bad_request("invalid or duplicate-key JSON object"))
}

fn sanitize_patch_configs_body(body: &[u8]) -> Result<Vec<u8>, PolicyRejection> {
    let map = parse_json_object_no_dups(body)?;
    if map.is_empty() {
        return Err(PolicyRejection::bad_request(
            "PATCH /configs requires at least one allowed field",
        ));
    }
    let mut clean: BTreeMap<&'static str, String> = BTreeMap::new();
    for (k, v) in map {
        match k.as_str() {
            "mode" => {
                let Some(raw) = v.as_str() else {
                    return Err(PolicyRejection::bad_request("mode must be a string"));
                };
                let lowered = raw.trim().to_ascii_lowercase();
                if !matches!(lowered.as_str(), "rule" | "global" | "direct") {
                    return Err(PolicyRejection::forbidden("invalid outbound mode"));
                }
                clean.insert("mode", lowered);
            }
            "log-level" => {
                let Some(raw) = v.as_str() else {
                    return Err(PolicyRejection::bad_request("log-level must be a string"));
                };
                let lowered = raw.trim().to_ascii_lowercase();
                if !matches!(
                    lowered.as_str(),
                    "silent" | "error" | "warning" | "info" | "debug"
                ) {
                    return Err(PolicyRejection::forbidden("invalid log-level"));
                }
                clean.insert("log-level", lowered);
            }
            _ => {
                return Err(PolicyRejection::forbidden(
                    "PATCH /configs key is forbidden by meowoo-helper policy",
                ));
            }
        }
    }
    serde_json::to_vec(&clean)
        .map_err(|_| PolicyRejection::bad_request("failed to serialize PATCH /configs"))
}

fn sanitize_single_string_field(
    body: &[u8],
    field: &'static str,
) -> Result<Vec<u8>, PolicyRejection> {
    let map = parse_json_object_no_dups(body)?;
    if map.len() != 1 {
        return Err(PolicyRejection::forbidden(
            "unexpected fields in JSON request body",
        ));
    }
    let Some(val) = map.get(field).and_then(Value::as_str) else {
        return Err(PolicyRejection::bad_request("expected string field"));
    };
    if val.trim().is_empty() {
        return Err(PolicyRejection::bad_request("field must not be empty"));
    }
    let mut clean = BTreeMap::new();
    clean.insert(field, val);
    serde_json::to_vec(&clean)
        .map_err(|_| PolicyRejection::bad_request("failed to serialize JSON body"))
}

fn sanitize_rules_disable_body(body: &[u8]) -> Result<Vec<u8>, PolicyRejection> {
    let map = parse_json_object_no_dups(body)?;
    let mut clean = BTreeMap::new();
    for (k, v) in map {
        if k.is_empty() || !k.bytes().all(|b| b.is_ascii_digit()) {
            return Err(PolicyRejection::bad_request(
                "PATCH /rules/disable keys must be numeric rule indices",
            ));
        }
        let Some(flag) = v.as_bool() else {
            return Err(PolicyRejection::bad_request(
                "PATCH /rules/disable values must be booleans",
            ));
        };
        clean.insert(k, flag);
    }
    serde_json::to_vec(&clean)
        .map_err(|_| PolicyRejection::bad_request("failed to serialize PATCH /rules/disable"))
}

fn sanitize_rules_reorder_body(body: &[u8]) -> Result<Vec<u8>, PolicyRejection> {
    let map = parse_json_object_no_dups(body)?;
    if map.len() != 2 {
        return Err(PolicyRejection::forbidden(
            "POST /rules/reorder requires exactly 'from' and 'to'",
        ));
    }
    let Some(from) = map.get("from").and_then(Value::as_u64) else {
        return Err(PolicyRejection::bad_request(
            "POST /rules/reorder 'from' must be an unsigned integer",
        ));
    };
    let Some(to) = map.get("to").and_then(Value::as_u64) else {
        return Err(PolicyRejection::bad_request(
            "POST /rules/reorder 'to' must be an unsigned integer",
        ));
    };
    serde_json::to_vec(&serde_json::json!({ "from": from, "to": to }))
        .map_err(|_| PolicyRejection::bad_request("failed to serialize POST /rules/reorder"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    async fn parse_raw(raw: &[u8]) -> Result<ParsedHttpRequest, PolicyRejection> {
        let mut cursor = io::Cursor::new(raw);
        read_single_http_request(&mut cursor).await
    }

    #[tokio::test]
    async fn allowlist_blocks_put_configs_subscriptions_listeners_ui_and_disallowed_patch() {
        let forbidden_requests: &[&[u8]] = &[
            b"PUT /configs?force=true HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
            b"PUT /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /api/subscriptions HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
            b"POST /listeners HTTP/1.1\r\nHost: localhost\r\nContent-Length: 2\r\n\r\n{}",
            b"GET /ui HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 18\r\n\r\n{\"allow-lan\":true}",
            b"PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 31\r\n\r\n{\"mode\":\"rule\",\"mixed-port\":80}",
            b"GET /proxies/%2e%2e%2fconfigs HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/../configs HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PUT /proxies/..%2Fconfigs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"PUT /proxies/%2F..%2Fconfigs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"PUT /proxies/%2e%2e%2fconfigs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"PUT /proxies/%2e HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"GET /proxies/foo%2F.%2Fbar/delay HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /group/..%2Fconfigs/delay HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/a%00b/delay HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PUT /proxies/a%5Cb HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"PUT /providers/rules/a%2Fb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PUT /providers/rules/a%2Eb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"DELETE /connections/a%2Fb HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /configs HTTP/1.1\r\nHost: localhost\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: abc\r\nSec-WebSocket-Version: 13\r\n\r\n",
        ];

        for raw in forbidden_requests {
            let res = parse_raw(raw).await.and_then(|req| authorize_request(&req));
            let err = res.expect_err(&format!(
                "request must be rejected: {}",
                String::from_utf8_lossy(raw)
            ));
            assert_eq!(
                err.status,
                403,
                "expected 403 for {}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[tokio::test]
    async fn parser_rejects_smuggling_pipelining_and_duplicate_json_keys() {
        let bad_requests: &[&[u8]] = &[
            b"GET /configs HTTP/1.1\r\nHost: localhost\r\nTransfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
            b"GET /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 0\r\nContent-Length: 0\r\n\r\n",
            b"GET /configs HTTP/1.1\r\nHost: localhost\r\n\r\nPUT /configs HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 33\r\n\r\n{\"mode\":\"rule\",\"mode\":\"global\"}  ",
        ];

        for raw in bad_requests {
            let res = parse_raw(raw).await.and_then(|req| authorize_request(&req));
            let err = res.expect_err("malformed/smuggled request must be rejected");
            assert_eq!(err.status, 400);
        }
    }

    #[tokio::test]
    async fn allowlist_permits_legitimate_core_client_rest_and_ws_routes() {
        let ok_patch = b"PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 39\r\n\r\n{\"mode\":\"Global\",\"log-level\":\"Warning\"}";
        let plan = authorize_request(&parse_raw(ok_patch).await.unwrap()).unwrap();
        match plan {
            ForwardPlan::Http {
                method,
                target,
                body,
            } => {
                assert_eq!(method, "PATCH");
                assert_eq!(target, "/configs");
                assert_eq!(
                    String::from_utf8(body.unwrap()).unwrap(),
                    r#"{"log-level":"warning","mode":"global"}"#
                );
            }
            ForwardPlan::WebSocket { .. } => panic!("expected HTTP plan"),
        }

        let ok_ws = b"GET /connections?interval=1000 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        let ws_plan = authorize_request(&parse_raw(ok_ws).await.unwrap()).unwrap();
        assert!(matches!(ws_plan, ForwardPlan::WebSocket { .. }));

        let ok_rest: &[&[u8]] = &[
            b"GET /version HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /configs HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PUT /proxies/Auto%20-%20Best HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"PUT /proxies/%E8%8A%82%E7%82%B9%20%2F%20%E5%88%86%E7%BB%84%201%2E0 HTTP/1.1\r\nHost: localhost\r\nContent-Length: 16\r\n\r\n{\"name\":\"JP-01\"}",
            b"GET /group/Auto/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /group/HK%200%2E5x%20%2F%20IEPL/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/%E6%B5%81%E9%87%8F%EF%BC%9A10.5G%20%2F%20100G/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /statistics HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /connections HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"DELETE /connections HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"DELETE /connections/conn-1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /rules HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PATCH /rules/disable HTTP/1.1\r\nHost: localhost\r\nContent-Length: 10\r\n\r\n{\"0\":true}",
            b"POST /rules/reorder HTTP/1.1\r\nHost: localhost\r\nContent-Length: 17\r\n\r\n{\"from\":1,\"to\":0}",
            b"POST /rules/append HTTP/1.1\r\nHost: localhost\r\nContent-Length: 31\r\n\r\n{\"rule\":\"DOMAIN,a.test,DIRECT\"}",
            b"GET /providers/rules HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"PUT /providers/rules/reject HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"POST /dns/query HTTP/1.1\r\nHost: localhost\r\nContent-Length: 23\r\n\r\n{\"name\":\"example.com\"} ",
            b"GET /dns/results?limit=50 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /dns/stats HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"POST /cache/dns/flush HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"POST /cache/fakeip/flush HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ];
        for raw in ok_rest {
            assert!(
                authorize_request(&parse_raw(raw).await.unwrap()).is_ok(),
                "expected allowed route for {}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[tokio::test]
    async fn delay_endpoints_enforce_query_allowlist_ssrf_guard_and_timeout_bounds() {
        let forbidden_delay: &[&[u8]] = &[
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F127.0.0.1%3A8080%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /group/Auto/delay?url=http%3A%2F%2Flocalhost%2Fadmin&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F169.254.169.254%2Flatest%2Fmeta-data%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F10.0.0.1%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F192.168.1.1%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F%5B%3A%3A1%5D%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F%5Bfc00%3A%3A1%5D%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F%5Bfe80%3A%3A1%5D%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=http%3A%2F%2F0.0.0.0%2F&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=file%3A%2F%2F%2Fetc%2Fpasswd&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ];
        for raw in forbidden_delay {
            let err = parse_raw(raw)
                .await
                .and_then(|req| authorize_request(&req))
                .expect_err("SSRF delay URL must be rejected");
            assert_eq!(
                err.status,
                403,
                "expected 403 for {}",
                String::from_utf8_lossy(raw)
            );
        }

        let bad_delay: &[&[u8]] = &[
            b"GET /proxies/JP-01/delay HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com%2Fgenerate_204 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=0 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=60001 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=abc HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000&extra=1 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&url=https%3A%2F%2Fexample.com&timeout=5000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
            b"GET /proxies/JP-01/delay?url=https%3A%2F%2Fwww.gstatic.com&timeout=5000&timeout=1000 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        ];
        for raw in bad_delay {
            let err = parse_raw(raw)
                .await
                .and_then(|req| authorize_request(&req))
                .expect_err("malformed delay query must be rejected");
            assert_eq!(
                err.status,
                400,
                "expected 400 for {}",
                String::from_utf8_lossy(raw)
            );
        }
    }

    #[tokio::test]
    async fn forward_websocket_bounds_non_101_error_body_and_closes() {
        let (mut client_peer, mut client_proxy) = tokio::io::duplex(256 * 1024);
        let (mut upstream_proxy, mut upstream_peer) = tokio::io::duplex(256 * 1024);
        let ws = WsUpgradeHeaders {
            key: "dGhlIHNhbXBsZSBub25jZQ==".into(),
            version: "13".into(),
            protocol: None,
            extensions: None,
        };
        let cancel = CancellationToken::new();

        let upstream_task = tokio::spawn(async move {
            let mut req_buf = [0u8; 1024];
            let _ = upstream_peer.read(&mut req_buf).await;
            let header = b"HTTP/1.1 500 Internal Server Error\r\nContent-Type: text/plain\r\n\r\n";
            let _ = upstream_peer.write_all(header).await;
            let oversized = vec![b'X'; 192 * 1024];
            let _ = upstream_peer.write_all(&oversized).await;
            let _ = upstream_peer.flush().await;
            tokio::time::sleep(Duration::from_secs(10)).await;
        });

        let client_reader = tokio::spawn(async move {
            let mut got = Vec::new();
            let _ = client_peer.read_to_end(&mut got).await;
            got
        });

        tokio::time::timeout(
            Duration::from_secs(3),
            forward_websocket(
                &mut client_proxy,
                &mut upstream_proxy,
                "sec",
                "/logs",
                &ws,
                &cancel,
            ),
        )
        .await
        .expect("non-101 forward must not hang")
        .expect("non-101 forward ok");
        drop(client_proxy);

        let received = client_reader.await.expect("client read");
        let head_end = find_crlf_crlf(&received).expect("response head") + 4;
        let body_len = received.len() - head_end;
        assert_eq!(
            body_len, MAX_WS_ERROR_BODY_BYTES,
            "non-101 body must be capped at {MAX_WS_ERROR_BODY_BYTES} bytes, got {body_len}"
        );
        upstream_task.abort();
    }
}
