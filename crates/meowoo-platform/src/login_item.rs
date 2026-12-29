//! The bundled macOS login agent is independent of the resident proxy process.

use std::fs;
use std::io::{ErrorKind, Read};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use thiserror::Error;

use crate::app_update::EXPECTED_BUNDLE_IDENTIFIER;
use crate::util::{
    RegularFileId, command_stdout, current_effective_uid, has_app_translocation_component,
    launchd_plist, open_file_no_follow, regular_file_id,
};

const TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum LoginItemError {
    #[error("login item is disabled in isolated runs")]
    DisabledInDev,
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid login item configuration: {0}")]
    InvalidConfig(String),
    #[error("macOS requires approval in Login Items & Extensions")]
    RequiresApproval,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Status {
    Enabled,
    Disabled,
    Approval,
    Missing,
    Interrupted,
}

impl Status {
    fn parse(output: &[u8]) -> Result<Self, LoginItemError> {
        match output.trim_ascii() {
            b"enabled" => Ok(Self::Enabled),
            b"disabled" => Ok(Self::Disabled),
            b"approval" => Ok(Self::Approval),
            b"missing" => Ok(Self::Missing),
            b"interrupted" => Ok(Self::Interrupted),
            _ => Err(LoginItemError::InvalidConfig("unknown agent status".into())),
        }
    }
}

pub fn set_launch_at_login(enabled: bool) -> Result<(), LoginItemError> {
    run(Action::Set(enabled)).map(|_| ())
}

pub fn sync_launch_at_login(saved: bool) -> Result<bool, LoginItemError> {
    run(Action::Sync(saved))
}

pub fn launch_at_login(saved: bool) -> Result<bool, LoginItemError> {
    run(Action::Read(saved))
}

#[derive(Clone, Copy)]
enum Action {
    Set(bool),
    Sync(bool),
    Read(bool),
}

fn run(action: Action) -> Result<bool, LoginItemError> {
    if !cfg!(target_os = "macos")
        || ["MEOWOO_DEV", "MEOWOO_LIVE_HEADLESS", "MEOWOO_DATA_DIR"]
            .iter()
            .any(|var| std::env::var_os(var).is_some())
    {
        return Err(LoginItemError::DisabledInDev);
    }
    let exe = std::env::current_exe()?;
    let Some(home) = std::env::var_os("HOME").map(PathBuf::from) else {
        return Err(LoginItemError::DisabledInDev);
    };
    let Some(bundle) = exe.ancestors().nth(3) else {
        return Err(LoginItemError::DisabledInDev);
    };
    if !exe.ends_with("Contents/MacOS/meowoo")
        || bundle.extension().is_none_or(|ext| ext != "app")
        || !home.is_absolute()
    {
        return Err(LoginItemError::DisabledInDev);
    }
    if has_app_translocation_component(&exe) {
        return Err(LoginItemError::InvalidConfig("app is translocated".into()));
    }
    let controller = exe.with_file_name("meowoo-login");
    let legacy = home
        .join("Library/LaunchAgents")
        .join(format!("{EXPECTED_BUNDLE_IDENTIFIER}.plist"));
    apply(action, &exe, &legacy, |verb| {
        let mut cmd = Command::new(&controller);
        cmd.arg(verb);
        if verb == "legacy" {
            cmd.arg(&legacy);
        }
        let timeout = if matches!(verb, "enable" | "sync") {
            Duration::from_secs(18)
        } else {
            TIMEOUT
        };
        Status::parse(&command_stdout(&mut cmd, timeout)?)
    })
}

fn apply(
    action: Action,
    exe: &Path,
    legacy: &Path,
    mut service: impl FnMut(&str) -> Result<Status, LoginItemError>,
) -> Result<bool, LoginItemError> {
    let old = match legacy_id(legacy, exe) {
        Err(_) if matches!(action, Action::Set(false)) => None,
        result => result?,
    };
    let remove_old = || {
        if old.is_some() {
            let current = legacy_id(legacy, exe)?;
            if current.is_none() {
                return Ok(());
            }
            if current != old {
                return Err(LoginItemError::InvalidConfig(
                    "login item changed during migration".into(),
                ));
            }
            if let Err(err) = fs::remove_file(legacy)
                && err.kind() != ErrorKind::NotFound
            {
                return Err(err.into());
            }
        }
        Ok(())
    };
    if matches!(action, Action::Set(false)) {
        if !matches!(service("disable")?, Status::Disabled | Status::Missing) {
            return Err(LoginItemError::InvalidConfig(
                "agent still registered".into(),
            ));
        }
        remove_old()?;
        return Ok(false);
    }

    let status = service(if matches!(action, Action::Sync(_)) {
        "sync"
    } else {
        "status"
    })?;
    if status == Status::Enabled {
        if !matches!(action, Action::Read(_)) {
            remove_old()?;
        }
        return Ok(true);
    }
    if matches!(action, Action::Sync(false) | Action::Read(false)) {
        return Ok(false);
    }
    let legacy_status = if old.is_some() {
        Some(service("legacy")?)
    } else {
        None
    };
    if legacy_status == Some(Status::Missing) && !matches!(action, Action::Set(_)) {
        return Err(LoginItemError::InvalidConfig(
            "legacy login item status unavailable".into(),
        ));
    }
    let legacy_enabled = legacy_status == Some(Status::Enabled);
    match action {
        Action::Read(_) if status == Status::Interrupted => {
            return Err(LoginItemError::InvalidConfig(
                "login agent upgrade interrupted".into(),
            ));
        }
        Action::Read(_) => return Ok(legacy_enabled),
        Action::Sync(_) if !legacy_enabled && status != Status::Interrupted => return Ok(false),
        _ => {}
    }
    if status == Status::Approval || legacy_status == Some(Status::Approval) {
        return Err(LoginItemError::RequiresApproval);
    }
    match service("enable")? {
        Status::Enabled => {
            if let Err(err) = remove_old() {
                service("disable")?;
                return Err(err);
            }
            Ok(true)
        }
        Status::Approval => Err(LoginItemError::RequiresApproval),
        _ => Err(LoginItemError::InvalidConfig(
            "agent not enabled after registration".into(),
        )),
    }
}

// Recognize only the exact file emitted by previous versions for this installation.
fn legacy_id(legacy: &Path, exe: &Path) -> Result<Option<RegularFileId>, LoginItemError> {
    let invalid = || LoginItemError::InvalidConfig("unrecognized legacy login item".into());
    let id = match regular_file_id(legacy) {
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        result => result?.ok_or_else(invalid)?,
    };
    if !fs::symlink_metadata(legacy.parent().ok_or_else(invalid)?)?.is_dir() {
        return Err(invalid());
    }
    let expected = launchd_plist(
        EXPECTED_BUNDLE_IDENTIFIER,
        &[exe.to_str().ok_or_else(invalid)?, "--background"],
        "",
    )?;
    let (file, opened_id) = open_file_no_follow(legacy)?;
    let meta = file.metadata()?;
    if id != opened_id
        || meta.nlink() != 1
        || meta.len() != expected.len() as u64
        || meta.uid() != current_effective_uid(TIMEOUT)?
    {
        return Err(invalid());
    }
    let mut bytes = Vec::new();
    file.take(meta.len() + 1).read_to_end(&mut bytes)?;
    if bytes != expected.as_bytes() {
        return Err(invalid());
    }
    Ok(Some(id))
}

#[cfg(test)]
mod tests;
