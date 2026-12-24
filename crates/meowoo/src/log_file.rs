//! Private (`0600`), bounded rotating file writer for Meowoo application logs.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use meowoo::private_file::{append_log, create_log, enforce_private_mode};
use tracing_subscriber::fmt::MakeWriter;

/// Maximum size of `meowoo.log` before rotating to `meowoo.log.1` (2 MiB).
pub const MAX_APP_LOG_BYTES: u64 = 2 * 1024 * 1024;
pub const APP_LOG_FILE_NAME: &str = "meowoo.log";
pub const APP_LOG_BACKUP_NAME: &str = "meowoo.log.1";

/// Synchronous bounded rotating writer used by `tracing_subscriber`.
///
/// The internal `std::sync::Mutex` is held only during short synchronous file writes and never
/// crosses an `.await` point.
#[derive(Clone, Debug)]
pub struct RotatingLogWriter {
    state: Arc<Mutex<RotatingFileState>>,
}

#[derive(Debug)]
struct RotatingFileState {
    path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    file: Option<File>,
    current_size: u64,
}

impl RotatingLogWriter {
    pub fn new(logs_dir: &Path) -> io::Result<Self> {
        Self::with_max_bytes(logs_dir, MAX_APP_LOG_BYTES)
    }

    pub fn with_max_bytes(logs_dir: &Path, max_bytes: u64) -> io::Result<Self> {
        meowoo_core_manager::paths::ensure_owned_dir(logs_dir)?;
        let path = logs_dir.join(APP_LOG_FILE_NAME);
        let backup_path = logs_dir.join(APP_LOG_BACKUP_NAME);
        let (file, current_size) = open_private_append(&path)?;
        Ok(Self {
            state: Arc::new(Mutex::new(RotatingFileState {
                path,
                backup_path,
                max_bytes: max_bytes.max(1),
                file: Some(file),
                current_size,
            })),
        })
    }
}

impl RotatingFileState {
    fn rotate(&mut self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;

        refuse_symlink(&self.backup_path)?;
        match fs::symlink_metadata(&self.path) {
            Ok(meta) => {
                let Some(file) = self.file.as_mut() else {
                    return Err(io::Error::other("unexpected log file during rotation"));
                };
                let opened = file.metadata()?;
                if !meta.is_file() || (meta.dev(), meta.ino()) != (opened.dev(), opened.ino()) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "active log path changed",
                    ));
                }
                file.flush()?;
                enforce_private_mode(file)?;
                fs::rename(&self.path, &self.backup_path)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        self.file = None;
        let file = create_log(&self.path)?;
        self.file = Some(file);
        self.current_size = 0;
        Ok(())
    }

    fn write_bytes(&mut self, buf: &[u8]) -> io::Result<usize> {
        let incoming = u64::try_from(buf.len()).unwrap_or(u64::MAX);
        if self.current_size >= self.max_bytes
            || (self.current_size > 0
                && self.current_size.saturating_add(incoming) > self.max_bytes)
        {
            self.rotate()?;
        }
        if self.file.is_none() {
            let (file, size) = open_private_append(&self.path)?;
            self.file = Some(file);
            self.current_size = size;
        }
        let Some(file) = self.file.as_mut() else {
            return Err(io::Error::other("log file handle unavailable"));
        };
        let written = file.write(buf)?;
        self.current_size = self
            .current_size
            .saturating_add(u64::try_from(written).unwrap_or(u64::MAX));
        Ok(written)
    }

    fn flush_file(&mut self) -> io::Result<()> {
        if let Some(file) = self.file.as_mut() {
            file.flush()?;
        }
        Ok(())
    }
}

pub struct RotatingLogGuard<'a>(RotatingLogGuardInner<'a>);

enum RotatingLogGuardInner<'a> {
    Locked(MutexGuard<'a, RotatingFileState>),
    Unavailable,
}

impl Write for RotatingLogGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            RotatingLogGuardInner::Locked(state) => state.write_bytes(buf),
            RotatingLogGuardInner::Unavailable => Ok(buf.len()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            RotatingLogGuardInner::Locked(state) => state.flush_file(),
            RotatingLogGuardInner::Unavailable => Ok(()),
        }
    }
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = RotatingLogGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        match self.state.lock() {
            Ok(guard) => RotatingLogGuard(RotatingLogGuardInner::Locked(guard)),
            Err(_) => RotatingLogGuard(RotatingLogGuardInner::Unavailable),
        }
    }
}

fn refuse_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to write symlink log path {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

fn open_private_append(path: &Path) -> io::Result<(File, u64)> {
    let file = append_log(path)?;
    let size = file.metadata()?.len();
    Ok((file, size))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn creates_private_0600_log_file_and_rotates_at_threshold() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path().join("logs");
        let writer = RotatingLogWriter::with_max_bytes(&logs_dir, 64).expect("create log writer");

        let log_path = logs_dir.join(APP_LOG_FILE_NAME);
        let backup_path = logs_dir.join(APP_LOG_BACKUP_NAME);
        assert!(log_path.is_file());
        assert!(!backup_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "meowoo.log must be 0600");
        }

        {
            let mut w = writer.make_writer();
            w.write_all(b"first-entry-012345678901234567890123456789\n")
                .expect("write first entry");
            w.flush().expect("flush");
        }
        assert!(!backup_path.exists());

        {
            let mut w = writer.make_writer();
            w.write_all(b"second-entry-012345678901234567890123456789\n")
                .expect("write second entry");
            w.flush().expect("flush");
        }
        assert!(backup_path.is_file(), "rotation must create meowoo.log.1");
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "first-entry-012345678901234567890123456789\n"
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "second-entry-012345678901234567890123456789\n"
        );

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let active_mode = fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
            let backup_mode = fs::metadata(&backup_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(active_mode, 0o600, "rotated meowoo.log must stay 0600");
            assert_eq!(backup_mode, 0o600, "rotated meowoo.log.1 must stay 0600");
        }

        {
            let mut w = writer.make_writer();
            w.write_all(b"third-entry-012345678901234567890123456789\n")
                .expect("write third entry");
            w.flush().expect("flush");
        }
        assert_eq!(
            fs::read_to_string(&backup_path).unwrap(),
            "second-entry-012345678901234567890123456789\n"
        );
        assert_eq!(
            fs::read_to_string(&log_path).unwrap(),
            "third-entry-012345678901234567890123456789\n"
        );
    }

    #[test]
    fn refuses_linked_logs_without_changing_data_or_permissions() {
        use std::os::unix::fs::PermissionsExt as _;
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("original");
        fs::write(&target, b"keep").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();
        let log = tmp.path().join(APP_LOG_FILE_NAME);
        fs::hard_link(&target, &log).unwrap();
        assert!(RotatingLogWriter::new(tmp.path()).is_err());
        assert!(create_log(&log).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"keep");
        assert_eq!(
            fs::metadata(target).unwrap().permissions().mode() & 0o777,
            0o644
        );
    }

    #[test]
    fn rotation_preserves_a_replacement_regular_file() {
        let tmp = tempfile::tempdir().unwrap();
        let writer = RotatingLogWriter::with_max_bytes(tmp.path(), 4).unwrap();
        writer.make_writer().write_all(b"1234").unwrap();
        let path = tmp.path().join(APP_LOG_FILE_NAME);
        fs::rename(&path, tmp.path().join("old")).unwrap();
        fs::write(&path, b"replacement").unwrap();
        assert!(writer.make_writer().write_all(b"5").is_err());
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert!(!tmp.path().join(APP_LOG_BACKUP_NAME).exists());
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_log_paths() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path().join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let target = tmp.path().join("outside.txt");
        fs::write(&target, b"keep").unwrap();
        std::os::unix::fs::symlink(&target, logs_dir.join(APP_LOG_FILE_NAME)).unwrap();

        assert!(RotatingLogWriter::with_max_bytes(&logs_dir, 64).is_err());
        assert_eq!(fs::read_to_string(&target).unwrap(), "keep");
    }

    #[cfg(unix)]
    #[test]
    fn rotate_refuses_swapped_symlink_active_log_without_touching_external_target() {
        use std::os::unix::fs::PermissionsExt as _;

        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path().join("logs");
        let writer = RotatingLogWriter::with_max_bytes(&logs_dir, 64).expect("create log writer");

        {
            let mut w = writer.make_writer();
            w.write_all(b"first-entry-012345678901234567890123456789\n")
                .expect("write first entry");
            w.flush().expect("flush");
        }

        let target = tmp.path().join("external.txt");
        fs::write(&target, b"external-data").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        let log_path = logs_dir.join(APP_LOG_FILE_NAME);
        let backup_path = logs_dir.join(APP_LOG_BACKUP_NAME);
        fs::remove_file(&log_path).unwrap();
        std::os::unix::fs::symlink(&target, &log_path).unwrap();

        {
            let mut w = writer.make_writer();
            let err = w
                .write_all(b"second-entry-triggers-rotation-01234567890123456789\n")
                .expect_err("rotation must refuse symlinked meowoo.log");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        }

        assert!(
            fs::symlink_metadata(&backup_path).is_err(),
            "backup_path must not be created or turned into a symlink"
        );
        let mode = fs::metadata(&target).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o644,
            "external symlink target permissions must remain 0o644"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "external-data");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn o_nofollow_and_fd_permissions_resist_symlink_open_and_concurrent_swap_race() {
        use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path().join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        let target = tmp.path().join("external-race-target.txt");
        fs::write(&target, b"external-untouched").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        // 1. Direct proof that `O_NOFOLLOW` makes the kernel itself reject symlinks (`ELOOP`)
        //    even without the pre-check `refuse_symlink`.
        let direct_link = tmp.path().join("direct-link.log");
        std::os::unix::fs::symlink(&target, &direct_link).unwrap();
        let err = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(&direct_link)
            .expect_err("O_NOFOLLOW must reject symlink at kernel open(2)");
        assert_eq!(
            err.raw_os_error(),
            Some(62), // ELOOP on macOS
            "expected macOS ELOOP (62), got {err:?}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "external-untouched");
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644
        );

        // 2. Concurrent rename-swap TOCTOU race against open_private_append, create_log,
        //    and RotatingLogWriter::rotate: external target must never be written, truncated, or chmod'd.
        let stop = Arc::new(AtomicBool::new(false));
        let stop_attacker = Arc::clone(&stop);
        let race_logs_dir = logs_dir.clone();
        let race_target = target.clone();

        let attacker = std::thread::spawn(move || {
            let active = race_logs_dir.join(APP_LOG_FILE_NAME);
            let backup = race_logs_dir.join(APP_LOG_BACKUP_NAME);
            let tmp_link_a = race_logs_dir.join(".race-link-a");
            let tmp_link_b = race_logs_dir.join(".race-link-b");
            while !stop_attacker.load(Ordering::Relaxed) {
                let _ = fs::remove_file(&tmp_link_a);
                if std::os::unix::fs::symlink(&race_target, &tmp_link_a).is_ok() {
                    let _ = fs::rename(&tmp_link_a, &active);
                }
                let _ = fs::remove_file(&tmp_link_b);
                if std::os::unix::fs::symlink(&race_target, &tmp_link_b).is_ok() {
                    let _ = fs::rename(&tmp_link_b, &backup);
                }
            }
        });

        for i in 0..400u32 {
            if let Ok(writer) = RotatingLogWriter::with_max_bytes(&logs_dir, 32) {
                let mut w = writer.make_writer();
                let line = format!("race-entry-{i:04}-0123456789abcdef\n");
                let _ = w.write_all(line.as_bytes());
                let _ = w.write_all(line.as_bytes());
                let _ = w.flush();
            }
        }

        stop.store(true, Ordering::Relaxed);
        attacker.join().expect("join race attacker thread");

        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "external-untouched",
            "symlink race must never append to or truncate external target"
        );
        assert_eq!(
            fs::metadata(&target).unwrap().permissions().mode() & 0o777,
            0o644,
            "symlink race must never chmod external target to 0600"
        );
    }
}
