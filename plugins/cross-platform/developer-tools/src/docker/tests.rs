use super::*;
use spaceprune_plugin_api::NullProgress;
use std::cell::{Cell, RefCell};

struct Engine {
    endpoint: String,
    identity: RefCell<String>,
    objects: RefCell<Vec<String>>,
    parents: RefCell<std::collections::BTreeMap<String, Vec<String>>>,
    calls: RefCell<Vec<Vec<String>>>,
    interface_missing: Cell<bool>,
    fail_remove: Cell<bool>,
    becomes_busy: Cell<bool>,
}
impl Engine {
    fn new() -> Self {
        Self {
            endpoint: "unix:///fixture/docker.sock".into(),
            identity: RefCell::new("engine-one".into()),
            objects: RefCell::new(vec!["cacheone".into(), "cachetwo".into()]),
            parents: RefCell::default(),
            calls: RefCell::new(Vec::new()),
            interface_missing: Cell::new(false),
            fail_remove: Cell::new(false),
            becomes_busy: Cell::new(false),
        }
    }
}
impl Runner for Engine {
    fn run(
        &self,
        endpoint: Option<&str>,
        args: &[&str],
        context: &OperationContext,
    ) -> PluginResult<String> {
        context.check().map_err(|_| invalid())?;
        self.calls
            .borrow_mut()
            .push(args.iter().map(|s| s.to_string()).collect());
        if args.starts_with(&["context", "inspect"]) {
            return Ok(json!([{"Endpoints":{"docker":{"Host":self.endpoint}}}]).to_string());
        }
        assert_eq!(endpoint, Some(self.endpoint.as_str()));
        if args[0] == "info" {
            return Ok(json!(*self.identity.borrow()).to_string());
        }
        if args.starts_with(&["system", "df"]) {
            return Ok(serde_json::to_string(
                &self
                    .objects
                    .borrow()
                    .iter()
                    .map(|id| json!({"ID": id, "LastUsedAt": "2000-01-01 00:00:00 +0000 UTC"}))
                    .collect::<Vec<_>>(),
            )
            .unwrap());
        }
        if args.last() == Some(&"--help") {
            if self.interface_missing.get() && args[0] == "buildx" {
                return Err(PluginError::new(
                    "docker-command-failed",
                    "buildx is not a docker command",
                ));
            }
            return Ok("--format --builder --filter --no-trunc --no-prune --size".into());
        }
        if args.starts_with(&["buildx", "du"]) {
            assert_eq!(
                &args[..6],
                ["buildx", "du", "--builder", "default", "--format", "json"]
            );
            let filter = match &args[6..] {
                [] => None,
                ["--filter", pattern] => Some(
                    pattern
                        .strip_prefix("id=^(")
                        .unwrap()
                        .strip_suffix(")$")
                        .unwrap()
                        .split('|')
                        .collect::<Vec<_>>(),
                ),
                _ => panic!("unexpected inventory arguments {args:?}"),
            };
            return Ok(self.objects.borrow().iter().filter(|id|filter.as_ref().is_none_or(|ids|ids.contains(&id.as_str()))).map(|id|json!({"ID":id,"Parents":self.parents.borrow().get(id),"Size":if id=="cacheone"{"123B"}else{"1.5GB"},"Reclaimable":!self.becomes_busy.get(),"Description":"fixture"}).to_string()).collect::<Vec<_>>().join("\n"));
        }
        if args.starts_with(&["buildx", "prune"]) {
            assert_eq!(
                &args[..7],
                &[
                    "buildx",
                    "prune",
                    "--builder",
                    "default",
                    "--force",
                    "--all",
                    "--filter"
                ]
            );
            if self.fail_remove.get() {
                return Err(PluginError::new("docker-command-failed", "transport lost"));
            }
            let id = args[7]
                .strip_prefix("id=^")
                .unwrap()
                .strip_suffix('$')
                .unwrap();
            assert!(inventory::valid_id(DockerKind::BuildCache, id));
            let referenced = self.objects.borrow().iter().any(|child| {
                self.parents
                    .borrow()
                    .get(child)
                    .is_some_and(|parents| parents.iter().any(|parent| parent == id))
            });
            if !self.becomes_busy.get() && !referenced {
                self.objects.borrow_mut().retain(|existing| existing != id);
            }
            return Ok("Total: 123B".into());
        }
        panic!("Unexpected command {args:?}");
    }
}
fn scan(engine: &Engine) -> HandlerScanResult {
    DockerHandler(DockerKind::BuildCache)
        .scan_with(
            &DockerKind::BuildCache.task(),
            &OperationContext::default(),
            engine,
        )
        .unwrap()
}

#[test]
fn native_size_and_absolute_time_apply_both_recommendation_conditions() {
    let engine = Engine::new();
    let mut task = DockerKind::BuildCache.task();
    task.recommend = json!({"enabled": true, "older-than": "60d", "min-size": "1GB"});
    let result = DockerHandler(DockerKind::BuildCache)
        .scan_with(&task, &OperationContext::default(), &engine)
        .unwrap();
    assert_eq!(result.items[0].recommendation, Recommendation::Optional);
    assert_eq!(result.items[1].recommendation, Recommendation::Recommended);
    assert!(result.items.iter().all(|item| item.modified_at.is_some()));
    assert!(result.items[1].reason.contains("60 days"));
    assert!(result.items[1].reason.contains("and"));
}

#[test]
fn selected_cache_children_are_removed_before_parents_without_expanding_selection() {
    let engine = Engine::new();
    engine
        .parents
        .borrow_mut()
        .insert("cachetwo".into(), vec!["cacheone".into()]);
    let scanned = scan(&engine);
    engine.objects.borrow_mut().push("unselected".into());
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items,
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 2);
    assert!(result.failures.is_empty());
    assert_eq!(result.outcomes[0].item_id, "cachetwo");
    assert_eq!(result.outcomes[1].item_id, "cacheone");
    assert_eq!(*engine.objects.borrow(), ["unselected"]);
}

#[test]
fn an_unselected_cache_child_is_never_added_to_make_a_parent_removable() {
    let engine = Engine::new();
    engine
        .parents
        .borrow_mut()
        .insert("cachetwo".into(), vec!["cacheone".into()]);
    let scanned = scan(&engine);
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items[..1],
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.failures.len(), 1);
    assert!(result.failures[0].message.contains("references"));
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|args| args.get(1).is_some_and(|arg| arg == "prune")
                && !args.contains(&"--help".into()))
    );
    assert_eq!(*engine.objects.borrow(), ["cacheone", "cachetwo"]);
}
#[test]
fn selected_cache_reports_processed_content_estimates_without_claiming_physical_space() {
    let engine = Engine::new();
    let scanned = scan(&engine);
    assert_eq!(scanned.items[0].logical_bytes, Some(123));
    assert_eq!(scanned.items[1].logical_bytes, Some(1_500_000_000));
    assert!(
        scanned
            .items
            .iter()
            .all(|item| item.recommendation == Recommendation::Optional
                && item.reclaimable_bytes.is_none())
    );
    engine.objects.borrow_mut().push("arrivedlater".into());
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items[..1],
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.unknown_reclaimed_items(), 0);
    assert_eq!(result.reclaimed_bytes, 123);
    assert_eq!(*engine.objects.borrow(), ["cachetwo", "arrivedlater"]);
}
#[test]
fn missing_interface_never_enumerates_and_does_not_disable_other_capabilities() {
    let engine = Engine::new();
    engine.interface_missing.set(true);
    let scanned = scan(&engine);
    assert_eq!(scanned.items[0].recommendation, Recommendation::Unavailable);
    assert_eq!(
        scanned.issues[0].code.as_deref(),
        Some("docker-interface-unavailable")
    );
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|args| args.starts_with(&["buildx".into(), "du".into()])
                && !args.contains(&"--help".into()))
    );
    cli::interface(
        DockerKind::DanglingImages,
        &Binding {
            endpoint: engine.endpoint.clone(),
            engine: "engine-one".into(),
        },
        &engine,
        &OperationContext::default(),
    )
    .unwrap();
}
#[test]
fn remote_endpoint_changed_engine_forged_id_and_cancel_never_remove() {
    for endpoint in [
        "tcp://localhost:2375",
        "tcp://remote:2376",
        "ssh://host",
        "npipe:////remote/pipe/docker_engine",
        "unix://relative",
    ] {
        assert!(!cli::local_endpoint(endpoint));
    }
    assert!(cli::local_endpoint(
        "npipe:////./pipe/dockerDesktopLinuxEngine"
    ));
    for case in ["engine", "id", "cancel", "in-use"] {
        let engine = Engine::new();
        let mut scanned = scan(&engine);
        let context = OperationContext::default();
        match case {
            "engine" => *engine.identity.borrow_mut() = "replacement".into(),
            "id" => {
                scanned.items[0].id = ".*".into();
                scanned.items[0].opaque["id"] = json!(".*");
            }
            "cancel" => context.cancel(),
            _ => engine.becomes_busy.set(true),
        }
        let result = DockerHandler(DockerKind::BuildCache)
            .clean_with(
                &DockerKind::BuildCache.task(),
                &scanned.items[..1],
                &NullProgress,
                &context,
                &engine,
            )
            .unwrap();
        assert_eq!(result.succeeded, 0);
        assert!(
            !engine
                .calls
                .borrow()
                .iter()
                .any(|args| args.get(1).is_some_and(|arg| arg == "prune")
                    && !args.contains(&"--help".into()))
        );
    }
}
#[test]
fn uncertain_cleanup_is_not_retried_or_reported_as_zero() {
    let engine = Engine::new();
    let scanned = scan(&engine);
    engine.fail_remove.set(true);
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items[..1],
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.outcomes[0].status, ItemExecutionStatus::Uncertain);
    assert_eq!(result.outcomes[0].reclaimed_estimate, None);
}
#[test]
fn destructive_domain_commands_cannot_widen_to_parents_volumes_or_running_containers() {
    let image = format!("sha256:{}", "a".repeat(64));
    let container = "b".repeat(64);
    assert_eq!(
        inventory::remove_args(DockerKind::DanglingImages, &image),
        ["image", "rm", "--no-prune", &image]
    );
    assert_eq!(
        inventory::remove_args(DockerKind::StoppedContainers, &container),
        ["container", "rm", &container]
    );
    for kind in DockerKind::ALL {
        let mut task = kind.task();
        task.options = json!({"command":"system prune -af --volumes"});
        assert!(DockerHandler(kind).validate(&task).is_err());
    }
}

#[test]
fn a_prune_skipped_record_is_not_reported_removed_when_it_becomes_busy() {
    let engine = Engine::new();
    let scanned = scan(&engine);
    // A runner changes the record to busy at prune time, not during preflight.
    struct Busy<'a>(&'a Engine);
    impl Runner for Busy<'_> {
        fn run(
            &self,
            endpoint: Option<&str>,
            args: &[&str],
            context: &OperationContext,
        ) -> PluginResult<String> {
            if args.starts_with(&["buildx", "prune"]) && !args.contains(&"--help") {
                self.0.becomes_busy.set(true);
            }
            self.0.run(endpoint, args, context)
        }
    }
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items[..1],
            &NullProgress,
            &OperationContext::default(),
            &Busy(&engine),
        )
        .unwrap();
    assert_eq!(result.succeeded, 0);
    assert_eq!(result.outcomes[0].status, ItemExecutionStatus::Uncertain);
    assert!(engine.objects.borrow().contains(&"cacheone".into()));
}

#[test]
fn an_already_removed_selected_object_is_an_idempotent_zero_byte_success() {
    let engine = Engine::new();
    let scanned = scan(&engine);
    engine.objects.borrow_mut().remove(0);
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items[..1],
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.unknown_reclaimed_items(), 0);
    assert_eq!(result.reclaimed_bytes, 0);
    assert_eq!(
        result.outcomes[0].status,
        ItemExecutionStatus::AlreadyAbsent
    );
    assert_eq!(result.outcomes[0].reclaimed_estimate, Some(0));
    assert!(result.outcomes[0].failure.is_none());
    assert_eq!(*engine.objects.borrow(), ["cachetwo"]);
    assert!(
        !engine
            .calls
            .borrow()
            .iter()
            .any(|args| args.get(1).is_some_and(|arg| arg == "prune")
                && !args.contains(&"--help".into()))
    );
}

#[test]
fn an_earlier_prune_removing_another_selection_does_not_create_a_failure_or_double_count() {
    let engine = Engine::new();
    engine
        .parents
        .borrow_mut()
        .insert("cacheone".into(), vec!["cachetwo".into()]);
    let scanned = scan(&engine);
    engine.objects.borrow_mut().push("arrivedlater".into());
    struct Cascade<'a>(&'a Engine);
    impl Runner for Cascade<'_> {
        fn run(
            &self,
            endpoint: Option<&str>,
            args: &[&str],
            context: &OperationContext,
        ) -> PluginResult<String> {
            let result = self.0.run(endpoint, args, context)?;
            if args.starts_with(&["buildx", "prune"]) && !args.contains(&"--help") {
                self.0.objects.borrow_mut().retain(|id| id != "cachetwo");
            }
            Ok(result)
        }
    }
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items,
            &NullProgress,
            &OperationContext::default(),
            &Cascade(&engine),
        )
        .unwrap();
    assert_eq!(result.succeeded, 2);
    assert_eq!(result.unknown_reclaimed_items(), 0);
    assert_eq!(result.reclaimed_bytes, 123);
    assert_eq!(result.outcomes[0].status, ItemExecutionStatus::Succeeded);
    assert_eq!(
        result.outcomes[1].status,
        ItemExecutionStatus::AlreadyAbsent
    );
    assert_eq!(result.outcomes[1].reclaimed_estimate, Some(0));
    assert_eq!(*engine.objects.borrow(), ["arrivedlater"]);
    let calls = engine.calls.borrow();
    let prunes = calls
        .iter()
        .filter(|args| {
            args.get(1).is_some_and(|arg| arg == "prune") && !args.contains(&"--help".into())
        })
        .collect::<Vec<_>>();
    assert_eq!(prunes.len(), 1);
    assert_eq!(prunes[0].last().unwrap(), "id=^cacheone$");
}

#[test]
fn malformed_existence_results_cannot_confirm_object_absence() {
    struct Listing(&'static str);
    impl Runner for Listing {
        fn run(&self, _: Option<&str>, _: &[&str], _: &OperationContext) -> PluginResult<String> {
            Ok(self.0.into())
        }
    }
    let binding = Binding {
        endpoint: "unix:///fixture/docker.sock".into(),
        engine: "engine-one".into(),
    };
    for (kind, output) in [
        (DockerKind::BuildCache, r#"{"Reclaimable":false}"#),
        (DockerKind::BuildCache, r#"{"ID":""}"#),
        (DockerKind::DanglingImages, "malformed-image-id"),
        (DockerKind::StoppedContainers, "malformed-container-id"),
    ] {
        assert!(
            inventory::exists(
                kind,
                &binding,
                "cacheone",
                &Listing(output),
                &OperationContext::default()
            )
            .is_err()
        );
    }
}

#[test]
fn native_unique_layers_are_used_without_substituting_full_image_size() {
    struct Images(Option<&'static str>);
    impl Runner for Images {
        fn run(
            &self,
            _: Option<&str>,
            args: &[&str],
            _: &OperationContext,
        ) -> PluginResult<String> {
            let id = format!("sha256:{}", "a".repeat(64));
            if args.starts_with(&["image", "ls"]) {
                return Ok(id);
            }
            if args.starts_with(&["system", "df"]) {
                return self
                    .0
                    .map(|size| json!([{"ID":id,"UniqueSize":size}]).to_string())
                    .ok_or_else(|| PluginError::new("docker-command-failed", "unsupported"));
            }
            if args.starts_with(&["container", "ls"]) {
                return Ok(String::new());
            }
            if args.starts_with(&["image", "inspect"]) {
                return Ok(json!({"ID":id,"Size":8_000_000_000_u64,"Tags":["fixture:latest"],"CreatedAt":"2000-01-01T00:00:00Z"}).to_string());
            }
            panic!("Unexpected command {args:?}");
        }
    }
    let binding = Binding {
        endpoint: "unix:///fixture/docker.sock".into(),
        engine: "fixture".into(),
    };
    for (size, expected) in [
        (Some("1.5GB"), Some(1_500_000_000)),
        (Some("0B"), Some(0)),
        (Some("N/A"), None),
        (None, None),
    ] {
        let result = inventory::list_measured(
            DockerKind::UnusedImages,
            &binding,
            &Images(size),
            &OperationContext::default(),
            true,
        )
        .unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].bytes, Some(8_000_000_000));
        assert_eq!(result[0].reclaimable_bytes, expected);
    }
}

#[test]
fn shared_build_cache_counts_no_exclusive_layer_bytes() {
    struct Cache(Option<bool>);
    impl Runner for Cache {
        fn run(
            &self,
            _: Option<&str>,
            args: &[&str],
            _: &OperationContext,
        ) -> PluginResult<String> {
            assert!(args.starts_with(&["buildx", "du"]));
            Ok(
                json!({"ID":"cacheone","Size":"12MB","Shared":self.0,"Reclaimable":true})
                    .to_string(),
            )
        }
    }
    let binding = Binding {
        endpoint: "unix:///fixture/docker.sock".into(),
        engine: "fixture".into(),
    };
    for (shared, expected) in [
        (Some(false), Some(12_000_000)),
        (Some(true), Some(0)),
        (None, None),
    ] {
        let result = inventory::list(
            DockerKind::BuildCache,
            &binding,
            &Cache(shared),
            &OperationContext::default(),
        )
        .unwrap();
        assert_eq!(result[0].bytes, Some(12_000_000));
        assert_eq!(result[0].reclaimable_bytes, expected);
    }
}

#[test]
fn cache_rounds_bound_native_calls_and_exclude_unselected_ids() {
    let engine = Engine::new();
    *engine.objects.borrow_mut() = (0..65).map(|i| format!("cache{i}")).collect();
    let scanned = scan(&engine);
    engine.objects.borrow_mut().push("cache12345".into());
    engine.calls.borrow_mut().clear();
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items,
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 65);
    assert_eq!(*engine.objects.borrow(), ["cache12345"]);
    let calls = engine.calls.borrow();
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.get(1).is_some_and(|a| a == "prune")
                && !args.contains(&"--help".into()))
            .count(),
        65
    );
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.get(1).is_some_and(|a| a == "du") && args.len() == 6)
            .count(),
        4 // initial inventory, two round-boundary checks, final single-record check
    );
    assert_eq!(
        calls
            .iter()
            .filter(|args| args.contains(&"--help".into()))
            .count(),
        2
    );
}

#[test]
fn a_dependency_chain_reuses_its_full_postcheck_for_the_next_parent() {
    let engine = Engine::new();
    let ids: Vec<_> = (0..32).map(|i| format!("layer{i}")).collect();
    *engine.objects.borrow_mut() = ids.clone();
    for pair in ids.windows(2) {
        engine
            .parents
            .borrow_mut()
            .insert(pair[1].clone(), vec![pair[0].clone()]);
    }
    let selected = scan(&engine);
    engine.calls.borrow_mut().clear();
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &selected.items,
            &NullProgress,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, ids.len());
    assert!(
        result
            .outcomes
            .iter()
            .map(|o| &o.item_id)
            .eq(ids.iter().rev())
    );
    assert_eq!(
        engine
            .calls
            .borrow()
            .iter()
            .filter(|args| args.get(1).is_some_and(|a| a == "du")
                && !args.iter().any(|a| a == "--help"))
            .count(),
        ids.len() + 1
    );
}

#[test]
fn identity_change_after_dispatch_marks_only_that_id_uncertain_and_never_retries() {
    struct Switch<'a>(&'a Engine, Cell<bool>);
    impl Runner for Switch<'_> {
        fn fast_engine_id(
            &self,
            endpoint: &str,
            _: &OperationContext,
        ) -> PluginResult<Option<String>> {
            assert_eq!(endpoint, self.0.endpoint);
            Ok(Some(if self.1.get() {
                "changed-engine".into()
            } else {
                self.0.identity.borrow().clone()
            }))
        }
        fn run(
            &self,
            endpoint: Option<&str>,
            args: &[&str],
            context: &OperationContext,
        ) -> PluginResult<String> {
            assert_ne!(args[0], "info");
            let output = self.0.run(endpoint, args, context)?;
            if args.starts_with(&["buildx", "prune"]) && !args.contains(&"--help") {
                self.1.set(true);
            }
            Ok(output)
        }
    }
    let engine = Engine::new();
    let selected = scan(&engine);
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &selected.items,
            &NullProgress,
            &OperationContext::default(),
            &Switch(&engine, Cell::new(false)),
        )
        .unwrap();
    assert_eq!(
        result
            .outcomes
            .iter()
            .filter(|o| o.status == ItemExecutionStatus::Uncertain)
            .count(),
        1
    );
    assert_eq!(result.succeeded, 0);
    assert_eq!(engine.objects.borrow().len(), 1);
}

#[test]
fn timeout_reports_whether_mutation_was_dispatched_and_stops_later_batches() {
    struct Timeout<'a>(&'a Engine, bool, Cell<usize>);
    impl Runner for Timeout<'_> {
        fn run(
            &self,
            endpoint: Option<&str>,
            args: &[&str],
            context: &OperationContext,
        ) -> PluginResult<String> {
            if !args.contains(&"--help") {
                if args.starts_with(&["buildx", "prune"]) {
                    self.2.set(self.2.get() + 1);
                }
                if args.starts_with(&["buildx", if self.1 { "prune" } else { "du" }]) {
                    return Err(PluginError::new("docker-timeout", "fixture timeout"));
                }
            }
            self.0.run(endpoint, args, context)
        }
    }
    for dispatched in [false, true] {
        let engine = Engine::new();
        *engine.objects.borrow_mut() = (0..35).map(|i| format!("cache{i}")).collect();
        let scanned = scan(&engine);
        let runner = Timeout(&engine, dispatched, Cell::new(0));
        let result = DockerHandler(DockerKind::BuildCache)
            .clean_with(
                &DockerKind::BuildCache.task(),
                &scanned.items,
                &NullProgress,
                &OperationContext::default(),
                &runner,
            )
            .unwrap();
        assert_eq!(result.succeeded, 0);
        assert_eq!(result.outcomes.len(), 35);
        assert_eq!(runner.2.get(), usize::from(dispatched));
        assert_eq!(
            result
                .outcomes
                .iter()
                .filter(|o| o.status == ItemExecutionStatus::Uncertain)
                .count(),
            if dispatched { 1 } else { 0 }
        );
        assert_eq!(
            result
                .failures
                .iter()
                .filter(|f| f.message.to_lowercase().contains("no delete request"))
                .count(),
            if dispatched { 34 } else { 35 }
        );
    }
}

#[test]
fn failed_durable_receipt_stops_the_next_delete_in_the_same_read_batch() {
    struct Reject;
    impl ProgressSink for Reject {
        fn emit(&self, _: ProgressEvent) {}
        fn cleanup_item_finished(&self, _: &TaskRequest, _: &ItemExecution) -> PluginResult<()> {
            Err(PluginError::new("test-journal", "fixture"))
        }
    }
    let engine = Engine::new();
    let scanned = scan(&engine);
    let result = DockerHandler(DockerKind::BuildCache)
        .clean_with(
            &DockerKind::BuildCache.task(),
            &scanned.items,
            &Reject,
            &OperationContext::default(),
            &engine,
        )
        .unwrap();
    assert_eq!(result.succeeded, 1);
    assert_eq!(result.outcomes[1].status, ItemExecutionStatus::NotAttempted);
    assert_eq!(engine.objects.borrow().len(), 1);
}

#[test]
fn confirming_one_image_never_inspects_or_checks_container_references_for_other_images() {
    struct Images {
        picked: String,
        other: String,
        inspected: Cell<usize>,
    }
    impl Runner for Images {
        fn run(
            &self,
            _: Option<&str>,
            args: &[&str],
            _: &OperationContext,
        ) -> PluginResult<String> {
            if args.starts_with(&["image", "ls"]) {
                return Ok(format!("{}\n{}", self.other, self.picked));
            }
            if args.starts_with(&["container", "ls"]) {
                assert_eq!(
                    args.last(),
                    Some(&format!("ancestor={}", self.picked).as_str())
                );
                return Ok(String::new());
            }
            assert!(args.starts_with(&["image", "inspect"]));
            assert_eq!(args.last(), Some(&self.picked.as_str()));
            self.inspected.set(self.inspected.get() + 1);
            Ok(json!({"ID":self.picked,"Size":1024,"Tags":["fixture:tag"]}).to_string())
        }
    }
    let images = Images {
        picked: format!("sha256:{}", "b".repeat(64)),
        other: format!("sha256:{}", "a".repeat(64)),
        inspected: Cell::new(0),
    };
    let binding = Binding {
        endpoint: "unix:///fixture/docker.sock".into(),
        engine: "test".into(),
    };
    let selected = inventory::list_selected(
        DockerKind::UnusedImages,
        &binding,
        &images,
        &OperationContext::default(),
        &images.picked,
    )
    .unwrap();
    assert_eq!(images.inspected.get(), 1);
    assert_eq!(selected[0].id, images.picked);
}
