use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Write as _};
use std::path::{Component, Path};
use std::process::{Command, Output, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

static TEMP_NONCE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;
#[cfg(all(target_os = "linux", any(target_arch = "aarch64", target_arch = "arm")))]
pub(crate) const O_NOFOLLOW: i32 = 0x10000;
#[cfg(all(
    target_os = "linux",
    not(any(target_arch = "aarch64", target_arch = "arm"))
))]
pub(crate) const O_NOFOLLOW: i32 = 0x20000;

pub(crate) fn xml_escape(input: &str) -> io::Result<String> {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            '\t' | '\n' | '\r' => out.push(ch),
            c if c.is_control() => {
                return Err(io::Error::new(
                    ErrorKind::InvalidInput,
                    format!(
                        "XML text contains disallowed control character U+{:04X}",
                        u32::from(c)
                    ),
                ));
            }
            c => out.push(c),
        }
    }
    Ok(out)
}

pub(crate) fn has_app_translocation_component(path: &Path) -> bool {
    path.components().any(|c| match c {
        Component::Normal(part) => part == OsStr::new("AppTranslocation"),
        _ => false,
    })
}

pub(crate) fn open_file_no_follow(path: &Path) -> io::Result<File> {
    let mut open = OpenOptions::new();
    open.read(true);
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        open.custom_flags(O_NOFOLLOW);
    }
    let file = open.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "path is not a regular file",
        ));
    }
    Ok(file)
}

pub(crate) fn atomic_write_no_symlink(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no parent directory"))?;

    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "refusing to write through symlink",
        ));
    }

    let file_name = path.file_name().and_then(OsStr::to_str).unwrap_or("tmp");
    let pid = std::process::id();
    let mut tmp = None;
    let mut file = None;

    for _ in 0..8 {
        let candidate = parent.join(format!(".{file_name}.tmp-{pid}-{}", next_temp_nonce()));
        let mut open = OpenOptions::new();
        open.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open.mode(mode);
        }
        #[cfg(any(target_os = "macos", target_os = "linux"))]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            open.custom_flags(O_NOFOLLOW);
        }
        match open.open(&candidate) {
            Ok(opened) => {
                tmp = Some(candidate);
                file = Some(opened);
                break;
            }
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        }
    }

    let (Some(tmp_path), Some(mut opened)) = (tmp, file) else {
        return Err(io::Error::new(
            ErrorKind::AlreadyExists,
            "failed to allocate unique temp file",
        ));
    };

    if let Err(err) = opened.write_all(bytes).and_then(|()| opened.sync_all()) {
        drop(opened);
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    drop(opened);

    if let Ok(meta) = fs::symlink_metadata(path)
        && meta.file_type().is_symlink()
    {
        let _ = fs::remove_file(&tmp_path);
        return Err(io::Error::new(
            ErrorKind::InvalidInput,
            "refusing to replace symlink target",
        ));
    }

    if let Err(err) = fs::rename(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    let _ = sync_dir(parent);
    Ok(())
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<Output> {
    if stdin_bytes.is_some() {
        command.stdin(Stdio::piped());
    } else {
        command.stdin(Stdio::null());
    }
    let mut child = command
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let stdin_handle = if let Some(payload) = stdin_bytes {
        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| io::Error::other("missing stdin"))?;
        let owned = payload.to_vec();
        Some(std::thread::spawn(move || -> io::Result<()> {
            let res = stdin.write_all(&owned);
            drop(stdin);
            match res {
                Ok(()) => Ok(()),
                Err(err) if err.kind() == ErrorKind::BrokenPipe => Ok(()),
                Err(err) => Err(err),
            }
        }))
    } else {
        None
    };

    let mut stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing stdout"))?;
    let mut stderr = child
        .stderr
        .take()
        .ok_or_else(|| io::Error::other("missing stderr"))?;

    let out_handle = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf)?;
        Ok(buf)
    });
    let err_handle = std::thread::spawn(move || -> io::Result<Vec<u8>> {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf)?;
        Ok(buf)
    });

    let deadline = Instant::now() + timeout;
    let mut poll_ms = 1u64;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(poll_ms));
                poll_ms = (poll_ms * 2).min(10);
            }
            other => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(other
                    .err()
                    .unwrap_or_else(|| io::Error::from(ErrorKind::TimedOut)));
            }
        }
    };

    if let Some(handle) = stdin_handle {
        handle
            .join()
            .map_err(|_| io::Error::other("stdin writer thread panicked"))??;
    }
    let stdout_bytes = out_handle
        .join()
        .map_err(|_| io::Error::other("stdout reader thread panicked"))??;
    let stderr_bytes = err_handle
        .join()
        .map_err(|_| io::Error::other("stderr reader thread panicked"))??;

    Ok(Output {
        status,
        stdout: stdout_bytes,
        stderr: stderr_bytes,
    })
}

#[cfg(unix)]
pub(crate) fn current_effective_uid() -> io::Result<u32> {
    static CACHED_UID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = CACHED_UID.get() {
        return Ok(uid);
    }
    let id_bin = if Path::new("/usr/bin/id").is_file() {
        "/usr/bin/id"
    } else {
        "id"
    };
    let out =
        run_command_with_timeout(Command::new(id_bin).arg("-u"), None, Duration::from_secs(5))?;
    if !out.status.success() {
        return Err(io::Error::other(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    let raw = String::from_utf8_lossy(&out.stdout);
    let uid = raw
        .trim()
        .parse::<u32>()
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("invalid uid: {e}")))?;
    let _ = CACHED_UID.set(uid);
    Ok(uid)
}

fn next_temp_nonce() -> u64 {
    let counter = TEMP_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    (nanos << 16) ^ counter
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    #[test]
    fn xml_escape_handles_entities_and_rejects_control_chars() {
        assert_eq!(
            xml_escape(r#"a & b <c> "d" 'e'"#).unwrap(),
            "a &amp; b &lt;c&gt; &quot;d&quot; &apos;e&apos;"
        );
        assert_eq!(xml_escape("line1\n\tline2\r").unwrap(), "line1\n\tline2\r");
        assert!(xml_escape("bad\0nul").is_err());
        assert!(xml_escape("bad\x07bell").is_err());
    }

    #[test]
    fn atomic_write_no_symlink_writes_mode_and_refuses_symlinks_and_missing_parents() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("secret.txt");
        atomic_write_no_symlink(&target, b"hello", 0o600).unwrap();
        assert_eq!(fs::read(&target).unwrap(), b"hello");
        assert_eq!(
            fs::symlink_metadata(&target).unwrap().permissions().mode() & 0o777,
            0o600
        );

        let real_file = tmp.path().join("victim.txt");
        fs::write(&real_file, b"original").unwrap();
        let link = tmp.path().join("link.txt");
        symlink(&real_file, &link).unwrap();
        let err = atomic_write_no_symlink(&link, b"pwned", 0o600).unwrap_err();
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(fs::read(&real_file).unwrap(), b"original");

        let missing_parent = tmp.path().join("nonexistent/sub/file.txt");
        assert!(atomic_write_no_symlink(&missing_parent, b"data", 0o600).is_err());
        assert!(!tmp.path().join("nonexistent").exists());
    }

    #[test]
    fn run_command_with_timeout_streams_stdin_and_kills_hanging_child() {
        let out = run_command_with_timeout(
            &mut Command::new("/bin/cat"),
            Some(b"secret-stdin-payload"),
            Duration::from_secs(3),
        )
        .unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, b"secret-stdin-payload");

        let err = run_command_with_timeout(
            Command::new("/bin/sleep").arg("10"),
            None,
            Duration::from_millis(80),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
    }

    #[test]
    fn app_translocation_component_detection_matches_exact_segment() {
        assert!(has_app_translocation_component(Path::new(
            "/tmp/AppTranslocation/ABC/d/Meowoo.app"
        )));
        assert!(!has_app_translocation_component(Path::new(
            "/Applications/Meowoo.app"
        )));
        assert!(!has_app_translocation_component(Path::new(
            "/Applications/NotAppTranslocation/Meowoo.app"
        )));
    }
}
