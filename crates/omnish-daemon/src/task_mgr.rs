use anyhow::Result;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_cron_scheduler::{Job, JobScheduler};
use uuid::Uuid;

use crate::conversation_mgr::ConversationManager;
use crate::session_mgr::SessionManager;
use crate::update_cache::UpdateCache;
use omnish_llm::factory::SharedLlmBackend;
use omnish_transport::rpc_server::PushRegistry;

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
    fn create_job(&self, ctx: &TaskContext) -> Result<Job>;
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

struct TaskEntry {
    uuid: Uuid,
    cron: String,
    enabled: bool,
    fingerprint: String,
}

pub struct TaskManager {
    scheduler: JobScheduler,
    tasks: HashMap<String, TaskEntry>,
}

impl TaskManager {
    pub async fn new() -> Result<Self> {
        let scheduler = JobScheduler::new().await?;
        Ok(Self {
            scheduler,
            tasks: HashMap::new(),
        })
    }

    pub async fn register(&mut self, name: &str, cron: &str, job: Job) -> Result<()> {
        self.register_with_fingerprint(name, cron, job, String::new()).await
    }

    async fn register_with_fingerprint(
        &mut self,
        name: &str,
        cron: &str,
        job: Job,
        fingerprint: String,
    ) -> Result<()> {
        if self.tasks.contains_key(name) {
            anyhow::bail!("task '{}' is already registered", name);
        }
        let uuid = self.scheduler.add(job).await?;
        self.tasks.insert(name.to_string(), TaskEntry {
            uuid,
            cron: cron.to_string(),
            enabled: true,
            fingerprint,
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

    /// Reconcile scheduled jobs with the supplied task list. Unchanged tasks
    /// keep their existing job UUID; only added, removed, disabled, or
    /// config-changed tasks are updated.
    pub async fn reload(
        &mut self,
        tasks: &[Box<dyn ScheduledTask>],
        ctx: &TaskContext,
    ) -> Result<()> {
        self.reconcile(tasks, ctx).await
    }

    /// Incrementally reconcile scheduled jobs with the desired task list.
    /// Unchanged tasks keep their existing job UUID; only added, removed,
    /// disabled, or config-changed tasks are touched.
    pub async fn reconcile(
        &mut self,
        tasks: &[Box<dyn ScheduledTask>],
        ctx: &TaskContext,
    ) -> Result<()> {
        let mut desired: HashMap<String, (String, String, &dyn ScheduledTask)> = HashMap::new();
        for task in tasks {
            let name = task.name().to_string();
            if !task.enabled() {
                continue;
            }
            if desired.contains_key(&name) {
                tracing::warn!("duplicate task '{}' ignored during reconcile", name);
                continue;
            }
            desired.insert(
                name,
                (
                    task.schedule().to_string(),
                    task.config_fingerprint(),
                    task.as_ref(),
                ),
            );
        }

        let remove_names: Vec<String> = self
            .tasks
            .keys()
            .filter(|name| !desired.contains_key(*name))
            .cloned()
            .collect();
        for name in remove_names {
            if let Some(entry) = self.tasks.remove(&name) {
                if let Err(e) = self.scheduler.remove(&entry.uuid).await {
                    tracing::warn!("failed to remove task '{}': {}", name, e);
                } else {
                    tracing::info!("removed task '{}'", name);
                }
            }
        }

        for (name, (schedule, fingerprint, task)) in desired {
            let unchanged = self.tasks.get(&name).is_some_and(|entry| {
                entry.enabled
                    && entry.cron == schedule
                    && entry.fingerprint == fingerprint
            });
            if unchanged {
                continue;
            }
            if let Some(old) = self.tasks.remove(&name) {
                if let Err(e) = self.scheduler.remove(&old.uuid).await {
                    tracing::warn!("failed to remove old job for task '{}': {}", name, e);
                }
            }
            match task.create_job(ctx) {
                Ok(job) => match self
                    .register_with_fingerprint(&name, &schedule, job, fingerprint)
                    .await
                {
                    Ok(()) => {}
                    Err(e) => tracing::warn!("failed to register task '{}': {:#}", name, e),
                },
                Err(e) => {
                    tracing::warn!("failed to create job for '{}': {:#}", name, e);
                }
            }
        }

        tracing::info!("task reconcile complete: {} active tasks", self.tasks.len());
        Ok(())
    }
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

/// Built-in tasks from daemon.toml plus file-based agent tasks from
/// `~/.omnish/tasks/<name>.toml`.
pub fn create_all_tasks_with_files(
    config: &omnish_common::config::TasksConfig,
    omnish_dir: &std::path::Path,
) -> Vec<Box<dyn ScheduledTask>> {
    let mut tasks = create_all_tasks(config);
    tasks.extend(crate::agent_task::load_agent_tasks(omnish_dir));
    tasks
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
        // disconnect_sweep is a system-level maintenance task with no
        // intended user configuration; its defaults are hardcoded in the
        // task itself and not surfaced in daemon.toml.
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

    #[test]
    fn test_create_all_tasks_with_files_loads_agent_file() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = crate::task_store::TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["host-a".to_string()],
            prompt: "collect status".to_string(),
            timeout_secs: 600,
        };
        crate::task_store::write_task_config(dir.path(), "host_health", cfg).unwrap();
        let config = omnish_common::config::TasksConfig::new();
        let all = create_all_tasks_with_files(&config, dir.path());
        let task = all
            .iter()
            .find(|t| t.name() == "host_health")
            .expect("agent task registered from file");
        assert_eq!(task.schedule(), "0 0 * * * *");
        assert!(task.enabled());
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
        fn create_job(&self, _ctx: &TaskContext) -> Result<Job> {
            Ok(Job::new_async(self.schedule.as_str(), |_uuid, _lock| {
                Box::pin(async {})
            })?)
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

    #[tokio::test]
    async fn test_reconcile_updates_only_changed_tasks() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = make_test_ctx(&dir);
        let mut mgr = TaskManager::new().await.unwrap();

        let initial = vec![make_task("a", "a1", true), make_task("b", "b1", true)];
        mgr.reload(&initial, &ctx).await.unwrap();
        let a1 = mgr.tasks["a"].uuid;
        let b1 = mgr.tasks["b"].uuid;

        // Same effective config: no job is re-registered.
        mgr.reload(&initial, &ctx).await.unwrap();
        assert_eq!(mgr.tasks["a"].uuid, a1);
        assert_eq!(mgr.tasks["b"].uuid, b1);

        // Only changed task A is re-registered; B keeps its UUID.
        let changed = vec![make_task("a", "a2", true), make_task("b", "b1", true)];
        mgr.reload(&changed, &ctx).await.unwrap();
        assert_ne!(mgr.tasks["a"].uuid, a1);
        assert_eq!(mgr.tasks["b"].uuid, b1);

        // Disabling/removing A leaves B untouched.
        let disabled = vec![make_task("a", "a2", false), make_task("b", "b1", true)];
        mgr.reload(&disabled, &ctx).await.unwrap();
        assert!(!mgr.tasks.contains_key("a"));
        assert_eq!(mgr.tasks["b"].uuid, b1);

        let deleted = vec![make_task("b", "b1", true)];
        mgr.reload(&deleted, &ctx).await.unwrap();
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
