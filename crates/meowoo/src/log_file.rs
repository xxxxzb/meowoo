//! Private (`0600`), bounded rotating file writer for Meowoo application logs.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

use meowoo::private_file::{append_log, create_log, enforce_private_mode, metadata_if_present};
use tracing_subscriber::fmt::MakeWriter;

/// Maximum size of `meowoo.log` before rotating to `meowoo.log.1` (2 MiB).
pub const MAX_APP_LOG_BYTES: u64 = 2 * 1024 * 1024;
pub const APP_LOG_FILE_NAME: &str = "meowoo.log";
pub const APP_LOG_BACKUP_NAME: &str = "meowoo.log.1";

/// Synchronous bounded rotating writer used by `tracing_subscriber`.
///
/// The internal `std::sync::Mutex` is held only during short synchronous file writes and never
/// crosses an `.await` point.
#[derive(Debug)]
pub struct RotatingLogWriter {
    state: Mutex<RotatingFileState>,
}

#[derive(Debug)]
struct RotatingFileState {
    path: PathBuf,
    backup_path: PathBuf,
    max_bytes: u64,
    active: Option<(File, u64)>,
}

impl RotatingLogWriter {
    pub fn new(logs_dir: &Path) -> io::Result<Self> {
        Self::with_max_bytes(logs_dir, MAX_APP_LOG_BYTES)
    }

    pub fn with_max_bytes(logs_dir: &Path, max_bytes: u64) -> io::Result<Self> {
        meowoo_core_manager::paths::ensure_owned_dir(logs_dir)?;
        let path = logs_dir.join(APP_LOG_FILE_NAME);
        let file = append_log(&path)?;
        let current_size = file.metadata()?.len();
        Ok(Self {
            state: Mutex::new(RotatingFileState {
                path,
                backup_path: logs_dir.join(APP_LOG_BACKUP_NAME),
                max_bytes: max_bytes.max(1),
                active: Some((file, current_size)),
            }),
        })
    }
}

impl RotatingFileState {
    fn rotate(&mut self) -> io::Result<()> {
        use std::os::unix::fs::MetadataExt as _;

        if metadata_if_present(&self.backup_path)?.is_some_and(|m| m.is_symlink()) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!(
                    "refusing to write symlink log path {}",
                    self.backup_path.display()
                ),
            ));
        }
        if let Some(meta) = metadata_if_present(&self.path)? {
            let Some((file, _)) = &mut self.active else {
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
        self.active = None;
        Ok(())
    }
}

pub struct RotatingLogGuard<'a>(Option<MutexGuard<'a, RotatingFileState>>);

impl Write for RotatingLogGuard<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let Some(state) = self.0.as_deref_mut() else {
            return Ok(buf.len());
        };
        if let Some((_, size)) = &state.active
            && *size > 0
            && (*size >= state.max_bytes || size.saturating_add(buf.len() as u64) > state.max_bytes)
        {
            state.rotate()?;
        }
        // After a failed exclusive create, retry creation without reopening a replacement.
        let (file, size) = match &mut state.active {
            Some(active) => active,
            None => state.active.insert((create_log(&state.path)?, 0)),
        };
        let written = file.write(buf)?;
        *size = size.saturating_add(written as u64);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0
            .as_mut()
            .and_then(|state| state.active.as_mut())
            .map_or(Ok(()), |(file, _)| file.flush())
    }
}

impl<'a> MakeWriter<'a> for RotatingLogWriter {
    type Writer = RotatingLogGuard<'a>;

    fn make_writer(&'a self) -> Self::Writer {
        RotatingLogGuard(self.state.lock().ok())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::expect_used, clippy::unwrap_used)]

    use super::*;

    #[test]
    fn symlink_backup_blocks_rotation_until_removed_without_data_loss() -> io::Result<()> {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let tmp = tempfile::tempdir()?;
        let logs = tmp.path().join("logs");
        let writer = RotatingLogWriter::with_max_bytes(&logs, 4)?;
        let path = logs.join(APP_LOG_FILE_NAME);
        let backup = logs.join(APP_LOG_BACKUP_NAME);
        let target = tmp.path().join("outside");
        fs::write(&target, b"keep")?;
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644))?;
        symlink(&target, &backup)?;
        let mut guard = writer.make_writer();
        guard.write_all(b"full")?;
        let error = guard.write_all(b"x").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(fs::read_link(&backup)?, target);
        assert_eq!(fs::read(&target)?, b"keep");
        assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o644);
        assert_eq!(fs::read(&path)?, b"full");

        fs::remove_file(&backup)?;
        guard.write_all(b"y")?;
        assert_eq!(fs::read(&backup)?, b"full");
        assert_eq!(fs::read(&path)?, b"y");
        Ok(())
    }

    #[test]
    fn external_rotation_retires_the_handle_and_protects_a_replacement() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let writer = RotatingLogWriter::new(tmp.path())?;
        let path = tmp.path().join(APP_LOG_FILE_NAME);
        let backup = tmp.path().join(APP_LOG_BACKUP_NAME);
        writer.make_writer().write_all(b"original")?;
        fs::rename(&path, &backup)?;
        let mut state = writer.state.lock().unwrap();
        state.rotate()?;
        assert!(state.active.is_none());
        fs::write(&path, b"replacement")?;
        assert_eq!(state.rotate().unwrap_err().kind(), io::ErrorKind::Other);
        assert!(state.active.is_none());
        assert_eq!(fs::read(&path)?, b"replacement");
        assert_eq!(fs::read(&backup)?, b"original");
        Ok(())
    }

    #[test]
    fn poisoned_writer_consumes_records_without_writing_or_rotating() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let writer = RotatingLogWriter::with_max_bytes(tmp.path(), 4)?;
        writer.make_writer().write_all(b"full")?;
        let result = std::panic::catch_unwind(|| {
            let _guard = writer.make_writer();
            panic!("interrupted log write");
        });
        assert!(result.is_err() && writer.state.is_poisoned());
        let mut guard = writer.make_writer();
        assert_eq!(guard.write(b"lost")?, 4);
        guard.flush()?;
        assert_eq!(fs::read(tmp.path().join(APP_LOG_FILE_NAME))?, b"full");
        assert!(!tmp.path().join(APP_LOG_BACKUP_NAME).try_exists()?);
        Ok(())
    }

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
    fn interrupted_rotation_retries_exclusive_creation_even_for_a_smaller_record() {
        let tmp = tempfile::tempdir().unwrap();
        let writer = RotatingLogWriter::with_max_bytes(tmp.path(), 8).unwrap();
        let path = tmp.path().join(APP_LOG_FILE_NAME);
        writer.make_writer().write_all(b"first").unwrap();
        writer.state.lock().unwrap().rotate().unwrap();
        fs::write(&path, "replacement").unwrap();
        assert_eq!(
            writer.make_writer().write(b"x").unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        fs::remove_file(&path).unwrap();
        writer.make_writer().write_all(b"new").unwrap();
        assert_eq!(fs::read(path).unwrap(), b"new");
        assert_eq!(
            fs::read(tmp.path().join(APP_LOG_BACKUP_NAME)).unwrap(),
            b"first"
        );
    }

    #[test]
    fn rotation_uses_the_reopened_size_and_resets_it_only_for_a_new_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join(APP_LOG_FILE_NAME);
        let backup = temp.path().join(APP_LOG_BACKUP_NAME);
        fs::write(&path, b"ab").unwrap();
        let writer = RotatingLogWriter::with_max_bytes(temp.path(), 4).unwrap();
        writer.make_writer().write_all(b"cd").unwrap();
        assert!(!backup.exists());
        writer.make_writer().write_all(b"e").unwrap();
        writer.make_writer().write_all(b"fgh").unwrap();
        assert_eq!(fs::read(&backup).unwrap(), b"abcd");
        assert_eq!(fs::read(&path).unwrap(), b"efgh");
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
        use std::sync::Arc;
        use std::sync::atomic::{AtomicBool, Ordering};

        let tmp = tempfile::tempdir().expect("tempdir");
        let logs_dir = tmp.path().join("logs");
        fs::create_dir_all(&logs_dir).unwrap();

        let target = tmp.path().join("external-race-target.txt");
        fs::write(&target, b"external-untouched").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o644)).unwrap();

        // 1. Direct proof that `O_NOFOLLOW` makes the kernel itself reject symlinks (`ELOOP`)
        //    even without a prior symlink check.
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

        // 2. Concurrent rename-swap TOCTOU race against append_log, create_log,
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
