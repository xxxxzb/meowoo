//! GitHub Releases client for independent `meow-rs` core upgrades.
//!
//! All requests route explicitly through Meowoo's own loopback mixed port (never the system proxy).

use std::cmp::Ordering;
use std::time::Duration;

use futures_util::StreamExt as _;
use meowoo_model::format::redact_urls_in_text;
use meowoo_model::{CoreUpdateInfo, CoreVersion, UpdateChannel};
use serde::Deserialize;
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use url::Url;

use crate::config_gen::{DownloadErrorKind, classify_reqwest_error, format_reqwest_diagnostic};

const GITHUB_WEB_BASE: &str = "https://github.com/meow-rs/meow-rs";
const GITHUB_API_RELEASES: &str = "https://api.github.com/repos/meow-rs/meow-rs/releases";
const ARCHIVE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(120);
/// Byte-progress callback throttle, matching the app-update manifest download path.
const PROGRESS_EMIT_STEP_BYTES: u64 = 128 * 1024;
/// Hard cap mirroring `app_update::manifest::MAX_ARCHIVE_BYTES` (512 MiB).
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_METADATA_BYTES: usize = 8 * 1024 * 1024;
const MAX_CHECKSUM_BYTES: usize = 4096;

#[derive(Debug, Error)]
pub enum ReleaseError {
    #[error("HTTP error: {0}")]
    Http(reqwest::Error),
    #[error("invalid or oversized release metadata")]
    InvalidMetadata,
    #[error("untrusted core release URL")]
    InvalidUrl,
    #[error("no matching release asset found for platform {0}")]
    NoMatchingAsset(String),
    #[error("missing SHA-256 digest for release {0}")]
    MissingDigest(String),
    #[error("SHA-256 checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("invalid version tag {0}")]
    InvalidTag(String),
    #[error("archive stream exceeded {limit} bytes")]
    ArchiveTooLarge { limit: u64 },
}

impl From<reqwest::Error> for ReleaseError {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err.without_url())
    }
}

impl ReleaseError {
    /// Returns a concise, user-facing Chinese explanation suitable for default display.
    #[must_use]
    pub fn user_summary_zh(&self) -> String {
        match self {
            Self::Http(err) => match classify_reqwest_error(err) {
                DownloadErrorKind::Timeout => {
                    "连接内核更新源超时，请检查网络连接或稍后重试。".into()
                }
                DownloadErrorKind::DnsLookup => {
                    "无法解析内核更新源域名，请检查网络连接或 DNS 设置。".into()
                }
                DownloadErrorKind::ConnectionRefused | DownloadErrorKind::Connection => {
                    "无法连接到内核更新源，请检查网络连接或代理状态后重试。".into()
                }
                DownloadErrorKind::Tls => {
                    "与内核更新源建立安全连接（TLS）失败，请检查系统时间或证书配置。".into()
                }
                DownloadErrorKind::HttpStatus(code @ (403 | 429)) => {
                    format!("内核更新源请求频率受限（HTTP {code}），请稍后重试或切换代理节点。")
                }
                DownloadErrorKind::HttpStatus(code) => {
                    format!("内核更新源返回异常状态（HTTP {code}），请稍后重试。")
                }
                _ => "请求内核更新信息失败，请检查网络连接后重试。".into(),
            },
            Self::InvalidMetadata => "内核更新信息格式无效或体积过大，已停止下载。".into(),
            Self::InvalidUrl => "内核下载地址不符合安全策略，已停止下载。".into(),
            Self::NoMatchingAsset(_) => "未找到适配当前系统架构的内核安装包。".into(),
            Self::MissingDigest(_) => "该内核版本缺少校验摘要信息，已取消下载以保障安全。".into(),
            Self::ChecksumMismatch { .. } => {
                "内核安装包 SHA-256 校验失败，文件可能已损坏或被篡改，已取消安装。".into()
            }
            Self::InvalidTag(_) => "获取到的内核版本号格式无效，请稍后重试。".into(),
            Self::ArchiveTooLarge { .. } => "内核安装包体积异常，已取消下载以保障安全。".into(),
        }
    }

    /// Returns a redacted technical diagnostic string for expandable "详情" panels.
    #[must_use]
    pub fn diagnostic_detail(&self) -> String {
        match self {
            Self::Http(err) => format!(
                "kind: {:?}\nerror: {}",
                classify_reqwest_error(err),
                format_reqwest_diagnostic(err)
            ),
            Self::InvalidMetadata
            | Self::InvalidUrl
            | Self::NoMatchingAsset(_)
            | Self::MissingDigest(_)
            | Self::ChecksumMismatch { .. }
            | Self::InvalidTag(_) => redact_urls_in_text(&self.to_string()),
            Self::ArchiveTooLarge { limit } => format!("limit: {limit} bytes"),
        }
    }
}

#[derive(Clone, Debug)]
pub struct ReleaseAsset {
    pub version: String,
    pub archive_name: String,
    pub download_url: String,
    pub sha256_url: Option<String>,
    pub github_digest: Option<String>,
    /// Published archive size in bytes when known (GitHub API `size`); `None` on the web path.
    pub size: Option<u64>,
}

#[derive(Deserialize)]
struct WebLatestRelease {
    tag_name: String,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    prerelease: bool,
    draft: bool,
    assets: Vec<GhAsset>,
}

#[derive(Debug, PartialEq, Eq, Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    digest: Option<String>,
    #[serde(default)]
    size: Option<u64>,
}

#[derive(Clone, Debug)]
pub struct ReleaseClient {
    client: reqwest::Client,
    web_base: String,
    api_releases_url: String,
}

async fn read_metadata(
    request: reqwest::RequestBuilder,
    limit: usize,
) -> Result<Vec<u8>, ReleaseError> {
    let mut response = request.send().await?.error_for_status()?;
    if !response.status().is_success()
        || response
            .content_length()
            .is_some_and(|len| len > limit as u64)
    {
        return Err(ReleaseError::InvalidMetadata);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(ReleaseError::InvalidMetadata);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn allowed_redirect(url: &Url) -> bool {
    if url.scheme() != "https"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return false;
    }
    match url.host_str() {
        Some("github.com") => url.path().starts_with("/meow-rs/meow-rs/releases/"),
        Some("api.github.com") => url.path() == "/repos/meow-rs/meow-rs/releases",
        Some(
            "objects.githubusercontent.com"
            | "release-assets.githubusercontent.com"
            | "github-releases.githubusercontent.com",
        ) => true,
        _ => false,
    }
}

impl ReleaseClient {
    /// Creates a release client routed through `127.0.0.1:<mixed_port>` (or direct if `None`).
    pub fn new(mixed_port: Option<u16>) -> Result<Self, ReleaseError> {
        let mut builder = reqwest::Client::builder()
            .https_only(true)
            .referer(false)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                if attempt.previous().len() < 5 && allowed_redirect(attempt.url()) {
                    attempt.follow()
                } else {
                    attempt.error("blocked core update redirect")
                }
            }))
            .timeout(Duration::from_secs(30))
            .user_agent(concat!("meowoo/", env!("CARGO_PKG_VERSION")));
        if let Some(port) = mixed_port {
            builder = builder.proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?);
        } else {
            builder = builder.no_proxy();
        }
        Ok(Self {
            client: builder.build()?,
            web_base: GITHUB_WEB_BASE.to_string(),
            api_releases_url: GITHUB_API_RELEASES.to_string(),
        })
    }

    #[cfg(test)]
    fn with_endpoints(
        web_base: impl Into<String>,
        api_releases_url: impl Into<String>,
    ) -> Result<Self, ReleaseError> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .user_agent(concat!("meowoo/", env!("CARGO_PKG_VERSION")))
            .no_proxy()
            .build()?;
        Ok(Self {
            client,
            web_base: web_base.into(),
            api_releases_url: api_releases_url.into(),
        })
    }

    pub async fn fetch_latest_asset(
        &self,
        channel: UpdateChannel,
    ) -> Result<ReleaseAsset, ReleaseError> {
        match self.fetch_latest_asset_via_web(channel).await {
            Ok(asset) => Ok(asset),
            Err(web_err) => {
                tracing::warn!(
                    error = %web_err,
                    ?channel,
                    "GitHub web release lookup failed; falling back to GitHub API"
                );
                match self.fetch_latest_asset_via_api(channel).await {
                    Ok(asset) => Ok(asset),
                    Err(api_err) => Err(choose_release_error(web_err, api_err)),
                }
            }
        }
    }

    async fn fetch_latest_asset_via_web(
        &self,
        channel: UpdateChannel,
    ) -> Result<ReleaseAsset, ReleaseError> {
        let web_base = self.web_base.trim_end_matches('/');
        let tag = match channel {
            UpdateChannel::Stable => {
                let request = self
                    .client
                    .get(format!("{web_base}/releases/latest"))
                    .header("Accept", "application/json");
                let body = read_metadata(request, MAX_METADATA_BYTES).await?;
                let latest: WebLatestRelease =
                    serde_json::from_slice(&body).map_err(|_| ReleaseError::InvalidMetadata)?;
                latest.tag_name
            }
            UpdateChannel::Alpha => {
                let request = self.client.get(format!("{web_base}/releases.atom"));
                let body = read_metadata(request, MAX_METADATA_BYTES).await?;
                let xml = String::from_utf8(body).map_err(|_| ReleaseError::InvalidMetadata)?;
                parse_atom_latest_tag(&xml)
                    .ok_or_else(|| ReleaseError::InvalidTag("empty releases.atom".into()))?
            }
        };

        validate_release_tag(&tag)?;

        let request = self
            .client
            .get(format!("{web_base}/releases/expanded_assets/{tag}"));
        let body = read_metadata(request, MAX_METADATA_BYTES).await?;
        let html = String::from_utf8(body).map_err(|_| ReleaseError::InvalidMetadata)?;
        let assets = parse_expanded_assets_html(&html, web_base, &tag);
        select_release_asset(web_base, &tag, &assets, current_target_triple())
    }

    async fn fetch_latest_asset_via_api(
        &self,
        channel: UpdateChannel,
    ) -> Result<ReleaseAsset, ReleaseError> {
        let request = self
            .client
            .get(&self.api_releases_url)
            .header("Accept", "application/vnd.github+json");
        let body = read_metadata(request, MAX_METADATA_BYTES).await?;
        let releases: Vec<GhRelease> =
            serde_json::from_slice(&body).map_err(|_| ReleaseError::InvalidMetadata)?;

        let target = current_target_triple();
        let wanted = releases.into_iter().find(|r| {
            if r.draft {
                return false;
            }
            match channel {
                UpdateChannel::Stable => !r.prerelease,
                UpdateChannel::Alpha => true,
            }
        });

        let rel = wanted.ok_or_else(|| ReleaseError::NoMatchingAsset(target.into()))?;
        select_release_asset(&self.web_base, &rel.tag_name, &rel.assets, target)
    }

    async fn fetch_sha256_file(&self, url: &str) -> Result<Option<String>, ReleaseError> {
        let body = read_metadata(self.client.get(url), MAX_CHECKSUM_BYTES).await?;
        let text = std::str::from_utf8(&body).map_err(|_| ReleaseError::InvalidMetadata)?;
        Ok(text.split_whitespace().next().map(str::to_ascii_lowercase))
    }

    pub async fn check_update(
        &self,
        current_version: &str,
        active_sha256: Option<&str>,
        channel: UpdateChannel,
    ) -> Result<CoreUpdateInfo, ReleaseError> {
        let asset = self.fetch_latest_asset(channel).await?;
        let current = CoreVersion::parse_api_version(current_version)
            .unwrap_or_else(|| CoreVersion::new(0, 0, 0));
        let active_sha = active_sha256
            .map(str::trim)
            .filter(|s| is_valid_sha256_hex(s));
        match asset.version.parse::<CoreVersion>() {
            Ok(latest) => {
                let same_archive = active_sha.is_some_and(|sha| {
                    asset
                        .github_digest
                        .as_deref()
                        .filter(|d| is_valid_sha256_hex(d))
                        .is_some_and(|remote| remote.eq_ignore_ascii_case(sha))
                });
                let is_newer = if same_archive {
                    false
                } else {
                    match latest.cmp_precedence(&current) {
                        Ordering::Greater => true,
                        Ordering::Less => false,
                        Ordering::Equal => {
                            channel == UpdateChannel::Alpha
                                && latest.build.is_some()
                                && latest.build != current.build
                        }
                    }
                };
                Ok(CoreUpdateInfo {
                    latest_version: asset.version,
                    channel,
                    compatibility: latest.compatibility(),
                    is_newer,
                })
            }
            Err(_) if channel == UpdateChannel::Alpha => {
                let remote_sha = if let Some(gh) = asset
                    .github_digest
                    .as_deref()
                    .filter(|d| is_valid_sha256_hex(d))
                {
                    Some(gh.to_ascii_lowercase())
                } else if active_sha.is_some()
                    && let Some(url) = asset.sha256_url.as_deref()
                {
                    match self.fetch_sha256_file(url).await {
                        Ok(sha) => sha.filter(|d| is_valid_sha256_hex(d)),
                        Err(err) => {
                            tracing::warn!(
                                error = %err,
                                version = %asset.version,
                                "failed to fetch .sha256 digest while checking rolling alpha release"
                            );
                            None
                        }
                    }
                } else {
                    None
                };
                let same_archive = active_sha
                    .zip(remote_sha.as_deref())
                    .is_some_and(|(active, remote)| active.eq_ignore_ascii_case(remote));
                Ok(CoreUpdateInfo {
                    is_newer: !same_archive
                        && !current_version.eq_ignore_ascii_case(&asset.version),
                    latest_version: asset.version,
                    channel,
                    compatibility: meowoo_model::CompatibilityStatus::UnverifiedHigher,
                })
            }
            Err(_) => Err(ReleaseError::InvalidTag(asset.version)),
        }
    }

    /// Downloads the release archive and verifies BOTH GitHub's published digest and `.sha256` file.
    pub async fn download_verified_archive(
        &self,
        asset: &ReleaseAsset,
    ) -> Result<(Vec<u8>, String), ReleaseError> {
        self.download_verified_archive_with_progress(asset, |_, _| {})
            .await
    }

    /// Streaming variant of [`Self::download_verified_archive`]: accumulates the body chunk by
    /// chunk (same shape as `app_update::manifest::download_archive_to_file`) and reports byte
    /// progress throttled to [`PROGRESS_EMIT_STEP_BYTES`]. `total_bytes` is `0` when the release
    /// path published no size, so callers render an indeterminate bar.
    pub async fn download_verified_archive_with_progress<F>(
        &self,
        asset: &ReleaseAsset,
        mut on_progress: F,
    ) -> Result<(Vec<u8>, String), ReleaseError>
    where
        F: FnMut(u64, u64),
    {
        validate_asset_urls(&self.web_base, asset)?;
        if asset.size.is_some_and(|s| s > MAX_ARCHIVE_BYTES) {
            return Err(ReleaseError::ArchiveTooLarge {
                limit: MAX_ARCHIVE_BYTES,
            });
        }
        let expected_from_file = match &asset.sha256_url {
            Some(url) => Some(
                self.fetch_sha256_file(url)
                    .await?
                    .ok_or_else(|| ReleaseError::MissingDigest(asset.version.clone()))?,
            ),
            None => None,
        };

        let expected = match (&asset.github_digest, &expected_from_file) {
            (Some(gh), Some(file)) if gh.eq_ignore_ascii_case(file) => gh.to_ascii_lowercase(),
            (Some(_), Some(_)) => {
                return Err(ReleaseError::MissingDigest(format!(
                    "{}: GitHub digest and .sha256 file disagree",
                    asset.version
                )));
            }
            (Some(gh), None) => gh.to_ascii_lowercase(),
            (None, Some(file)) => file.clone(),
            (None, None) => return Err(ReleaseError::MissingDigest(asset.version.clone())),
        };

        if !is_valid_sha256_hex(&expected) {
            return Err(ReleaseError::MissingDigest(format!(
                "{}: malformed SHA-256 digest",
                asset.version
            )));
        }

        let resp = self
            .client
            .get(&asset.download_url)
            .timeout(ARCHIVE_DOWNLOAD_TIMEOUT)
            .send()
            .await?
            .error_for_status()?;

        if resp.content_length().is_some_and(|s| s > MAX_ARCHIVE_BYTES) {
            return Err(ReleaseError::ArchiveTooLarge {
                limit: MAX_ARCHIVE_BYTES,
            });
        }
        let total_bytes = asset
            .size
            .filter(|&s| s > 0 && s <= MAX_ARCHIVE_BYTES)
            .or_else(|| {
                resp.content_length()
                    .filter(|&s| s > 0 && s <= MAX_ARCHIVE_BYTES)
            })
            .unwrap_or(0);

        let mut bytes: Vec<u8> = Vec::new();
        let mut hasher = Sha256::new();
        let mut received: u64 = 0;
        let mut last_reported: u64 = 0;
        let mut stream = resp.bytes_stream();
        while let Some(chunk_res) = stream.next().await {
            let chunk = chunk_res?;
            received = received.saturating_add(chunk.len() as u64);
            if received > MAX_ARCHIVE_BYTES {
                return Err(ReleaseError::ArchiveTooLarge {
                    limit: MAX_ARCHIVE_BYTES,
                });
            }
            hasher.update(&chunk);
            bytes.extend_from_slice(&chunk);
            if received.saturating_sub(last_reported) >= PROGRESS_EMIT_STEP_BYTES {
                last_reported = received;
                on_progress(received, total_bytes);
            }
        }
        if received != last_reported {
            on_progress(received, total_bytes);
        }

        let actual = hex::encode(hasher.finalize());
        if actual != expected {
            return Err(ReleaseError::ChecksumMismatch { expected, actual });
        }

        Ok((bytes, expected))
    }
}

#[must_use]
pub fn current_target_triple() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "aarch64-apple-darwin",
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("windows", "x86_64") => "x86_64-pc-windows-msvc",
        _ => "unknown",
    }
}

fn choose_release_error(web_err: ReleaseError, api_err: ReleaseError) -> ReleaseError {
    let api_rate_limited = matches!(
        &api_err,
        ReleaseError::Http(err)
            if matches!(classify_reqwest_error(err), DownloadErrorKind::HttpStatus(403 | 429))
    );
    let web_connectivity_failure = matches!(
        &web_err,
        ReleaseError::Http(err)
            if matches!(
                classify_reqwest_error(err),
                DownloadErrorKind::Timeout
                    | DownloadErrorKind::DnsLookup
                    | DownloadErrorKind::ConnectionRefused
                    | DownloadErrorKind::Connection
                    | DownloadErrorKind::Tls
            )
    );
    if api_rate_limited && web_connectivity_failure {
        web_err
    } else {
        api_err
    }
}

fn validate_release_tag(tag: &str) -> Result<(), ReleaseError> {
    if !crate::store::is_safe_release_tag(tag) {
        return Err(ReleaseError::InvalidTag(tag.to_string()));
    }
    Ok(())
}

fn decode_tag_plus(raw: &str) -> String {
    raw.replace("%2B", "+").replace("%2b", "+")
}

fn parse_atom_latest_tag(xml: &str) -> Option<String> {
    const MARKER: &str = "/releases/tag/";
    let start = xml.find(MARKER)? + MARKER.len();
    let rest = &xml[start..];
    let end = rest
        .find(|c: char| matches!(c, '"' | '\'' | '<' | '>' | '?' | '#') || c.is_whitespace())
        .unwrap_or(rest.len());
    let tag = rest[..end].trim();
    if tag.is_empty() {
        None
    } else {
        Some(decode_tag_plus(tag))
    }
}

fn is_valid_sha256_hex(digest: &str) -> bool {
    digest.len() == 64 && digest.bytes().all(|b| b.is_ascii_hexdigit())
}

fn extract_sha256_digest(section: &str) -> Option<String> {
    const PREFIX: &str = "sha256:";
    let mut cursor = 0;
    while let Some(rel) = section[cursor..].find(PREFIX) {
        let hex_start = cursor + rel + PREFIX.len();
        let rest = &section[hex_start..];
        if let Some(candidate_bytes) = rest.as_bytes().get(..64) {
            let next_is_hex = rest.as_bytes().get(64).is_some_and(u8::is_ascii_hexdigit);
            if candidate_bytes.iter().all(u8::is_ascii_hexdigit) && !next_is_hex {
                let hex_lower: String = candidate_bytes
                    .iter()
                    .map(|b| b.to_ascii_lowercase() as char)
                    .collect();
                return Some(format!("{PREFIX}{hex_lower}"));
            }
        }
        cursor = hex_start;
    }
    None
}

fn parse_expanded_assets_html(html: &str, web_base: &str, tag: &str) -> Vec<GhAsset> {
    let Ok(base_url) = Url::parse(web_base.trim_end_matches('/')) else {
        return Vec::new();
    };
    let expected_tag = decode_tag_plus(tag);
    if expected_tag.is_empty() {
        return Vec::new();
    }
    let repo_prefix = base_url.path().trim_end_matches('/');
    let download_prefix = format!("{repo_prefix}/releases/download/");

    let mut matches: Vec<(usize, String, String)> = Vec::new();
    let mut cursor = 0;
    while let Some(rel_pos) = html[cursor..].find("href=\"") {
        let href_start = cursor + rel_pos;
        let val_start = href_start + "href=\"".len();
        let Some(val_end_rel) = html[val_start..].find('"') else {
            break;
        };
        let href_val = &html[val_start..val_start + val_end_rel];
        cursor = val_start + val_end_rel + 1;

        let Ok(resolved) = base_url.join(href_val) else {
            continue;
        };
        if resolved.scheme() != base_url.scheme()
            || resolved.host_str() != base_url.host_str()
            || resolved.port_or_known_default() != base_url.port_or_known_default()
        {
            continue;
        }
        let Some(after_download) = resolved.path().strip_prefix(&download_prefix) else {
            continue;
        };
        let Some((href_tag, name)) = after_download.split_once('/') else {
            continue;
        };
        if decode_tag_plus(href_tag) != expected_tag {
            continue;
        }
        if name.is_empty() || name.contains('/') || name == "." || name == ".." {
            continue;
        }

        matches.push((href_start, decode_tag_plus(name), resolved.to_string()));
    }

    matches
        .iter()
        .enumerate()
        .map(|(idx, (start, name, browser_download_url))| {
            let end = matches
                .get(idx + 1)
                .map_or(html.len(), |(next_start, _, _)| *next_start);
            let digest = extract_sha256_digest(&html[*start..end]);
            GhAsset {
                name: name.clone(),
                browser_download_url: browser_download_url.clone(),
                digest,
                size: None,
            }
        })
        .collect()
}

fn validate_asset_urls(web_base: &str, asset: &ReleaseAsset) -> Result<String, ReleaseError> {
    validate_release_tag(&asset.version)?;
    let prefix = format!("{}/releases/download/", web_base.trim_end_matches('/'));
    let download = decode_tag_plus(&asset.download_url);
    let (tag, name) = download
        .strip_prefix(&prefix)
        .and_then(|path| path.split_once('/'))
        .ok_or(ReleaseError::InvalidUrl)?;
    if tag.strip_prefix('v').unwrap_or(tag) != asset.version
        || name != asset.archive_name
        || name.starts_with('.')
        || name.contains("..")
        || !name.ends_with(".tar.gz")
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b".-_+".contains(&b))
        || asset
            .sha256_url
            .as_deref()
            .is_some_and(|url| decode_tag_plus(url) != format!("{download}.sha256"))
    {
        return Err(ReleaseError::InvalidUrl);
    }
    Ok(tag.to_owned())
}

fn select_release_asset(
    web_base: &str,
    tag_name: &str,
    assets: &[GhAsset],
    target: &str,
) -> Result<ReleaseAsset, ReleaseError> {
    validate_release_tag(tag_name)?;
    let version = tag_name.strip_prefix('v').unwrap_or(tag_name).to_string();
    let archive_suffix = format!("{target}.tar.gz");
    let asset = assets
        .iter()
        .find(|a| a.name.ends_with(&archive_suffix))
        .ok_or_else(|| ReleaseError::NoMatchingAsset(target.into()))?;

    let sha_name = format!("{}.sha256", asset.name);
    let sha256_url = assets
        .iter()
        .find(|a| a.name == sha_name)
        .map(|a| a.browser_download_url.clone());

    let github_digest = asset
        .digest
        .as_deref()
        .and_then(|d| d.strip_prefix("sha256:"))
        .map(str::to_string);

    let selected = ReleaseAsset {
        version,
        archive_name: asset.name.clone(),
        download_url: asset.browser_download_url.clone(),
        sha256_url,
        github_digest,
        size: asset.size,
    };
    if validate_asset_urls(web_base, &selected)? != tag_name {
        return Err(ReleaseError::InvalidUrl);
    }
    Ok(selected)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;

    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[derive(Clone)]
    struct MockResponse {
        status: u16,
        content_type: &'static str,
        body: Vec<u8>,
    }

    async fn spawn_mock_http_server(
        routes: HashMap<String, MockResponse>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind local mock listener");
        serve_mock_routes(listener, routes)
    }

    fn serve_mock_routes(
        listener: TcpListener,
        routes: HashMap<String, MockResponse>,
    ) -> (String, tokio::task::JoinHandle<()>) {
        let addr = listener.local_addr().expect("listener local addr");
        let routes = Arc::new(routes);

        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    break;
                };
                let routes = Arc::clone(&routes);
                tokio::spawn(async move {
                    let mut buf = [0u8; 4096];
                    let Ok(n) = socket.read(&mut buf).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .unwrap_or("/");

                    let resp = routes.get(path).cloned().unwrap_or(MockResponse {
                        status: 404,
                        content_type: "text/plain",
                        body: b"not found".to_vec(),
                    });
                    let reason = match resp.status {
                        200 => "OK",
                        403 => "Forbidden",
                        429 => "Too Many Requests",
                        500 => "Internal Server Error",
                        _ => "Not Found",
                    };
                    let header = format!(
                        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        resp.status,
                        reason,
                        resp.content_type,
                        resp.body.len()
                    );
                    let _ = socket.write_all(header.as_bytes()).await;
                    let _ = socket.write_all(&resp.body).await;
                });
            }
        });

        (format!("http://{addr}"), handle)
    }

    #[test]
    fn archive_and_checksum_must_match_the_same_release() {
        let name = "meow-aarch64-apple-darwin.tar.gz";
        let url = format!("{GITHUB_WEB_BASE}/releases/download/v1.2.3/{name}");
        let mut assets = [
            GhAsset {
                name: name.into(),
                browser_download_url: url.clone(),
                digest: None,
                size: None,
            },
            GhAsset {
                name: format!("{name}.sha256"),
                browser_download_url: format!("{url}.sha256"),
                digest: None,
                size: None,
            },
        ];
        let select = |items: &[GhAsset]| {
            select_release_asset(GITHUB_WEB_BASE, "v1.2.3", items, "aarch64-apple-darwin")
        };
        assert!(select(&assets).is_ok());
        for invalid in [
            url.replace("github.com", "example.invalid"),
            url.replace("v1.2.3", "v1.2.2"),
            url.replace("v1.2.3", "1.2.3"),
            url.replace("meow-rs/meow-rs", "other/project"),
            format!("{url}?query"),
        ] {
            assets[0].browser_download_url = invalid.clone();
            assert!(matches!(select(&assets), Err(ReleaseError::InvalidUrl)));
            assets[0].browser_download_url = url.clone();
            assets[1].browser_download_url = format!("{invalid}.sha256");
            assert!(matches!(select(&assets), Err(ReleaseError::InvalidUrl)));
            assets[1].browser_download_url = format!("{url}.sha256");
        }
    }

    #[test]
    fn core_redirects_require_github_release_hosts_and_https() {
        for url in [
            "https://github.com/meow-rs/meow-rs/releases/tag/v1.0.0",
            "https://release-assets.githubusercontent.com/path?signature=example",
        ] {
            assert!(allowed_redirect(&Url::parse(url).unwrap()));
        }
        for url in [
            "http://github.com/meow-rs/meow-rs/releases/tag/v1",
            "https://github.com/other/project/releases/tag/v1",
            "https://objects.githubusercontent.com.example.invalid/file",
            "https://user@release-assets.githubusercontent.com/file",
            "https://release-assets.githubusercontent.com:8443/file",
        ] {
            assert!(!allowed_redirect(&Url::parse(url).unwrap()));
        }
    }

    #[tokio::test]
    async fn release_metadata_limits_apply_with_and_without_content_length() {
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        for headers in ["Content-Length: 5\r\n", ""] {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await.unwrap();
                let response =
                    format!("HTTP/1.1 200 OK\r\n{headers}Connection: close\r\n\r\n12345");
                stream.write_all(response.as_bytes()).await.unwrap();
            });
            let request = client.get(format!("http://{addr}/metadata"));
            assert!(matches!(
                read_metadata(request, 4).await,
                Err(ReleaseError::InvalidMetadata)
            ));
            server.await.unwrap();
        }
    }

    #[tokio::test]
    async fn published_checksum_must_not_be_empty_even_with_a_github_digest() {
        let path = "/releases/download/v1.0.0/meow.tar.gz";
        let routes = HashMap::from([(
            format!("{path}.sha256"),
            MockResponse {
                status: 200,
                content_type: "text/plain",
                body: b" \n".to_vec(),
            },
        )]);
        let (base, server) = spawn_mock_http_server(routes).await;
        let client = ReleaseClient::with_endpoints(&base, &base).unwrap();
        let asset = ReleaseAsset {
            version: "1.0.0".into(),
            archive_name: "meow.tar.gz".into(),
            download_url: format!("{base}{path}"),
            sha256_url: Some(format!("{base}{path}.sha256")),
            github_digest: Some("a".repeat(64)),
            size: None,
        };
        assert!(matches!(
            client.download_verified_archive(&asset).await,
            Err(ReleaseError::MissingDigest(_))
        ));
        server.abort();
    }

    #[test]
    fn parse_atom_latest_tag_handles_alpha_stable_and_malformed() {
        let alpha_atom = r#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <id>tag:github.com,2008:https://github.com/meow-rs/meow-rs/releases</id>
  <link type="text/html" rel="alternate" href="https://github.com/meow-rs/meow-rs/releases"/>
  <entry>
    <id>tag:github.com,2008:Repository/1/Prerelease-Alpha</id>
    <link rel="alternate" type="text/html" href="https://github.com/meow-rs/meow-rs/releases/tag/Prerelease-Alpha"/>
    <title>Prerelease-Alpha</title>
  </entry>
  <entry>
    <link rel="alternate" type="text/html" href="https://github.com/meow-rs/meow-rs/releases/tag/v0.30.0"/>
  </entry>
</feed>"#;
        assert_eq!(
            parse_atom_latest_tag(alpha_atom).as_deref(),
            Some("Prerelease-Alpha")
        );

        let stable_atom = r#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/v0.30.0"/></entry></feed>"#;
        assert_eq!(
            parse_atom_latest_tag(stable_atom).as_deref(),
            Some("v0.30.0")
        );

        assert_eq!(parse_atom_latest_tag(""), None);
        assert_eq!(parse_atom_latest_tag("<feed><entry></entry></feed>"), None);
        assert_eq!(
            parse_atom_latest_tag(
                r#"<link href="https://github.com/meow-rs/meow-rs/releases/tag/"/>"#
            ),
            None
        );
    }

    #[test]
    fn validate_release_tag_rejects_unsafe_characters() {
        assert!(validate_release_tag("v0.30.0").is_ok());
        assert!(validate_release_tag("Prerelease-Alpha").is_ok());

        for bad in [
            "",
            "v0.30.0/extra",
            "../secret",
            "v1?foo=bar",
            "v1#frag",
            "v1 0",
        ] {
            assert!(
                matches!(validate_release_tag(bad), Err(ReleaseError::InvalidTag(_))),
                "expected InvalidTag for {bad:?}"
            );
        }
    }

    #[test]
    fn parse_expanded_assets_html_extracts_urls_and_isolated_digests() {
        let digest_a = "a".repeat(64);
        let digest_b = "b".repeat(64);
        let html = format!(
            r#"<ul>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-x86_64-unknown-linux-gnu.tar.gz">linux</a>
    <!-- intentionally no digest on first asset to ensure no bleed from next asset -->
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-aarch64-apple-darwin.tar.gz">macos</a>
    <clipboard-copy value="sha256:{digest_a}">sha256:{digest_a}</clipboard-copy>
  </li>
  <li>
    <a href="https://github.com/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-aarch64-apple-darwin.tar.gz.sha256">sha</a>
    <span>sha256:{digest_b}</span>
  </li>
</ul>"#
        );

        let assets =
            parse_expanded_assets_html(&html, "https://github.com/meow-rs/meow-rs", "v0.30.0");
        assert_eq!(assets.len(), 3);
        assert_eq!(
            assets[0].name,
            "meow-v0.30.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            assets[0].browser_download_url,
            "https://github.com/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-x86_64-unknown-linux-gnu.tar.gz"
        );
        assert_eq!(
            assets[0].digest, None,
            "digest from next asset must not bleed into previous asset"
        );

        assert_eq!(assets[1].name, "meow-v0.30.0-aarch64-apple-darwin.tar.gz");
        assert_eq!(
            assets[1].browser_download_url,
            "https://github.com/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-aarch64-apple-darwin.tar.gz"
        );
        assert_eq!(
            assets[1].digest.as_deref(),
            Some(format!("sha256:{digest_a}").as_str())
        );

        assert_eq!(
            assets[2].name,
            "meow-v0.30.0-aarch64-apple-darwin.tar.gz.sha256"
        );
        assert_eq!(
            assets[2].browser_download_url,
            "https://github.com/meow-rs/meow-rs/releases/download/v0.30.0/meow-v0.30.0-aarch64-apple-darwin.tar.gz.sha256"
        );
        assert_eq!(
            assets[2].digest.as_deref(),
            Some(format!("sha256:{digest_b}").as_str())
        );
    }

    #[tokio::test]
    async fn web_primary_succeeds_for_stable_and_alpha_even_when_api_returns_403() {
        let target = current_target_triple();
        let stable_archive = format!("meow-v0.30.0-{target}.tar.gz");
        let stable_payload = b"stable-meow-archive-bytes".to_vec();
        let stable_digest = hex::encode(Sha256::digest(&stable_payload));

        let alpha_archive = format!("meow-Prerelease-Alpha-{target}.tar.gz");
        let alpha_payload = b"alpha-meow-archive-bytes".to_vec();
        let alpha_digest = hex::encode(Sha256::digest(&alpha_payload));

        let mut routes = HashMap::new();
        routes.insert(
            "/repos/meow-rs/meow-rs/releases".to_string(),
            MockResponse {
                status: 403,
                content_type: "application/json",
                body: br#"{"message":"API rate limit exceeded"}"#.to_vec(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/latest".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/json",
                body: br#"{"tag_name":"v0.30.0"}"#.to_vec(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/v0.30.0".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<ul>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/v0.30.0/{stable_archive}">archive</a>
    <span>sha256:{stable_digest}</span>
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/v0.30.0/{stable_archive}.sha256">sha</a>
  </li>
</ul>"#
                )
                .into_bytes(),
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/v0.30.0/{stable_archive}"),
            MockResponse {
                status: 200,
                content_type: "application/octet-stream",
                body: stable_payload.clone(),
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/v0.30.0/{stable_archive}.sha256"),
            MockResponse {
                status: 200,
                content_type: "text/plain",
                body: format!("{stable_digest}  {stable_archive}\n").into_bytes(),
            },
        );

        routes.insert(
            "/meow-rs/meow-rs/releases.atom".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/atom+xml",
                body: br#"<?xml version="1.0" encoding="UTF-8"?>
<feed xmlns="http://www.w3.org/2005/Atom">
  <entry>
    <link rel="alternate" type="text/html" href="https://github.com/meow-rs/meow-rs/releases/tag/Prerelease-Alpha"/>
  </entry>
</feed>"#
                    .to_vec(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/Prerelease-Alpha".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<ul>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}">archive</a>
    <span>sha256:{alpha_digest}</span>
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256">sha</a>
  </li>
</ul>"#
                )
                .into_bytes(),
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}"),
            MockResponse {
                status: 200,
                content_type: "application/octet-stream",
                body: alpha_payload.clone(),
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256"),
            MockResponse {
                status: 200,
                content_type: "text/plain",
                body: format!("{alpha_digest}  {alpha_archive}\n").into_bytes(),
            },
        );

        let (base_url, server) = spawn_mock_http_server(routes).await;
        let client = ReleaseClient::with_endpoints(
            format!("{base_url}/meow-rs/meow-rs"),
            format!("{base_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("construct test client");

        let stable = client
            .fetch_latest_asset(UpdateChannel::Stable)
            .await
            .expect("stable web lookup should succeed despite API 403");
        assert_eq!(stable.version, "0.30.0");
        assert_eq!(stable.archive_name, stable_archive);
        assert_eq!(
            stable.github_digest.as_deref(),
            Some(stable_digest.as_str())
        );
        assert!(stable.sha256_url.is_some());

        let (bytes, verified_digest) = client
            .download_verified_archive(&stable)
            .await
            .expect("stable archive verification should succeed");
        assert_eq!(bytes, stable_payload);
        assert_eq!(verified_digest, stable_digest);

        let alpha = client
            .fetch_latest_asset(UpdateChannel::Alpha)
            .await
            .expect("alpha web lookup should succeed despite API 403");
        assert_eq!(alpha.version, "Prerelease-Alpha");
        assert_eq!(alpha.archive_name, alpha_archive);
        assert_eq!(alpha.github_digest.as_deref(), Some(alpha_digest.as_str()));
        assert!(alpha.sha256_url.is_some());

        let (alpha_bytes, alpha_verified) = client
            .download_verified_archive(&alpha)
            .await
            .expect("alpha archive verification should succeed");
        assert_eq!(alpha_bytes, alpha_payload);
        assert_eq!(alpha_verified, alpha_digest);

        server.abort();
    }

    #[tokio::test]
    async fn falls_back_to_api_when_web_returns_500() {
        let target = current_target_triple();
        let archive_name = format!("meow-v0.31.0-{target}.tar.gz");
        let digest = "c".repeat(64);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!(
            "http://{}/meow-rs/meow-rs/releases/download/v0.31.0",
            listener.local_addr().unwrap()
        );

        let mut routes = HashMap::new();
        routes.insert(
            "/meow-rs/meow-rs/releases/latest".to_string(),
            MockResponse {
                status: 500,
                content_type: "text/plain",
                body: b"internal server error".to_vec(),
            },
        );
        routes.insert(
            "/repos/meow-rs/meow-rs/releases".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/json",
                body: serde_json::json!([
                    {
                        "tag_name": "v0.31.0",
                        "prerelease": false,
                        "draft": false,
                        "assets": [
                            {
                                "name": archive_name,
                                "browser_download_url": format!("{base}/{archive_name}"),
                                "digest": format!("sha256:{digest}")
                            },
                            {
                                "name": format!("{archive_name}.sha256"),
                                "browser_download_url": format!("{base}/{archive_name}.sha256"),
                                "digest": null
                            }
                        ]
                    }
                ])
                .to_string()
                .into_bytes(),
            },
        );

        let (base_url, server) = serve_mock_routes(listener, routes);
        let client = ReleaseClient::with_endpoints(
            format!("{base_url}/meow-rs/meow-rs"),
            format!("{base_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("construct test client");

        let asset = client
            .fetch_latest_asset(UpdateChannel::Stable)
            .await
            .expect("API fallback should succeed when web returns 500");
        assert_eq!(asset.version, "0.31.0");
        assert_eq!(asset.archive_name, archive_name);
        assert_eq!(asset.github_digest.as_deref(), Some(digest.as_str()));
        assert!(asset.sha256_url.is_some());

        server.abort();
    }

    #[tokio::test]
    async fn user_summary_zh_reports_rate_limit_for_403_and_429() {
        let mut routes = HashMap::new();
        routes.insert(
            "/status/403".to_string(),
            MockResponse {
                status: 403,
                content_type: "text/plain",
                body: b"rate limit exceeded".to_vec(),
            },
        );
        routes.insert(
            "/status/429".to_string(),
            MockResponse {
                status: 429,
                content_type: "text/plain",
                body: b"too many requests".to_vec(),
            },
        );

        let (base_url, server) = spawn_mock_http_server(routes).await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .build()
            .expect("build http client");

        for code in [403u16, 429u16] {
            let err = http
                .get(format!("{base_url}/status/{code}"))
                .send()
                .await
                .expect("request completes")
                .error_for_status()
                .expect_err("non-2xx returns error");
            let release_err = ReleaseError::Http(err);
            assert_eq!(
                release_err.user_summary_zh(),
                format!("内核更新源请求频率受限（HTTP {code}），请稍后重试或切换代理节点。")
            );
        }

        server.abort();
    }

    #[test]
    fn extract_sha256_digest_does_not_panic_on_multibyte_utf8_boundary() {
        let valid_hex = "a".repeat(64);
        let section = format!(
            "sha256:{}中文字符超过六十四字节边界 followed by sha256:{valid_hex}",
            "0".repeat(63)
        );
        assert_eq!(
            extract_sha256_digest(&section).as_deref(),
            Some(format!("sha256:{valid_hex}").as_str())
        );

        let only_utf8 = format!("sha256:{}", "中".repeat(30));
        assert_eq!(extract_sha256_digest(&only_utf8), None);
    }

    #[test]
    fn parse_expanded_assets_html_rejects_foreign_hosts_wrong_repos_and_http_downgrade() {
        let html = r#"<ul>
  <li><a href="https://evil.example/meow-rs/meow-rs/releases/download/v0.30.0/evil.tar.gz">evil host</a></li>
  <li><a href="//evil.example/meow-rs/meow-rs/releases/download/v0.30.0/scheme-rel.tar.gz">scheme rel</a></li>
  <li><a href="http://github.com/meow-rs/meow-rs/releases/download/v0.30.0/http.tar.gz">http downgrade</a></li>
  <li><a href="/other-org/meow-rs/releases/download/v0.30.0/other-repo.tar.gz">wrong repo</a></li>
  <li><a href="/meow-rs/meow-rs/releases/download/v0.30.0/sub/nested.tar.gz">nested</a></li>
  <li><a href="/meow-rs/meow-rs/releases/download/v0.30.0/legit.tar.gz">legit</a></li>
</ul>"#;
        let assets =
            parse_expanded_assets_html(html, "https://github.com/meow-rs/meow-rs", "v0.30.0");
        assert_eq!(assets.len(), 1);
        assert_eq!(assets[0].name, "legit.tar.gz");
        assert_eq!(
            assets[0].browser_download_url,
            "https://github.com/meow-rs/meow-rs/releases/download/v0.30.0/legit.tar.gz"
        );
    }

    #[tokio::test]
    async fn download_verified_archive_rejects_tampered_bytes_and_prod_client_enforces_https_only()
    {
        let target = current_target_triple();
        let archive_name = format!("meow-v0.30.0-{target}.tar.gz");
        let good_payload = b"authentic-meow-archive".to_vec();
        let tampered_payload = b"tampered-meow-archive!".to_vec();
        let expected_digest = hex::encode(Sha256::digest(&good_payload));

        let mut routes = HashMap::new();
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/v0.30.0/{archive_name}"),
            MockResponse {
                status: 200,
                content_type: "application/octet-stream",
                body: tampered_payload,
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/download/v0.30.0/{archive_name}.sha256"),
            MockResponse {
                status: 200,
                content_type: "text/plain",
                body: format!("{expected_digest}  {archive_name}\n").into_bytes(),
            },
        );

        let (base_url, server) = spawn_mock_http_server(routes).await;
        let test_client = ReleaseClient::with_endpoints(
            format!("{base_url}/meow-rs/meow-rs"),
            format!("{base_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("test client");

        let asset = ReleaseAsset {
            version: "0.30.0".into(),
            archive_name: archive_name.clone(),
            download_url: format!(
                "{base_url}/meow-rs/meow-rs/releases/download/v0.30.0/{archive_name}"
            ),
            sha256_url: Some(format!(
                "{base_url}/meow-rs/meow-rs/releases/download/v0.30.0/{archive_name}.sha256"
            )),
            github_digest: Some(expected_digest.clone()),
            size: None,
        };

        let err = test_client
            .download_verified_archive_with_progress(&asset, |_, _| {})
            .await
            .expect_err("tampered bytes must fail checksum verification");
        assert!(
            matches!(err, ReleaseError::ChecksumMismatch { ref expected, .. } if expected == &expected_digest),
            "expected ChecksumMismatch, got {err:?}"
        );

        let prod_client = ReleaseClient::new(None).expect("prod client");
        let http_err = prod_client
            .download_verified_archive(&asset)
            .await
            .expect_err("production ReleaseClient must reject http:// URL");
        assert!(
            matches!(http_err, ReleaseError::InvalidUrl),
            "expected source rejection, got {http_err:?}"
        );

        server.abort();
    }

    #[tokio::test]
    async fn check_update_handles_semver_build_metadata_on_stable_and_alpha_channels() {
        let target = current_target_triple();
        let stable_archive = format!("meow-v0.31.2-{target}.tar.gz");
        let alpha_tag = "v0.31.2-alpha+f93bcf5";
        let alpha_archive = format!("meow-{alpha_tag}-{target}.tar.gz");
        let digest = "d".repeat(64);

        let mut routes = HashMap::new();
        routes.insert(
            "/meow-rs/meow-rs/releases/latest".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/json",
                body: serde_json::json!({ "tag_name": "v0.31.2" })
                    .to_string()
                    .into_bytes(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/v0.31.2".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<a href="/meow-rs/meow-rs/releases/download/v0.31.2/{stable_archive}">bin</a> sha256:{digest}"#
                )
                .into_bytes(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases.atom".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/atom+xml",
                body: format!(
                    r#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/{}"/></entry></feed>"#,
                    alpha_tag.replace('+', "%2B")
                )
                .into_bytes(),
            },
        );
        routes.insert(
            format!("/meow-rs/meow-rs/releases/expanded_assets/{alpha_tag}"),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<a href="/meow-rs/meow-rs/releases/download/v0.31.2-alpha%2Bf93bcf5/{alpha_archive}">bin</a> sha256:{digest}"#
                )
                .into_bytes(),
            },
        );

        let (base_url, server) = spawn_mock_http_server(routes).await;
        let client = ReleaseClient::with_endpoints(
            format!("{base_url}/meow-rs/meow-rs"),
            format!("{base_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("construct test client");

        let same_stable = client
            .check_update("0.31.2+e82adf4", None, UpdateChannel::Stable)
            .await
            .expect("stable check for same version with +build");
        assert_eq!(same_stable.latest_version, "0.31.2");
        assert!(!same_stable.is_newer);

        let alpha_to_stable = client
            .check_update("0.31.2-alpha+e82adf4", None, UpdateChannel::Stable)
            .await
            .expect("stable check from alpha +build");
        assert!(alpha_to_stable.is_newer);

        let alpha_new_build = client
            .check_update("0.31.2-alpha+e82adf4", None, UpdateChannel::Alpha)
            .await
            .expect("alpha check with different +build");
        assert_eq!(alpha_new_build.latest_version, "0.31.2-alpha+f93bcf5");
        assert!(alpha_new_build.is_newer);

        let alpha_same_build = client
            .check_update("0.31.2-alpha+f93bcf5", None, UpdateChannel::Alpha)
            .await
            .expect("alpha check with identical +build");
        assert!(!alpha_same_build.is_newer);

        let stable_vs_alpha = client
            .check_update("0.31.2+e82adf4", None, UpdateChannel::Alpha)
            .await
            .expect("alpha check from newer stable +build");
        assert!(!stable_vs_alpha.is_newer);

        server.abort();
    }

    #[test]
    fn parse_expanded_assets_html_matches_literal_plus_uppercase_and_lowercase_percent_encoding() {
        let digest = "e".repeat(64);
        let web_base = "https://github.com/meow-rs/meow-rs";

        for (tag, href_segments) in [
            (
                "v0.31.2-alpha+e82adf4",
                [
                    "v0.31.2-alpha+e82adf4",
                    "v0.31.2-alpha%2Be82adf4",
                    "v0.31.2-alpha%2be82adf4",
                ],
            ),
            (
                "v0.31.2+e82adf4",
                ["v0.31.2+e82adf4", "v0.31.2%2Be82adf4", "v0.31.2%2be82adf4"],
            ),
        ] {
            for seg in href_segments {
                let html = format!(
                    r#"<ul>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/{seg}/meow-{tag}-aarch64-apple-darwin.tar.gz">bin</a>
    <span>sha256:{digest}</span>
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/{seg}/meow-{tag}-aarch64-apple-darwin.tar.gz.sha256">sha</a>
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/{}/wrong-case.tar.gz">wrong case</a>
  </li>
  <li>
    <a href="/meow-rs/meow-rs/releases/download/{}/double-encoded.tar.gz">double encoded</a>
  </li>
</ul>"#,
                    tag.replace("e82adf4", "E82ADF4").replace('+', "%2b"),
                    tag.replace('+', "%252b"),
                );

                let assets = parse_expanded_assets_html(&html, web_base, tag);
                assert_eq!(assets.len(), 2, "tag={tag} seg={seg}");
                assert_eq!(
                    assets[0].name,
                    format!("meow-{tag}-aarch64-apple-darwin.tar.gz")
                );
                assert_eq!(
                    assets[0].browser_download_url,
                    format!(
                        "{web_base}/releases/download/{seg}/meow-{tag}-aarch64-apple-darwin.tar.gz"
                    )
                );
                assert_eq!(
                    assets[0].digest.as_deref(),
                    Some(format!("sha256:{digest}").as_str())
                );
                assert_eq!(
                    assets[1].name,
                    format!("meow-{tag}-aarch64-apple-darwin.tar.gz.sha256")
                );
            }
        }

        let atom_lower = r#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/v0.31.2-alpha%2be82adf4"/></entry></feed>"#;
        assert_eq!(
            parse_atom_latest_tag(atom_lower).as_deref(),
            Some("v0.31.2-alpha+e82adf4")
        );
    }

    #[tokio::test]
    async fn check_update_recognizes_rolling_alpha_by_sha256_and_detects_stable_switch() {
        let target = current_target_triple();
        let alpha_archive = format!("meow-alpha-d0ab7e4-{target}.tar.gz");
        let alpha_sha = "a".repeat(64);
        let other_sha = "b".repeat(64);
        let stable_archive = format!("meow-v0.31.3-{target}.tar.gz");
        let stable_sha = "c".repeat(64);

        let mut routes = HashMap::new();
        routes.insert(
            "/meow-rs/meow-rs/releases.atom".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/atom+xml",
                body: br#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/Prerelease-Alpha"/></entry></feed>"#.to_vec(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/Prerelease-Alpha".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}">bin</a> sha256:{alpha_sha}"#
                )
                .into_bytes(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/latest".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/json",
                body: br#"{"tag_name":"v0.31.3"}"#.to_vec(),
            },
        );
        routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/v0.31.3".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<a href="/meow-rs/meow-rs/releases/download/v0.31.3/{stable_archive}">bin</a> sha256:{stable_sha}"#
                )
                .into_bytes(),
            },
        );

        let (base_url, server) = spawn_mock_http_server(routes).await;
        let client = ReleaseClient::with_endpoints(
            format!("{base_url}/meow-rs/meow-rs"),
            format!("{base_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("construct test client");

        let same_alpha = client
            .check_update(
                "0.31.3-alpha+d0ab7e4",
                Some(&alpha_sha.to_ascii_uppercase()),
                UpdateChannel::Alpha,
            )
            .await
            .expect("alpha check with matching sha256");
        assert_eq!(same_alpha.latest_version, "Prerelease-Alpha");
        assert!(!same_alpha.is_newer);

        let newer_alpha = client
            .check_update(
                "0.31.3-alpha+d0ab7e4",
                Some(&other_sha),
                UpdateChannel::Alpha,
            )
            .await
            .expect("alpha check with different sha256");
        assert_eq!(newer_alpha.latest_version, "Prerelease-Alpha");
        assert!(newer_alpha.is_newer);

        let switch_to_stable = client
            .check_update(
                "0.31.3-alpha+d0ab7e4",
                Some(&alpha_sha),
                UpdateChannel::Stable,
            )
            .await
            .expect("stable check from alpha");
        assert_eq!(switch_to_stable.latest_version, "0.31.3");
        assert!(switch_to_stable.is_newer);
        server.abort();

        let mut fallback_routes = HashMap::new();
        fallback_routes.insert(
            "/meow-rs/meow-rs/releases.atom".to_string(),
            MockResponse {
                status: 200,
                content_type: "application/atom+xml",
                body: br#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/Prerelease-Alpha"/></entry></feed>"#.to_vec(),
            },
        );
        fallback_routes.insert(
            "/meow-rs/meow-rs/releases/expanded_assets/Prerelease-Alpha".to_string(),
            MockResponse {
                status: 200,
                content_type: "text/html",
                body: format!(
                    r#"<ul>
  <li><a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}">bin</a></li>
  <li><a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256">sha</a></li>
</ul>"#
                )
                .into_bytes(),
            },
        );
        fallback_routes.insert(
            format!("/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256"),
            MockResponse {
                status: 200,
                content_type: "text/plain",
                body: format!("{alpha_sha}  {alpha_archive}\n").into_bytes(),
            },
        );
        let (fb_url, fb_server) = spawn_mock_http_server(fallback_routes).await;
        let fb_client = ReleaseClient::with_endpoints(
            format!("{fb_url}/meow-rs/meow-rs"),
            format!("{fb_url}/repos/meow-rs/meow-rs/releases"),
        )
        .expect("construct fallback test client");

        let fb_same = fb_client
            .check_update(
                "0.31.3-alpha+d0ab7e4",
                Some(&alpha_sha),
                UpdateChannel::Alpha,
            )
            .await
            .expect("alpha fallback check matching .sha256");
        assert!(!fb_same.is_newer);

        let fb_diff = fb_client
            .check_update(
                "0.31.3-alpha+d0ab7e4",
                Some(&other_sha),
                UpdateChannel::Alpha,
            )
            .await
            .expect("alpha fallback check mismatching .sha256");
        assert!(fb_diff.is_newer);
        fb_server.abort();
    }

    #[tokio::test]
    async fn check_update_degrades_gracefully_when_rolling_alpha_sha256_fallback_fails_or_is_malformed()
     {
        let target = current_target_triple();
        let alpha_archive = format!("meow-alpha-d0ab7e4-{target}.tar.gz");
        let alpha_sha = "a".repeat(64);
        let atom_body = br#"<feed><entry><link href="https://github.com/meow-rs/meow-rs/releases/tag/Prerelease-Alpha"/></entry></feed>"#.to_vec();
        let assets_html = format!(
            r#"<ul>
  <li><a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}">bin</a></li>
  <li><a href="/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256">sha</a></li>
</ul>"#
        )
        .into_bytes();

        for (label, sha_resp) in [
            (
                "http-500",
                MockResponse {
                    status: 500,
                    content_type: "text/plain",
                    body: b"internal server error".to_vec(),
                },
            ),
            (
                "malformed-non-hex",
                MockResponse {
                    status: 200,
                    content_type: "text/plain",
                    body: format!("not-a-valid-sha256-digest  {alpha_archive}\n").into_bytes(),
                },
            ),
        ] {
            let mut routes = HashMap::new();
            routes.insert(
                "/meow-rs/meow-rs/releases.atom".to_string(),
                MockResponse {
                    status: 200,
                    content_type: "application/atom+xml",
                    body: atom_body.clone(),
                },
            );
            routes.insert(
                "/meow-rs/meow-rs/releases/expanded_assets/Prerelease-Alpha".to_string(),
                MockResponse {
                    status: 200,
                    content_type: "text/html",
                    body: assets_html.clone(),
                },
            );
            routes.insert(
                format!(
                    "/meow-rs/meow-rs/releases/download/Prerelease-Alpha/{alpha_archive}.sha256"
                ),
                sha_resp,
            );

            let (base_url, server) = spawn_mock_http_server(routes).await;
            let client = ReleaseClient::with_endpoints(
                format!("{base_url}/meow-rs/meow-rs"),
                format!("{base_url}/repos/meow-rs/meow-rs/releases"),
            )
            .expect("construct test client");

            let info = client
                .check_update(
                    "0.31.3-alpha+d0ab7e4",
                    Some(&alpha_sha),
                    UpdateChannel::Alpha,
                )
                .await
                .unwrap_or_else(|err| {
                    panic!("{label}: check_update must degrade gracefully, got {err:?}")
                });
            assert_eq!(info.latest_version, "Prerelease-Alpha", "{label}");
            assert_eq!(info.channel, UpdateChannel::Alpha, "{label}");
            assert_eq!(
                info.compatibility,
                meowoo_model::CompatibilityStatus::UnverifiedHigher,
                "{label}"
            );
            assert!(
                info.is_newer,
                "{label}: unreadable .sha256 fallback must degrade to is_newer=true"
            );
            server.abort();
        }
    }
}
