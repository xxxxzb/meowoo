//! Filesystem loader and lightweight `(mtime, len)` change fingerprint for `/etc/hosts`.

use std::fs::File;
use std::io::Read as _;
use std::path::Path;
use std::time::SystemTime;

use meowoo_model::{SystemHostsSnapshot, parse_system_hosts};

/// Production macOS/POSIX system hosts path.
pub const SYSTEM_HOSTS_PATH: &str = "/etc/hosts";

/// Upper bound on bytes read from a hosts file (16 MiB handles 50k+ SwitchHosts lines safely
/// without unbounded memory growth).
const MAX_SYSTEM_HOSTS_FILE_BYTES: u64 = 16 * 1024 * 1024;

/// Cheap metadata fingerprint for detecting `/etc/hosts` edits without re-reading file contents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SystemHostsFingerprint {
    pub modified: Option<SystemTime>,
    pub len: u64,
}

#[must_use]
pub fn system_hosts_fingerprint(path: &Path) -> Option<SystemHostsFingerprint> {
    let meta = std::fs::metadata(path).ok()?;
    Some(SystemHostsFingerprint {
        modified: meta.modified().ok(),
        len: meta.len(),
    })
}

/// Reads and parses a hosts file from `path`, returning an empty snapshot if missing or unreadable.
#[must_use]
pub fn read_system_hosts_from_path(path: &Path) -> SystemHostsSnapshot {
    let Ok(file) = File::open(path) else {
        return SystemHostsSnapshot::default();
    };
    let mut buf = Vec::new();
    let mut limited = file.take(MAX_SYSTEM_HOSTS_FILE_BYTES);
    if limited.read_to_end(&mut buf).is_err() {
        return SystemHostsSnapshot::default();
    }
    let content = String::from_utf8_lossy(&buf);
    parse_system_hosts(&content)
}

/// Loads both the metadata fingerprint and parsed [`SystemHostsSnapshot`] from `path`.
#[must_use]
pub fn load_system_hosts_with_fingerprint(
    path: &Path,
) -> (SystemHostsSnapshot, Option<SystemHostsFingerprint>) {
    let fp = system_hosts_fingerprint(path);
    let snapshot = if fp.is_some() {
        read_system_hosts_from_path(path)
    } else {
        SystemHostsSnapshot::default()
    };
    (snapshot, fp)
}

#[must_use]
pub fn read_system_hosts() -> SystemHostsSnapshot {
    read_system_hosts_from_path(Path::new(SYSTEM_HOSTS_PATH))
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used)]

    use super::*;

    #[test]
    fn loads_hosts_and_detects_fingerprint_changes_on_temp_file() {
        let dir = tempfile::tempdir().unwrap();
        let hosts_path = dir.path().join("hosts");

        assert_eq!(system_hosts_fingerprint(&hosts_path), None);
        assert!(read_system_hosts_from_path(&hosts_path).is_empty());

        std::fs::write(&hosts_path, "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n").unwrap();
        let (snap1, fp1) = load_system_hosts_with_fingerprint(&hosts_path);
        assert!(fp1.is_some());
        assert_eq!(snap1.routing_domains, vec!["api.dev.test"]);

        std::fs::write(
            &hosts_path,
            "127.0.0.1 localhost\n127.0.0.1 api.dev.test\n10.0.0.9 db.dev.test\n",
        )
        .unwrap();
        let (snap2, fp2) = load_system_hosts_with_fingerprint(&hosts_path);
        assert_ne!(fp1, fp2);
        assert_eq!(snap2.routing_domains, vec!["api.dev.test", "db.dev.test"]);
    }
}
