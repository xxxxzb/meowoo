//! Source-level behavioral guards enforcing invariants that cannot be fully expressed by Rust's
//! type system alone inside `crates/meowoo`.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

fn repo_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf()
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let mut entries: Vec<_> = std::fs::read_dir(dir)
        .unwrap_or_else(|e| panic!("read_dir {}: {e}", dir.display()))
        .filter_map(Result::ok)
        .collect();
    entries.sort_by_key(|e| e.path());
    for entry in entries {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().and_then(|s| s.to_str()) != Some("tests") {
                collect_rs_files(&path, out);
            }
        } else if path.extension().and_then(|s| s.to_str()) == Some("rs") {
            let name = path.file_name().and_then(|s| s.to_str()).unwrap_or("");
            if name != "tests.rs" && !name.ends_with("_tests.rs") {
                out.push(path);
            }
        }
    }
}

/// Strips test modules (`#[cfg(test)] mod tests { ... }`) from a source file so guards scan
/// production code only.
fn strip_test_modules(source: &str) -> String {
    let mut out = String::with_capacity(source.len());
    let lines: Vec<&str> = source.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let trimmed = lines[i].trim();
        if trimmed == "#[cfg(test)]"
            && lines
                .get(i + 1)
                .is_some_and(|next| next.trim().starts_with("mod "))
        {
            if lines[i + 1].contains(';') {
                i += 2;
                continue;
            }
            let mut depth = 0i32;
            let mut seen_open = false;
            i += 1;
            while i < lines.len() {
                for ch in lines[i].chars() {
                    match ch {
                        '{' => {
                            depth += 1;
                            seen_open = true;
                        }
                        '}' => depth -= 1,
                        _ => {}
                    }
                }
                i += 1;
                if seen_open && depth <= 0 {
                    break;
                }
            }
            continue;
        }
        out.push_str(lines[i]);
        out.push('\n');
        i += 1;
    }
    out
}

/// Detects `toast(ToastLevel::Error, ...)` calls that pass raw `.to_string()` or interpolated
/// error values instead of routing through `toast_formatted_error` + `error_format.rs`.
fn find_raw_error_toast_bypasses(rel_path: &str, source: &str) -> Vec<String> {
    let prod = strip_test_modules(source);
    let mut violations = Vec::new();
    let bytes = prod.as_bytes();
    let needle = "toast(";
    let mut search_from = 0usize;

    while let Some(offset) = prod[search_from..].find(needle) {
        let call_start = search_from + offset;
        search_from = call_start + needle.len();

        // Ignore definitions (`fn toast(`) and `toast_with_detail(` / `toast_formatted_error(`.
        if call_start > 0 {
            let prev = bytes[call_start - 1];
            if prev.is_ascii_alphanumeric() || prev == b'_' {
                continue;
            }
        }
        let line_start = prod[..call_start].rfind('\n').map_or(0, |p| p + 1);
        let prefix = prod[line_start..call_start].trim_start();
        if prefix.starts_with("fn ") || prefix.starts_with("//") {
            continue;
        }

        // Extract balanced call arguments `( ... )`.
        let args_start = call_start + needle.len();
        let mut depth = 1i32;
        let mut args_end = args_start;
        for (rel_idx, ch) in prod[args_start..].char_indices() {
            match ch {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        args_end = args_start + rel_idx;
                        break;
                    }
                }
                _ => {}
            }
        }
        let args = &prod[args_start..args_end];
        if !args.contains("ToastLevel::Error") {
            continue;
        }

        let leaks_raw_error = args.contains(".to_string()")
            || args.contains("format!(\"{err")
            || args.contains("format!(\"{e}")
            || args.contains("format!(\"{e:");
        if leaks_raw_error {
            let line_no = prod[..call_start].bytes().filter(|&b| b == b'\n').count() + 1;
            let snippet = prod[call_start..=args_end.min(prod.len() - 1)]
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ");
            violations.push(format!(
                "{rel_path}:{line_no}: raw error passed to `toast(ToastLevel::Error, ...)`: `{snippet}`\n  \
                 Use `emit.toast_formatted_error(title, format_*_error(...))` from `crates/meowoo/src/error_format.rs` instead."
            ));
        }
    }

    violations
}

#[test]
fn no_raw_error_toast_bypassing_error_format() {
    let root = repo_root();
    let src_dir = root.join("crates/meowoo/src");
    let mut files = Vec::new();
    collect_rs_files(&src_dir, &mut files);

    let mut all_violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let src = std::fs::read_to_string(&path).unwrap();
        all_violations.extend(find_raw_error_toast_bypasses(&rel, &src));
    }

    assert!(
        all_violations.is_empty(),
        "error toasts must route raw errors through `error_format.rs` + `toast_formatted_error`:\n{}",
        all_violations.join("\n")
    );
}

#[test]
fn raw_error_toast_guard_catches_real_past_mistakes() {
    // Reproduces real raw-error toast leaks from `backend.rs` and `backend/subscriptions.rs`.
    let bad = r#"
fn handle_events(emit: &Emitter, err: std::io::Error) {
    emit.toast(ToastLevel::Error, "检查内核更新失败", Some(err.to_string()));
    emit.toast(ToastLevel::Error, "订阅请求异常中断", Some(err.to_string()));
    emit.toast(ToastLevel::Success, "已保存", None);
    emit.toast_formatted_error("已格式化", format_text_error("操作失败", &err.to_string()));
}
"#;
    let found = find_raw_error_toast_bypasses("crates/meowoo/src/backend.rs", bad);
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(found[0].contains("检查内核更新失败"));
    assert!(found[0].contains("toast_formatted_error"));
    assert!(found[1].contains("订阅请求异常中断"));
}
