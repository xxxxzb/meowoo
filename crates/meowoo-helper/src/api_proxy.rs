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

use std::borrow::Cow;
use std::fmt::Write as _;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use meowoo_helper_proto::config_policy::{normalize_runtime_option, parse_json_object_no_dups};
use meowoo_helper_proto::{MAX_DELAY_TIMEOUT_MS, UrlPolicyError, validate_delay_probe_url};
use serde_json::Value;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::sync::RwLock;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::{timed_io, write_frame};

const MAX_HTTP_HEAD_BYTES: usize = 16 * 1024;
const MAX_HTTP_BODY_BYTES: usize = 256 * 1024;
pub(super) const MAX_CONCURRENT_API_CONNS: usize = 64;
const MAX_WS_ERROR_BODY_BYTES: usize = 64 * 1024;
const HEAD_READ_TIMEOUT: Duration = Duration::from_secs(10);
const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const UPSTREAM_WRITE_TIMEOUT: Duration = Duration::from_secs(10);
const ERROR_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
const HTTP_FORWARD_TIMEOUT: Duration = Duration::from_secs(70);
const WS_NON_101_BODY_TIMEOUT: Duration = Duration::from_secs(5);

pub type SharedApiTarget = Arc<RwLock<Option<Arc<InternalApiTarget>>>>;

#[derive(PartialEq, Eq)]
pub struct InternalApiTarget {
    pub socket_path: PathBuf,
    pub secret: String,
}

#[derive(Debug)]
struct ForwardPlan {
    head: String,
    body: Option<Vec<u8>>,
    websocket: bool,
}

#[derive(Debug, serde::Serialize)]
struct PolicyRejection {
    #[serde(skip)]
    status: u16,
    message: &'static str,
}

type PolicyResult<T> = Result<T, PolicyRejection>;

fn reject(status: u16, message: &'static str) -> PolicyRejection {
    PolicyRejection { status, message }
}

fn bad_request(message: &'static str) -> PolicyRejection {
    reject(400, message)
}

fn forbidden(message: &'static str) -> PolicyRejection {
    reject(403, message)
}

impl PolicyRejection {
    fn reject_if(self, condition: bool) -> PolicyResult<()> {
        (!condition).then_some(()).ok_or(self)
    }
}

pub(super) async fn reject_peer(stream: &mut tokio::net::UnixStream) {
    let _ = write_json_error(stream, forbidden("unauthorized unix socket peer")).await;
}

pub(super) async fn handle_client_connection(
    mut client: tokio::net::UnixStream,
    target: SharedApiTarget,
    cancel: CancellationToken,
) {
    let prepare = async {
        let plan = timeout(HEAD_READ_TIMEOUT, read_single_http_request(&mut client))
            .await
            .map_err(|_| reject(408, "timed out reading HTTP request"))??;
        let target = target
            .read()
            .await
            .clone()
            .ok_or_else(|| reject(503, "supervised meow core is not running"))?;
        let connect = meowoo_core_client::connect_control_socket(&target.socket_path);
        let upstream = timed_io(UPSTREAM_CONNECT_TIMEOUT, connect)
            .await
            .map_err(|_| reject(503, "internal meow control socket unavailable"))?;
        Ok((plan, target, upstream))
    };
    let Some(prepared) = cancel.run_until_cancelled(prepare).await else {
        return;
    };
    let result = match prepared {
        Ok((plan, target, mut upstream)) => {
            forward(&mut client, &mut upstream, &target.secret, plan, &cancel).await
        }
        Err(error) => write_json_error(&mut client, error).await,
    };
    if let Err(e) = result {
        debug!(error = %e, "helper API proxy forward ended");
    }
}

async fn forward(
    client: &mut (impl AsyncRead + AsyncWrite + Unpin),
    upstream: &mut (impl AsyncRead + AsyncWrite + Unpin),
    secret: &str,
    mut plan: ForwardPlan,
    cancel: &CancellationToken,
) -> io::Result<()> {
    plan.head.push_str("Authorization: Bearer ");
    plan.head.push_str(secret);
    plan.head.push_str("\r\n\r\n");
    let parts = [
        plan.head.as_bytes(),
        plan.body.as_deref().unwrap_or_default(),
    ];
    timed_io(UPSTREAM_WRITE_TIMEOUT, write_frame(upstream, &parts)).await?;
    let websocket = plan.websocket;
    drop(plan);
    if !websocket {
        return copy_response(client, upstream, HTTP_FORWARD_TIMEOUT, cancel).await;
    }
    let mut resp_buf = Vec::with_capacity(512);
    let read = read_head::<2048, _>(upstream, &mut resp_buf, HeadLimit::Upstream);
    let handshake = timeout(HEAD_READ_TIMEOUT, read);
    let Some(result) = cancel.run_until_cancelled(handshake).await else {
        return Ok(());
    };
    let mut reject_handshake =
        async |status, message| write_json_error(client, reject(status, message)).await;
    let head_end = match result {
        Ok(Ok(end)) => end,
        Ok(Err(HeadError::Io(e))) => return Err(e),
        Err(_) => return reject_handshake(504, "upstream WebSocket handshake timed out").await,
        Ok(Err(HeadError::TooLarge)) => {
            return reject_handshake(502, "upstream WebSocket handshake head too large").await;
        }
        Ok(Err(HeadError::Closed)) => {
            return reject_handshake(
                502,
                "upstream closed connection before WebSocket handshake completed",
            )
            .await;
        }
    };
    let upgraded = resp_buf[..head_end]
        .split(|&b| b == b'\r')
        .next()
        .and_then(|s| std::str::from_utf8(s).ok())
        .is_some_and(|line| line.starts_with("HTTP/1.1 101 "));

    // The final read can contain the first frame or part of an error body.
    if !upgraded {
        resp_buf.truncate(head_end + MAX_WS_ERROR_BODY_BYTES);
    }
    timed_io(ERROR_WRITE_TIMEOUT, write_frame(client, &[&resp_buf])).await?;
    let sent = resp_buf.len() - head_end;
    drop(resp_buf);
    if upgraded {
        let tunnel = tokio::io::copy_bidirectional(client, upstream);
        let _ = cancel.run_until_cancelled(tunnel).await;
    } else {
        let mut limited = upstream.take((MAX_WS_ERROR_BODY_BYTES - sent) as u64);
        let _ = copy_response(client, &mut limited, WS_NON_101_BODY_TIMEOUT, cancel).await;
    }
    Ok(())
}

async fn copy_response(
    client: &mut (impl AsyncWrite + Unpin),
    upstream: &mut (impl AsyncRead + Unpin),
    budget: Duration,
    cancel: &CancellationToken,
) -> io::Result<()> {
    let copy = tokio::io::copy(upstream, client);
    let result = cancel.run_until_cancelled(timed_io(budget, copy)).await;
    let _ = timeout(ERROR_WRITE_TIMEOUT, client.shutdown()).await;
    result.transpose().map(drop)
}

async fn write_json_error(
    writer: &mut (impl AsyncWrite + Unpin),
    error: PolicyRejection,
) -> io::Result<()> {
    let status = error.status;
    let reason = match status {
        400 => "Bad Request",
        403 => "Forbidden",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    };
    let body = serde_json::to_string(&error)?;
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
        write_frame(writer, &[resp.as_bytes()]).await?;
        let _ = writer.shutdown().await;
        Ok(())
    };
    timeout(ERROR_WRITE_TIMEOUT, write_fut)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "error response write timed out"))?
}

#[derive(Debug)]
enum HeadError {
    TooLarge,
    Closed,
    Io(io::Error),
}

#[derive(Clone, Copy)]
enum HeadLimit {
    Request,
    // Match the core handshake reader: accept a terminator in the last bounded read.
    Upstream,
}

async fn read_head<const N: usize, R: AsyncRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    limit: HeadLimit,
) -> Result<usize, HeadError> {
    let mut chunk = [0; N];
    while buf.len() < MAX_HTTP_HEAD_BYTES {
        let start = buf.len().saturating_sub(3);
        let n = reader.read(&mut chunk).await.map_err(HeadError::Io)?;
        if n == 0 {
            return Err(HeadError::Closed);
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_crlf_crlf(&buf[start..]) {
            let end = start + pos + 4;
            return (end <= MAX_HTTP_HEAD_BYTES || matches!(limit, HeadLimit::Upstream))
                .then_some(end)
                .ok_or(HeadError::TooLarge);
        }
    }
    Err(HeadError::TooLarge)
}

async fn read_single_http_request<R: AsyncRead + Unpin>(
    reader: &mut R,
) -> PolicyResult<ForwardPlan> {
    let mut buf = Vec::with_capacity(1024);
    let head_end = read_head::<4096, _>(reader, &mut buf, HeadLimit::Request)
        .await
        .map_err(|e| {
            bad_request(match e {
                HeadError::TooLarge => "HTTP request head too large",
                HeadError::Io(_) => "failed reading HTTP request",
                HeadError::Closed => "unexpected EOF in HTTP head",
            })
        })?;
    let head = std::str::from_utf8(&buf[..head_end - 4])
        .map_err(|_| bad_request("HTTP head is not valid UTF-8"))?;
    let mut lines = head.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().splitn(3, ' ');
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    bad_request("invalid HTTP method")
        .reject_if(method.is_empty() || !method.bytes().all(|b| b.is_ascii_uppercase()))?;
    bad_request("only strict HTTP/1.1 request lines are permitted")
        .reject_if(parts.next() != Some("HTTP/1.1"))?;
    let (path, query) = validate_target(target)?;
    let mut content_length: Option<usize> = None;
    let mut upgrade_val = None;
    let mut connection_upgrade = false;
    let mut ws_key = None;
    let mut ws_version = None;
    let mut ws_protocol = None;
    let mut ws_extensions = None;

    for header_line in lines {
        bad_request("bare CR/LF or NUL forbidden in HTTP head")
            .reject_if(memchr::memchr3(b'\r', b'\n', 0, header_line.as_bytes()).is_some())?;
        let (name, val) = header_line
            .split_once(':')
            .ok_or_else(|| bad_request("malformed HTTP header"))?;
        let (name, val) = (name.trim(), val.trim());
        let token = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
        bad_request("invalid HTTP header name")
            .reject_if(name.is_empty() || !name.bytes().all(token))?;
        let visible = |b| matches!(b, b' '..=b'~' | b'\t');
        bad_request("invalid HTTP header value").reject_if(!val.bytes().all(visible))?;

        let named = |key| name.eq_ignore_ascii_case(key);
        bad_request("Transfer-Encoding is forbidden on helper API proxy")
            .reject_if(named("transfer-encoding"))?;
        if named("content-length") {
            bad_request("duplicate Content-Length header").reject_if(content_length.is_some())?;
            let len = digits(val, "invalid Content-Length")?
                .parse::<usize>()
                .map_err(|_| bad_request("invalid Content-Length"))?;
            reject(413, "request body exceeds helper API proxy limit")
                .reject_if(len > MAX_HTTP_BODY_BYTES)?;
            content_length = Some(len);
        } else if named("connection") {
            connection_upgrade |= val
                .split(',')
                .any(|tok| tok.trim().eq_ignore_ascii_case("upgrade"));
        } else if named("sec-websocket-protocol") {
            ws_protocol = Some(val);
        } else if named("sec-websocket-extensions") {
            ws_extensions = Some(val);
        } else {
            let (slot, duplicate) = if named("upgrade") {
                (&mut upgrade_val, "duplicate Upgrade header")
            } else if named("sec-websocket-key") {
                (&mut ws_key, "duplicate Sec-WebSocket-Key header")
            } else if named("sec-websocket-version") {
                (&mut ws_version, "duplicate Sec-WebSocket-Version header")
            } else {
                continue;
            };
            bad_request(duplicate).reject_if(slot.replace(val).is_some())?;
        }
    }

    let expected = content_length.unwrap_or(0);
    let tail = &buf[head_end..];
    let mut plan = ForwardPlan {
        head: String::new(),
        body: None,
        websocket: upgrade_val.is_some(),
    };
    if let Some(upgrade) = upgrade_val {
        bad_request("unsupported HTTP Upgrade directive")
            .reject_if(!upgrade.eq_ignore_ascii_case("websocket") || !connection_upgrade)?;
        let key = ws_key
            .filter(|k| !k.is_empty())
            .ok_or_else(|| bad_request("missing Sec-WebSocket-Key"))?;
        bad_request("unsupported Sec-WebSocket-Version").reject_if(ws_version != Some("13"))?;
        bad_request("WebSocket upgrade request must not include a body")
            .reject_if(expected > 0 || !tail.is_empty())?;
        forbidden("only GET WebSocket upgrades are permitted").reject_if(method != "GET")?;
        forbidden("WebSocket endpoint is forbidden by meowoo-helper policy").reject_if(
            !matches!(
                (path, query),
                ("/traffic" | "/memory", None) | ("/connections" | "/logs", _)
            ),
        )?;
        plan.head = format!(
            "GET {target} HTTP/1.1\r\n\
             Host: localhost\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Key: {key}\r\n\
             Sec-WebSocket-Version: 13\r\n"
        );
        if let Some(proto) = ws_protocol {
            let _ = write!(plan.head, "Sec-WebSocket-Protocol: {proto}\r\n");
        }
        if let Some(ext) = ws_extensions {
            let _ = write!(plan.head, "Sec-WebSocket-Extensions: {ext}\r\n");
        }
        return Ok(plan);
    }

    bad_request("HTTP pipelining is forbidden on helper API proxy")
        .reject_if(tail.len() > expected)?;
    let mut body = Cow::Borrowed(tail);
    if tail.len() < expected {
        let mut bytes = vec![0; expected];
        bytes[..tail.len()].copy_from_slice(tail);
        reader
            .read_exact(&mut bytes[tail.len()..])
            .await
            .map_err(|e| match e.kind() {
                io::ErrorKind::UnexpectedEof => bad_request("unexpected EOF in HTTP body"),
                _ => bad_request("failed reading HTTP request body"),
            })?;
        body = Cow::Owned(bytes);
    }
    let action = authorize_http(method, path, query, &body).inspect_err(|rej| {
        debug!(
            method,
            path,
            status = rej.status,
            reason = rej.message,
            "blocked disallowed request on helper API proxy"
        );
    })?;
    let has_length = matches!(method, "POST" | "PUT" | "PATCH");
    let overhead = if has_length { 200 } else { 144 }; // REST headers including the bearer line
    if let HttpAction::Delay(query) = &action {
        plan.head
            .reserve_exact(method.len() + path.len() + query.len() + 1 + overhead);
        let _ = write!(plan.head, "{method} {path}?{query}");
    } else {
        plan.head
            .reserve_exact(method.len() + target.len() + overhead);
        plan.head.push_str(method);
        plan.head.push(' ');
        plan.head.push_str(target);
    }
    plan.head
        .push_str(" HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
    if let HttpAction::Json(bytes) = action {
        let _ = write!(
            plan.head,
            "Content-Type: application/json\r\nContent-Length: {}\r\n",
            bytes.len()
        );
        plan.body = Some(bytes);
    } else if has_length {
        plan.head.push_str("Content-Length: 0\r\n");
    }
    Ok(plan)
}

fn find_crlf_crlf(buf: &[u8]) -> Option<usize> {
    static TERMINATOR: std::sync::LazyLock<memchr::memmem::Finder<'static>> =
        std::sync::LazyLock::new(|| memchr::memmem::Finder::new(b"\r\n\r\n"));
    TERMINATOR.find(buf)
}

fn validate_target(target: &str) -> PolicyResult<(&str, Option<&str>)> {
    bad_request("invalid HTTP request target").reject_if(
        !target.starts_with('/')
            || !target.bytes().all(|b| (0x21..=0x7E).contains(&b))
            || memchr::memchr2(b'#', b'\\', target.as_bytes()).is_some(),
    )?;
    let (path, query) = target
        .split_once('?')
        .map_or((target, None), |(p, q)| (p, Some(q)));
    bad_request("duplicate slashes forbidden in path").reject_if(path.contains("//"))?;
    // Validate percent escapes and globally forbid encoded NUL or `\` inside path.
    // Route-specific segment checks in `authorize_http` enforce strict `%2F`/`%2E` rejection
    // everywhere except proxy/group name segments (which still reject dot/traversal segments).
    scan_escapes(path.as_bytes(), BAD_PATH_ESCAPE, |_, byte| {
        forbidden("encoded NUL or backslash forbidden on helper API proxy")
            .reject_if(matches!(byte, 0 | b'\\'))
    })?;
    forbidden("dot path segments forbidden on helper API proxy")
        .reject_if(path.contains('.') && path.split('/').any(|part| matches!(part, "." | "..")))?;
    Ok((path, query))
}

fn validate_strict_segment(seg: &str) -> PolicyResult<()> {
    forbidden("dot path segment forbidden on helper API proxy")
        .reject_if(seg.is_empty() || seg == "." || seg.contains(".."))?;
    scan_escapes(seg.as_bytes(), BAD_PATH_ESCAPE, |_, byte| {
        forbidden("encoded path separator or dot segment forbidden")
            .reject_if(byte.is_ascii_control() || matches!(byte, b'/' | b'\\' | b'.'))
    })
    .map(drop)
}

/// Validates the single proxy or group name segment on `GET /proxies/<seg>/delay`,
/// `GET /group/<seg>/delay`, and `PUT /proxies/<seg>`.
///
/// Permits `%2F` and non-dot-segment `%2E` (real subscriptions frequently include `/` or `.` in
/// node/group names), while rejecting literal `..`, control bytes, `\`, NUL, and any decoded `.`
/// or `..` path component so traversal/smuggling stays strictly forbidden.
fn validate_proxy_name_segment(seg: &str) -> PolicyResult<()> {
    let decoded = percent_decode(seg, false)?;
    forbidden("encoded control byte or backslash forbidden in proxy name")
        .reject_if(decoded.iter().any(|b| b.is_ascii_control() || *b == b'\\'))?;
    forbidden("decoded dot or traversal segment forbidden in proxy name").reject_if(
        decoded.is_empty()
            || (decoded.contains(&b'.')
                && (memchr::memmem::find(&decoded, b"..").is_some()
                    || decoded.split(|&b| b == b'/').any(|part| part == b"."))),
    )
}

const BAD_PATH_ESCAPE: &str = "malformed percent escape in path";

fn percent_byte(part: &[u8], message: &'static str) -> PolicyResult<u8> {
    let invalid = || bad_request(message);
    let &[a, b] = part.first_chunk().ok_or_else(invalid)?;
    let digit = |b| char::from(b).to_digit(16).ok_or_else(invalid);
    Ok(((digit(a)? << 4) | digit(b)?) as u8)
}

// Visit each literal prefix and its decoded byte, then return the unescaped suffix.
fn scan_escapes<'a>(
    mut bytes: &'a [u8],
    message: &'static str,
    mut visit: impl FnMut(&[u8], u8) -> PolicyResult<()>,
) -> PolicyResult<&'a [u8]> {
    while let Some(n) = bytes
        .strip_prefix(b"%")
        .map(|_| 0)
        .or_else(|| memchr::memchr(b'%', bytes))
    {
        let byte = percent_byte(&bytes[n + 1..], message)?;
        visit(&bytes[..n], byte)?;
        bytes = &bytes[n + 3..];
    }
    Ok(bytes)
}

fn percent_decode(raw: &str, query: bool) -> PolicyResult<Cow<'_, [u8]>> {
    let bytes = raw.as_bytes();
    let (escaped, message) = if query {
        (
            memchr::memchr2(b'%', b'+', bytes),
            "malformed percent escape in query parameter",
        )
    } else {
        (memchr::memchr(b'%', bytes), BAD_PATH_ESCAPE)
    };
    let Some(start) = escaped else {
        return Ok(Cow::Borrowed(bytes));
    };
    let mut out = Vec::with_capacity(bytes.len());
    let literal = |&b: &u8| if query && b == b'+' { b' ' } else { b };
    out.extend_from_slice(&bytes[..start]);
    let tail = scan_escapes(&bytes[start..], message, |prefix, byte| {
        if !prefix.is_empty() {
            out.extend(prefix.iter().map(literal));
        }
        out.push(byte);
        Ok(())
    })?;
    out.extend(tail.iter().map(literal));
    Ok(Cow::Owned(out))
}

enum HttpAction {
    Empty,
    Delay(String),
    Json(Vec<u8>),
}

fn authorize_http(
    method: &str,
    path: &str,
    query: Option<&str>,
    body: &[u8],
) -> PolicyResult<HttpAction> {
    let blocked = || forbidden("endpoint is forbidden by meowoo-helper policy");
    let mut segments = [""; 3];
    let mut count = 0;
    for seg in path.split('/').skip(1) {
        *segments.get_mut(count).ok_or_else(blocked)? = seg;
        count += 1;
    }
    let empty = || {
        body.is_empty()
            .then_some(HttpAction::Empty)
            .ok_or_else(|| bad_request("request body is not allowed for this endpoint"))
    };
    let schema = match (method, &segments[..count], query) {
        ("GET", ["version" | "configs" | "proxies" | "statistics" | "rules"], None)
        | ("GET", ["providers", "rules"] | ["dns", "stats"], None)
        | ("DELETE", ["connections"], None)
        | ("POST", ["cache", "dns" | "fakeip", "flush"], None)
        | ("GET", ["connections"] | ["dns", "results"], _) => return empty(),
        ("GET", ["group" | "proxies", seg, "delay"], _) => {
            validate_proxy_name_segment(seg)?;
            empty()?;
            return validate_delay_query(query).map(HttpAction::Delay);
        }
        ("DELETE", ["connections", seg], None) | ("PUT", ["providers", "rules", seg], None) => {
            validate_strict_segment(seg)?;
            return empty();
        }
        ("PUT", ["proxies", seg], None) => {
            validate_proxy_name_segment(seg)?;
            JsonBody::Text("name")
        }
        ("PATCH", ["configs"], None) => JsonBody::Configs,
        ("PATCH", ["rules", "disable"], None) => JsonBody::Disable,
        ("POST", ["rules", "reorder"], None) => JsonBody::Reorder,
        ("POST", ["rules", "append"], None) => JsonBody::Text("rule"),
        ("POST", ["dns", "query"], None) => JsonBody::Text("name"),
        _ => return Err(blocked()),
    };
    sanitize_json(schema, body).map(HttpAction::Json)
}

fn percent_decode_query_component(raw: &str) -> PolicyResult<Cow<'_, str>> {
    let out = percent_decode(raw, true)?;
    bad_request("NUL byte forbidden in query parameter").reject_if(out.contains(&0))?;
    match out {
        Cow::Borrowed(_) => Ok(Cow::Borrowed(raw)),
        Cow::Owned(bytes) => String::from_utf8(bytes)
            .map(Cow::Owned)
            .map_err(|_| bad_request("query parameter is not valid UTF-8")),
    }
}

fn digits<'a>(raw: &'a str, invalid: &'static str) -> PolicyResult<&'a str> {
    bad_request(invalid).reject_if(!raw.bytes().all(|b| b.is_ascii_digit()))?;
    Ok(raw)
}

fn validate_delay_query(query: Option<&str>) -> PolicyResult<String> {
    let missing = || bad_request("delay endpoint requires url and timeout query parameters");
    let mut url = None;
    let mut timeout_ms = None;
    for pair in query.ok_or_else(missing)?.split('&') {
        let (key, value) = pair
            .split_once('=')
            .ok_or_else(|| bad_request("malformed query parameter on delay endpoint"))?;
        match key {
            "url" if url.is_none() => {
                let decoded = percent_decode_query_component(value)?;
                validate_delay_probe_url(&decoded).map_err(|err| match err {
                    UrlPolicyError::Forbidden(_) => {
                        forbidden("delay probe URL is forbidden by helper policy")
                    }
                    UrlPolicyError::InvalidSyntax(_) => bad_request("invalid delay probe URL"),
                })?;
                url = Some(decoded);
            }
            "timeout" if timeout_ms.is_none() => {
                timeout_ms = Some(
                    digits(value, "delay timeout must be a positive integer")?
                        .parse::<u32>()
                        .ok()
                        .filter(|ms| (1..=MAX_DELAY_TIMEOUT_MS).contains(ms))
                        .ok_or_else(|| bad_request("delay timeout must be within 1..=60000 ms"))?,
                );
            }
            _ => {
                return Err(bad_request(
                    "unknown or duplicate query parameter on delay endpoint",
                ));
            }
        }
    }
    let (url, ms) = url.zip(timeout_ms).ok_or_else(missing)?;
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    ser.append_pair("url", &url);
    ser.append_pair("timeout", &ms.to_string());
    Ok(ser.finish())
}

enum JsonBody {
    Configs,
    Text(&'static str),
    Disable,
    Reorder,
}

fn sanitize_json(schema: JsonBody, body: &[u8]) -> PolicyResult<Vec<u8>> {
    let mut map = parse_json_object_no_dups(body)
        .map_err(|_| bad_request("invalid or duplicate-key JSON object"))?;
    match schema {
        JsonBody::Configs => {
            bad_request("PATCH /configs requires at least one allowed field")
                .reject_if(map.is_empty())?;
            for (key, value) in &mut map {
                let (wrong_type, invalid) = match key.as_str() {
                    "mode" => ("mode must be a string", "invalid outbound mode"),
                    "log-level" => ("log-level must be a string", "invalid log-level"),
                    _ => {
                        return Err(forbidden(
                            "PATCH /configs key is forbidden by meowoo-helper policy",
                        ));
                    }
                };
                let Value::String(s) = value else {
                    return Err(bad_request(wrong_type));
                };
                normalize_runtime_option(key, s).map_err(|_| forbidden(invalid))?;
            }
        }
        JsonBody::Text(field) => {
            forbidden("unexpected fields in JSON request body").reject_if(map.len() != 1)?;
            let Some(s) = map.get(field).and_then(Value::as_str) else {
                return Err(bad_request("expected string field"));
            };
            bad_request("field must not be empty").reject_if(s.trim().is_empty())?;
        }
        JsonBody::Disable => {
            for (key, value) in &map {
                bad_request("PATCH /rules/disable keys must be numeric rule indices")
                    .reject_if(key.is_empty() || !key.bytes().all(|b| b.is_ascii_digit()))?;
                bad_request("PATCH /rules/disable values must be booleans")
                    .reject_if(!value.is_boolean())?;
            }
        }
        JsonBody::Reorder => {
            forbidden("POST /rules/reorder requires exactly 'from' and 'to'")
                .reject_if(map.len() != 2)?;
            for key in ["from", "to"] {
                bad_request("POST /rules/reorder indices must be unsigned integers")
                    .reject_if(!map.get(key).is_some_and(Value::is_u64))?;
            }
        }
    }
    serde_json::to_vec(&map).map_err(|_| bad_request("failed to serialize JSON body"))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn escaped_segments_keep_error_precedence_and_route_specific_rules() {
        for (target, status, message) in [
            (
                "/%00%GG",
                403,
                "encoded NUL or backslash forbidden on helper API proxy",
            ),
            ("/a%2%%00", 400, BAD_PATH_ESCAPE),
            ("/a%00//b", 400, "duplicate slashes forbidden in path"),
            ("/..%61/%", 400, BAD_PATH_ESCAPE),
            (
                "/./x%5c",
                403,
                "encoded NUL or backslash forbidden on helper API proxy",
            ),
            (
                "/a%20/..",
                403,
                "dot path segments forbidden on helper API proxy",
            ),
        ] {
            let err = validate_target(target).unwrap_err();
            assert_eq!((err.status, err.message), (status, message), "{target}");
        }
        for byte in 0..=255u8 {
            let seg = format!("node%41%{byte:02X}%42end");
            let target = format!("/proxies/{seg}?url=%00");
            let globally_safe = !matches!(byte, 0 | b'\\');
            let allowed = !byte.is_ascii_control() && byte != b'\\';
            assert_eq!(validate_target(&target).is_ok(), globally_safe, "{seg}");
            assert_eq!(validate_proxy_name_segment(&seg).is_ok(), allowed, "{seg}");
            assert_eq!(
                validate_strict_segment(&seg).is_ok(),
                allowed && !matches!(byte, b'/' | b'.'),
                "{seg}"
            );
        }
    }

    #[test]
    fn percent_escape_matches_strict_hex_for_every_byte_pair() {
        for hi in 0..=255u8 {
            for lo in 0..=255u8 {
                let expected = if hi.is_ascii_hexdigit() && lo.is_ascii_hexdigit() {
                    let pair = [hi, lo];
                    Some(u8::from_str_radix(std::str::from_utf8(&pair).unwrap(), 16).unwrap())
                } else {
                    None
                };
                assert_eq!(
                    percent_byte(&[hi, lo], BAD_PATH_ESCAPE).ok(),
                    expected,
                    "{hi} {lo}"
                );
            }
        }
    }

    #[test]
    fn percent_decoder_distinguishes_path_and_query_without_rescanning_decoded_bytes() {
        for raw in [
            "%2B+%20",
            "abc%2fxyz",
            "©%41+%25",
            "%252E",
            "%2F+%2B",
            "a++b",
            "%00",
            "unescaped",
        ] {
            for query in [true, false] {
                let mut expected = Vec::new();
                for (i, part) in raw.split('%').enumerate() {
                    let literal = if i == 0 {
                        part
                    } else {
                        expected.push(u8::from_str_radix(&part[..2], 16).unwrap());
                        &part[2..]
                    };
                    expected.extend(
                        literal
                            .bytes()
                            .map(|b| if query && b == b'+' { b' ' } else { b }),
                    );
                }
                assert_eq!(percent_decode(raw, query).unwrap().as_ref(), expected);
            }
        }
        assert!(matches!(
            percent_decode_query_component("plain"),
            Ok(Cow::Borrowed("plain"))
        ));
        for raw in ["%", "%a", "%+1", "%xz", "%%41", "%ff", "%00", "%中"] {
            assert_eq!(percent_decode_query_component(raw).unwrap_err().status, 400);
        }
    }

    #[test]
    fn head_terminator_scan_is_byte_exact_even_with_binary_tails_and_dense_cr() {
        for len in 0..256 {
            for byte in [b'x', b'\n', b'\r', 0xff] {
                let mut buf = vec![byte; len];
                buf.extend_from_slice(b"\r\nx\r\n\r\n\xff\x00\r\n\r\n");
                assert_eq!(find_crlf_crlf(&buf), Some(len + 3));
                buf.truncate(len + 6);
                assert_eq!(find_crlf_crlf(&buf), None);
            }
        }
    }

    async fn parse_raw(raw: &[u8]) -> PolicyResult<ForwardPlan> {
        let mut cursor = io::Cursor::new(raw);
        read_single_http_request(&mut cursor).await
    }

    #[tokio::test]
    async fn split_body_obeys_the_same_length_cap_and_sanitization_as_buffered_input() {
        let body = br#"{"mode":" Rule "}"#;
        let head = format!(
            "PATCH /configs HTTP/1.1\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        let mut raw = head.as_bytes().to_vec();
        raw.extend_from_slice(body);
        for at in head.len()..=raw.len() {
            let mut split = raw[..at].chain(&raw[at..]);
            let plan = read_single_http_request(&mut split).await.unwrap();
            assert_eq!(plan.body.as_deref(), Some(br#"{"mode":"rule"}"#.as_slice()));
            assert_eq!(
                plan.head,
                "PATCH /configs HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: 15\r\n"
            );
            if at < raw.len() {
                let err = parse_raw(&raw[..at]).await.unwrap_err();
                assert_eq!(
                    (err.status, err.message),
                    (400, "unexpected EOF in HTTP body")
                );
            }
        }
        for (len, status, message) in [
            (MAX_HTTP_BODY_BYTES, 400, "unexpected EOF in HTTP body"),
            (
                MAX_HTTP_BODY_BYTES + 1,
                413,
                "request body exceeds helper API proxy limit",
            ),
        ] {
            let raw = format!("PUT /configs HTTP/1.1\r\nContent-Length: {len}\r\n\r\n");
            let err = parse_raw(raw.as_bytes()).await.unwrap_err();
            assert_eq!((err.status, err.message), (status, message));
        }
    }

    #[tokio::test]
    async fn upstream_handshake_errors_never_open_a_tunnel_or_forward_partial_bytes() {
        let request = b"GET /traffic HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: key\r\nSec-WebSocket-Version: 13\r\n\r\n";
        for (bytes, reason) in [
            (
                b"HTTP/1.1 101 Switching Protocols\r\n".to_vec(),
                "upstream closed connection before WebSocket handshake completed",
            ),
            (
                vec![b'x'; MAX_HTTP_HEAD_BYTES],
                "upstream WebSocket handshake head too large",
            ),
        ] {
            let plan = parse_raw(request).await.unwrap();
            let (mut client, mut reader) = tokio::io::duplex(1024);
            let (mut upstream, mut server) = tokio::io::duplex(MAX_HTTP_HEAD_BYTES);
            server.write_all(&bytes).await.unwrap();
            server.shutdown().await.unwrap();
            timeout(
                Duration::from_secs(1),
                forward(
                    &mut client,
                    &mut upstream,
                    "fixture",
                    plan,
                    &CancellationToken::new(),
                ),
            )
            .await
            .unwrap()
            .unwrap();
            drop(client);
            let mut response = String::new();
            reader.read_to_string(&mut response).await.unwrap();
            let (head, body) = response.split_once("\r\n\r\n").unwrap();
            assert!(head.starts_with("HTTP/1.1 502 Bad Gateway\r\n"));
            assert_eq!(body, serde_json::json!({"message": reason}).to_string());
        }
    }

    #[tokio::test]
    async fn policy_failure_preserves_first_error_and_json_wire_format() {
        let raw = b"GET /logs HTTP/1.1\r\nUpgrade: h2c\r\nUpgrade: websocket\r\nTransfer-Encoding: chunked\r\n\r\n";
        let error = parse_raw(raw).await.unwrap_err();
        assert_eq!(
            (error.status, error.message),
            (400, "duplicate Upgrade header")
        );
        let mut response = Vec::new();
        write_json_error(&mut response, forbidden("禁止 \"test\""))
            .await
            .unwrap();
        let response = String::from_utf8(response).unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        assert!(head.starts_with("HTTP/1.1 403 Forbidden\r\n"));
        assert!(head.contains(&format!("Content-Length: {}\r\n", body.len())));
        assert_eq!(body, r#"{"message":"禁止 \"test\""}"#);
    }

    #[tokio::test]
    async fn websocket_singleton_headers_and_json_trailing_data_fail_closed() {
        let head = "GET /logs HTTP/1.1\r\nUpgrade: websocket\r\nConnection: upgrade\r\nSec-WebSocket-Key: key\r\nSec-WebSocket-Version: 13\r\n";
        for extra in [
            "Upgrade: websocket",
            "SEC-WEBSOCKET-KEY: second",
            "sec-websocket-version: 13",
            "Content-Length: 1",
        ] {
            let raw = format!("{head}{extra}\r\n\r\n");
            assert_eq!(parse_raw(raw.as_bytes()).await.unwrap_err().status, 400);
        }
        assert!(parse_json_object_no_dups(br#"{"a":1} {}"#).is_err());
        assert!(parse_json_object_no_dups(br#"{"a":1}  "#).is_ok());
    }

    #[tokio::test]
    async fn fragmented_head_preserves_tail_and_enforces_exact_limit() {
        let mut bytes = vec![b'a'; MAX_HTTP_HEAD_BYTES - 4];
        bytes.extend_from_slice(b"\r\n\r\ntail");
        let mut buf = Vec::new();
        assert_eq!(
            read_head::<1, _>(&mut bytes.as_slice(), &mut buf, HeadLimit::Request)
                .await
                .unwrap(),
            MAX_HTTP_HEAD_BYTES
        );
        buf.clear();
        assert_eq!(
            read_head::<2049, _>(&mut bytes.as_slice(), &mut buf, HeadLimit::Request)
                .await
                .unwrap(),
            MAX_HTTP_HEAD_BYTES
        );
        assert_eq!(&buf[MAX_HTTP_HEAD_BYTES..], b"tail");
        bytes.insert(0, b'b');
        buf.clear();
        assert!(matches!(
            read_head::<2049, _>(&mut bytes.as_slice(), &mut buf, HeadLimit::Request).await,
            Err(HeadError::TooLarge)
        ));
        assert_eq!(parse_raw(&bytes).await.unwrap_err().status, 400);
    }

    #[tokio::test]
    async fn websocket_handshake_accepts_the_final_bounded_chunk_only_from_upstream() {
        let mut prefix = b"HTTP/1.1 101 Switching Protocols\r\nX-Pad: ".to_vec();
        prefix.resize(MAX_HTTP_HEAD_BYTES - 1, b'x');
        let suffix = b"\r\n\r\n\x81\x01x";
        let read = || prefix.as_slice().chain(suffix.as_slice());
        let mut buf = Vec::new();
        let end = read_head::<2048, _>(&mut read(), &mut buf, HeadLimit::Upstream)
            .await
            .unwrap();
        assert_eq!(end, MAX_HTTP_HEAD_BYTES + 3);
        assert_eq!(&buf[end..], &suffix[4..]);
        buf.clear();
        assert!(matches!(
            read_head::<4096, _>(&mut read(), &mut buf, HeadLimit::Request).await,
            Err(HeadError::TooLarge)
        ));
        buf.clear();
        let full = vec![b'x'; MAX_HTTP_HEAD_BYTES];
        let mut over = full.as_slice().chain(suffix.as_slice());
        assert!(matches!(
            read_head::<2048, _>(&mut over, &mut buf, HeadLimit::Upstream).await,
            Err(HeadError::TooLarge)
        ));
        assert_eq!(buf.len(), MAX_HTTP_HEAD_BYTES);
    }

    #[tokio::test]
    async fn websocket_forwards_only_negotiation_headers_and_preserves_the_first_frame() {
        let raw = b"GET /logs?level=debug HTTP/1.1\r\nHost: untrusted\r\nAuthorization: untrusted\r\nCookie: untrusted\r\nProxy-Authorization: untrusted\r\nConnection: keep-alive, Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: fixture-key\r\nSec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: logs\r\nSec-WebSocket-Extensions: permessage-deflate\r\n\r\n";
        let plan = parse_raw(raw).await.unwrap();
        let (mut downstream, mut client) = tokio::io::duplex(4096);
        let (mut upstream, mut server) = tokio::io::duplex(4096);
        let response = b"HTTP/1.1 101 Switching Protocols\r\nConnection: Upgrade\r\nUpgrade: websocket\r\n\r\n\x81\x02ok";
        server.write_all(response).await.unwrap();
        server.shutdown().await.unwrap();
        downstream.shutdown().await.unwrap();
        timeout(
            Duration::from_secs(2),
            forward(
                &mut client,
                &mut upstream,
                "private-fixture",
                plan,
                &CancellationToken::new(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut received = Vec::new();
        downstream.read_to_end(&mut received).await.unwrap();
        assert_eq!(received, response);
        let mut request = String::new();
        server.read_to_string(&mut request).await.unwrap();
        assert_eq!(request.matches("Authorization:").count(), 1);
        assert!(!request.contains("untrusted"));
        for header in [
            "Host: localhost",
            &format!("Authorization: Bearer {}", "private-fixture"),
            "Sec-WebSocket-Key: fixture-key",
            "Sec-WebSocket-Protocol: logs",
            "Sec-WebSocket-Extensions: permessage-deflate",
        ] {
            assert!(request.lines().any(|line| line == header));
        }
    }

    #[test]
    fn percent_escapes_are_bounded_and_route_specific() {
        for invalid in ["%", "%2", "%+1", "x%zz", "%%20", "%20%"] {
            assert_eq!(validate_strict_segment(invalid).unwrap_err().status, 400);
            assert_eq!(
                validate_proxy_name_segment(invalid).unwrap_err().status,
                400
            );
            assert_eq!(
                percent_decode_query_component(invalid).unwrap_err().status,
                400
            );
        }
        for name in ["a%2Fb", "a%2eb"] {
            assert!(validate_proxy_name_segment(name).is_ok());
            assert_eq!(validate_strict_segment(name).unwrap_err().status, 403);
        }
        for name in ["a%0Ab", "a%7F", "a%00", "%5C"] {
            assert_eq!(validate_strict_segment(name).unwrap_err().status, 403);
            assert_eq!(validate_proxy_name_segment(name).unwrap_err().status, 403);
        }
        assert_eq!(percent_decode_query_component("a%2Bb+c").unwrap(), "a+b c");
        assert!(percent_decode_query_component("%ff").is_err());
    }

    #[test]
    fn route_shape_and_json_key_checks_precede_forwarding() {
        for path in [
            "/configs/",
            "/version/extra",
            "/providers/rules/a/b",
            "/connections/a/b/c",
        ] {
            assert!(authorize_http("GET", path, None, &[]).is_err());
        }
        assert!(authorize_http("GET", "/version", Some(""), &[]).is_err());
        assert!(authorize_http("GET", "/version", None, b"{}").is_err());
        assert!(sanitize_json(JsonBody::Disable, br#"{"1":true,"\u0031":false}"#).is_err());
        assert!(sanitize_json(JsonBody::Reorder, br#"{"from":0,"to":1.1}"#).is_err());
        assert!(
            sanitize_json(JsonBody::Configs, br#"{"mode":"direct","log-level":null}"#).is_err()
        );
        assert_eq!(
            sanitize_json(JsonBody::Configs, br#"{"mode":"  DiRECT "}"#).unwrap(),
            br#"{"mode":"direct"}"#
        );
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
            let res = parse_raw(raw).await;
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
            let res = parse_raw(raw).await;
            let err = res.expect_err("malformed/smuggled request must be rejected");
            assert_eq!(err.status, 400);
        }
    }

    #[tokio::test]
    async fn allowlist_permits_legitimate_core_client_rest_and_ws_routes() {
        let ok_patch = b"PATCH /configs HTTP/1.1\r\nHost: localhost\r\nContent-Length: 39\r\n\r\n{\"mode\":\"Global\",\"log-level\":\"Warning\"}";
        let plan = parse_raw(ok_patch).await.unwrap();
        assert!(!plan.websocket);
        assert!(plan.head.starts_with("PATCH /configs HTTP/1.1\r\n"));
        assert_eq!(
            plan.body.unwrap(),
            br#"{"log-level":"warning","mode":"global"}"#
        );

        let ok_ws = b"GET /connections?interval=1000 HTTP/1.1\r\nHost: localhost\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n";
        let ws_plan = parse_raw(ok_ws).await.unwrap();
        assert!(ws_plan.websocket);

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
                parse_raw(raw).await.is_ok(),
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
        let plan = parse_raw(b"GET /logs HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: websocket\r\nSec-WebSocket-Key: key\r\nSec-WebSocket-Version: 13\r\n\r\n").await.unwrap();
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

        timeout(
            Duration::from_secs(3),
            forward(&mut client_proxy, &mut upstream_proxy, "sec", plan, &cancel),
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
