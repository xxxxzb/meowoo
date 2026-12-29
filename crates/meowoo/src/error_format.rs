//! Maps low-level backend errors into user-facing Chinese summaries and redacted technical details
//! so collapsed notification cards never expose raw English library or OS error text.

use meowoo_core_client::ClientError;
use meowoo_core_manager::{ConfigGenError, ReleaseError};
use meowoo_model::format::redact_urls_in_text;
use meowoo_platform::helper::HelperClientError;
use meowoo_platform::{KeychainError, LoginItemError, SystemProxyError};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FormattedError {
    pub summary: String,
    pub detail: Option<String>,
}

impl FormattedError {
    #[must_use]
    pub fn with_detail(summary: impl Into<String>, detail: impl AsRef<str>) -> Self {
        let redacted = redact_urls_in_text(detail.as_ref().trim());
        Self {
            summary: summary.into(),
            detail: (!redacted.is_empty()).then_some(redacted),
        }
    }

    #[must_use]
    pub fn summary_only(summary: impl Into<String>) -> Self {
        Self {
            summary: summary.into(),
            detail: None,
        }
    }
}

impl From<&ConfigGenError> for FormattedError {
    fn from(err: &ConfigGenError) -> Self {
        FormattedError::with_detail(err.user_summary_zh(), err.diagnostic_detail())
    }
}

impl From<&ReleaseError> for FormattedError {
    fn from(err: &ReleaseError) -> Self {
        FormattedError::with_detail(err.user_summary_zh(), err.diagnostic_detail())
    }
}

impl From<&ClientError> for FormattedError {
    fn from(err: &ClientError) -> Self {
        let summary = match err {
            ClientError::Connect(_) => "无法连接到本地代理内核，请确认内核正在运行后重试。".into(),
            ClientError::Timeout(_) => "本地代理内核响应超时，请稍后重试。".into(),
            ClientError::InvalidInput(_) => "请求参数无效，请检查输入内容后重试。".into(),
            ClientError::Api { status: 404, .. } => {
                "目标对象不存在或当前内核版本暂不支持该操作。".into()
            }
            ClientError::Api {
                status: status @ 400..=499,
                ..
            } => format!("代理内核拒绝了该请求（HTTP {status}），请检查输入参数。"),
            ClientError::Api {
                status: status @ 500..=599,
                ..
            } => format!("代理内核处理请求时发生内部错误（HTTP {status}）。"),
            ClientError::Api { status, .. } => format!("代理内核返回异常状态（HTTP {status}）。"),
            ClientError::Http(_) => "与本地代理内核通信时发生协议异常，请稍后重试。".into(),
            ClientError::Json(_) => "解析代理内核返回的数据失败，请稍后重试。".into(),
            ClientError::WebSocket(_) => "与代理内核的实时连接中断，请稍后重试。".into(),
        };
        FormattedError::with_detail(summary, err.to_string())
    }
}

impl From<&HelperClientError> for FormattedError {
    fn from(err: &HelperClientError) -> Self {
        use HelperClientError::*;
        let summary = match err {
            VersionMismatch {
                installed,
                expected,
            } => format!(
                "特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}），请升级修复特权助手。"
            ),
            Remote { message, .. } => {
                return format_text_error("特权助手未能完成该操作，请检查状态后重试。", message);
            }
            _ if err.is_unavailable() => {
                "特权助手服务未运行或暂时不可用，请检查安装状态后重试。".into()
            }
            _ => "与特权助手通信失败，请检查助手状态后重试。".into(),
        };
        Self::with_detail(summary, err.to_string())
    }
}

macro_rules! platform_errors {
    ($($ty:ty => $summary:literal,)+) => {
        $(
            impl From<&$ty> for FormattedError {
                fn from(err: &$ty) -> Self {
                    Self::with_detail($summary, err.to_string())
                }
            }
        )+
    };
}

platform_errors! {
    KeychainError => "无法读写 macOS 系统钥匙串，请检查系统权限后重试。",
    SystemProxyError => "无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。",
}

impl From<&LoginItemError> for FormattedError {
    fn from(err: &LoginItemError) -> Self {
        let summary = match err {
            LoginItemError::RequiresApproval => {
                "请在「系统设置 → 通用 → 登录项与扩展」中允许 Meowoo 在后台运行。"
            }
            LoginItemError::DisabledInDev => "请在已安装的 Meowoo 应用中设置登录时打开。",
            _ => "无法修改 macOS 开机自启动设置，请在系统设置中检查登录项权限。",
        };
        Self::with_detail(summary, err.to_string())
    }
}

#[must_use]
pub(crate) fn format_io_error(action_zh: &str, err: &std::io::Error) -> FormattedError {
    let summary = match err.kind() {
        std::io::ErrorKind::PermissionDenied => {
            format!("{action_zh}失败，缺少目标目录或文件的读写权限。")
        }
        std::io::ErrorKind::NotFound => format!("{action_zh}失败，目标文件或目录不存在。"),
        _ => format!("{action_zh}失败，请检查磁盘空间与文件权限后重试。"),
    };
    FormattedError::with_detail(summary, err.to_string())
}

/// Converts a free-form backend error string into a clean Chinese summary plus optional redacted detail.
///
/// If `raw` is already a short, user-facing Chinese sentence without technical stack markers, it is
/// promoted directly to `summary` with no redundant detail box. Otherwise, `fallback_summary_zh` is
/// shown in the collapsed toast and the redacted `raw` text is preserved behind "详情".
#[must_use]
pub(crate) fn format_text_error(fallback_summary_zh: &str, raw: &str) -> FormattedError {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return FormattedError::summary_only(fallback_summary_zh);
    }
    if is_clean_chinese_message(trimmed) {
        return FormattedError::summary_only(trimmed);
    }
    FormattedError::with_detail(fallback_summary_zh, trimmed)
}

fn is_clean_chinese_message(text: &str) -> bool {
    if text.contains('\n') || text.chars().nth(120).is_some() {
        return false;
    }
    if !text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c)) {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    const TECHNICAL_MARKERS: &[&str] = &[
        "error",
        "failed",
        "exit status",
        "stderr",
        "stdout",
        "panic",
        "yaml ",
        "json ",
        "socket",
        "permission denied",
        "connection refused",
        "timed out",
        "timeout",
        "reqwest",
        "hyper",
        "networksetup",
        "level=fatal",
        "http ",
        "://",
    ];
    !TECHNICAL_MARKERS.iter().any(|m| lower.contains(m))
        && !has_machine_code_or_unix_path(text)
        && !has_consecutive_ascii_words(text)
}

/// Detects bracketed machine error codes like `[config_policy_rejected]` or Unix paths like `/var/run/...`.
fn has_machine_code_or_unix_path(text: &str) -> bool {
    let code = text
        .split('[')
        .skip(1)
        .filter_map(|rest| rest.split_once(']'))
        .any(|(key, _)| {
            key.len() >= 2
                && key
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        });
    code || text.split_ascii_whitespace().any(|word| {
        let Some((first, _)) = word.strip_prefix('/').and_then(|s| s.split_once('/')) else {
            return false;
        };
        first.len() >= 2
            && first.as_bytes()[0].is_ascii_alphabetic()
            && first
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    })
}

/// Rejects strings containing 2+ consecutive space-separated ASCII English words
/// (e.g. `"not found"`, `"expected value"`, `"Broken pipe"`, `"code object is not signed"`),
/// which almost always indicate raw English library/OS error messages appended to a Chinese prefix.
fn has_consecutive_ascii_words(text: &str) -> bool {
    let mut previous = false;
    text.split_whitespace().any(|word| {
        let word = word.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let english = word.len() >= 2
            && word.bytes().all(|b| b.is_ascii_alphabetic())
            && word.bytes().any(|b| b.is_ascii_lowercase());
        std::mem::replace(&mut previous, english) && english
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_core_manager::DownloadErrorKind;
    use std::time::Duration;

    #[test]
    fn client_failures_keep_protocol_context_and_strip_private_urls() {
        let raw = "upstream https://example.test/private?key=hidden";
        for (err, summary, prefix) in [
            (
                ClientError::InvalidInput(raw.into()),
                "请求参数无效",
                "invalid request parameter",
            ),
            (
                ClientError::Api {
                    status: 404,
                    message: raw.into(),
                },
                "目标对象不存在",
                "HTTP 404",
            ),
            (
                ClientError::Api {
                    status: 302,
                    message: raw.into(),
                },
                "异常状态（HTTP 302）",
                "HTTP 302",
            ),
            (
                ClientError::Http(raw.into()),
                "协议异常",
                "HTTP protocol error",
            ),
            (
                ClientError::WebSocket(raw.into()),
                "实时连接中断",
                "WebSocket error",
            ),
        ] {
            let formatted = FormattedError::from(&err);
            assert!(formatted.summary.contains(summary), "{formatted:?}");
            assert!(!formatted.summary.contains("upstream"));
            assert!(!formatted.summary.contains("https://"));
            assert_eq!(
                formatted.detail,
                Some(format!("{prefix}: upstream https://example.test"))
            );
        }

        let invalid = serde_json::from_str::<serde_json::Value>("{").unwrap_err();
        let diagnostic = format!("JSON decode error: {invalid}");
        let formatted = FormattedError::from(&ClientError::Json(invalid));
        assert!(formatted.summary.contains("解析代理内核返回的数据失败"));
        assert_eq!(formatted.detail, Some(diagnostic));
    }

    #[test]
    fn platform_and_helper_failures_keep_private_addresses_out_of_both_fields() {
        let raw = "failed https://guest:private@example.test/hidden?token=private";
        for (error, category) in [
            (
                FormattedError::from(&KeychainError::Backend(raw.into())),
                "钥匙串",
            ),
            (
                FormattedError::from(&SystemProxyError::Command(raw.into())),
                "系统代理",
            ),
            (
                FormattedError::from(&LoginItemError::InvalidConfig(raw.into())),
                "开机自启动",
            ),
            (
                FormattedError::from(&HelperClientError::Connect(raw.into())),
                "特权助手",
            ),
        ] {
            assert!(error.summary.contains(category));
            assert!(!error.summary.contains("https:"));
            let detail = error.detail.unwrap();
            assert!(detail.contains("example.test"));
            assert!(!detail.contains("private"));
            assert!(!detail.contains("hidden"));
        }
    }

    #[test]
    fn helper_version_guidance_is_distinct_from_untrusted_peer_diagnostics() {
        let mismatch = FormattedError::from(&HelperClientError::VersionMismatch {
            installed: 2,
            expected: 5,
        });
        assert!(mismatch.summary.contains("已安装 v2，需要 v5"));
        assert!(mismatch.summary.contains("升级修复"));
        assert!(mismatch.detail.unwrap().contains("协议版本不匹配"));

        let peer = FormattedError::from(&HelperClientError::UntrustedPeer {
            actual_uid: Some(501),
            expected_uid: 0,
        });
        assert!(peer.summary.contains("通信失败"));
        assert!(!peer.summary.contains("501"));
        let detail = peer.detail.unwrap();
        assert!(detail.contains("身份不受信任") && detail.contains("501"));
    }

    #[test]
    fn release_limits_and_login_item_diagnostics_stay_in_details() {
        let release = FormattedError::from(&ReleaseError::ArchiveTooLarge { limit: 4096 });
        assert!(release.summary.contains("已取消下载"));
        assert!(!release.summary.contains("4096"));
        assert_eq!(release.detail.as_deref(), Some("limit: 4096 bytes"));

        let login = FormattedError::from(&LoginItemError::InvalidConfig(
            "unexpected https://example.test/private".into(),
        ));
        assert!(login.summary.contains("登录项权限"));
        assert!(!login.summary.contains("unexpected"));
        assert_eq!(
            login.detail.as_deref(),
            Some("invalid login item configuration: unexpected https://example.test")
        );
    }

    #[test]
    fn io_guidance_preserves_action_and_distinguishes_missing_from_denied() {
        use std::io::{Error, ErrorKind};
        for (kind, reason) in [
            (ErrorKind::NotFound, "目标文件或目录不存在"),
            (ErrorKind::PermissionDenied, "缺少目标目录或文件的读写权限"),
        ] {
            let err = Error::new(kind, "open https://example.test/private");
            let formatted = format_io_error("保存配置", &err);
            assert_eq!(formatted.summary, format!("保存配置失败，{reason}。"));
            assert_eq!(
                formatted.detail.as_deref(),
                Some("open https://example.test")
            );
        }
    }

    #[test]
    fn freeform_summary_requires_one_nonempty_line_of_at_most_120_characters() {
        let fallback = "操作失败";
        assert_eq!(
            format_text_error(fallback, " \t\n "),
            FormattedError::summary_only(fallback)
        );
        let limit = "字".repeat(120);
        assert_eq!(
            format_text_error(fallback, &limit),
            FormattedError::summary_only(&limit)
        );
        for raw in [format!("{limit}。"), "配置无效\n请检查输入".into()] {
            let formatted = format_text_error(fallback, &raw);
            assert_eq!(formatted.summary, fallback);
            assert_eq!(formatted.detail, Some(raw));
        }
    }

    #[test]
    fn technical_markers_do_not_misclassify_slash_lists_or_unbalanced_brackets() {
        for raw in ["[x[404]", "错误 [_-]", "/ab./", "错误\t/ab-2/x"] {
            assert!(has_machine_code_or_unix_path(raw), "{raw}");
        }
        for raw in [
            "[a]",
            "[ab[c]",
            "[中文]",
            "选项 /abc",
            "选项 /a/b",
            "中/ab/c",
            "中\u{3000}/ab/c",
            "/_x/",
        ] {
            assert!(!has_machine_code_or_unix_path(raw), "{raw}");
        }
    }

    #[test]
    fn maps_subscription_download_errors_to_chinese_summary_and_redacted_detail() {
        let cases = [
            (
                DownloadErrorKind::ConnectionRefused,
                "拒绝连接",
                "error sending request for url (http://127.0.0.1:19999/sub?token=secret123): Connection refused",
            ),
            (
                DownloadErrorKind::DnsLookup,
                "无法解析订阅域名",
                "dns error: failed to lookup address information for https://sub.example.com/api?token=abc",
            ),
            (
                DownloadErrorKind::Timeout,
                "超时",
                "operation timed out for https://user:pass@sub.example.com/sub?key=xyz",
            ),
            (
                DownloadErrorKind::HttpStatus(403),
                "HTTP 403",
                "HTTP 403 Forbidden",
            ),
            (
                DownloadErrorKind::HttpStatus(502),
                "HTTP 502",
                "HTTP 502 Bad Gateway",
            ),
        ];

        for (kind, expected_zh, raw_reason) in cases {
            let err = ConfigGenError::DownloadFailed {
                host: "https://sub.example.com".into(),
                kind,
                reason: raw_reason.into(),
            };
            let formatted = FormattedError::from(&err);
            assert!(
                formatted.summary.contains(expected_zh),
                "summary {:?} should mention {:?}",
                formatted.summary,
                expected_zh
            );
            assert!(!formatted.summary.contains("error sending request"));
            assert!(!formatted.summary.contains("subscription download from"));
            assert!(!formatted.summary.contains("secret123"));
            assert!(!formatted.summary.contains("token=abc"));
            assert!(!formatted.summary.contains("key=xyz"));

            let detail = formatted.detail.expect("diagnostic detail must be present");
            assert!(!detail.contains("secret123"));
            assert!(!detail.contains("token=abc"));
            assert!(!detail.contains("key=xyz"));
            assert!(!detail.contains("user:pass"));
        }
    }

    #[test]
    fn maps_core_client_and_freeform_errors_without_leaking_english_into_summary() {
        let conn = FormattedError::from(&ClientError::Connect("No such file or directory".into()));
        assert!(conn.summary.contains("无法连接到本地代理内核"));
        assert!(!conn.summary.contains("No such file"));
        assert!(
            conn.detail
                .as_deref()
                .unwrap_or("")
                .contains("No such file")
        );

        let timeout = FormattedError::from(&ClientError::Timeout(Duration::from_secs(5)));
        assert!(timeout.summary.contains("超时"));
        assert!(!timeout.summary.contains("timed out"));

        let api_500 = FormattedError::from(&ClientError::Api {
            status: 500,
            message: "internal panic".into(),
        });
        assert!(api_500.summary.contains("HTTP 500"));
        assert!(!api_500.summary.contains("panic"));

        let clean_zh = format_text_error(
            "操作失败，请重试。",
            "新版本启动未就绪，已自动回滚至上一版本",
        );
        assert_eq!(clean_zh.summary, "新版本启动未就绪，已自动回滚至上一版本");
        assert!(clean_zh.detail.is_none());

        let raw_tech = format_text_error(
            "订阅配置校验失败，请确认格式为有效的 Clash / mihomo 配置。",
            "meow -t failed: level=fatal msg=\"parse error at line 3\" https://sub.example.com/a?token=leak",
        );
        assert!(raw_tech.summary.contains("订阅配置校验失败"));
        assert!(!raw_tech.summary.contains("level=fatal"));
        let detail = raw_tech.detail.expect("raw technical detail preserved");
        assert!(detail.contains("level=fatal"));
        assert!(!detail.contains("token=leak"));

        // Mixed Chinese-prefix + raw English library/helper errors must never leak into collapsed summary,
        // and Chinese helper errors must not panic inside UTF-8 URL redaction.
        let helper_err = FormattedError::from(&HelperClientError::SocketMissing(
            "/var/run/meowoo-helper.sock".into(),
        ));
        assert!(helper_err.summary.contains("特权助手服务未运行"));
        assert!(
            helper_err
                .detail
                .as_deref()
                .unwrap_or("")
                .contains("特权助手")
        );

        for leaked_candidate in [
            "特权助手拒绝请求 [config_policy_rejected]: disallowed top-level key: geodata",
            "HTTP 400: proxy group '节点选择' not found",
            "解析更新清单失败: expected value at line 1 column 1",
            "代码签名校验失败: code object is not signed at all",
            "准备更新暂存任务中断: task 12 was cancelled",
            "连接特权助手失败: /var/run/meowoo-helper.sock Broken pipe",
        ] {
            let res = format_text_error("操作失败，请展开详情查看原因。", leaked_candidate);
            assert_eq!(
                res.summary, "操作失败，请展开详情查看原因。",
                "mixed raw error leaked into summary: {leaked_candidate}"
            );
            assert_eq!(res.detail.as_deref(), Some(leaked_candidate));
        }

        // Pure user-facing Chinese messages (even with a single technical acronym like TUN/utun4) stay clean.
        let tun_conflict = format_text_error(
            "回退文案",
            "检测到其他程序正在使用 TUN（utun4），请先关闭冲突客户端。",
        );
        assert_eq!(
            tun_conflict.summary,
            "检测到其他程序正在使用 TUN（utun4），请先关闭冲突客户端。"
        );
        assert!(tun_conflict.detail.is_none());
    }
}
