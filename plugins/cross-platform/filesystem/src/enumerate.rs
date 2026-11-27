//! Filesystem enumerate responsibilities.

use super::*;
use spaceprune_access::filesystem::{FileIdentity, NoFollowDirectory, NoFollowRoot};
use std::{
    ffi::{OsStr, OsString},
    ops::ControlFlow,
};

// Each recursive level holds one directory descriptor plus one listing descriptor; capping
// recursion at 8 keeps peak descriptors <= 19 even under tight soft limits (e.g. 64).
const MAX_SELECTION_RECURSION_DEPTH: usize = 8;

pub(super) struct ScanRoot<'a> {
    pub(super) path: &'a Path,
    pub(super) index: usize,
    pub(super) opened: &'a NoFollowRoot,
}

#[derive(Debug, Clone)]
pub(super) struct SelectedCandidate {
    pub(super) path: PathBuf,
    pub(super) identity: FileIdentity,
}

struct CollapseFrame {
    deferred_bytes: usize,
    overflowed: bool,
}

pub(super) struct SelectionBudget {
    max_bytes: usize,
    issue_bytes: usize,
    issue_count: usize,
    path_bytes: usize,
    frames: Vec<CollapseFrame>,
    pub(super) exceeded: bool,
}
impl SelectionBudget {
    pub(super) fn from_context(context: &OperationContext, base_bytes: usize) -> Self {
        let max_bytes = context.budget.output_bytes;
        Self {
            max_bytes,
            issue_bytes: base_bytes,
            issue_count: 0,
            path_bytes: 0,
            frames: Vec::new(),
            exceeded: base_bytes > max_bytes,
        }
    }
    fn active_deferred_bytes(&self) -> usize {
        self.frames.iter().fold(0_usize, |acc, frame| {
            acc.saturating_add(frame.deferred_bytes)
        })
    }
    fn estimate_path_bytes(path: &Path) -> usize {
        // Conservative lower bound covering id, location, name, opaque path + native-path units.
        let path_bytes = path.as_os_str().len().saturating_mul(3);
        160_usize.saturating_add(path_bytes)
    }
    fn charge_path(&mut self, path: &Path) -> bool {
        let cost = Self::estimate_path_bytes(path);
        if let Some(frame) = self.frames.last_mut() {
            frame.deferred_bytes = frame.deferred_bytes.saturating_add(cost);
            let total = self
                .issue_bytes
                .saturating_add(self.path_bytes)
                .saturating_add(self.active_deferred_bytes());
            if total > self.max_bytes {
                self.frames.last_mut().expect("active frame").overflowed = true;
            }
            self.frames.last().is_some_and(|frame| frame.overflowed)
        } else {
            self.path_bytes = self.path_bytes.saturating_add(cost);
            if self.issue_bytes.saturating_add(self.path_bytes) > self.max_bytes {
                self.exceeded = true;
            }
            self.exceeded
        }
    }
    pub(super) fn charge_issue(&mut self, issue: &HandlerIssue) -> bool {
        let separator = usize::from(self.issue_count > 0);
        let len = serde_json::to_vec(issue).map_or(128, |bytes| bytes.len());
        self.issue_bytes = self
            .issue_bytes
            .saturating_add(separator)
            .saturating_add(len);
        self.issue_count += 1;
        if self.issue_bytes.saturating_add(self.path_bytes) > self.max_bytes {
            self.exceeded = true;
        } else if !self.frames.is_empty()
            && self
                .issue_bytes
                .saturating_add(self.path_bytes)
                .saturating_add(self.active_deferred_bytes())
                > self.max_bytes
            && let Some(frame) = self.frames.last_mut()
        {
            frame.overflowed = true;
        }
        self.exceeded
    }
    fn enter_collapsible(&mut self) {
        self.frames.push(CollapseFrame {
            deferred_bytes: 0,
            overflowed: false,
        });
    }
    fn current_overflowed(&self) -> bool {
        self.frames.last().is_some_and(|frame| frame.overflowed)
    }
    fn collapse_frame(&mut self, dir_path: &Path, already_seen: &BTreeSet<PathBuf>) {
        let _ = self.frames.pop();
        if !already_seen.contains(dir_path) {
            self.charge_path(dir_path);
        }
    }
    fn discard_frame(&mut self) {
        let _ = self.frames.pop();
    }
    fn commit_frame(&mut self) {
        let Some(frame) = self.frames.pop() else {
            return;
        };
        if frame.overflowed {
            // A non-collapsing directory propagates `contains_excluded = true` to every ancestor,
            // so none of its ancestors can collapse these entries away either.
            self.exceeded = true;
            return;
        }
        if let Some(parent) = self.frames.last_mut() {
            parent.deferred_bytes = parent.deferred_bytes.saturating_add(frame.deferred_bytes);
            if self
                .issue_bytes
                .saturating_add(self.path_bytes)
                .saturating_add(self.active_deferred_bytes())
                > self.max_bytes
            {
                self.frames.last_mut().expect("parent frame").overflowed = true;
            }
        } else {
            self.path_bytes = self.path_bytes.saturating_add(frame.deferred_bytes);
            if self.issue_bytes.saturating_add(self.path_bytes) > self.max_bytes {
                self.exceeded = true;
            }
        }
    }
}

fn push_issue(issues: &mut Vec<HandlerIssue>, issue: HandlerIssue, budget: &mut SelectionBudget) {
    budget.charge_issue(&issue);
    issues.push(issue);
}

fn binding_replaced_issue(path: &Path) -> HandlerIssue {
    let error = spaceprune_access::error::failure(
        spaceprune_access::IoFailureKind::TargetChanged,
        spaceprune_plugin_api::messages::text("filesystem.rebind_replaced"),
    );
    HandlerIssue {
        code: None,
        level: IssueLevel::Error,
        message: error.to_string(),
        location: Some(path.to_string_lossy().into_owned()),
        io_failure: Some(spaceprune_access::error::classify(&error)),
    }
}

/// Saved one-shot selections enumerate only their observed objects; a bound directory retains
/// its declared subtree semantics without admitting neighboring objects from a broader glob.
#[allow(clippy::too_many_arguments)]
pub(super) fn collect_selection(
    root: &Path,
    opened: &NoFollowRoot,
    declaration: &RootOptions,
    matcher: &RootMatcher,
    options: &Options,
    issues: &mut Vec<HandlerIssue>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
) -> Vec<SelectedCandidate> {
    if context.is_stopped() || budget.exceeded {
        return Vec::new();
    }
    if declaration.bindings.is_empty()
        || declaration
            .bindings
            .iter()
            .any(|binding| binding.relative.is_empty())
    {
        return collect_root(
            root,
            opened,
            matcher,
            options,
            issues,
            context,
            budget,
            already_seen,
        );
    }
    let NoFollowRoot::Directory(root_dir, _) = opened else {
        return Vec::new();
    };
    let mut candidates = Vec::new();
    let mut visited_bindings = BTreeSet::new();
    let mut root_seen = BTreeSet::new();
    for binding in &declaration.bindings {
        if context.is_stopped() || budget.exceeded {
            break;
        }
        if !visited_bindings.insert(binding.relative.clone()) {
            continue;
        }
        let Some((last, parents)) = binding.relative.split_last() else {
            continue;
        };
        let mut cursor_path = root.to_path_buf();
        let mut owned_dir: Option<NoFollowDirectory> = None;
        let mut reachable = true;
        let mut prefix: Vec<OsString> = Vec::with_capacity(binding.relative.len());
        for part in parents {
            if context.is_stopped() {
                reachable = false;
                break;
            }
            cursor_path.push(part);
            prefix.push(OsString::from(part));
            let current = owned_dir.as_ref().unwrap_or(root_dir);
            match current.open_child_traverse(OsStr::new(part)) {
                Ok(Some(next)) => owned_dir = Some(next),
                Ok(None) => {
                    push_issue(issues, binding_replaced_issue(&cursor_path), budget);
                    reachable = false;
                    break;
                }
                Err(error) => {
                    push_issue(
                        issues,
                        warning(
                            &cursor_path,
                            spaceprune_plugin_api::messages::message(
                                "filesystem.read_metadata",
                                &[("error", (error).to_string())],
                            ),
                            &error,
                        ),
                        budget,
                    );
                    reachable = false;
                    break;
                }
            }
        }
        if !reachable || context.is_stopped() || budget.exceeded {
            continue;
        }
        let target = cursor_path.join(last);
        let collected = {
            let parent = owned_dir.as_ref().unwrap_or(root_dir);
            collect_path(
                parent,
                OsStr::new(last),
                &target,
                root,
                root_dir,
                false,
                matcher,
                options,
                issues,
                context,
                budget,
                already_seen,
                &root_seen,
                Some(&binding.identity),
                0,
                &mut prefix,
            )
        };
        drop(owned_dir);
        for candidate in &collected.candidates {
            root_seen.insert(candidate.path.clone());
        }
        candidates.extend(collected.candidates);
        if budget.exceeded {
            break;
        }
    }
    candidates
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_root(
    root: &Path,
    opened: &NoFollowRoot,
    matcher: &RootMatcher,
    options: &Options,
    issues: &mut Vec<HandlerIssue>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
) -> Vec<SelectedCandidate> {
    if context.is_stopped() || budget.exceeded {
        return Vec::new();
    }
    if spaceprune_access::filesystem::is_execution_artifact(root) {
        return Vec::new();
    }
    let dir = match opened {
        NoFollowRoot::Directory(dir, _) => dir,
        NoFollowRoot::NonDirectory { stat, .. } => {
            let relative = root
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("."));
            return if options.files && matcher.included(&relative) && !matcher.excluded(&relative) {
                if already_seen.contains(root) {
                    return Vec::new();
                }
                if budget.charge_path(root) {
                    return Vec::new();
                }
                vec![SelectedCandidate {
                    path: root.to_path_buf(),
                    identity: stat.identity.clone(),
                }]
            } else {
                Vec::new()
            };
        }
    };

    let mut candidates = Vec::new();
    let root_seen = BTreeSet::new();
    let mut prefix = Vec::new();
    let list_result = dir.for_each_entry(|name| {
        if context.is_stopped() || budget.exceeded {
            return Ok(ControlFlow::Break(()));
        }
        let child_path = root.join(name);
        let collected = collect_path(
            dir,
            name,
            &child_path,
            root,
            dir,
            false,
            matcher,
            options,
            issues,
            context,
            budget,
            already_seen,
            &root_seen,
            None,
            0,
            &mut prefix,
        );
        if budget.exceeded {
            return Ok(ControlFlow::Break(()));
        }
        candidates.extend(collected.candidates);
        Ok(ControlFlow::Continue(()))
    });
    if let Err(error) = list_result {
        push_issue(
            issues,
            warning(
                root,
                spaceprune_plugin_api::messages::message(
                    "filesystem.read_directory",
                    &[("error", (error).to_string())],
                ),
                &error,
            ),
            budget,
        );
    }
    candidates
}

#[allow(clippy::too_many_arguments)]
fn collect_path(
    parent: &NoFollowDirectory,
    name: &OsStr,
    path: &Path,
    root: &Path,
    root_dir: &NoFollowDirectory,
    inherited_include: bool,
    matcher: &RootMatcher,
    options: &Options,
    issues: &mut Vec<HandlerIssue>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
    root_seen: &BTreeSet<PathBuf>,
    expected_identity: Option<&FileIdentity>,
    depth: usize,
    prefix: &mut Vec<OsString>,
) -> Collected {
    if spaceprune_access::filesystem::is_execution_artifact(path) {
        return Collected {
            candidates: Vec::new(),
            contains_excluded: true,
        };
    }
    if context.is_stopped() || budget.exceeded {
        return Collected::default();
    }
    let relative = path.strip_prefix(root).unwrap_or(path);
    if matcher.excluded(relative) {
        return Collected {
            candidates: Vec::new(),
            contains_excluded: true,
        };
    }
    let included = inherited_include || matcher.included(relative);
    // Stat first using attribute-only handle access so unrelated unreadable directories never
    // request listing permissions or emit spurious access-denied warnings.
    let stat = match parent.stat_child(name) {
        Ok(stat) => stat,
        Err(error) => {
            push_issue(
                issues,
                warning(
                    path,
                    spaceprune_plugin_api::messages::message(
                        "filesystem.read_metadata",
                        &[("error", (error).to_string())],
                    ),
                    &error,
                ),
                budget,
            );
            return Collected {
                candidates: Vec::new(),
                contains_excluded: included,
            };
        }
    };
    if let Some(expected) = expected_identity
        && stat.identity != *expected
    {
        push_issue(issues, binding_replaced_issue(path), budget);
        return Collected {
            candidates: Vec::new(),
            contains_excluded: true,
        };
    }
    let is_seen =
        |candidate: &Path| already_seen.contains(candidate) || root_seen.contains(candidate);
    if !stat.is_dir {
        if included && options.files && !is_seen(path) {
            if budget.charge_path(path) {
                return Collected::default();
            }
            return Collected {
                candidates: vec![SelectedCandidate {
                    path: path.to_path_buf(),
                    identity: stat.identity,
                }],
                contains_excluded: false,
            };
        }
        return Collected::default();
    }
    if matcher.direct_children {
        if included && options.directories && !is_seen(path) {
            if budget.charge_path(path) {
                return Collected::default();
            }
            return Collected {
                candidates: vec![SelectedCandidate {
                    path: path.to_path_buf(),
                    identity: stat.identity,
                }],
                contains_excluded: false,
            };
        }
        return Collected::default();
    }
    if !included && !matcher.recursive {
        return Collected::default();
    }
    if !included && !matcher.may_contain_match(relative) {
        return Collected::default();
    }
    if included && options.directories && !matcher.has_excludes {
        if is_seen(path) || budget.charge_path(path) {
            return Collected::default();
        }
        return Collected {
            candidates: vec![SelectedCandidate {
                path: path.to_path_buf(),
                identity: stat.identity,
            }],
            contains_excluded: false,
        };
    }

    // Beyond MAX_SELECTION_RECURSION_DEPTH, switch to handle-free iterative post-order traversal
    // so arbitrarily deep trees hold only O(1) transient handles below this cutoff (closed before
    // descending) while preserving exact post-order directory collapsing at every depth.
    if depth + 1 >= MAX_SELECTION_RECURSION_DEPTH {
        let mut start_parts = prefix.clone();
        start_parts.push(name.to_owned());
        return collect_deep_iterative(
            root_dir,
            root,
            start_parts,
            path.to_path_buf(),
            stat.identity,
            included,
            expected_identity.is_some(),
            matcher,
            options,
            issues,
            context,
            budget,
            already_seen,
            root_seen,
        );
    }

    let dir = match parent.open_child(name) {
        Ok(Some(dir)) => {
            if dir.identity().ok().as_ref() != Some(&stat.identity) {
                let issue = if expected_identity.is_some() {
                    binding_replaced_issue(path)
                } else {
                    let error = spaceprune_access::error::failure(
                        spaceprune_access::IoFailureKind::TargetChanged,
                        spaceprune_plugin_api::messages::text(
                            "filesystem.changed_during_measurement",
                        ),
                    );
                    warning(
                        path,
                        spaceprune_plugin_api::messages::message(
                            "filesystem.read_directory",
                            &[("error", (error).to_string())],
                        ),
                        &error,
                    )
                };
                push_issue(issues, issue, budget);
                return Collected {
                    candidates: Vec::new(),
                    contains_excluded: true,
                };
            }
            dir
        }
        Ok(None) => {
            let issue = if expected_identity.is_some() {
                binding_replaced_issue(path)
            } else {
                let error = spaceprune_access::error::failure(
                    spaceprune_access::IoFailureKind::TargetChanged,
                    spaceprune_plugin_api::messages::text("filesystem.changed_during_measurement"),
                );
                warning(
                    path,
                    spaceprune_plugin_api::messages::message(
                        "filesystem.read_directory",
                        &[("error", (error).to_string())],
                    ),
                    &error,
                )
            };
            push_issue(issues, issue, budget);
            return Collected {
                candidates: Vec::new(),
                contains_excluded: true,
            };
        }
        Err(error) => {
            push_issue(
                issues,
                warning(
                    path,
                    spaceprune_plugin_api::messages::message(
                        "filesystem.read_directory",
                        &[("error", (error).to_string())],
                    ),
                    &error,
                ),
                budget,
            );
            return Collected {
                candidates: Vec::new(),
                contains_excluded: included,
            };
        }
    };

    prefix.push(name.to_owned());
    let collapsible = included && options.directories;
    if collapsible {
        budget.enter_collapsible();
    }
    let mut children = Vec::new();
    let mut contains_excluded = false;
    let list_result = dir.for_each_entry(|child_name| {
        if context.is_stopped() || budget.exceeded {
            return Ok(ControlFlow::Break(()));
        }
        let child_path = path.join(child_name);
        let child = collect_path(
            &dir,
            child_name,
            &child_path,
            root,
            root_dir,
            included,
            matcher,
            options,
            issues,
            context,
            budget,
            already_seen,
            root_seen,
            None,
            depth + 1,
            prefix,
        );
        contains_excluded |= child.contains_excluded;
        if collapsible {
            if budget.current_overflowed() {
                children.clear();
                if contains_excluded {
                    budget.exceeded = true;
                    return Ok(ControlFlow::Break(()));
                }
            } else {
                children.extend(child.candidates);
            }
        } else {
            children.extend(child.candidates);
        }
        Ok(ControlFlow::Continue(()))
    });
    prefix.pop();
    if let Err(error) = list_result {
        contains_excluded |= included;
        push_issue(
            issues,
            warning(
                path,
                spaceprune_plugin_api::messages::message(
                    "filesystem.read_directory",
                    &[("error", (error).to_string())],
                ),
                &error,
            ),
            budget,
        );
    }
    finalize_dir_collection(
        path,
        stat.identity,
        collapsible,
        contains_excluded,
        children,
        context,
        budget,
        already_seen,
        root_seen,
    )
}

#[allow(clippy::too_many_arguments)]
fn finalize_dir_collection(
    path: &Path,
    dir_identity: FileIdentity,
    collapsible: bool,
    contains_excluded: bool,
    children: Vec<SelectedCandidate>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
    root_seen: &BTreeSet<PathBuf>,
) -> Collected {
    // Never collapse a partially enumerated directory into a whole-directory candidate when
    // stopped or over budget, as unvisited entries might match an exclude rule.
    if budget.exceeded || context.is_stopped() {
        if collapsible {
            budget.discard_frame();
        }
        return Collected {
            candidates: Vec::new(),
            contains_excluded: true,
        };
    }
    if collapsible {
        let is_seen =
            |candidate: &Path| already_seen.contains(candidate) || root_seen.contains(candidate);
        if !contains_excluded {
            let seen_already = is_seen(path);
            if seen_already {
                budget.discard_frame();
            } else {
                budget.collapse_frame(path, already_seen);
            }
            Collected {
                candidates: if seen_already || budget.current_overflowed() || budget.exceeded {
                    Vec::new()
                } else {
                    vec![SelectedCandidate {
                        path: path.to_path_buf(),
                        identity: dir_identity,
                    }]
                },
                contains_excluded: false,
            }
        } else {
            budget.commit_frame();
            if budget.exceeded {
                Collected {
                    candidates: Vec::new(),
                    contains_excluded: true,
                }
            } else {
                Collected {
                    candidates: children,
                    contains_excluded: true,
                }
            }
        }
    } else {
        Collected {
            candidates: children,
            contains_excluded,
        }
    }
}

struct DeepSubdir {
    name: OsString,
    identity: FileIdentity,
    included: bool,
}

struct DeepFrame {
    identity: FileIdentity,
    collapsible: bool,
    contains_excluded: bool,
    children: Vec<SelectedCandidate>,
    pending_subdirs: Vec<DeepSubdir>,
    pending_cap_bytes: usize,
    name_bytes: usize,
}

const MIN_DEEP_QUEUE_BYTES: usize = 4 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
fn collect_deep_iterative(
    root_dir: &NoFollowDirectory,
    root: &Path,
    start_parts: Vec<OsString>,
    start_path: PathBuf,
    start_identity: FileIdentity,
    start_included: bool,
    start_is_binding: bool,
    matcher: &RootMatcher,
    options: &Options,
    issues: &mut Vec<HandlerIssue>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
    root_seen: &BTreeSet<PathBuf>,
) -> Collected {
    let mut current_parts = start_parts;
    let mut current_path = start_path;
    let queue_limit = context.budget.output_bytes.max(MIN_DEEP_QUEUE_BYTES);
    let mut stack: Vec<DeepFrame> = Vec::new();
    let mut parts_cap_bytes = current_parts
        .capacity()
        .saturating_mul(std::mem::size_of::<OsString>());
    let mut path_cap_bytes = current_path.capacity();
    let mut queued_bytes = parts_cap_bytes.saturating_add(path_cap_bytes);
    let Some(first) = open_deep_frame(
        root_dir,
        root,
        &current_parts,
        &current_path,
        start_identity,
        start_included,
        start_is_binding,
        0,
        matcher,
        options,
        issues,
        context,
        budget,
        already_seen,
        root_seen,
        &mut queued_bytes,
        queue_limit,
    ) else {
        return Collected {
            candidates: Vec::new(),
            contains_excluded: start_included || start_is_binding,
        };
    };
    let init_stack_cap = 4_usize.saturating_mul(std::mem::size_of::<DeepFrame>());
    if queued_bytes.saturating_add(init_stack_cap) > queue_limit {
        if first.collapsible {
            budget.discard_frame();
        }
        budget.exceeded = true;
        return Collected {
            candidates: Vec::new(),
            contains_excluded: true,
        };
    }
    stack.push(first);
    let mut stack_cap_bytes = stack
        .capacity()
        .saturating_mul(std::mem::size_of::<DeepFrame>());
    queued_bytes = queued_bytes.saturating_add(stack_cap_bytes);

    let mut final_result = Collected::default();
    while !stack.is_empty() {
        if context.is_stopped() || budget.exceeded {
            while let Some(ancestor) = stack.pop() {
                if ancestor.collapsible {
                    budget.discard_frame();
                }
            }
            return Collected {
                candidates: Vec::new(),
                contains_excluded: true,
            };
        }
        let next_sub = {
            let top = stack.last_mut().expect("non-empty stack");
            let popped = top.pending_subdirs.pop();
            if let Some(ref sub) = popped {
                // Only the popped OsString buffer is freed here; keep charging the parent's
                // Vec backing capacity until it empties and is explicitly released.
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
                next_cap.saturating_mul(std::mem::size_of::<DeepFrame>())
            } else {
                stack_cap_bytes
            };
            let projected_parts_cap = if current_parts.len() == current_parts.capacity() {
                let next_cap = if current_parts.capacity() == 0 {
                    4
                } else {
                    current_parts.capacity().saturating_mul(2)
                };
                next_cap.saturating_mul(std::mem::size_of::<OsString>())
            } else {
                parts_cap_bytes
            };
            let needed_path_len = current_path
                .as_os_str()
                .len()
                .saturating_add(name_bytes)
                .saturating_add(1);
            let projected_path_cap = if needed_path_len > current_path.capacity() {
                needed_path_len.max(current_path.capacity().saturating_mul(2))
            } else {
                path_cap_bytes
            };
            let projected_total = queued_bytes
                .saturating_sub(stack_cap_bytes)
                .saturating_sub(parts_cap_bytes)
                .saturating_sub(path_cap_bytes)
                .saturating_add(projected_stack_cap)
                .saturating_add(projected_parts_cap)
                .saturating_add(projected_path_cap)
                .saturating_add(name_bytes);
            if projected_total > queue_limit {
                budget.exceeded = true;
                continue;
            }
            if stack.len() == stack.capacity() {
                stack.reserve(1);
                let new_stack_cap = stack
                    .capacity()
                    .saturating_mul(std::mem::size_of::<DeepFrame>());
                queued_bytes = queued_bytes
                    .saturating_sub(stack_cap_bytes)
                    .saturating_add(new_stack_cap);
                stack_cap_bytes = new_stack_cap;
            }
            current_path.push(&next_sub.name);
            current_parts.push(next_sub.name);
            let new_parts_cap = current_parts
                .capacity()
                .saturating_mul(std::mem::size_of::<OsString>());
            let new_path_cap = current_path.capacity();
            queued_bytes = queued_bytes
                .saturating_sub(parts_cap_bytes)
                .saturating_sub(path_cap_bytes)
                .saturating_add(new_parts_cap)
                .saturating_add(new_path_cap)
                .saturating_add(name_bytes);
            parts_cap_bytes = new_parts_cap;
            path_cap_bytes = new_path_cap;
            if let Some(child_frame) = open_deep_frame(
                root_dir,
                root,
                &current_parts,
                &current_path,
                next_sub.identity,
                next_sub.included,
                false,
                name_bytes,
                matcher,
                options,
                issues,
                context,
                budget,
                already_seen,
                root_seen,
                &mut queued_bytes,
                queue_limit,
            ) {
                stack.push(child_frame);
            } else {
                queued_bytes = queued_bytes.saturating_sub(name_bytes);
                current_parts.pop();
                current_path.pop();
                if let Some(parent) = stack.last_mut() {
                    parent.contains_excluded |= next_sub.included;
                    if parent.collapsible && budget.current_overflowed() && parent.contains_excluded
                    {
                        parent.children.clear();
                        budget.exceeded = true;
                    }
                }
            }
            continue;
        }
        let frame = stack.pop().expect("non-empty stack");
        // Only refund buffers actually released (the popped OsString and dropped pending Vec);
        // keep `stack`, `current_parts`, and `current_path` backing capacities charged until exit.
        queued_bytes = queued_bytes
            .saturating_sub(frame.name_bytes)
            .saturating_sub(frame.pending_cap_bytes);
        let completed = finalize_dir_collection(
            &current_path,
            frame.identity,
            frame.collapsible,
            frame.contains_excluded,
            frame.children,
            context,
            budget,
            already_seen,
            root_seen,
        );
        if let Some(parent) = stack.last_mut() {
            current_parts.pop();
            current_path.pop();
            parent.contains_excluded |= completed.contains_excluded;
            if parent.collapsible {
                if budget.current_overflowed() {
                    parent.children.clear();
                    if parent.contains_excluded {
                        budget.exceeded = true;
                    }
                } else {
                    parent.children.extend(completed.candidates);
                }
            } else {
                parent.children.extend(completed.candidates);
            }
        } else {
            final_result = completed;
        }
    }
    final_result
}

#[allow(clippy::too_many_arguments)]
fn open_deep_frame(
    root_dir: &NoFollowDirectory,
    root: &Path,
    relative_parts: &[OsString],
    path: &Path,
    expected_identity: FileIdentity,
    included: bool,
    is_binding: bool,
    name_bytes: usize,
    matcher: &RootMatcher,
    options: &Options,
    issues: &mut Vec<HandlerIssue>,
    context: &OperationContext,
    budget: &mut SelectionBudget,
    already_seen: &BTreeSet<PathBuf>,
    root_seen: &BTreeSet<PathBuf>,
    queued_bytes: &mut usize,
    queue_limit: usize,
) -> Option<DeepFrame> {
    let dir = match root_dir.reopen_relative_dir(relative_parts, context) {
        Ok(Some(dir)) if dir.identity().ok().as_ref() == Some(&expected_identity) => dir,
        Ok(_) => {
            let issue = if is_binding {
                binding_replaced_issue(path)
            } else {
                let error = spaceprune_access::error::failure(
                    spaceprune_access::IoFailureKind::TargetChanged,
                    spaceprune_plugin_api::messages::text("filesystem.changed_during_measurement"),
                );
                warning(
                    path,
                    spaceprune_plugin_api::messages::message(
                        "filesystem.read_directory",
                        &[("error", (error).to_string())],
                    ),
                    &error,
                )
            };
            push_issue(issues, issue, budget);
            return None;
        }
        Err(_) if context.is_stopped() => return None,
        Err(error) => {
            push_issue(
                issues,
                warning(
                    path,
                    spaceprune_plugin_api::messages::message(
                        "filesystem.read_directory",
                        &[("error", (error).to_string())],
                    ),
                    &error,
                ),
                budget,
            );
            return None;
        }
    };

    let collapsible = included && options.directories;
    if collapsible {
        budget.enter_collapsible();
    }
    let mut children = Vec::new();
    let mut pending_subdirs: Vec<DeepSubdir> = Vec::new();
    let mut pending_cap_bytes = 0_usize;
    let mut contains_excluded = false;
    let is_seen =
        |candidate: &Path| already_seen.contains(candidate) || root_seen.contains(candidate);
    let list_result = dir.for_each_entry(|child_name| {
        if context.is_stopped() || budget.exceeded {
            return Ok(ControlFlow::Break(()));
        }
        let child_path = path.join(child_name);
        if spaceprune_access::filesystem::is_execution_artifact(&child_path) {
            contains_excluded = true;
            if collapsible && budget.current_overflowed() {
                children.clear();
                budget.exceeded = true;
                return Ok(ControlFlow::Break(()));
            }
            return Ok(ControlFlow::Continue(()));
        }
        let child_relative = child_path.strip_prefix(root).unwrap_or(&child_path);
        if matcher.excluded(child_relative) {
            contains_excluded = true;
            if collapsible && budget.current_overflowed() {
                children.clear();
                budget.exceeded = true;
                return Ok(ControlFlow::Break(()));
            }
            return Ok(ControlFlow::Continue(()));
        }
        let child_included = included || matcher.included(child_relative);
        let stat = match dir.stat_child(child_name) {
            Ok(stat) => stat,
            Err(error) => {
                contains_excluded |= child_included;
                push_issue(
                    issues,
                    warning(
                        &child_path,
                        spaceprune_plugin_api::messages::message(
                            "filesystem.read_metadata",
                            &[("error", (error).to_string())],
                        ),
                        &error,
                    ),
                    budget,
                );
                return Ok(ControlFlow::Continue(()));
            }
        };
        if !stat.is_dir {
            if child_included && options.files && !is_seen(&child_path) {
                if budget.charge_path(&child_path) {
                    if collapsible {
                        children.clear();
                        if contains_excluded {
                            budget.exceeded = true;
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                } else if !collapsible || !budget.current_overflowed() {
                    children.push(SelectedCandidate {
                        path: child_path,
                        identity: stat.identity,
                    });
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        if matcher.direct_children {
            if child_included && options.directories && !is_seen(&child_path) {
                if budget.charge_path(&child_path) {
                    if collapsible {
                        children.clear();
                        if contains_excluded {
                            budget.exceeded = true;
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                } else if !collapsible || !budget.current_overflowed() {
                    children.push(SelectedCandidate {
                        path: child_path,
                        identity: stat.identity,
                    });
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        if !child_included && (!matcher.recursive || !matcher.may_contain_match(child_relative)) {
            return Ok(ControlFlow::Continue(()));
        }
        if child_included && options.directories && !matcher.has_excludes {
            if !is_seen(&child_path) {
                if budget.charge_path(&child_path) {
                    if collapsible {
                        children.clear();
                        if contains_excluded {
                            budget.exceeded = true;
                            return Ok(ControlFlow::Break(()));
                        }
                    }
                } else if !collapsible || !budget.current_overflowed() {
                    children.push(SelectedCandidate {
                        path: child_path,
                        identity: stat.identity,
                    });
                }
            }
            return Ok(ControlFlow::Continue(()));
        }
        let name_bytes = child_name.len();
        let projected_cap_bytes = if pending_subdirs.len() == pending_subdirs.capacity() {
            let next_cap = if pending_subdirs.capacity() == 0 {
                4
            } else {
                pending_subdirs.capacity().saturating_mul(2)
            };
            next_cap.saturating_mul(std::mem::size_of::<DeepSubdir>())
        } else {
            pending_cap_bytes
        };
        let projected_total = queued_bytes
            .saturating_sub(pending_cap_bytes)
            .saturating_add(projected_cap_bytes)
            .saturating_add(name_bytes);
        if projected_total > queue_limit {
            budget.exceeded = true;
            return Ok(ControlFlow::Break(()));
        }
        pending_subdirs.push(DeepSubdir {
            name: child_name.to_owned(),
            identity: stat.identity,
            included: child_included,
        });
        let new_cap_bytes = pending_subdirs
            .capacity()
            .saturating_mul(std::mem::size_of::<DeepSubdir>());
        *queued_bytes = queued_bytes
            .saturating_sub(pending_cap_bytes)
            .saturating_add(new_cap_bytes)
            .saturating_add(name_bytes);
        pending_cap_bytes = new_cap_bytes;
        Ok(ControlFlow::Continue(()))
    });
    // Explicitly close both the directory handle and listing handle before descending.
    drop(dir);
    if let Err(error) = list_result {
        contains_excluded |= included;
        push_issue(
            issues,
            warning(
                path,
                spaceprune_plugin_api::messages::message(
                    "filesystem.read_directory",
                    &[("error", (error).to_string())],
                ),
                &error,
            ),
            budget,
        );
    }
    pending_subdirs.reverse();
    Some(DeepFrame {
        identity: expected_identity,
        collapsible,
        contains_excluded,
        children,
        pending_subdirs,
        pending_cap_bytes,
        name_bytes,
    })
}

pub(super) fn append_item(
    result: &mut HandlerScanResult,
    candidate: &SelectedCandidate,
    root: ScanRoot<'_>,
    recommend: &Recommend,
    minimum: u64,
    older_than: Option<std::time::Duration>,
    context: &OperationContext,
) {
    use spaceprune_access::NativePath;
    let path = &candidate.path;
    let measured = measure_candidate_anchored(candidate, &root, context);
    let (bytes, modified, identity, root_identity, exact, directory) = match measured {
        Ok(values) => values,
        Err(_) if context.is_stopped() => return,
        Err(error) => {
            let key = if spaceprune_access::error::classify(&error).kind
                == spaceprune_access::IoFailureKind::TargetChanged
            {
                "filesystem.identity_failed"
            } else {
                "filesystem.measure_failed"
            };
            result.issues.push(warning(
                path,
                spaceprune_plugin_api::messages::message(key, &[("error", (error).to_string())]),
                &error,
            ));
            return;
        }
    };
    if context.is_stopped() {
        return;
    }
    let policy = spaceprune_engine::measurement::MeasurementPolicy {
        older_than,
        min_bytes: recommend.min_size.as_ref().map(|_| minimum),
    };
    let matches = policy.matches(
        Some(bytes),
        modified,
        core_fs::unix_timestamp(std::time::SystemTime::now()).unwrap_or(0),
    );
    let recommendation = if recommend.enabled && matches {
        Recommendation::Recommended
    } else {
        Recommendation::Optional
    };
    let reason = if recommend.enabled {
        policy.explanation(
            Some(bytes),
            modified,
            spaceprune_engine::measurement::TimeBasis::Modified,
        )
    } else {
        spaceprune_plugin_api::messages::text("filesystem.recommendation_disabled").to_owned()
    };
    let location = path.to_string_lossy().into_owned();
    let key = if path.to_str().is_some() {
        location.clone()
    } else {
        serde_json::to_string(&NativePath::from_path(path)).expect("native path JSON")
    };
    result.items.push(CleanupItem {
        logical_size_applicability: Default::default(),
        id: key,
        parent_id: None,
        name: path
            .file_name()
            .map(|value| value.to_string_lossy().into_owned())
            .unwrap_or_else(|| location.clone()),
        location: location.clone(),
        logical_bytes: Some(bytes),
        reclaimable_bytes: Some(bytes),
        modified_at: modified,
        recommendation,
        reason,
        tags: vec![if directory { "directory" } else { "file" }.to_owned()],
        opaque: json!({"path": location, "native-path": NativePath::from_path(path), "root-index": root.index,
            "filesystem-identity": identity, "root-identity": root_identity, "exact-root": exact}),
    });
}

fn measure_candidate_anchored(
    candidate: &SelectedCandidate,
    root: &ScanRoot<'_>,
    context: &OperationContext,
) -> std::io::Result<(u64, Option<u64>, FileIdentity, FileIdentity, bool, bool)> {
    context.check()?;
    let changed = || {
        spaceprune_access::error::failure(
            spaceprune_access::IoFailureKind::TargetChanged,
            spaceprune_plugin_api::messages::text("filesystem.changed_during_measurement"),
        )
    };
    match root.opened {
        NoFollowRoot::NonDirectory { parent, name, .. } => {
            if candidate.path != root.path {
                return Err(changed());
            }
            let root_identity = parent.identity()?;
            let stat = parent.stat_child(name)?;
            if stat.identity != candidate.identity || stat.is_dir {
                return Err(changed());
            }
            Ok((
                stat.logical_bytes,
                stat.modified_unix,
                stat.identity,
                root_identity,
                true,
                false,
            ))
        }
        NoFollowRoot::Directory(root_dir, root_identity) => {
            let relative = candidate
                .path
                .strip_prefix(root.path)
                .map_err(|_| changed())?;
            let components: Vec<&OsStr> = relative
                .components()
                .map(|part| match part {
                    std::path::Component::Normal(name) => Ok(name),
                    _ => Err(changed()),
                })
                .collect::<std::io::Result<_>>()?;
            let (leaf, parents) = components.split_last().ok_or_else(changed)?;
            let mut owned: Option<NoFollowDirectory> = None;
            for part in parents {
                context.check()?;
                let current = owned.as_ref().unwrap_or(root_dir);
                let next = current.open_child_traverse(part)?.ok_or_else(changed)?;
                owned = Some(next);
            }
            context.check()?;
            let parent = owned.as_ref().unwrap_or(root_dir);
            let before = parent.stat_child(leaf)?;
            if before.identity != candidate.identity {
                return Err(changed());
            }
            let (bytes, modified) = if before.is_dir {
                context.check()?;
                let leaf_dir = parent.open_child(leaf)?.ok_or_else(changed)?;
                if leaf_dir.identity()? != candidate.identity {
                    return Err(changed());
                }
                leaf_dir.measure_tree(context)?
            } else {
                (before.logical_bytes, before.modified_unix)
            };
            context.check()?;
            let after = parent.stat_child(leaf)?;
            if after.identity != candidate.identity {
                return Err(changed());
            }
            context.check()?;
            Ok((
                bytes,
                modified,
                after.identity,
                root_identity.clone(),
                false,
                before.is_dir,
            ))
        }
    }
}

pub(super) fn warning(
    path: &Path,
    message: impl Into<String>,
    error: &std::io::Error,
) -> HandlerIssue {
    HandlerIssue {
        code: None,
        io_failure: Some(spaceprune_access::error::classify(error)),
        level: IssueLevel::Warning,
        message: message.into(),
        location: Some(path.to_string_lossy().into_owned()),
    }
}
