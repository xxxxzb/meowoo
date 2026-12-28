use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use meowoo::ipc::{LOCK_FILENAME, WindowControlMessage, connect_ui_session};
use meowoo_ipc::resolve_ui_socket_path;
use meowoo_model::{Page, UiCommand};
use meowoo_platform::app_update::{ENV_UPDATE_READY_FILE, ENV_UPDATE_READY_TOKEN};
use rustix::process::{Pid, Signal, kill_process};

type TestResult = Result<(), Box<dyn std::error::Error>>;
const TIMEOUT: Duration = Duration::from_secs(10);

fn daemon(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_meowoo"));
    cmd.env("HOME", root)
        .env("MEOWOO_DATA_DIR", root)
        .env("MEOWOO_DEV", "1")
        .env("MEOWOO_NO_SYSPROXY", "1")
        .env("MEOWOO_NO_TRAY", "1")
        .env("MEOWOO_CORE_BINARY", "/usr/bin/true")
        .env("MEOWOO_WINDOW_BIN", "/usr/bin/true")
        .env_remove("MEOWOO_HELPER_SOCKET")
        .env_remove(ENV_UPDATE_READY_FILE)
        .env_remove(ENV_UPDATE_READY_TOKEN)
        .arg("--background");
    cmd
}

struct Resident(Child);

impl Drop for Resident {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl Resident {
    fn wait_for(&mut self, ready: impl Fn() -> bool) -> TestResult {
        let deadline = Instant::now() + TIMEOUT;
        while !ready() {
            if let Some(status) = self.0.try_wait()? {
                return Err(format!("resident exited early with {status}").into());
            }
            if Instant::now() >= deadline {
                return Err("resident readiness timeout".into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Ok(())
    }

    fn wait_exit(&mut self) -> std::io::Result<ExitStatus> {
        let deadline = Instant::now() + TIMEOUT;
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            if Instant::now() >= deadline {
                return Err(std::io::ErrorKind::TimedOut.into());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn update_acknowledgement_secondary_activation_quit_and_signal_release_the_instance() -> TestResult
{
    let tmp = tempfile::tempdir()?;
    let root = tmp.path().join("instance");
    let stage = tmp.path().join(".meowoo.stage-test");
    fs::create_dir(&stage)?;
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
    let ready = stage.join("ready.token");
    let socket = resolve_ui_socket_path(&root);
    for signal in [false, true] {
        let mut cmd = daemon(&root);
        if !signal {
            cmd.env(ENV_UPDATE_READY_FILE, &ready)
                .env(ENV_UPDATE_READY_TOKEN, "isolated");
        }
        let mut primary = Resident(cmd.stdout(Stdio::null()).spawn()?);
        primary.wait_for(|| socket.exists() && (signal || ready.exists()))?;
        let ui = connect_ui_session(&socket)?;
        assert_eq!(fs::metadata(&socket)?.mode() & 0o777, 0o600);
        if signal {
            let id = Pid::from_raw(i32::try_from(primary.0.id())?).ok_or("invalid child pid")?;
            kill_process(id, Signal::TERM)?;
        } else {
            assert!(ui.initial_state.app_update_confirmed);
            assert_eq!(fs::read_to_string(&ready)?, "isolated");
            assert_eq!(fs::metadata(&ready)?.mode() & 0o777, 0o600);
            let mut secondary = Resident(
                daemon(&root)
                    .args(["--page", "rules"])
                    .stdout(Stdio::null())
                    .spawn()?,
            );
            assert!(secondary.wait_exit()?.success());
            assert_eq!(
                ui.control_rx.recv_timeout(TIMEOUT)?,
                WindowControlMessage::OpenMainWindow {
                    page: Some(Page::Rules)
                }
            );
            ui.command_tx.send(UiCommand::Quit)?;
        }
        assert!(matches!(
            ui.control_rx.recv_timeout(TIMEOUT)?,
            WindowControlMessage::Shutdown { .. }
        ));
        drop(ui);
        assert!(primary.wait_exit()?.success());
        assert!(!socket.exists());
        fs::File::open(root.join(LOCK_FILENAME))?.try_lock()?;
    }
    Ok(())
}

#[test]
fn startup_rejects_a_non_socket_without_acknowledging_or_replacing_it() -> TestResult {
    let tmp = tempfile::tempdir()?;
    let root = tmp.path();
    let sock = resolve_ui_socket_path(root);
    fs::write(&sock, "unrelated file")?;
    let stage = root.join(".meowoo.stage-invalid");
    fs::create_dir(&stage)?;
    fs::set_permissions(&stage, fs::Permissions::from_mode(0o700))?;
    let ready = stage.join("ready.token");
    let log = root.join("error.log");
    let mut failed = Resident(
        daemon(root)
            .env(ENV_UPDATE_READY_FILE, &ready)
            .stderr(fs::File::create(&log)?)
            .spawn()?,
    );
    assert_eq!(failed.wait_exit()?.code(), Some(1));
    assert!(fs::read_to_string(log)?.contains("single-instance lock error"));
    assert_eq!(fs::read_to_string(sock)?, "unrelated file");
    assert!(!ready.exists());
    fs::File::open(root.join(LOCK_FILENAME))?.try_lock()?;
    Ok(())
}
