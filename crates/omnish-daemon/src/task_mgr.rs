use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_cron_scheduler::{Job, JobScheduler};
use uuid::Uuid;

use crate::conversation_mgr::ConversationManager;
use crate::session_mgr::SessionManager;
use crate::task_store::TaskFileConfig;
use crate::update_cache::UpdateCache;
use omnish_llm::factory::SharedLlmBackend;
use omnish_transport::rpc_server::PushRegistry;

// The in-memory scheduler acknowledges operations over channels. A lost
// acknowledgement must not hold the shared manager lock indefinitely.
const SCHEDULER_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Shared daemon-level context (non-per-request state).
pub struct DaemonContext {
    pub omnish_dir: PathBuf,
    pub restart_signal: Arc<tokio::sync::Notify>,
    pub update_cache: Arc<UpdateCache>,
    pub plugin_bundler: Arc<crate::plugin_bundle::PluginBundler>,
    pub push_registry: PushRegistry,
}

/// Everything a scheduled task needs to build its job closure.
#[derive(Clone)]
pub struct TaskContext {
    pub session_mgr: Arc<SessionManager>,
    pub conv_mgr: Arc<ConversationManager>,
    pub llm_backend: SharedLlmBackend,
    pub daemon: Arc<DaemonContext>,
    pub daemon_config: Arc<std::sync::RwLock<omnish_common::config::DaemonConfig>>,
    /// Runtime used by user-defined agent tasks (scheduled LLM sessions).
    pub agent_runtime: Option<Arc<crate::agent_task::AgentTaskRuntime>>,
}

/// Trait for self-describing, config-driven scheduled tasks.
pub trait ScheduledTask: Send + Sync {
    /// Human-readable task name (used as key in TaskManager).
    fn name(&self) -> &str;
    /// Cron expression for the schedule.
    fn schedule(&self) -> &str;
    /// Whether the task is enabled (from config).
    fn enabled(&self) -> bool;
    /// Build the tokio-cron-scheduler Job using the shared context.
    fn create_job(&self, ctx: &TaskContext, gate: JobGate) -> Result<Job>;
    fn agent_config(&self) -> Option<&TaskFileConfig> {
        None
    }
    /// Effective configuration fingerprint used for incremental reloads.
    fn config_fingerprint(&self) -> String;
    /// Default config values for this task (injected into ConfigMap.defaults).
    fn defaults() -> HashMap<String, serde_json::Value> where Self: Sized;
}

pub fn config_fingerprint(config: &omnish_common::config::ConfigMap) -> String {
    let mut items: Vec<(&String, &serde_json::Value)> = config.iter().collect();
    items.sort_by(|a, b| a.0.cmp(b.0));
    serde_json::to_string(&items).unwrap_or_default()
}

/// A replacement may be registered while the old job is still scheduled.
/// Only the published UUID can start work. Switching the UUID and the agent
/// snapshot under the same lock also invalidates callbacks queued before a swap.
#[derive(Clone, Default)]
pub struct JobGate(Arc<std::sync::RwLock<Option<ActiveJob>>>);

struct ActiveJob {
    uuid: Uuid,
    config: Option<Arc<TaskFileConfig>>,
}

impl JobGate {
    pub(crate) fn active(&self, uuid: Uuid) -> bool {
        self.0.read().unwrap().as_ref().is_some_and(|job| job.uuid == uuid)
    }

    pub(crate) fn snapshot(&self, uuid: Uuid) -> Option<Arc<TaskFileConfig>> {
        let active = self.0.read().unwrap();
        active.as_ref().filter(|job| job.uuid == uuid)?.config.clone()
    }

    pub(crate) fn wrap(
        self,
        mut run: impl FnMut(Uuid, JobScheduler) -> JobFuture + Send + Sync + 'static,
    ) -> Box<tokio_cron_scheduler::JobToRunAsync> {
        Box::new(move |id, scheduler| {
            if !self.active(id) {
                return Box::pin(async {});
            }
            let gate = self.clone();
            let future = run(id, scheduler);
            Box::pin(async move {
                if gate.active(id) {
                    future.await;
                }
            })
        })
    }
}

type JobFuture = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

struct TaskEntry {
    uuid: Uuid,
    cron: String,
    enabled: bool,
    fingerprint: String,
    gate: JobGate,
}

enum Change {
    Unchanged,
    Remove,
    Publish(TaskEntry, Option<Arc<TaskFileConfig>>),
}

#[derive(Default, Debug)]
pub struct ReconcileReport {
    pub added: Vec<String>,
    pub updated: Vec<String>,
    pub removed: Vec<String>,
    pub failed: Vec<(String, String)>,
}

impl ReconcileReport {
    pub fn log_errors(&self) {
        for (name, reason) in &self.failed {
            tracing::warn!("could not apply task '{}', keeping previous state: {}", name, reason);
        }
    }
}

pub struct TaskManager {
    scheduler: JobScheduler,
    tasks: HashMap<String, TaskEntry>,
    // Includes staged jobs until publication. Cancellation during an await
    // leaves them inactive and eligible for the next cleanup pass.
    retired: HashSet<Uuid>,
    #[cfg(test)]
    fail_add: bool,
    #[cfg(test)]
    fail_remove: bool,
}

impl TaskManager {
    pub async fn new() -> Result<Self> {
        Ok(Self {
            scheduler: JobScheduler::new().await?,
            tasks: HashMap::new(),
            retired: HashSet::new(),
            #[cfg(test)]
            fail_add: false,
            #[cfg(test)]
            fail_remove: false,
        })
    }

    pub async fn register(&mut self, name: &str, cron: &str, job: Job) -> Result<()> {
        if self.tasks.contains_key(name) {
            anyhow::bail!("task '{}' is already registered", name);
        }
        let uuid = self.scheduler.add(job).await?;
        self.tasks.insert(name.to_string(), TaskEntry {
            uuid,
            cron: cron.to_string(),
            enabled: true,
            fingerprint: String::new(),
            gate: JobGate::default(),
        });
        tracing::info!("registered task '{}' with schedule '{}'", name, cron);
        Ok(())
    }

    pub async fn start(&self) -> Result<()> {
        self.scheduler.start().await?;
        Ok(())
    }

    pub fn list(&self) -> Vec<(String, String, bool)> {
        self.tasks
            .iter()
            .map(|(name, entry)| (name.clone(), entry.cron.clone(), entry.enabled))
            .collect()
    }

    pub async fn disable(&mut self, name: &str) -> Result<()> {
        let entry = self.tasks.get_mut(name)
            .ok_or_else(|| anyhow::anyhow!("task '{}' not found", name))?;
        if !entry.enabled {
            return Ok(());
        }
        self.scheduler.remove(&entry.uuid).await?;
        *entry.gate.0.write().unwrap() = None;
        entry.enabled = false;
        tracing::info!("disabled task '{}'", name);
        Ok(())
    }

    pub fn format_list(&self) -> String {
        if self.tasks.is_empty() {
            return "No scheduled tasks.".to_string();
        }
        let mut lines = vec!["Scheduled tasks:".to_string()];
        let mut entries: Vec<_> = self.tasks.iter().collect();
        entries.sort_by_key(|(name, _)| (*name).clone());
        for (name, entry) in entries {
            let status = if entry.enabled { "enabled" } else { "disabled" };
            lines.push(format!("  {} [{}] ({})", name, entry.cron, status));
        }
        lines.join("\n")
    }

    async fn prepare(&mut self, task: &dyn ScheduledTask, ctx: &TaskContext) -> Result<Change> {
        if !task.enabled() {
            return Ok(Change::Remove);
        }
        let old = self.tasks.get(task.name());
        let fingerprint = task.config_fingerprint();
        let same_cron = old.filter(|e| e.enabled && e.cron == task.schedule());
        if same_cron.is_some_and(|e| e.fingerprint == fingerprint) {
            return Ok(Change::Unchanged);
        }

        let gate = old.map(|e| e.gate.clone()).unwrap_or_default();
        let config = task.agent_config().cloned().map(Arc::new);
        let uuid = if let Some(entry) = same_cron.filter(|e| {
            config.is_some() && e.gate.snapshot(e.uuid).is_some()
        }) {
            // The callback reads a fresh execution snapshot after acquiring its lease.
            entry.uuid
        } else {
            let job = task.create_job(ctx, gate.clone())?;
            self.retired.insert(job.guid());
            #[cfg(test)]
            if self.fail_add {
                anyhow::bail!("injected registration failure");
            }
            tokio::time::timeout(SCHEDULER_TIMEOUT, self.scheduler.add(job))
                .await.map_err(|_| anyhow::anyhow!("scheduler registration timed out"))??
        };
        Ok(Change::Publish(TaskEntry {
            uuid,
            cron: task.schedule().to_string(),
            enabled: true,
            fingerprint,
            gate,
        }, config))
    }

    // No await or fallible work between committing the file and publishing.
    fn publish(&mut self, name: &str, change: Change, report: &mut ReconcileReport) {
        match change {
            Change::Unchanged => {}
            Change::Remove => {
                if let Some(old) = self.tasks.remove(name) {
                    *old.gate.0.write().unwrap() = None;
                    self.retired.insert(old.uuid);
                    report.removed.push(name.to_string());
                }
            }
            Change::Publish(entry, config) => {
                let uuid = entry.uuid;
                *entry.gate.0.write().unwrap() = Some(ActiveJob { uuid, config });
                self.retired.remove(&uuid);
                if let Some(old) = self.tasks.insert(name.to_string(), entry) {
                    if old.uuid != uuid {
                        self.retired.insert(old.uuid);
                    }
                    report.updated.push(name.to_string());
                } else {
                    report.added.push(name.to_string());
                }
            }
        }
    }

    pub async fn cleanup_retired(&mut self) {
        for id in self.retired.clone() {
            #[cfg(test)]
            if self.fail_remove {
                continue;
            }
            match tokio::time::timeout(SCHEDULER_TIMEOUT, self.scheduler.remove(&id)).await {
                Ok(Ok(())) => { self.retired.remove(&id); }
                Ok(Err(e)) => tracing::warn!("inactive job {} cleanup failed, will retry: {}", id, e),
                Err(_) => {
                    tracing::warn!("inactive job {} cleanup timed out, will retry", id);
                    break;
                }
            }
        }
    }

    /// An explicit save is all-or-nothing for the tasks in this single file.
    /// The caller holds the manager mutex from the initial read through commit.
    pub async fn save_changes(
        &mut self,
        tasks: &[Box<dyn ScheduledTask>],
        ctx: &TaskContext,
        persist: impl FnOnce() -> Result<()>,
    ) -> Result<()> {
        let mut prepared = Vec::new();
        let mut seen = HashSet::new();
        for task in tasks {
            let name = task.name();
            anyhow::ensure!(seen.insert(name), "duplicate task '{}'", name);
            let change = self.prepare(task.as_ref(), ctx).await
                .map_err(|e| anyhow::anyhow!("could not schedule '{}': {:#}", name, e))?;
            prepared.push((name, change));
        }
        persist()?;
        let mut report = ReconcileReport::default();
        for (name, change) in prepared {
            self.publish(name, change, &mut report);
        }
        Ok(())
    }

    pub async fn save_agent(
        &mut self,
        ctx: &TaskContext,
        name: &str,
        update: impl FnOnce(Option<TaskFileConfig>) -> Result<TaskFileConfig, String>,
    ) -> Result<TaskFileConfig, String> {
        let (staged, config) = crate::task_store::stage_task_config(&ctx.daemon.omnish_dir, name, update)?;
        let task = crate::agent_task::AgentTask::new(name, config.clone());
        self.save_changes(&[Box::new(task)], ctx, || staged.commit())
            .await.map_err(|e| e.to_string())?;
        Ok(config)
    }

    pub fn delete_agent(&mut self, ctx: &TaskContext, name: &str) -> Result<(), String> {
        crate::task_store::delete_task_config(&ctx.daemon.omnish_dir, name)?;
        self.publish(name, Change::Remove, &mut ReconcileReport::default());
        Ok(())
    }

    /// daemon.toml is a separate source. A built-in reload must never evict
    /// a file-based job (including one retaining its last good snapshot).
    pub async fn reload_builtins(
        &mut self,
        config: &omnish_common::config::TasksConfig,
        ctx: &TaskContext,
    ) -> ReconcileReport {
        let mut tasks = create_all_tasks(config);
        let mut report = ReconcileReport::default();
        tasks.retain(|task| {
            if let Err(e) = validate_builtin(config, task.name()) {
                report.failed.push((task.name().to_owned(), e.to_string()));
                return false;
            }
            true
        });
        self.apply_tasks(&tasks, ctx, &mut report).await;
        report
    }

    /// Reconcile an authoritative snapshot. A partial or invalid scan must
    /// use the source-specific reload methods above and below instead.
    pub async fn reconcile(
        &mut self,
        tasks: &[Box<dyn ScheduledTask>],
        ctx: &TaskContext,
    ) -> ReconcileReport {
        let mut report = ReconcileReport::default();
        let names: HashSet<_> = tasks.iter().map(|t| t.name()).collect();
        let removed: Vec<_> = self.tasks.keys().filter(|n| !names.contains(n.as_str())).cloned().collect();
        for name in removed {
            self.publish(&name, Change::Remove, &mut report);
        }
        self.apply_tasks(tasks, ctx, &mut report).await;
        report
    }

    async fn apply_tasks(
        &mut self,
        tasks: &[Box<dyn ScheduledTask>],
        ctx: &TaskContext,
        report: &mut ReconcileReport,
    ) {
        let mut seen = HashSet::new();
        for task in tasks {
            let name = task.name();
            if !seen.insert(name) {
                report.failed.push((name.into(), "duplicate task name".into()));
                continue;
            }
            match self.prepare(task.as_ref(), ctx).await {
                Ok(change) => self.publish(name, change, report),
                Err(e) => report.failed.push((name.into(), e.to_string())),
            }
        }
        self.cleanup_retired().await;
    }

    /// Scan under the manager mutex. A malformed file still owns its name.
    pub async fn reload_agent_files(&mut self, ctx: &TaskContext) -> ReconcileReport {
        let dir = &ctx.daemon.omnish_dir;
        let (configs, errors) = match crate::task_store::scan_task_files(dir) {
            Ok(scan) => scan,
            Err(e) => return ReconcileReport {
                failed: vec![(crate::task_store::tasks_dir(dir).display().to_string(), e.to_string())],
                ..Default::default()
            },
        };
        let tasks: Vec<Box<dyn ScheduledTask>> = configs.into_iter()
            .map(|(name, cfg)| Box::new(crate::agent_task::AgentTask::new(&name, cfg)) as _)
            .collect();
        let present: HashSet<_> = tasks.iter().map(|t| t.name())
            .chain(errors.iter().map(|(name, _)| name.as_str())).collect();
        let deleted: Vec<_> = self.tasks.iter()
            .filter(|(name, entry)| !present.contains(name.as_str()) && entry.gate.snapshot(entry.uuid).is_some())
            .map(|(name, _)| name.clone())
            .collect();
        let mut report = ReconcileReport { failed: errors, ..Default::default() };
        for name in deleted {
            self.publish(&name, Change::Remove, &mut report);
        }
        self.apply_tasks(&tasks, ctx, &mut report).await;
        report
    }
}

/// ConfigMap getters fall back on type errors. Do not silently enable a job
/// when an external edit writes, for example, enabled = "false".
pub fn validate_builtin(config: &omnish_common::config::TasksConfig, name: &str) -> Result<()> {
    if let Some(fields) = config.get(name) {
        if let Some(value) = fields.get("enabled") {
            anyhow::ensure!(value.is_boolean(), "tasks.{name}.enabled must be a boolean");
        }
        if let Some(value) = fields.get("schedule") {
            let schedule = value.as_str().ok_or_else(|| anyhow::anyhow!("tasks.{name}.schedule must be a string"))?;
            crate::task_store::validate_schedule(schedule).map_err(anyhow::Error::msg)?;
        }
    }
    Ok(())
}

/// Normalize a cron expression to tokio-cron-scheduler's 6/7-field format.
/// If the input has 5 fields (standard Linux cron: min hour dom month dow),
/// prepend "0 " to add a seconds field. If 6+ fields, pass through as-is.
pub fn normalize_cron(expr: &str) -> String {
    let fields = expr.split_whitespace().count();
    if fields == 5 {
        format!("0 {}", expr)
    } else {
        expr.to_string()
    }
}

pub fn create_all_tasks(config: &omnish_common::config::TasksConfig) -> Vec<Box<dyn ScheduledTask>> {
    let empty = omnish_common::config::ConfigMap::default();
    for (name, cfg) in config {
        if cfg.get_string("kind", "") == "agent" {
            tracing::warn!(
                "ignoring legacy agent task '{}' in daemon.toml; move it to ~/.omnish/tasks/{}.toml",
                name,
                name
            );
        }
    }
    vec![
        Box::new(crate::house_keeping::HouseKeepingTask::new(config.get("house_keeping").unwrap_or(&empty).clone())),
        Box::new(crate::hourly_summary::HourlySummaryTask::new(config.get("hourly_summary").unwrap_or(&empty).clone())),
        Box::new(crate::daily_notes::DailyNotesTask::new(config.get("daily_notes").unwrap_or(&empty).clone())),
        Box::new(crate::auto_update::AutoUpdateTask::new(config.get("auto_update").unwrap_or(&empty).clone())),
        Box::new(crate::thread_summary::ThreadSummaryTask::new(config.get("thread_summary").unwrap_or(&empty).clone())),
        Box::new(crate::plugin_bundle_task::PluginBundleTask::new(config.get("plugin_bundle").unwrap_or(&empty).clone())),
        Box::new(crate::writer_idle::WriterIdleTask::new(config.get("writer_idle").unwrap_or(&empty).clone())),
        Box::new(crate::disconnect_sweep::DisconnectSweepTask::new(config.get("disconnect_sweep").unwrap_or(&empty).clone())),
    ]
}

/// Inject task defaults into a TasksConfig so serialization includes them.
/// Called at startup and on every config reload.
pub fn inject_task_defaults(tasks: &mut omnish_common::config::TasksConfig) {
    let all_defaults: Vec<(&str, HashMap<String, serde_json::Value>)> = vec![
        ("house_keeping", crate::house_keeping::HouseKeepingTask::defaults()),
        ("hourly_summary", crate::hourly_summary::HourlySummaryTask::defaults()),
        ("daily_notes", crate::daily_notes::DailyNotesTask::defaults()),
        ("auto_update", crate::auto_update::AutoUpdateTask::defaults()),
        ("thread_summary", crate::thread_summary::ThreadSummaryTask::defaults()),
        ("plugin_bundle", crate::plugin_bundle_task::PluginBundleTask::defaults()),
        ("writer_idle", crate::writer_idle::WriterIdleTask::defaults()),
        // disconnect_sweep keeps its internal defaults in the job. The
        // Tasks menu reads enabled and schedule from ScheduledTask.
    ];
    for (name, defaults) in all_defaults {
        let entry = tasks.entry(name.to_string()).or_default();
        entry.set_defaults(defaults);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_normalize_cron_adds_seconds() {
        assert_eq!(normalize_cron("0 */4 * * *"), "0 0 */4 * * *");
        assert_eq!(normalize_cron("0 0 */4 * * *"), "0 0 */4 * * *");
    }

    #[test]
    fn test_create_all_tasks_ignores_legacy_agent_config() {
        let mut tasks = omnish_common::config::TasksConfig::new();
        let cfg: omnish_common::config::ConfigMap = serde_json::from_value(serde_json::json!({
            "kind": "agent",
            "enabled": true,
            "schedule": "0 * * * *",
            "targets": ["host-a"],
            "prompt": "collect status"
        }))
        .unwrap();
        tasks.insert("host_health".to_string(), cfg);
        let all = create_all_tasks(&tasks);
        assert!(all.iter().all(|task| task.name() != "host_health"));
    }

    #[tokio::test]
    async fn test_reload_agent_files_loads_agent_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::task_store::TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["host-a".to_string()],
            prompt: "collect status".to_string(),
            timeout_secs: 600,
            model: None,
        };
        crate::task_store::write_task_config(dir.path(), "host_health", cfg).unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        let report = mgr.reload_agent_files(&ctx).await;
        assert_eq!(report.added, ["host_health"]);
        assert_eq!(mgr.tasks["host_health"].cron, "0 0 * * * *");
    }

    #[test]
    fn test_agent_task_name_collision_with_builtin_is_ignored() {
        let mut tasks = omnish_common::config::TasksConfig::new();
        let cfg: omnish_common::config::ConfigMap = serde_json::from_value(serde_json::json!({
            "kind": "agent",
            "enabled": true,
            "schedule": "0 * * * *",
            "targets": ["host-a"],
            "prompt": "collect status"
        }))
        .unwrap();
        tasks.insert("house_keeping".to_string(), cfg);
        let all = create_all_tasks(&tasks);
        assert_eq!(
            all.iter().filter(|t| t.name() == "house_keeping").count(),
            1
        );
    }

    struct MockTask {
        name: &'static str,
        schedule: String,
        enabled: bool,
        fingerprint: String,
    }

    impl ScheduledTask for MockTask {
        fn name(&self) -> &str {
            self.name
        }
        fn schedule(&self) -> &str {
            &self.schedule
        }
        fn enabled(&self) -> bool {
            self.enabled
        }
        fn create_job(&self, _ctx: &TaskContext, gate: JobGate) -> Result<Job> {
            Ok(Job::new_async(self.schedule.as_str(), gate.wrap(|_uuid, _lock| {
                Box::pin(async {})
            }))?)
        }
        fn config_fingerprint(&self) -> String {
            self.fingerprint.clone()
        }
        fn defaults() -> HashMap<String, serde_json::Value> {
            HashMap::new()
        }
    }

    fn make_task(name: &'static str, fingerprint: &str, enabled: bool) -> Box<dyn ScheduledTask> {
        Box::new(MockTask {
            name,
            schedule: "0 0 * * * *".to_string(),
            enabled,
            fingerprint: fingerprint.to_string(),
        })
    }

    fn make_test_ctx(dir: &tempfile::TempDir) -> TaskContext {
        let session_mgr = Arc::new(SessionManager::new(
            dir.path().to_path_buf(),
            Default::default(),
        ));
        let conv_mgr = Arc::new(ConversationManager::new(dir.path().join("threads")));
        let llm_backend = Arc::new(std::sync::RwLock::new(Arc::new(
            omnish_llm::factory::MultiBackend::from_single(Arc::new(
                omnish_llm::backend::UnavailableBackend,
            )),
        )));
        let daemon = Arc::new(DaemonContext {
            omnish_dir: dir.path().to_path_buf(),
            restart_signal: Arc::new(tokio::sync::Notify::new()),
            update_cache: Arc::new(UpdateCache::new(dir.path())),
            plugin_bundler: Arc::new(crate::plugin_bundle::PluginBundler::new(
                dir.path().join("plugins"),
            )),
            push_registry: Arc::new(tokio::sync::Mutex::new(std::collections::HashMap::new())),
        });
        let daemon_config = Arc::new(std::sync::RwLock::new(
            omnish_common::config::DaemonConfig::default(),
        ));
        TaskContext {
            session_mgr,
            conv_mgr,
            llm_backend,
            daemon,
            daemon_config,
            agent_runtime: None,
        }
    }

    fn agent_config(prompt: &str) -> TaskFileConfig {
        TaskFileConfig {
            schedule: "0 * * * *".into(),
            targets: vec!["alice@first".into()],
            prompt: prompt.into(),
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn agent_edits_keep_uuid_and_inflight_snapshot() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        mgr.save_agent(&ctx, "demo", |_| Ok(agent_config("old"))).await.unwrap();
        let id = mgr.tasks["demo"].uuid;
        let gate = mgr.tasks["demo"].gate.clone();
        let running = gate.snapshot(id).unwrap();

        let mut next = agent_config("new");
        next.targets = vec!["bob@second".into()];
        next.timeout_secs = 42;
        next.model = Some("new-backend".into());
        mgr.fail_add = true; // An execution-only edit must not try to register.
        mgr.save_agent(&ctx, "demo", |_| Ok(next.clone())).await.unwrap();
        assert_eq!(mgr.tasks["demo"].uuid, id);
        let current = gate.snapshot(id).unwrap();
        assert_eq!(current.prompt, "new");
        assert_eq!(current.targets, ["bob@second"]);
        assert_eq!(current.timeout_secs, 42);
        assert_eq!(current.model.as_deref(), Some("new-backend"));
        assert_eq!(running.model, None);
        next.model = None;
        mgr.save_agent(&ctx, "demo", |_| Ok(next.clone())).await.unwrap();
        assert_eq!(mgr.tasks["demo"].uuid, id);
        assert_eq!(gate.snapshot(id).unwrap().model, None);
        assert_eq!(current.model.as_deref(), Some("new-backend"));
        assert_eq!(running.prompt, "old");
        assert_eq!(running.targets, ["alice@first"]);
        assert!(mgr.reload_agent_files(&ctx).await.updated.is_empty());
        next.enabled = false;
        mgr.save_agent(&ctx, "demo", |_| Ok(next.clone())).await.unwrap();
        assert!(!gate.active(id));
        next.enabled = true;
        assert!(mgr.save_agent(&ctx, "demo", |_| Ok(next)).await.is_err());
        assert!(!crate::task_store::read_task_config(dir.path(), "demo").unwrap().enabled);
        assert!(mgr.tasks.is_empty());
    }

    #[tokio::test]
    async fn rejected_save_keeps_disk_and_old_job_and_never_activates_candidate() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        let old = mgr.save_agent(&ctx, "demo", |_| Ok(agent_config("old"))).await.unwrap();
        let file = crate::task_store::task_config_path(dir.path(), "demo");
        let before = std::fs::read(&file).unwrap();
        let id = mgr.tasks["demo"].uuid;
        let gate = mgr.tasks["demo"].gate.clone();

        let mut next = old.clone();
        next.schedule = "invalid".into();
        assert!(mgr.save_agent(&ctx, "demo", |_| Ok(next.clone())).await.is_err());
        next.schedule = "5 * * * *".into();
        mgr.fail_add = true;
        assert!(mgr.save_agent(&ctx, "demo", |_| Ok(next.clone())).await.is_err());
        mgr.fail_add = false;
        let task = crate::agent_task::AgentTask::new("demo", next.clone());
        let err = mgr.save_changes(&[Box::new(task)], &ctx, || {
            anyhow::bail!("disk full")
        }).await.unwrap_err();
        assert!(err.to_string().contains("disk full"));
        assert_eq!(std::fs::read(&file).unwrap(), before);
        assert_eq!(mgr.tasks["demo"].uuid, id);
        assert!(gate.active(id));
        assert!(!mgr.retired.is_empty());
        assert!(mgr.retired.iter().all(|uuid| !gate.active(*uuid)));

        mgr.fail_remove = true;
        mgr.save_agent(&ctx, "demo", |_| Ok(next)).await.unwrap();
        let replacement = mgr.tasks["demo"].uuid;
        assert_ne!(replacement, id);
        mgr.cleanup_retired().await;
        assert!(mgr.retired.contains(&id));
        assert!(!gate.active(id));
        assert!(gate.active(replacement));
        mgr.fail_remove = false;
        mgr.cleanup_retired().await;
        assert!(mgr.retired.is_empty());
        mgr.delete_agent(&ctx, "demo").unwrap();
        assert!(!gate.active(replacement));
        assert!(!file.exists());
    }

    #[tokio::test]
    async fn invalid_file_and_failed_scan_preserve_jobs_until_recovery_or_deletion() {
        use crate::task_store::{task_config_path, tasks_dir, write_task_config};
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        for name in ["a", "b"] {
            write_task_config(dir.path(), name, agent_config("old")).unwrap();
        }
        let report = mgr.reload_agent_files(&ctx).await;
        assert_eq!(report.added, ["a", "b"]);
        let a = mgr.tasks["a"].uuid;
        let b = mgr.tasks["b"].uuid;
        let gate = mgr.tasks["a"].gate.clone();
        let file = task_config_path(dir.path(), "a");
        std::fs::write(&file, "bad = [").unwrap();
        write_task_config(dir.path(), "b", agent_config("edited")).unwrap();
        let report = mgr.reload_agent_files(&ctx).await;
        assert_eq!(report.failed[0].0, "a");
        assert_eq!(report.updated, ["b"]);
        assert_eq!(gate.snapshot(a).unwrap().prompt, "old");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "bad = [");
        assert_eq!(mgr.tasks["b"].uuid, b);

        let tasks = tasks_dir(dir.path());
        let backup = dir.path().join("backup");
        std::fs::rename(&tasks, &backup).unwrap();
        assert!(!mgr.reload_agent_files(&ctx).await.failed.is_empty());
        assert!(gate.active(a));
        std::fs::rename(&backup, &tasks).unwrap();
        std::fs::write(&file, toml::to_string(&agent_config("repaired")).unwrap()).unwrap();
        assert_eq!(mgr.reload_agent_files(&ctx).await.updated, ["a"]);
        assert_eq!(gate.snapshot(a).unwrap().prompt, "repaired");
        std::fs::remove_file(file).unwrap();
        assert_eq!(mgr.reload_agent_files(&ctx).await.removed, ["a"]);
        assert!(!gate.active(a));
        assert_eq!(mgr.tasks["b"].uuid, b);
    }

    #[tokio::test]
    async fn external_edit_during_save_wins_and_next_reload_applies_it() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        mgr.save_agent(&ctx, "demo", |_| Ok(agent_config("old"))).await.unwrap();
        let id = mgr.tasks["demo"].uuid;
        let gate = mgr.tasks["demo"].gate.clone();
        let file = crate::task_store::task_config_path(dir.path(), "demo");
        let external = toml::to_string(&agent_config("external")).unwrap();
        let result = mgr.save_agent(&ctx, "demo", |old| {
            let mut cfg = old.unwrap();
            cfg.schedule = "7 * * * *".into();
            std::fs::write(file, external).unwrap();
            Ok(cfg)
        }).await;
        assert!(result.unwrap_err().contains("changed during save"));
        assert_eq!(gate.snapshot(id).unwrap().prompt, "old");
        assert_eq!(mgr.reload_agent_files(&ctx).await.updated, ["demo"]);
        assert_eq!(gate.snapshot(id).unwrap().prompt, "external");
    }

    #[tokio::test]
    async fn failed_replacement_does_not_block_others_or_run_stale_callbacks() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        mgr.reconcile(&[make_task("a", "a1", true)], &ctx).await;
        let id = mgr.tasks["a"].uuid;
        let gate = mgr.tasks["a"].gate.clone();
        let invalid = MockTask {
            name: "a", schedule: "not cron".into(), enabled: true, fingerprint: "a2".into(),
        };
        let report = mgr.reconcile(&[Box::new(invalid), make_task("b", "b1", true)], &ctx).await;
        assert_eq!(report.failed[0].0, "a");
        assert_eq!(report.added, ["b"]);
        assert_eq!(mgr.tasks["a"].uuid, id);

        let runs = Arc::new(AtomicUsize::new(0));
        let counter = runs.clone();
        let mut callback = gate.wrap(move |_, _| {
            let counter = counter.clone();
            Box::pin(async move { counter.fetch_add(1, Ordering::SeqCst); })
        });
        callback(id, mgr.scheduler.clone()).await;
        let queued = callback(id, mgr.scheduler.clone());
        mgr.reconcile(&[make_task("a", "a2", true)], &ctx).await;
        queued.await;
        callback(id, mgr.scheduler.clone()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 1);
        callback(mgr.tasks["a"].uuid, mgr.scheduler.clone()).await;
        assert_eq!(runs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn builtin_and_file_reloads_are_isolated() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();
        mgr.save_agent(&ctx, "demo", |_| Ok(agent_config("run"))).await.unwrap();
        let agent_id = mgr.tasks["demo"].uuid;
        let mut config = omnish_common::config::TasksConfig::new();
        inject_task_defaults(&mut config);
        assert!(mgr.reload_builtins(&config, &ctx).await.failed.is_empty());
        let builtin_id = mgr.tasks["auto_update"].uuid;
        let mut changed: omnish_common::config::TasksConfig = toml::from_str(
            "[auto_update]\nschedule = 'invalid'\n[house_keeping]\nenabled = false\n"
        ).unwrap();
        inject_task_defaults(&mut changed);
        let report = mgr.reload_builtins(&changed, &ctx).await;
        assert_eq!(report.removed, ["house_keeping"]);
        assert_eq!(report.failed.len(), 1);
        assert_eq!(report.failed[0].0, "auto_update");
        assert_eq!(mgr.tasks["demo"].uuid, agent_id);
        mgr.reload_agent_files(&ctx).await;
        assert_eq!(mgr.tasks["auto_update"].uuid, builtin_id);
    }

    #[tokio::test]
    async fn test_reconcile_updates_only_changed_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();

        let initial = vec![make_task("a", "a1", true), make_task("b", "b1", true)];
        assert!(mgr.reconcile(&initial, &ctx).await.failed.is_empty());
        let a1 = mgr.tasks["a"].uuid;
        let b1 = mgr.tasks["b"].uuid;

        // Same effective config: no job is re-registered.
        assert!(mgr.reconcile(&initial, &ctx).await.failed.is_empty());
        assert_eq!(mgr.tasks["a"].uuid, a1);
        assert_eq!(mgr.tasks["b"].uuid, b1);

        // Only changed task A is re-registered; B keeps its UUID.
        let changed = vec![make_task("a", "a2", true), make_task("b", "b1", true)];
        assert!(mgr.reconcile(&changed, &ctx).await.failed.is_empty());
        assert_ne!(mgr.tasks["a"].uuid, a1);
        assert_eq!(mgr.tasks["b"].uuid, b1);

        // Disabling/removing A leaves B untouched.
        let disabled = vec![make_task("a", "a2", false), make_task("b", "b1", true)];
        assert!(mgr.reconcile(&disabled, &ctx).await.failed.is_empty());
        assert!(!mgr.tasks.contains_key("a"));
        assert_eq!(mgr.tasks["b"].uuid, b1);

        let deleted = vec![make_task("b", "b1", true)];
        assert!(mgr.reconcile(&deleted, &ctx).await.failed.is_empty());
        assert_eq!(mgr.tasks.len(), 1);
        assert_eq!(mgr.tasks["b"].uuid, b1);
    }

    #[tokio::test]
    async fn test_register_rejects_duplicate_task_name() {
        let mut mgr = TaskManager::new().await.unwrap();
        let job1 = Job::new_async("0 0 * * * *", |_uuid, _lock| {
            Box::pin(async {})
        })
        .unwrap();
        let job2 = Job::new_async("0 0 * * * *", |_uuid, _lock| {
            Box::pin(async {})
        })
        .unwrap();
        mgr.register("dup", "0 0 * * * *", job1).await.unwrap();
        assert!(mgr.register("dup", "0 0 * * * *", job2).await.is_err());
        assert_eq!(mgr.tasks.len(), 1);
    }
}
