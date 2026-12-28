//! Login item registration (macOS LaunchAgent plist; disabled in dev builds).

use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use thiserror::Error;

use crate::util::{
    atomic_write_no_symlink, has_app_translocation_component, launchd_plist,
    run_command_with_timeout,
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
    let exe = enabled.then(std::env::current_exe).transpose()?;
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
    launchd_plist("app.meowoo", &[exe_str, "--background"], "")
        .map_err(|err| LoginItemError::InvalidConfig(err.to_string()))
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
        return Ok(());
    }
    let detail = crate::command_diagnostic(&out)
        .map(|message| message.trim().to_owned())
        .unwrap_or_else(|| format!("plutil -lint exited with {}", out.status));
    Err(LoginItemError::InvalidConfig(detail))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn login_item_respects_home_and_the_dev_guard() {
        const CASE: &str = "MEOWOO_LOGIN_ITEM_TEST_CASE";
        if let Ok(case) = std::env::var(CASE) {
            let home = std::env::current_dir().unwrap().join("home");
            if case == "no-home" {
                assert!(std::env::var_os("HOME").is_none());
                set_launch_at_login(true).unwrap();
                return;
            }
            assert_eq!(std::env::var_os("HOME"), Some(home.into_os_string()));
            match case.as_str() {
                "enable" => set_launch_at_login(true).unwrap(),
                "disable" => set_launch_at_login(false).unwrap(),
                "dev" => {
                    for enabled in [false, true] {
                        assert!(matches!(
                            set_launch_at_login(enabled),
                            Err(LoginItemError::DisabledInDev)
                        ));
                    }
                }
                _ => panic!("unexpected test case: {case}"),
            }
            return;
        }

        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().canonicalize().unwrap().join("home");
        let exe = std::env::current_exe().unwrap();
        let run = |case: &str| {
            let mut cmd = Command::new(&exe);
            cmd.args([
                "--exact",
                "login_item::tests::login_item_respects_home_and_the_dev_guard",
            ])
            .current_dir(tmp.path())
            .env(CASE, case)
            .env("HOME", &home)
            .env_remove("MEOWOO_DEV");
            match case {
                "dev" => {
                    cmd.env("MEOWOO_DEV", "1");
                }
                "no-home" => {
                    cmd.env_remove("HOME");
                }
                _ => {}
            }
            let out = cmd.output().unwrap();
            assert!(out.status.success(), "{case}: {out:?}");
        };

        run("no-home");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 0);
        run("enable");
        let plist = home.join("Library/LaunchAgents/app.meowoo.plist");
        let json = crate::util::command_stdout(
            &mut crate::util::plist_json_command(&plist),
            PLUTIL_LINT_TIMEOUT,
        )
        .unwrap();
        let config: serde_json::Value = serde_json::from_slice(&json).unwrap();
        assert_eq!(config["Label"], "app.meowoo");
        assert_eq!(
            config["ProgramArguments"],
            serde_json::json!([exe, "--background"])
        );
        assert_eq!(config["RunAtLoad"], true);
        let original = b"existing user configuration";
        fs::write(&plist, original).unwrap();
        run("dev");
        assert_eq!(fs::read(&plist).unwrap(), original);
        run("disable");
        assert!(!plist.exists());
    }

    #[test]
    fn invalid_executables_leave_the_existing_plist_untouched() {
        use std::os::unix::ffi::OsStrExt as _;

        let tmp = tempfile::tempdir().unwrap();
        let plist = tmp.path().join(PLIST_NAME);
        fs::write(&plist, b"previous configuration").unwrap();
        let non_utf8 = Path::new(std::ffi::OsStr::from_bytes(b"/Applications/\xff"));
        for exe in [
            None,
            Some(Path::new("")),
            Some(non_utf8),
            Some(Path::new("/bad\x07")),
        ] {
            assert!(matches!(
                set_launch_at_login_in_dir(tmp.path(), exe, true),
                Err(LoginItemError::InvalidConfig(_))
            ));
            assert_eq!(fs::read(&plist).unwrap(), b"previous configuration");
        }
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn disable_reports_removal_errors_without_deleting_directory_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join(PLIST_NAME);
        fs::create_dir(&dir).unwrap();
        let marker = dir.join("marker");
        fs::write(&marker, b"keep").unwrap();
        assert!(matches!(
            set_launch_at_login_in_dir(tmp.path(), None, false),
            Err(LoginItemError::Io(err)) if err.kind() != ErrorKind::NotFound
        ));
        assert_eq!(fs::read(marker).unwrap(), b"keep");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn malformed_plist_returns_a_trimmed_lint_diagnostic() {
        let err = validate_plist_xml("<plist><dict></plist>").unwrap_err();
        let LoginItemError::InvalidConfig(detail) = err else {
            panic!("unexpected validation error: {err}");
        };
        assert!(!detail.is_empty());
        assert_eq!(detail.trim(), detail);
    }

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
