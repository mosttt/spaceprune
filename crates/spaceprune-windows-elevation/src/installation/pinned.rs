//! Pin directory components before opening the leaf, including ordinary-user package sources.
mod relative;

use std::{
    ffi::{OsStr, OsString},
    fs::{self, File, OpenOptions},
    os::windows::{
        ffi::OsStringExt,
        fs::{MetadataExt, OpenOptionsExt},
        io::AsRawHandle,
    },
    path::{Component, Path, PathBuf, Prefix},
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
    FILE_READ_ATTRIBUTES, FILE_READ_DATA, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    GetFinalPathNameByHandleW, READ_CONTROL, VOLUME_NAME_DOS,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum InstallScope {
    Any,
    ProgramFiles,
    NativeProgramFiles,
}

pub(super) struct PinnedFile {
    pub(super) path: PathBuf,
    handles: Vec<File>,
}
impl PinnedFile {
    pub(super) fn file(&self) -> &File {
        self.handles.last().expect("pinned leaf file")
    }

    pub(super) fn open(path: &Path, installed: bool) -> Option<Self> {
        Self::open_scoped(
            path,
            if installed {
                InstallScope::ProgramFiles
            } else {
                InstallScope::Any
            },
        )
    }

    pub(super) fn open_native_installed(path: &Path) -> Option<Self> {
        Self::open_scoped(path, InstallScope::NativeProgramFiles)
    }

    fn open_scoped(path: &Path, scope: InstallScope) -> Option<Self> {
        let (anchor, components) = split_local_path(path)?;
        let allowed_roots: Option<Vec<(PathBuf, Vec<OsString>, PathBuf)>> = match scope {
            InstallScope::Any => None,
            InstallScope::ProgramFiles => Some(
                crate::native::program_files_roots()
                    .into_iter()
                    .filter_map(|root| {
                        let canonical = fs::canonicalize(root).ok()?;
                        let (root_anchor, root_parts) = split_local_path(&canonical)?;
                        Some((root_anchor, root_parts, canonical))
                    })
                    .collect(),
            ),
            InstallScope::NativeProgramFiles => Some(
                crate::native::native_program_files_directory()
                    .and_then(|root| {
                        let canonical = fs::canonicalize(root).ok()?;
                        let (root_anchor, root_parts) = split_local_path(&canonical)?;
                        Some((root_anchor, root_parts, canonical))
                    })
                    .into_iter()
                    .collect(),
            ),
        };
        let matched_root = match &allowed_roots {
            Some(roots) => {
                let matched = roots.iter().find(|(root_anchor, root_parts, _)| {
                    same_component(anchor.as_os_str(), root_anchor.as_os_str())
                        && components.len() > root_parts.len()
                        && components
                            .iter()
                            .zip(root_parts.iter())
                            .all(|(left, right)| same_component(left, right))
                })?;
                Some((matched.1.len(), matched.2.clone()))
            }
            None => None,
        };
        let protected_depth = matched_root.as_ref().map(|(depth, _)| *depth);
        // Never probe or canonicalize the full caller path before acquiring handles and checking
        // ownership at every protected ancestor. Walk strictly root-to-leaf with NO_FOLLOW handles.
        let anchor_file = OpenOptions::new()
            .read(true)
            .access_mode(FILE_READ_ATTRIBUTES | FILE_TRAVERSE)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(&anchor)
            .ok()?;
        let anchor_meta = anchor_file.metadata().ok()?;
        if anchor_meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || !anchor_meta.is_dir()
        {
            return None;
        }
        let mut handles = Vec::with_capacity(components.len() + 1);
        handles.push(anchor_file);
        for (index, part) in components.iter().enumerate() {
            let leaf = index + 1 == components.len();
            let protected = protected_depth.is_some_and(|depth| index + 1 >= depth);
            let access = FILE_READ_ATTRIBUTES
                | if leaf { FILE_READ_DATA } else { FILE_TRAVERSE }
                | if protected { READ_CONTROL } else { 0 };
            let sharing = FILE_SHARE_READ | if leaf { 0 } else { FILE_SHARE_WRITE };
            let file = relative::open(handles.last()?, part, access, sharing, !leaf)?;
            let metadata = file.metadata().ok()?;
            if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
                || if leaf {
                    !metadata.is_file()
                } else {
                    !metadata.is_dir()
                }
                || (protected && !super::acl::administrator_owned(&file))
            {
                return None;
            }
            handles.push(file);
        }
        let canonical = final_path_from_handle(handles.last()?)?;
        if !local_absolute(&canonical) {
            return None;
        }
        if let Some((_, expected_root)) = matched_root
            && (canonical == expected_root || !canonical.starts_with(&expected_root))
        {
            return None;
        }
        Some(Self {
            path: canonical,
            handles,
        })
    }
}

fn local_absolute(path: &Path) -> bool {
    path.is_absolute()
        && matches!(path.components().next(), Some(Component::Prefix(prefix))
        if matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
}

fn split_local_path(path: &Path) -> Option<(PathBuf, Vec<OsString>)> {
    let mut iter = path.components();
    let Component::Prefix(prefix) = iter.next()? else {
        return None;
    };
    let drive = match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => letter.to_ascii_uppercase() as char,
        _ => return None,
    };
    if iter.next() != Some(Component::RootDir) {
        return None;
    }
    let anchor = PathBuf::from(format!(r"{drive}:\"));
    let mut parts = Vec::new();
    for component in iter {
        let Component::Normal(name) = component else {
            return None;
        };
        parts.push(name.to_owned());
    }
    (!parts.is_empty()).then_some((anchor, parts))
}

fn same_component(left: &OsStr, right: &OsStr) -> bool {
    left.to_str()
        .zip(right.to_str())
        .map_or_else(|| left == right, |(a, b)| a.eq_ignore_ascii_case(b))
}

fn final_path_from_handle(file: &File) -> Option<PathBuf> {
    let handle = file.as_raw_handle();
    // SAFETY: Queries required UTF-16 length for an already pinned handle with null output buffer.
    let required =
        unsafe { GetFinalPathNameByHandleW(handle, std::ptr::null_mut(), 0, VOLUME_NAME_DOS) };
    if required == 0 || required > 32 * 1024 {
        return None;
    }
    let mut buffer = vec![0_u16; required as usize];
    // SAFETY: `buffer` has length `required` UTF-16 units and `handle` stays live throughout.
    let written = unsafe {
        GetFinalPathNameByHandleW(handle, buffer.as_mut_ptr(), required, VOLUME_NAME_DOS)
    };
    if written == 0 || written >= required {
        return None;
    }
    Some(PathBuf::from(OsString::from_wide(
        &buffer[..written as usize],
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn source_handles_prevent_leaf_writes_and_directory_replacement_until_released() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path().join("package");
        fs::create_dir(&directory).unwrap();
        let source = directory.join("fixture.msi");
        fs::write(
            &source,
            b"unsigned fixture, tested only below the signature boundary",
        )
        .unwrap();
        let pinned = PinnedFile::open(&source, false).unwrap();
        assert!(OpenOptions::new().write(true).open(&source).is_err());
        assert!(fs::rename(&directory, root.path().join("moved")).is_err());
        drop(pinned);
        fs::write(&source, b"released").unwrap();
        fs::rename(directory, root.path().join("moved")).unwrap();
    }
    #[test]
    fn network_and_device_names_are_not_local_package_sources() {
        for path in [
            r"\\server\share\package.msi",
            r"\\?\UNC\server\share\package.msi",
            r"\\.\pipe\package",
            r"C:relative.msi",
        ] {
            assert!(!local_absolute(Path::new(path)));
        }
        assert!(local_absolute(Path::new(r"C:\package.msi")));
        assert!(local_absolute(Path::new(r"\\?\C:\package.msi")));
    }
}
