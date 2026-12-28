use std::os::unix::net::UnixListener;
use std::process::Command;
use std::time::Duration;

use meowoo_ipc::{ClientRole, IpcMessage, read_frame, validate_hello, write_frame};
use meowoo_model::{AppState, Page};

type TestResult = Result<(), Box<dyn std::error::Error>>;

fn window(dir: &std::path::Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_meowoo-window"));
    cmd.env_remove("MEOWOO_DEMO")
        .env("MEOWOO_DATA_DIR", dir)
        .env("MEOWOO_NO_SYSPROXY", "1");
    cmd
}

#[test]
fn offline_page_and_scene_discovery_agree_without_a_resident_process() -> TestResult {
    let data = tempfile::tempdir()?;
    let pages = window(data.path()).arg("--list-page-scenes").output()?;
    let scenes = window(data.path()).arg("--list-scenes").output()?;
    assert!(pages.status.success() && scenes.status.success());
    let expected = Page::ALL.map(|p| p.scene_name());
    assert_eq!(
        String::from_utf8(pages.stdout)?.lines().collect::<Vec<_>>(),
        expected
    );
    let scenes = String::from_utf8(scenes.stdout)?;
    for name in expected {
        assert!(scenes.lines().any(|line| line == name), "{name}");
    }
    Ok(())
}

#[test]
fn missing_socket_is_a_visible_failure_even_with_an_explicit_scene() -> TestResult {
    let data = tempfile::tempdir()?;
    let sock = data.path().join("missing.sock");
    for explicit in [false, true] {
        let mut cmd = window(data.path());
        if explicit {
            cmd.arg("--socket").arg(&sock).arg("--list-scenes");
        }
        let result = cmd.output()?;
        assert_eq!(result.status.code(), Some(1));
        let diagnostic = String::from_utf8(result.stderr)?;
        assert!(
            diagnostic.contains("failed to connect to resident daemon"),
            "{diagnostic}"
        );
        let expected = if explicit {
            sock.clone()
        } else {
            meowoo_ipc::resolve_ui_socket_path(data.path())
        };
        assert!(diagnostic.contains(&*expected.to_string_lossy()));
    }
    Ok(())
}

#[test]
fn explicit_socket_completes_handshake_before_headless_discovery() -> TestResult {
    let data = tempfile::tempdir()?;
    let socket = data.path().join("ui.sock");
    let listener = UnixListener::bind(&socket)?;
    listener.set_nonblocking(true)?;
    let mut child = window(data.path())
        .arg("--socket")
        .arg(socket)
        .args(["--page", "settings", "--list-scenes"])
        .stdout(std::process::Stdio::piped())
        .spawn()?;
    let deadline = std::time::Instant::now() + Duration::from_secs(8);
    let mut peer = loop {
        match listener.accept() {
            Ok((stream, _)) => break stream,
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    && std::time::Instant::now() < deadline
                    && child.try_wait()?.is_none() =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.into());
            }
        }
    };
    peer.set_nonblocking(false)?;
    peer.set_read_timeout(Some(Duration::from_secs(5)))?;
    let hello = read_frame(&mut peer)?.ok_or("missing hello")?;
    assert_eq!(validate_hello(&hello)?, ClientRole::UiWindow);
    write_frame(&mut peer, &IpcMessage::welcome(AppState::default()))?;
    let result = child.wait_with_output()?;
    drop(peer);
    assert!(result.status.success());
    assert!(
        String::from_utf8(result.stdout)?
            .lines()
            .any(|line| line == Page::Settings.scene_name())
    );
    Ok(())
}
