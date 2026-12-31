//! Scheduled agent tasks: a long-lived task session thread driven by cron,
//! with tool calls routed to online headless client agents.

use crate::conversation_mgr::{ConversationManager, ThreadUsage};
use crate::host_registry::{HostAgent, HostRegistry};
use crate::plugin::{PluginManager, PluginType};
use crate::task_mgr::{JobGate, ScheduledTask, TaskContext};
use crate::task_store::{run_log_path, TaskFileConfig};
use crate::tool_registry::ToolRegistry;
use anyhow::Result;
use omnish_common::config::DaemonConfig;
use omnish_llm::backend::{
    CacheHint, CachedText, ContentBlock, LlmBackend, LlmRequest, StopReason, TaggedMessage,
    TriggerType, UseCase,
};
use omnish_llm::factory::{MultiBackend, SharedLlmBackend};
use omnish_protocol::message::{AgentToolCall, AgentToolCancel, AgentToolResult, Message};
use omnish_transport::rpc_server::PushRegistry;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio_cron_scheduler::Job;
use uuid::Uuid;

const MAX_TASK_ITERATIONS: usize = 100;
const COMPACT_TRANSCRIPT_BUDGET_CHARS: usize = 80_000;
const CANCEL_GRACE: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEnd {
    Completed,
    MaxIterations,
    MaxTokens,
}

#[derive(Debug, Clone, Copy)]
struct TaskTimedOut;

impl std::fmt::Display for TaskTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "task timed out")
    }
}

impl std::error::Error for TaskTimedOut {}

fn timed_out_err() -> anyhow::Error {
    anyhow::Error::new(TaskTimedOut)
}

#[derive(Debug, Clone, Copy)]
struct TaskCancelled;

impl std::fmt::Display for TaskCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "task cancelled")
    }
}

impl std::error::Error for TaskCancelled {}

fn cancelled_err() -> anyhow::Error {
    anyhow::Error::new(TaskCancelled)
}

#[derive(Default)]
pub struct TaskCancelToken {
    cancelled: AtomicBool,
    notify: tokio::sync::Notify,
}

impl TaskCancelToken {
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub async fn cancelled(&self) {
        loop {
            if self.is_cancelled() {
                return;
            }
            let notified = self.notify.notified();
            if self.is_cancelled() {
                return;
            }
            notified.await;
        }
    }
}

pub struct PendingAgentToolCall {
    pub conn_id: u64,
    pub sender: tokio::sync::oneshot::Sender<AgentToolResult>,
}

pub type PendingAgentToolCalls =
    Arc<tokio::sync::Mutex<HashMap<String, PendingAgentToolCall>>>;

/// Shared runtime state needed by agent tasks.
pub struct AgentTaskRuntime {
    pub host_registry: HostRegistry,
    pub tool_registry: Arc<ToolRegistry>,
    pub plugin_mgr: Arc<PluginManager>,
    pub pending_tool_calls: PendingAgentToolCalls,
    pub running_tasks: Arc<Mutex<HashSet<String>>>,
    pub task_cancels: Arc<Mutex<HashMap<String, Arc<TaskCancelToken>>>>,
    pub task_locks: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
}

pub fn is_task_running(runtime: &AgentTaskRuntime, name: &str) -> bool {
    runtime.running_tasks.lock().unwrap().contains(name)
}

pub fn request_task_cancel(runtime: &AgentTaskRuntime, name: &str) -> bool {
    let token = runtime.task_cancels.lock().unwrap().get(name).cloned();
    if let Some(token) = token {
        token.cancel();
        true
    } else {
        false
    }
}

fn task_op_lock(runtime: &AgentTaskRuntime, name: &str) -> Arc<tokio::sync::Mutex<()>> {
    let mut locks = runtime.task_locks.lock().unwrap();
    locks
        .entry(name.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Serialize management operations (compact/reset/delete) against task runs.
pub fn try_lock_task_operation(
    runtime: &AgentTaskRuntime,
    name: &str,
) -> Option<tokio::sync::OwnedMutexGuard<()>> {
    task_op_lock(runtime, name).try_lock_owned().ok()
}

/// Atomically claim a task run slot and register its cancel token before
/// returning. Holding the lease also holds the per-task operation lock.
pub struct TaskRunLease {
    op_guard: Option<tokio::sync::OwnedMutexGuard<()>>,
    running: Arc<Mutex<HashSet<String>>>,
    cancels: Arc<Mutex<HashMap<String, Arc<TaskCancelToken>>>>,
    name: String,
    token: Arc<TaskCancelToken>,
}

impl TaskRunLease {
    pub fn cancel_token(&self) -> Arc<TaskCancelToken> {
        Arc::clone(&self.token)
    }
}

impl Drop for TaskRunLease {
    fn drop(&mut self) {
        if let Ok(mut set) = self.running.lock() {
            set.remove(&self.name);
        }
        {
            let mut map = self.cancels.lock().unwrap();
            if map
                .get(&self.name)
                .is_some_and(|current| Arc::ptr_eq(current, &self.token))
            {
                map.remove(&self.name);
            }
        }
        let _ = self.op_guard.take();
    }
}

pub fn try_acquire_task_run(runtime: &AgentTaskRuntime, name: &str) -> Option<TaskRunLease> {
    let op_guard = task_op_lock(runtime, name).try_lock_owned().ok()?;
    let token = Arc::new(TaskCancelToken::default());
    runtime
        .task_cancels
        .lock()
        .unwrap()
        .insert(name.to_string(), Arc::clone(&token));
    runtime.running_tasks.lock().unwrap().insert(name.to_string());
    Some(TaskRunLease {
        op_guard: Some(op_guard),
        running: runtime.running_tasks.clone(),
        cancels: runtime.task_cancels.clone(),
        name: name.to_string(),
        token,
    })
}

pub struct AgentTask {
    name: String,
    schedule: String,
    enabled: bool,
    config: TaskFileConfig,
}

impl AgentTask {
    pub fn new(name: &str, config: TaskFileConfig) -> Self {
        let schedule = crate::task_mgr::normalize_cron(config.schedule.trim());
        let enabled = config.enabled;
        Self {
            name: name.to_string(),
            schedule,
            enabled,
            config,
        }
    }
}

impl ScheduledTask for AgentTask {
    fn name(&self) -> &str {
        &self.name
    }

    fn schedule(&self) -> &str {
        &self.schedule
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    fn config_fingerprint(&self) -> String {
        serde_json::to_string(&self.config).expect("serializable task config")
    }

    fn agent_config(&self) -> Option<&TaskFileConfig> {
        Some(&self.config)
    }

    fn defaults() -> HashMap<String, serde_json::Value> {
        HashMap::new()
    }

    fn create_job(&self, ctx: &TaskContext, gate: JobGate) -> Result<Job> {
        let name = self.name.clone();
        let schedule = self.schedule.clone();
        let ctx = ctx.clone();

        Ok(Job::new_async_tz(
            schedule.as_str(),
            chrono::Local,
            gate.clone().wrap(move |uuid, _lock| {
                let name = name.clone();
                let gate = gate.clone();
                let ctx = ctx.clone();
                Box::pin(async move {
                    match run_agent_task_from_ctx(&ctx, &name, &gate, uuid).await {
                        Ok(TaskEnd::Completed) => {}
                        Ok(end) => {
                            tracing::warn!("agent task '{}' ended incomplete: {:?}", name, end)
                        }
                        Err(e) => tracing::warn!("agent task '{}' failed: {:#}", name, e),
                    }
                })
            }),
        )?)
    }
}

/// Resolve the LLM backend for a task run. An explicit task model override
/// wins; otherwise the `task` use case is used (falling back to the global
/// default backend when that use case is unset).
pub fn resolve_task_backend(
    llm: &MultiBackend,
    model_override: Option<&str>,
) -> Result<Arc<dyn LlmBackend>, String> {
    match model_override.map(str::trim).filter(|model| !model.is_empty()) {
        Some(name) => llm.get_backend_by_name(name).ok_or_else(|| {
            format!("task model '{}' is not a configured LLM backend", name)
        }),
        None => Ok(llm.get_backend(UseCase::Task)),
    }
}

async fn run_agent_task_from_ctx_with_lease(
    ctx: &TaskContext,
    task_name: &str,
    config: &TaskFileConfig,
    run_id: Option<String>,
    lease: TaskRunLease,
) -> Result<TaskEnd> {
    let Some(runtime) = ctx.agent_runtime.as_ref() else {
        anyhow::bail!("agent runtime unavailable");
    };
    run_agent_task(
        task_name,
        &config.prompt,
        &config.targets,
        config.model.as_deref(),
        &ctx.conv_mgr,
        &ctx.llm_backend,
        &ctx.daemon_config,
        &ctx.daemon,
        runtime,
        config.timeout_secs,
        run_id,
        lease,
    )
    .await
}

async fn run_agent_task_from_ctx(
    ctx: &TaskContext,
    task_name: &str,
    gate: &JobGate,
    uuid: Uuid,
) -> Result<TaskEnd> {
    let Some(runtime) = ctx.agent_runtime.as_ref() else {
        anyhow::bail!("agent runtime unavailable");
    };
    let Some(lease) = try_acquire_task_run(runtime, task_name) else {
        tracing::info!("agent task '{}' is already running; skipping tick", task_name);
        return Ok(TaskEnd::Completed);
    };
    // A replacement may have been published while we acquired the lease.
    let Some(config) = gate.snapshot(uuid) else {
        return Ok(TaskEnd::Completed);
    };
    run_agent_task_from_ctx_with_lease(ctx, task_name, &config, None, lease).await
}

/// Trigger a task file run manually using an already-acquired run lease and
/// an explicit run_id.
pub async fn run_task_now(
    ctx: &TaskContext,
    task_name: &str,
    config: &TaskFileConfig,
    run_id: &str,
    lease: TaskRunLease,
) -> Result<TaskEnd> {
    run_agent_task_from_ctx_with_lease(
        ctx,
        task_name,
        config,
        Some(run_id.to_string()),
        lease,
    )
    .await
}

/// Compact a task session on demand (used by `/tasks session <name> compact`).
pub async fn compact_task_session(
    conv_mgr: &ConversationManager,
    backend: Arc<dyn LlmBackend>,
    thread_id: &str,
    language: &str,
) -> Result<bool> {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(600);
    compact_task_thread(conv_mgr, &backend, thread_id, language, false, deadline, None).await
}

fn now_ms() -> u64 {
    ConversationManager::now_ms()
}

fn task_workspace_display(task_name: &str) -> String {
    format!(
        "~/.omnish/tasks/{}",
        omnish_common::config::task_workspace_name(task_name)
    )
}

fn load_task_chat_prompt(omnish_dir: &Path) -> String {
    let base = omnish_llm::prompt::PromptManager::default_chat();
    let override_path = omnish_dir.join("prompts/chat.override.json");
    let pm = match std::fs::read_to_string(&override_path) {
        Ok(content) => match omnish_llm::prompt::PromptManager::from_json(&content) {
            Ok(overrides) => base.merge(overrides),
            Err(e) => {
                tracing::warn!("Malformed {}: {}", override_path.display(), e);
                base
            }
        },
        Err(_) => base,
    };
    pm.build()
}

/// A task target resolved once at the start of a run. Host-only targets bind
/// to one stable user+host identity; if multiple users match, configuration
/// must use `user@host` so a run can never switch users mid-flight.
#[derive(Debug, Clone)]
struct ResolvedTarget {
    selector: String,
    user: Option<String>,
    hostname: Option<String>,
    online_at_start: bool,
}

fn resolve_targets(agents: &[HostAgent], targets: &[String]) -> Result<Vec<ResolvedTarget>, String> {
    let mut resolved = Vec::new();
    for target in targets {
        let (user, host) = match target.split_once('@') {
            Some((u, h)) if !u.is_empty() && !h.is_empty() => (Some(u.to_string()), h.to_string()),
            Some(_) => {
                return Err(format!(
                    "invalid target '{}': expected host or user@host",
                    target
                ))
            }
            None => (None, target.clone()),
        };
        if let Some(user) = user {
            let online = agents.iter().any(|a| {
                a.user.eq_ignore_ascii_case(&user)
                    && omnish_common::host::hosts_match(&a.hostname, &host)
            });
            resolved.push(ResolvedTarget {
                selector: target.clone(),
                user: Some(user),
                hostname: Some(host),
                online_at_start: online,
            });
        } else {
            let matches: Vec<&HostAgent> = agents
                .iter()
                .filter(|a| omnish_common::host::hosts_match(&a.hostname, &host))
                .collect();
            match matches.len() {
                0 => resolved.push(ResolvedTarget {
                    selector: target.clone(),
                    user: None,
                    hostname: None,
                    online_at_start: false,
                }),
                1 => {
                    let agent = matches[0];
                    resolved.push(ResolvedTarget {
                        selector: target.clone(),
                        user: Some(agent.user.clone()),
                        hostname: Some(agent.hostname.clone()),
                        online_at_start: true,
                    });
                }
                _ => {
                    let mut users: Vec<String> = matches
                        .iter()
                        .map(|a| format!("{}@{}", a.user, a.hostname))
                        .collect();
                    users.sort();
                    return Err(format!(
                        "target '{}' matches multiple users ({}); use user@host",
                        target,
                        users.join(", ")
                    ));
                }
            }
        }
    }
    Ok(resolved)
}

fn find_resolved_agent<'a>(
    agents: &'a [HostAgent],
    target: &ResolvedTarget,
) -> Option<&'a HostAgent> {
    let user = target.user.as_deref()?;
    let hostname = target.hostname.as_deref()?;
    agents.iter().find(|a| {
        a.user.eq_ignore_ascii_case(user)
            && omnish_common::host::hosts_match(&a.hostname, hostname)
    })
}

fn build_task_reminder(
    task_name: &str,
    run_id: &str,
    targets: &[ResolvedTarget],
) -> String {
    let workspace = task_workspace_display(task_name);
    let mut lines = vec![
        "<task_context>".to_string(),
        format!("Task: {}", task_name),
        format!("Run ID: {}", run_id),
        format!("Current time: {}", chrono::Local::now().to_rfc3339()),
        "Target hosts (when calling a client tool, pass `host` as one of these exact values):".to_string(),
    ];
    for target in targets {
        let status = if target.online_at_start {
            "online"
        } else {
            "offline"
        };
        let identity = match (&target.user, &target.hostname) {
            (Some(user), Some(host)) => format!(" (bound to {}@{})", user, host),
            _ => String::new(),
        };
        lines.push(format!(
            "- {}: {}{}; workspace: {}",
            target.selector, status, identity, workspace
        ));
    }
    lines.push(
        "Client tools execute on the selected host in that host's task workspace.".to_string(),
    );
    lines.push("</task_context>".to_string());
    lines.join("\n")
}

fn build_task_tools(registry: &ToolRegistry, targets: &[String]) -> Vec<omnish_llm::tool::ToolDef> {
    let mut defs = Vec::new();
    for mut def in registry.all_defs() {
        let Some(ptype) = registry.plugin_type(&def.name) else {
            continue;
        };
        if ptype == PluginType::ClientTool {
            if let Some(obj) = def.input_schema.as_object_mut() {
                if let Some(props) = obj
                    .entry("properties")
                    .or_insert_with(|| serde_json::json!({}))
                    .as_object_mut()
                {
                    props.insert(
                        "host".to_string(),
                        serde_json::json!({
                            "type": "string",
                            "enum": targets,
                            "description": "Target client host for this tool call"
                        }),
                    );
                }
                match obj.get_mut("required").and_then(|v| v.as_array_mut()) {
                    Some(required) => {
                        if !required.iter().any(|v| v == "host") {
                            required.push(serde_json::json!("host"));
                        }
                    }
                    None => {
                        obj.insert("required".to_string(), serde_json::json!(["host"]));
                    }
                }
            }
        }
        defs.push(def);
    }
    defs
}

fn split_host_input(
    input: &serde_json::Value,
    targets: &[String],
) -> Result<(String, serde_json::Value), String> {
    let mut obj = match input {
        serde_json::Value::Object(map) => map.clone(),
        _ => serde_json::Map::new(),
    };
    let host = obj
        .remove("host")
        .and_then(|v| v.as_str().map(String::from));
    let host = match host {
        Some(h) if !h.is_empty() => h,
        _ if targets.len() == 1 => targets[0].clone(),
        _ => {
            return Err(format!(
                "missing 'host' argument; expected one of: {}",
                targets.join(", ")
            ))
        }
    };
    if !targets.iter().any(|t| t == &host) {
        return Err(format!(
            "host '{}' is not one of this task's targets: {}",
            host,
            targets.join(", ")
        ));
    }
    Ok((host, serde_json::Value::Object(obj)))
}

fn merge_params(target: &mut serde_json::Value, params: &HashMap<String, serde_json::Value>) {
    if let Some(obj) = target.as_object_mut() {
        for (k, v) in params {
            obj.insert(k.clone(), v.clone());
        }
    }
}

fn apply_tool_input_overrides(
    tool_name: &str,
    input: &mut serde_json::Value,
    runtime: &AgentTaskRuntime,
    daemon_config: &Arc<RwLock<DaemonConfig>>,
) {
    runtime.plugin_mgr.strip_configured_params(tool_name, input);
    if let Some(override_params) = runtime.tool_registry.override_params(tool_name) {
        merge_params(input, &override_params);
    }
    let config = daemon_config.read().unwrap();
    if let Some(config_params) = config.plugins.get(tool_name) {
        let filtered: HashMap<String, serde_json::Value> = config_params
            .iter()
            .filter(|(k, _)| k.as_str() != "enabled")
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        merge_params(input, &filtered);
    }
}

fn usage_tokens(u: &omnish_llm::backend::Usage) -> u64 {
    u.input_tokens
        + u.cache_read_input_tokens
        + u.cache_creation_input_tokens
        + u.output_tokens
}

fn usage_total_from_meta(meta: &crate::conversation_mgr::ThreadMeta) -> Option<u64> {
    meta.usage_last.as_ref().map(|u| {
        u.input_tokens
            + u.cache_read_input_tokens
            + u.cache_creation_input_tokens
            + u.output_tokens
    })
}

fn store_usage(
    conv_mgr: &ConversationManager,
    thread_id: &str,
    usage: &omnish_llm::backend::Usage,
    model: &str,
) {
    conv_mgr.update_meta(thread_id, |meta| {
        meta.usage_last = Some(ThreadUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
        });
        meta.last_model = Some(model.to_string());
    });
}

fn append_run_log(omnish_dir: &Path, task_name: &str, entry: &serde_json::Value) {
    use std::io::Write;
    let path = run_log_path(omnish_dir, task_name);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(file, "{}", serde_json::to_string(entry).unwrap_or_default());
    }
}

fn content_block_to_json(block: &ContentBlock) -> serde_json::Value {
    match block {
        ContentBlock::Thinking {
            thinking: t,
            signature,
        } => {
            let mut v = serde_json::json!({"type": "thinking", "thinking": t});
            if let Some(sig) = signature {
                v["signature"] = serde_json::Value::String(sig.clone());
            }
            v
        }
        ContentBlock::Text(t) => serde_json::json!({"type": "text", "text": t}),
        ContentBlock::ToolUse(tc) => {
            let mut v = serde_json::json!({
                "type": "tool_use",
                "id": tc.id,
                "name": tc.name,
                "input": tc.input,
            });
            if let Some(obj) = v.as_object_mut() {
                for (k, val) in &tc.extra {
                    obj.insert(k.clone(), val.clone());
                }
            }
            v
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_agent_task(
    task_name: &str,
    prompt: &str,
    targets: &[String],
    model_override: Option<&str>,
    conv_mgr: &Arc<ConversationManager>,
    llm_holder: &SharedLlmBackend,
    daemon_config: &Arc<RwLock<DaemonConfig>>,
    daemon: &Arc<crate::task_mgr::DaemonContext>,
    runtime: &AgentTaskRuntime,
    timeout_secs: u64,
    run_id: Option<String>,
    lease: TaskRunLease,
) -> Result<TaskEnd> {
    let cancel_token = lease.cancel_token();
    let _lease = lease;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(timeout_secs);

    let run_id = run_id.unwrap_or_else(|| Uuid::new_v4().to_string());
    let started_at = chrono::Local::now().to_rfc3339();
    let thread_id = conv_mgr.find_or_create_task_thread(task_name);
    let base_prompt = load_task_chat_prompt(&daemon.omnish_dir);
    let (auto_compact, compact_percent, language) = {
        let cfg = daemon_config.read().unwrap();
        (
            cfg.llm.auto_compact,
            cfg.llm.auto_compact_percent,
            cfg.client.language.clone(),
        )
    };

    let multi_backend = llm_holder.read().unwrap().clone();
    let meta = conv_mgr.load_meta(&thread_id);
    let backend: Arc<dyn LlmBackend> = match resolve_task_backend(&multi_backend, model_override) {
        Ok(backend) => backend,
        Err(e) => {
            append_run_log(
                &daemon.omnish_dir,
                task_name,
                &serde_json::json!({
                    "run_id": run_id,
                    "task": task_name,
                    "thread_id": thread_id,
                    "started_at": started_at,
                    "ended_at": chrono::Local::now().to_rfc3339(),
                    "iterations": 0,
                    "status": "error",
                    "stop_reason": "model_error",
                    "error": e,
                }),
            );
            return Err(anyhow::anyhow!(e));
        }
    };
    let context_window = if auto_compact && compact_percent > 0 {
        backend.context_window()
    } else {
        None
    };

    let agents: Vec<HostAgent> = runtime
        .host_registry
        .lock()
        .await
        .list()
        .into_iter()
        .cloned()
        .collect();
    let resolved_targets = match resolve_targets(&agents, targets) {
        Ok(v) => v,
        Err(e) => {
            append_run_log(
                &daemon.omnish_dir,
                task_name,
                &serde_json::json!({
                    "run_id": run_id,
                    "task": task_name,
                    "thread_id": thread_id,
                    "started_at": started_at,
                    "ended_at": chrono::Local::now().to_rfc3339(),
                    "iterations": 0,
                    "status": "error",
                    "error": e,
                }),
            );
            return Err(anyhow::anyhow!(e));
        }
    };
    let target_selectors: Vec<String> = resolved_targets
        .iter()
        .map(|t| t.selector.clone())
        .collect();
    let reminder = build_task_reminder(task_name, &run_id, &resolved_targets);
    let system_prompt = format!("{}\n\n{}", base_prompt, reminder);
    let tools = build_task_tools(&runtime.tool_registry, &target_selectors);

    // Auto compact before appending this run's trigger.
    if let Some(context_window) = context_window {
        let window = conv_mgr.load_raw_messages(&thread_id);
        let refs: Vec<&serde_json::Value> = window.iter().collect();
        let last_usage = usage_total_from_meta(&meta);
        let prompt_tokens = prompt.len().div_ceil(4) as u64;
        let used = crate::compact::estimate_context_tokens(last_usage, &refs)
            + prompt_tokens;
        let messages = crate::compact::estimate_context_tokens(None, &refs);
        if crate::compact::auto_compact_due(
            used,
            messages,
            Some(context_window),
            compact_percent,
        ) {
            if let Err(e) = compact_task_thread(
                conv_mgr,
                &backend,
                &thread_id,
                &language,
                false,
                deadline,
                Some(&cancel_token),
            )
            .await
            {
                let timed_out = e.downcast_ref::<TaskTimedOut>().is_some();
                let cancelled = e.downcast_ref::<TaskCancelled>().is_some();
                if timed_out || cancelled {
                    let (status, stop_reason) = if timed_out {
                        ("timeout", "timeout")
                    } else {
                        ("cancelled", "cancelled")
                    };
                    append_run_log(
                        &daemon.omnish_dir,
                        task_name,
                        &serde_json::json!({
                            "run_id": run_id,
                            "task": task_name,
                            "thread_id": thread_id,
                            "started_at": started_at,
                            "ended_at": chrono::Local::now().to_rfc3339(),
                            "iterations": 0,
                            "status": status,
                            "stop_reason": stop_reason,
                            "error": format!("{:#}", e),
                        }),
                    );
                    return Err(e);
                }
                tracing::warn!("agent task '{}' pre-run compaction failed: {:#}", task_name, e);
            }
        }
    }

    if cancel_token.is_cancelled() {
        append_run_log(
            &daemon.omnish_dir,
            task_name,
            &serde_json::json!({
                "run_id": run_id,
                "task": task_name,
                "thread_id": thread_id,
                "started_at": started_at,
                "ended_at": chrono::Local::now().to_rfc3339(),
                "iterations": 0,
                "status": "cancelled",
                "stop_reason": "cancelled",
                "error": "task cancelled",
            }),
        );
        return Err(cancelled_err());
    }

    let trigger = format!(
        "<task_trigger task=\"{}\" run_id=\"{}\" at=\"{}\">\n{}\n</task_trigger>",
        task_name,
        run_id,
        chrono::Local::now().to_rfc3339(),
        prompt
    );
    let mut window = conv_mgr.load_raw_messages(&thread_id);
    if crate::conversation_mgr::sanitize_orphaned_tool_use(&mut window) {
        conv_mgr.replace_messages(&thread_id, &window);
    }
    if window
        .last()
        .is_some_and(crate::conversation_mgr::is_user_message)
    {
        if let Some(last) = window.last_mut() {
            crate::conversation_mgr::merge_user_query_into_tail(
                last,
                &trigger,
                ConversationManager::now_ms(),
            );
        }
        conv_mgr.replace_messages(&thread_id, &window);
    } else {
        let mut user_msg = serde_json::json!({"role": "user", "content": trigger});
        ConversationManager::stamp_message_timestamp(&mut user_msg, ConversationManager::now_ms());
        conv_mgr.append_messages(&thread_id, &[user_msg.clone()]);
        window.push(user_msg);
    }

    let mut extra_messages: Vec<TaggedMessage> = window
        .into_iter()
        .map(|content| TaggedMessage::new(content, CacheHint::None))
        .collect();
    let mut iterations = 0usize;
    let mut last_usage: Option<omnish_llm::backend::Usage> = None;

    let result: Result<TaskEnd> = async {
        let mut end = TaskEnd::MaxIterations;
        for iteration in 0..MAX_TASK_ITERATIONS {
            iterations = iteration + 1;
            if cancel_token.is_cancelled() {
                return Err(cancelled_err());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(timed_out_err());
            }
            let req = LlmRequest {
                context: String::new(),
                query: None,
                trigger: TriggerType::Manual,
                session_ids: vec![],
                use_case: UseCase::Task,
                max_content_chars: backend.max_content_chars(),
                system_prompt: Some(CachedText {
                    text: system_prompt.clone(),
                    cache: CacheHint::Long,
                }),
                enable_thinking: Some(true),
                tools: tools.clone(),
                extra_messages: extra_messages.clone(),
            };
            let response = tokio::select! {
                biased;
                _ = cancel_token.cancelled() => return Err(cancelled_err()),
                res = tokio::time::timeout_at(
                    deadline,
                    crate::llm_pool::complete(backend.as_ref(), &req),
                ) => res.map_err(|_| timed_out_err())??,
            };
            if let Some(usage) = &response.usage {
                store_usage(conv_mgr, &thread_id, usage, &response.model);
                last_usage = Some(usage.clone());
            }

            let tool_calls: Vec<omnish_llm::tool::ToolCall> = response
                .tool_calls()
                .into_iter()
                .cloned()
                .collect();
            let execute_tools =
                !tool_calls.is_empty() && response.stop_reason != StopReason::MaxTokens;
            let mut assistant_content: Vec<serde_json::Value> = response
                .content
                .iter()
                .filter(|block| execute_tools || !matches!(block, ContentBlock::ToolUse(_)))
                .map(content_block_to_json)
                .collect();
            if assistant_content.is_empty() {
                assistant_content
                    .push(serde_json::json!({"type": "text", "text": "(empty response)"}));
            }
            let assistant_msg = serde_json::json!({
                "role": "assistant",
                "content": assistant_content,
            });
            conv_mgr.append_messages(&thread_id, std::slice::from_ref(&assistant_msg));
            extra_messages.push(TaggedMessage::new(assistant_msg, CacheHint::None));

            if !execute_tools {
                end = if response.stop_reason == StopReason::MaxTokens {
                    TaskEnd::MaxTokens
                } else {
                    TaskEnd::Completed
                };
                break;
            }

            let mut result_blocks = Vec::new();
            for tc in tool_calls {
                if cancel_token.is_cancelled() {
                    return Err(cancelled_err());
                }
                if tokio::time::Instant::now() >= deadline {
                    return Err(timed_out_err());
                }
                let (content, is_error) = execute_task_tool(
                    &tc,
                    task_name,
                    &run_id,
                    &thread_id,
                    &target_selectors,
                    &resolved_targets,
                    conv_mgr,
                    daemon_config,
                    daemon,
                    runtime,
                    deadline,
                    &cancel_token,
                )
                .await;
                result_blocks.push(serde_json::json!({
                    "type": "tool_result",
                    "tool_use_id": tc.id,
                    "content": content,
                    "is_error": is_error,
                }));
            }
            let tool_msg = serde_json::json!({
                "role": "user",
                "content": result_blocks,
            });
            conv_mgr.append_messages(&thread_id, std::slice::from_ref(&tool_msg));
            extra_messages.push(TaggedMessage::new(tool_msg, CacheHint::None));

            if cancel_token.is_cancelled() {
                return Err(cancelled_err());
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(timed_out_err());
            }

            // Auto compact between LLM calls when tool output grows the context.
            if let Some(context_window) = context_window {
                if let Some(usage) = &last_usage {
                    let refs: Vec<&serde_json::Value> =
                        extra_messages.iter().map(|m| &m.content).collect();
                    let used = crate::compact::estimate_context_tokens(
                        Some(usage_tokens(usage)),
                        &refs,
                    );
                    let messages = crate::compact::estimate_context_tokens(None, &refs);
                    if crate::compact::auto_compact_due(
                        used,
                        messages,
                        Some(context_window),
                        compact_percent,
                    ) {
                        match compact_task_thread(
                            conv_mgr,
                            &backend,
                            &thread_id,
                            &language,
                            true,
                            deadline,
                            Some(&cancel_token),
                        )
                        .await
                        {
                            Ok(true) => {
                                let fresh = conv_mgr.load_raw_messages(&thread_id);
                                extra_messages = fresh
                                    .into_iter()
                                    .map(|m| TaggedMessage::new(m, CacheHint::None))
                                    .collect();
                            }
                            Ok(false) => {}
                            Err(e) => {
                                if e.downcast_ref::<TaskTimedOut>().is_some()
                                    || e.downcast_ref::<TaskCancelled>().is_some()
                                {
                                    return Err(e);
                                }
                                tracing::warn!(
                                    "agent task '{}' mid-turn compaction failed: {:#}",
                                    task_name,
                                    e
                                );
                            }
                        }
                    }
                }
            }
        }
        Ok(end)
    }
    .await;

    let (status, stop_reason, error) = match &result {
        Ok(TaskEnd::Completed) => ("ok", None, None),
        Ok(TaskEnd::MaxIterations) => (
            "incomplete",
            Some("max_iterations"),
            Some(format!("reached maximum iterations ({})", MAX_TASK_ITERATIONS)),
        ),
        Ok(TaskEnd::MaxTokens) => (
            "incomplete",
            Some("max_tokens"),
            Some("model stopped at max output tokens".to_string()),
        ),
        Err(e) if e.downcast_ref::<TaskTimedOut>().is_some() => (
            "timeout",
            Some("timeout"),
            Some(format!("{:#}", e)),
        ),
        Err(e) if e.downcast_ref::<TaskCancelled>().is_some() => (
            "cancelled",
            Some("cancelled"),
            Some(format!("{:#}", e)),
        ),
        Err(e) => ("error", None, Some(format!("{:#}", e))),
    };
    append_run_log(
        &daemon.omnish_dir,
        task_name,
        &serde_json::json!({
            "run_id": run_id,
            "task": task_name,
            "thread_id": thread_id,
            "started_at": started_at,
            "ended_at": chrono::Local::now().to_rfc3339(),
            "iterations": iterations,
            "status": status,
            "stop_reason": stop_reason,
            "error": error,
        }),
    );
    if status == "incomplete" {
        tracing::warn!(
            "agent task '{}' ended incomplete: {}",
            task_name,
            stop_reason.unwrap_or("unknown")
        );
    }
    result
}

async fn compact_task_thread(
    conv_mgr: &ConversationManager,
    backend: &Arc<dyn LlmBackend>,
    thread_id: &str,
    language: &str,
    mid_turn: bool,
    deadline: tokio::time::Instant,
    cancel: Option<&TaskCancelToken>,
) -> Result<bool> {
    let (window, total) = match conv_mgr.snapshot_for_compact(thread_id) {
        Some(v) => v,
        None => return Ok(false),
    };
    if !crate::compact::has_content_to_compact(&window) {
        return Ok(false);
    }
    let budget = backend
        .max_content_chars()
        .unwrap_or(COMPACT_TRANSCRIPT_BUDGET_CHARS);
    let transcript = crate::compact::build_transcript(&window, budget);
    let req = LlmRequest {
        context: format!("<conversation>\n{}\n</conversation>", transcript),
        query: Some(omnish_llm::template::append_language_instruction(
            omnish_llm::template::COMPACT_PROMPT,
            language,
        )),
        trigger: TriggerType::Manual,
        session_ids: vec![],
        use_case: UseCase::Task,
        max_content_chars: backend.max_content_chars(),
        system_prompt: None,
        enable_thinking: Some(false),
        tools: vec![],
        extra_messages: vec![],
    };
    let response = match cancel {
        Some(cancel) => tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(cancelled_err()),
            res = tokio::time::timeout_at(
                deadline,
                crate::llm_pool::complete(backend.as_ref(), &req),
            ) => res.map_err(|_| timed_out_err())??,
        },
        None => tokio::time::timeout_at(
            deadline,
            crate::llm_pool::complete(backend.as_ref(), &req),
        )
        .await
        .map_err(|_| timed_out_err())??,
    };
    if !response.tool_calls().is_empty() {
        return Ok(false);
    }
    let summary = crate::strip_thinking_block(&response.text()).trim().to_string();
    if summary.is_empty() {
        return Ok(false);
    }
    let mut text = format!(
        "{}\n\n{}",
        omnish_llm::template::COMPACT_SUMMARY_HEADER,
        summary
    );
    if mid_turn {
        text.push_str("\n\n");
        text.push_str(omnish_llm::template::COMPACT_CONTINUE_HINT);
    }
    let mut msg = crate::compact::make_compact_message(&text, now_ms());
    msg[crate::compact::COMPACT_AUTO_FIELD] = serde_json::json!(true);
    conv_mgr
        .append_compact_summary(thread_id, total, msg)
        .map_err(|e| anyhow::anyhow!(e))?;
    conv_mgr.update_meta(thread_id, |meta| {
        meta.usage_last = None;
    });
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn execute_task_tool(
    tc: &omnish_llm::tool::ToolCall,
    task_name: &str,
    run_id: &str,
    thread_id: &str,
    targets: &[String],
    resolved_targets: &[ResolvedTarget],
    conv_mgr: &ConversationManager,
    daemon_config: &Arc<RwLock<DaemonConfig>>,
    daemon: &Arc<crate::task_mgr::DaemonContext>,
    runtime: &AgentTaskRuntime,
    deadline: tokio::time::Instant,
    cancel: &TaskCancelToken,
) -> (String, bool) {
    if cancel.is_cancelled() {
        return ("Task cancelled".to_string(), true);
    }
    if tc.name == crate::command_tool::TOOL_NAME {
        return (
            "Error: omnish_command is only available in interactive chat".to_string(),
            true,
        );
    }
    let plugin_type = runtime.tool_registry.plugin_type(&tc.name);
    match plugin_type {
        Some(PluginType::ClientTool) => {
            let (host, mut input) = match split_host_input(&tc.input, targets) {
                Ok(v) => v,
                Err(e) => return (e, true),
            };
            apply_tool_input_overrides(&tc.name, &mut input, runtime, daemon_config);
            let plugin_name = runtime
                .tool_registry
                .plugin_name(&tc.name)
                .unwrap_or_else(|| "builtin".to_string());
            let sandboxed = !conv_mgr
                .load_meta(thread_id)
                .sandbox_disabled
                .unwrap_or(false);
            let call = AgentToolCall {
                request_id: Uuid::new_v4().to_string(),
                call_id: tc.id.clone(),
                thread_id: thread_id.to_string(),
                run_id: run_id.to_string(),
                task_name: task_name.to_string(),
                host,
                plugin_name,
                tool_name: tc.name.clone(),
                input: serde_json::to_string(&input).unwrap_or_default(),
                sandboxed,
                timeout_ms: 0,
            };
            let result = call_agent_tool(
                runtime,
                &daemon.push_registry,
                resolved_targets,
                call,
                deadline,
                cancel,
            )
            .await;
            (result.content, result.is_error)
        }
        Some(PluginType::DaemonTool) => {
            let mut input = tc.input.clone();
            apply_tool_input_overrides(&tc.name, &mut input, runtime, daemon_config);
            let Some(exe) = runtime.plugin_mgr.plugin_executable(&tc.name) else {
                return (format!("Unknown daemon tool: {}", tc.name), true);
            };
            let (proxy, no_proxy) = {
                let cfg = daemon_config.read().unwrap();
                (
                    cfg.proxy.http_proxy.clone(),
                    cfg.proxy.no_proxy.clone(),
                )
            };
            let (result, _needs_summarization) = execute_daemon_plugin(
                &exe,
                &tc.name,
                &input,
                proxy.as_deref(),
                no_proxy.as_deref(),
                deadline,
                Some(cancel),
            )
            .await;
            (result.content, result.is_error)
        }
        None => (
            format!("Tool '{}' is not available in agent task sessions", tc.name),
            true,
        ),
    }
}

async fn call_agent_tool(
    runtime: &AgentTaskRuntime,
    push_registry: &PushRegistry,
    resolved_targets: &[ResolvedTarget],
    mut call: AgentToolCall,
    deadline: tokio::time::Instant,
    cancel_token: &TaskCancelToken,
) -> AgentToolResult {
    let request_id = call.request_id.clone();
    let error_result = |msg: String| AgentToolResult {
        request_id: request_id.clone(),
        call_id: call.call_id.clone(),
        thread_id: call.thread_id.clone(),
        content: msg,
        is_error: true,
        needs_summarization: false,
    };
    if cancel_token.is_cancelled() {
        return error_result("Task cancelled before tool dispatch".to_string());
    }
    let Some(target) = resolved_targets.iter().find(|t| t.selector == call.host) else {
        return error_result(format!(
            "Host '{}' is not a configured target for this task",
            call.host
        ));
    };
    let agents: Vec<HostAgent> = runtime
        .host_registry
        .lock()
        .await
        .list()
        .into_iter()
        .cloned()
        .collect();
    let Some(agent) = find_resolved_agent(&agents, target) else {
        let msg = match (&target.user, &target.hostname) {
            (Some(user), Some(host)) => format!(
                "Host '{}' (bound to {}@{}) is offline",
                call.host, user, host
            ),
            _ => format!("Host '{}' was offline at task start", call.host),
        };
        return error_result(msg);
    };
    if !agent.capabilities.iter().any(|c| c == "agent_tool") {
        return error_result(format!(
            "Host '{}' agent does not support tool calls (upgrade the client)",
            call.host
        ));
    }
    let conn_id = agent.conn_id;
    let tx = {
        let pushes = push_registry.lock().await;
        pushes.get(&conn_id).cloned()
    };
    let Some(tx) = tx else {
        return error_result(format!("Agent connection for '{}' is gone", call.host));
    };
    let remaining_ms = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis();
    if remaining_ms == 0 {
        return error_result(format!(
            "Task execution budget exhausted before calling '{}' on '{}'",
            call.tool_name, call.host
        ));
    }
    let (result_tx, mut result_rx) = tokio::sync::oneshot::channel();
    runtime
        .pending_tool_calls
        .lock()
        .await
        .insert(
            request_id.clone(),
            PendingAgentToolCall {
                conn_id,
                sender: result_tx,
            },
        );
    enum PermitOutcome<'a> {
        Permit(tokio::sync::mpsc::Permit<'a, Message>),
        Cancelled,
        Closed,
        TimedOut,
    }
    let permit_outcome = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => PermitOutcome::Cancelled,
        res = tokio::time::timeout_at(deadline, tx.reserve()) => match res {
            Ok(Ok(permit)) => PermitOutcome::Permit(permit),
            Ok(Err(_)) => PermitOutcome::Closed,
            Err(_) => PermitOutcome::TimedOut,
        },
    };
    let permit = match permit_outcome {
        PermitOutcome::Permit(permit) => permit,
        PermitOutcome::Cancelled => {
            runtime.pending_tool_calls.lock().await.remove(&request_id);
            return error_result("Task cancelled while waiting to dispatch tool".to_string());
        }
        PermitOutcome::Closed => {
            runtime.pending_tool_calls.lock().await.remove(&request_id);
            return error_result(format!(
                "Agent push channel for '{}' closed before dispatch",
                call.host
            ));
        }
        PermitOutcome::TimedOut => {
            runtime.pending_tool_calls.lock().await.remove(&request_id);
            return error_result(format!(
                "Timed out waiting for agent push queue to '{}'",
                call.host
            ));
        }
    };
    let remaining_ms = deadline
        .saturating_duration_since(tokio::time::Instant::now())
        .as_millis();
    if remaining_ms == 0 {
        drop(permit);
        runtime.pending_tool_calls.lock().await.remove(&request_id);
        return error_result(format!(
            "Task execution budget expired before dispatching '{}' on '{}'",
            call.tool_name, call.host
        ));
    }
    call.timeout_ms = remaining_ms.min(u64::MAX as u128) as u64;
    permit.send(Message::AgentToolCall(call.clone()));
    enum WaitOutcome {
        Done(Result<AgentToolResult, tokio::sync::oneshot::error::RecvError>),
        TimedOut,
        Cancelled,
    }
    let outcome = tokio::select! {
        biased;
        _ = cancel_token.cancelled() => WaitOutcome::Cancelled,
        res = tokio::time::timeout_at(deadline, &mut result_rx) => match res {
            Ok(done) => WaitOutcome::Done(done),
            Err(_) => WaitOutcome::TimedOut,
        },
    };
    match outcome {
        WaitOutcome::Done(Ok(result)) => {
            runtime.pending_tool_calls.lock().await.remove(&request_id);
            if result.request_id != request_id {
                error_result(format!(
                    "Received stale agent tool result request_id={} (expected {})",
                    result.request_id, request_id
                ))
            } else {
                result
            }
        }
        WaitOutcome::Done(Err(_)) => {
            runtime.pending_tool_calls.lock().await.remove(&request_id);
            error_result("Agent tool result channel closed".to_string())
        }
        WaitOutcome::TimedOut => {
            abort_agent_tool_call(
                runtime,
                &tx,
                &request_id,
                &call,
                &mut result_rx,
                "timed out",
            )
            .await
        }
        WaitOutcome::Cancelled => {
            abort_agent_tool_call(
                runtime,
                &tx,
                &request_id,
                &call,
                &mut result_rx,
                "was cancelled",
            )
            .await
        }
    }
}

async fn abort_agent_tool_call(
    runtime: &AgentTaskRuntime,
    tx: &tokio::sync::mpsc::Sender<Message>,
    request_id: &str,
    call: &AgentToolCall,
    result_rx: &mut tokio::sync::oneshot::Receiver<AgentToolResult>,
    reason: &str,
) -> AgentToolResult {
    let error_result = |msg: String| AgentToolResult {
        request_id: request_id.to_string(),
        call_id: call.call_id.clone(),
        thread_id: call.thread_id.clone(),
        content: msg,
        is_error: true,
        needs_summarization: false,
    };
    let cancel_deadline = tokio::time::Instant::now() + CANCEL_GRACE;
    let cancel = Message::AgentToolCancel(AgentToolCancel {
        request_id: request_id.to_string(),
        thread_id: call.thread_id.clone(),
        call_id: call.call_id.clone(),
    });
    match tokio::time::timeout_at(cancel_deadline, tx.reserve()).await {
        Ok(Ok(permit)) => permit.send(cancel),
        Ok(Err(_)) => {
            runtime.pending_tool_calls.lock().await.remove(request_id);
            return error_result(format!(
                "Agent tool '{}' {} on '{}' and the agent connection is gone",
                call.tool_name, reason, call.host
            ));
        }
        Err(_) => {
            runtime.pending_tool_calls.lock().await.remove(request_id);
            return error_result(format!(
                "Agent tool '{}' {} on '{}' and cancellation could not be queued",
                call.tool_name, reason, call.host
            ));
        }
    }
    match tokio::time::timeout_at(cancel_deadline, result_rx).await {
        Ok(Ok(_result)) => {
            runtime.pending_tool_calls.lock().await.remove(request_id);
            error_result(format!(
                "Agent tool '{}' {} on '{}' and was cancelled",
                call.tool_name, reason, call.host
            ))
        }
        Ok(Err(_)) => {
            runtime.pending_tool_calls.lock().await.remove(request_id);
            error_result(format!(
                "Agent tool '{}' {} on '{}' and result channel closed",
                call.tool_name, reason, call.host
            ))
        }
        Err(_) => {
            runtime.pending_tool_calls.lock().await.remove(request_id);
            error_result(format!(
                "Agent tool '{}' {} on '{}' and cancellation was not acknowledged",
                call.tool_name, reason, call.host
            ))
        }
    }
}

fn kill_plugin_process_group(pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid {
        use nix::sys::signal::{kill, Signal};
        use nix::unistd::Pid;
        let _ = kill(Pid::from_raw(-(pid as i32)), Signal::SIGKILL);
    }
    #[cfg(not(unix))]
    let _ = pid;
}

async fn execute_daemon_plugin(
    executable: &Path,
    tool_name: &str,
    input: &serde_json::Value,
    proxy: Option<&str>,
    no_proxy: Option<&str>,
    deadline: tokio::time::Instant,
    cancel: Option<&TaskCancelToken>,
) -> (omnish_llm::tool::ToolResult, bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let error_result = |content: String| {
        (
            omnish_llm::tool::ToolResult {
                tool_use_id: String::new(),
                content,
                is_error: true,
            },
            false,
        )
    };
    if cancel.is_some_and(|c| c.is_cancelled()) {
        return error_result(format!("Plugin '{}' cancelled", tool_name));
    }
    let request = serde_json::json!({ "name": tool_name, "input": input });
    let mut cmd = tokio::process::Command::new(executable);
    cmd.kill_on_drop(true)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    #[cfg(unix)]
    cmd.process_group(0);
    if let Some(proxy_url) = proxy {
        cmd.env("HTTP_PROXY", proxy_url)
            .env("HTTPS_PROXY", proxy_url)
            .env("http_proxy", proxy_url)
            .env("https_proxy", proxy_url);
    }
    if let Some(no_proxy_str) = no_proxy {
        cmd.env("NO_PROXY", no_proxy_str)
            .env("no_proxy", no_proxy_str);
    }
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            return error_result(format!(
                "Failed to spawn plugin '{}': {}",
                executable.display(),
                e
            ))
        }
    };
    let pid = child.id();
    let stdin_data = serde_json::to_string(&request).unwrap();
    let mut task = tokio::spawn(async move {
        let stdout_task = child.stdout.take().map(|mut stdout| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = stdout.read_to_end(&mut buf).await;
                buf
            })
        });
        let stderr_task = child.stderr.take().map(|mut stderr| {
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let _ = stderr.read_to_end(&mut buf).await;
                buf
            })
        });
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(stdin_data.as_bytes()).await;
            let _ = stdin.write_all(b"\n").await;
            drop(stdin);
        }
        let status = child.wait().await?;
        let stdout = match stdout_task {
            Some(task) => task.await.unwrap_or_default(),
            None => Vec::new(),
        };
        let stderr = match stderr_task {
            Some(task) => task.await.unwrap_or_default(),
            None => Vec::new(),
        };
        Ok::<_, std::io::Error>((status, stdout, stderr))
    });

    type PluginTaskResult =
        Result<(std::process::ExitStatus, Vec<u8>, Vec<u8>), std::io::Error>;
    enum PluginWait {
        Done(Result<PluginTaskResult, tokio::task::JoinError>),
        TimedOut,
        Cancelled,
    }
    let wait = match cancel {
        Some(cancel) => tokio::select! {
            biased;
            _ = cancel.cancelled() => PluginWait::Cancelled,
            res = tokio::time::timeout_at(deadline, &mut task) => match res {
                Ok(joined) => PluginWait::Done(joined),
                Err(_) => PluginWait::TimedOut,
            },
        },
        None => match tokio::time::timeout_at(deadline, &mut task).await {
            Ok(joined) => PluginWait::Done(joined),
            Err(_) => PluginWait::TimedOut,
        },
    };

    match wait {
        PluginWait::Done(Ok(Ok((status, stdout, stderr)))) => {
            if !status.success() {
                return error_result(format!(
                    "Plugin exited with {}: {}",
                    status,
                    String::from_utf8_lossy(&stderr).trim()
                ));
            }
            #[derive(serde::Deserialize)]
            struct PluginResponse {
                content: String,
                #[serde(default)]
                is_error: bool,
                #[serde(default)]
                needs_summarization: bool,
            }
            match serde_json::from_str::<PluginResponse>(
                String::from_utf8_lossy(&stdout).trim(),
            ) {
                Ok(resp) => (
                    omnish_llm::tool::ToolResult {
                        tool_use_id: String::new(),
                        content: resp.content,
                        is_error: resp.is_error,
                    },
                    resp.needs_summarization,
                ),
                Err(e) => error_result(format!("Invalid plugin response: {e}")),
            }
        }
        PluginWait::Done(Ok(Err(e))) => error_result(format!("Plugin I/O error: {e}")),
        PluginWait::Done(Err(e)) => error_result(format!("Plugin task failed: {e}")),
        PluginWait::TimedOut => {
            kill_plugin_process_group(pid);
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
            task.abort();
            error_result(format!("Plugin '{}' timed out", tool_name))
        }
        PluginWait::Cancelled => {
            kill_plugin_process_group(pid);
            let _ = tokio::time::timeout(Duration::from_secs(2), &mut task).await;
            task.abort();
            error_result(format!("Plugin '{}' cancelled", tool_name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn agent(user: &str, host: &str, conn_id: u64) -> HostAgent {
        HostAgent {
            conn_id,
            user: user.to_string(),
            hostname: host.to_string(),
            client_addr: None,
            platform: "linux".to_string(),
            os_version: "test".to_string(),
            version: "0.9.5".to_string(),
            capabilities: vec!["agent_tool".to_string()],
            last_seen_ms: 0,
        }
    }

    #[test]
    fn build_task_tools_excludes_omnish_command() {
        let registry = ToolRegistry::new();
        crate::command_tool::register(&registry);
        let tools = build_task_tools(&registry, &[]);
        assert!(tools
            .iter()
            .all(|tool| tool.name != crate::command_tool::TOOL_NAME));
    }

    #[test]
    fn split_host_input_requires_configured_target() {
        let targets = vec!["huan@mbpro".to_string(), "titan".to_string()];
        let input = serde_json::json!({"command": "uname", "host": "huan@mbpro"});
        let (host, rest) = split_host_input(&input, &targets).unwrap();
        assert_eq!(host, "huan@mbpro");
        assert_eq!(rest.get("host"), None);
        assert_eq!(rest["command"], "uname");

        let bad = serde_json::json!({"command": "uname", "host": "other"});
        assert!(split_host_input(&bad, &targets).is_err());

        // Single-host tasks default to that host when omitted.
        let single = vec!["titan".to_string()];
        let (host, _) = split_host_input(&serde_json::json!({"command":"x"}), &single).unwrap();
        assert_eq!(host, "titan");
    }

    #[test]
    fn resolve_targets_binds_host_only_target_stably() {
        let agents = vec![agent("bob", "titan", 1)];
        let targets = vec!["titan".to_string()];
        let resolved = resolve_targets(&agents, &targets).unwrap();
        assert_eq!(resolved[0].user.as_deref(), Some("bob"));
        assert!(resolved[0].online_at_start);

        // Another user appearing later must not steal the bound target.
        let agents_later = vec![agent("alice", "titan", 2), agent("bob", "titan", 1)];
        let bound = find_resolved_agent(&agents_later, &resolved[0]).unwrap();
        assert_eq!(bound.user, "bob");

        // And if the bound user goes offline, we do not switch to alice.
        let agents_bob_gone = vec![agent("alice", "titan", 2)];
        assert!(find_resolved_agent(&agents_bob_gone, &resolved[0]).is_none());
    }

    #[test]
    fn resolve_targets_rejects_ambiguous_host_only_target() {
        let agents = vec![agent("bob", "titan", 1), agent("alice", "titan.local", 2)];
        let err = resolve_targets(&agents, &["titan".to_string()]).unwrap_err();
        assert!(err.contains("multiple users"), "{}", err);
        // Explicit user@host remains unambiguous.
        let resolved = resolve_targets(&agents, &["alice@titan".to_string()]).unwrap();
        assert_eq!(resolved[0].user.as_deref(), Some("alice"));
        assert!(find_resolved_agent(&agents, &resolved[0]).is_some());
    }

    #[test]
    fn resolve_targets_keeps_explicit_user_and_normalized_host() {
        let agents = vec![agent("huan", "MBProM4HF-3.local", 7)];
        let resolved = resolve_targets(&agents, &["huan@mbprom4hf-3".to_string()]).unwrap();
        assert_eq!(
            find_resolved_agent(&agents, &resolved[0]).unwrap().conn_id,
            7
        );
        let resolved = resolve_targets(&agents, &["other@mbprom4hf-3".to_string()]).unwrap();
        assert!(find_resolved_agent(&agents, &resolved[0]).is_none());
    }

    fn test_multi_backend(task_use_case: Option<&str>) -> MultiBackend {
        use omnish_common::config::{LlmBackendConfig, LlmConfig};
        let mut llm = LlmConfig::default();
        llm.backends.clear();
        for name in ["chat-backend", "task-backend", "default-backend"] {
            llm.backends.insert(name.to_string(), LlmBackendConfig {
                backend_type: "openai-compat".to_string(),
                model: "gpt-4o".to_string(),
                api_key_cmd: Some("echo sk-test-key".to_string()),
                base_url: Some("https://api.openai.com/v1".to_string()),
                use_proxy: false,
                context_window: None,
                max_content_chars: None,
                supports_vision: None,
            });
        }
        llm.default = "default-backend".to_string();
        llm.use_cases.clear();
        llm.use_cases.insert("chat".to_string(), "chat-backend".to_string());
        if let Some(task) = task_use_case {
            llm.use_cases.insert("task".to_string(), task.to_string());
        }
        MultiBackend::new(&llm, None, None).unwrap()
    }

    #[test]
    fn resolve_task_backend_uses_task_use_case_and_override() {
        let default_fallback = test_multi_backend(None);
        assert_eq!(
            resolve_task_backend(&default_fallback, None).unwrap().name(),
            "default-backend"
        );

        let with_task = test_multi_backend(Some("task-backend"));
        assert_eq!(
            resolve_task_backend(&with_task, None).unwrap().name(),
            "task-backend"
        );
        assert_eq!(
            resolve_task_backend(&with_task, Some("chat-backend")).unwrap().name(),
            "chat-backend"
        );
        let err = match resolve_task_backend(&with_task, Some("missing")) {
            Ok(_) => panic!("missing backend should fail"),
            Err(e) => e,
        };
        assert!(err.contains("missing"), "{}", err);
    }

    #[test]
    fn agent_task_fingerprint_includes_model_override() {
        let base = TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["test@host".to_string()],
            prompt: "p".to_string(),
            timeout_secs: 600,
            model: None,
        };
        let with_model = TaskFileConfig {
            model: Some("task-backend".to_string()),
            ..base.clone()
        };
        let a = AgentTask::new("demo", base);
        let b = AgentTask::new("demo", with_model);
        assert_ne!(a.config_fingerprint(), b.config_fingerprint());
    }

    #[test]
    fn agent_task_fingerprint_preserves_target_boundaries() {
        let base = TaskFileConfig {
            schedule: "0 * * * *".to_string(),
            enabled: true,
            targets: vec!["test@host".to_string(), "test@second".to_string()],
            prompt: "p".to_string(),
            timeout_secs: 600,
            model: None,
        };
        let merged = TaskFileConfig {
            targets: vec!["test@host,test@second".to_string()],
            ..base.clone()
        };
        let a = AgentTask::new("demo", base);
        let b = AgentTask::new("demo", merged);
        assert_ne!(a.config_fingerprint(), b.config_fingerprint());
    }

    #[test]
    fn task_workspace_name_is_path_safe_and_distinct() {
        assert_eq!(
            omnish_common::config::task_workspace_name("../evil/task"),
            "%2E%2E%2Fevil%2Ftask"
        );
        assert_eq!(
            omnish_common::config::task_workspace_name("host_health-1"),
            "host_health-1"
        );
        assert_eq!(
            omnish_common::config::task_workspace_name("..."),
            "%2E%2E%2E"
        );
        assert_ne!(
            omnish_common::config::task_workspace_name("巡检"),
            omnish_common::config::task_workspace_name("备份")
        );
        assert!(!omnish_common::config::task_workspace_name("巡检").contains('/'));
    }
}
