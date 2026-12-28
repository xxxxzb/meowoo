//! Control API client for `meow` over Unix domain socket (default) or loopback TCP.
//!
//! Speaks mihomo-compatible REST and WebSocket endpoints with Bearer secret authentication,
//! bounded per-request timeouts, lenient JSON deserialization, and runtime capability probing.

mod stream;
mod transport;

use std::collections::BTreeMap;
use std::net::SocketAddr;
#[cfg(unix)]
use std::path::PathBuf;
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::FutureExt as _;
use http::{Method, StatusCode, header};
use meowoo_model::format::is_fake_ip;
use meowoo_model::{
    ConnectionsSnapshot, CoreCapabilities, CoreConfigSnapshot, DnsCacheStats, DnsQueryAnswer,
    DnsResultEntry, LogLevel, OutboundMode, ProxiesSnapshot, RuleProvidersSnapshot, RulesSnapshot,
    StatisticsSnapshot, VersionInfo,
};
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use thiserror::Error;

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

type ClientResult<T = ()> = Result<T, ClientError>;

#[derive(Clone)]
pub struct CoreClient {
    endpoint: ControlEndpoint,
    authorization: Result<Option<http::HeaderValue>, String>,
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

macro_rules! snapshot_endpoints {
    ($($name:ident -> $ty:ty = $path:literal;)+) => {
        $(
            pub async fn $name(&self) -> ClientResult<$ty> {
                self.get_json($path, self.timeout).await
            }
        )+
    };
}

impl CoreClient {
    snapshot_endpoints! {
        version -> VersionInfo = "/version";
        proxies -> ProxiesSnapshot = "/proxies";
        statistics -> StatisticsSnapshot = "/statistics";
        connections -> ConnectionsSnapshot = "/connections";
        rules -> RulesSnapshot = "/rules";
        rule_providers -> RuleProvidersSnapshot = "/providers/rules";
        configs -> CoreConfigSnapshot = "/configs";
    }

    #[must_use]
    pub fn new(endpoint: ControlEndpoint, secret: Option<String>) -> Self {
        Self {
            endpoint,
            authorization: secret
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(transport::bearer_header)
                .transpose()
                .map_err(|e| e.to_string()),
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

    fn authorize<T>(&self, request: &mut http::Request<T>) -> Result<(), String> {
        if let Some(token) = self.authorization.clone()? {
            request.headers_mut().insert(header::AUTHORIZATION, token);
        }
        Ok(())
    }

    pub async fn select_proxy(&self, group: &str, proxy: &str) -> ClientResult {
        let path = resource_path("/proxies/", group)?;
        self.command(Method::PUT, &path, json!({"name":proxy}))
            .await
    }

    pub async fn group_delay(
        &self,
        group: &str,
        test_url: &str,
        timeout_ms: u16,
    ) -> ClientResult<BTreeMap<String, u16>> {
        self.delay("/group/", group, test_url, timeout_ms).await
    }

    pub async fn proxy_delay(
        &self,
        proxy: &str,
        test_url: &str,
        timeout_ms: u16,
    ) -> ClientResult<u16> {
        #[derive(serde::Deserialize)]
        struct DelayResp {
            #[serde(default)]
            delay: u16,
        }
        let resp: DelayResp = self.delay("/proxies/", proxy, test_url, timeout_ms).await?;
        Ok(resp.delay)
    }

    async fn delay<T: DeserializeOwned>(
        &self,
        resource: &str,
        name: &str,
        url: &str,
        timeout_ms: u16,
    ) -> ClientResult<T> {
        let mut path = resource_path(resource, name)?;
        path.push_str("/delay?");
        let start = path.len();
        let path = url::form_urlencoded::Serializer::for_suffix(path, start)
            .append_pair("url", url)
            .append_pair("timeout", &timeout_ms.to_string())
            .finish();
        self.get_json(&path, delay_request_timeout(timeout_ms))
            .await
    }

    pub async fn close_connection(&self, id: &str) -> ClientResult {
        let path = resource_path("/connections/", id)?;
        self.command(Method::DELETE, &path, None).await
    }

    pub async fn close_all_connections(&self) -> ClientResult {
        self.command(Method::DELETE, "/connections", None).await
    }

    pub async fn set_rule_disabled(&self, index: usize, disabled: bool) -> ClientResult {
        self.set_rules_disabled(&[(index, disabled)]).await
    }

    pub async fn set_rules_disabled(&self, states: &[(usize, bool)]) -> ClientResult {
        if states.is_empty() {
            return Ok(());
        }
        let body: Value = states
            .iter()
            .map(|&(index, disabled)| (index.to_string(), Value::Bool(disabled)))
            .collect();
        self.command(Method::PATCH, "/rules/disable", body).await
    }

    pub async fn reorder_rule(&self, from: usize, to: usize) -> ClientResult {
        self.command(Method::POST, "/rules/reorder", json!({"from":from,"to":to}))
            .await
    }

    pub async fn append_rule(&self, rule: &str) -> ClientResult {
        self.command(Method::POST, "/rules/append", json!({"rule":rule}))
            .await
    }

    pub async fn refresh_rule_provider(&self, name: &str) -> ClientResult {
        let path = resource_path("/providers/rules/", name)?;
        self.command(Method::PUT, &path, None).await
    }

    pub async fn dns_query(&self, domain: &str) -> ClientResult<DnsQueryAnswer> {
        #[derive(Default, serde::Deserialize)]
        #[serde(default)]
        struct RawQuery {
            name: String,
            answer: Option<String>,
        }
        let start = Instant::now();
        let body = serde_json::to_vec(&json!({ "name": domain }))?;
        let raw = self
            .request(Method::POST, "/dns/query", Some(body), self.timeout)
            .await?;
        let elapsed_ms = start.elapsed().as_secs_f64() * 1000.0;
        let RawQuery { mut name, answer } = serde_json::from_slice(&raw)?;
        if name.is_empty() {
            name.push_str(domain);
        }
        let (is_fake, source) = match answer.as_deref() {
            Some(ip) if is_fake_ip(ip) => (true, "Fake-IP 池"),
            Some(_) => (false, "上游 DNS"),
            None => (false, "无结果"),
        };
        Ok(DnsQueryAnswer {
            name,
            answer,
            is_fake_ip: is_fake,
            source: source.into(),
            elapsed_ms,
            ttl: None,
        })
    }

    pub async fn dns_results(
        &self,
        search: Option<&str>,
        limit: usize,
    ) -> ClientResult<Vec<DnsResultEntry>> {
        let mut path = format!("/dns/results?limit={limit}");
        if let Some(q) = search.filter(|s| !s.is_empty()) {
            url::form_urlencoded::Serializer::new(&mut path)
                .append_pair("search", q)
                .finish();
        }
        self.get_json(&path, self.timeout).await
    }

    pub async fn flush_dns_cache(&self) -> ClientResult {
        self.command(Method::POST, "/cache/dns/flush", None).await
    }

    pub async fn flush_fakeip_cache(&self) -> ClientResult {
        self.command(Method::POST, "/cache/fakeip/flush", None)
            .await
    }

    pub async fn set_mode(&self, mode: OutboundMode) -> ClientResult {
        self.patch_configs(json!({ "mode": mode.as_api_str() }))
            .await
    }

    pub async fn set_log_level(&self, level: LogLevel) -> ClientResult {
        self.patch_configs(json!({ "log-level": level.as_api_str() }))
            .await
    }

    pub async fn patch_configs(&self, patch: serde_json::Value) -> ClientResult {
        self.command(Method::PATCH, "/configs", patch).await
    }

    async fn command(
        &self,
        method: Method,
        path: &str,
        body: impl Into<Option<Value>>,
    ) -> ClientResult {
        let bytes = body.into().as_ref().map(serde_json::to_vec).transpose()?;
        self.request(method, path, bytes, self.timeout)
            .await
            .map(drop)
    }

    /// Hot-reloads the full YAML configuration via `PUT /configs?force=true`.
    pub async fn reload_config_yaml(&self, yaml: &str) -> ClientResult {
        // The standard Base64 alphabet needs no JSON escaping.
        let mut body =
            String::with_capacity(base64::encoded_len(yaml.len(), true).unwrap_or_default() + 14);
        body.push_str(r#"{"payload":""#);
        STANDARD.encode_string(yaml, &mut body);
        body.push_str(r#""}"#);
        self.request(
            Method::PUT,
            "/configs?force=true",
            Some(body.into_bytes()),
            CONFIG_RELOAD_TIMEOUT,
        )
        .await
        .map(drop)
    }

    /// Discovers optional endpoints on the live core without guessing by version number.
    pub async fn probe_capabilities(&self) -> (CoreCapabilities, Option<DnsCacheStats>) {
        let (stats_res, dns_results_res, rules_disable_res, dns_stats) = tokio::join!(
            self.command(Method::GET, "/statistics", None),
            self.command(Method::GET, "/dns/results?limit=1", None),
            self.command(Method::PATCH, "/rules/disable", json!({})),
            self.get_json("/dns/stats", Duration::from_secs(2)),
        );
        let dns_stats = dns_stats.ok();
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

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        timeout: Duration,
    ) -> ClientResult<T> {
        let raw = self.request(Method::GET, path, None, timeout).await?;
        Ok(serde_json::from_slice(&raw)?)
    }

    async fn request(
        &self,
        method: Method,
        path: &str,
        body: Option<Vec<u8>>,
        timeout: Duration,
    ) -> ClientResult<Bytes> {
        let response =
            transport::send_http(self, method, path, body, transport::MAX_HTTP_RESPONSE_BYTES);
        let (status, bytes) = within(timeout, response).await?;
        if status.is_success() {
            Ok(bytes)
        } else {
            Err(ClientError::Api {
                status: status.as_u16(),
                message: extract_api_error(&bytes, status),
            })
        }
    }
}

fn within<T>(
    duration: Duration,
    future: impl Future<Output = ClientResult<T>>,
) -> impl Future<Output = ClientResult<T>> {
    tokio::time::timeout(duration, future)
        .map(move |result| result.unwrap_or(Err(ClientError::Timeout(duration))))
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
    match String::from_utf8_lossy(body).trim() {
        "" => status.canonical_reason().unwrap_or("request failed"),
        text => text,
    }
    .to_owned()
}

fn delay_request_timeout(timeout_ms: u16) -> Duration {
    Duration::from_millis(u64::from(timeout_ms))
        .saturating_add(DELAY_REQUEST_SLACK)
        .clamp(MIN_DELAY_REQUEST_TIMEOUT, MAX_DELAY_REQUEST_TIMEOUT)
}

/// RFC 3986 path-segment percent encoding (`%20` for spaces; never `+`).
fn resource_path(prefix: &str, segment: &str) -> ClientResult<String> {
    if matches!(segment, "" | "." | "..") {
        return Err(ClientError::InvalidInput(format!(
            "invalid path segment: {segment:?}"
        )));
    }
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let unreserved = |b: u8| b.is_ascii_alphanumeric() || b"-._~".contains(&b);
    let escapes = segment.bytes().filter(|&b| !unreserved(b)).count();
    let mut out = String::with_capacity(prefix.len() + segment.len() + 2 * escapes);
    out.push_str(prefix);
    if escapes == 0 {
        out.push_str(segment);
        return Ok(out);
    }
    for b in segment.bytes() {
        if unreserved(b) {
            out.push(b as char);
        } else {
            out.push('%');
            out.push(HEX[usize::from(b >> 4)] as char);
            out.push(HEX[usize::from(b & 15)] as char);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::{ClientError, delay_request_timeout, resource_path};

    #[test]
    fn encode_segment_uses_percent_20_for_spaces_and_encodes_utf8() {
        assert_eq!(resource_path("", "Auto - Best").unwrap(), "Auto%20-%20Best");
        assert_eq!(
            resource_path("", "东京 03").unwrap(),
            "%E4%B8%9C%E4%BA%AC%2003"
        );
        assert_eq!(resource_path("", "a-b_c.d~1").unwrap(), "a-b_c.d~1");
        assert_eq!(resource_path("", "a/b").unwrap(), "a%2Fb");
    }

    #[test]
    fn encode_segment_rejects_empty_and_dot_traversal_segments() {
        for bad in ["", ".", ".."] {
            let err = resource_path("", bad).expect_err("must reject unsafe path segment");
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

    #[test]
    fn api_errors_prefer_json_message_then_text_then_http_reason() {
        use http::StatusCode;
        let status = StatusCode::FORBIDDEN;
        for (body, expected) in [
            (r#"{"message":"denied","extra":true}"#, "denied"),
            (r#"{"message":""}"#, r#"{"message":""}"#),
            ("  proxy unavailable\n", "proxy unavailable"),
            ("\t", "Forbidden"),
        ] {
            assert_eq!(super::extract_api_error(body.as_bytes(), status), expected);
        }
    }
    #[test]
    fn resource_encoding_preserves_prefix_and_escapes_all_non_unreserved_bytes() {
        use std::fmt::Write as _;
        let segment: String = (0..=127).map(char::from).chain("你好📡".chars()).collect();
        let mut expected = String::from("/group/");
        for byte in segment.bytes() {
            match byte {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    expected.push(byte.into())
                }
                _ => write!(expected, "%{byte:02X}").unwrap(),
            }
        }
        assert_eq!(resource_path("/group/", &segment).unwrap(), expected);
    }
}
