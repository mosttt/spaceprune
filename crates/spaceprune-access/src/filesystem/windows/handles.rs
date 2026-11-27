//! Open and enumerate relative to held Windows directories; display paths never drive recursion.

use super::{attributes, boundary};
use std::{
    ffi::{OsStr, OsString},
    fs::File,
    io,
    mem::{offset_of, size_of},
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::{AsRawHandle, FromRawHandle},
    },
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};
use windows_sys::{
    Wdk::{
        Foundation::OBJECT_ATTRIBUTES,
        Storage::FileSystem::{
            FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT, FILE_OPEN_REPARSE_POINT,
            FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
        },
    },
    Win32::{
        Foundation::{
            ERROR_NO_MORE_FILES, INVALID_HANDLE_VALUE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError,
            UNICODE_STRING,
        },
        Storage::FileSystem::*,
        System::IO::IO_STATUS_BLOCK,
    },
};

fn valid_name(name: &OsStr) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.encode_wide().any(|unit| {
            unit == 0 || unit == b':' as u16 || unit == b'/' as u16 || unit == b'\\' as u16
        })
}

pub(super) fn open_relative(parent: &File, name: &OsStr, delete: bool) -> io::Result<File> {
    if !valid_name(name) {
        return Err(boundary());
    }
    open_child(
        parent,
        name,
        FILE_READ_ATTRIBUTES | if delete { DELETE } else { 0 },
    )
}

pub(super) fn open_listing(directory: &File) -> io::Result<File> {
    // The original handle excludes delete sharing, so this read handle cannot loosen that lock.
    // It must itself share deletion because the original selected directory holds DELETE access.
    // ReOpenFile cannot reopen a directory on supported Windows versions. An empty NT
    // relative name opens the object named by RootDirectory itself; "." is not normalized.
    open_child_shared(
        directory,
        OsStr::new(""),
        FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

fn open_child(parent: &File, name: &OsStr, access: u32) -> io::Result<File> {
    open_child_shared(parent, name, access, FILE_SHARE_READ | FILE_SHARE_WRITE)
}

pub(super) enum OpenedRoot {
    Directory(File),
    NonDirectory {
        parent: File,
        name: OsString,
        handle: File,
    },
}

fn reject_embedded_nul(path: &Path) -> io::Result<()> {
    if path.as_os_str().encode_wide().any(|unit| unit == 0) {
        return Err(boundary());
    }
    Ok(())
}

fn extended_wide_null(path: &Path) -> io::Result<Vec<u16>> {
    reject_embedded_nul(path)?;
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Ok(path.as_os_str().encode_wide().chain(Some(0)).collect());
    };
    let head: Option<OsString> = match prefix.kind() {
        Prefix::Verbatim(_) | Prefix::DeviceNS(_) => None,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            if components.next() != Some(Component::RootDir) {
                None
            } else {
                Some(OsString::from(format!(r"\\?\{}:\", letter as char)))
            }
        }
        Prefix::UNC(server, share) | Prefix::VerbatimUNC(server, share) => {
            if components.next() != Some(Component::RootDir) {
                None
            } else {
                let mut value = OsString::from(r"\\?\UNC\");
                value.push(server);
                value.push(r"\");
                value.push(share);
                value.push(r"\");
                Some(value)
            }
        }
    };
    let Some(mut extended) = head else {
        return Ok(path.as_os_str().encode_wide().chain(Some(0)).collect());
    };
    let mut first = true;
    for component in components {
        let Component::Normal(name) = component else {
            return Ok(path.as_os_str().encode_wide().chain(Some(0)).collect());
        };
        if !first {
            extended.push(r"\");
        }
        extended.push(name);
        first = false;
    }
    Ok(extended.encode_wide().chain(Some(0)).collect())
}

fn path_requires_directory(path: &Path) -> bool {
    if path.file_name().is_none() {
        return false;
    }
    let units: Vec<u16> = path.as_os_str().encode_wide().collect();
    let is_sep = |unit: u16| unit == b'\\' as u16 || unit == b'/' as u16;
    units.last().copied().is_some_and(is_sep)
        || (units.len() >= 2
            && units[units.len() - 1] == b'.' as u16
            && is_sep(units[units.len() - 2]))
}

pub(super) fn open_path_directory_no_follow(
    path: &Path,
    list_root: bool,
) -> io::Result<OpenedRoot> {
    let require_directory = path_requires_directory(path);
    let wide = extended_wide_null(path)?;
    // SAFETY: NUL-checked and NUL-terminated path buffer stays valid; FILE_FLAG_OPEN_REPARSE_POINT
    // prevents following a reparse point at the leaf, and FILE_READ_ATTRIBUTES never requires execute.
    let probe = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if probe == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let probe = unsafe { File::from_raw_handle(probe) };
    let flags = attributes(&probe)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        if require_directory {
            return Err(io::Error::from_raw_os_error(267));
        }
        let parent_path = path.parent().ok_or_else(boundary)?;
        let name = path.file_name().ok_or_else(boundary)?.to_owned();
        if !valid_name(&name) {
            return Err(boundary());
        }
        let parent_wide = if parent_path.as_os_str().is_empty() {
            extended_wide_null(Path::new("."))?
        } else {
            extended_wide_null(parent_path)?
        };
        // SAFETY: Parent path comes from NUL-checked `path`; opened without following a leaf reparse point.
        let parent = unsafe {
            CreateFileW(
                parent_wide.as_ptr(),
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
                ptr::null_mut(),
            )
        };
        if parent == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        let parent = unsafe { File::from_raw_handle(parent) };
        let child = open_child_stat(&parent, &name)?;
        return Ok(OpenedRoot::NonDirectory {
            parent,
            name,
            handle: child,
        });
    }
    drop(probe);
    let access = if list_root {
        FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | FILE_TRAVERSE
    } else {
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE
    };
    // SAFETY: Reopen as a pinned directory handle without FILE_SHARE_DELETE and without
    // following reparse points, then re-verify attributes on the held handle.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let dir = unsafe { File::from_raw_handle(handle) };
    let flags = attributes(&dir)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(boundary());
    }
    Ok(OpenedRoot::Directory(dir))
}

pub(super) fn open_path_strict_no_follow(path: &Path, list_root: bool) -> io::Result<OpenedRoot> {
    reject_embedded_nul(path)?;
    let require_directory = path_requires_directory(path);
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(boundary());
    };
    if !matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    ) || components.next() != Some(Component::RootDir)
    {
        return Err(boundary());
    }
    let mut anchor = PathBuf::from(prefix.as_os_str());
    anchor.push(Path::new(r"\"));
    let names = components
        .map(|component| match component {
            Component::Normal(name) if valid_name(name) => Ok(name.to_owned()),
            _ => Err(boundary()),
        })
        .collect::<io::Result<Vec<_>>>()?;
    let anchor_wide: Vec<u16> = anchor.as_os_str().encode_wide().chain(Some(0)).collect();
    let anchor_access = if names.is_empty() && list_root {
        FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | FILE_TRAVERSE
    } else {
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE
    };
    // SAFETY: Anchor is a validated volume root; all subsequent components open relative to handles.
    let raw = unsafe {
        CreateFileW(
            anchor_wide.as_ptr(),
            anchor_access,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if raw == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut current = unsafe { File::from_raw_handle(raw) };
    let flags = attributes(&current)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(boundary());
    }
    let Some((last, parents)) = names.split_last() else {
        return Ok(OpenedRoot::Directory(current));
    };
    for part in parents {
        let next = open_child_with_options(
            &current,
            part,
            FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            windows_sys::Wdk::Storage::FileSystem::FILE_DIRECTORY_FILE,
        )?;
        let flags = attributes(&next)?;
        if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(boundary());
        }
        current = next;
    }
    let probe = open_child_stat(&current, last)?;
    let flags = attributes(&probe)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        if require_directory {
            return Err(io::Error::from_raw_os_error(267));
        }
        return Ok(OpenedRoot::NonDirectory {
            parent: current,
            name: last.clone(),
            handle: probe,
        });
    }
    drop(probe);
    let leaf_dir = if list_root {
        open_child_directory_no_follow(&current, last)?
    } else {
        open_child_directory_search_only(&current, last)?
    };
    match leaf_dir {
        Some(dir) => Ok(OpenedRoot::Directory(dir)),
        None => {
            if require_directory {
                return Err(io::Error::from_raw_os_error(267));
            }
            let handle = open_child_stat(&current, last)?;
            Ok(OpenedRoot::NonDirectory {
                parent: current,
                name: last.clone(),
                handle,
            })
        }
    }
}

pub(super) fn open_child_directory_search_only(
    parent: &File,
    name: &OsStr,
) -> io::Result<Option<File>> {
    if !valid_name(name) {
        return Err(boundary());
    }
    let probe = open_child_stat(parent, name)?;
    let flags = attributes(&probe)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(None);
    }
    drop(probe);
    let dir = match open_child_with_options(
        parent,
        name,
        FILE_READ_ATTRIBUTES | FILE_TRAVERSE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        windows_sys::Wdk::Storage::FileSystem::FILE_DIRECTORY_FILE,
    ) {
        Ok(dir) => dir,
        Err(error) if error.raw_os_error() == Some(267) => return Ok(None),
        Err(error) => return Err(error),
    };
    let flags = attributes(&dir)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(None);
    }
    Ok(Some(dir))
}

pub(super) fn open_child_stat(parent: &File, name: &OsStr) -> io::Result<File> {
    if !valid_name(name) {
        return Err(boundary());
    }
    open_child_shared(
        parent,
        name,
        FILE_READ_ATTRIBUTES,
        FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
    )
}

pub(super) fn open_child_directory_no_follow(
    parent: &File,
    name: &OsStr,
) -> io::Result<Option<File>> {
    if !valid_name(name) {
        return Err(boundary());
    }
    let probe = open_child_stat(parent, name)?;
    let flags = attributes(&probe)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(None);
    }
    drop(probe);
    let dir = match open_child_with_options(
        parent,
        name,
        FILE_READ_ATTRIBUTES | FILE_LIST_DIRECTORY | FILE_TRAVERSE,
        FILE_SHARE_READ | FILE_SHARE_WRITE,
        windows_sys::Wdk::Storage::FileSystem::FILE_DIRECTORY_FILE,
    ) {
        Ok(dir) => dir,
        // Concurrent replacement with a non-directory maps STATUS_NOT_A_DIRECTORY -> ERROR_DIRECTORY.
        Err(error) if error.raw_os_error() == Some(267) => return Ok(None),
        Err(error) => return Err(error),
    };
    let flags = attributes(&dir)?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Ok(None);
    }
    Ok(Some(dir))
}

fn open_child_shared(parent: &File, name: &OsStr, access: u32, sharing: u32) -> io::Result<File> {
    open_child_with_options(parent, name, access, sharing, 0)
}

fn open_child_with_options(
    parent: &File,
    name: &OsStr,
    access: u32,
    sharing: u32,
    extra_options: u32,
) -> io::Result<File> {
    let mut name = name.encode_wide().collect::<Vec<_>>();
    let length =
        u16::try_from(name.len().checked_mul(2).ok_or_else(boundary)?).map_err(|_| boundary())?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let object = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: parent.as_raw_handle(),
        ObjectName: &raw const object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut handle = INVALID_HANDLE_VALUE;
    // SAFETY: The directory handle and single-component UTF-16 buffer remain valid. File owns
    // every successful handle; no pathname prefix is resolved again while opening a child.
    let result = unsafe {
        NtCreateFile(
            &raw mut handle,
            access | SYNCHRONIZE,
            &raw const object,
            &raw mut status,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            sharing,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT
                | extra_options,
            ptr::null(),
            0,
        )
    };
    if result < 0 {
        // SAFETY: Converting an NTSTATUS preserves structured Win32 errors for the caller.
        return Err(io::Error::from_raw_os_error(
            unsafe { RtlNtStatusToDosError(result) } as i32,
        ));
    }
    Ok(unsafe { File::from_raw_handle(handle) })
}

pub(super) fn lock_ancestors(path: &Path) -> io::Result<Vec<File>> {
    let mut components = path.components();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return Err(boundary());
    };
    if !matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    ) || components.next() != Some(Component::RootDir)
    {
        return Err(boundary());
    }
    let mut anchor = PathBuf::from(prefix.as_os_str());
    anchor.push(Path::new(r"\"));
    let name: Vec<u16> = anchor.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: Only the local/UNC volume anchor is opened by path, then all traversal uses handles.
    let handle = unsafe {
        CreateFileW(
            name.as_ptr(),
            FILE_READ_ATTRIBUTES,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT | FILE_FLAG_BACKUP_SEMANTICS,
            ptr::null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    let mut held = vec![unsafe { File::from_raw_handle(handle) }];
    let flags = attributes(&held[0])?;
    if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
        return Err(boundary());
    }
    for component in components {
        let Component::Normal(name) = component else {
            return Err(boundary());
        };
        let file = open_relative(held.last().expect("volume anchor"), name, false)?;
        let flags = attributes(&file)?;
        if flags & FILE_ATTRIBUTE_REPARSE_POINT != 0 || flags & FILE_ATTRIBUTE_DIRECTORY == 0 {
            return Err(boundary());
        }
        held.push(file);
    }
    Ok(held)
}

pub(super) fn read_directory(directory: &File, restart: bool) -> io::Result<Option<Vec<OsString>>> {
    const CAPACITY: usize = 64 * 1024;
    let mut buffer = vec![0_u64; CAPACITY / size_of::<u64>()];
    // SAFETY: The writable, aligned buffer has the declared size and the directory is held.
    if unsafe {
        GetFileInformationByHandleEx(
            directory.as_raw_handle(),
            if restart {
                FileIdBothDirectoryRestartInfo
            } else {
                FileIdBothDirectoryInfo
            },
            buffer.as_mut_ptr().cast(),
            CAPACITY as u32,
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        return if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
            Ok(None)
        } else {
            Err(error)
        };
    }
    let mut offset = 0_usize;
    let mut names = Vec::new();
    let bytes = buffer.as_ptr().cast::<u8>();
    let name_offset = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    loop {
        if offset + size_of::<FILE_ID_BOTH_DIR_INFO>() > CAPACITY {
            return Err(boundary());
        }
        // SAFETY: The header range is validated; unaligned reads tolerate native record alignment.
        let entry = unsafe {
            bytes
                .add(offset)
                .cast::<FILE_ID_BOTH_DIR_INFO>()
                .read_unaligned()
        };
        let start = offset + name_offset;
        let end = start
            .checked_add(entry.FileNameLength as usize)
            .ok_or_else(boundary)?;
        let next = if entry.NextEntryOffset == 0 {
            CAPACITY
        } else {
            offset
                .checked_add(entry.NextEntryOffset as usize)
                .ok_or_else(boundary)?
        };
        if entry.FileNameLength == 0
            || !entry.FileNameLength.is_multiple_of(2)
            || !start.is_multiple_of(2)
            || end > next
            || next > CAPACITY
            || next <= offset
        {
            return Err(boundary());
        }
        // SAFETY: Both the UTF-16 alignment and the complete filename byte range are checked.
        let name = OsString::from_wide(unsafe {
            std::slice::from_raw_parts(
                bytes.add(start).cast::<u16>(),
                entry.FileNameLength as usize / 2,
            )
        });
        if name != "." && name != ".." {
            if !valid_name(&name) {
                return Err(boundary());
            }
            names.push(name);
        }
        if entry.NextEntryOffset == 0 {
            break;
        }
        offset = next;
    }
    Ok(Some(names))
}
