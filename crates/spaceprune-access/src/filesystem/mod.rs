//! Identity-bound native deletion shared by ordinary and elevated callers.

use crate::OperationContext;
use spaceprune_contracts::messages;

#[cfg(target_os = "linux")]
mod inspection;
#[cfg(target_os = "linux")]
pub use inspection::{
    DirectoryInspection, inspect_directory, inspect_directory_with_identity, inspect_entry_metadata,
};

/// Reserved transient execution names must never become candidates after an interrupted run.
pub fn is_execution_artifact(path: &Path) -> bool {
    path.components().any(|component| {
        let name = component.as_os_str().to_string_lossy();
        #[cfg(windows)]
        let name = name.to_ascii_lowercase();
        name.starts_with(".spaceprune-execute-")
            || name == ".spaceprune-executions"
            || name.starts_with("spaceprune-readonly-")
            || name.starts_with("spaceprune-cleanup-")
    })
}
#[cfg(unix)]
use std::fs;
use std::{io, path::Path};

#[cfg(all(test, unix))]
mod tests;
#[cfg(unix)]
mod unix;
#[cfg(windows)]
#[allow(unsafe_code)]
mod windows;

pub use spaceprune_contracts::rule::FileIdentity;

/// Metadata for one entry read directly from a held handle or relative to a held directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NoFollowEntryStat {
    /// Stable OS file identity captured without following links or reparse points.
    pub identity: FileIdentity,
    /// True only for a real directory (never a symlink or reparse point).
    pub is_dir: bool,
    /// True only for a regular file (never a symlink, reparse point, or directory).
    pub is_file: bool,
    /// Logical file length in bytes (`0` for directories).
    pub logical_bytes: u64,
    /// Last modification timestamp in whole Unix seconds, if representable.
    pub modified_unix: Option<u64>,
}

/// Handle-bound directory reader that never traverses symbolic links or reparse points.
pub struct NoFollowDirectory {
    #[cfg(unix)]
    inner: unix::NoFollowDir,
    #[cfg(windows)]
    inner: windows::NoFollowDir,
}

/// Handle-bound guard keeping a pinned root alive across privileged metadata operations.
#[cfg(unix)]
pub struct PinnedUnixRoot {
    _fd: std::os::fd::OwnedFd,
}

/// Result of opening a root path without following symbolic links or reparse points.
pub enum NoFollowRoot {
    /// A real directory held open by handle/descriptor together with its stable identity.
    Directory(NoFollowDirectory, FileIdentity),
    /// A non-directory entry anchored to its held parent directory and leaf name.
    NonDirectory {
        /// Held handle/descriptor to the entry's parent directory.
        parent: NoFollowDirectory,
        /// Final path component inside `parent`.
        name: std::ffi::OsString,
        /// Metadata and identity of the entry itself.
        stat: NoFollowEntryStat,
    },
}

impl NoFollowDirectory {
    /// Open `path` without following a leaf symlink or reparse point.
    pub fn open(path: &Path) -> io::Result<NoFollowRoot> {
        Self::open_for_scan(path, false, true)
    }

    /// Walk strictly from the filesystem/drive root to `path` with no-follow handles at every
    /// component, rejecting any symlink or reparse point anywhere along the ancestry.
    pub fn open_strict(path: &Path) -> io::Result<NoFollowRoot> {
        Self::open_for_scan(path, true, true)
    }

    /// Open a root for scanning; when `list_root` is `false` (for named saved bindings inside the
    /// root), request only directory traversal/search access instead of listing permission.
    pub fn open_for_scan(path: &Path, strict: bool, list_root: bool) -> io::Result<NoFollowRoot> {
        #[cfg(unix)]
        {
            if strict {
                unix::NoFollowDir::open_strict(path, list_root)
            } else {
                unix::NoFollowDir::open(path, list_root)
            }
        }
        #[cfg(windows)]
        {
            if strict {
                windows::NoFollowDir::open_strict(path, list_root)
            } else {
                windows::NoFollowDir::open(path, list_root)
            }
        }
    }

    /// Walk strictly from `/` on Unix with `O_NOFOLLOW` at every component, stopping cleanly on
    /// `NotFound` when `allow_missing` is true and returning the pinned root (including a pinned
    /// regular-file descriptor to prevent inode reuse) if it exists.
    #[cfg(unix)]
    pub fn pin_strict_unix(
        path: &Path,
        allow_missing: bool,
    ) -> io::Result<Option<(PinnedUnixRoot, FileIdentity)>> {
        unix::NoFollowDir::pin_strict_unix(path, allow_missing)
    }

    /// Return the stable OS identity of this held directory handle.
    pub fn identity(&self) -> io::Result<FileIdentity> {
        self.inner.identity()
    }

    /// Inspect one direct child component relative to this held directory without following links
    /// and without requesting directory-listing or execute rights.
    pub fn stat_child(&self, name: &std::ffi::OsStr) -> io::Result<NoFollowEntryStat> {
        self.inner.stat_child(name)
    }

    /// Open a direct child directory relative to this held directory handle with listing rights,
    /// returning `Ok(None)` for files, symlinks, and reparse points.
    pub fn open_child(&self, name: &std::ffi::OsStr) -> io::Result<Option<Self>> {
        self.inner
            .open_child(name)
            .map(|dir| dir.map(|inner| Self { inner }))
    }

    /// Open a direct child directory relative to this held directory handle with traverse/search
    /// rights only (never requesting directory-listing permission), returning `Ok(None)` for
    /// files, symlinks, and reparse points.
    pub fn open_child_traverse(&self, name: &std::ffi::OsStr) -> io::Result<Option<Self>> {
        self.inner
            .open_child_traverse(name)
            .map(|dir| dir.map(|inner| Self { inner }))
    }

    /// Stream direct child entry names from this held directory handle in bounded OS batches
    /// without accumulating the full directory into memory.
    pub fn for_each_entry(
        &self,
        visit: impl FnMut(&std::ffi::OsStr) -> io::Result<std::ops::ControlFlow<()>>,
    ) -> io::Result<()> {
        self.inner.for_each_entry(visit)
    }

    /// Recursively measure logical file bytes and latest modification timestamp directly through
    /// handle-relative child opens, without following links, reading reserved execution artifacts,
    /// exhausting OS file descriptors on deep trees, or accumulating unbounded traversal queues.
    pub fn measure_tree(&self, context: &OperationContext) -> io::Result<(u64, Option<u64>)> {
        // Each recursive level holds one directory descriptor plus one listing descriptor; capping
        // recursion at 8 keeps peak descriptors <= 19 even under tight soft limits (e.g. 64).
        const MAX_RECURSIVE_DEPTH: usize = 8;
        context.check()?;
        let mut logical_bytes = 0_u64;
        let mut latest = self.inner.modified_unix()?;
        let mut prefix = Vec::new();
        self.measure_tree_bounded(
            self,
            context,
            0,
            MAX_RECURSIVE_DEPTH,
            &mut prefix,
            &mut logical_bytes,
            &mut latest,
        )?;
        Ok((logical_bytes, latest))
    }

    /// Reopen a nested descendant directory step-by-step from this held directory handle,
    /// traversing intermediate ancestors with search-only rights, checking `context` before every
    /// step, and closing each handle immediately so deep traversals stay descriptor-bounded.
    pub fn reopen_relative_dir(
        &self,
        parts: &[std::ffi::OsString],
        context: &OperationContext,
    ) -> io::Result<Option<Self>> {
        let Some((last, parents)) = parts.split_last() else {
            return Ok(None);
        };
        let mut owned: Option<Self> = None;
        for part in parents {
            context.check()?;
            let current = owned.as_ref().unwrap_or(self);
            let Some(next) = current.open_child_traverse(part)? else {
                return Ok(None);
            };
            owned = Some(next);
        }
        context.check()?;
        let parent = owned.as_ref().unwrap_or(self);
        parent.open_child(last)
    }

    #[allow(clippy::too_many_arguments)]
    fn measure_tree_bounded(
        &self,
        root_dir: &Self,
        context: &OperationContext,
        depth: usize,
        max_depth: usize,
        prefix: &mut Vec<std::ffi::OsString>,
        logical_bytes: &mut u64,
        latest: &mut Option<u64>,
    ) -> io::Result<()> {
        self.for_each_entry(|name| {
            context.check()?;
            if is_execution_artifact(Path::new(name)) {
                return Ok(std::ops::ControlFlow::Continue(()));
            }
            let stat = self.stat_child(name)?;
            *latest = match (*latest, stat.modified_unix) {
                (Some(left), Some(right)) => Some(left.max(right)),
                (None, value) => value,
                (value, None) => value,
            };
            if stat.is_file {
                *logical_bytes = logical_bytes.saturating_add(stat.logical_bytes);
            } else if stat.is_dir {
                prefix.push(name.to_owned());
                let outcome = if depth + 1 >= max_depth {
                    root_dir.measure_deep_iterative(
                        context,
                        prefix,
                        stat.identity,
                        logical_bytes,
                        latest,
                    )
                } else {
                    match self.open_child(name)? {
                        None => Err(crate::error::failure(
                            crate::IoFailureKind::TargetChanged,
                            messages::text("native.selected_changed"),
                        )),
                        Some(child) => {
                            if child.identity()? != stat.identity {
                                Err(crate::error::failure(
                                    crate::IoFailureKind::TargetChanged,
                                    messages::text("native.selected_changed"),
                                ))
                            } else {
                                child.measure_tree_bounded(
                                    root_dir,
                                    context,
                                    depth + 1,
                                    max_depth,
                                    prefix,
                                    logical_bytes,
                                    latest,
                                )
                            }
                        }
                    }
                };
                prefix.pop();
                outcome?;
            }
            Ok(std::ops::ControlFlow::Continue(()))
        })
    }

    fn measure_deep_iterative(
        &self,
        context: &OperationContext,
        current_parts: &mut Vec<std::ffi::OsString>,
        start_identity: FileIdentity,
        logical_bytes: &mut u64,
        latest: &mut Option<u64>,
    ) -> io::Result<()> {
        const MIN_MEASURE_QUEUE_BYTES: usize = 4 * 1024 * 1024;
        struct MeasureDeepSubdir {
            name: std::ffi::OsString,
            identity: FileIdentity,
        }
        struct MeasureDeepFrame {
            pending_subdirs: Vec<MeasureDeepSubdir>,
            pending_cap_bytes: usize,
            name_bytes: usize,
        }

        #[allow(clippy::too_many_arguments)]
        fn open_measure_frame(
            root_dir: &NoFollowDirectory,
            context: &OperationContext,
            current_parts: &[std::ffi::OsString],
            expected_identity: &FileIdentity,
            name_bytes: usize,
            logical_bytes: &mut u64,
            latest: &mut Option<u64>,
            queued_bytes: &mut usize,
            queue_limit: usize,
        ) -> io::Result<MeasureDeepFrame> {
            let Some(dir) = root_dir.reopen_relative_dir(current_parts, context)? else {
                return Err(crate::error::failure(
                    crate::IoFailureKind::TargetChanged,
                    messages::text("native.selected_changed"),
                ));
            };
            if dir.identity()? != *expected_identity {
                return Err(crate::error::failure(
                    crate::IoFailureKind::TargetChanged,
                    messages::text("native.selected_changed"),
                ));
            }
            let mut pending_subdirs: Vec<MeasureDeepSubdir> = Vec::new();
            let mut pending_cap_bytes = 0_usize;
            let list_outcome = dir.for_each_entry(|child_name| {
                context.check()?;
                if is_execution_artifact(Path::new(child_name)) {
                    return Ok(std::ops::ControlFlow::Continue(()));
                }
                let stat = dir.stat_child(child_name)?;
                *latest = match (*latest, stat.modified_unix) {
                    (Some(left), Some(right)) => Some(left.max(right)),
                    (None, value) => value,
                    (value, None) => value,
                };
                if stat.is_file {
                    *logical_bytes = logical_bytes.saturating_add(stat.logical_bytes);
                } else if stat.is_dir {
                    let name_bytes = child_name.len();
                    let projected_cap_bytes = if pending_subdirs.len() == pending_subdirs.capacity()
                    {
                        let next_cap = if pending_subdirs.capacity() == 0 {
                            4
                        } else {
                            pending_subdirs.capacity().saturating_mul(2)
                        };
                        next_cap.saturating_mul(std::mem::size_of::<MeasureDeepSubdir>())
                    } else {
                        pending_cap_bytes
                    };
                    let projected_total = queued_bytes
                        .saturating_sub(pending_cap_bytes)
                        .saturating_add(projected_cap_bytes)
                        .saturating_add(name_bytes);
                    if projected_total > queue_limit {
                        return Err(crate::error::failure(
                            crate::IoFailureKind::Other,
                            "Directory measurement exceeded the configured traversal memory budget.",
                        ));
                    }
                    pending_subdirs.push(MeasureDeepSubdir {
                        name: child_name.to_owned(),
                        identity: stat.identity,
                    });
                    let new_cap_bytes = pending_subdirs
                        .capacity()
                        .saturating_mul(std::mem::size_of::<MeasureDeepSubdir>());
                    *queued_bytes = queued_bytes
                        .saturating_sub(pending_cap_bytes)
                        .saturating_add(new_cap_bytes)
                        .saturating_add(name_bytes);
                    pending_cap_bytes = new_cap_bytes;
                }
                Ok(std::ops::ControlFlow::Continue(()))
            });
            drop(dir);
            list_outcome?;
            pending_subdirs.reverse();
            Ok(MeasureDeepFrame {
                pending_subdirs,
                pending_cap_bytes,
                name_bytes,
            })
        }

        let base_len = current_parts.len();
        let queue_limit = context.budget.output_bytes.max(MIN_MEASURE_QUEUE_BYTES);
        let mut stack: Vec<MeasureDeepFrame> = Vec::new();
        let mut parts_cap_bytes = current_parts
            .capacity()
            .saturating_mul(std::mem::size_of::<std::ffi::OsString>());
        let mut queued_bytes = parts_cap_bytes;
        let first = open_measure_frame(
            self,
            context,
            current_parts,
            &start_identity,
            0,
            logical_bytes,
            latest,
            &mut queued_bytes,
            queue_limit,
        )?;
        let init_stack_cap = 4_usize.saturating_mul(std::mem::size_of::<MeasureDeepFrame>());
        if queued_bytes.saturating_add(init_stack_cap) > queue_limit {
            return Err(crate::error::failure(
                crate::IoFailureKind::Other,
                "Directory measurement exceeded the configured traversal memory budget.",
            ));
        }
        stack.push(first);
        let mut stack_cap_bytes = stack
            .capacity()
            .saturating_mul(std::mem::size_of::<MeasureDeepFrame>());
        queued_bytes = queued_bytes.saturating_add(stack_cap_bytes);
        let outcome: io::Result<()> = (|| {
            while !stack.is_empty() {
                context.check()?;
                let next_sub = {
                    let top = stack.last_mut().expect("non-empty stack");
                    let popped = top.pending_subdirs.pop();
                    if let Some(ref sub) = popped {
                        queued_bytes = queued_bytes.saturating_sub(sub.name.len());
                        if top.pending_subdirs.is_empty() {
                            top.pending_subdirs = Vec::new();
                            queued_bytes = queued_bytes.saturating_sub(top.pending_cap_bytes);
                            top.pending_cap_bytes = 0;
                        }
                    }
                    popped
                };
                if let Some(next_sub) = next_sub {
                    let name_bytes = next_sub.name.len();
                    let projected_stack_cap = if stack.len() == stack.capacity() {
                        let next_cap = if stack.capacity() == 0 {
                            4
                        } else {
                            stack.capacity().saturating_mul(2)
                        };
                        next_cap.saturating_mul(std::mem::size_of::<MeasureDeepFrame>())
                    } else {
                        stack_cap_bytes
                    };
                    let projected_parts_cap = if current_parts.len() == current_parts.capacity() {
                        let next_cap = if current_parts.capacity() == 0 {
                            4
                        } else {
                            current_parts.capacity().saturating_mul(2)
                        };
                        next_cap.saturating_mul(std::mem::size_of::<std::ffi::OsString>())
                    } else {
                        parts_cap_bytes
                    };
                    let projected_total = queued_bytes
                        .saturating_sub(stack_cap_bytes)
                        .saturating_sub(parts_cap_bytes)
                        .saturating_add(projected_stack_cap)
                        .saturating_add(projected_parts_cap)
                        .saturating_add(name_bytes);
                    if projected_total > queue_limit {
                        return Err(crate::error::failure(
                            crate::IoFailureKind::Other,
                            "Directory measurement exceeded the configured traversal memory budget.",
                        ));
                    }
                    if stack.len() == stack.capacity() {
                        stack.reserve(1);
                        let new_stack_cap = stack
                            .capacity()
                            .saturating_mul(std::mem::size_of::<MeasureDeepFrame>());
                        queued_bytes = queued_bytes
                            .saturating_sub(stack_cap_bytes)
                            .saturating_add(new_stack_cap);
                        stack_cap_bytes = new_stack_cap;
                    }
                    current_parts.push(next_sub.name);
                    let new_parts_cap = current_parts
                        .capacity()
                        .saturating_mul(std::mem::size_of::<std::ffi::OsString>());
                    queued_bytes = queued_bytes
                        .saturating_sub(parts_cap_bytes)
                        .saturating_add(new_parts_cap)
                        .saturating_add(name_bytes);
                    parts_cap_bytes = new_parts_cap;
                    let child = open_measure_frame(
                        self,
                        context,
                        current_parts,
                        &next_sub.identity,
                        name_bytes,
                        logical_bytes,
                        latest,
                        &mut queued_bytes,
                        queue_limit,
                    )?;
                    stack.push(child);
                    continue;
                }
                let frame = stack.pop().expect("non-empty stack");
                // Only refund buffers actually released (the popped OsString and dropped pending Vec);
                // keep `stack` and `current_parts` backing capacities charged until traversal exits.
                queued_bytes = queued_bytes
                    .saturating_sub(frame.name_bytes)
                    .saturating_sub(frame.pending_cap_bytes);
                if !stack.is_empty() {
                    current_parts.pop();
                }
            }
            Ok(())
        })();
        current_parts.truncate(base_len);
        outcome
    }
}

/// Capture metadata for the entry itself, preserving symbolic-link selection semantics.
pub fn read_identity(path: &Path) -> io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        identity_from_metadata(&fs::symlink_metadata(path)?)
    }
    #[cfg(windows)]
    {
        windows::identify(path)
    }
}

/// Run a synchronous domain operation against the selected directory, captured atomically.
///
/// The callback must set its child process's working directory to the first path and use the
/// second path as its directory argument. Both are valid only during the callback; no worker
/// may outlive it. Remaining contents are restored without replacing a concurrently created
/// original name. A missing selection returns `None`; identity changes never run the callback.
/// Nested mounts, unreadable directories and reserved execution artifacts are rejected before
/// dispatch. Domain commands must still respect the captured subtree during concurrent changes.
#[cfg(target_os = "linux")]
pub fn with_captured_directory<T>(
    path: &Path,
    parent_identity: &FileIdentity,
    identity: &FileIdentity,
    context: &OperationContext,
    action: impl FnOnce(&Path, &Path) -> T,
) -> io::Result<Option<T>> {
    if is_execution_artifact(path) {
        return Err(crate::error::failure(
            crate::IoFailureKind::BoundaryViolation,
            messages::text("native.artifact_new_operation"),
        ));
    }
    unix::with_directory(path, parent_identity, identity, context, action)
}

/// Capture the platform's stable identity from already observed metadata.
#[cfg(unix)]
pub fn identity_from_metadata(metadata: &fs::Metadata) -> io::Result<FileIdentity> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Ok(FileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
            high: 0,
            birth: metadata
                .created()
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .and_then(|duration| u64::try_from(duration.as_nanos()).ok()),
        })
    }
}

/// Observable effects, including effects before a context or failure.
#[derive(Debug, Default)]
pub struct Removal {
    /// Whether the original selected object was already absent before execution.
    pub already_absent: bool,
    /// Number of removed entries; an interrupted subtree can have nonzero effects.
    pub removed_entries: usize,
    /// Logical bytes of ordinary files actually removed; an estimate of reclaimed space.
    pub reclaimed_estimate: u64,
    /// Failure after any recorded effects. The caller must not replay the whole item blindly.
    pub error: Option<io::Error>,
}

/// Remove an identity-bound selection within one verified root.
///
/// The relative selection may contain only normal components. The root itself is not a
/// removable selection. Exclusions apply to the original relative names throughout execution.
/// An exact file root is represented by its verified parent and one relative filename.
pub fn remove_selected(
    root: &Path,
    root_identity: &FileIdentity,
    relative: &Path,
    identity: &FileIdentity,
    excluded: &dyn Fn(&Path) -> bool,
    context: &OperationContext,
) -> Removal {
    let mut result = Removal::default();
    if is_execution_artifact(root) || is_execution_artifact(relative) {
        result.error = Some(crate::error::failure(
            crate::IoFailureKind::BoundaryViolation,
            messages::text("native.artifact_cleanup"),
        ));
        return result;
    }
    let excluded = |path: &Path| is_execution_artifact(path) || excluded(path);
    #[cfg(unix)]
    let deletion = unix::remove(
        root,
        root_identity,
        relative,
        identity,
        &excluded,
        context,
        &mut result,
    );
    #[cfg(windows)]
    let deletion = windows::remove(
        root,
        root_identity,
        relative,
        identity,
        &excluded,
        context,
        &mut result,
    );
    if let Err(error) = deletion {
        result.error = Some(error);
    }
    result
}

/// Remove an already bound Go module-cache directory with dynamic descendant capture.
/// This does not change directory modes or invoke Go. Read-only owned module directories
/// require the caller's dedicated user-namespace worker or actual host authorization.
#[cfg(target_os = "linux")]
pub fn remove_go_directory(
    binding: &spaceprune_contracts::cache::DirectoryBinding,
    context: &OperationContext,
) -> Removal {
    let mut result = Removal::default();
    let removal = (|| {
        let path = binding
            .path
            .to_path_buf()
            .filter(|path| path.is_absolute())
            .ok_or_else(|| io::Error::other(messages::text("linux.go_invalid_binding")))?;
        if is_execution_artifact(&path) {
            return Err(crate::error::failure(
                crate::IoFailureKind::BoundaryViolation,
                messages::text("native.artifact_cleanup"),
            ));
        }
        unix::remove_go_directory(
            &path,
            &binding.parent_identity,
            &binding.identity,
            context,
            &mut result,
        )
    })();
    if let Err(error) = removal {
        result.error = Some(
            if result.removed_entries > 0 && !crate::error::has_effects(&error) {
                crate::error::failure_after_effects(
                    crate::error::classify(&error).kind,
                    error.to_string(),
                    &error,
                )
            } else {
                error
            },
        );
    }
    result
}
