use std::{
    collections::BTreeSet,
    fs,
    path::{Path, PathBuf},
};

use serde_json::json;
use spaceprune_config::ConfigLoader;
use spaceprune_engine::{EngineBuilder, NullProgress, OperationContext, ScanRequest};
use tempfile::tempdir;

#[test]
fn scan_streams_content_measurements_before_returning_the_final_report() {
    use spaceprune_plugin_api::{ProgressEvent, ProgressSink, ScanMeasurement, TaskRequest};
    struct Measurements(std::sync::Mutex<Vec<ScanMeasurement>>);
    impl ProgressSink for Measurements {
        fn emit(&self, _: ProgressEvent) {}
        fn record_scan(&self, _: &TaskRequest, value: ScanMeasurement) {
            self.0.lock().unwrap().push(value);
        }
    }
    let files = tempdir().unwrap();
    fs::write(files.path().join("small"), [0u8; 10]).unwrap();
    fs::write(files.path().join("large"), [0u8; 100]).unwrap();
    let config = format!(
        r#"schema-version = 2
name = "measurement"
[modules.cache]
name = "Cache"
[modules.cache.tasks.files]
name = "Files"
handler = "builtin.filesystem/paths"
[modules.cache.tasks.files.options]
roots = [{{ path = {} }}]
[modules.cache.tasks.files.recommend]
min-size = "50B"
"#,
        toml::Value::String(files.path().to_string_lossy().into_owned())
    );
    let (_configuration, engine) = engine(&config);
    let sink = Measurements(Default::default());
    engine
        .scan(&ScanRequest::default(), &sink, &OperationContext::default())
        .unwrap();
    let updates = sink.0.lock().unwrap();
    assert!(updates.iter().any(|value| value.checked_items == 1));
    let last = updates.last().unwrap();
    assert_eq!(last.checked_items, 2);
    assert_eq!(last.logical_bytes, 110);
    assert_eq!(last.recommended_bytes, 100);
    assert_eq!(last.unknown_size_items, 0);
}

#[test]
fn prunes_directories_that_cannot_match_a_recursive_glob() {
    let matcher = super::RootMatcher::compile(&super::RootOptions {
        scope: Default::default(),
        bindings: Vec::new(),
        path: "fixture-root".to_owned(),
        include: vec!["Desktop/*/target".to_owned()],
        exclude: Vec::new(),
    })
    .unwrap();

    assert!(matcher.may_contain_match(Path::new("Desktop")));
    assert!(matcher.may_contain_match(Path::new("Desktop/project")));
    assert!(!matcher.may_contain_match(Path::new("unrelated")));
    assert!(!matcher.may_contain_match(Path::new("Desktop/project/artifacts")));
    assert!(!matcher.may_contain_match(Path::new("Desktop/project/artifacts/private")));
    let matcher = super::RootMatcher::compile(&super::RootOptions {
        scope: Default::default(),
        bindings: Vec::new(),
        path: "fixture".into(),
        include: vec![
            "Projects/workspace/build/target".into(),
            "logs/**/*.log".into(),
        ],
        exclude: Vec::new(),
    })
    .unwrap();
    assert!(matcher.may_contain_match(Path::new("Projects")));
    assert!(matcher.may_contain_match(Path::new("Projects/workspace/build")));
    assert!(!matcher.may_contain_match(Path::new("Projects/workspace/other")));
    assert!(matcher.may_contain_match(Path::new("logs/one/two")));
}

fn engine(config: &str) -> (tempfile::TempDir, spaceprune_engine::Engine) {
    let temp = tempdir().unwrap();
    let config_file = temp.path().join("config.toml");
    fs::write(&config_file, config).unwrap();
    let config = ConfigLoader::new().load_path(config_file).unwrap();
    let mut registry = spaceprune_engine::PluginRegistry::new();
    super::register(&mut registry).unwrap();
    let engine = EngineBuilder::new(config)
        .with_registry(registry)
        .build()
        .unwrap();
    (temp, engine)
}

#[test]
fn runtime_ipc_directories_are_not_candidates_or_removed_as_descendants() {
    use spaceprune_contracts::rule::RuleScope;
    let files = tempdir().unwrap();
    for name in ["spaceprune-readonly-live", "spaceprune-cleanup-live"] {
        fs::create_dir(files.path().join(name)).unwrap();
        fs::write(files.path().join(name).join("lease"), b"active").unwrap();
    }
    fs::create_dir(files.path().join("ordinary-cache")).unwrap();
    fs::write(files.path().join("ordinary-cache/log"), b"removable").unwrap();
    let (_config, engine) = scoped_engine(files.path(), RuleScope::DirectoryChildren, vec![], true);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let items = &report.modules[0].tasks[0].items;
    assert_eq!(items.len(), 1);
    assert!(items[0].location.ends_with("ordinary-cache"));
    let plan = report.plan_recommended().unwrap();
    // A new IPC directory inside an already selected subtree must also survive cleanup.
    let late = files.path().join("ordinary-cache/spaceprune-cleanup-later");
    fs::create_dir(&late).unwrap();
    fs::write(late.join("lease"), b"active").unwrap();
    let _ = engine.execute(&plan, &NullProgress, &OperationContext::default());
    assert!(!files.path().join("ordinary-cache/log").exists());
    for path in [
        files.path().join("spaceprune-readonly-live"),
        files.path().join("spaceprune-cleanup-live"),
        late,
    ] {
        assert_eq!(fs::read(path.join("lease")).unwrap(), b"active");
    }
}

#[test]
fn scans_include_and_exclude_globs() {
    let files = tempdir().unwrap();
    fs::create_dir_all(files.path().join("nested")).unwrap();
    fs::create_dir_all(files.path().join("private")).unwrap();
    fs::write(files.path().join("root.log"), [1_u8; 16]).unwrap();
    fs::write(files.path().join("root.tmp"), [1_u8; 16]).unwrap();
    fs::write(files.path().join("nested/child.log"), [1_u8; 16]).unwrap();
    fs::write(files.path().join("private/secret.log"), [1_u8; 16]).unwrap();
    let config = format!(
        r#"schema-version = 2
name = "test"
[modules.cache]
name = "Cache"
[modules.cache.tasks.files]
name = "Logs"
handler = "builtin.filesystem/paths"
[modules.cache.tasks.files.options]
roots = [{{ path = {}, include = ["*.log", "**/*.log"], exclude = ["private", "private/**"] }}]
"#,
        toml::Value::String(files.path().to_string_lossy().into_owned())
    );
    let (_config_dir, engine) = engine(&config);
    let report = engine
        .scan(
            &ScanRequest {
                module: Some("cache".to_owned()),
                selectors: BTreeSet::new(),
                tasks: BTreeSet::new(),
            },
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let locations: BTreeSet<_> = report.modules[0].tasks[0]
        .items
        .iter()
        .map(|item| item.location.as_str())
        .collect();
    assert_eq!(locations.len(), 2);
    assert!(locations.iter().any(|path| path.ends_with("root.log")));
    assert!(locations.iter().any(|path| path.ends_with("child.log")));
}

#[test]
fn clean_preserves_excluded_descendants() {
    let files = tempdir().unwrap();
    fs::create_dir_all(files.path().join("cache/keep")).unwrap();
    fs::write(files.path().join("cache/remove.bin"), [1_u8; 16]).unwrap();
    fs::write(files.path().join("cache/keep/important.bin"), [1_u8; 16]).unwrap();
    let config = format!(
        r#"schema-version = 2
name = "test"
[modules.cache]
name = "Cache"
[modules.cache.tasks.files]
name = "Files"
handler = "builtin.filesystem/paths"
[modules.cache.tasks.files.options]
roots = [{{ path = {}, include = ["cache"], exclude = ["cache/keep", "cache/keep/**"] }}]
"#,
        toml::Value::String(files.path().to_string_lossy().into_owned())
    );
    let (_config_dir, engine) = engine(&config);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let plan = report.plan_recommended().unwrap();
    let execution = engine.execute(&plan, &NullProgress, &OperationContext::default());
    assert!(!execution.has_errors());
    assert!(!files.path().join("cache/remove.bin").exists());
    assert!(files.path().join("cache/keep/important.bin").exists());
}

#[test]
fn clean_rejects_a_path_outside_the_configured_root() {
    let files = tempdir().unwrap();
    let root = files.path().join("cache");
    let outside = files.path().join("outside.bin");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("inside.bin"), [1_u8; 16]).unwrap();
    fs::write(&outside, [2_u8; 16]).unwrap();
    let config = format!(
        r#"schema-version = 2
name = "test"
[modules.cache]
name = "Cache"
[modules.cache.tasks.files]
name = "Files"
handler = "builtin.filesystem/paths"
[modules.cache.tasks.files.options]
roots = [{{ path = {} }}]
"#,
        toml::Value::String(root.to_string_lossy().into_owned())
    );
    let (_config_dir, engine) = engine(&config);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let mut report = report;
    report.modules[0].tasks[0].items[0].opaque["path"] =
        json!(outside.to_string_lossy().into_owned());
    let plan = report.plan_recommended().unwrap();

    let execution = engine.execute(&plan, &NullProgress, &OperationContext::default());

    assert!(execution.has_errors());
    assert!(outside.exists());
    assert!(root.join("inside.bin").exists());
}

#[test]
fn cleanup_is_idempotent_when_the_root_disappears_after_scan() {
    let files = tempdir().unwrap();
    let cache = files.path().join("cache");
    fs::create_dir(&cache).unwrap();
    fs::write(cache.join("entry.bin"), [7_u8; 16]).unwrap();
    let config = format!(
        r#"schema-version = 2
name = "test"
[modules.cache]
name = "Cache"

[modules.cache.tasks.child]
name = "Child"
handler = "builtin.filesystem/paths"
[modules.cache.tasks.child.options]
roots = [{{ path = {}, include = ["*"] }}]
"#,
        toml::Value::String(cache.to_string_lossy().into_owned()),
    );
    let (_config_dir, engine) = engine(&config);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let plan = report.plan_recommended().unwrap();
    assert_eq!(plan.item_count(), 1);
    fs::remove_dir_all(&cache).unwrap();

    let execution = engine.execute(&plan, &NullProgress, &OperationContext::default());

    assert!(!execution.has_errors());
    assert_eq!(execution.succeeded(), 1);
    assert_eq!(execution.reclaimed_bytes(), 0);
    assert_eq!(execution.unknown_reclaimed_items(), 0);
    assert_eq!(
        execution.groups[0]
            .result
            .as_ref()
            .unwrap()
            .unknown_reclaimed_items,
        Some(0)
    );
    assert!(!cache.exists());
}

#[test]
fn a_replaced_root_cannot_authorize_a_path_that_appears_later() {
    use spaceprune_access::filesystem::remove_selected;
    let files = tempdir().unwrap();
    let root = files.path().join("cache");
    fs::create_dir(&root).unwrap();
    let child = root.join("selected");
    fs::write(&child, b"original").unwrap();
    let root_identity = spaceprune_access::filesystem::read_identity(&root).unwrap();
    let identity = spaceprune_access::filesystem::read_identity(&child).unwrap();
    fs::rename(&root, files.path().join("previous")).unwrap();
    fs::create_dir(&root).unwrap();
    fs::write(&child, b"replacement").unwrap();
    let result = remove_selected(
        &root,
        &root_identity,
        Path::new("selected"),
        &identity,
        &|_| false,
        &OperationContext::default(),
    );
    assert_eq!(
        spaceprune_access::error::classify(result.error.as_ref().unwrap()).kind,
        spaceprune_access::IoFailureKind::TargetChanged
    );
    assert_eq!(fs::read(&child).unwrap(), b"replacement");
}

#[test]
fn missing_item_below_an_existing_root_is_an_idempotent_success() {
    use spaceprune_access::filesystem::remove_selected;
    let files = tempdir().unwrap();
    let child = files.path().join("already-gone.bin");
    fs::write(&child, b"original").unwrap();
    let root_identity = spaceprune_access::filesystem::read_identity(files.path()).unwrap();
    let identity = spaceprune_access::filesystem::read_identity(&child).unwrap();
    fs::remove_file(&child).unwrap();
    let result = remove_selected(
        files.path(),
        &root_identity,
        Path::new("already-gone.bin"),
        &identity,
        &|_| false,
        &OperationContext::default(),
    );
    assert!(result.error.is_none());
    assert!(result.already_absent);
    assert_eq!(result.reclaimed_estimate, 0);
}

fn scoped_engine(
    root: &Path,
    scope: spaceprune_contracts::rule::RuleScope,
    bindings: Vec<spaceprune_contracts::rule::ObjectBinding>,
    directories: bool,
) -> (tempfile::TempDir, spaceprune_engine::Engine) {
    let usage = if bindings.is_empty() {
        "recurring"
    } else {
        "one_shot"
    };
    let declaration = spaceprune_contracts::rule::FilesystemRoot {
        path: spaceprune_contracts::rule::RootSpec::Expression(root.to_str().unwrap().into()),
        scope,
        include: vec!["*".into()],
        exclude: vec!["child/keep.txt".into()],
        bindings,
    };
    let options = toml::Table::from_iter([
        (
            "roots".to_owned(),
            toml::Value::Array(vec![toml::Value::try_from(declaration).unwrap()]),
        ),
        ("files".to_owned(), toml::Value::Boolean(true)),
        ("directories".to_owned(), toml::Value::Boolean(directories)),
        (
            "elevation".to_owned(),
            toml::Value::String("never".to_owned()),
        ),
    ]);
    let mut source: toml::Table = toml::from_str(&format!(
        "schema-version = 2\nname = 'Scope fixture'\nusage = '{usage}'\n[modules.cache]\nname = 'Cache'\n[modules.cache.tasks.files]\nname = 'Files'\nhandler = 'builtin.filesystem/paths'\n"
    )).unwrap();
    source["modules"]["cache"]["tasks"]["files"]
        .as_table_mut()
        .unwrap()
        .insert("options".to_owned(), toml::Value::Table(options));
    engine(&toml::to_string(&source).unwrap())
}

fn binding(root: &Path, relative: &[&str]) -> spaceprune_contracts::rule::ObjectBinding {
    let path = relative
        .iter()
        .fold(root.to_path_buf(), |path, part| path.join(part));
    spaceprune_contracts::rule::ObjectBinding {
        relative: relative.iter().map(|part| (*part).to_owned()).collect(),
        host_id: spaceprune_access::host::identity().unwrap(),
        identity: spaceprune_access::filesystem::read_identity(&path).unwrap(),
    }
}

#[test]
fn one_shot_file_bindings_do_not_admit_new_siblings_from_broad_patterns() {
    use spaceprune_contracts::rule::RuleScope;
    let files = tempdir().unwrap();
    fs::write(files.path().join("selected.log"), b"selected").unwrap();
    fs::write(files.path().join("sibling.log"), b"keep").unwrap();
    let (_config, engine) = scoped_engine(
        files.path(),
        RuleScope::ExactFile,
        vec![binding(files.path(), &["selected.log"])],
        false,
    );
    for pass in 0..2 {
        if pass == 1 {
            fs::write(files.path().join("later.log"), b"new sibling").unwrap();
        }
        let report = engine
            .scan(
                &ScanRequest::default(),
                &NullProgress,
                &OperationContext::default(),
            )
            .unwrap();
        let items = &report.modules[0].tasks[0].items;
        assert_eq!(items.len(), 1);
        assert!(items[0].location.ends_with("selected.log"));
    }
    fs::rename(
        files.path().join("selected.log"),
        files.path().join("original.log"),
    )
    .unwrap();
    fs::create_dir(files.path().join("selected.log")).unwrap();
    fs::write(files.path().join("selected.log/retained"), b"do not expand").unwrap();
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    assert!(report.modules[0].tasks[0].items.is_empty());
    assert!(!report.modules[0].tasks[0].issues.is_empty());
    assert!(files.path().join("selected.log/retained").exists());
}

#[test]
fn direct_children_keep_directory_selection_atomic_and_respect_nested_exclusions() {
    use spaceprune_contracts::rule::RuleScope;
    let files = tempdir().unwrap();
    fs::create_dir_all(files.path().join("child/nested")).unwrap();
    fs::write(files.path().join("top.txt"), b"top").unwrap();
    fs::write(files.path().join("child/nested/log.txt"), b"nested").unwrap();
    fs::write(files.path().join("child/keep.txt"), b"protected").unwrap();
    let (_config, engine) =
        scoped_engine(files.path(), RuleScope::DirectoryChildren, vec![], false);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    assert_eq!(report.modules[0].tasks[0].items.len(), 1);
    assert!(
        report.modules[0].tasks[0].items[0]
            .location
            .ends_with("top.txt")
    );
    let (_config, engine) = scoped_engine(files.path(), RuleScope::DirectoryChildren, vec![], true);
    let report = engine
        .scan(
            &ScanRequest::default(),
            &NullProgress,
            &OperationContext::default(),
        )
        .unwrap();
    let locations: BTreeSet<_> = report.modules[0].tasks[0]
        .items
        .iter()
        .map(|item| PathBuf::from(&item.location))
        .collect();
    assert_eq!(
        locations,
        BTreeSet::from([files.path().join("child"), files.path().join("top.txt")])
    );
    let plan = report.plan_recommended().unwrap();
    fs::write(files.path().join("child/later.log"), b"dynamic subtree").unwrap();
    fs::write(
        files.path().join("new-sibling.txt"),
        b"outside confirmation",
    )
    .unwrap();
    let cleaned = engine.execute(&plan, &NullProgress, &OperationContext::default());
    assert_eq!(cleaned.succeeded(), 2);
    assert_eq!(
        fs::read(files.path().join("child/keep.txt")).unwrap(),
        b"protected"
    );
    assert!(!files.path().join("child/nested/log.txt").exists());
    assert!(!files.path().join("child/later.log").exists());
    assert!(files.path().join("new-sibling.txt").exists());
}

#[test]
fn output_budget_aborts_before_collapsing_partially_enumerated_excluded_directory() {
    let files = tempdir().unwrap();
    let dir = files.path().join("mixed");
    fs::create_dir(&dir).unwrap();
    fs::write(dir.join("keep.txt"), b"must stay excluded").unwrap();
    for index in 0..32 {
        fs::write(dir.join(format!("item-{index:02}.log")), b"payload").unwrap();
    }
    let task = spaceprune_plugin_api::TaskRequest {
        module_id: "logs".into(),
        task_id: "budget".into(),
        name: "Budgeted scan".into(),
        handler_id: "builtin.filesystem/paths".into(),
        options: json!({
            "roots": [{
                "path": files.path(),
                "include": ["**"],
                "exclude": ["**/keep.txt"]
            }],
            "files": true,
            "directories": true
        }),
        recommend: json!({}),
        tags: vec![],
    };
    let mut context = OperationContext::default();
    context.budget.output_bytes = 512;
    let error = crate::scan_readonly(&task, &NullProgress, &context).expect_err(
        "tight output budget must abort instead of returning partial or collapsed items",
    );
    assert_eq!(error.code, "output-budget-exceeded");
    assert_eq!(
        fs::read(dir.join("keep.txt")).unwrap(),
        b"must stay excluded"
    );
}

#[test]
fn collapsible_directory_with_nonmatching_exclude_does_not_fail_output_budget() {
    let files = tempdir().unwrap();
    let dir = files.path().join("collapsible");
    fs::create_dir(&dir).unwrap();
    for index in 0..48 {
        fs::write(dir.join(format!("entry-{index:02}.log")), b"payload").unwrap();
    }
    let task = spaceprune_plugin_api::TaskRequest {
        module_id: "logs".into(),
        task_id: "collapse".into(),
        name: "Collapsible scan".into(),
        handler_id: "builtin.filesystem/paths".into(),
        options: json!({
            "roots": [{
                "path": files.path(),
                "include": ["**"],
                "exclude": ["**/never-present.keep"]
            }],
            "files": true,
            "directories": true
        }),
        recommend: json!({}),
        tags: vec![],
    };
    let baseline = crate::scan_readonly(&task, &NullProgress, &OperationContext::default())
        .expect("unbounded scan succeeds");
    assert_eq!(baseline.items.len(), 1);
    let exact_size = serde_json::to_vec(&baseline).unwrap().len();

    let mut exact_context = OperationContext::default();
    exact_context.budget.output_bytes = exact_size;
    let exact = crate::scan_readonly(&task, &NullProgress, &exact_context)
        .expect("single collapsed directory fits in exact output budget");
    assert_eq!(exact.items.len(), 1);

    let mut too_small = OperationContext::default();
    too_small.budget.output_bytes = exact_size - 1;
    let err = crate::scan_readonly(&task, &NullProgress, &too_small)
        .expect_err("one byte below exact serialized JSON length must fail");
    assert_eq!(err.code, "output-budget-exceeded");
}

#[test]
fn overlapping_roots_do_not_double_charge_output_budget() {
    let files = tempdir().unwrap();
    let shared = files.path().join("cache.log");
    fs::write(&shared, b"payload").unwrap();
    let task = spaceprune_plugin_api::TaskRequest {
        module_id: "logs".into(),
        task_id: "overlap".into(),
        name: "Overlapping roots".into(),
        handler_id: "builtin.filesystem/paths".into(),
        options: json!({
            "roots": [
                {"path": files.path(), "include": ["*.log"]},
                {"path": files.path(), "include": ["*.log"]},
                {"path": files.path(), "include": ["*.log"]}
            ],
            "files": true,
            "directories": false
        }),
        recommend: json!({}),
        tags: vec![],
    };
    let baseline = crate::scan_readonly(&task, &NullProgress, &OperationContext::default())
        .expect("overlapping roots succeed");
    assert_eq!(baseline.items.len(), 1);
    let exact_size = serde_json::to_vec(&baseline).unwrap().len();
    let mut context = OperationContext::default();
    context.budget.output_bytes = exact_size;
    let deduplicated = crate::scan_readonly(&task, &NullProgress, &context)
        .expect("deduplicated overlapping roots must fit exact budget without double charging");
    assert_eq!(deduplicated.items.len(), 1);
}

#[test]
fn deep_clean_subtree_crossing_recursion_cutoff_still_collapses_cleanly() {
    let files = tempdir().unwrap();
    // Place the excluded sibling well below MAX_SELECTION_RECURSION_DEPTH (8) so collapsing
    // `clean_deep` directly exercises post-order collapsing inside `collect_deep_iterative`.
    let mut pivot = files.path().to_path_buf();
    for level in 0..35 {
        pivot = pivot.join(format!("d{level}"));
    }
    fs::create_dir_all(&pivot).unwrap();
    fs::write(pivot.join("keep.txt"), b"excluded sibling").unwrap();
    let clean_deep = pivot.join("clean_deep");
    let mut deep = clean_deep.clone();
    for level in 36..40 {
        deep = deep.join(format!("d{level}"));
    }
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("leaf.log"), b"deep payload").unwrap();

    let task = spaceprune_plugin_api::TaskRequest {
        module_id: "logs".into(),
        task_id: "deep".into(),
        name: "Deep tree collapse".into(),
        handler_id: "builtin.filesystem/paths".into(),
        options: json!({
            "roots": [{
                "path": files.path(),
                "include": ["**"],
                "exclude": ["**/keep.txt"]
            }],
            "files": true,
            "directories": true
        }),
        recommend: json!({}),
        tags: vec![],
    };
    let report = crate::scan_readonly(&task, &NullProgress, &OperationContext::default())
        .expect("deep scan succeeds");
    assert!(report.issues.is_empty(), "{:?}", report.issues);
    assert_eq!(report.items.len(), 1);
    assert_eq!(PathBuf::from(&report.items[0].location), clean_deep);
    assert_eq!(report.items[0].logical_bytes, Some(12));
}
