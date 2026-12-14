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

#[must_use]
pub(crate) fn format_config_gen_error(err: &ConfigGenError) -> FormattedError {
    FormattedError::with_detail(err.user_summary_zh(), err.diagnostic_detail())
}

#[must_use]
pub(crate) fn format_release_error(err: &ReleaseError) -> FormattedError {
    FormattedError::with_detail(err.user_summary_zh(), err.diagnostic_detail())
}

#[must_use]
pub(crate) fn format_client_error(err: &ClientError) -> FormattedError {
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

#[must_use]
pub(crate) fn format_helper_error(err: &HelperClientError) -> FormattedError {
    match err {
        HelperClientError::VersionMismatch {
            installed,
            expected,
        } => FormattedError::with_detail(
            format!(
                "特权助手协议版本不匹配（已安装 v{installed}，需要 v{expected}），请升级修复特权助手。"
            ),
            err.to_string(),
        ),
        HelperClientError::Remote { message, .. } => {
            format_text_error("特权助手未能完成该操作，请检查状态后重试。", message)
        }
        _ if err.is_unavailable() => FormattedError::with_detail(
            "特权助手服务未运行或暂时不可用，请检查安装状态后重试。",
            err.to_string(),
        ),
        _ => FormattedError::with_detail(
            "与特权助手通信失败，请检查助手状态后重试。",
            err.to_string(),
        ),
    }
}

#[must_use]
pub(crate) fn format_keychain_error(err: &KeychainError) -> FormattedError {
    FormattedError::with_detail(
        "无法读写 macOS 系统钥匙串，请检查系统权限后重试。",
        err.to_string(),
    )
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

#[must_use]
pub(crate) fn format_login_item_error(err: &LoginItemError) -> FormattedError {
    FormattedError::with_detail(
        "无法修改 macOS 开机自启动设置，请在系统设置中检查登录项权限。",
        err.to_string(),
    )
}

#[must_use]
pub(crate) fn format_sysproxy_error(err: &SystemProxyError) -> FormattedError {
    FormattedError::with_detail(
        "无法读写 macOS 系统代理设置，请检查当前网络服务或系统权限后重试。",
        err.to_string(),
    )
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
    if text.is_empty() || text.contains('\n') || text.chars().count() > 120 {
        return false;
    }
    let has_cjk = text.chars().any(|c| ('\u{4E00}'..='\u{9FFF}').contains(&c));
    if !has_cjk {
        return false;
    }
    let lower = text.to_ascii_lowercase();
    const TECHNICAL_MARKERS: &[&str] = &[
        "error",
        "failed",
        "os error",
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
        "level=error",
        "http ",
        "://",
    ];
    if TECHNICAL_MARKERS.iter().any(|m| lower.contains(m)) {
        return false;
    }
    if has_machine_code_or_unix_path(text) || has_consecutive_ascii_words(text) {
        return false;
    }
    true
}

/// Detects bracketed machine error codes like `[config_policy_rejected]` or Unix paths like `/var/run/...`.
fn has_machine_code_or_unix_path(text: &str) -> bool {
    let bytes = text.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'['
            && let Some(rel_end) = bytes[i + 1..].iter().position(|&b| b == b']')
            && rel_end >= 2
            && bytes[i + 1..i + 1 + rel_end]
                .iter()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return true;
        }
        if bytes[i] == b'/'
            && i + 2 < bytes.len()
            && bytes[i + 1].is_ascii_alphabetic()
            && bytes[i + 2..].contains(&b'/')
        {
            // Distinguish filesystem paths (`/var/run/...`) from short Chinese slash lists (`Clash / mihomo`).
            let prev_is_space = i == 0 || bytes[i - 1].is_ascii_whitespace();
            let next_seg_len = bytes[i + 1..]
                .iter()
                .take_while(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
                .count();
            if prev_is_space && next_seg_len >= 2 && bytes.get(i + 1 + next_seg_len) == Some(&b'/')
            {
                return true;
            }
        }
    }
    false
}

/// Rejects strings containing 2+ consecutive space-separated ASCII English words
/// (e.g. `"not found"`, `"expected value"`, `"Broken pipe"`, `"code object is not signed"`),
/// which almost always indicate raw English library/OS error messages appended to a Chinese prefix.
fn has_consecutive_ascii_words(text: &str) -> bool {
    let mut consecutive = 0usize;
    for token in text.split_whitespace() {
        let trimmed = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
        let is_english_word = trimmed.len() >= 2
            && trimmed.bytes().all(|b| b.is_ascii_alphabetic())
            && trimmed.bytes().any(|b| b.is_ascii_lowercase());
        if is_english_word {
            consecutive += 1;
            if consecutive >= 2 {
                return true;
            }
        } else {
            consecutive = 0;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_core_manager::DownloadErrorKind;
    use std::time::Duration;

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
            let formatted = format_config_gen_error(&err);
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
        let conn = format_client_error(&ClientError::Connect("No such file or directory".into()));
        assert!(conn.summary.contains("无法连接到本地代理内核"));
        assert!(!conn.summary.contains("No such file"));
        assert!(
            conn.detail
                .as_deref()
                .unwrap_or("")
                .contains("No such file")
        );

        let timeout = format_client_error(&ClientError::Timeout(Duration::from_secs(5)));
        assert!(timeout.summary.contains("超时"));
        assert!(!timeout.summary.contains("timed out"));

        let api_500 = format_client_error(&ClientError::Api {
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
        let helper_err = format_helper_error(&HelperClientError::SocketMissing(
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
