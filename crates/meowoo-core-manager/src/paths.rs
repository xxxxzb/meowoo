//! Application support directories and atomic `0600` file persistence.

#[cfg(unix)]
use rustix::fs::{Mode, OFlags, open};
use std::ffi::OsStr;
use std::fs;
use std::io::{self, Error, ErrorKind, Write as _};
#[cfg(unix)]
use std::os::unix::fs::{
    DirBuilderExt as _, MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEMP_FILE_COUNTER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Debug)]
pub struct AppDirs {
    pub root: PathBuf,
    pub cores_dir: PathBuf,
    pub current_json: PathBuf,
    pub home_dir: PathBuf,
    pub config_yaml: PathBuf,
    pub control_sock: PathBuf,
    pub secret_file: PathBuf,
    pub pid_file: PathBuf,
    pub settings_json: PathBuf,
    pub traffic_ledger_json: PathBuf,
    pub profiles_dir: PathBuf,
    pub logs_dir: PathBuf,
}

impl AppDirs {
    #[must_use]
    pub fn from_root(root: PathBuf) -> Self {
        Self {
            cores_dir: root.join("cores"),
            current_json: root.join("current.json"),
            home_dir: root.join("home"),
            config_yaml: root.join("config.yaml"),
            control_sock: root.join("controller.sock"),
            secret_file: root.join("secret"),
            pid_file: root.join("meow.pid"),
            settings_json: root.join("settings.json"),
            traffic_ledger_json: root.join("traffic_ledger.json"),
            profiles_dir: root.join("profiles"),
            logs_dir: root.join("logs"),
            root,
        }
    }

    /// Resolves the platform application data directory (`~/Library/Application Support/Meowoo` on macOS).
    /// Setting `MEOWOO_DEV=1` isolates into `Meowoo-Dev` so dev runs never touch an installed instance.
    #[must_use]
    pub fn default_platform() -> Self {
        let dev = std::env::var_os("MEOWOO_DEV").is_some();
        let override_dir = std::env::var_os("MEOWOO_DATA_DIR");
        let root = resolve_platform_root(
            dev,
            override_dir.as_deref(),
            std::env::var_os("HOME").as_deref(),
            std::env::var_os("APPDATA").as_deref(),
            std::env::var_os("XDG_DATA_HOME").as_deref(),
        );
        Self::from_root(root)
    }

    pub fn ensure_layout(&self) -> io::Result<()> {
        for dir in [
            &self.root,
            &self.cores_dir,
            &self.home_dir,
            &self.profiles_dir,
            &self.logs_dir,
        ] {
            #[cfg(unix)]
            ensure_owned_dir(dir)?;
            #[cfg(not(unix))]
            fs::create_dir_all(dir)?;
        }
        Ok(())
    }

    #[must_use]
    pub fn profile_path(&self, id: &str) -> PathBuf {
        self.profile_file(id, ".yaml")
    }

    /// Private (`0600`) sidecar storing the external filesystem path for a linked local-file profile.
    #[must_use]
    pub fn profile_source_path(&self, id: &str) -> PathBuf {
        self.profile_file(id, ".source")
    }

    fn profile_file(&self, id: &str, suffix: &str) -> PathBuf {
        let mut name = String::with_capacity(id.len() + suffix.len());
        name.extend(id.chars().map(|c| match c {
            'a'..='z' | 'A'..='Z' | '0'..='9' | '-' => c,
            _ => '_',
        }));
        name.push_str(suffix);
        self.profiles_dir.join(name)
    }
}

/// Opens an application-owned directory without following the final component.
#[cfg(unix)]
pub fn ensure_owned_dir(path: &Path) -> io::Result<fs::File> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)?;
    let dir = open_no_follow(path, OFlags::DIRECTORY)?;
    let meta = dir.metadata()?;
    if meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o022 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "refused foreign or group/world-writable directory {}",
                path.display()
            ),
        ));
    }
    Ok(dir)
}

/// Atomically writes sensitive data (config, secret, profiles, `settings.json`) with `0600` permissions on Unix.
pub fn atomic_write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with_mode(path, 0o600, |f| f.write_all(bytes))
}

/// Atomically writes non-secret metadata (e.g. `current.json`).
pub fn atomic_write_public(path: &Path, bytes: &[u8]) -> io::Result<()> {
    atomic_write_with_mode(path, 0o644, |f| f.write_all(bytes))
}

fn reject_symlink_destination(path: &Path) -> io::Result<()> {
    if if_present(fs::symlink_metadata(path))?.is_some_and(|m| m.is_symlink()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refused to overwrite symlink {}", path.display()),
        ));
    }
    Ok(())
}

pub(crate) fn read_prefix(reader: impl io::Read, limit: u64) -> io::Result<Vec<u8>> {
    use io::Read as _;
    let mut bytes = Vec::new();
    reader.take(limit).read_to_end(&mut bytes)?;
    Ok(bytes)
}

/// Keeps permission, invalid path and all other I/O failures distinct from a missing file.
pub fn if_present<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

#[cfg(unix)]
fn open_no_follow(path: &Path, flags: OFlags) -> rustix::io::Result<fs::File> {
    let flags = flags | OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW;
    open(path, flags, Mode::empty()).map(fs::File::from)
}

pub(crate) enum CoreFile {
    Store,
    #[cfg(unix)]
    Secret,
}

impl CoreFile {
    pub(crate) fn open(self, path: &Path) -> io::Result<(fs::File, fs::Metadata)> {
        let invalid = |reason| Error::new(ErrorKind::InvalidInput, reason);
        #[cfg(unix)]
        let file = match open_no_follow(path, OFlags::NONBLOCK | OFlags::NOCTTY) {
            Err(rustix::io::Errno::LOOP) if matches!(self, Self::Secret) => {
                return Err(invalid("refused non-regular secret file"));
            }
            result => result?,
        };
        #[cfg(not(unix))]
        let file = {
            if std::fs::symlink_metadata(path)?.is_symlink() {
                return Err(invalid("linked core store file"));
            }
            std::fs::File::open(path)?
        };
        let meta = file.metadata()?;
        #[cfg(unix)]
        let owned = meta.uid() == rustix::process::geteuid().as_raw();
        #[cfg(unix)]
        let denied = |reason| Error::new(ErrorKind::PermissionDenied, reason);
        match self {
            Self::Store if !meta.is_file() => Err(invalid("expected a regular core store file")),
            #[cfg(unix)]
            Self::Store if !owned || meta.mode() & 0o022 != 0 => {
                Err(denied("untrusted core store file"))
            }
            #[cfg(unix)]
            Self::Secret if !meta.is_file() || meta.nlink() != 1 => Err(invalid(
                "refused non-regular or multiply linked secret file",
            )),
            #[cfg(unix)]
            Self::Secret if !owned => Err(denied("unexpected secret file owner")),
            _ => Ok((file, meta)),
        }
    }
}

pub(crate) fn atomic_write_with_mode<E: From<io::Error>>(
    path: &Path,
    unix_mode: u32,
    write: impl FnOnce(&mut fs::File) -> Result<(), E>,
) -> Result<(), E> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }
    reject_symlink_destination(path)?;

    let nonce = TEMP_FILE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(path.file_name().unwrap_or_default());
    tmp_name.push(format!(".tmp.{}.{nonce}", std::process::id()));
    let tmp = path.with_file_name(tmp_name);

    let mut file = write_new_file(&tmp)?;
    (|| {
        write(&mut file)?;
        #[cfg(unix)]
        file.set_permissions(fs::Permissions::from_mode(unix_mode))?;
        #[cfg(not(unix))]
        let _ = unix_mode;
        file.sync_all()?;
        drop(file);
        reject_symlink_destination(path)?;
        Ok(fs::rename(&tmp, path)?)
    })()
    .inspect_err(|_| {
        let _ = fs::remove_file(tmp);
    })
}

fn write_new_file(tmp: &Path) -> io::Result<fs::File> {
    let mut opts = fs::OpenOptions::new();
    #[cfg(unix)]
    opts.mode(0o600);
    opts.write(true).create_new(true).open(tmp)
}

fn resolve_platform_root(
    dev: bool,
    override_dir: Option<&OsStr>,
    home: Option<&OsStr>,
    appdata: Option<&OsStr>,
    xdg_data_home: Option<&OsStr>,
) -> PathBuf {
    let name = if dev { "Meowoo-Dev" } else { "Meowoo" };
    if let Some(dir) = override_dir.filter(|d| !d.to_string_lossy().trim().is_empty()) {
        return PathBuf::from(dir);
    }
    if cfg!(target_os = "macos") {
        Path::new(home.unwrap_or_else(|| OsStr::new("/tmp")))
            .join("Library/Application Support")
            .join(name)
    } else if cfg!(target_os = "windows") {
        Path::new(appdata.unwrap_or_else(|| OsStr::new("."))).join(name)
    } else {
        xdg_data_home
            .map(PathBuf::from)
            .or_else(|| home.map(|h| PathBuf::from(h).join(".local/share")))
            .unwrap_or_else(|| PathBuf::from("/tmp"))
            .join(name.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn platform_root_uses_fresh_meowoo_dir_and_respects_dev_and_override() {
        let home = Some(OsStr::new("/tmp/fake-home"));
        let prod = resolve_platform_root(false, None, home, None, None);
        let dev = resolve_platform_root(true, None, home, None, None);
        #[cfg(target_os = "macos")]
        {
            assert_eq!(
                prod,
                PathBuf::from("/tmp/fake-home/Library/Application Support/Meowoo")
            );
            assert_eq!(
                dev,
                PathBuf::from("/tmp/fake-home/Library/Application Support/Meowoo-Dev")
            );
        }
        let custom = resolve_platform_root(
            false,
            Some(OsStr::new("/tmp/custom-meowoo")),
            home,
            None,
            None,
        );
        assert_eq!(custom, PathBuf::from("/tmp/custom-meowoo"));

        let empty_override =
            resolve_platform_root(false, Some(OsStr::new("   ")), home, None, None);
        assert_eq!(empty_override, prod);
    }

    #[test]
    fn profile_source_path_sanitizes_id_and_atomic_write_private_sets_0600() {
        let tmp = std::env::temp_dir().join(format!("meowoo-paths-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let dirs = AppDirs::from_root(tmp.clone());
        dirs.ensure_layout().expect("layout");

        let yaml_path = dirs.profile_path("../evil/local-1");
        let source_path = dirs.profile_source_path("../evil/local-1");
        assert_eq!(yaml_path.parent(), Some(dirs.profiles_dir.as_path()));
        assert_eq!(source_path.parent(), Some(dirs.profiles_dir.as_path()));
        assert_eq!(
            yaml_path.file_name().and_then(|s| s.to_str()),
            Some("___evil_local-1.yaml")
        );
        assert_eq!(
            source_path.file_name().and_then(|s| s.to_str()),
            Some("___evil_local-1.source")
        );

        atomic_write_private(&source_path, b"/tmp/example.yaml").expect("write private");
        assert_eq!(
            fs::read_to_string(&source_path).unwrap(),
            "/tmp/example.yaml"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&source_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "private source sidecar must be 0600");
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn temp_file_collision_preserves_existing_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("existing");
        fs::write(&path, b"original").unwrap();
        assert_eq!(
            write_new_file(&path).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(fs::read(path).unwrap(), b"original");
    }

    #[cfg(unix)]
    #[test]
    fn layout_rejects_linked_and_shared_writable_directories() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};
        let tmp = tempfile::tempdir().unwrap();
        let dirs = AppDirs::from_root(tmp.path().join("app"));
        dirs.ensure_layout().unwrap();
        assert_eq!(
            fs::metadata(&dirs.root).unwrap().permissions().mode() & 0o777,
            0o700
        );
        fs::set_permissions(&dirs.home_dir, fs::Permissions::from_mode(0o770)).unwrap();
        assert_eq!(
            dirs.ensure_layout().unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        fs::remove_dir(&dirs.home_dir).unwrap();
        symlink(tmp.path(), &dirs.home_dir).unwrap();
        assert!(dirs.ensure_layout().is_err());
    }

    #[test]
    fn atomic_write_refuses_symlinks_and_supports_concurrent_unique_temp_files() {
        let tmp = tempfile::tempdir().expect("tempdir");

        #[cfg(unix)]
        {
            use std::os::unix::fs::{PermissionsExt as _, symlink};

            let victim = tmp.path().join("victim.txt");
            fs::write(&victim, "original").expect("write victim");
            let link_dst = tmp.path().join("link.json");
            symlink(&victim, &link_dst).expect("symlink");

            let err = atomic_write_private(&link_dst, b"overwrite")
                .expect_err("atomic_write must refuse symlink destination");
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
            assert_eq!(fs::read_to_string(&victim).unwrap(), "original");

            let pub_path = tmp.path().join("public.json");
            atomic_write_public(&pub_path, b"{}").expect("write public");
            assert_eq!(
                fs::metadata(&pub_path).unwrap().permissions().mode() & 0o777,
                0o644
            );
        }

        // Concurrent atomic writes to the same destination must never collide on `.tmp`.
        let shared = tmp.path().join("concurrent.json");
        let handles: Vec<_> = (0..8)
            .map(|i| {
                let p = shared.clone();
                std::thread::spawn(move || {
                    for iter in 0..15 {
                        let payload = format!("writer-{i}-iter-{iter}");
                        atomic_write_private(&p, payload.as_bytes())
                            .expect("concurrent atomic write must succeed");
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("join writer");
        }
        let final_content = fs::read_to_string(&shared).expect("read final");
        assert!(final_content.starts_with("writer-"));
        let leftover_tmps: Vec<_> = fs::read_dir(tmp.path())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().contains(".tmp."))
            .collect();
        assert!(
            leftover_tmps.is_empty(),
            "leftover temps: {leftover_tmps:?}"
        );
    }

    #[test]
    fn failed_rename_removes_only_the_new_temporary_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("occupied");
        fs::create_dir(&dst).unwrap();
        fs::write(dst.join("keep"), b"original").unwrap();
        assert!(atomic_write_private(&dst, b"secret").is_err());
        assert_eq!(fs::read(dst.join("keep")).unwrap(), b"original");
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 1);
    }

    #[test]
    fn failed_writer_never_publishes_partial_or_executable_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("binary");
        fs::write(&dest, b"old").unwrap();
        let result: io::Result<()> = atomic_write_with_mode(&dest, 0o755, |file| {
            file.write_all(b"incomplete")?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(file.metadata()?.permissions().mode() & 0o177, 0);
            }
            Err(io::Error::other("aborted"))
        });
        assert_eq!(result.unwrap_err().to_string(), "aborted");
        assert_eq!(fs::read(dest).unwrap(), b"old");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn profile_and_sidecar_sanitize_the_same_unicode_component() {
        let dirs = AppDirs::from_root("app".into());
        for (id, stem) in [("", ""), ("../天🦀/a..B-9", "______a__B-9"), ("A_B", "A_B")] {
            assert_eq!(
                dirs.profile_path(id),
                dirs.profiles_dir.join(format!("{stem}.yaml"))
            );
            assert_eq!(
                dirs.profile_source_path(id),
                dirs.profiles_dir.join(format!("{stem}.source"))
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn replacing_destination_with_link_during_write_preserves_link_and_cleans_temp() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let dst = dir.path().join("config");
        let victim = dir.path().join("other");
        fs::write(&victim, "original").unwrap();
        let result: io::Result<()> = atomic_write_with_mode(&dst, 0o600, |file| {
            file.write_all(b"new")?;
            symlink(&victim, &dst)
        });
        assert_eq!(result.unwrap_err().kind(), ErrorKind::InvalidInput);
        assert_eq!(fs::read_link(&dst).unwrap(), victim);
        assert_eq!(fs::read(victim).unwrap(), b"original");
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
    }
}
