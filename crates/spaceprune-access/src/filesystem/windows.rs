//! Handle-bound Windows removal. Ancestors deny delete sharing until child work terminates.

use super::{FileIdentity, Removal};
use crate::{IoFailureKind, OperationContext, error::failure};
use spaceprune_contracts::messages;
use std::{
    fs::File,
    io,
    mem::size_of,
    os::windows::io::AsRawHandle,
    path::{Component, Path},
};
use windows_sys::Win32::Storage::FileSystem::*;

mod handles;
use handles::{lock_ancestors, open_relative};

fn boundary() -> io::Error {
    failure(
        IoFailureKind::BoundaryViolation,
        messages::text("native.reparse_boundary"),
    )
}
fn changed() -> io::Error {
    failure(
        IoFailureKind::TargetChanged,
        messages::text("native.selected_changed"),
    )
}

fn identity(file: &File) -> io::Result<FileIdentity> {
    let mut value = FILE_ID_INFO::default();
    // SAFETY: The writable buffer matches the requested FileIdInfo layout and exact size.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            (&mut value as *mut FILE_ID_INFO).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: The buffer matches FileBasicInfo and remains valid for this synchronous query.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut basic as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(FileIdentity {
        device: value.VolumeSerialNumber,
        inode: u64::from_le_bytes(
            value.FileId.Identifier[..8]
                .try_into()
                .expect("file ID width"),
        ),
        high: u64::from_le_bytes(
            value.FileId.Identifier[8..]
                .try_into()
                .expect("file ID width"),
        ),
        birth: u64::try_from(basic.CreationTime).ok(),
    })
}

fn attributes(file: &File) -> io::Result<u32> {
    let mut value = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: The buffer matches FileAttributeTagInfo and remains valid for the synchronous call.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&mut value as *mut FILE_ATTRIBUTE_TAG_INFO).cast(),
            size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(value.FileAttributes)
}

fn byte_size(file: &File) -> io::Result<u64> {
    let mut value = FILE_STANDARD_INFO::default();
    // SAFETY: The buffer matches FileStandardInfo and the handle is owned by File.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileStandardInfo,
            (&mut value as *mut FILE_STANDARD_INFO).cast(),
            size_of::<FILE_STANDARD_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    u64::try_from(value.EndOfFile).map_err(io::Error::other)
}

fn delete(file: &File, attributes: u32) -> io::Result<()> {
    let value = FILE_DISPOSITION_INFO { DeleteFile: true };
    // SAFETY: This operation marks this exact opened object for deletion; it never re-resolves a
    // pathname. The handle remains owned here and closes before completion is reported.
    if unsafe {
        SetFileInformationByHandle(
            file.as_raw_handle(),
            FileDispositionInfo,
            (&value as *const FILE_DISPOSITION_INFO).cast(),
            size_of::<FILE_DISPOSITION_INFO>() as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        let regular_readonly = attributes
            & (FILE_ATTRIBUTE_READONLY
                | FILE_ATTRIBUTE_DIRECTORY
                | FILE_ATTRIBUTE_REPARSE_POINT
                | FILE_ATTRIBUTE_SYSTEM)
            == FILE_ATTRIBUTE_READONLY;
        if error.raw_os_error() == Some(5) && regular_readonly {
            // Use the already authorized DELETE handle. Do not change attributes (including
            // other hard links), ACLs, delete sharing or the identity bound to this handle.
            let disposition = FILE_DISPOSITION_INFO_EX {
                Flags: FILE_DISPOSITION_FLAG_DELETE
                    | FILE_DISPOSITION_FLAG_IGNORE_READONLY_ATTRIBUTE,
            };
            // SAFETY: The structure matches the information class and the handle remains live.
            if unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileDispositionInfoEx,
                    (&disposition as *const FILE_DISPOSITION_INFO_EX).cast(),
                    size_of::<FILE_DISPOSITION_INFO_EX>() as u32,
                )
            } != 0
            {
                return Ok(());
            }
            let extended = io::Error::last_os_error();
            // On an older filesystem the original access failure is more useful than invalid class.
            if !matches!(extended.raw_os_error(), Some(1 | 50 | 87)) {
                return Err(extended);
            }
        }
        return Err(error);
    }
    Ok(())
}

pub(super) fn identify(path: &Path) -> io::Result<FileIdentity> {
    if path.file_name().is_none() {
        let ancestors = lock_ancestors(path)?;
        return identity(ancestors.last().ok_or_else(boundary)?);
    }
    let parent = path.parent().ok_or_else(boundary)?;
    let ancestors = lock_ancestors(parent)?;
    identity(&open_relative(
        ancestors.last().ok_or_else(boundary)?,
        path.file_name().ok_or_else(boundary)?,
        false,
    )?)
}

pub(super) fn remove(
    root: &Path,
    root_identity: &FileIdentity,
    relative: &Path,
    expected: &FileIdentity,
    excluded: &dyn Fn(&Path) -> bool,
    context: &OperationContext,
    result: &mut Removal,
) -> io::Result<()> {
    context.check()?;
    if !root.is_absolute()
        || relative.as_os_str().is_empty()
        || relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return Err(boundary());
    }
    let root_handles = match lock_ancestors(root) {
        Ok(handles) => handles,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result.already_absent = true;
            return Ok(());
        }
        Err(error) => return Err(error),
    };
    if identity(root_handles.last().expect("locked root"))? != *root_identity {
        return Err(changed());
    }
    let mut nested = Vec::new();
    for component in relative.parent().unwrap_or(Path::new("")).components() {
        context.check()?;
        let parent = nested
            .last()
            .unwrap_or_else(|| root_handles.last().expect("locked root"));
        let file = open_relative(parent, component.as_os_str(), false)?;
        if attributes(&file)? & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || identity(&file)?.device != root_identity.device
        {
            return Err(boundary());
        }
        nested.push(file);
    }
    if excluded(relative) {
        return Err(boundary());
    }
    let parent = nested
        .last()
        .unwrap_or_else(|| root_handles.last().expect("locked root"));
    let selected = match open_relative(parent, relative.file_name().ok_or_else(boundary)?, true) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            result.already_absent = true;
            return Ok(());
        }
        Err(error) => return Err(crate::error::with_file_usage(error, &root.join(relative))),
    };
    if identity(&selected)? != *expected {
        return Err(changed());
    }
    remove_entry(
        root,
        selected,
        relative,
        root_identity.device,
        excluded,
        context,
        result,
    )
}

fn remove_entry(
    root: &Path,
    file: File,
    relative: &Path,
    device: u64,
    excluded: &dyn Fn(&Path) -> bool,
    context: &OperationContext,
    result: &mut Removal,
) -> io::Result<()> {
    context.check()?;
    if excluded(relative) {
        return Ok(());
    }
    if identity(&file)?.device != device {
        return Err(boundary());
    }
    let flags = attributes(&file)?;
    let directory = flags & FILE_ATTRIBUTE_DIRECTORY != 0;
    let link = flags & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    if directory && !link {
        let directory = handles::open_listing(&file)?;
        let mut restart = true;
        while let Some(names) = handles::read_directory(&directory, restart)? {
            restart = false;
            for name in names {
                context.check()?;
                let child_relative = relative.join(&name);
                if excluded(&child_relative) {
                    continue;
                }
                let child = match open_relative(&file, &name, true) {
                    Ok(file) => file,
                    Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                    Err(error) => {
                        return Err(crate::error::with_file_usage(
                            error,
                            &root.join(&child_relative),
                        ));
                    }
                };
                remove_entry(
                    root,
                    child,
                    &child_relative,
                    device,
                    excluded,
                    context,
                    result,
                )?;
            }
        }
    }
    let bytes = if directory || link {
        0
    } else {
        byte_size(&file)?
    };
    context.check()?;
    match delete(&file, flags) {
        Ok(()) => {
            drop(file);
            result.removed_entries += 1;
            result.reclaimed_estimate = result.reclaimed_estimate.saturating_add(bytes);
            Ok(())
        }
        Err(error) if directory && error.kind() == io::ErrorKind::DirectoryNotEmpty => Ok(()),
        Err(error) => Err(crate::error::with_file_usage(error, &root.join(relative))),
    }
}

fn filetime_to_unix_secs(ticks: i64) -> Option<u64> {
    const WINDOWS_TO_UNIX_EPOCH_TICKS: i64 = 116_444_736_000_000_000;
    u64::try_from(ticks.checked_sub(WINDOWS_TO_UNIX_EPOCH_TICKS)? / 10_000_000).ok()
}

fn modified_unix(file: &File) -> io::Result<Option<u64>> {
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: The buffer matches FileBasicInfo and remains valid for this synchronous query.
    if unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileBasicInfo,
            (&mut basic as *mut FILE_BASIC_INFO).cast(),
            size_of::<FILE_BASIC_INFO>() as u32,
        )
    } == 0
    {
        return Err(io::Error::last_os_error());
    }
    Ok(filetime_to_unix_secs(basic.LastWriteTime))
}

fn stat_handle(file: &File) -> io::Result<super::NoFollowEntryStat> {
    let id = identity(file)?;
    let flags = attributes(file)?;
    let reparse = flags & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    let is_dir = !reparse && (flags & FILE_ATTRIBUTE_DIRECTORY != 0);
    let is_file = !reparse && (flags & FILE_ATTRIBUTE_DIRECTORY == 0);
    let logical_bytes = if is_dir { 0 } else { byte_size(file)? };
    let modified = modified_unix(file)?;
    Ok(super::NoFollowEntryStat {
        identity: id,
        is_dir,
        is_file,
        logical_bytes,
        modified_unix: modified,
    })
}

pub(super) struct NoFollowDir(File);

impl NoFollowDir {
    fn from_opened(opened: handles::OpenedRoot) -> io::Result<super::NoFollowRoot> {
        Ok(match opened {
            handles::OpenedRoot::Directory(file) => {
                let id = identity(&file)?;
                super::NoFollowRoot::Directory(super::NoFollowDirectory { inner: Self(file) }, id)
            }
            handles::OpenedRoot::NonDirectory {
                parent,
                name,
                handle,
            } => {
                let stat = stat_handle(&handle)?;
                super::NoFollowRoot::NonDirectory {
                    parent: super::NoFollowDirectory {
                        inner: Self(parent),
                    },
                    name,
                    stat,
                }
            }
        })
    }

    pub(super) fn open(path: &Path, list_root: bool) -> io::Result<super::NoFollowRoot> {
        Self::from_opened(handles::open_path_directory_no_follow(path, list_root)?)
    }

    pub(super) fn open_strict(path: &Path, list_root: bool) -> io::Result<super::NoFollowRoot> {
        Self::from_opened(handles::open_path_strict_no_follow(path, list_root)?)
    }

    pub(super) fn identity(&self) -> io::Result<FileIdentity> {
        identity(&self.0)
    }

    pub(super) fn modified_unix(&self) -> io::Result<Option<u64>> {
        modified_unix(&self.0)
    }

    pub(super) fn stat_child(
        &self,
        name: &std::ffi::OsStr,
    ) -> io::Result<super::NoFollowEntryStat> {
        let child = handles::open_child_stat(&self.0, name)?;
        stat_handle(&child)
    }

    pub(super) fn open_child(&self, name: &std::ffi::OsStr) -> io::Result<Option<Self>> {
        handles::open_child_directory_no_follow(&self.0, name).map(|dir| dir.map(Self))
    }

    pub(super) fn open_child_traverse(&self, name: &std::ffi::OsStr) -> io::Result<Option<Self>> {
        handles::open_child_directory_search_only(&self.0, name).map(|dir| dir.map(Self))
    }

    pub(super) fn for_each_entry(
        &self,
        mut visit: impl FnMut(&std::ffi::OsStr) -> io::Result<std::ops::ControlFlow<()>>,
    ) -> io::Result<()> {
        let listing = handles::open_listing(&self.0)?;
        let mut restart = true;
        while let Some(batch) = handles::read_directory(&listing, restart)? {
            restart = false;
            for name in batch {
                if visit(&name)?.is_break() {
                    return Ok(());
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests;
