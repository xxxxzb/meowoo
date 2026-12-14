//! Auto-reconnecting WebSocket stream readers over Unix domain socket or loopback TCP.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::StreamExt as _;
use meowoo_model::{LogEntry, LogLevel};
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tokio_tungstenite::tungstenite::{Message, http};
use tracing::warn;

use crate::{ClientError, ControlEndpoint, CoreClient};

/// Raised WebSocket frame limit (default 64 KiB / 32 KiB can clip large `/connections` snapshots).
const MAX_WS_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
const INITIAL_RECONNECT: Duration = Duration::from_secs(1);
const MAX_RECONNECT: Duration = Duration::from_secs(30);
const HEALTHY_RESET_THRESHOLD: Duration = Duration::from_secs(30);
const WS_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum interval between repeated JSON decode failure warnings on the same control stream.
const DECODE_WARN_INTERVAL: Duration = Duration::from_secs(30);

static LOG_ID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct ReconnectPolicy {
    initial: Duration,
    max: Duration,
    healthy_threshold: Duration,
    connect_timeout: Duration,
}

impl ReconnectPolicy {
    const DEFAULT: Self = Self {
        initial: INITIAL_RECONNECT,
        max: MAX_RECONNECT,
        healthy_threshold: HEALTHY_RESET_THRESHOLD,
        connect_timeout: WS_CONNECT_TIMEOUT,
    };
}

#[derive(Debug)]
struct ReconnectBackoff {
    policy: ReconnectPolicy,
    next_delay: Duration,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ReconnectDecision {
    delay: Duration,
    was_healthy: bool,
}

impl ReconnectBackoff {
    const fn new(policy: ReconnectPolicy) -> Self {
        Self {
            policy,
            next_delay: policy.initial,
        }
    }

    fn on_disconnect(&mut self, connected_for: Option<Duration>) -> ReconnectDecision {
        let was_healthy = connected_for.is_some_and(|d| d >= self.policy.healthy_threshold);
        if was_healthy {
            self.next_delay = self.policy.initial;
        }
        let delay = self.next_delay;
        self.next_delay = self.next_delay.saturating_mul(2).min(self.policy.max);
        ReconnectDecision { delay, was_healthy }
    }
}

struct StreamSessionOutcome {
    connected_for: Option<Duration>,
    error: Option<ClientError>,
}

/// Rate-limits repeated JSON decode error logs while tracking how many errors were suppressed.
#[derive(Debug)]
struct DecodeErrorThrottle {
    interval: Duration,
    last_warn: Option<Instant>,
    suppressed: u64,
}

impl DecodeErrorThrottle {
    const fn new(interval: Duration) -> Self {
        Self {
            interval,
            last_warn: None,
            suppressed: 0,
        }
    }

    /// Returns `Some(suppressed_since_last_warn)` when a warning should be emitted now.
    fn record_error(&mut self, now: Instant) -> Option<u64> {
        let should_log = self
            .last_warn
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval);
        if should_log {
            let suppressed = self.suppressed;
            self.last_warn = Some(now);
            self.suppressed = 0;
            Some(suppressed)
        } else {
            self.suppressed = self.suppressed.saturating_add(1);
            None
        }
    }
}

/// Cancels the underlying WebSocket background task when dropped.
pub struct StreamHandle {
    task: JoinHandle<()>,
}

impl StreamHandle {
    pub fn abort(&self) {
        self.task.abort();
    }
}

impl Drop for StreamHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub(crate) fn spawn_json_stream<T>(
    client: CoreClient,
    path: String,
    tx: mpsc::Sender<T>,
) -> StreamHandle
where
    T: DeserializeOwned + Send + 'static,
{
    spawn_json_stream_with_policy(client, path, tx, ReconnectPolicy::DEFAULT)
}

fn spawn_json_stream_with_policy<T>(
    client: CoreClient,
    path: String,
    tx: mpsc::Sender<T>,
    policy: ReconnectPolicy,
) -> StreamHandle
where
    T: DeserializeOwned + Send + 'static,
{
    let task = tokio::spawn(async move {
        let mut backoff = ReconnectBackoff::new(policy);
        let mut reported = false;
        let mut decode_throttle = DecodeErrorThrottle::new(DECODE_WARN_INTERVAL);
        loop {
            let outcome =
                run_text_stream_with_timeout(&client, &path, policy.connect_timeout, |text| {
                    match serde_json::from_str::<T>(text) {
                        Ok(val) => tx.try_send(val).is_ok() || !tx.is_closed(),
                        Err(err) => {
                            if let Some(suppressed) = decode_throttle.record_error(Instant::now()) {
                                warn!(
                                    path = %path,
                                    error = %err,
                                    suppressed,
                                    "control stream JSON decode failed; dropping frame"
                                );
                            }
                            !tx.is_closed()
                        }
                    }
                })
                .await;

            if tx.is_closed() {
                break;
            }
            let decision = backoff.on_disconnect(outcome.connected_for);
            if decision.was_healthy {
                reported = false;
            }
            if let Some(err) = outcome.error
                && !reported
            {
                warn!(path = %path, error = %err, "control stream disconnected; retrying");
                reported = true;
            }
            tokio::select! {
                () = tx.closed() => break,
                () = tokio::time::sleep(decision.delay) => {}
            }
        }
    });
    StreamHandle { task }
}

pub(crate) fn spawn_logs_stream(
    client: CoreClient,
    level: LogLevel,
    tx: mpsc::Sender<LogEntry>,
) -> StreamHandle {
    let path = format!("/logs?level={}&format=structured", level.as_api_str());
    let policy = ReconnectPolicy::DEFAULT;
    let task = tokio::spawn(async move {
        let mut backoff = ReconnectBackoff::new(policy);
        let mut reported = false;
        loop {
            let outcome =
                run_text_stream_with_timeout(&client, &path, policy.connect_timeout, |text| {
                    if let Some(entry) = parse_log_frame(text) {
                        return tx.try_send(entry).is_ok() || !tx.is_closed();
                    }
                    !tx.is_closed()
                })
                .await;

            if tx.is_closed() {
                break;
            }
            let decision = backoff.on_disconnect(outcome.connected_for);
            if decision.was_healthy {
                reported = false;
            }
            if let Some(err) = outcome.error
                && !reported
            {
                warn!(path = %path, error = %err, "log stream disconnected; retrying");
                reported = true;
            }
            tokio::select! {
                () = tx.closed() => break,
                () = tokio::time::sleep(decision.delay) => {}
            }
        }
    });
    StreamHandle { task }
}

fn parse_log_frame(raw: &str) -> Option<LogEntry> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let id = LOG_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Some(message) = val.get("message").and_then(|v| v.as_str()) {
        let level_str = val.get("level").and_then(|v| v.as_str()).unwrap_or("info");
        let timestamp = val
            .get("time")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let (module, clean_msg) = split_module_prefix(message);
        return Some(LogEntry {
            id,
            timestamp,
            level: LogLevel::parse_lenient(level_str),
            module,
            message: clean_msg,
        });
    }
    let payload = val.get("payload").and_then(|v| v.as_str())?;
    let level_str = val.get("type").and_then(|v| v.as_str()).unwrap_or("info");
    let (module, clean_msg) = split_module_prefix(payload);
    Some(LogEntry {
        id,
        timestamp: String::new(),
        level: LogLevel::parse_lenient(level_str),
        module,
        message: clean_msg,
    })
}

fn split_module_prefix(raw: &str) -> (String, String) {
    if let Some(rest) = raw.strip_prefix('[')
        && let Some((module, tail)) = rest.split_once(']')
    {
        return (module.trim().to_string(), tail.trim().to_string());
    }
    ("core".into(), raw.to_string())
}

async fn run_text_stream_with_timeout<F>(
    client: &CoreClient,
    path: &str,
    connect_timeout: Duration,
    mut on_text: F,
) -> StreamSessionOutcome
where
    F: FnMut(&str) -> bool,
{
    let uri = format!("ws://localhost{path}");
    let mut req = match uri.into_client_request() {
        Ok(req) => req,
        Err(e) => {
            return StreamSessionOutcome {
                connected_for: None,
                error: Some(ClientError::WebSocket(e.to_string())),
            };
        }
    };
    if let Some(secret) = client.secret() {
        let header_val = match http::HeaderValue::from_str(&format!("Bearer {secret}")) {
            Ok(val) => val,
            Err(e) => {
                return StreamSessionOutcome {
                    connected_for: None,
                    error: Some(ClientError::WebSocket(e.to_string())),
                };
            }
        };
        req.headers_mut()
            .insert(http::header::AUTHORIZATION, header_val);
    }

    match client.endpoint() {
        #[cfg(unix)]
        ControlEndpoint::Unix(sock) => {
            let stream =
                match tokio::time::timeout(connect_timeout, tokio::net::UnixStream::connect(sock))
                    .await
                {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(e)) => {
                        return StreamSessionOutcome {
                            connected_for: None,
                            error: Some(ClientError::Connect(format!("{}: {e}", sock.display()))),
                        };
                    }
                    Err(_) => {
                        return StreamSessionOutcome {
                            connected_for: None,
                            error: Some(ClientError::Timeout(connect_timeout)),
                        };
                    }
                };
            pump_ws(stream, req, connect_timeout, &mut on_text).await
        }
        ControlEndpoint::Tcp(addr) => {
            let stream =
                match tokio::time::timeout(connect_timeout, tokio::net::TcpStream::connect(addr))
                    .await
                {
                    Ok(Ok(stream)) => stream,
                    Ok(Err(e)) => {
                        return StreamSessionOutcome {
                            connected_for: None,
                            error: Some(ClientError::Connect(format!("{addr}: {e}"))),
                        };
                    }
                    Err(_) => {
                        return StreamSessionOutcome {
                            connected_for: None,
                            error: Some(ClientError::Timeout(connect_timeout)),
                        };
                    }
                };
            pump_ws(stream, req, connect_timeout, &mut on_text).await
        }
    }
}

async fn pump_ws<S, F>(
    stream: S,
    req: tokio_tungstenite::tungstenite::handshake::client::Request,
    handshake_timeout: Duration,
    on_text: &mut F,
) -> StreamSessionOutcome
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    F: FnMut(&str) -> bool,
{
    let cfg = WebSocketConfig::default()
        .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
        .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
    let (mut ws, _) = match tokio::time::timeout(
        handshake_timeout,
        tokio_tungstenite::client_async_with_config(req, stream, Some(cfg)),
    )
    .await
    {
        Ok(Ok(res)) => res,
        Ok(Err(e)) => {
            return StreamSessionOutcome {
                connected_for: None,
                error: Some(ClientError::WebSocket(e.to_string())),
            };
        }
        Err(_) => {
            return StreamSessionOutcome {
                connected_for: None,
                error: Some(ClientError::Timeout(handshake_timeout)),
            };
        }
    };

    let connected_at = Instant::now();
    while let Some(frame) = ws.next().await {
        match frame {
            Ok(Message::Text(text)) => {
                if !on_text(text.as_str()) {
                    break;
                }
            }
            Ok(Message::Ping(_) | Message::Pong(_) | Message::Binary(_) | Message::Frame(_)) => {}
            Ok(Message::Close(_)) => break,
            Err(err) => {
                return StreamSessionOutcome {
                    connected_for: Some(connected_at.elapsed()),
                    error: Some(ClientError::WebSocket(err.to_string())),
                };
            }
        }
    }
    StreamSessionOutcome {
        connected_for: Some(connected_at.elapsed()),
        error: None,
    }
}

#[cfg(test)]
mod tests {
    use meowoo_model::ConnectionsSnapshot;

    use super::*;

    #[test]
    fn decode_error_throttle_emits_immediately_then_rate_limits_and_reports_suppressed() {
        let mut throttle = DecodeErrorThrottle::new(Duration::from_secs(30));
        let t0 = Instant::now();

        assert_eq!(throttle.record_error(t0), Some(0));
        assert_eq!(throttle.record_error(t0 + Duration::from_secs(1)), None);
        assert_eq!(throttle.record_error(t0 + Duration::from_secs(29)), None);
        assert_eq!(throttle.record_error(t0 + Duration::from_secs(30)), Some(2));
        assert_eq!(throttle.record_error(t0 + Duration::from_secs(31)), None);
        assert_eq!(throttle.record_error(t0 + Duration::from_secs(60)), Some(1));
    }

    #[test]
    fn serde_json_decodes_meow_rs_connections_frame_with_null_ips_and_null_list() {
        let active_frame = r#"{"uploadTotal":0,"downloadTotal":0,"memory":13975552,"connections":[{"id":"c1","metadata":{"network":"tcp","type":"Https","sourceIP":null,"destinationIP":null,"sourcePort":53252,"destinationPort":"443","host":"probe.example.test","inboundPort":""},"upload":0,"download":0,"start":"2026-12-03T06:30:03Z","chains":["DIRECT"],"rule":"Domain","rulePayload":"probe.example.test"}]}"#;
        let parsed: ConnectionsSnapshot =
            serde_json::from_str(active_frame).expect("decode active meow-rs frame");
        assert_eq!(parsed.connections.len(), 1);
        assert_eq!(parsed.connections[0].metadata.host, "probe.example.test");
        assert_eq!(parsed.connections[0].metadata.destination_ip, "");
        assert_eq!(parsed.connections[0].metadata.source_ip, "");
        assert_eq!(parsed.connections[0].metadata.destination_port, 443);

        let null_list = r#"{"uploadTotal":0,"downloadTotal":0,"memory":0,"connections":null}"#;
        let parsed_null: ConnectionsSnapshot =
            serde_json::from_str(null_list).expect("decode null connections list");
        assert!(parsed_null.connections.is_empty());
    }

    #[test]
    fn reconnect_backoff_escalates_on_short_sessions_and_resets_only_after_healthy_threshold() {
        let mut backoff = ReconnectBackoff::new(ReconnectPolicy::DEFAULT);
        assert_eq!(
            backoff.on_disconnect(Some(Duration::from_millis(5))),
            ReconnectDecision {
                delay: Duration::from_secs(1),
                was_healthy: false
            }
        );
        assert_eq!(
            backoff.on_disconnect(Some(Duration::from_secs(10))),
            ReconnectDecision {
                delay: Duration::from_secs(2),
                was_healthy: false
            }
        );
        assert_eq!(
            backoff.on_disconnect(None),
            ReconnectDecision {
                delay: Duration::from_secs(4),
                was_healthy: false
            }
        );
        assert_eq!(
            backoff.on_disconnect(Some(Duration::from_secs(29))),
            ReconnectDecision {
                delay: Duration::from_secs(8),
                was_healthy: false
            }
        );
        assert_eq!(
            backoff.on_disconnect(Some(Duration::from_secs(30))),
            ReconnectDecision {
                delay: Duration::from_secs(1),
                was_healthy: true
            }
        );
        assert_eq!(
            backoff.on_disconnect(Some(Duration::from_secs(1))),
            ReconnectDecision {
                delay: Duration::from_secs(2),
                was_healthy: false
            }
        );
    }

    #[tokio::test]
    async fn ws_stream_backs_off_on_immediate_close_and_times_out_stalled_handshake() {
        use futures_util::SinkExt as _;
        use std::sync::Arc;
        use tokio::net::TcpListener;
        use tokio::sync::Mutex;

        let stall_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind stall");
        let stall_addr = stall_listener.local_addr().expect("stall addr");
        let stall_server = tokio::spawn(async move {
            let (_sock, _) = stall_listener.accept().await.expect("accept stall");
            tokio::time::sleep(Duration::from_secs(5)).await;
        });
        let stall_client = CoreClient::new(ControlEndpoint::Tcp(stall_addr), None);
        let outcome = run_text_stream_with_timeout(
            &stall_client,
            "/traffic",
            Duration::from_millis(120),
            |_| true,
        )
        .await;
        assert!(outcome.connected_for.is_none());
        assert!(
            matches!(outcome.error, Some(ClientError::Timeout(_))),
            "expected Timeout on stalled WS handshake, got {:?}",
            outcome.error
        );
        stall_server.abort();

        let close_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind close");
        let close_addr = close_listener.local_addr().expect("close addr");
        let accept_times = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let accept_times_srv = Arc::clone(&accept_times);
        let close_server = tokio::spawn(async move {
            for _ in 0..4 {
                let (sock, _) = close_listener.accept().await.expect("accept close");
                accept_times_srv.lock().await.push(Instant::now());
                if let Ok(mut ws) = tokio_tungstenite::accept_async(sock).await {
                    let _ = ws.send(Message::Close(None)).await;
                    let _ = ws.close(None).await;
                }
            }
        });

        let close_client = CoreClient::new(ControlEndpoint::Tcp(close_addr), None);
        let (tx, _rx) = mpsc::channel::<serde_json::Value>(4);
        let policy = ReconnectPolicy {
            initial: Duration::from_millis(40),
            max: Duration::from_millis(400),
            healthy_threshold: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(2),
        };
        let handle = spawn_json_stream_with_policy(close_client, "/traffic".into(), tx, policy);

        tokio::time::timeout(Duration::from_secs(3), close_server)
            .await
            .expect("4 immediate-close reconnects should complete within 3s")
            .expect("join close server");
        drop(handle);

        let times = accept_times.lock().await;
        assert_eq!(times.len(), 4);
        let gap1 = times[1].saturating_duration_since(times[0]);
        let gap2 = times[2].saturating_duration_since(times[1]);
        let gap3 = times[3].saturating_duration_since(times[2]);
        assert!(
            gap3 >= Duration::from_millis(120) && gap3 > gap1,
            "immediate Close frames must back off exponentially (gaps: {gap1:?}, {gap2:?}, {gap3:?})"
        );
    }
}
