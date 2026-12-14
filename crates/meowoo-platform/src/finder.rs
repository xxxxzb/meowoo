//! OS file-manager reveal, folder opening, and safe external HTTPS URL launcher.

use std::io;
use std::path::Path;
use std::process::{Command, Stdio};

use url::Url;

fn spawn_and_reap(mut cmd: Command) -> io::Result<()> {
    let child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let slot = std::sync::Arc::new(std::sync::Mutex::new(Some(child)));
    let thread_slot = std::sync::Arc::clone(&slot);
    if std::thread::Builder::new()
        .name("meowoo-open-reaper".into())
        .spawn(move || {
            let taken = thread_slot.lock().ok().and_then(|mut g| g.take());
            if let Some(mut child) = taken {
                let _ = child.wait();
            }
        })
        .is_err()
    {
        let taken = slot.lock().ok().and_then(|mut g| g.take());
        if let Some(mut child) = taken {
            let _ = child.wait();
        }
    }
    Ok(())
}

fn ensure_openable_directory(path: &Path) -> bool {
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() {
            return path.is_dir();
        }
        return meta.is_dir();
    }
    if std::fs::create_dir_all(path).is_err() {
        return false;
    }
    path.is_dir()
}

pub fn open_directory(path: &Path) {
    if !ensure_openable_directory(path) {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg(path);
        let _ = spawn_and_reap(cmd);
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(path);
        let _ = spawn_and_reap(cmd);
    }
    #[cfg(target_os = "windows")]
    {
        let mut cmd = Command::new("explorer");
        cmd.arg(path);
        let _ = spawn_and_reap(cmd);
    }
}

pub fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.arg("-R").arg(path);
        let _ = spawn_and_reap(cmd);
    }
    #[cfg(not(target_os = "macos"))]
    {
        if let Some(parent) = path.parent() {
            open_directory(parent);
        }
    }
}

fn validate_external_https_url(raw_url: &str) -> Result<String, String> {
    let parsed = Url::parse(raw_url.trim()).map_err(|e| format!("无效链接：{e}"))?;
    if parsed.scheme() != "https" {
        return Err(format!("仅允许打开 HTTPS 链接，收到 {}", parsed.scheme()));
    }
    if parsed.host_str().is_none_or(str::is_empty) {
        return Err("链接缺少有效主机名".into());
    }
    let normalized = parsed.as_str();
    if normalized.contains(['\0', '\r', '\n']) {
        return Err("链接包含非法控制字符".into());
    }
    Ok(normalized.to_string())
}

#[cfg(any(target_os = "windows", test))]
fn build_windows_open_url_command(normalized_url: &str) -> Command {
    // Invoke `rundll32.exe url.dll,FileProtocolHandler` directly so `cmd.exe` never parses
    // `&`, `|`, `^`, or `%` metacharacters inside query strings.
    let mut cmd = Command::new("rundll32.exe");
    cmd.args(["url.dll,FileProtocolHandler", normalized_url]);
    cmd
}

/// Opens a validated `https://` URL in the user's default browser.
///
/// # Errors
/// Returns an error if the URL is invalid, does not use `https`, lacks a host, or fails to launch.
pub fn open_external_url(raw_url: &str) -> Result<(), String> {
    let normalized = validate_external_https_url(raw_url)?;

    #[cfg(target_os = "macos")]
    {
        let mut cmd = Command::new("/usr/bin/open");
        cmd.args(["-u", &normalized]);
        spawn_and_reap(cmd).map_err(|e| format!("无法打开外部浏览器：{e}"))
    }
    #[cfg(target_os = "linux")]
    {
        let mut cmd = Command::new("xdg-open");
        cmd.arg(&normalized);
        spawn_and_reap(cmd).map_err(|e| format!("无法打开外部浏览器：{e}"))
    }
    #[cfg(target_os = "windows")]
    {
        let cmd = build_windows_open_url_command(&normalized);
        spawn_and_reap(cmd).map_err(|e| format!("无法打开外部浏览器：{e}"))
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    #[test]
    fn open_external_url_rejects_non_https_and_malformed_inputs() {
        assert!(open_external_url("http://example.com").is_err());
        assert!(open_external_url("file:///Applications/Meowoo.app").is_err());
        assert!(open_external_url("javascript:alert(1)").is_err());
        assert!(open_external_url("-a Calculator").is_err());
        assert!(open_external_url("https://").is_err());
    }

    #[test]
    fn windows_url_launcher_bypasses_cmd_shell_for_ampersand_queries() {
        let normalized =
            validate_external_https_url("https://example.com/releases?a=1&b=2&c=\"x\"")
                .expect("valid https url");
        assert!(!normalized.contains('"'));
        let cmd = build_windows_open_url_command(&normalized);
        assert_eq!(cmd.get_program(), OsStr::new("rundll32.exe"));
        let args: Vec<&OsStr> = cmd.get_args().collect();
        assert_eq!(
            args,
            vec![
                OsStr::new("url.dll,FileProtocolHandler"),
                OsStr::new(normalized.as_str())
            ]
        );
    }

    #[test]
    fn ensure_openable_directory_rejects_regular_files_and_accepts_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("not-a-dir.command");
        std::fs::write(&file, b"#!/bin/sh\n").unwrap();
        assert!(!ensure_openable_directory(&file));

        #[cfg(unix)]
        {
            let link_to_file = tmp.path().join("link-to-file");
            std::os::unix::fs::symlink(&file, &link_to_file).unwrap();
            assert!(!ensure_openable_directory(&link_to_file));
        }

        let new_dir = tmp.path().join("nested/logs");
        assert!(ensure_openable_directory(&new_dir));
        assert!(new_dir.is_dir());
    }

    #[cfg(unix)]
    #[test]
    fn spawn_and_reap_executes_and_reaps_short_lived_child() {
        let cmd = Command::new("/usr/bin/true");
        spawn_and_reap(cmd).expect("spawn and reap /usr/bin/true");
    }
}
