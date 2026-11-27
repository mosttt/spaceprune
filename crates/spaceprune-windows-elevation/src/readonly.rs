use std::{
    collections::VecDeque,
    ffi::{OsStr, OsString},
    mem::{offset_of, size_of},
    os::windows::ffi::{OsStrExt as _, OsStringExt as _},
    path::{Component, Path, PathBuf, Prefix},
    ptr,
};

use windows_sys::Wdk::{
    Foundation::OBJECT_ATTRIBUTES,
    Storage::FileSystem::{
        FILE_DIRECTORY_FILE, FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_FOR_BACKUP_INTENT,
        FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT, NtCreateFile,
    },
};
use windows_sys::Win32::{
    Foundation::{
        CloseHandle, ERROR_NO_MORE_FILES, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
        OBJ_CASE_INSENSITIVE, UNICODE_STRING,
    },
    Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_ATTRIBUTE_TAG_INFO, FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS,
        FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_BOTH_DIR_INFO, FILE_ID_INFO, FILE_LIST_DIRECTORY,
        FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FILE_STANDARD_INFO, FILE_TRAVERSE, FILE_TYPE_DISK, FileAttributeTagInfo, FileBasicInfo,
        FileIdBothDirectoryInfo, FileIdBothDirectoryRestartInfo, FileIdInfo, FileStandardInfo,
        GetFileInformationByHandleEx, GetFileType, OPEN_EXISTING, ReadFile, SYNCHRONIZE,
    },
    System::IO::IO_STATUS_BLOCK,
};

use crate::{BoundedReadonlyFile, ReadonlyFileError, ReadonlyFileIdentity, ReadonlyMetadata};

const DIRECTORY_BUFFER_BYTES: usize = 64 * 1024;

pub(super) fn measure(
    roots: &[PathBuf],
    max_entries: u64,
    max_depth: usize,
    should_stop: impl FnMut() -> bool,
) -> ReadonlyMetadata {
    measure_verified(roots, &[], max_entries, max_depth, should_stop)
}

pub(super) fn measure_verified(
    roots: &[PathBuf],
    expected_identities: &[Option<PinnedRootIdentity>],
    max_entries: u64,
    max_depth: usize,
    mut should_stop: impl FnMut() -> bool,
) -> ReadonlyMetadata {
    let mut aggregate = ReadonlyMetadata::default();
    let mut queue = VecDeque::new();
    for (index, root) in roots.iter().enumerate() {
        if should_stop() {
            return aggregate;
        }
        if is_execution_artifact(root) {
            aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
            continue;
        }
        let require_directory = path_requires_directory(root);
        let Some((anchor, components)) = split_absolute_path(root) else {
            aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
            continue;
        };
        let (handle, info) =
            match open_anchor(&anchor).and_then(|anchor| open_components(anchor, &components)) {
                Ok(opened) => opened,
                Err(()) => {
                    aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                    continue;
                }
            };
        if require_directory && !matches!(info, EntryInfo::Directory) {
            aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
            continue;
        }
        if let Some(Some(expected)) = expected_identities.get(index)
            && handle_root_identity(&handle).ok().as_ref() != Some(expected)
        {
            aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
            continue;
        }
        match info {
            EntryInfo::File(size) => {
                aggregate.accessible_roots = aggregate.accessible_roots.saturating_add(1);
                aggregate.inspected_entries = aggregate.inspected_entries.saturating_add(1);
                aggregate.logical_bytes = aggregate.logical_bytes.saturating_add(size);
            }
            EntryInfo::Directory => {
                aggregate.accessible_roots = aggregate.accessible_roots.saturating_add(1);
                queue.push_back((handle, 0_usize));
            }
        }
    }

    while let Some((directory, depth)) = queue.pop_front() {
        let mut restart = true;
        loop {
            if should_stop() {
                return aggregate;
            }
            let children = match read_directory_batch(&directory, restart) {
                Ok(Some(children)) => children,
                Ok(None) => break,
                Err(()) => {
                    aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                    break;
                }
            };
            restart = false;
            for child in children {
                if should_stop() {
                    return aggregate;
                }
                if aggregate.inspected_entries >= max_entries {
                    aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                    return aggregate;
                }
                if is_execution_artifact(Path::new(&child.name))
                    || child.attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
                {
                    aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                    continue;
                }
                if child.attributes & FILE_ATTRIBUTE_DIRECTORY == 0 {
                    let Ok(size) = u64::try_from(child.end_of_file) else {
                        aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                        continue;
                    };
                    aggregate.inspected_entries = aggregate.inspected_entries.saturating_add(1);
                    aggregate.logical_bytes = aggregate.logical_bytes.saturating_add(size);
                    continue;
                }
                if depth >= max_depth {
                    aggregate.inspected_entries = aggregate.inspected_entries.saturating_add(1);
                    aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                    continue;
                }
                let handle = match open_relative_with_data(
                    &directory,
                    &child.name,
                    EntryKind::Directory,
                    true,
                ) {
                    Ok((handle, EntryInfo::Directory)) => handle,
                    Ok((_, EntryInfo::File(_))) | Err(()) => {
                        aggregate.skipped_entries = aggregate.skipped_entries.saturating_add(1);
                        continue;
                    }
                };
                aggregate.inspected_entries = aggregate.inspected_entries.saturating_add(1);
                queue.push_back((handle, depth + 1));
            }
        }
    }
    aggregate
}

// Keep aggregate inspection aligned with the reserved execution-artifact boundary.
fn is_execution_artifact(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        name.starts_with(".spaceprune-execute-")
            || name == ".spaceprune-executions"
            || name.starts_with("spaceprune-readonly-")
            || name.starts_with("spaceprune-cleanup-")
    })
}

pub(super) fn identify_file(
    root: &Path,
    file: &Path,
) -> Result<ReadonlyFileIdentity, ReadonlyFileError> {
    let handle = open_file_beneath_root(root, file, false)?;
    file_identity(&handle).map_err(|()| ReadonlyFileError::Ineligible)
}

pub(super) fn read_bounded_file(
    root: &Path,
    file: &Path,
    expected: &ReadonlyFileIdentity,
    max_bytes: usize,
) -> Result<BoundedReadonlyFile, ReadonlyFileError> {
    let handle = open_file_beneath_root(root, file, true)?;
    let before = file_identity(&handle).map_err(|()| ReadonlyFileError::Ineligible)?;
    if &before != expected {
        return Err(ReadonlyFileError::Changed);
    }
    let length = usize::try_from(before.logical_bytes).map_err(|_| ReadonlyFileError::TooLarge)?;
    if length > max_bytes {
        return Err(ReadonlyFileError::TooLarge);
    }
    let mut bytes = vec![0_u8; length];
    let mut offset = 0_usize;
    while offset < bytes.len() {
        let remaining = u32::try_from(bytes.len() - offset).unwrap_or(u32::MAX);
        let mut read = 0_u32;
        // SAFETY: 文件句柄同步打开且保持有效；缓冲区剩余范围可写，读取长度不超过该范围。
        if unsafe {
            ReadFile(
                handle.0,
                bytes[offset..].as_mut_ptr(),
                remaining,
                &raw mut read,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(ReadonlyFileError::Unavailable);
        }
        if read == 0 {
            return Err(ReadonlyFileError::Changed);
        }
        offset = offset
            .checked_add(usize::try_from(read).map_err(|_| ReadonlyFileError::Unavailable)?)
            .ok_or(ReadonlyFileError::Unavailable)?;
    }
    let after = file_identity(&handle).map_err(|()| ReadonlyFileError::Ineligible)?;
    if after != before {
        return Err(ReadonlyFileError::Changed);
    }
    Ok(BoundedReadonlyFile {
        identity: after,
        bytes,
    })
}

fn open_file_beneath_root(
    root: &Path,
    file: &Path,
    read_data: bool,
) -> Result<OwnedHandle, ReadonlyFileError> {
    let (anchor, root_components) =
        split_absolute_path_allow_root(root).ok_or(ReadonlyFileError::Ineligible)?;
    let relative = file
        .strip_prefix(root)
        .map_err(|_| ReadonlyFileError::Ineligible)?;
    let relative = relative
        .components()
        .map(|component| match component {
            Component::Normal(name) if valid_relative_name(name) => Ok(name.to_owned()),
            _ => Err(ReadonlyFileError::Ineligible),
        })
        .collect::<Result<Vec<_>, _>>()?;
    if relative.is_empty() {
        return Err(ReadonlyFileError::Ineligible);
    }
    let mut parent = open_anchor(&anchor).map_err(|()| ReadonlyFileError::Ineligible)?;
    for component in root_components {
        parent = open_relative(&parent, &component, EntryKind::Directory)
            .map_err(|()| ReadonlyFileError::Ineligible)?;
    }
    let root_volume = handle_volume_serial(&parent).map_err(|()| ReadonlyFileError::Ineligible)?;
    for component in &relative[..relative.len() - 1] {
        parent = open_relative(&parent, component, EntryKind::Directory)
            .map_err(|()| ReadonlyFileError::Ineligible)?;
        if handle_volume_serial(&parent).map_err(|()| ReadonlyFileError::Ineligible)? != root_volume
        {
            return Err(ReadonlyFileError::Ineligible);
        }
    }
    let (leaf, _) = open_relative_with_data(
        &parent,
        &relative[relative.len() - 1],
        EntryKind::File,
        read_data,
    )
    .map_err(|()| ReadonlyFileError::Ineligible)?;
    if handle_volume_serial(&leaf).map_err(|()| ReadonlyFileError::Ineligible)? != root_volume {
        return Err(ReadonlyFileError::Ineligible);
    }
    Ok(leaf)
}

fn split_absolute_path_allow_root(path: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    if !matches!(
        prefix.kind(),
        Prefix::Disk(_) | Prefix::VerbatimDisk(_) | Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _)
    ) || components.next() != Some(Component::RootDir)
    {
        return None;
    }
    let mut anchor = PathBuf::from(prefix.as_os_str());
    anchor.push(Path::new(r"\"));
    let names = components
        .map(|component| match component {
            Component::Normal(name) if valid_relative_name(name) => Some(name.to_owned()),
            _ => None,
        })
        .collect::<Option<Vec<_>>>()?;
    Some((anchor, names))
}

fn split_absolute_path(path: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    let mut components = path.components();
    let Component::Prefix(prefix) = components.next()? else {
        return None;
    };
    if !matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_))
        || components.next() != Some(Component::RootDir)
    {
        return None;
    }
    let mut anchor = PathBuf::from(prefix.as_os_str());
    anchor.push(Path::new(r"\"));
    let mut names = Vec::new();
    for component in components {
        let Component::Normal(name) = component else {
            return None;
        };
        if !valid_relative_name(name) {
            return None;
        }
        names.push(name.to_owned());
    }
    (!names.is_empty()).then_some((anchor, names))
}

fn open_anchor(path: &Path) -> Result<OwnedHandle, ()> {
    let path = wide_null(path.as_os_str());
    // SAFETY: 路径缓冲区以 NUL 结尾且在调用期间有效；返回句柄立即交给 `OwnedHandle`。
    let handle = unsafe {
        CreateFileW(
            path.as_ptr(),
            FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT,
            ptr::null_mut(),
        )
    };
    let handle = OwnedHandle::new(handle)?;
    matches!(entry_info(&handle), Ok(EntryInfo::Directory))
        .then_some(handle)
        .ok_or(())
}

fn open_components(
    mut parent: OwnedHandle,
    components: &[OsString],
) -> Result<(OwnedHandle, EntryInfo), ()> {
    let mut info = EntryInfo::Directory;
    for (index, component) in components.iter().enumerate() {
        if index + 1 == components.len() {
            (parent, info) = open_child(&parent, component)?;
        } else {
            parent = open_relative(&parent, component, EntryKind::Directory)?;
        }
    }
    Ok((parent, info))
}

const STATUS_ACCESS_DENIED: i32 = 0xC000_0022_u32 as i32;
const STATUS_OBJECT_NAME_NOT_FOUND: i32 = 0xC000_0034_u32 as i32;
const STATUS_SHARING_VIOLATION: i32 = 0xC000_0043_u32 as i32;

/// Stable Windows volume and object identity captured from a pinned root handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PinnedRootIdentity {
    /// Volume serial number (`FILE_ID_INFO::VolumeSerialNumber`).
    pub device: u64,
    /// Lower 64 bits of `FILE_ID_INFO::FileId`.
    pub inode: u64,
    /// Upper 64 bits of `FILE_ID_INFO::FileId`.
    pub high: u64,
    /// Non-negative Windows `FILE_BASIC_INFO::CreationTime`, when representable.
    pub birth: Option<u64>,
}

/// Held local directory/file handles from drive root to a validated metadata root,
/// preventing ancestor directory rename/reparse replacement for the lifetime of the guard.
pub struct PinnedMetadataRoot {
    _handles: Vec<OwnedHandle>,
    exists: bool,
    identity: Option<PinnedRootIdentity>,
}

impl PinnedMetadataRoot {
    /// Whether the complete requested path existed and is pinned through its leaf.
    #[must_use]
    pub fn exists(&self) -> bool {
        self.exists
    }

    /// Stable volume/file identity of the pinned leaf when `exists()` is true.
    #[must_use]
    pub fn identity(&self) -> Option<PinnedRootIdentity> {
        self.identity
    }
}

pub(super) fn valid_metadata_root(path: &Path) -> bool {
    pin_metadata_root(path, false).is_some()
}

pub(super) fn valid_metadata_root_allow_missing(path: &Path) -> bool {
    pin_metadata_root(path, true).is_some()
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

pub(super) fn pin_metadata_root(path: &Path, allow_missing: bool) -> Option<PinnedMetadataRoot> {
    if !matches!(path.components().next(), Some(Component::Prefix(prefix)) if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    {
        return None;
    }
    let require_directory = path_requires_directory(path);
    let (anchor, components) = split_absolute_path_allow_root(path)?;
    let root = open_anchor(&anchor).ok()?;
    let mut handles = Vec::with_capacity(components.len() + 1);
    handles.push(root);
    let mut leaf_shared_delete_fallback = false;
    let total = components.len();
    for (index, component) in components.into_iter().enumerate() {
        let is_last = index + 1 == total;
        let parent = handles.last()?;
        match open_relative_step(parent, &component, is_last) {
            StepOpen::Opened(next, EntryInfo::Directory, false) => handles.push(next),
            StepOpen::Opened(next, EntryInfo::File(_), used_fallback)
                if is_last && !require_directory =>
            {
                leaf_shared_delete_fallback = used_fallback;
                handles.push(next);
            }
            StepOpen::Opened(_, _, _) => return None,
            StepOpen::NotFound if allow_missing => {
                return Some(PinnedMetadataRoot {
                    _handles: handles,
                    exists: false,
                    identity: None,
                });
            }
            StepOpen::NotFound | StepOpen::Rejected => return None,
        }
    }
    let identity = handle_root_identity(handles.last()?).ok();
    if leaf_shared_delete_fallback && identity.is_none() {
        return None;
    }
    Some(PinnedMetadataRoot {
        _handles: handles,
        exists: true,
        identity,
    })
}

enum StepOpen {
    Opened(OwnedHandle, EntryInfo, bool),
    NotFound,
    Rejected,
}

fn open_relative_step(parent: &OwnedHandle, name: &OsStr, is_last: bool) -> StepOpen {
    if !valid_relative_name(name) {
        return StepOpen::Rejected;
    }
    let mut wide = name.encode_wide().collect::<Vec<_>>();
    let Ok(byte_length) = wide.len().checked_mul(size_of::<u16>()).ok_or(()) else {
        return StepOpen::Rejected;
    };
    let Ok(length) = u16::try_from(byte_length) else {
        return StepOpen::Rejected;
    };
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: wide.as_mut_ptr(),
    };
    let Ok(attr_len) = u32::try_from(size_of::<OBJECT_ATTRIBUTES>()) else {
        return StepOpen::Rejected;
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: attr_len,
        RootDirectory: parent.0,
        ObjectName: &raw const object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let base_options =
        FILE_OPEN_REPARSE_POINT | FILE_OPEN_FOR_BACKUP_INTENT | FILE_SYNCHRONOUS_IO_NONALERT;
    if !is_last {
        let mut status = IO_STATUS_BLOCK::default();
        let mut handle = INVALID_HANDLE_VALUE;
        // Intermediate components must be directories and only need FILE_TRAVERSE (never
        // FILE_LIST_DIRECTORY). Omitting FILE_SHARE_DELETE delete-pins every validated ancestor.
        // SAFETY: Parent handle stays valid; object_name is a single validated UTF-16 component;
        // FILE_OPEN_REPARSE_POINT prevents traversing any intermediate reparse point or redirection.
        let result = unsafe {
            NtCreateFile(
                &raw mut handle,
                FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE,
                &raw const attributes,
                &raw mut status,
                ptr::null(),
                FILE_ATTRIBUTE_NORMAL,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                FILE_OPEN,
                base_options | FILE_DIRECTORY_FILE,
                ptr::null(),
                0,
            )
        };
        if result == STATUS_OBJECT_NAME_NOT_FOUND {
            return StepOpen::NotFound;
        }
        if result < 0 {
            return StepOpen::Rejected;
        }
        let Ok(handle) = OwnedHandle::new(handle) else {
            return StepOpen::Rejected;
        };
        return match entry_info(&handle) {
            Ok(info @ EntryInfo::Directory) => StepOpen::Opened(handle, info, false),
            _ => StepOpen::Rejected,
        };
    }

    // For the final component, first probe attributes without requesting FILE_EXECUTE or
    // FILE_LIST_DIRECTORY so neither traverse-only directories nor non-executable files fail ACL
    // checks before we know the object type.
    let mut status = IO_STATUS_BLOCK::default();
    let mut probe_raw = INVALID_HANDLE_VALUE;
    // SAFETY: Same validated single-component OBJECT_ATTRIBUTES with attribute-only access.
    let probe_result = unsafe {
        NtCreateFile(
            &raw mut probe_raw,
            FILE_READ_ATTRIBUTES | SYNCHRONIZE,
            &raw const attributes,
            &raw mut status,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            base_options,
            ptr::null(),
            0,
        )
    };
    if probe_result == STATUS_OBJECT_NAME_NOT_FOUND {
        return StepOpen::NotFound;
    }
    if probe_result < 0 {
        return StepOpen::Rejected;
    }
    let Ok(probe) = OwnedHandle::new(probe_raw) else {
        return StepOpen::Rejected;
    };
    let Ok(probe_info) = entry_info(&probe) else {
        return StepOpen::Rejected;
    };
    match probe_info {
        EntryInfo::Directory => {
            drop(probe);
            let mut handle = INVALID_HANDLE_VALUE;
            status = IO_STATUS_BLOCK::default();
            // Pin directory roots with FILE_TRAVERSE (never FILE_LIST_DIRECTORY) and no
            // FILE_SHARE_DELETE so search-only saved-binding roots still pin cleanly.
            // SAFETY: Same validated single-component OBJECT_ATTRIBUTES; directory-only open.
            let result = unsafe {
                NtCreateFile(
                    &raw mut handle,
                    FILE_READ_ATTRIBUTES | FILE_TRAVERSE | SYNCHRONIZE,
                    &raw const attributes,
                    &raw mut status,
                    ptr::null(),
                    FILE_ATTRIBUTE_NORMAL,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    FILE_OPEN,
                    base_options | FILE_DIRECTORY_FILE,
                    ptr::null(),
                    0,
                )
            };
            if result == STATUS_OBJECT_NAME_NOT_FOUND {
                return StepOpen::NotFound;
            }
            if result < 0 {
                return StepOpen::Rejected;
            }
            let Ok(dir) = OwnedHandle::new(handle) else {
                return StepOpen::Rejected;
            };
            match entry_info(&dir) {
                Ok(info @ EntryInfo::Directory) => StepOpen::Opened(dir, info, false),
                _ => StepOpen::Rejected,
            }
        }
        EntryInfo::File(_) => {
            let mut handle = INVALID_HANDLE_VALUE;
            status = IO_STATUS_BLOCK::default();
            // Pin regular-file leaves with FILE_READ_DATA (never FILE_EXECUTE) and no
            // FILE_SHARE_DELETE. Keeping `probe` open does not conflict because attribute-only
            // handles acquire no read/write/delete share-access bits.
            // SAFETY: Same validated single-component OBJECT_ATTRIBUTES; non-directory open.
            let result = unsafe {
                NtCreateFile(
                    &raw mut handle,
                    FILE_READ_ATTRIBUTES | FILE_READ_DATA | SYNCHRONIZE,
                    &raw const attributes,
                    &raw mut status,
                    ptr::null(),
                    FILE_ATTRIBUTE_NORMAL,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    FILE_OPEN,
                    base_options | FILE_NON_DIRECTORY_FILE,
                    ptr::null(),
                    0,
                )
            };
            if result == STATUS_OBJECT_NAME_NOT_FOUND {
                return StepOpen::NotFound;
            }
            if matches!(result, STATUS_SHARING_VIOLATION | STATUS_ACCESS_DENIED) {
                // Exclusively-opened or metadata-only regular files still expose attributes;
                // retain the verified attribute-only `probe` handle and require identity matching
                // downstream so any rename/replacement after validation is rejected before scanning
                // or measurement.
                return StepOpen::Opened(probe, probe_info, true);
            }
            if result < 0 {
                return StepOpen::Rejected;
            }
            drop(probe);
            let Ok(file) = OwnedHandle::new(handle) else {
                return StepOpen::Rejected;
            };
            match entry_info(&file) {
                Ok(info @ EntryInfo::File(_)) => StepOpen::Opened(file, info, false),
                _ => StepOpen::Rejected,
            }
        }
    }
}

fn handle_root_identity(handle: &OwnedHandle) -> Result<PinnedRootIdentity, ()> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: Output pointer points to a valid writable `FILE_ID_INFO` for this synchronous call.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileIdInfo,
            (&raw mut id).cast(),
            u32::try_from(size_of::<FILE_ID_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: Output pointer points to a valid writable `FILE_BASIC_INFO` for this synchronous call.
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileBasicInfo,
            (&raw mut basic).cast(),
            u32::try_from(size_of::<FILE_BASIC_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    Ok(PinnedRootIdentity {
        device: id.VolumeSerialNumber,
        inode: u64::from_le_bytes(id.FileId.Identifier[..8].try_into().map_err(|_| ())?),
        high: u64::from_le_bytes(id.FileId.Identifier[8..].try_into().map_err(|_| ())?),
        birth: u64::try_from(basic.CreationTime).ok(),
    })
}

fn open_child(parent: &OwnedHandle, name: &OsStr) -> Result<(OwnedHandle, EntryInfo), ()> {
    open_relative_with_data(parent, name, EntryKind::Directory, true)
        .or_else(|()| open_relative_with_data(parent, name, EntryKind::File, false))
}

fn open_relative(
    parent: &OwnedHandle,
    name: &OsStr,
    expected: EntryKind,
) -> Result<OwnedHandle, ()> {
    open_relative_with_data(parent, name, expected, false).map(|(handle, _)| handle)
}

fn open_relative_with_data(
    parent: &OwnedHandle,
    name: &OsStr,
    expected: EntryKind,
    read_data: bool,
) -> Result<(OwnedHandle, EntryInfo), ()> {
    if !valid_relative_name(name) {
        return Err(());
    }
    let mut name = name.encode_wide().collect::<Vec<_>>();
    let byte_length = name.len().checked_mul(size_of::<u16>()).ok_or(())?;
    let length = u16::try_from(byte_length).map_err(|_| ())?;
    let object_name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: u32::try_from(size_of::<OBJECT_ATTRIBUTES>()).map_err(|_| ())?,
        RootDirectory: parent.0,
        ObjectName: &raw const object_name,
        Attributes: OBJ_CASE_INSENSITIVE,
        SecurityDescriptor: ptr::null(),
        SecurityQualityOfService: ptr::null(),
    };
    let mut status = IO_STATUS_BLOCK::default();
    let mut handle = INVALID_HANDLE_VALUE;
    let (access, kind_option) = match expected {
        EntryKind::Directory => (
            FILE_READ_ATTRIBUTES
                | FILE_TRAVERSE
                | SYNCHRONIZE
                | if read_data { FILE_LIST_DIRECTORY } else { 0 },
            FILE_DIRECTORY_FILE,
        ),
        EntryKind::File => (
            FILE_READ_ATTRIBUTES | SYNCHRONIZE | if read_data { FILE_READ_DATA } else { 0 },
            FILE_NON_DIRECTORY_FILE,
        ),
    };
    // SAFETY: 父句柄保持有效；对象名是单个已校验 UTF-16 组件；所有输入/输出结构体在调用期间有效。
    let result = unsafe {
        NtCreateFile(
            &raw mut handle,
            access,
            &raw const attributes,
            &raw mut status,
            ptr::null(),
            FILE_ATTRIBUTE_NORMAL,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            FILE_OPEN,
            FILE_OPEN_REPARSE_POINT
                | FILE_OPEN_FOR_BACKUP_INTENT
                | FILE_SYNCHRONOUS_IO_NONALERT
                | kind_option,
            ptr::null(),
            0,
        )
    };
    if result < 0 {
        return Err(());
    }
    let handle = OwnedHandle::new(handle)?;
    let actual = entry_info(&handle)?;
    if matches!(
        (expected, actual),
        (EntryKind::Directory, EntryInfo::Directory) | (EntryKind::File, EntryInfo::File(_))
    ) {
        Ok((handle, actual))
    } else {
        Err(())
    }
}

fn handle_volume_serial(handle: &OwnedHandle) -> Result<u64, ()> {
    let mut id = FILE_ID_INFO::default();
    // SAFETY: 输出指针指向尺寸正确、可写的 `FILE_ID_INFO`，句柄在调用期间有效。
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileIdInfo,
            (&raw mut id).cast(),
            u32::try_from(size_of::<FILE_ID_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    Ok(id.VolumeSerialNumber)
}

fn file_identity(handle: &OwnedHandle) -> Result<ReadonlyFileIdentity, ()> {
    let EntryInfo::File(logical_bytes) = entry_info(handle)? else {
        return Err(());
    };
    let mut id = FILE_ID_INFO::default();
    // SAFETY: 输出指针指向尺寸正确、可写的 `FILE_ID_INFO`，句柄在调用期间有效。
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileIdInfo,
            (&raw mut id).cast(),
            u32::try_from(size_of::<FILE_ID_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    let mut basic = FILE_BASIC_INFO::default();
    // SAFETY: 输出指针指向尺寸正确、可写的 `FILE_BASIC_INFO`，句柄在调用期间有效。
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileBasicInfo,
            (&raw mut basic).cast(),
            u32::try_from(size_of::<FILE_BASIC_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    if basic.FileAttributes & (FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT) != 0 {
        return Err(());
    }
    Ok(ReadonlyFileIdentity {
        volume_serial_number: id.VolumeSerialNumber,
        file_id: id.FileId.Identifier,
        logical_bytes,
        last_write_time: basic.LastWriteTime,
        change_time: basic.ChangeTime,
    })
}

fn entry_info(handle: &OwnedHandle) -> Result<EntryInfo, ()> {
    // SAFETY: `OwnedHandle` 在调用期间保持有效，查询不修改 Rust 内存。
    if unsafe { GetFileType(handle.0) } != FILE_TYPE_DISK {
        return Err(());
    }
    let mut tag = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: 输出指针指向尺寸正确、可写的 `FILE_ATTRIBUTE_TAG_INFO`。
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileAttributeTagInfo,
            (&raw mut tag).cast(),
            u32::try_from(size_of::<FILE_ATTRIBUTE_TAG_INFO>()).map_err(|_| ())?,
        )
    } == 0
        || tag.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
    {
        return Err(());
    }
    let mut standard = FILE_STANDARD_INFO::default();
    // SAFETY: 输出指针指向尺寸正确、可写的 `FILE_STANDARD_INFO`。
    if unsafe {
        GetFileInformationByHandleEx(
            handle.0,
            FileStandardInfo,
            (&raw mut standard).cast(),
            u32::try_from(size_of::<FILE_STANDARD_INFO>()).map_err(|_| ())?,
        )
    } == 0
    {
        return Err(());
    }
    let directory_attribute = tag.FileAttributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    if directory_attribute != standard.Directory {
        return Err(());
    }
    if directory_attribute {
        Ok(EntryInfo::Directory)
    } else {
        u64::try_from(standard.EndOfFile)
            .map(EntryInfo::File)
            .map_err(|_| ())
    }
}

struct DirectoryChild {
    name: OsString,
    attributes: u32,
    end_of_file: i64,
}

fn read_directory_batch(
    directory: &OwnedHandle,
    restart: bool,
) -> Result<Option<Vec<DirectoryChild>>, ()> {
    let mut buffer = vec![0_u64; DIRECTORY_BUFFER_BYTES / size_of::<u64>()];
    let class = if restart {
        FileIdBothDirectoryRestartInfo
    } else {
        FileIdBothDirectoryInfo
    };
    // SAFETY: The buffer is u64-aligned with declared writable capacity and the directory handle is valid.
    if unsafe {
        GetFileInformationByHandleEx(
            directory.0,
            class,
            buffer.as_mut_ptr().cast(),
            u32::try_from(DIRECTORY_BUFFER_BYTES).map_err(|_| ())?,
        )
    } == 0
    {
        // SAFETY: Reads the thread-local error code immediately after a failed Win32 call.
        return if unsafe { GetLastError() } == ERROR_NO_MORE_FILES {
            Ok(None)
        } else {
            Err(())
        };
    }

    let bytes = buffer.as_ptr().cast::<u8>();
    let name_offset = offset_of!(FILE_ID_BOTH_DIR_INFO, FileName);
    let mut offset = 0_usize;
    let mut children = Vec::new();
    loop {
        let header_end = offset.checked_add(name_offset).ok_or(())?;
        let structure_end = offset
            .checked_add(size_of::<FILE_ID_BOTH_DIR_INFO>())
            .ok_or(())?;
        if structure_end > DIRECTORY_BUFFER_BYTES || header_end % std::mem::align_of::<u16>() != 0 {
            return Err(());
        }
        // SAFETY: Header bounds are verified; unaligned read avoids relying on record alignment.
        let entry =
            unsafe { ptr::read_unaligned(bytes.add(offset).cast::<FILE_ID_BOTH_DIR_INFO>()) };
        let name_bytes = usize::try_from(entry.FileNameLength).map_err(|_| ())?;
        if name_bytes == 0 || name_bytes % size_of::<u16>() != 0 {
            return Err(());
        }
        let record_end = if entry.NextEntryOffset == 0 {
            DIRECTORY_BUFFER_BYTES
        } else {
            let next = usize::try_from(entry.NextEntryOffset).map_err(|_| ())?;
            if next < name_offset {
                return Err(());
            }
            offset.checked_add(next).ok_or(())?
        };
        let name_end = header_end.checked_add(name_bytes).ok_or(())?;
        if name_end > record_end || record_end > DIRECTORY_BUFFER_BYTES {
            return Err(());
        }
        // SAFETY: Name bounds are validated by byte length and UTF-16 alignment is guaranteed by offset.
        let name = OsString::from_wide(unsafe {
            std::slice::from_raw_parts(
                bytes.add(header_end).cast::<u16>(),
                name_bytes / size_of::<u16>(),
            )
        });
        if name != "." && name != ".." {
            children.push(DirectoryChild {
                name,
                attributes: entry.FileAttributes,
                end_of_file: entry.EndOfFile,
            });
        }
        if entry.NextEntryOffset == 0 {
            break;
        }
        offset = record_end;
    }
    Ok(Some(children))
}

fn valid_relative_name(name: &OsStr) -> bool {
    let value = name.encode_wide().collect::<Vec<_>>();
    !value.is_empty()
        && value != [b'.' as u16]
        && value != [b'.' as u16, b'.' as u16]
        && !value.iter().any(|unit| {
            *unit == 0 || *unit == b'\\' as u16 || *unit == b'/' as u16 || *unit == b':' as u16
        })
}

fn wide_null(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(Some(0)).collect()
}

#[derive(Clone, Copy)]
enum EntryKind {
    Directory,
    File,
}

#[derive(Clone, Copy)]
enum EntryInfo {
    Directory,
    File(u64),
}

struct OwnedHandle(HANDLE);

impl OwnedHandle {
    fn new(handle: HANDLE) -> Result<Self, ()> {
        (!handle.is_null() && handle != INVALID_HANDLE_VALUE)
            .then_some(Self(handle))
            .ok_or(())
    }
}

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        // SAFETY: `OwnedHandle` 独占有效句柄且只在此处关闭一次。
        let _ = unsafe { CloseHandle(self.0) };
        self.0 = ptr::null_mut();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_local_drive_roots_and_rejects_unc_roots() {
        let (anchor, names) = split_absolute_path(Path::new(r"C:\cache\data")).expect("本地路径");
        assert_eq!(anchor, Path::new(r"C:\"));
        assert_eq!(names, [OsString::from("cache"), OsString::from("data")]);
        assert!(split_absolute_path(Path::new(r"\\server\share\cache\data")).is_none());
        let (anchor, names) =
            split_absolute_path_allow_root(Path::new(r"\\server\share\cache")).expect("UNC授权根");
        assert_eq!(anchor, Path::new(r"\\server\share\"));
        assert_eq!(names, [OsString::from("cache")]);
    }

    #[test]
    fn measures_regular_files_through_directory_handles() {
        let temporary = tempfile::tempdir().expect("临时目录");
        let root = temporary.path().join("cache/data");
        std::fs::create_dir_all(root.join("nested")).expect("测试目录");
        std::fs::write(root.join("one.bin"), [0_u8; 17]).expect("测试文件");
        std::fs::write(root.join("nested/two.bin"), [0_u8; 23]).expect("测试文件");
        let root = std::fs::canonicalize(root).expect("规范路径");

        let aggregate = measure(&[root], 4_096, 3, || false);

        assert_eq!(aggregate.logical_bytes, 40);
        assert_eq!(aggregate.inspected_entries, 3);
        assert_eq!(aggregate.skipped_entries, 0);
        assert_eq!(aggregate.accessible_roots, 1);
    }

    #[test]
    fn rejects_a_reparse_point_when_windows_allows_test_symlinks() {
        use std::os::windows::fs::symlink_file;

        let temporary = tempfile::tempdir().expect("临时目录");
        let root = temporary.path().join("cache/data");
        std::fs::create_dir_all(&root).expect("测试目录");
        let outside = temporary.path().join("outside.bin");
        std::fs::write(&outside, [0_u8; 99]).expect("外部文件");
        if symlink_file(&outside, root.join("outside-link")).is_err() {
            return;
        }
        let root = std::fs::canonicalize(root).expect("规范路径");

        let aggregate = measure(&[root], 4_096, 3, || false);

        assert_eq!(aggregate.logical_bytes, 0);
        assert_eq!(aggregate.inspected_entries, 0);
        assert_eq!(aggregate.skipped_entries, 1);
        assert_eq!(aggregate.accessible_roots, 1);
    }

    #[test]
    fn identifies_and_reads_one_bounded_regular_file() {
        let temporary = tempfile::tempdir().expect("临时目录");
        let root = temporary.path().join("cache");
        std::fs::create_dir(&root).expect("测试目录");
        std::fs::write(root.join("manifest.toml"), b"kind = \"cache\"\n").expect("测试文件");
        let root = std::fs::canonicalize(root).expect("规范路径");
        let file = root.join("manifest.toml");

        let identity = identify_file(&root, &file).expect("文件身份");
        let result = read_bounded_file(&root, &file, &identity, 16 * 1024).expect("完整读取");

        assert_eq!(result.identity, identity);
        assert_eq!(result.bytes, b"kind = \"cache\"\n");
    }

    #[test]
    fn bounded_read_rejects_changed_oversized_and_outside_files() {
        let temporary = tempfile::tempdir().expect("临时目录");
        let root = temporary.path().join("cache");
        std::fs::create_dir(&root).expect("测试目录");
        let file = root.join("manifest.toml");
        std::fs::write(&file, b"kind = \"cache\"\n").expect("测试文件");
        let outside = temporary.path().join("outside.toml");
        std::fs::write(&outside, b"kind = \"outside\"\n").expect("外部文件");
        let root = std::fs::canonicalize(root).expect("规范路径");
        let file = root.join("manifest.toml");
        let identity = identify_file(&root, &file).expect("文件身份");

        assert_eq!(
            read_bounded_file(&root, &file, &identity, 1),
            Err(ReadonlyFileError::TooLarge)
        );
        std::fs::write(&file, b"kind = \"changed-and-longer\"\n").expect("替换测试文件");
        assert_eq!(
            read_bounded_file(&root, &file, &identity, 16 * 1024),
            Err(ReadonlyFileError::Changed)
        );
        assert_eq!(
            identify_file(&root, &outside),
            Err(ReadonlyFileError::Ineligible)
        );
    }

    #[test]
    fn bounded_read_rejects_leaf_and_intermediate_reparse_points_when_available() {
        use std::os::windows::fs::{symlink_dir, symlink_file};

        let temporary = tempfile::tempdir().expect("临时目录");
        let root = temporary.path().join("cache");
        let outside = temporary.path().join("outside");
        std::fs::create_dir(&root).expect("测试目录");
        std::fs::create_dir(&outside).expect("外部目录");
        std::fs::write(outside.join("manifest.toml"), b"kind = \"outside\"\n").expect("外部文件");
        let leaf = root.join("leaf.toml");
        let intermediate = root.join("linked");
        if symlink_file(outside.join("manifest.toml"), &leaf).is_err()
            || symlink_dir(&outside, &intermediate).is_err()
        {
            return;
        }
        let root = std::fs::canonicalize(root).expect("规范路径");

        assert_eq!(
            identify_file(&root, &root.join("leaf.toml")),
            Err(ReadonlyFileError::Ineligible)
        );
        assert_eq!(
            identify_file(&root, &root.join("linked/manifest.toml")),
            Err(ReadonlyFileError::Ineligible)
        );
    }

    #[test]
    fn pin_metadata_root_pins_files_without_execute_and_blocks_rename_while_held() {
        let temporary = tempfile::tempdir().expect("临时目录");
        let dir = temporary.path().join("pinned-dir");
        std::fs::create_dir(&dir).expect("测试目录");
        let file = dir.join("leaf.log");
        std::fs::write(&file, b"hello").expect("测试文件");
        let dir = std::fs::canonicalize(dir).expect("规范路径");
        let file = dir.join("leaf.log");

        let pinned = pin_metadata_root(&file, false).expect("固定普通文件根");
        assert!(pinned.exists());
        let renamed_file = dir.join("renamed-leaf.log");
        assert!(
            std::fs::rename(&file, &renamed_file).is_err(),
            "held leaf handle must prevent leaf file rename while scanning"
        );
        let renamed_dir = temporary.path().join("renamed-dir");
        assert!(
            std::fs::rename(&dir, &renamed_dir).is_err(),
            "held ancestor handle must prevent directory rename while scanning"
        );
        drop(pinned);

        let pinned_dir = pin_metadata_root(&dir, false).expect("固定目录根");
        assert!(pinned_dir.exists());
        assert!(
            std::fs::rename(&dir, &renamed_dir).is_err(),
            "held leaf directory handle must prevent directory root rename while scanning"
        );
        drop(pinned_dir);

        std::fs::rename(&file, &renamed_file).expect("释放固定句柄后允许重命名叶文件");
        std::fs::rename(&dir, &renamed_dir).expect("释放固定句柄后允许重命名目录");

        let missing = renamed_dir.join("absent").join("leaf");
        assert!(pin_metadata_root(&missing, false).is_none());
        let missing_pin = pin_metadata_root(&missing, true).expect("允许缺失可选后缀");
        assert!(!missing_pin.exists());
        assert!(missing_pin.identity().is_none());
    }

    #[test]
    fn exclusive_file_pin_captures_identity_and_measure_verified_rejects_replacement() {
        use std::os::windows::fs::OpenOptionsExt;

        let temporary = tempfile::tempdir().expect("临时目录");
        let dir = temporary.path().join("exclusive-dir");
        std::fs::create_dir(&dir).expect("测试目录");
        let file = dir.join("locked.dat");
        std::fs::write(&file, b"original-payload").expect("测试文件");
        let dir = std::fs::canonicalize(dir).expect("规范路径");
        let file = dir.join("locked.dat");

        // Hold the file exclusively (no read/write sharing, allow delete/rename by holder).
        let exclusive = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(FILE_SHARE_DELETE)
            .open(&file)
            .expect("独占打开文件");
        let pinned = pin_metadata_root(&file, false).expect("独占文件应回退到属性句柄并记录身份");
        assert!(pinned.exists());
        let pinned_id = pinned.identity().expect("必须记录稳定文件身份");

        // Matching identity measures the locked file cleanly.
        let matching = measure_verified(
            std::slice::from_ref(&file),
            &[Some(pinned_id)],
            100,
            4,
            || false,
        );
        assert_eq!(matching.accessible_roots, 1);
        assert_eq!(matching.logical_bytes, 16);

        // Simulate renaming the file away and replacing the path with a directory before measurement.
        let moved = dir.join("moved-locked.dat");
        std::fs::rename(&file, &moved).expect("带 delete 共享的独占文件可被重命名");
        drop(exclusive);
        std::fs::create_dir(&file).expect("用同名目录替换");
        std::fs::write(file.join("secret.txt"), b"should-not-be-measured").expect("替换目录文件");

        let replaced = measure_verified(
            std::slice::from_ref(&file),
            &[Some(pinned_id)],
            100,
            4,
            || false,
        );
        assert_eq!(replaced.accessible_roots, 0);
        assert_eq!(replaced.logical_bytes, 0);
        assert_eq!(replaced.skipped_entries, 1);
        drop(pinned);
    }
}
