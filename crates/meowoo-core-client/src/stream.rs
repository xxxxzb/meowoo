//! Auto-reconnecting WebSocket stream readers over Unix domain socket or loopback TCP.

use std::borrow::Cow;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use futures_util::{StreamExt as _, TryFutureExt as _};
use meowoo_model::{ConnectionsSnapshot, LogEntry, LogLevel, MemorySample, TrafficSample};
use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::warn;

use crate::{ClientError, ClientResult, CoreClient, within};

const MAX_WS_MESSAGE_BYTES: usize = 8 * 1024 * 1024;
/// Minimum interval between repeated JSON decode failure warnings on the same control stream.
const DECODE_WARN_INTERVAL: Duration = Duration::from_secs(30);

static LOG_ID_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug)]
struct ReconnectBackoff {
    next: Option<Duration>,
    reported: bool,
    initial: Duration,
    max: Duration,
    healthy_threshold: Duration,
    connect_timeout: Duration,
}

impl ReconnectBackoff {
    const DEFAULT: Self = Self {
        next: None,
        reported: false,
        initial: Duration::from_secs(1),
        max: Duration::from_secs(30),
        healthy_threshold: Duration::from_secs(30),
        connect_timeout: Duration::from_secs(10),
    };

    fn on_disconnect(&mut self, connected_for: Option<Duration>) -> Duration {
        if connected_for.is_some_and(|d| d >= self.healthy_threshold) {
            self.next = None;
            self.reported = false;
        }
        let delay = self.next.unwrap_or(self.initial);
        self.next = Some(delay.saturating_mul(2).min(self.max));
        delay
    }

    fn spawn<T: Send + 'static>(
        mut self,
        client: CoreClient,
        path: impl Into<Cow<'static, str>>,
        tx: mpsc::Sender<T>,
        kind: &'static str,
        decode: impl Fn(&str) -> serde_json::Result<Option<T>> + Send + Sync + 'static,
    ) -> StreamHandle {
        let path = path.into();
        let task = tokio::spawn(async move {
            let mut throttle = DecodeErrorThrottle::default();
            let mut on_frame = |text: &str| match decode(text) {
                Ok(Some(value)) => {
                    let _ = tx.try_send(value);
                }
                Err(err) => {
                    if let Some(suppressed) = throttle.record_error(Instant::now()) {
                        warn!(
                            path = path.as_ref(), error = %err, suppressed,
                            "control stream JSON decode failed; dropping frame"
                        );
                    }
                }
                Ok(None) => {}
            };
            let reconnect = async {
                loop {
                    let (duration, result) = client
                        .read_stream(&path, self.connect_timeout, &mut on_frame)
                        .await;
                    let delay = self.on_disconnect(duration);
                    if let Err(err) = result
                        && !self.reported
                    {
                        warn!(path = %path, error = %err, "{kind} stream disconnected; retrying");
                        self.reported = true;
                    }
                    tokio::time::sleep(delay).await;
                }
            };
            tokio::select! {
                () = tx.closed() => {},
                () = reconnect => {},
            }
        });
        StreamHandle { task }
    }
}

/// Rate-limits repeated JSON decode error logs while tracking how many errors were suppressed.
#[derive(Default)]
struct DecodeErrorThrottle {
    last_warn: Option<Instant>,
    suppressed: u64,
}

impl DecodeErrorThrottle {
    /// Returns `Some(suppressed_since_last_warn)` when a warning should be emitted now.
    fn record_error(&mut self, now: Instant) -> Option<u64> {
        if self
            .last_warn
            .is_none_or(|prev| now.saturating_duration_since(prev) >= DECODE_WARN_INTERVAL)
        {
            self.last_warn = Some(now);
            Some(std::mem::take(&mut self.suppressed))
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
        self.abort();
    }
}

impl CoreClient {
    pub fn spawn_traffic_stream(&self, tx: mpsc::Sender<TrafficSample>) -> StreamHandle {
        self.json_stream("/traffic", tx)
    }

    pub fn spawn_memory_stream(&self, tx: mpsc::Sender<MemorySample>) -> StreamHandle {
        self.json_stream("/memory", tx)
    }

    pub fn spawn_connections_stream(
        &self,
        interval_ms: u64,
        tx: mpsc::Sender<ConnectionsSnapshot>,
    ) -> StreamHandle {
        self.json_stream(format!("/connections?interval={interval_ms}"), tx)
    }

    pub fn spawn_logs_stream(&self, level: LogLevel, tx: mpsc::Sender<LogEntry>) -> StreamHandle {
        let path = format!("/logs?level={}&format=structured", level.as_api_str());
        ReconnectBackoff::DEFAULT.spawn(self.clone(), path, tx, "log", |s| Ok(parse_log_frame(s)))
    }

    fn json_stream<T: DeserializeOwned + Send + 'static>(
        &self,
        path: impl Into<Cow<'static, str>>,
        tx: mpsc::Sender<T>,
    ) -> StreamHandle {
        ReconnectBackoff::DEFAULT.spawn(self.clone(), path, tx, "control", |s| {
            serde_json::from_str(s).map(Some)
        })
    }

    async fn read_stream(
        &self,
        path: &str,
        connect_timeout: Duration,
        mut on_text: impl FnMut(&str),
    ) -> (Option<Duration>, ClientResult) {
        let mut connected_at = None;
        let result = async {
            let mut req = format!("ws://localhost{path}")
                .into_client_request()
                .map_err(ws_error)?;
            self.authorize(&mut req).map_err(ClientError::WebSocket)?;
            let mut socket = within(connect_timeout, self.endpoint().connect()).await?;
            let cfg = WebSocketConfig::default()
                .read_buffer_size(16 * 1024)
                .max_message_size(Some(MAX_WS_MESSAGE_BYTES))
                .max_frame_size(Some(MAX_WS_MESSAGE_BYTES));
            let handshake =
                tokio_tungstenite::client_async_with_config(req, socket.io(), Some(cfg));
            let (mut ws, _) = within(connect_timeout, handshake.map_err(ws_error)).await?;
            connected_at = Some(Instant::now());
            while let Some(frame) = ws.next().await {
                match frame.map_err(ws_error)? {
                    Message::Text(text) => on_text(text.as_str()),
                    Message::Close(_) => break,
                    _ => {}
                }
            }
            Ok(())
        }
        .await;
        (connected_at.map(|at: Instant| at.elapsed()), result)
    }
}

fn parse_log_frame(raw: &str) -> Option<LogEntry> {
    let val: serde_json::Value = serde_json::from_str(raw).ok()?;
    let id = LOG_ID_SEQ.fetch_add(1, Ordering::Relaxed);
    let (message, level, time) = match val["message"].as_str() {
        Some(msg) => (msg, &val["level"], val["time"].as_str().unwrap_or_default()),
        None => (val["payload"].as_str()?, &val["type"], ""),
    };
    let (module, message) = match message.strip_prefix('[').and_then(|s| s.split_once(']')) {
        Some((module, tail)) => (module.trim(), tail.trim()),
        None => ("core", message),
    };
    Some(LogEntry {
        id,
        timestamp: time.to_owned(),
        level: LogLevel::parse_lenient(level.as_str().unwrap_or("info")),
        module: module.to_owned(),
        message: message.to_owned(),
    })
}

fn ws_error(err: impl std::fmt::Display) -> ClientError {
    ClientError::WebSocket(err.to_string())
}

#[cfg(test)]
mod tests {
    use crate::ControlEndpoint;

    use super::*;

    #[test]
    fn decode_error_throttle_emits_immediately_then_rate_limits_and_reports_suppressed() {
        let mut throttle = DecodeErrorThrottle::default();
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
        let mut backoff = ReconnectBackoff::DEFAULT;
        for (connected_ms, seconds, healthy) in [
            (Some(5), 1, false),
            (Some(10_000), 2, false),
            (None, 4, false),
            (Some(29_000), 8, false),
            (Some(30_000), 1, true),
            (Some(1_000), 2, false),
            (None, 4, false),
            (None, 8, false),
            (None, 16, false),
            (None, 30, false),
            (None, 30, false),
        ] {
            backoff.reported = true;
            let delay = backoff.on_disconnect(connected_ms.map(Duration::from_millis));
            assert_eq!(delay, Duration::from_secs(seconds));
            assert_eq!(!backoff.reported, healthy);
        }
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
        let (duration, result) = stall_client
            .read_stream("/traffic", Duration::from_millis(120), |_| {})
            .await;
        assert!(duration.is_none());
        assert!(
            matches!(result, Err(ClientError::Timeout(_))),
            "expected Timeout on stalled WS handshake, got {result:?}",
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
        let policy = ReconnectBackoff {
            next: None,
            reported: false,
            initial: Duration::from_millis(40),
            max: Duration::from_millis(400),
            healthy_threshold: Duration::from_secs(30),
            connect_timeout: Duration::from_secs(2),
        };
        let handle = policy.spawn(close_client, "/traffic", tx, "control", |s| {
            serde_json::from_str(s).map(Some)
        });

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

    #[test]
    fn log_format_selects_level_and_time_from_the_same_record() {
        let structured = parse_log_frame(r#"{"message":"[ dns ] ready","time":"12:00","level":"error","type":"warn","payload":"ignored"}"#).unwrap();
        assert_eq!(structured.message, "ready");
        assert_eq!(structured.module, "dns");
        assert_eq!(structured.timestamp, "12:00");
        assert_eq!(structured.level, LogLevel::parse_lenient("error"));
        let legacy = parse_log_frame(r#"{"message":null,"time":"ignored","level":"debug","type":"warn","payload":"fallback"}"#).unwrap();
        assert_eq!(legacy.message, "fallback");
        assert_eq!(legacy.module, "core");
        assert!(legacy.timestamp.is_empty());
        assert_eq!(legacy.level, LogLevel::parse_lenient("warn"));
        assert!(parse_log_frame(r#"{"message":123}"#).is_none());
    }

    #[tokio::test]
    async fn authenticated_json_stream_recovers_from_invalid_frames_and_exits_on_receiver_drop() {
        use futures_util::SinkExt as _;
        use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoreClient::new(
            ControlEndpoint::Tcp(listener.local_addr().unwrap()),
            Some("local-test".into()),
        );
        let (tx, mut rx) = mpsc::channel::<serde_json::Value>(1);
        let handle = client.json_stream("/traffic", tx);
        let exercise = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws =
                tokio_tungstenite::accept_hdr_async(socket, |req: &Request, response: Response| {
                    assert_eq!(req.uri().path(), "/traffic");
                    assert_eq!(req.headers()["Authorization"], "Bearer local-test");
                    Ok(response)
                })
                .await
                .unwrap();
            for text in ["{", "1"] {
                ws.send(Message::text(text)).await.unwrap();
            }
            assert_eq!(rx.recv().await.unwrap(), 1);
            drop(rx);
            while let Some(Ok(_)) = ws.next().await {}
        };
        tokio::time::timeout(Duration::from_secs(3), exercise)
            .await
            .unwrap();
        drop(handle);
    }
    #[tokio::test]
    async fn control_stream_accepts_a_full_snapshot_and_rejects_oversized_frames_before_the_body() {
        use futures_util::SinkExt as _;
        use tokio::io::AsyncWriteExt as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let client = CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
        let limit = 8 * 1024 * 1024;
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(socket).await.unwrap();
            ws.send(Message::text("猫a".repeat(limit / 4)))
                .await
                .unwrap();
            ws.send(Message::text("end")).await.unwrap();
            let mut header = vec![0x81, 127];
            header.extend_from_slice(&(limit as u64 + 1).to_be_bytes());
            ws.get_mut().write_all(&header).await.unwrap();
            let _ = ws.next().await;
        };
        let mut received = Vec::new();
        let read = client.read_stream("/connections", Duration::from_secs(5), |text| {
            received.push((text.len(), text.ends_with("猫a")));
        });
        let ((), (connected, result)) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, read)
        })
        .await
        .unwrap();
        assert!(connected.is_some());
        assert_eq!(received, [(limit, true), (3, false)]);
        assert!(matches!(result, Err(ClientError::WebSocket(e)) if e.contains("8388609")));
    }

    #[tokio::test]
    async fn receiver_drop_interrupts_reconnect_sleep_and_stalled_handshake() {
        use tokio::io::AsyncReadExt as _;
        for stall in [false, true] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let client =
                CoreClient::new(ControlEndpoint::Tcp(listener.local_addr().unwrap()), None);
            let (tx, rx) = mpsc::channel(1);
            let policy = ReconnectBackoff {
                initial: Duration::from_secs(30),
                ..ReconnectBackoff::DEFAULT
            };
            let mut handle = policy.spawn(client, "/memory", tx, "control", |s| {
                serde_json::from_str::<MemorySample>(s).map(Some)
            });
            let exercise = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(socket.read(&mut [0; 512]).await.unwrap() > 0);
                if !stall {
                    drop(socket);
                    tokio::time::sleep(Duration::from_millis(25)).await;
                }
                drop(rx);
                (&mut handle.task).await.unwrap();
            };
            tokio::time::timeout(Duration::from_secs(3), exercise)
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn websocket_rejects_malformed_credentials_before_connecting() {
        let client = CoreClient::new(
            ControlEndpoint::Tcp(([192, 0, 2, 1], 8080).into()),
            Some("private\ninjected".into()),
        );
        let (duration, result) = client
            .read_stream("/traffic", Duration::from_secs(1), |_| {})
            .await;
        assert!(duration.is_none());
        assert!(matches!(result, Err(ClientError::WebSocket(e)) if !e.contains("private")));
    }
}
