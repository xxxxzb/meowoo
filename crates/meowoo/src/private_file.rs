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
    let flags = access
        | OFlags::CREATE
        | OFlags::CLOEXEC
        | OFlags::NOFOLLOW
        | OFlags::NONBLOCK
        | OFlags::NOCTTY;
    let file = File::from(open(path, flags, Mode::RUSR | Mode::WUSR)?);
    enforce_private_mode(&file)?;
    Ok(file)
}

pub fn open_read_only(path: &Path) -> io::Result<File> {
    let flags =
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK | OFlags::NOCTTY;
    let file = File::from(open(path, flags, Mode::empty())?);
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
