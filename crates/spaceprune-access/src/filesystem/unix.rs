//! Descriptor-relative traversal and atomic capture before checking the selected identity.

use spaceprune_contracts::messages;
#[cfg(target_os = "linux")]
mod ancestry;
#[cfg(target_os = "macos")]
#[path = "unix/ancestry_macos.rs"]
mod ancestry;
#[cfg(any(target_os = "macos", test))]
mod ancestry_generation;
mod capture;
mod origins;

use super::{FileIdentity, Removal};
use crate::{IoFailureKind, OperationContext, error::failure};
use rustix::fs::{
    AtFlags, CWD, Dir, FileType, Mode, OFlags, Stat, fstat, mkdirat, openat, statat, unlinkat,
};
use std::{
    ffi::OsStr,
    io,
    os::{fd::OwnedFd, unix::ffi::OsStrExt},
    path::{Component, Path},
};

fn changed() -> io::Error {
    failure(
        IoFailureKind::TargetChanged,
        messages::text("native.selected_changed"),
    )
}
fn boundary() -> io::Error {
    failure(
        IoFailureKind::BoundaryViolation,
        messages::text("native.cleanup_boundary"),
    )
}
// Native dev_t/ino_t widths differ across Unix targets.
#[allow(clippy::unnecessary_cast)]
fn matches(identity: &FileIdentity, metadata: &Stat) -> bool {
    identity.device == metadata.st_dev as u64 && identity.inode == metadata.st_ino as u64
}

fn matches_birth(
    parent: &OwnedFd,
    name: &OsStr,
    expected: &FileIdentity,
    empty: bool,
) -> io::Result<bool> {
    let Some(expected) = expected.birth else {
        return Ok(true);
    };
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let flags = if empty {
            AtFlags::EMPTY_PATH
        } else {
            AtFlags::SYMLINK_NOFOLLOW
        };
        let metadata = rustix::fs::statx(parent, name, flags, rustix::fs::StatxFlags::BTIME)?;
        if metadata.stx_mask & rustix::fs::StatxFlags::BTIME.bits() == 0 {
            return Ok(false);
        }
        let observed = u64::try_from(metadata.stx_btime.tv_sec)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1_000_000_000))
            .and_then(|nanoseconds| nanoseconds.checked_add(metadata.stx_btime.tv_nsec.into()));
        Ok(observed == Some(expected))
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let metadata = if empty {
            fstat(parent)?
        } else {
            statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?
        };
        let observed = u64::try_from(metadata.st_birthtime)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1_000_000_000))
            .and_then(|nanoseconds| nanoseconds.checked_add(metadata.st_birthtime_nsec as u64));
        Ok(observed == Some(expected))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        let _ = (parent, name, expected, empty);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            messages::text("native.creation_identity"),
        ))
    }
}

fn directory(parent: &OwnedFd, name: &OsStr) -> io::Result<OwnedFd> {
    openat(
        parent,
        name,
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
    )
    .map_err(|error| match error {
        rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP => crate::error::failure_with_cause(
            IoFailureKind::BoundaryViolation,
            messages::text("native.directory_boundary_changed"),
            &error.into(),
        ),
        error => error.into(),
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn validate_ancestry(
    chain: &[OwnedFd],
    names: &[&OsStr],
    context: &OperationContext,
) -> io::Result<()> {
    for (pair, name) in chain.windows(2).zip(names) {
        context.check()?;
        let current = directory(&pair[0], name).map_err(|_| changed())?;
        let expected = fstat(&pair[1])?;
        let observed = fstat(&current)?;
        if expected.st_dev != observed.st_dev
            || expected.st_ino != observed.st_ino
            || !same_mount(&current, &pair[1])?
        {
            return Err(changed());
        }
    }
    Ok(())
}

fn open_root(path: &Path) -> io::Result<OwnedFd> {
    if !path.is_absolute() {
        return Err(boundary());
    }
    let mut fd = openat(
        CWD,
        "/",
        OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
    )?;
    for part in path.components() {
        match part {
            Component::RootDir => {}
            Component::Normal(name) => fd = directory(&fd, name)?,
            _ => return Err(boundary()),
        }
    }
    Ok(fd)
}

// NOREPLACE prevents rollback from overwriting a concurrently created name. Supported native
// kernels provide this operation; an unsupported filesystem fails instead of using stat+rename.
fn move_exclusive(from: &OwnedFd, name: &OsStr, to: &OwnedFd, target: &OsStr) -> io::Result<()> {
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    ))]
    {
        rustix::fs::renameat_with(from, name, to, target, rustix::fs::RenameFlags::NOREPLACE)
            .map_err(Into::into)
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        let _ = (from, name, to, target);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            messages::text("native.exclusive_rename"),
        ))
    }
}

pub(super) fn remove(
    root: &Path,
    root_identity: &FileIdentity,
    relative: &Path,
    identity: &FileIdentity,
    excluded: &dyn Fn(&Path) -> bool,
    context: &OperationContext,
    result: &mut Removal,
) -> io::Result<()> {
    context.check()?;
    let parent = match open_root(root) {
        Ok(fd) => fd,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result.already_absent = true;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if !matches(root_identity, &fstat(&parent)?)
        || !matches_birth(&parent, OsStr::new(""), root_identity, true)?
    {
        return Err(changed());
    }
    let parts = relative
        .components()
        .map(|part| match part {
            Component::Normal(name) => Ok(name),
            _ => Err(boundary()),
        })
        .collect::<io::Result<Vec<_>>>()?;
    let (name, ancestors) = parts.split_last().ok_or_else(boundary)?;
    let mut chain = vec![parent];
    for part in ancestors {
        let parent = chain.last().expect("verified root");
        let child = match directory(parent, part) {
            Ok(fd) => fd,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                result.already_absent = true;
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        if !same_mount(&child, parent)? {
            return Err(boundary());
        }
        chain.push(child);
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let guard = ancestry::Guard::watch(&chain, ancestors, context)?;
    let parent = chain.last().expect("verified root");
    if excluded(relative) {
        return Err(boundary());
    }
    let removed = capture::entry(
        parent,
        name,
        identity,
        &root.join(relative),
        context,
        |staging, captured_name| {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            if let Some(guard) = &guard {
                guard.after_capture(context)?;
            }
            remove_captured(
                staging,
                captured_name,
                relative,
                &root.join(relative),
                excluded,
                context,
                result,
            )
        },
    )?;
    if removed.is_none() {
        result.already_absent = true;
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub(super) fn with_directory<T>(
    path: &Path,
    parent_identity: &FileIdentity,
    identity: &FileIdentity,
    context: &OperationContext,
    action: impl FnOnce(&Path, &Path) -> T,
) -> io::Result<Option<T>> {
    capture_directory(
        path,
        parent_identity,
        identity,
        context,
        |staging, captured_name| {
            use std::os::fd::AsRawFd;
            verify_domain_tree(&staging.fd, captured_name, context, false)?;
            let cwd = std::path::PathBuf::from(format!("/proc/self/fd/{}", staging.fd.as_raw_fd()));
            let selected = Path::new("/proc/self/cwd").join(captured_name);
            Ok(action(&cwd, &selected))
        },
    )
}

#[cfg(target_os = "linux")]
pub(super) fn remove_go_directory(
    path: &Path,
    parent_identity: &FileIdentity,
    identity: &FileIdentity,
    context: &OperationContext,
    result: &mut Removal,
) -> io::Result<()> {
    let removed = capture_directory(path, parent_identity, identity, context, |staging, name| {
        // This is only a permission/artifact preflight. Dynamic per-entry capture below,
        // not this walk, establishes membership at the deletion boundary.
        verify_domain_tree(&staging.fd, name, context, true)?;
        remove_captured(
            staging,
            name,
            Path::new(""),
            path,
            &|relative| super::is_execution_artifact(relative),
            context,
            result,
        )?;
        match statat(&staging.fd, name, AtFlags::SYMLINK_NOFOLLOW) {
            Err(rustix::io::Errno::NOENT) => Ok(()),
            Ok(_) => Err(io::Error::other(messages::text("linux.go_cache_remains"))),
            Err(error) => Err(error.into()),
        }
    })?;
    result.already_absent = removed.is_none();
    Ok(())
}

#[cfg(target_os = "linux")]
fn capture_directory<T>(
    path: &Path,
    parent_identity: &FileIdentity,
    identity: &FileIdentity,
    context: &OperationContext,
    action: impl FnOnce(&capture::Staging, &OsStr) -> io::Result<T>,
) -> io::Result<Option<T>> {
    context.check()?;
    let parent_path = path.parent().ok_or_else(boundary)?;
    let name = path.file_name().ok_or_else(boundary)?;
    let parent = match open_root(parent_path) {
        Ok(parent) => parent,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !matches(parent_identity, &fstat(&parent)?)
        || !matches_birth(&parent, OsStr::new(""), parent_identity, true)?
    {
        return Err(changed());
    }
    let observed = match statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(observed) => observed,
        Err(rustix::io::Errno::NOENT) => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    if FileType::from_raw_mode(observed.st_mode) != FileType::Directory {
        return Err(changed());
    }
    capture::entry(&parent, name, identity, path, context, action)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn mount_id(fd: &OwnedFd) -> io::Result<u64> {
    use std::os::fd::AsRawFd;
    if let Ok(stat) = rustix::fs::statx(fd, "", AtFlags::EMPTY_PATH, rustix::fs::StatxFlags::MNT_ID)
        && stat.stx_mask & rustix::fs::StatxFlags::MNT_ID.bits() != 0
    {
        return Ok(stat.stx_mnt_id);
    }
    fs_mount_id(&std::fs::read_to_string(format!(
        "/proc/self/fdinfo/{}",
        fd.as_raw_fd()
    ))?)
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn fs_mount_id(info: &str) -> io::Result<u64> {
    info.lines()
        .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                messages::text("native.mount_identity"),
            )
        })
}

fn same_mount(left: &OwnedFd, right: &OwnedFd) -> io::Result<bool> {
    if fstat(left)?.st_dev != fstat(right)?.st_dev {
        return Ok(false);
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        Ok(mount_id(left)? == mount_id(right)?)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
        Ok(true)
    }
}

#[cfg(target_os = "linux")]
fn verify_domain_tree(
    parent: &OwnedFd,
    name: &OsStr,
    context: &OperationContext,
    require_writable: bool,
) -> io::Result<()> {
    context.check()?;
    let fd = directory(parent, name)?;
    if mount_id(&fd)? != mount_id(parent)? {
        return Err(boundary());
    }
    let metadata = fstat(&fd)?;
    // Go can restore write permissions on its own read-only module directories. A different
    // owner requires actual write/search access; check before starting a potentially partial clean.
    if require_writable
        || (!rustix::process::geteuid().is_root()
            && metadata.st_uid != rustix::process::geteuid().as_raw())
    {
        rustix::fs::accessat(
            &fd,
            ".",
            rustix::fs::Access::WRITE_OK | rustix::fs::Access::EXEC_OK,
            AtFlags::EACCESS,
        )?;
    }
    let mut entries = Dir::read_from(&fd)?;
    while let Some(entry) = entries.read() {
        context.check()?;
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let child = OsStr::from_bytes(bytes);
        if super::is_execution_artifact(Path::new(child)) {
            return Err(boundary());
        }
        let metadata = statat(&fd, child, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(metadata.st_mode) == FileType::Directory {
            verify_domain_tree(&fd, child, context, require_writable)?;
        }
    }
    Ok(())
}

fn remove_captured(
    staging: &capture::Staging,
    name: &OsStr,
    relative: &Path,
    source: &Path,
    excluded: &dyn Fn(&Path) -> bool,
    context: &OperationContext,
    result: &mut Removal,
) -> io::Result<()> {
    context.check()?;
    let parent = &staging.fd;
    let metadata = match statat(parent, name, AtFlags::SYMLINK_NOFOLLOW) {
        Ok(stat) => stat,
        Err(rustix::io::Errno::NOENT) => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    if metadata.st_dev != fstat(parent)?.st_dev {
        return Err(boundary());
    }
    let kind = FileType::from_raw_mode(metadata.st_mode);
    context.check()?;
    if kind != FileType::Directory {
        unlinkat(parent, name, AtFlags::empty())?;
        result.removed_entries += 1;
        if kind == FileType::RegularFile {
            result.reclaimed_estimate = result
                .reclaimed_estimate
                .saturating_add(metadata.st_size.max(0) as u64);
        }
        return Ok(());
    }
    let fd = directory(parent, name)?;
    let opened = fstat(&fd)?;
    if opened.st_dev != metadata.st_dev || opened.st_ino != metadata.st_ino {
        return Err(changed());
    }
    if !same_mount(&fd, parent)? {
        return Err(boundary());
    }
    // Restoring a retained directory can change its readdir offset. Do not process that name
    // again, while still allowing later runtime descendants to enter this traversal.
    let mut retained_names = std::collections::HashSet::new();
    let mut entries = Dir::read_from(&fd)?;
    while let Some(entry) = entries.read() {
        context.check()?;
        let entry = entry?;
        let bytes = entry.file_name().to_bytes();
        if matches!(bytes, b"." | b"..") {
            continue;
        }
        let child = OsStr::from_bytes(bytes);
        let child_relative = relative.join(child);
        if retained_names.contains(child) || excluded(&child_relative) {
            continue;
        }
        context.check()?;
        // Removing an empty runtime descendant is already atomic. It only needs write access
        // to this captured parent, unlike moving a read-only directory across parents.
        if unlinkat(&fd, child, AtFlags::REMOVEDIR).is_ok() {
            result.removed_entries += 1;
            continue;
        }
        let child_source = source.join(child);
        if staging.descendant(&fd, child, &child_source, context, |captured_name| {
            remove_captured(
                staging,
                captured_name,
                &child_relative,
                &child_source,
                excluded,
                context,
                result,
            )
        })? {
            retained_names.insert(child.to_owned());
        }
    }
    let current = statat(parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
    if current.st_dev != opened.st_dev || current.st_ino != opened.st_ino {
        return Err(changed());
    }
    context.check()?;
    match unlinkat(parent, name, AtFlags::REMOVEDIR) {
        Ok(()) => {
            result.removed_entries += 1;
            Ok(())
        }
        Err(rustix::io::Errno::NOTEMPTY) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn birth_time(parent: &OwnedFd, name: &OsStr, empty: bool) -> Option<u64> {
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        let flags = if empty {
            AtFlags::EMPTY_PATH
        } else {
            AtFlags::SYMLINK_NOFOLLOW
        };
        let metadata =
            rustix::fs::statx(parent, name, flags, rustix::fs::StatxFlags::BTIME).ok()?;
        if metadata.stx_mask & rustix::fs::StatxFlags::BTIME.bits() == 0 {
            return None;
        }
        u64::try_from(metadata.stx_btime.tv_sec)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1_000_000_000))
            .and_then(|nanoseconds| nanoseconds.checked_add(metadata.stx_btime.tv_nsec.into()))
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    {
        let metadata = if empty {
            fstat(parent).ok()?
        } else {
            statat(parent, name, AtFlags::SYMLINK_NOFOLLOW).ok()?
        };
        u64::try_from(metadata.st_birthtime)
            .ok()
            .and_then(|seconds| seconds.checked_mul(1_000_000_000))
            .and_then(|nanoseconds| nanoseconds.checked_add(metadata.st_birthtime_nsec as u64))
    }
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios"
    )))]
    {
        let _ = (parent, name, empty);
        None
    }
}

#[allow(clippy::unnecessary_cast)]
fn stat_to_entry(stat: &Stat, birth: Option<u64>) -> super::NoFollowEntryStat {
    let kind = FileType::from_raw_mode(stat.st_mode);
    let is_dir = kind == FileType::Directory;
    let is_file = kind == FileType::RegularFile;
    let logical_bytes = if is_dir {
        0
    } else {
        u64::try_from(stat.st_size).unwrap_or(0)
    };
    super::NoFollowEntryStat {
        identity: FileIdentity {
            device: stat.st_dev as u64,
            inode: stat.st_ino as u64,
            high: 0,
            birth,
        },
        is_dir,
        is_file,
        logical_bytes,
        modified_unix: u64::try_from(stat.st_mtime).ok(),
    }
}

fn open_search_dir(
    base: impl rustix::fd::AsFd,
    path: impl AsRef<OsStr>,
    nofollow: bool,
) -> rustix::io::Result<OwnedFd> {
    let path = path.as_ref();
    let extra = if nofollow {
        OFlags::NOFOLLOW
    } else {
        OFlags::empty()
    };
    #[cfg(target_os = "linux")]
    {
        openat(
            base.as_fd(),
            path,
            OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC | extra,
            Mode::empty(),
        )
    }
    #[cfg(target_os = "macos")]
    {
        let search_flags = OFlags::from_bits_retain(libc::O_SEARCH as u32)
            | OFlags::DIRECTORY
            | OFlags::CLOEXEC
            | extra;
        match openat(base.as_fd(), path, search_flags, Mode::empty()) {
            Ok(fd) => Ok(fd),
            Err(
                rustix::io::Errno::INVAL | rustix::io::Errno::NOTSUP | rustix::io::Errno::OPNOTSUPP,
            ) => openat(
                base.as_fd(),
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | extra,
                Mode::empty(),
            ),
            Err(error) => Err(error),
        }
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        openat(
            base.as_fd(),
            path,
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC | extra,
            Mode::empty(),
        )
    }
}

fn path_requires_directory(path: &Path) -> bool {
    let bytes = path.as_os_str().as_bytes();
    bytes.ends_with(b"/") || bytes.ends_with(b"/.")
}

pub(super) struct NoFollowDir(OwnedFd);

impl NoFollowDir {
    fn open_leaf(
        parent: OwnedFd,
        name: &OsStr,
        list_root: bool,
        require_directory: bool,
    ) -> io::Result<super::NoFollowRoot> {
        let meta = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let birth = birth_time(&parent, name, false);
        let entry = stat_to_entry(&meta, birth);
        if !entry.is_dir {
            if require_directory {
                let errno = if FileType::from_raw_mode(meta.st_mode) == FileType::Symlink {
                    rustix::io::Errno::LOOP
                } else {
                    rustix::io::Errno::NOTDIR
                };
                return Err(errno.into());
            }
            return Ok(super::NoFollowRoot::NonDirectory {
                parent: super::NoFollowDirectory {
                    inner: Self(parent),
                },
                name: name.to_owned(),
                stat: entry,
            });
        }
        let opened = if list_root {
            openat(
                &parent,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
        } else {
            open_search_dir(&parent, name, true)
        };
        match opened {
            Ok(fd) => {
                let dir = Self(fd);
                let id = dir.identity()?;
                Ok(super::NoFollowRoot::Directory(
                    super::NoFollowDirectory { inner: dir },
                    id,
                ))
            }
            Err(error @ (rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR)) => {
                if require_directory {
                    return Err(error.into());
                }
                let meta = statat(&parent, name, AtFlags::SYMLINK_NOFOLLOW)?;
                let birth = birth_time(&parent, name, false);
                Ok(super::NoFollowRoot::NonDirectory {
                    parent: super::NoFollowDirectory {
                        inner: Self(parent),
                    },
                    name: name.to_owned(),
                    stat: stat_to_entry(&meta, birth),
                })
            }
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn open(path: &Path, list_root: bool) -> io::Result<super::NoFollowRoot> {
        let require_directory = path_requires_directory(path);
        if let Some(name) = path.file_name() {
            let parent_path = path.parent().unwrap_or_else(|| Path::new(""));
            let parent = if parent_path.as_os_str().is_empty() {
                open_search_dir(CWD, ".", false)?
            } else {
                open_search_dir(CWD, parent_path, false)?
            };
            return Self::open_leaf(parent, name, list_root, require_directory);
        }
        let fd = if list_root {
            openat(
                CWD,
                path,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )?
        } else {
            open_search_dir(CWD, path, true)?
        };
        let dir = Self(fd);
        let id = dir.identity()?;
        Ok(super::NoFollowRoot::Directory(
            super::NoFollowDirectory { inner: dir },
            id,
        ))
    }

    pub(super) fn open_strict(path: &Path, list_root: bool) -> io::Result<super::NoFollowRoot> {
        if !path.is_absolute() {
            return Err(boundary());
        }
        let require_directory = path_requires_directory(path);
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => names.push(name),
                _ => return Err(boundary()),
            }
        }
        let mut current = open_search_dir(CWD, "/", false)?;
        let Some((last, parents)) = names.split_last() else {
            let root_fd = if list_root {
                openat(
                    CWD,
                    "/",
                    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
                    Mode::empty(),
                )?
            } else {
                current
            };
            let dir = Self(root_fd);
            let id = dir.identity()?;
            return Ok(super::NoFollowRoot::Directory(
                super::NoFollowDirectory { inner: dir },
                id,
            ));
        };
        for &part in parents {
            current = open_search_dir(&current, part, true).map_err(|error| match error {
                rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP => {
                    crate::error::failure_with_cause(
                        IoFailureKind::BoundaryViolation,
                        messages::text("native.directory_boundary_changed"),
                        &error.into(),
                    )
                }
                error => error.into(),
            })?;
        }
        Self::open_leaf(current, last, list_root, require_directory)
    }

    pub(super) fn pin_strict_unix(
        path: &Path,
        allow_missing: bool,
    ) -> io::Result<Option<(super::PinnedUnixRoot, FileIdentity)>> {
        if !path.is_absolute() {
            return Err(boundary());
        }
        let require_directory = path_requires_directory(path);
        let mut names = Vec::new();
        for component in path.components() {
            match component {
                Component::RootDir => {}
                Component::Normal(name) => names.push(name),
                _ => return Err(boundary()),
            }
        }
        let mut current = open_search_dir(CWD, "/", false)?;
        let Some((last, parents)) = names.split_last() else {
            let dir = Self(current);
            let id = dir.identity()?;
            return Ok(Some((super::PinnedUnixRoot { _fd: dir.0 }, id)));
        };
        for &part in parents {
            match open_search_dir(&current, part, true) {
                Ok(next) => current = next,
                Err(rustix::io::Errno::NOENT) if allow_missing => return Ok(None),
                Err(rustix::io::Errno::NOTDIR | rustix::io::Errno::LOOP) => {
                    return Err(boundary());
                }
                Err(error) => return Err(error.into()),
            }
        }
        match Self::open_leaf(current, last, false, require_directory) {
            Ok(root) => {
                let (id, fd) = match root {
                    super::NoFollowRoot::Directory(dir, id) => (id, dir.inner.0),
                    super::NoFollowRoot::NonDirectory { parent, name, stat } => {
                        if !stat.is_file {
                            return Err(boundary());
                        }
                        #[cfg(target_os = "linux")]
                        let leaf_flags = OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                        #[cfg(target_os = "macos")]
                        let leaf_flags = OFlags::from_bits_retain(libc::O_EVTONLY as u32)
                            | OFlags::NOFOLLOW
                            | OFlags::CLOEXEC;
                        #[cfg(not(any(target_os = "linux", target_os = "macos")))]
                        let leaf_flags = OFlags::RDONLY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
                        let leaf_fd = openat(&parent.inner.0, name, leaf_flags, Mode::empty())?;
                        let leaf_meta = fstat(&leaf_fd)?;
                        if !matches(&stat.identity, &leaf_meta)
                            || FileType::from_raw_mode(leaf_meta.st_mode) != FileType::RegularFile
                        {
                            return Err(changed());
                        }
                        (stat.identity, leaf_fd)
                    }
                };
                Ok(Some((super::PinnedUnixRoot { _fd: fd }, id)))
            }
            Err(error) if allow_missing && error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    pub(super) fn identity(&self) -> io::Result<FileIdentity> {
        let meta = fstat(&self.0)?;
        let birth = birth_time(&self.0, OsStr::new(""), true);
        Ok(stat_to_entry(&meta, birth).identity)
    }

    pub(super) fn modified_unix(&self) -> io::Result<Option<u64>> {
        let meta = fstat(&self.0)?;
        Ok(u64::try_from(meta.st_mtime).ok())
    }

    pub(super) fn stat_child(&self, name: &OsStr) -> io::Result<super::NoFollowEntryStat> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.as_bytes().iter().any(|&b| b == 0 || b == b'/')
        {
            return Err(boundary());
        }
        let meta = statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        let birth = birth_time(&self.0, name, false);
        Ok(stat_to_entry(&meta, birth))
    }

    pub(super) fn open_child(&self, name: &OsStr) -> io::Result<Option<Self>> {
        self.open_child_mode(name, true)
    }

    pub(super) fn open_child_traverse(&self, name: &OsStr) -> io::Result<Option<Self>> {
        self.open_child_mode(name, false)
    }

    fn open_child_mode(&self, name: &OsStr, list: bool) -> io::Result<Option<Self>> {
        if name.is_empty()
            || name == "."
            || name == ".."
            || name.as_bytes().iter().any(|&b| b == 0 || b == b'/')
        {
            return Err(boundary());
        }
        let meta = statat(&self.0, name, AtFlags::SYMLINK_NOFOLLOW)?;
        if FileType::from_raw_mode(meta.st_mode) != FileType::Directory {
            return Ok(None);
        }
        let opened = if list {
            openat(
                &self.0,
                name,
                OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                Mode::empty(),
            )
        } else {
            open_search_dir(&self.0, name, true)
        };
        match opened {
            Ok(fd) => Ok(Some(Self(fd))),
            Err(rustix::io::Errno::LOOP | rustix::io::Errno::NOTDIR) => Ok(None),
            Err(error) => Err(error.into()),
        }
    }

    pub(super) fn for_each_entry(
        &self,
        mut visit: impl FnMut(&OsStr) -> io::Result<std::ops::ControlFlow<()>>,
    ) -> io::Result<()> {
        let listing = openat(
            &self.0,
            ".",
            OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
            Mode::empty(),
        )?;
        let mut dir = Dir::new(listing)?;
        while let Some(entry) = dir.read() {
            let entry = entry?;
            let bytes = entry.file_name().to_bytes();
            if bytes == b"." || bytes == b".." {
                continue;
            }
            if visit(OsStr::from_bytes(bytes))?.is_break() {
                break;
            }
        }
        Ok(())
    }
}
