use sha2::{Digest as _, Sha256};
use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{self, ErrorKind, Read as _, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _};
use std::path::{Component, Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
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

pub(crate) fn double_quoted(input: &str) -> String {
    let mut out = String::with_capacity(input.len() + 2);
    out.push('"');
    for ch in input.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\" & linefeed & \""),
            '\r' => out.push_str("\" & return & \""),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Explicit outbound proxy routing policy; never reads ambient OS proxy settings.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyRoute {
    LoopbackMixedPort(u16),
    Direct,
}

impl ProxyRoute {
    pub(crate) fn client_builder(self) -> reqwest::Result<reqwest::ClientBuilder> {
        let builder = reqwest::Client::builder();
        Ok(match self {
            Self::LoopbackMixedPort(port) => {
                builder.proxy(reqwest::Proxy::all(format!("http://127.0.0.1:{port}"))?)
            }
            Self::Direct => builder.no_proxy(),
        })
    }
}

pub(crate) async fn bounded_body(
    mut response: reqwest::Response,
    limit: usize,
) -> reqwest::Result<Option<Vec<u8>>> {
    if response
        .content_length()
        .is_some_and(|len| len > limit as u64)
    {
        return Ok(None);
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if chunk.len() > limit - body.len() {
            return Ok(None);
        }
        body.extend_from_slice(&chunk);
    }
    Ok(Some(body))
}

pub(crate) fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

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

pub(crate) fn launchd_plist(label: &str, args: &[&str], extra: &str) -> io::Result<String> {
    let label = xml_escape(label)?;
    let mut arguments = String::new();
    for arg in args {
        arguments.push_str("    <string>");
        arguments.push_str(&xml_escape(arg)?);
        arguments.push_str("</string>\n");
    }
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>{label}</string>
  <key>ProgramArguments</key>
  <array>
{arguments}  </array>
  <key>RunAtLoad</key>
  <true/>
{extra}</dict>
</plist>
"#
    ))
}

/// Shared lexical check. Callers separately enforce encoding and ownership policies.
pub fn validate_absolute_path(path: &Path, field: &str) -> Result<(), String> {
    if !path.is_absolute() {
        return Err(format!("{field} must be an absolute path"));
    }
    if path.components().any(|c| c == Component::ParentDir) {
        return Err(format!("{field} must not contain '..'"));
    }
    Ok(())
}

pub(crate) fn has_app_translocation_component(path: &Path) -> bool {
    path.components()
        .any(|c| c == Component::Normal(OsStr::new("AppTranslocation")))
}

pub(crate) fn file_name(path: &Path) -> Option<&str> {
    path.file_name()?.to_str()
}

fn no_follow_options() -> OpenOptions {
    let mut open = OpenOptions::new();
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    open.custom_flags(O_NOFOLLOW);
    open
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct RegularFileId(u64, u64);

fn regular_id(meta: fs::Metadata) -> Option<RegularFileId> {
    meta.is_file()
        .then(|| RegularFileId(meta.dev(), meta.ino()))
}

/// Distinguish an unsuitable entry (including a symlink) from a failed lookup.
pub(crate) fn regular_file_id(path: &Path) -> io::Result<Option<RegularFileId>> {
    fs::symlink_metadata(path).map(regular_id)
}

fn not_regular() -> io::Error {
    io::Error::new(ErrorKind::InvalidInput, "path is not a regular file")
}

/// Opens an existing regular file without following a final symlink on macOS/Linux.
/// Reject known non-files before open (in particular, a FIFO can block on open).
pub fn open_regular_file(path: &Path) -> io::Result<File> {
    regular_file_id(path)?.ok_or_else(not_regular)?;
    open_file_no_follow(path).map(|(file, _)| file)
}

pub(crate) fn open_file_no_follow(path: &Path) -> io::Result<(File, RegularFileId)> {
    let file = no_follow_options().read(true).open(path)?;
    let id = regular_id(file.metadata()?).ok_or_else(not_regular)?;
    Ok((file, id))
}

pub(crate) fn sha256_file(file: &mut File) -> io::Result<(u64, String)> {
    let mut hasher = Sha256::new();
    let mut buf = [0; 64 * 1024];
    let mut size = 0u64;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            return Ok((size, hex::encode(hasher.finalize())));
        }
        hasher.update(&buf[..n]);
        size = size.saturating_add(n as u64);
    }
}

pub(crate) fn exclusive_file_options(mode: u32) -> OpenOptions {
    let mut open = no_follow_options();
    open.write(true).create_new(true);
    #[cfg(unix)]
    open.mode(mode);
    open
}

pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    builder.mode(0o700);
    builder.create(path)
}

pub(crate) fn with_private_dir<T, E: From<io::Error>>(
    path: &Path,
    prepare: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    create_private_dir(path)?;
    prepare().inspect_err(|_| {
        let _ = fs::remove_dir_all(path);
    })
}

pub(crate) fn atomic_write_no_symlink(path: &Path, bytes: &[u8], mode: u32) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| io::Error::new(ErrorKind::InvalidInput, "path has no parent directory"))?;

    let reject_symlink = |message: &'static str| match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => Err(io::Error::new(ErrorKind::InvalidInput, message)),
        Err(err) if err.kind() != ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    };
    reject_symlink("refusing to write through symlink")?;
    let file_name = file_name(path).unwrap_or("tmp");
    let open = exclusive_file_options(mode);
    for _ in 0..8 {
        let tmp = temp_path(parent, format_args!(".{file_name}.tmp"));
        let mut file = match open.open(&tmp) {
            Ok(file) => file,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
            Err(err) => return Err(err),
        };
        let result = file.write_all(bytes).and_then(|()| file.sync_all());
        drop(file);
        let result = result
            .and_then(|()| reject_symlink("refusing to replace symlink target"))
            .and_then(|()| fs::rename(&tmp, path));
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        } else {
            let _ = sync_dir(parent);
        }
        return result;
    }
    Err(io::Error::new(
        ErrorKind::AlreadyExists,
        "failed to allocate unique temp file",
    ))
}

pub(crate) fn sync_dir(dir: &Path) -> io::Result<()> {
    File::open(dir)?.sync_all()
}

pub(crate) fn spawn_silent(cmd: &mut Command) -> io::Result<Child> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
}

fn drain(mut pipe: impl io::Read + Send + 'static) -> std::thread::JoinHandle<io::Result<Vec<u8>>> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        pipe.read_to_end(&mut bytes)?;
        Ok(bytes)
    })
}

pub(crate) fn run_command_with_timeout(
    command: &mut Command,
    stdin_bytes: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<Output> {
    let mut child = command
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    let missing = |name| io::Error::other(format!("missing {name}"));
    let stdin_handle = if let Some(payload) = stdin_bytes {
        let mut pipe = child.stdin.take().ok_or_else(|| missing("stdin"))?;
        let bytes = payload.to_vec();
        Some(std::thread::spawn(move || match pipe.write_all(&bytes) {
            Err(e) if e.kind() == ErrorKind::BrokenPipe => Ok(()),
            result => result,
        }))
    } else {
        None
    };
    let out_handle = drain(child.stdout.take().ok_or_else(|| missing("stdout"))?);
    let err_handle = drain(child.stderr.take().ok_or_else(|| missing("stderr"))?);
    let deadline = Instant::now() + timeout;
    let pause = |ms| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::from(ErrorKind::TimedOut));
        }
        std::thread::sleep(remaining.min(Duration::from_millis(ms)));
        Ok(())
    };
    let mut wait = || {
        let mut delay = 1;
        loop {
            if let Some(status) = child.try_wait()? {
                return Ok::<_, io::Error>(status);
            }
            pause(delay)?;
            delay = (delay * 2).min(10);
        }
    };
    let status = wait().inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
    })?;

    // A descendant can inherit the pipes even after the direct child exits.
    fn finish<T>(
        handle: std::thread::JoinHandle<io::Result<T>>,
        pause: impl Fn(u64) -> io::Result<()>,
        panic: &'static str,
    ) -> io::Result<T> {
        while !handle.is_finished() {
            pause(1)?;
        }
        handle.join().map_err(|_| io::Error::other(panic))?
    }
    if let Some(handle) = stdin_handle {
        finish(handle, pause, "stdin writer thread panicked")?;
    }
    Ok(Output {
        status,
        stdout: finish(out_handle, pause, "stdout reader thread panicked")?,
        stderr: finish(err_handle, pause, "stderr reader thread panicked")?,
    })
}

/// For commands whose stderr and stdout are both safe to include in diagnostics.
pub fn command_diagnostic(output: &Output) -> Option<std::borrow::Cow<'_, str>> {
    [&output.stderr, &output.stdout]
        .into_iter()
        .map(|bytes| String::from_utf8_lossy(bytes))
        .find(|text| !text.trim().is_empty())
}

pub(crate) fn failure_stderr(out: &Output) -> Option<std::borrow::Cow<'_, str>> {
    (!out.status.success()).then(|| String::from_utf8_lossy(&out.stderr))
}

pub(crate) fn checked_stdout(out: Output, fallback: &str) -> Result<Vec<u8>, String> {
    let Some(stderr) = failure_stderr(&out) else {
        return Ok(out.stdout);
    };
    let detail = stderr.trim();
    Err(if detail.is_empty() && !fallback.is_empty() {
        format!("{fallback} {}", out.status)
    } else {
        detail.to_owned()
    })
}

pub(crate) fn plist_json_command(path: impl AsRef<Path>) -> Command {
    let mut cmd = Command::new("/usr/bin/plutil");
    cmd.args(["-convert", "json", "-o", "-"]).arg(path.as_ref());
    cmd
}

pub(crate) fn command_stdout(cmd: &mut Command, timeout: Duration) -> io::Result<Vec<u8>> {
    checked_stdout(run_command_with_timeout(cmd, None, timeout)?, "").map_err(io::Error::other)
}

pub(crate) fn current_effective_uid(timeout: Duration) -> io::Result<u32> {
    static CACHED_UID: OnceLock<u32> = OnceLock::new();
    if let Some(&uid) = CACHED_UID.get() {
        return Ok(uid);
    }
    let id_bin = if cfg!(target_os = "macos") || Path::new("/usr/bin/id").is_file() {
        "/usr/bin/id"
    } else {
        "id"
    };
    let out = command_stdout(Command::new(id_bin).arg("-u"), timeout).map_err(|e| {
        if e.kind() == ErrorKind::TimedOut {
            io::Error::new(e.kind(), format!("{id_bin} -u timed out after {timeout:?}"))
        } else {
            e
        }
    })?;
    let raw = String::from_utf8_lossy(&out);
    let uid = raw
        .trim()
        .parse::<u32>()
        .map_err(|e| io::Error::new(ErrorKind::InvalidData, format!("invalid uid: {e}")))?;
    let _ = CACHED_UID.set(uid);
    Ok(uid)
}

pub(crate) fn unix_time() -> Duration {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
}

pub(crate) fn temp_path(parent: &Path, prefix: impl std::fmt::Display) -> PathBuf {
    parent.join(format!(
        "{prefix}-{}-{}",
        std::process::id(),
        next_temp_nonce()
    ))
}

pub(crate) fn next_temp_nonce() -> u64 {
    let counter = TEMP_NONCE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = u64::from(unix_time().subsec_nanos());
    (nanos << 16) ^ counter
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    use super::*;

    #[test]
    fn private_directory_cleanup_only_owns_the_newly_created_directory() {
        let tmp = tempfile::tempdir().unwrap();
        let stage = tmp.path().join("stage");
        let marker = stage.join("ready");
        let failed: io::Result<()> = with_private_dir(&stage, || {
            assert_eq!(fs::metadata(&stage)?.permissions().mode() & 0o777, 0o700);
            fs::write(&marker, b"incomplete")?;
            Err(io::Error::other("failed to prepare"))
        });
        assert_eq!(failed.unwrap_err().to_string(), "failed to prepare");
        assert!(!stage.exists());
        with_private_dir(&stage, || fs::write(&marker, b"keep")).unwrap();
        let existing: io::Result<()> = with_private_dir(&stage, || panic!("must not run"));
        assert_eq!(existing.unwrap_err().kind(), ErrorKind::AlreadyExists);
        assert_eq!(fs::read(marker).unwrap(), b"keep");
        let link = tmp.path().join("alias");
        symlink(&stage, &link).unwrap();
        let linked: io::Result<()> = with_private_dir(&link, || panic!("must not follow"));
        assert!(linked.is_err());
        assert!(link.is_symlink());
        assert!(stage.is_dir());
    }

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

    #[test]
    fn atomic_failure_removes_staging_file_and_exclusive_writes_do_not_clobber() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("dir");
        create_private_dir(&dir).unwrap();
        assert_eq!(
            fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        assert!(atomic_write_no_symlink(&dir, b"cannot replace a directory", 0o600).is_err());
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
        let path = dir.join("archive");
        let mut file = exclusive_file_options(0o600).open(&path).unwrap();
        let bytes = vec![42; 64 * 1024 + 123];
        file.write_all(&bytes).unwrap();
        drop(file);
        assert_eq!(
            exclusive_file_options(0o600)
                .open(&path)
                .unwrap_err()
                .kind(),
            ErrorKind::AlreadyExists
        );
        assert_eq!(
            sha256_file(&mut open_regular_file(&path).unwrap()).unwrap(),
            (bytes.len() as u64, hex::encode(Sha256::digest(&bytes)))
        );
    }

    #[test]
    fn checked_commands_preserve_binary_success_and_never_disclose_stdout_on_failure() {
        use std::os::unix::process::ExitStatusExt as _;
        let output = |code, stderr: &[u8]| Output {
            status: std::process::ExitStatus::from_raw(code << 8),
            stdout: vec![0xff, 0],
            stderr: stderr.to_vec(),
        };
        assert_eq!(
            checked_stdout(output(0, b"warning"), "failed").unwrap(),
            [0xff, 0]
        );
        assert_eq!(checked_stdout(output(1, b" \n"), "").unwrap_err(), "");
        assert_eq!(
            checked_stdout(output(1, b" x\xff \n"), "failed").unwrap_err(),
            "x\u{fffd}"
        );
    }

    #[test]
    fn diagnostics_fall_back_to_stdout_only_for_opted_in_commands() {
        use std::os::unix::process::ExitStatusExt as _;
        let mut out = Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stderr: b"error".to_vec(),
            stdout: b"output".to_vec(),
        };
        assert_eq!(command_diagnostic(&out).as_deref(), Some("error"));
        out.stderr = b"  ".to_vec();
        assert_eq!(command_diagnostic(&out).as_deref(), Some("output"));
        assert_eq!(
            checked_stdout(out, "failed").unwrap_err(),
            "failed exit status: 1"
        );
    }

    #[test]
    fn regular_file_identity_tracks_the_open_file_across_path_replacement() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("asset");
        let alias = tmp.path().join("alias");
        fs::write(&path, b"same bytes").unwrap();
        fs::hard_link(&path, &alias).unwrap();
        let original = regular_file_id(&path).unwrap().unwrap();
        assert_eq!(regular_file_id(&alias).unwrap().unwrap(), original);
        let (file, opened) = open_file_no_follow(&path).unwrap();
        assert_eq!(opened, original);
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"same bytes").unwrap();
        let (_, replaced) = open_file_no_follow(&path).unwrap();
        assert_ne!(replaced, original);
        let meta = file.metadata().unwrap();
        assert_eq!(original, RegularFileId(meta.dev(), meta.ino()));
    }

    #[test]
    fn regular_files_reject_links_directories_and_sockets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test");
        let socket = dir.path().join("socket");
        let link = dir.path().join("link");
        let _server = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        fs::write(&path, b"regular").unwrap();
        symlink(&path, &link).unwrap();
        assert_eq!(
            io::read_to_string(open_regular_file(&path).unwrap()).unwrap(),
            "regular"
        );
        for invalid in [dir.path(), &link, &socket] {
            assert_eq!(
                open_regular_file(invalid).unwrap_err().kind(),
                ErrorKind::InvalidInput
            );
        }
    }

    #[test]
    fn timeout_also_bounds_pipes_held_by_a_descendant() {
        let err = run_command_with_timeout(
            Command::new("/bin/sh").args(["-c", "/bin/sleep 1 & exit 0"]),
            None,
            Duration::from_millis(100),
        )
        .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::TimedOut);
    }
}
