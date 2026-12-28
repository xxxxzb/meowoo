//! Application-owned files opened without following links.

use std::fs::{File, Permissions};
use std::io;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::Path;

use rustix::fs::{Mode, OFlags, open};

pub(crate) fn open_lock(path: &Path) -> io::Result<File> {
    open_private(path, OFlags::RDWR)
}

pub fn append_log(path: &Path) -> io::Result<File> {
    open_private(path, OFlags::WRONLY | OFlags::APPEND)
}

pub fn create_log(path: &Path) -> io::Result<File> {
    open_private(path, OFlags::WRONLY | OFlags::EXCL)
}

fn open_private(path: &Path, access: OFlags) -> io::Result<File> {
    let file = open_no_follow(path, access | OFlags::CREATE)?;
    enforce_private_mode(&file)?;
    Ok(file)
}

fn open_no_follow(path: &Path, access: OFlags) -> io::Result<File> {
    let flags = access | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    Ok(File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?))
}

pub fn metadata_if_present(path: &Path) -> io::Result<Option<std::fs::Metadata>> {
    meowoo_core_manager::paths::if_present(std::fs::symlink_metadata(path))
}

pub fn open_read_only(path: &Path) -> io::Result<File> {
    let file = open_no_follow(path, OFlags::RDONLY)?;
    let meta = file.metadata()?;
    validate_owner(&meta)?;
    if meta.mode() & 0o077 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected a private file",
        ));
    }
    Ok(file)
}

fn validate_owner(meta: &std::fs::Metadata) -> io::Result<()> {
    if !meta.is_file() || meta.nlink() != 1 || meta.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "expected an owned, singly linked regular file",
        ));
    }
    Ok(())
}

pub fn enforce_private_mode(file: &File) -> io::Result<()> {
    validate_owner(&file.metadata()?)?;
    file.set_permissions(Permissions::from_mode(0o600))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reading_a_private_file_never_follows_links_or_changes_modes() -> io::Result<()> {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("private");
        let alias = dir.path().join("alias");
        symlink(&path, &alias)?;
        assert!(metadata_if_present(&alias)?.unwrap().is_symlink());
        assert!(append_log(&alias).is_err());
        assert!(metadata_if_present(&path)?.is_none());
        let file = create_log(&path)?;
        assert!(open_read_only(&alias).is_err());
        assert!(open_read_only(&path).is_ok());
        std::fs::hard_link(&path, dir.path().join("link"))?;
        file.set_permissions(Permissions::from_mode(0o644))?;
        assert_eq!(
            append_log(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            open_read_only(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(file.metadata()?.mode() & 0o777, 0o644);
        std::fs::remove_file(dir.path().join("link"))?;
        assert_eq!(
            open_read_only(&path).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(file.metadata()?.mode() & 0o777, 0o644);
        Ok(())
    }

    #[test]
    fn metadata_distinguishes_absence_from_an_invalid_parent() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let parent = dir.path().join("logs");
        let path = parent.join("active");
        assert!(metadata_if_present(&path)?.is_none());
        std::fs::write(&parent, b"keep")?;
        let error = metadata_if_present(&path).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotADirectory);
        assert_eq!(std::fs::read(parent)?, b"keep");
        Ok(())
    }
}
