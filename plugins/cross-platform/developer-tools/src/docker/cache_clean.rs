//! Batch read-only inventory; dispatch and journal each confirmed cache ID separately.
use super::*;
use std::collections::{BTreeMap, BTreeSet};

const MAX_IDS: usize = 32;
const KIND: DockerKind = DockerKind::BuildCache;

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct Record {
    #[serde(rename = "ID")]
    id: String,
    reclaimable: bool,
    parents: Option<Vec<String>>,
    size: Option<serde_json::Value>,
}
fn check_binding(
    binding: &Binding,
    runner: &dyn Runner,
    context: &OperationContext,
) -> PluginResult<()> {
    if cli::probe(runner, context)? != *binding {
        return Err(PluginError::new(
            "docker-engine-changed",
            messages::text("docker.engine_changed"),
        ));
    }
    Ok(())
}

struct Inventory {
    records: BTreeMap<String, Record>,
    referenced: BTreeSet<String>,
}
impl Inventory {
    fn read(
        binding: &Binding,
        runner: &dyn Runner,
        context: &OperationContext,
    ) -> PluginResult<Self> {
        Self::query(binding, runner, context, &[])
    }
    fn query(
        binding: &Binding,
        runner: &dyn Runner,
        context: &OperationContext,
        ids: &[&str],
    ) -> PluginResult<Self> {
        if cli::engine_id(runner, &binding.endpoint, context)? != binding.engine {
            return Err(PluginError::new(
                "docker-engine-changed",
                messages::text("docker.engine_changed"),
            ));
        }
        let mut args = vec!["buildx", "du", "--builder", "default", "--format", "json"];
        let filter;
        if !ids.is_empty() {
            filter = format!("id=^({})$", ids.join("|"));
            args.extend(["--filter", &filter]);
        }
        let output = runner.run(Some(&binding.endpoint), &args, context)?;
        let mut records = BTreeMap::new();
        let mut referenced = BTreeSet::new();
        for line in output.lines().filter(|line| !line.trim().is_empty()) {
            let record: Record = serde_json::from_str(line).map_err(|_| invalid())?;
            if !inventory::valid_id(KIND, &record.id) {
                return Err(invalid());
            }
            for id in record.parents.iter().flatten() {
                if !inventory::valid_id(KIND, id) {
                    return Err(invalid());
                }
                referenced.insert(id.clone());
            }
            if records.insert(record.id.clone(), record).is_some() {
                return Err(invalid());
            }
        }
        Ok(Self {
            records,
            referenced,
        })
    }
    fn retained(&self, id: &str) -> &'static str {
        if self.referenced.contains(id) {
            "docker.cache_referenced"
        } else if self.records.get(id).is_some_and(|r| !r.reclaimable) {
            "docker.cache_in_use"
        } else {
            "docker.cache_retained"
        }
    }
}

struct Batch<'a> {
    task: &'a TaskRequest,
    progress: &'a dyn ProgressSink,
    context: &'a OperationContext,
    pending: BTreeSet<&'a str>,
    total: usize,
    result: HandlerCleanResult,
}
impl Batch<'_> {
    fn record(
        &mut self,
        id: &str,
        status: ItemExecutionStatus,
        bytes: Option<u64>,
        message: Option<String>,
    ) {
        self.pending.remove(id);
        let outcome = ItemExecution {
            item_id: id.into(),
            status,
            reclaimed_estimate: bytes,
            reclaimed_lower_bound: 0,
            failure: message.map(|message| ItemFailure {
                item_id: id.into(),
                message,
                io_failure: None,
                authorization: None,
                file_usage: None,
            }),
        };
        if self
            .progress
            .cleanup_item_finished(self.task, &outcome)
            .is_err()
        {
            self.context.cancel();
        }
        self.result.record_outcome(outcome);
    }
    fn tick(&self, message: String) {
        self.progress.emit(ProgressEvent {
            phase: ProgressPhase::Clean,
            module_id: Some(self.task.module_id.clone()),
            task_id: Some(self.task.task_id.clone()),
            handler_id: Some(self.task.handler_id.clone()),
            current: Some(self.total - self.pending.len()),
            total: Some(self.total),
            message,
        });
        self.progress.record_cleanup(
            self.task,
            self.result.succeeded,
            self.result.reclaimed_bytes,
            self.result.unknown_reclaimed_items(),
        );
    }
    fn run(&mut self, binding: &Binding, runner: &dyn Runner) -> PluginResult<()> {
        cli::interface(KIND, binding, runner, self.context)?;
        let mut next_inventory = None;
        while !self.pending.is_empty() && !self.context.is_stopped() {
            let mut before = match next_inventory.take() {
                Some(full) => full,
                None => Inventory::read(binding, runner, self.context)?,
            };
            let mut ready = Vec::new();
            for id in self.pending.iter().copied().collect::<Vec<_>>() {
                match before.records.get(id) {
                    None => self.record(id, ItemExecutionStatus::AlreadyAbsent, Some(0), None),
                    Some(record) if !record.reclaimable => self.record(
                        id,
                        ItemExecutionStatus::Failed,
                        Some(0),
                        Some(messages::text("docker.cache_in_use").into()),
                    ),
                    Some(_) if !before.referenced.contains(id) && ready.len() < MAX_IDS => {
                        ready.push(id)
                    }
                    _ => (),
                }
            }
            if self.context.is_stopped() {
                break;
            }
            if ready.is_empty() {
                for id in self.pending.iter().copied().collect::<Vec<_>>() {
                    self.record(
                        id,
                        ItemExecutionStatus::Failed,
                        Some(0),
                        Some(messages::text(before.retained(id)).into()),
                    );
                }
                break;
            }
            self.tick(messages::message(
                "docker.cache_batch",
                &[("count", ready.len().to_string())],
            ));
            self.context.check().map_err(|_| invalid())?;
            // Verify this builder actually recognizes the exact set filter before relying on
            // an empty filtered result as proof of absence. Keep that filter stable for the round.
            let mut full = true;
            let mut scope: &[&str] = &[];
            if ready.len() > 1 && before.records.len() > MAX_IDS {
                let filtered = Inventory::query(binding, runner, self.context, &ready)?;
                if filtered.records.len() == ready.len()
                    && ready.iter().all(|id| filtered.records.contains_key(*id))
                {
                    before = filtered;
                    full = false;
                    scope = &ready;
                } else {
                    before = Inventory::read(binding, runner, self.context)?;
                }
            }
            let more_rounds = self.pending.len() > ready.len();
            for (index, &id) in ready.iter().enumerate() {
                if self.context.is_stopped() {
                    break;
                }
                let Some(record) = before.records.get(id) else {
                    self.record(id, ItemExecutionStatus::AlreadyAbsent, Some(0), None);
                    continue;
                };
                if !record.reclaimable || before.referenced.contains(id) {
                    self.record(
                        id,
                        ItemExecutionStatus::Failed,
                        Some(0),
                        Some(messages::text(before.retained(id)).into()),
                    );
                    continue;
                }
                let bytes = record.size.as_ref().and_then(measurement::bytes);
                check_binding(binding, runner, self.context)?;
                self.context.check().map_err(|_| invalid())?;
                let args = inventory::remove_args(KIND, id);
                // At a round boundary this same read also discovers newly eligible parents.
                let post_scope = if more_rounds && index + 1 == ready.len() {
                    &[]
                } else {
                    scope
                };
                let after = runner
                    .run(
                        Some(&binding.endpoint),
                        &args.iter().map(String::as_str).collect::<Vec<_>>(),
                        self.context,
                    )
                    // One read confirms this operation and refreshes the remaining candidate IDs.
                    .and_then(|_| Inventory::query(binding, runner, self.context, post_scope));
                match after {
                    Ok(view) => {
                        before = view;
                        full = post_scope.is_empty();
                        if before.records.contains_key(id) {
                            // A filtered view need not contain this record's dependents.
                            let reason = if full {
                                before.retained(id)
                            } else {
                                Inventory::read(binding, runner, self.context)
                                    .ok()
                                    .filter(|all| all.records.contains_key(id))
                                    .map_or("docker.cache_retained", |all| all.retained(id))
                            };
                            self.record(
                                id,
                                ItemExecutionStatus::Uncertain,
                                None,
                                Some(messages::text(reason).into()),
                            );
                        } else {
                            self.record(id, ItemExecutionStatus::Succeeded, bytes, None);
                        }
                    }
                    Err(err) => {
                        let message = if err.code == "docker-timeout" {
                            messages::text("docker.cache_post_timeout").into()
                        } else {
                            err.message
                        };
                        self.record(id, ItemExecutionStatus::Uncertain, None, Some(message));
                        return Err(PluginError::new(
                            "docker-cache-stopped",
                            messages::text("docker.cache_stopped"),
                        ));
                    }
                }
                self.tick(id.into());
            }
            if full {
                next_inventory = Some(before);
            }
        }
        Ok(())
    }
}

pub(super) fn clean(
    task: &TaskRequest,
    items: &[CleanupItem],
    progress: &dyn ProgressSink,
    context: &OperationContext,
    runner: &dyn Runner,
) -> PluginResult<HandlerCleanResult> {
    let mut batch = Batch {
        task,
        progress,
        context,
        pending: items.iter().map(|item| item.id.as_str()).collect(),
        total: items.len(),
        result: HandlerCleanResult {
            unknown_reclaimed_items: Some(0),
            ..Default::default()
        },
    };
    if items.is_empty() {
        return Ok(batch.result);
    }
    let execute = || -> PluginResult<Binding> {
        let binding = cli::probe(runner, context)?;
        if batch.pending.len() != items.len() {
            return Err(invalid());
        }
        for item in items {
            let selected: Selection =
                serde_json::from_value(item.opaque.clone()).map_err(|_| invalid())?;
            if !inventory::valid_id(KIND, &item.id)
                || selected.id != item.id
                || selected.kind != KIND
                || item.recommendation == Recommendation::Unavailable
            {
                return Err(invalid());
            }
            if selected.binding != binding {
                return Err(PluginError::new(
                    "docker-engine-changed",
                    messages::text("docker.engine_changed"),
                ));
            }
        }
        Ok(binding)
    };
    let status = execute().and_then(|binding| batch.run(&binding, runner));
    for id in batch.pending.iter().copied().collect::<Vec<_>>() {
        if context.is_stopped() {
            batch.record(id, ItemExecutionStatus::NotAttempted, Some(0), None);
        } else if let Err(err) = &status {
            let message = if err.code == "docker-timeout" {
                messages::text("docker.cache_pre_timeout").into()
            } else {
                err.message.clone()
            };
            batch.record(id, ItemExecutionStatus::Failed, Some(0), Some(message));
        }
    }
    batch.tick(task.name.clone());
    Ok(batch.result)
}
