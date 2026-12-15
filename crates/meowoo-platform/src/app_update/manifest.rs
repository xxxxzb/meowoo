//! Signed update manifest schema v1, strict GitHub release URL validation, and streaming downloader.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures_util::StreamExt as _;
use meowoo_model::{AppUpdateOffer, AppVersion};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use thiserror::Error;
use tokio::io::AsyncWriteExt as _;
use url::Url;

use super::EMBEDDED_UPDATE_PUBLIC_KEY;
use super::verify::{
    VerifyError, parse_signature_base64, parse_verifying_key_base64, verify_canonical_signature,
};

pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
const GITHUB_HOST: &str = "github.com";
const GITHUB_RELEASES_PREFIX: &str = "/xxxxzb/meowoo/releases/";
const GITHUB_RELEASE_TAG_PREFIX: &str = "/xxxxzb/meowoo/releases/tag/v";
const ALLOWED_REDIRECT_HOSTS: &[&str] = &[
    "github.com",
    "objects.githubusercontent.com",
    "release-assets.githubusercontent.com",
    "github-releases.githubusercontent.com",
];
const MAX_MANIFEST_BYTES: usize = 256 * 1024;
const MAX_ARCHIVE_BYTES: u64 = 512 * 1024 * 1024;
const PROGRESS_EMIT_STEP_BYTES: u64 = 128 * 1024;

#[derive(Debug, Error)]
pub enum ManifestError {
    #[error("HTTP 请求失败: {}", format_http_error(.0))]
    Http(#[from] reqwest::Error),
    #[error("解析更新清单失败: {0}")]
    Json(#[from] serde_json::Error),
    #[error("文件读写失败: {0}")]
    Io(#[from] std::io::Error),
    #[error("不支持的清单架构版本: {0}")]
    UnsupportedSchemaVersion(u32),
    #[error("更新链接不符合安全策略: {0}")]
    InvalidUrl(String),
    #[error("清单版本号格式无效: {0}")]
    InvalidVersion(String),
    #[error("清单缺少平台 {0} 的安装包")]
    MissingPlatform(String),
    #[error("安装包名称不匹配: 预期 {expected}，实际 {actual}")]
    InvalidAssetName { expected: String, actual: String },
    #[error("安装包大小非法: {0}")]
    InvalidSize(u64),
    #[error("安装包 SHA-256 格式无效")]
    InvalidSha256,
    #[error("安装包缺少 Ed25519 签名")]
    MissingSignature,
    #[error("内置签名公钥格式无效")]
    InvalidPublicKey,
    #[error("清单 Ed25519 签名校验失败")]
    InvalidSignature,
    #[error("下载体积超过声明大小（预期 {expected} 字节，实际已超过）")]
    ArchiveTooLarge { expected: u64 },
    #[error("更新清单体积过大")]
    ManifestTooLarge,
}

/// Explicit outbound proxy routing policy; never reads ambient OS proxy settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyRoute {
    LoopbackMixedPort(u16),
    Direct,
}

/// Allowed URL trust policy for manifest and archive downloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UrlPolicy {
    ProductionGithubOnly,
    AllowLoopbackHttpForTesting,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateManifest {
    pub schema_version: u32,
    pub version: String,
    pub published_at: String,
    pub release_url: String,
    #[serde(default)]
    pub notes: Option<String>,
    pub platforms: BTreeMap<String, PlatformAsset>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlatformAsset {
    pub asset_name: String,
    pub url: String,
    pub size: u64,
    pub sha256: String,
    pub signature: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ValidatedRelease {
    pub version: AppVersion,
    pub version_str: String,
    pub published_at: String,
    pub release_url: String,
    pub notes: Option<String>,
    pub arch: String,
    pub asset: PlatformAsset,
}

impl ValidatedRelease {
    #[must_use]
    pub fn to_offer(&self) -> AppUpdateOffer {
        AppUpdateOffer {
            version: self.version_str.clone(),
            release_url: self.release_url.clone(),
            notes: self.notes.clone(),
            asset_name: self.asset.asset_name.clone(),
            size_bytes: self.asset.size,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DownloadedArchive {
    pub path: PathBuf,
    pub size_bytes: u64,
    pub sha256_hex: String,
}

#[must_use]
pub fn expected_asset_name(version: &str, arch: &str) -> String {
    format!("Meowoo-{version}-macos-{arch}.zip")
}

fn is_loopback_http(url: &Url) -> bool {
    url.scheme() == "http"
        && matches!(url.host_str(), Some("127.0.0.1" | "[::1]" | "::1"))
        && url.port().is_some()
        && url.username().is_empty()
        && url.password().is_none()
}

fn format_http_error(err: &reqwest::Error) -> String {
    let mut parts: Vec<String> = Vec::new();
    let mut current: Option<&(dyn StdError + 'static)> = Some(err);
    while let Some(source) = current {
        let msg = source.to_string();
        if !msg.is_empty() && parts.last().map(String::as_str) != Some(msg.as_str()) {
            parts.push(msg);
        }
        current = source.source();
    }
    if parts.is_empty() {
        err.to_string()
    } else {
        parts.join(": ")
    }
}

fn has_path_traversal(url: &Url, raw: &str) -> bool {
    // Only inspect the scheme/authority/path portion before `?` or `#`; GitHub release-asset
    // redirects include percent-encoded MIME types (`%2F`) and base64 signatures in the query.
    let raw_before_query = raw.split(['?', '#']).next().unwrap_or(raw);
    let lower_raw_path = raw_before_query.to_ascii_lowercase();
    let lower_path = url.path().to_ascii_lowercase();
    if lower_raw_path.contains("%2e")
        || lower_raw_path.contains("%2f")
        || lower_raw_path.contains("%5c")
        || lower_raw_path.contains('\\')
        || lower_raw_path.contains("/../")
        || lower_raw_path.ends_with("/..")
        || lower_raw_path.contains("/./")
        || lower_raw_path.ends_with("/.")
        || lower_path.contains("%2e")
        || lower_path.contains("%2f")
        || lower_path.contains("%5c")
    {
        return true;
    }
    url.path_segments()
        .is_some_and(|mut segs| segs.any(|s| s == ".." || s == "."))
}

/// Validates that a manifest, release page, or initial archive URL adheres to `policy`.
///
/// # Errors
/// Returns [`ManifestError::InvalidUrl`] when scheme, host, credentials, port, or repo path fail validation.
pub fn validate_update_url(raw: &str, policy: UrlPolicy) -> Result<Url, ManifestError> {
    let trimmed = raw.trim();
    let url = Url::parse(trimmed).map_err(|e| ManifestError::InvalidUrl(e.to_string()))?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ManifestError::InvalidUrl("URL 不允许包含凭据".into()));
    }
    if has_path_traversal(&url, trimmed) {
        return Err(ManifestError::InvalidUrl("URL 不允许包含路径遍历".into()));
    }
    if policy == UrlPolicy::AllowLoopbackHttpForTesting && is_loopback_http(&url) {
        return Ok(url);
    }
    if url.scheme() != "https" {
        return Err(ManifestError::InvalidUrl(format!(
            "仅允许 HTTPS 协议，收到 {}",
            url.scheme()
        )));
    }
    if url.port().is_some() {
        return Err(ManifestError::InvalidUrl("不允许自定义端口".into()));
    }
    if url.host_str() != Some(GITHUB_HOST) {
        return Err(ManifestError::InvalidUrl(format!(
            "不允许的主机名: {:?}",
            url.host_str()
        )));
    }
    if !url.path().starts_with(GITHUB_RELEASES_PREFIX) {
        return Err(ManifestError::InvalidUrl(format!(
            "仅允许 GitHub Releases 路径，收到 {}",
            url.path()
        )));
    }
    Ok(url)
}

fn validate_release_url(
    raw: &str,
    canonical_version: &str,
    policy: UrlPolicy,
) -> Result<Url, ManifestError> {
    let url = validate_update_url(raw, policy)?;
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ManifestError::InvalidUrl(
            "release_url 不允许包含查询参数或锚点".into(),
        ));
    }
    let expected_github_path = format!("{GITHUB_RELEASE_TAG_PREFIX}{canonical_version}");
    if policy == UrlPolicy::AllowLoopbackHttpForTesting && is_loopback_http(&url) {
        let expected_local_path = format!("/releases/tag/v{canonical_version}");
        if url.path() != expected_local_path && url.path() != expected_github_path {
            return Err(ManifestError::InvalidUrl(format!(
                "release_url 必须指向当前版本发布页，收到 {}",
                url.path()
            )));
        }
        return Ok(url);
    }
    if url.path() != expected_github_path {
        return Err(ManifestError::InvalidUrl(format!(
            "release_url 必须严格匹配 {expected_github_path}，收到 {}",
            url.path()
        )));
    }
    Ok(url)
}

fn is_allowed_redirect(url: &Url, policy: UrlPolicy) -> bool {
    if !url.username().is_empty()
        || url.password().is_some()
        || has_path_traversal(url, url.as_str())
    {
        return false;
    }
    if policy == UrlPolicy::AllowLoopbackHttpForTesting && is_loopback_http(url) {
        return true;
    }
    if url.scheme() != "https" || url.port().is_some() {
        return false;
    }
    let Some(host) = url.host_str() else {
        return false;
    };
    if host == GITHUB_HOST {
        return url.path().starts_with(GITHUB_RELEASES_PREFIX);
    }
    ALLOWED_REDIRECT_HOSTS.contains(&host)
}

/// Validates manifest schema, semver, target architecture asset name, strict `release_url`,
/// archive URL, and hash/signature encoding.
///
/// # Errors
/// Returns [`ManifestError`] when any manifest field violates schema or security constraints.
pub fn validate_manifest_for_arch(
    manifest: &UpdateManifest,
    arch: &str,
    policy: UrlPolicy,
) -> Result<ValidatedRelease, ManifestError> {
    if manifest.schema_version != MANIFEST_SCHEMA_VERSION {
        return Err(ManifestError::UnsupportedSchemaVersion(
            manifest.schema_version,
        ));
    }
    let parsed_version: AppVersion = manifest
        .version
        .parse()
        .map_err(|_| ManifestError::InvalidVersion(manifest.version.clone()))?;
    let canonical_version = parsed_version.to_string();
    if manifest.version != canonical_version {
        return Err(ManifestError::InvalidVersion(manifest.version.clone()));
    }
    validate_release_url(&manifest.release_url, &canonical_version, policy)?;

    let platform_key = format!("macos-{arch}");
    let asset = manifest
        .platforms
        .get(&platform_key)
        .ok_or_else(|| ManifestError::MissingPlatform(platform_key.clone()))?;

    let expected_name = expected_asset_name(&canonical_version, arch);
    if asset.asset_name != expected_name {
        return Err(ManifestError::InvalidAssetName {
            expected: expected_name,
            actual: asset.asset_name.clone(),
        });
    }
    if asset.size == 0 || asset.size > MAX_ARCHIVE_BYTES {
        return Err(ManifestError::InvalidSize(asset.size));
    }
    if asset.sha256.len() != 64 || !asset.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(ManifestError::InvalidSha256);
    }
    if asset.signature.trim().is_empty() {
        return Err(ManifestError::MissingSignature);
    }
    parse_signature_base64(&asset.signature).map_err(|_| ManifestError::InvalidSignature)?;
    validate_update_url(&asset.url, policy)?;

    let mut normalized_asset = asset.clone();
    normalized_asset.sha256 = asset.sha256.to_ascii_lowercase();

    Ok(ValidatedRelease {
        version: parsed_version,
        version_str: canonical_version,
        published_at: manifest.published_at.clone(),
        release_url: manifest.release_url.clone(),
        notes: manifest.notes.clone(),
        arch: arch.to_string(),
        asset: normalized_asset,
    })
}

/// Verifies the Ed25519 signature over a validated manifest release's canonical asset metadata.
///
/// # Errors
/// Returns [`ManifestError::InvalidPublicKey`] or [`ManifestError::InvalidSignature`] on failure.
pub fn verify_manifest_signature(
    release: &ValidatedRelease,
    public_key_b64: &str,
) -> Result<(), ManifestError> {
    verify_canonical_signature(
        &release.version_str,
        &release.arch,
        &release.asset.asset_name,
        release.asset.size,
        &release.asset.sha256,
        &release.asset.signature,
        public_key_b64,
    )
    .map_err(|err| match err {
        VerifyError::InvalidPublicKey => ManifestError::InvalidPublicKey,
        _ => ManifestError::InvalidSignature,
    })
}

/// Validates manifest structure and verifies its Ed25519 signature against `public_key_b64`.
///
/// # Errors
/// Returns [`ManifestError`] when schema, URLs, or Ed25519 signature fail validation.
pub fn validate_manifest_for_arch_verified(
    manifest: &UpdateManifest,
    arch: &str,
    policy: UrlPolicy,
    public_key_b64: &str,
) -> Result<ValidatedRelease, ManifestError> {
    let release = validate_manifest_for_arch(manifest, arch, policy)?;
    verify_manifest_signature(&release, public_key_b64)?;
    Ok(release)
}

/// HTTP client for fetching signed update manifests and streaming macOS ZIP archives.
#[derive(Clone, Debug)]
pub struct AppUpdateClient {
    client: reqwest::Client,
    policy: UrlPolicy,
    verifying_key: Option<String>,
}

impl AppUpdateClient {
    /// Builds an update client routed explicitly via `route` (never ambient system proxy).
    ///
    /// Under [`UrlPolicy::ProductionGithubOnly`], automatically enables Ed25519 verification using
    /// [`EMBEDDED_UPDATE_PUBLIC_KEY`] whenever a key is embedded at compile time.
    ///
    /// # Errors
    /// Returns [`ManifestError::Http`] if reqwest client or proxy construction fails.
    pub fn new(route: ProxyRoute, policy: UrlPolicy) -> Result<Self, ManifestError> {
        let redirect_policy = reqwest::redirect::Policy::custom(move |attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            if is_allowed_redirect(attempt.url(), policy) {
                attempt.follow()
            } else {
                attempt.error("redirect target blocked by update URL policy")
            }
        });

        let mut builder = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .redirect(redirect_policy)
            .user_agent(format!("meowoo/{}", env!("CARGO_PKG_VERSION")));

        builder = match route {
            ProxyRoute::LoopbackMixedPort(port) => {
                builder.proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?)
            }
            ProxyRoute::Direct => builder.no_proxy(),
        };

        let verifying_key = match policy {
            UrlPolicy::ProductionGithubOnly => EMBEDDED_UPDATE_PUBLIC_KEY
                .map(str::trim)
                .filter(|k| !k.is_empty())
                .map(str::to_string),
            UrlPolicy::AllowLoopbackHttpForTesting => None,
        };

        Ok(Self {
            client: builder.build()?,
            policy,
            verifying_key,
        })
    }

    /// Configures an explicit Ed25519 verifying key checked during [`Self::fetch_manifest`].
    ///
    /// # Errors
    /// Returns [`ManifestError::InvalidPublicKey`] if `public_key_b64` is not a valid Ed25519 key.
    pub fn with_verifying_key(
        mut self,
        public_key_b64: impl Into<String>,
    ) -> Result<Self, ManifestError> {
        let key = public_key_b64.into();
        parse_verifying_key_base64(&key).map_err(|_| ManifestError::InvalidPublicKey)?;
        self.verifying_key = Some(key);
        Ok(self)
    }

    /// Fetches and validates the release manifest for `arch` (`"arm64"` or `"x86_64"`).
    ///
    /// Verifies the Ed25519 signature immediately when a verifying key is configured (including
    /// the compile-time embedded key in production builds).
    ///
    /// # Errors
    /// Returns [`ManifestError`] on URL rejection, HTTP error, oversized body, invalid manifest,
    /// or signature verification failure.
    pub async fn fetch_manifest(
        &self,
        manifest_url: &str,
        arch: &str,
    ) -> Result<ValidatedRelease, ManifestError> {
        let release = self.fetch_manifest_unverified(manifest_url, arch).await?;
        if let Some(pk) = self.verifying_key.as_deref() {
            verify_manifest_signature(&release, pk)?;
        }
        Ok(release)
    }

    /// Fetches, validates, and cryptographically verifies the manifest using `public_key_b64`.
    ///
    /// # Errors
    /// Returns [`ManifestError`] on fetch, schema, URL, key, or Ed25519 signature failure.
    pub async fn fetch_verified_manifest(
        &self,
        manifest_url: &str,
        arch: &str,
        public_key_b64: &str,
    ) -> Result<ValidatedRelease, ManifestError> {
        let release = self.fetch_manifest_unverified(manifest_url, arch).await?;
        verify_manifest_signature(&release, public_key_b64)?;
        Ok(release)
    }

    async fn fetch_manifest_unverified(
        &self,
        manifest_url: &str,
        arch: &str,
    ) -> Result<ValidatedRelease, ManifestError> {
        let url = validate_update_url(manifest_url, self.policy)?;
        let resp = self
            .client
            .get(url)
            .timeout(Duration::from_secs(30))
            .header("Accept", "application/json")
            .send()
            .await?
            .error_for_status()?;

        if resp
            .content_length()
            .is_some_and(|len| len > MAX_MANIFEST_BYTES as u64)
        {
            return Err(ManifestError::ManifestTooLarge);
        }

        let mut body = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            if body.len().saturating_add(chunk.len()) > MAX_MANIFEST_BYTES {
                return Err(ManifestError::ManifestTooLarge);
            }
            body.extend_from_slice(&chunk);
        }

        let manifest: UpdateManifest = serde_json::from_slice(&body)?;
        validate_manifest_for_arch(&manifest, arch, self.policy)
    }

    /// Streams the release archive to `dest` (`0600` non-symlink file) using non-blocking
    /// `tokio::fs` I/O, computing SHA-256 incrementally.
    ///
    /// # Errors
    /// Returns [`ManifestError`] on URL rejection, HTTP failure, disk error, or oversized stream.
    pub async fn download_archive_to_file<F>(
        &self,
        archive_url: &str,
        expected_size: u64,
        dest: &Path,
        mut on_progress: F,
    ) -> Result<DownloadedArchive, ManifestError>
    where
        F: FnMut(u64, u64),
    {
        let url = validate_update_url(archive_url, self.policy)?;
        if expected_size == 0 || expected_size > MAX_ARCHIVE_BYTES {
            return Err(ManifestError::InvalidSize(expected_size));
        }

        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent).await?;
        }
        if let Ok(meta) = tokio::fs::symlink_metadata(dest).await {
            if meta.file_type().is_symlink() {
                return Err(ManifestError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "refusing to overwrite symlink archive path",
                )));
            }
            tokio::fs::remove_file(dest).await?;
        }

        let resp = self.client.get(url).send().await?.error_for_status()?;
        if resp.content_length().is_some_and(|len| len > expected_size) {
            return Err(ManifestError::ArchiveTooLarge {
                expected: expected_size,
            });
        }

        let mut open = tokio::fs::OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            open.mode(0o600);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            open.custom_flags(crate::util::O_NOFOLLOW);
        }
        let mut file = open.open(dest).await?;

        let mut hasher = Sha256::new();
        let mut received: u64 = 0;
        let mut last_reported: u64 = 0;
        let mut stream = resp.bytes_stream();

        while let Some(chunk_res) = stream.next().await {
            let chunk = match chunk_res {
                Ok(c) => c,
                Err(err) => {
                    drop(file);
                    let _ = tokio::fs::remove_file(dest).await;
                    return Err(ManifestError::Http(err));
                }
            };
            let next_received = received.saturating_add(chunk.len() as u64);
            if next_received > expected_size {
                drop(file);
                let _ = tokio::fs::remove_file(dest).await;
                return Err(ManifestError::ArchiveTooLarge {
                    expected: expected_size,
                });
            }
            if let Err(err) = file.write_all(&chunk).await {
                drop(file);
                let _ = tokio::fs::remove_file(dest).await;
                return Err(ManifestError::Io(err));
            }
            hasher.update(&chunk);
            received = next_received;
            if received.saturating_sub(last_reported) >= PROGRESS_EMIT_STEP_BYTES
                || received == expected_size
            {
                last_reported = received;
                on_progress(received, expected_size);
            }
        }

        file.flush().await?;
        file.sync_all().await?;
        if received != last_reported {
            on_progress(received, expected_size);
        }

        Ok(DownloadedArchive {
            path: dest.to_path_buf(),
            size_bytes: received,
            sha256_hex: hex::encode(hasher.finalize()),
        })
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD as BASE64;
    use ed25519_dalek::SigningKey;
    use tokio::io::AsyncReadExt as _;
    use tokio::net::TcpListener;

    use super::*;
    use crate::app_update::verify::sign_canonical_payload;

    fn sample_signed_manifest() -> (UpdateManifest, String) {
        let seed = [17u8; 32];
        let pk_b64 = BASE64.encode(SigningKey::from_bytes(&seed).verifying_key().to_bytes());
        let sha = "a".repeat(64);
        let sig = sign_canonical_payload(
            &seed,
            "0.3.0",
            "arm64",
            "Meowoo-0.3.0-macos-arm64.zip",
            1024,
            &sha,
        );
        let mut platforms = BTreeMap::new();
        platforms.insert(
            "macos-arm64".into(),
            PlatformAsset {
                asset_name: "Meowoo-0.3.0-macos-arm64.zip".into(),
                url: "https://github.com/xxxxzb/meowoo/releases/download/v0.3.0/Meowoo-0.3.0-macos-arm64.zip".into(),
                size: 1024,
                sha256: sha,
                signature: sig,
            },
        );
        let manifest = UpdateManifest {
            schema_version: 1,
            version: "0.3.0".into(),
            published_at: "2026-12-01T00:00:00Z".into(),
            release_url: "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0".into(),
            notes: Some("notes".into()),
            platforms,
        };
        (manifest, pk_b64)
    }

    #[test]
    fn url_policy_enforces_github_https_in_production_and_allows_loopback_in_tests() {
        assert!(
            validate_update_url(
                "https://github.com/xxxxzb/meowoo/releases/latest/download/meowoo-update-manifest.json",
                UrlPolicy::ProductionGithubOnly
            )
            .is_ok()
        );
        assert!(
            validate_update_url(
                "https://github.com:8443/xxxxzb/meowoo/releases/tag/v0.3.0",
                UrlPolicy::ProductionGithubOnly
            )
            .is_err()
        );
        assert!(
            validate_update_url(
                "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0/%2e%2e/evil",
                UrlPolicy::ProductionGithubOnly
            )
            .is_err()
        );
        assert!(
            validate_update_url(
                "http://127.0.0.1:8080/manifest.json",
                UrlPolicy::ProductionGithubOnly
            )
            .is_err()
        );
        assert!(
            validate_update_url(
                "https://evil.example.com/xxxxzb/meowoo/releases/download/v0.3.0/a.zip",
                UrlPolicy::ProductionGithubOnly
            )
            .is_err()
        );
        assert!(
            validate_update_url(
                "https://github.com/other/repo/releases/download/v0.3.0/a.zip",
                UrlPolicy::ProductionGithubOnly
            )
            .is_err()
        );
        assert!(
            validate_update_url(
                "http://127.0.0.1:8080/manifest.json",
                UrlPolicy::AllowLoopbackHttpForTesting
            )
            .is_ok()
        );
    }

    #[test]
    fn manifest_validation_enforces_exact_release_url_and_ed25519_signature() {
        let (m, pk_b64) = sample_signed_manifest();
        let ok = validate_manifest_for_arch_verified(
            &m,
            "arm64",
            UrlPolicy::ProductionGithubOnly,
            &pk_b64,
        )
        .expect("valid signed manifest");
        assert_eq!(ok.version_str, "0.3.0");

        for bad_release_url in [
            "https://evil.example.com/xxxxzb/meowoo/releases/tag/v0.3.0",
            "https://github.com/other/repo/releases/tag/v0.3.0",
            "https://github.com/xxxxzb/meowoo/releases/tag/v0.2.0",
            "https://github.com/xxxxzb/meowoo/releases/tag/v0.3.0?redirect=https://evil.test",
            "https://github.com/xxxxzb/meowoo/releases/download/v0.3.0/evil.dmg",
        ] {
            let mut spoofed = m.clone();
            spoofed.release_url = bad_release_url.into();
            assert!(
                matches!(
                    validate_manifest_for_arch(&spoofed, "arm64", UrlPolicy::ProductionGithubOnly),
                    Err(ManifestError::InvalidUrl(_))
                ),
                "expected release_url {bad_release_url} to be rejected"
            );
        }

        let wrong_pk = BASE64.encode(
            SigningKey::from_bytes(&[99u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        assert!(matches!(
            validate_manifest_for_arch_verified(
                &m,
                "arm64",
                UrlPolicy::ProductionGithubOnly,
                &wrong_pk,
            ),
            Err(ManifestError::InvalidSignature)
        ));

        let mut bad_name = m.clone();
        bad_name
            .platforms
            .get_mut("macos-arm64")
            .unwrap()
            .asset_name = "Meowoo-0.3.0-macos-x86_64.zip".into();
        assert!(matches!(
            validate_manifest_for_arch(&bad_name, "arm64", UrlPolicy::ProductionGithubOnly),
            Err(ManifestError::InvalidAssetName { .. })
        ));

        let mut bad_schema = m;
        bad_schema.schema_version = 2;
        assert!(matches!(
            validate_manifest_for_arch(&bad_schema, "arm64", UrlPolicy::ProductionGithubOnly),
            Err(ManifestError::UnsupportedSchemaVersion(2))
        ));
    }

    #[tokio::test]
    async fn fetch_manifest_with_verifying_key_rejects_forged_signature_at_fetch_time() {
        let (mut manifest, good_pk) = sample_signed_manifest();
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        manifest.release_url = format!("http://127.0.0.1:{port}/releases/tag/v0.3.0");
        manifest.platforms.get_mut("macos-arm64").unwrap().url =
            format!("http://127.0.0.1:{port}/Meowoo-0.3.0-macos-arm64.zip");
        let good_json = serde_json::to_vec(&manifest).unwrap();

        let mut forged = manifest;
        forged.platforms.get_mut("macos-arm64").unwrap().sha256 = "b".repeat(64);
        let forged_json = serde_json::to_vec(&forged).unwrap();

        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let good_json = good_json.clone();
                let forged_json = forged_json.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let body = if path == "/good.json" {
                        good_json
                    } else {
                        forged_json
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let client =
            AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::AllowLoopbackHttpForTesting)
                .unwrap()
                .with_verifying_key(&good_pk)
                .unwrap();

        let verified = client
            .fetch_manifest(&format!("http://127.0.0.1:{port}/good.json"), "arm64")
            .await
            .expect("valid signed manifest accepted");
        assert_eq!(verified.version_str, "0.3.0");

        assert!(matches!(
            client
                .fetch_manifest(&format!("http://127.0.0.1:{port}/forged.json"), "arm64")
                .await,
            Err(ManifestError::InvalidSignature)
        ));

        server.abort();
    }

    #[tokio::test]
    async fn download_archive_to_file_streams_via_tokio_fs_and_rejects_symlinks_and_oversized() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let payload = b"0123456789abcdef".repeat(256);
        let expected_sha = hex::encode(Sha256::digest(&payload));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let body_for_server = payload.clone();
        let server = tokio::spawn(async move {
            for _ in 0..3 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let body = body_for_server.clone();
                tokio::spawn(async move {
                    let mut req = [0u8; 1024];
                    let _ = stream.read(&mut req).await;
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(hdr.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });

        let tmp = tempfile::tempdir().unwrap();
        let client =
            AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::AllowLoopbackHttpForTesting)
                .unwrap();

        let dest = tmp.path().join("archive.zip");
        let mut last_progress = 0u64;
        let dl = client
            .download_archive_to_file(
                &format!("http://127.0.0.1:{port}/archive.zip"),
                payload.len() as u64,
                &dest,
                |r, _| last_progress = r,
            )
            .await
            .expect("download archive");
        assert_eq!(dl.size_bytes, payload.len() as u64);
        assert_eq!(dl.sha256_hex, expected_sha);
        assert_eq!(last_progress, payload.len() as u64);
        assert_eq!(
            std::fs::symlink_metadata(&dest)
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        let oversized_dest = tmp.path().join("too-big.zip");
        assert!(matches!(
            client
                .download_archive_to_file(
                    &format!("http://127.0.0.1:{port}/archive.zip"),
                    16,
                    &oversized_dest,
                    |_, _| {},
                )
                .await,
            Err(ManifestError::ArchiveTooLarge { expected: 16 })
        ));
        assert!(!oversized_dest.exists());

        let victim = tmp.path().join("victim.txt");
        std::fs::write(&victim, b"keep").unwrap();
        let link = tmp.path().join("link.zip");
        symlink(&victim, &link).unwrap();
        assert!(
            client
                .download_archive_to_file(
                    &format!("http://127.0.0.1:{port}/archive.zip"),
                    payload.len() as u64,
                    &link,
                    |_, _| {},
                )
                .await
                .is_err()
        );
        assert_eq!(std::fs::read(&victim).unwrap(), b"keep");

        server.abort();
    }

    #[test]
    fn redirect_policy_allows_github_release_asset_signed_query_and_rejects_path_traversal() {
        let allowed_urls = [
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1/meowoo-update-manifest.json",
            "https://release-assets.githubusercontent.com/github-production-release-asset/1480526094/33c1bdbd-992b-4d4e-89e3-7c5ac62f722b?sp=r&sv=2018-11-09&sr=b&spr=https&rscd=attachment%3B+filename%3Dmeowoo-update-manifest.json&rsct=application%2Foctet-stream&sig=7DLqaS1YCPXSl72mxef6K0XkFDwLDeB8Nt1%2FzhhtpR8%3D&response-content-type=application%2Foctet-stream",
            "https://objects.githubusercontent.com/github-production-release-asset-2e65be/123/456?response-content-type=application%2Foctet-stream&sig=abc%2Fdef%2Eghi%3D",
            "https://github-releases.githubusercontent.com/123/asset?rsct=application%2Foctet-stream",
        ];
        for raw in allowed_urls {
            let parsed = Url::parse(raw).expect("valid redirect url");
            assert!(
                is_allowed_redirect(&parsed, UrlPolicy::ProductionGithubOnly),
                "expected GitHub release redirect to be allowed: {raw}"
            );
        }

        let rejected_urls = [
            "https://github.com/xxxxzb/meowoo/releases/%2e%2e/secret",
            "https://release-assets.githubusercontent.com/github-production-release-asset/foo%2ebar?sp=r",
            "https://release-assets.githubusercontent.com/github-production-release-asset/a%2Fb?sp=r",
            "https://release-assets.githubusercontent.com/github-production-release-asset/a%5Cb?sp=r",
            "https://github.com/other/repo/releases/download/v0.8.1/meowoo-update-manifest.json",
            "https://evil.example.com/github-production-release-asset/123?rsct=application%2Foctet-stream",
            "http://release-assets.githubusercontent.com/github-production-release-asset/123",
            "https://release-assets.githubusercontent.com:8443/github-production-release-asset/123",
            "https://user:pass@release-assets.githubusercontent.com/github-production-release-asset/123",
        ];
        for raw in rejected_urls {
            let parsed = Url::parse(raw).expect("valid url");
            assert!(
                !is_allowed_redirect(&parsed, UrlPolicy::ProductionGithubOnly),
                "expected untrusted or traversal redirect to be rejected: {raw}"
            );
        }

        for bad_raw in [
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1/../tag/v0.8.1",
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1/..?sp=r",
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1/./manifest.json",
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1/.",
            "https://github.com/xxxxzb/meowoo/releases/download/v0.8.1\\evil",
        ] {
            assert!(
                validate_update_url(bad_raw, UrlPolicy::ProductionGithubOnly).is_err(),
                "expected traversal URL to be rejected: {bad_raw}"
            );
        }
    }

    #[tokio::test]
    async fn fetch_manifest_and_download_follow_redirects_with_encoded_query_and_report_policy_denial()
     {
        let (mut manifest, good_pk) = sample_signed_manifest();
        let archive_bytes = b"PK\x03\x04redirected-archive-payload".repeat(32);
        let archive_sha = hex::encode(Sha256::digest(&archive_bytes));
        let seed = [17u8; 32];
        let sig = sign_canonical_payload(
            &seed,
            "0.3.0",
            "arm64",
            "Meowoo-0.3.0-macos-arm64.zip",
            archive_bytes.len() as u64,
            &archive_sha,
        );

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = listener.local_addr().unwrap().port();
        manifest.release_url = format!("http://127.0.0.1:{port}/releases/tag/v0.3.0");
        {
            let asset = manifest.platforms.get_mut("macos-arm64").unwrap();
            asset.url = format!(
                "http://127.0.0.1:{port}/releases/download/v0.3.0/Meowoo-0.3.0-macos-arm64.zip"
            );
            asset.size = archive_bytes.len() as u64;
            asset.sha256 = archive_sha.clone();
            asset.signature = sig;
        }
        let manifest_json = serde_json::to_vec(&manifest).unwrap();
        let archive_for_server = archive_bytes.clone();

        let server = tokio::spawn(async move {
            for _ in 0..8 {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let manifest_json = manifest_json.clone();
                let archive_bytes = archive_for_server.clone();
                tokio::spawn(async move {
                    let mut buf = [0u8; 2048];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("/");
                    let (header, body): (String, &[u8]) = match target {
                        "/releases/latest/download/meowoo-update-manifest.json" => (
                            format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/releases/download/v0.3.0/meowoo-update-manifest.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            ),
                            &[],
                        ),
                        "/releases/download/v0.3.0/meowoo-update-manifest.json" => (
                            format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/asset/manifest?rsct=application%2Foctet-stream&sig=7DLqaS1%2FzhhtpR8%3D&response-content-type=application%2Foctet-stream\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            ),
                            &[],
                        ),
                        t if t.starts_with("/asset/manifest?") => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                manifest_json.len()
                            ),
                            &manifest_json,
                        ),
                        "/releases/download/v0.3.0/Meowoo-0.3.0-macos-arm64.zip" => (
                            format!(
                                "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:{port}/asset/archive?rsct=application%2Foctet-stream&sig=abc%2Fdef%3D\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                            ),
                            &[],
                        ),
                        t if t.starts_with("/asset/archive?") => (
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                archive_bytes.len()
                            ),
                            &archive_bytes,
                        ),
                        "/blocked-redirect" => (
                            "HTTP/1.1 302 Found\r\nLocation: https://evil.example.com/manifest.json\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string(),
                            &[],
                        ),
                        _ => (
                            "HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                                .to_string(),
                            &[],
                        ),
                    };
                    let _ = stream.write_all(header.as_bytes()).await;
                    if !body.is_empty() {
                        let _ = stream.write_all(body).await;
                    }
                    let _ = stream.shutdown().await;
                });
            }
        });

        let client =
            AppUpdateClient::new(ProxyRoute::Direct, UrlPolicy::AllowLoopbackHttpForTesting)
                .unwrap()
                .with_verifying_key(&good_pk)
                .unwrap();

        let rel = client
            .fetch_manifest(
                &format!(
                    "http://127.0.0.1:{port}/releases/latest/download/meowoo-update-manifest.json"
                ),
                "arm64",
            )
            .await
            .expect("manifest fetch must follow redirects carrying %2F in query string");
        assert_eq!(rel.version_str, "0.3.0");

        let tmp = tempfile::tempdir().unwrap();
        let dest = tmp.path().join("Meowoo-0.3.0-macos-arm64.zip");
        let downloaded = client
            .download_archive_to_file(&rel.asset.url, rel.asset.size, &dest, |_, _| {})
            .await
            .expect("archive download must follow redirects carrying %2F in query string");
        assert_eq!(downloaded.sha256_hex, archive_sha);

        let blocked_err = client
            .fetch_manifest(
                &format!("http://127.0.0.1:{port}/blocked-redirect"),
                "arm64",
            )
            .await
            .expect_err("redirect to untrusted host must be blocked");
        assert!(
            blocked_err
                .to_string()
                .contains("redirect target blocked by update URL policy"),
            "diagnostic should include redirect policy source cause, got: {blocked_err}"
        );

        server.abort();
    }
}
