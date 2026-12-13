//! Core process supervision: stale PID verification, `-v` / `-t` validation, spawn, health check,
//! and graceful SIGTERM -> SIGKILL teardown.

use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use meowoo_core_client::CoreClient;
use meowoo_model::CoreVersion;
use thiserror::Error;
use tokio::process::{Child, Command};
use tracing::{info, warn};

use crate::paths::{AppDirs, atomic_write_private, atomic_write_public};

/// Allows `meow-rs` enough time on `SIGTERM` to tear down TUN routes and restore macOS DNS.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Error)]
pub enum ProcessError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("core version check failed: {0}")]
    VersionCheck(String),
    #[error("core config check (-t) failed: {0}")]
    ConfigCheck(String),
    #[error("health check failed: {0}")]
    HealthCheck(String),
}

/// Runs `meow -v` and parses `Meow Meta <semver>`.
pub async fn validate_version(binary: &Path) -> Result<CoreVersion, ProcessError> {
    let out = Command::new(binary)
        .arg("-v")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if !out.status.success() {
        return Err(ProcessError::VersionCheck(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    CoreVersion::parse_cli_output(&stdout).ok_or_else(|| {
        ProcessError::VersionCheck(format!("unrecognized output: {}", stdout.trim()))
    })
}

/// Runs `meow -t -d <home> -f <config>` to verify a configuration before applying or upgrading.
pub async fn validate_config(
    binary: &Path,
    home: &Path,
    config: &Path,
) -> Result<(), ProcessError> {
    let out = Command::new(binary)
        .arg("-t")
        .arg("-d")
        .arg(home)
        .arg("-f")
        .arg(config)
        .kill_on_drop(true)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .await?;
    if out.status.success() {
        Ok(())
    } else {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let msg = if !stderr.trim().is_empty() {
            stderr.trim().to_string()
        } else {
            stdout.trim().to_string()
        };
        Err(ProcessError::ConfigCheck(msg))
    }
}

/// Ensures a `0600` secret file exists and returns its secret token.
pub fn ensure_secret_file(dirs: &AppDirs) -> Result<String, ProcessError> {
    if dirs.secret_file.is_file() {
        let existing = fs::read_to_string(&dirs.secret_file)?;
        let trimmed = existing.trim().to_string();
        if !trimmed.is_empty() {
            return Ok(trimmed);
        }
    }
    let secret = generate_secret();
    atomic_write_private(&dirs.secret_file, secret.as_bytes())?;
    Ok(secret)
}

fn generate_secret() -> String {
    use sha2::{Digest as _, Sha256};
    let mut hasher = Sha256::new();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    hasher.update(now.to_le_bytes());
    hasher.update(std::process::id().to_le_bytes());
    if let Ok(mut f) = fs::File::open("/dev/urandom") {
        use std::io::Read as _;
        let mut buf = [0u8; 32];
        if f.read_exact(&mut buf).is_ok() {
            hasher.update(buf);
        }
    }
    hex::encode(hasher.finalize())
}

/// Reaps a leftover `meow` process ONLY if recorded in our `meow.pid` AND its OS command line
/// contains our `home_dir`. Never kills by process name or listening port.
pub fn reap_stale_pid(dirs: &AppDirs) {
    let Ok(raw) = fs::read_to_string(&dirs.pid_file) else {
        return;
    };
    let Ok(pid) = raw.trim().parse::<u32>() else {
        let _ = fs::remove_file(&dirs.pid_file);
        return;
    };
    if pid == 0 || pid == std::process::id() {
        let _ = fs::remove_file(&dirs.pid_file);
        return;
    }

    #[cfg(unix)]
    {
        let ps_bin = if Path::new("/bin/ps").is_file() {
            "/bin/ps"
        } else {
            "ps"
        };
        let kill_bin = if Path::new("/bin/kill").is_file() {
            "/bin/kill"
        } else {
            "kill"
        };
        let cmdline = std::process::Command::new(ps_bin)
            .args(["-p", &pid.to_string(), "-o", "command="])
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).to_string());

        let home_str = dirs.home_dir.to_string_lossy();
        if let Some(cmd) = cmdline
            && cmd.contains(home_str.as_ref())
        {
            info!(pid, "reaping stale meow core belonging to this app home");
            let _ = std::process::Command::new(kill_bin)
                .args(["-TERM", &pid.to_string()])
                .status();
            std::thread::sleep(Duration::from_millis(300));
            let _ = std::process::Command::new(kill_bin)
                .args(["-KILL", &pid.to_string()])
                .status();
        }
    }

    let _ = fs::remove_file(&dirs.pid_file);
    let _ = fs::remove_file(&dirs.control_sock);
}

/// Polls `/version` and verifies the mixed proxy port answers TCP connect within `timeout`.
pub async fn health_check(
    client: &CoreClient,
    mixed_port: u16,
    timeout: Duration,
) -> Result<String, ProcessError> {
    let addr = SocketAddr::from(([127, 0, 0, 1], mixed_port));
    let mut last_err = String::from("timed out waiting for core");
    let check = async {
        loop {
            match client.version().await {
                Ok(info) => {
                    if tokio::time::timeout(
                        Duration::from_millis(400),
                        tokio::net::TcpStream::connect(addr),
                    )
                    .await
                    .is_ok_and(|res| res.is_ok())
                    {
                        return info.version;
                    }
                    last_err = format!("mixed port {mixed_port} not yet accepting connections");
                }
                Err(e) => {
                    last_err = e.to_string();
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };
    tokio::time::timeout(timeout, check)
        .await
        .map_err(|_| ProcessError::HealthCheck(last_err))
}

pub struct ManagedCore {
    child: Child,
    pid: Option<u32>,
    binary: PathBuf,
    pid_file: PathBuf,
    control_sock: PathBuf,
}

impl ManagedCore {
    pub fn spawn(binary: &Path, dirs: &AppDirs) -> Result<Self, ProcessError> {
        Self::spawn_with_args(binary, dirs, &[])
    }

    pub fn spawn_with_args(
        binary: &Path,
        dirs: &AppDirs,
        extra_args: &[&str],
    ) -> Result<Self, ProcessError> {
        remove_stale_control_socket(&dirs.control_sock);
        let mut cmd = Command::new(binary);
        cmd.arg("-d")
            .arg(&dirs.home_dir)
            .arg("-f")
            .arg(&dirs.config_yaml)
            .arg("--secret-file")
            .arg(&dirs.secret_file)
            .args(extra_args)
            .stdout(Stdio::null())
            .stderr(Stdio::null());

        #[cfg(unix)]
        cmd.arg("--ext-ctl-unix").arg(&dirs.control_sock);

        let child = cmd.spawn()?;
        let pid = child.id();
        if let Some(p) = pid {
            let _ = atomic_write_public(&dirs.pid_file, p.to_string().as_bytes());
        }
        Ok(Self {
            child,
            pid,
            binary: binary.to_path_buf(),
            pid_file: dirs.pid_file.clone(),
            control_sock: dirs.control_sock.clone(),
        })
    }

    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    #[must_use]
    pub fn binary(&self) -> &Path {
        &self.binary
    }

    pub fn try_wait(&mut self) -> Result<Option<std::process::ExitStatus>, ProcessError> {
        Ok(self.child.try_wait()?)
    }

    pub async fn stop_gracefully(&mut self) {
        if let Some(pid) = self.pid {
            #[cfg(unix)]
            {
                let kill_bin = if Path::new("/bin/kill").is_file() {
                    "/bin/kill"
                } else {
                    "kill"
                };
                let _ = std::process::Command::new(kill_bin)
                    .args(["-TERM", &pid.to_string()])
                    .status();
            }
            #[cfg(not(unix))]
            {
                let _ = self.child.start_kill();
            }
        }
        if tokio::time::timeout(SHUTDOWN_WAIT, self.child.wait())
            .await
            .is_err()
        {
            warn!(pid = ?self.pid, "core did not exit after SIGTERM; sending SIGKILL");
            let _ = self.child.kill().await;
            let _ = self.child.wait().await;
        }
        let _ = fs::remove_file(&self.pid_file);
        remove_stale_control_socket(&self.control_sock);
    }
}

impl Drop for ManagedCore {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        let _ = fs::remove_file(&self.pid_file);
        remove_stale_control_socket(&self.control_sock);
    }
}

fn remove_stale_control_socket(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt as _;
        if let Ok(meta) = fs::symlink_metadata(path)
            && meta.file_type().is_socket()
        {
            let _ = fs::remove_file(path);
        }
    }
    #[cfg(not(unix))]
    {
        let _ = fs::remove_file(path);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use meowoo_core_client::ControlEndpoint;

    #[tokio::test]
    async fn unresponsive_version_request_respects_total_health_budget() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let client = CoreClient::new(ControlEndpoint::Tcp(addr), None);
        let check = health_check(&client, addr.port(), Duration::from_millis(80));
        assert!(matches!(
            tokio::time::timeout(Duration::from_millis(500), check).await,
            Ok(Err(ProcessError::HealthCheck(_)))
        ));
        Ok(())
    }
}
