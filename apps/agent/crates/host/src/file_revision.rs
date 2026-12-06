//! Temporary shared prune helpers. Replace with the module from process.destroy.

use rustix::fs::{openat, statat, AtFlags, Mode, OFlags, Stat};
use rustix::io::Errno;

pub(crate) fn stat(
    directory: &impl std::os::fd::AsFd,
    name: impl rustix::path::Arg,
) -> Result<Option<Stat>, Errno> {
    match statat(directory, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(entry) => Ok(Some(entry)),
        Err(Errno::NOENT) => Ok(None),
        Err(error) => Err(error),
    }
}

pub(crate) fn open_directory(
    directory: &impl std::os::fd::AsFd,
    name: &std::ffi::OsStr,
) -> Result<std::os::fd::OwnedFd, Errno> {
    openat(
        directory,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
}

pub(crate) fn identity(stat: &Stat) -> (u64, u64, i64, i128) {
    (
        stat.st_dev,
        stat.st_ino,
        stat.st_ctime,
        i128::from(stat.st_ctime_nsec),
    )
}
