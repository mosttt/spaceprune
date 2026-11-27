//! Filesystem options responsibilities.

use super::*;

fn preserve_directory_suffix(raw: &str, resolved: PathBuf) -> PathBuf {
    let requires_dir = raw.ends_with('/')
        || raw.ends_with("/.")
        || (cfg!(windows) && (raw.ends_with('\\') || raw.ends_with(r"\.")));
    if !requires_dir {
        return resolved;
    }
    let mut os = resolved.into_os_string();
    let encoded = os.as_encoded_bytes();
    let already = encoded.ends_with(b"/") || (cfg!(windows) && encoded.ends_with(b"\\"));
    if !already {
        os.push(std::path::MAIN_SEPARATOR_STR);
    }
    PathBuf::from(os)
}

pub(super) fn resolve_root(value: &str) -> PluginResult<PathBuf> {
    let path = PathBuf::from(value);
    std::path::absolute(path)
        .map(|resolved| preserve_directory_suffix(value, resolved))
        .map_err(|error| {
            PluginError::new(
                "current-directory-unavailable",
                spaceprune_plugin_api::messages::message(
                    "filesystem.resolve_root",
                    &[
                        ("value", (value).to_string()),
                        ("error", (error).to_string()),
                    ],
                ),
            )
        })
}

pub(super) fn parse_options(task: &TaskRequest) -> PluginResult<Options> {
    serde_json::from_value(task.options.clone()).map_err(|error| {
        PluginError::new(
            "invalid-options",
            spaceprune_plugin_api::messages::message(
                "filesystem.invalid_options",
                &[
                    ("p0", (task.task_id).to_string()),
                    ("error", (error).to_string()),
                ],
            ),
        )
    })
}

pub(super) fn parse_recommend(task: &TaskRequest) -> PluginResult<Recommend> {
    let value: Recommend = serde_json::from_value(task.recommend.clone()).map_err(|error| {
        PluginError::new(
            "invalid-recommend",
            spaceprune_plugin_api::messages::message(
                "filesystem.invalid_recommend",
                &[
                    ("p0", (task.task_id).to_string()),
                    ("error", (error).to_string()),
                ],
            ),
        )
    })?;
    if let Some(older_than) = &value.older_than {
        core_fs::parse_duration(older_than)?;
    }
    if let Some(size) = &value.min_size {
        core_fs::parse_bytes(size)?;
    }
    Ok(value)
}

pub(super) fn validate_root(root: &RootOptions) -> PluginResult<()> {
    use spaceprune_contracts::rule::RuleScope;
    if !matches!(
        root.scope,
        RuleScope::DirectoryChildren | RuleScope::DirectorySubtree | RuleScope::ExactFile
    ) {
        return Err(PluginError::new(
            "invalid-filesystem-scope",
            spaceprune_plugin_api::messages::text("filesystem.root_scope"),
        ));
    }
    if root.scope == RuleScope::DirectoryChildren
        && root
            .include
            .iter()
            .any(|pattern| pattern.contains('/') || pattern.contains("**"))
    {
        return Err(PluginError::new(
            "invalid-filesystem-scope",
            spaceprune_plugin_api::messages::text("filesystem.children_include"),
        ));
    }
    if root.path.trim().is_empty() {
        return Err(PluginError::new(
            "empty-root-path",
            spaceprune_plugin_api::messages::text("filesystem.empty_root"),
        ));
    }
    if root.include.is_empty() {
        return Err(PluginError::new(
            "empty-include",
            spaceprune_plugin_api::messages::message(
                "filesystem.empty_include",
                &[("p0", (root.path).to_string())],
            ),
        ));
    }
    let _ = RootMatcher::compile(root)?;
    Ok(())
}

pub(super) fn validate_persistent_bindings_anchored(
    root: &RootOptions,
    opened: &spaceprune_access::filesystem::NoFollowRoot,
    context: &OperationContext,
) -> std::io::Result<()> {
    use spaceprune_access::{
        IoFailureKind,
        error::failure,
        filesystem::{NoFollowDirectory, NoFollowRoot},
    };
    use spaceprune_contracts::rule::RuleScope;
    if root.scope == RuleScope::ExactFile && root.bindings.is_empty() {
        return Err(failure(
            IoFailureKind::TargetChanged,
            spaceprune_plugin_api::messages::text("filesystem.rebind_identity"),
        ));
    }
    for binding in &root.bindings {
        context.check()?;
        if binding.host_id != spaceprune_access::host::identity()? {
            return Err(failure(
                IoFailureKind::TargetChanged,
                spaceprune_plugin_api::messages::text("filesystem.rebind_host"),
            ));
        }
        for part in &binding.relative {
            if part.is_empty()
                || part.contains(['/', '\\'])
                || !matches!(
                    Path::new(part).components().next(),
                    Some(std::path::Component::Normal(_))
                )
            {
                return Err(failure(
                    IoFailureKind::BoundaryViolation,
                    spaceprune_plugin_api::messages::text("filesystem.invalid_component"),
                ));
            }
        }
        if root.scope == RuleScope::DirectoryChildren && binding.relative.len() > 1 {
            return Err(failure(
                IoFailureKind::BoundaryViolation,
                spaceprune_plugin_api::messages::text("filesystem.children_binding"),
            ));
        }
        let (is_dir, observed_identity) = if let Some((last, parents)) =
            binding.relative.split_last()
        {
            let NoFollowRoot::Directory(root_dir, _) = opened else {
                return Err(failure(
                    IoFailureKind::BoundaryViolation,
                    spaceprune_plugin_api::messages::text("filesystem.scope_type"),
                ));
            };
            let mut owned: Option<NoFollowDirectory> = None;
            for part in parents {
                context.check()?;
                let current = owned.as_ref().unwrap_or(root_dir);
                let Some(next) = current.open_child_traverse(std::ffi::OsStr::new(part))? else {
                    return Err(failure(
                        IoFailureKind::BoundaryViolation,
                        spaceprune_plugin_api::messages::text("filesystem.scope_type"),
                    ));
                };
                owned = Some(next);
            }
            context.check()?;
            let parent = owned.as_ref().unwrap_or(root_dir);
            let stat = parent.stat_child(std::ffi::OsStr::new(last))?;
            (stat.is_dir, stat.identity)
        } else {
            match opened {
                NoFollowRoot::Directory(_, id) => (true, id.clone()),
                NoFollowRoot::NonDirectory { stat, .. } => (stat.is_dir, stat.identity.clone()),
            }
        };
        if (root.scope == RuleScope::ExactFile) == is_dir {
            return Err(failure(
                IoFailureKind::BoundaryViolation,
                spaceprune_plugin_api::messages::text("filesystem.scope_type"),
            ));
        }
        if observed_identity != binding.identity {
            return Err(failure(
                IoFailureKind::TargetChanged,
                spaceprune_plugin_api::messages::text("filesystem.rebind_replaced"),
            ));
        }
    }
    Ok(())
}

pub(super) fn default_include() -> Vec<String> {
    vec!["*".to_owned()]
}

pub(super) const fn default_true() -> bool {
    true
}

pub(super) fn default_elevation() -> String {
    "auto".to_owned()
}
