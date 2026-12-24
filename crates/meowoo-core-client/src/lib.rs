//! Control API client for `meow` over Unix domain socket (default) or loopback TCP.
//!
//! Speaks mihomo-compatible REST and WebSocket endpoints with Bearer secret authentication,
//! bounded per-request timeouts, lenient JSON deserialization, and runtime capability probing.

mod stream;
mod transport;

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use http::{Method, StatusCode};
use meowoo_model::format::is_fake_ip;
use meowoo_model::{
    ConnectionsSnapshot, CoreCapabilities, CoreConfigSnapshot, DnsCacheStats, DnsQueryAnswer,
    DnsResultEntry, LogEntry, LogLevel, MemorySample, OutboundMode, ProxiesSnapshot,
    RuleProvidersSnapshot, RulesSnapshot, StatisticsSnapshot, TrafficSample, VersionInfo,
};
use serde::de::DeserializeOwned;
use serde_json::json;
use thiserror::Error;
use tokio::sync::mpsc;

pub use stream::StreamHandle;
#[cfg(unix)]
pub use transport::connect_control_socket;

const DEFAULT_TIMEOUT: Duration = Duration::from_secs(8);
const CONFIG_RELOAD_TIMEOUT: Duration = Duration::from_secs(15);
const MIN_DELAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_DELAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(65);
const DELAY_REQUEST_SLACK: Duration = Duration::from_secs(5);

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ControlEndpoint {
    #[cfg(unix)]
    Unix(PathBuf),
    Tcp(SocketAddr),
}

#[derive(Debug, Error)]
pub enum ClientError {
    #[error("connection failed: {0}")]
    Connect(String),
    #[error("request timed out after {0:?}")]
    Timeout(Duration),
    #[error("invalid request parameter: {0}")]
    InvalidInput(String),
    #[error("HTTP {status}: {message}")]
    Api { status: u16, message: String },
    #[error("HTTP protocol error: {0}")]
    Http(String),
    #[error("JSON decode error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("WebSocket error: {0}")]
    WebSocket(String),
}

#[derive(Clone)]
pub struct CoreClient {
    endpoint: ControlEndpoint,
    secret: Option<String>,
    timeout: Duration,
}

impl std::fmt::Debug for CoreClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreClient")
            .field("endpoint", &self.endpoint)
            .field("timeout", &self.timeout)
            .finish_non_exhaustive()
    }
}

impl CoreClient {
    #[must_use]
    pub fn new(endpoint: ControlEndpoint, secret: Option<String>) -> Self {
        Self {
            endpoint,
            secret: secret.filter(|s| !s.is_empty()),
            timeout: DEFAULT_TIMEOUT,
        }
    }

    #[must_use]
    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    #[must_use]
    pub fn endpoint(&self) -> &ControlEndpoint {
        &self.endpoint
    }

    pub async fn version(&self) -> Result<VersionInfo, ClientError> {
        self.get_json("/version").await
    }

    pub async fn proxies(&self) -> Result<ProxiesSnapshot, ClientError> {
        self.get_json("/proxies").await
    }

    pub async fn select_proxy(&self, group: &str, proxy: &str) -> Result<(), ClientError> {
        let path = format!("/proxies/{}", encode_segment(group)?);
        let body = serde_json::to_vec(&json!({ "name": proxy }))?;
        let _ = self
            .request(Method::PUT, &path, Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn group_delay(
        &self,
        group: &str,
        test_url: &str,
        timeout_ms: u16,
    ) -> Result<BTreeMap<String, u16>, ClientError> {
        let query = encode_query(&[("url", test_url), ("timeout", &timeout_ms.to_string())]);
        let path = format!("/group/{}/delay?{query}", encode_segment(group)?);
        let raw = self
            .request(Method::GET, &path, None, delay_request_timeout(timeout_ms))
            .await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub async fn proxy_delay(
        &self,
        proxy: &str,
        test_url: &str,
        timeout_ms: u16,
    ) -> Result<u16, ClientError> {
        #[derive(serde::Deserialize)]
        struct DelayResp {
            #[serde(default)]
            delay: u16,
        }
        let query = encode_query(&[("url", test_url), ("timeout", &timeout_ms.to_string())]);
        let path = format!("/proxies/{}/delay?{query}", encode_segment(proxy)?);
        let raw = self
            .request(Method::GET, &path, None, delay_request_timeout(timeout_ms))
            .await?;
        let resp: DelayResp = serde_json::from_slice(&raw)?;
        Ok(resp.delay)
    }

    pub async fn statistics(&self) -> Result<StatisticsSnapshot, ClientError> {
        self.get_json("/statistics").await
    }

    pub async fn connections(&self) -> Result<ConnectionsSnapshot, ClientError> {
        self.get_json("/connections").await
    }

    pub async fn close_connection(&self, id: &str) -> Result<(), ClientError> {
        let path = format!("/connections/{}", encode_segment(id)?);
        let _ = self
            .request(Method::DELETE, &path, None, self.timeout)
            .await?;
        Ok(())
    }

    pub async fn close_all_connections(&self) -> Result<(), ClientError> {
        let _ = self
            .request(Method::DELETE, "/connections", None, self.timeout)
            .await?;
        Ok(())
    }

    pub async fn rules(&self) -> Result<RulesSnapshot, ClientError> {
        self.get_json("/rules").await
    }

    pub async fn set_rule_disabled(&self, index: usize, disabled: bool) -> Result<(), ClientError> {
        self.set_rules_disabled(&[(index, disabled)]).await
    }

    pub async fn set_rules_disabled(&self, states: &[(usize, bool)]) -> Result<(), ClientError> {
        if states.is_empty() {
            return Ok(());
        }
        let mut map = serde_json::Map::with_capacity(states.len());
        for &(index, disabled) in states {
            map.insert(index.to_string(), serde_json::Value::Bool(disabled));
        }
        let body = serde_json::to_vec(&serde_json::Value::Object(map))?;
        let _ = self
            .request(Method::PATCH, "/rules/disable", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn reorder_rule(&self, from: usize, to: usize) -> Result<(), ClientError> {
        let body = serde_json::to_vec(&json!({ "from": from, "to": to }))?;
        let _ = self
            .request(Method::POST, "/rules/reorder", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn append_rule(&self, rule: &str) -> Result<(), ClientError> {
        let body = serde_json::to_vec(&json!({ "rule": rule }))?;
        let _ = self
            .request(Method::POST, "/rules/append", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn rule_providers(&self) -> Result<RuleProvidersSnapshot, ClientError> {
        self.get_json("/providers/rules").await
    }

    pub async fn refresh_rule_provider(&self, name: &str) -> Result<(), ClientError> {
        let path = format!("/providers/rules/{}", encode_segment(name)?);
        let _ = self.request(Method::PUT, &path, None, self.timeout).await?;
        Ok(())
    }

    pub async fn dns_query(&self, domain: &str) -> Result<DnsQueryAnswer, ClientError> {
        #[derive(serde::Deserialize)]
        struct RawQuery {
            #[serde(default)]
            name: String,
            #[serde(default)]
            answer: Option<String>,
        }
        let start = Instant::now();
        let body = serde_json::to_vec(&json!({ "name": domain }))?;
        let raw = self
            .request(Method::POST, "/dns/query", Some(body), self.timeout)
            .await?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let parsed: RawQuery = serde_json::from_slice(&raw)?;
        let is_fake = parsed.answer.as_deref().is_some_and(is_fake_ip);
        let source = if is_fake {
            "Fake-IP 池".into()
        } else if parsed.answer.is_some() {
            "上游 DNS".into()
        } else {
            "无结果".into()
        };
        Ok(DnsQueryAnswer {
            name: if parsed.name.is_empty() {
                domain.to_string()
            } else {
                parsed.name
            },
            answer: parsed.answer,
            is_fake_ip: is_fake,
            source,
            elapsed_ms,
            ttl: None,
        })
    }

    pub async fn dns_results(
        &self,
        search: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DnsResultEntry>, ClientError> {
        let limit_s = limit.to_string();
        let mut pairs: Vec<(&str, &str)> = vec![("limit", &limit_s)];
        if let Some(q) = search.filter(|s| !s.is_empty()) {
            pairs.push(("search", q));
        }
        let query = encode_query(&pairs);
        let path = format!("/dns/results?{query}");
        self.get_json(&path).await
    }

    pub async fn flush_dns_cache(&self) -> Result<(), ClientError> {
        let _ = self
            .request(Method::POST, "/cache/dns/flush", None, self.timeout)
            .await?;
        Ok(())
    }

    pub async fn flush_fakeip_cache(&self) -> Result<(), ClientError> {
        let _ = self
            .request(Method::POST, "/cache/fakeip/flush", None, self.timeout)
            .await?;
        Ok(())
    }

    pub async fn configs(&self) -> Result<CoreConfigSnapshot, ClientError> {
        self.get_json("/configs").await
    }

    pub async fn set_mode(&self, mode: OutboundMode) -> Result<(), ClientError> {
        let body = serde_json::to_vec(&json!({ "mode": mode.as_api_str() }))?;
        let _ = self
            .request(Method::PATCH, "/configs", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn set_log_level(&self, level: LogLevel) -> Result<(), ClientError> {
        let body = serde_json::to_vec(&json!({ "log-level": level.as_api_str() }))?;
        let _ = self
            .request(Method::PATCH, "/configs", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    pub async fn patch_configs(&self, patch: serde_json::Value) -> Result<(), ClientError> {
        let body = serde_json::to_vec(&patch)?;
        let _ = self
            .request(Method::PATCH, "/configs", Some(body), self.timeout)
            .await?;
        Ok(())
    }

    /// Hot-reloads the full YAML configuration via `PUT /configs?force=true`.
    pub async fn reload_config_yaml(&self, yaml: &str) -> Result<(), ClientError> {
        let payload = STANDARD.encode(yaml.as_bytes());
        let body = serde_json::to_vec(&json!({ "payload": payload }))?;
        let _ = self
            .request(
                Method::PUT,
                "/configs?force=true",
                Some(body),
                CONFIG_RELOAD_TIMEOUT,
            )
            .await?;
        Ok(())
    }

    /// Discovers optional endpoints on the live core without guessing by version number.
    pub async fn probe_capabilities(&self) -> (CoreCapabilities, Option<DnsCacheStats>) {
        let (stats_res, dns_results_res, rules_disable_res, dns_stats_res) = tokio::join!(
            self.request(Method::GET, "/statistics", None, self.timeout),
            self.request(Method::GET, "/dns/results?limit=1", None, self.timeout),
            self.request(
                Method::PATCH,
                "/rules/disable",
                Some(b"{}".to_vec()),
                self.timeout,
            ),
            // Future meow-rs endpoint for DNS cache & Fake-IP pool counters.
            self.request(Method::GET, "/dns/stats", None, Duration::from_secs(2)),
        );

        let dns_stats = dns_stats_res
            .ok()
            .and_then(|bytes| serde_json::from_slice::<DnsCacheStats>(&bytes).ok());

        let caps = CoreCapabilities {
            statistics: stats_res.is_ok(),
            rules_disable: rules_disable_res.is_ok(),
            rules_reorder: true,
            rules_append: true,
            dns_results: dns_results_res.is_ok(),
            dns_cache_stats: dns_stats.is_some(),
            dns_fakeip_pool_stats: dns_stats.is_some(),
        };
        (caps, dns_stats)
    }

    pub fn spawn_traffic_stream(&self, tx: mpsc::Sender<TrafficSample>) -> StreamHandle {
        stream::spawn_json_stream(self.clone(), "/traffic".into(), tx)
    }

    pub fn spawn_memory_stream(&self, tx: mpsc::Sender<MemorySample>) -> StreamHandle {
        stream::spawn_json_stream(self.clone(), "/memory".into(), tx)
    }

    pub fn spawn_connections_stream(
        &self,
        interval_ms: u64,
        tx: mpsc::Sender<ConnectionsSnapshot>,
    ) -> StreamHandle {
        stream::spawn_json_stream(
            self.clone(),
            format!("/connections?interval={interval_ms}"),
            tx,
        )
    }

    pub fn spawn_logs_stream(&self, level: LogLevel, tx: mpsc::Sender<LogEntry>) -> StreamHandle {
        stream::spawn_logs_stream(self.clone(), level, tx)
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let raw = self.request(Method::GET, path, None, self.timeout).await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> Result<Bytes, ClientError> {
        tokio::time::timeout(
            timeout,
            transport::send_http(&self.endpoint, self.secret.as_deref(), method, path, body),
        )
        .await
        .map_err(|_| ClientError::Timeout(timeout))?
        .and_then(|(status, bytes)| {
            if status.is_success() {
                Ok(bytes)
            } else {
                let msg = extract_api_error(&bytes, status);
                Err(ClientError::Api {
                    status: status.as_u16(),
                    message: msg,
                })
            }
        })
    }

    pub(crate) fn secret(&self) -> Option<&str> {
        self.secret.as_deref()
    }
}

fn extract_api_error(body: &[u8], status: StatusCode) -> String {
    #[derive(serde::Deserialize)]
    struct Msg {
        message: String,
    }
    if let Ok(parsed) = serde_json::from_slice::<Msg>(body)
        && !parsed.message.is_empty()
    {
        return parsed.message;
    }
    let text = String::from_utf8_lossy(body).trim().to_string();
    if text.is_empty() {
        status.canonical_reason().unwrap_or("request failed").into()
    } else {
        text
    }
}

fn delay_request_timeout(timeout_ms: u16) -> Duration {
    Duration::from_millis(u64::from(timeout_ms))
        .saturating_add(DELAY_REQUEST_SLACK)
        .clamp(MIN_DELAY_REQUEST_TIMEOUT, MAX_DELAY_REQUEST_TIMEOUT)
}

/// RFC 3986 path-segment percent encoding (`%20` for spaces; never `+`).
fn encode_segment(segment: &str) -> Result<String, ClientError> {
    if segment.is_empty() || matches!(segment, "." | "..") {
        return Err(ClientError::InvalidInput(format!(
            "invalid path segment: {segment:?}"
        )));
    }
    let mut out = String::with_capacity(segment.len());
    for &b in segment.as_bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    Ok(out)
}

fn encode_query(pairs: &[(&str, &str)]) -> String {
    let mut ser = url::form_urlencoded::Serializer::new(String::new());
    for &(k, v) in pairs {
        ser.append_pair(k, v);
    }
    ser.finish()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ClientError, delay_request_timeout, encode_segment};

    #[test]
    fn encode_segment_uses_percent_20_for_spaces_and_encodes_utf8() {
        assert_eq!(encode_segment("Auto - Best").unwrap(), "Auto%20-%20Best");
        assert_eq!(
            encode_segment("东京 03").unwrap(),
            "%E4%B8%9C%E4%BA%AC%2003"
        );
        assert_eq!(encode_segment("a-b_c.d~1").unwrap(), "a-b_c.d~1");
        assert_eq!(encode_segment("a/b").unwrap(), "a%2Fb");
    }

    #[test]
    fn encode_segment_rejects_empty_and_dot_traversal_segments() {
        for bad in ["", ".", ".."] {
            let err = encode_segment(bad).expect_err("must reject unsafe path segment");
            assert!(matches!(err, ClientError::InvalidInput(_)), "got {err:?}");
        }
    }

    #[test]
    fn delay_request_timeout_honors_caller_timeout_ms_with_slack_and_bounds() {
        assert_eq!(delay_request_timeout(0), Duration::from_secs(5));
        assert_eq!(delay_request_timeout(5_000), Duration::from_secs(10));
        assert_eq!(delay_request_timeout(20_000), Duration::from_secs(25));
        assert_eq!(delay_request_timeout(u16::MAX), Duration::from_secs(65));
    }
}
