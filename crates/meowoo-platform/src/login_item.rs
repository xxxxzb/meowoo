//! Login item registration (macOS LaunchAgent plist; disabled in dev builds).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use thiserror::Error;

use crate::util::{
    atomic_write_no_symlink, has_app_translocation_component, run_command_with_timeout, xml_escape,
};

const PLIST_NAME: &str = "app.meowoo.plist";
const PLUTIL_BIN: &str = "/usr/bin/plutil";
const PLUTIL_LINT_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum LoginItemError {
    #[error("login item is disabled in development mode")]
    DisabledInDev,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid login item configuration: {0}")]
    InvalidConfig(String),
}

pub fn set_launch_at_login(enabled: bool) -> Result<(), LoginItemError> {
    if std::env::var_os("MEOWOO_DEV").is_some() {
        return Err(LoginItemError::DisabledInDev);
    }
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let Some(home) = std::env::var_os("HOME") else {
        return Ok(());
    };
    let dir = PathBuf::from(home).join("Library/LaunchAgents");
    let exe = if enabled {
        Some(std::env::current_exe()?)
    } else {
        None
    };
    set_launch_at_login_in_dir(&dir, exe.as_deref(), enabled)
}

fn set_launch_at_login_in_dir(
    dir: &Path,
    exe: Option<&Path>,
    enabled: bool,
) -> Result<(), LoginItemError> {
    let plist_path = dir.join(PLIST_NAME);
    if !enabled {
        match fs::remove_file(&plist_path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(LoginItemError::Io(err)),
        }
    }
    let exe = exe.ok_or_else(|| {
        LoginItemError::InvalidConfig("missing executable path for login item".into())
    })?;
    let content = render_login_item_plist(exe)?;
    validate_plist_xml(&content)?;
    fs::create_dir_all(dir)?;
    atomic_write_no_symlink(&plist_path, content.as_bytes(), 0o600)?;
    Ok(())
}

fn render_login_item_plist(exe: &Path) -> Result<String, LoginItemError> {
    if has_app_translocation_component(exe) {
        return Err(LoginItemError::InvalidConfig(
            "refusing to register AppTranslocation executable path".into(),
        ));
    }
    let exe_str = exe.to_str().filter(|s| !s.is_empty()).ok_or_else(|| {
        LoginItemError::InvalidConfig("executable path is empty or non-UTF-8".into())
    })?;
    let escaped_exe =
        xml_escape(exe_str).map_err(|err| LoginItemError::InvalidConfig(err.to_string()))?;
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>app.meowoo</string>
  <key>ProgramArguments</key>
  <array>
    <string>{escaped_exe}</string>
    <string>--background</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
    ))
}

fn validate_plist_xml(plist_xml: &str) -> Result<(), LoginItemError> {
    if !cfg!(target_os = "macos") {
        return Ok(());
    }
    let out = run_command_with_timeout(
        Command::new(PLUTIL_BIN).args(["-lint", "-"]),
        Some(plist_xml.as_bytes()),
        PLUTIL_LINT_TIMEOUT,
    )?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        let detail = if !stderr.is_empty() {
            stderr
        } else if !stdout.is_empty() {
            stdout
        } else {
            format!("plutil -lint exited with {}", out.status)
        };
        Err(LoginItemError::InvalidConfig(detail))
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    #[test]
    fn render_plist_xml_escapes_special_chars_and_passes_plutil_lint() {
        let weird_exe =
            Path::new("/Applications/Meowoo & <Test> \"App\" '1'.app/Contents/MacOS/meowoo");
        let xml = render_login_item_plist(weird_exe).expect("render plist");
        assert!(xml.contains("&amp; &lt;Test&gt; &quot;App&quot; &apos;1&apos;"));
        assert!(!xml.contains("<Test>"));
        validate_plist_xml(&xml).expect("escaped plist must pass plutil -lint");
    }

    #[test]
    fn render_plist_rejects_app_translocation_and_control_chars() {
        let translocated =
            Path::new("/tmp/AppTranslocation/ABC123/d/Meowoo.app/Contents/MacOS/meowoo");
        assert!(matches!(
            render_login_item_plist(translocated),
            Err(LoginItemError::InvalidConfig(_))
        ));

        let control = Path::new("/Applications/Meowoo\x07.app/Contents/MacOS/meowoo");
        assert!(matches!(
            render_login_item_plist(control),
            Err(LoginItemError::InvalidConfig(_))
        ));
    }

    #[test]
    fn set_launch_at_login_in_dir_writes_atomically_refuses_symlinks_and_cleans_up() {
        let tmp = tempfile::tempdir().unwrap();
        let agents_dir = tmp.path().join("LaunchAgents");
        let exe = Path::new("/Applications/Meowoo & Co.app/Contents/MacOS/meowoo");

        set_launch_at_login_in_dir(&agents_dir, Some(exe), true).expect("enable login item");
        let plist_path = agents_dir.join(PLIST_NAME);
        let meta = fs::symlink_metadata(&plist_path).unwrap();
        assert!(meta.is_file() && !meta.file_type().is_symlink());
        assert_eq!(meta.permissions().mode() & 0o777, 0o600);
        let content = fs::read_to_string(&plist_path).unwrap();
        assert!(content.contains("/Applications/Meowoo &amp; Co.app/Contents/MacOS/meowoo"));
        validate_plist_xml(&content).expect("written plist passes plutil -lint");

        set_launch_at_login_in_dir(&agents_dir, None, false).expect("disable login item");
        assert!(!plist_path.exists());
        set_launch_at_login_in_dir(&agents_dir, None, false).expect("idempotent disable");

        let victim = tmp.path().join("victim.txt");
        fs::write(&victim, b"untouched").unwrap();
        symlink(&victim, &plist_path).unwrap();
        assert!(set_launch_at_login_in_dir(&agents_dir, Some(exe), true).is_err());
        assert_eq!(fs::read(&victim).unwrap(), b"untouched");
    }
}
