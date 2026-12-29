//! Headless background agent (`omnish agent`).
//!
//! Connects to the daemon as a per-user host agent, registers with
//! `HostHello`, and syncs the plugin bundle. It never touches a PTY,
//! raw mode, or terminal UI.
//!
//! Subcommands `install/enable/disable/status/uninstall` manage the
//! per-user OS service (systemd user unit or macOS LaunchAgent).

use crate::agent_service;
use crate::client_plugin::{ClientPluginManager, PluginOutput};
use crate::panic_hook;
use anyhow::{Context, Result};
use fs2::FileExt;
use omnish_common::config::{load_client_config, omnish_dir, ClientConfig, ClientSandboxConfig};
use omnish_protocol::message::*;
use omnish_transport::rpc_client::RpcClient;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const HEARTBEAT_INTERVAL_SECS: u64 = 30;
const HEARTBEAT_TIMEOUT_SECS: u64 = 10;
const PLUGIN_SYNC_INTERVAL_SECS: u64 = 300;
/// First daemon protocol version that understands `HostHello`.
const MIN_AGENT_PROTOCOL_VERSION: u32 = 27;

const USAGE: &str = "Usage: omnish agent [install|enable|disable|status|uninstall]

Without a subcommand, runs the headless agent in the foreground.";

#[derive(Clone)]
struct AgentConnectionState {
    generation: Arc<AtomicU64>,
    connected: Arc<AtomicBool>,
}

impl AgentConnectionState {
    fn new() -> Self {
        Self {
            generation: Arc::new(AtomicU64::new(0)),
            connected: Arc::new(AtomicBool::new(true)),
        }
    }

    fn disconnect(&self) {
        self.generation.fetch_add(1, Ordering::SeqCst);
        self.connected.store(false, Ordering::SeqCst);
    }

    fn reconnect(&self) {
        self.connected.store(true, Ordering::SeqCst);
    }

    fn is_connected(&self) -> bool {
        self.connected.load(Ordering::SeqCst)
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    fn is_current(&self, generation: u64) -> bool {
        self.connected.load(Ordering::SeqCst)
            && self.generation.load(Ordering::SeqCst) == generation
    }
}

pub async fn run_cli(args: &[String]) -> Result<()> {
    match args.first().map(String::as_str) {
        None | Some("run") => run_agent().await,
        Some("install") => finish(agent_service::install()),
        Some("enable") => finish(agent_service::enable()),
        Some("disable") => finish(agent_service::disable()),
        Some("uninstall") => finish(agent_service::uninstall()),
        Some("status") => finish(agent_service::status()),
        Some("help") | Some("-h") | Some("--help") => {
            println!("{USAGE}");
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown agent subcommand '{}'\n{}", other, USAGE),
    }
}

fn finish(result: Result<String>) -> Result<()> {
    println!("{}", result?);
    Ok(())
}

async fn run_agent() -> Result<()> {
    init_agent_logging()?;

    // Single instance per user. Keep the file handle alive for the process lifetime.
    let _lock = match acquire_instance_lock()? {
        Some(file) => file,
        None => {
            tracing::warn!("another omnish agent is already running for this user; exiting");
            return Ok(());
        }
    };

    let config = load_client_config().unwrap_or_default();
    let hostname = current_hostname();
    let hello = host_hello(&config, &hostname);
    let daemon_addr = std::env::var("OMNISH_SOCKET")
        .unwrap_or_else(|_| config.daemon_addr.clone());
    let token_path = omnish_common::auth::default_token_path();
    let token = omnish_common::auth::load_token(&token_path)
        .with_context(|| format!("load auth token from {}", token_path.display()))?;
    let plugin_manager = Arc::new(ClientPluginManager::new(
        config.sandbox.enabled,
        &config.sandbox.backend,
    ));
    let sandbox_config = Arc::new(config.sandbox.clone());
    let active_tool_calls: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let task_gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let connection_state = AgentConnectionState::new();

    let plugin_sync_notify = Arc::new(tokio::sync::Notify::new());
    let rpc = connect_agent(
        &daemon_addr,
        token,
        hello.clone(),
        plugin_sync_notify.clone(),
        Arc::clone(&active_tool_calls),
        connection_state.clone(),
    )
    .await
    .with_context(|| format!("connect headless agent to {}", daemon_addr))?;

    tracing::info!(
        "omnish agent started: user={} host={} daemon={}",
        hello.user,
        hello.hostname,
        daemon_addr
    );

    tokio::spawn(plugin_sync_loop(
        rpc.clone(),
        hostname,
        plugin_sync_notify,
    ));

    let mut heartbeat = tokio::time::interval(Duration::from_secs(HEARTBEAT_INTERVAL_SECS));
    heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // The initial HostHello happens in the reconnect callback.
    heartbeat.tick().await;

    loop {
        tokio::select! {
            _ = heartbeat.tick() => {
                heartbeat_once(&rpc, &hello).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(50)) => {
                // Drain pushes so the daemon's push writer never blocks.
                // AgentToolCall runs detached; other interactive-client
                // pushes are ignored.
                while let Some(msg) = rpc.try_recv_push().await {
                    // Messages left in the old queue after a disconnect must
                    // never start work; the new queue is swapped in before
                    // reconnect() flips this back to true.
                    if !connection_state.is_connected() {
                        tracing::debug!(
                            "agent discarding queued push while disconnected: {:?}",
                            std::mem::discriminant(&msg)
                        );
                        continue;
                    }
                    let generation = connection_state.current_generation();
                    match msg {
                        Message::AgentToolCall(call) => {
                            // Register synchronously before spawning so a
                            // cancel cannot race ahead of the handler.
                            let cancel = Arc::new(AtomicBool::new(false));
                            active_tool_calls
                                .lock()
                                .unwrap()
                                .insert(call.request_id.clone(), Arc::clone(&cancel));
                            let rpc = rpc.clone();
                            let manager = Arc::clone(&plugin_manager);
                            let sandbox = Arc::clone(&sandbox_config);
                            let active = Arc::clone(&active_tool_calls);
                            let gates = Arc::clone(&task_gates);
                            let state = connection_state.clone();
                            tokio::spawn(async move {
                                handle_agent_tool_call(
                                    call,
                                    rpc,
                                    manager,
                                    sandbox,
                                    active,
                                    gates,
                                    cancel,
                                    state,
                                    generation,
                                )
                                .await;
                            });
                        }
                        Message::AgentToolCancel(cancel) => {
                            let map = active_tool_calls.lock().unwrap();
                            if let Some(flag) = map.get(&cancel.request_id) {
                                flag.store(true, Ordering::Relaxed);
                            } else {
                                tracing::debug!(
                                    "AgentToolCancel for unknown/finished request_id={}",
                                    cancel.request_id
                                );
                            }
                        }
                        other => {
                            tracing::debug!(
                                "agent ignoring pushed message: {:?}",
                                std::mem::discriminant(&other)
                            );
                        }
                    }
                }
            }
        }
    }
}

async fn heartbeat_once(rpc: &RpcClient, hello: &HostHello) {
    heartbeat_once_with_timeout(
        rpc,
        hello,
        Duration::from_secs(HEARTBEAT_TIMEOUT_SECS),
    )
    .await;
}

async fn heartbeat_once_with_timeout(rpc: &RpcClient, hello: &HostHello, timeout: Duration) {
    match tokio::time::timeout(timeout, rpc.call(Message::HostHello(hello.clone()))).await {
        Ok(Ok(Message::Ack)) => {}
        Ok(Ok(other)) => tracing::debug!(
            "agent heartbeat: unexpected reply {:?}",
            std::mem::discriminant(&other)
        ),
        Ok(Err(e)) => tracing::debug!("agent heartbeat failed: {:#}", e),
        Err(_) => {
            tracing::warn!(
                "agent heartbeat: no Ack within {}s, forcing reconnect",
                timeout.as_secs()
            );
            rpc.force_disconnect().await;
        }
    }
}

async fn plugin_sync_loop(
    rpc: RpcClient,
    hostname: String,
    notify: Arc<tokio::sync::Notify>,
) {
    let mut interval = tokio::time::interval(Duration::from_secs(PLUGIN_SYNC_INTERVAL_SECS));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tokio::select! {
            _ = interval.tick() => {}
            _ = notify.notified() => {}
        }
        // Network I/O inside sync_plugin_bundle is bounded by
        // PLUGIN_SYNC_IO_TIMEOUT; extraction/cleanup runs to completion here
        // and is awaited before the next sync can start, so two syncs never
        // touch the plugins directory concurrently.
        match crate::sync_plugin_bundle(&rpc, &hostname).await {
            Ok(()) => tracing::debug!("agent plugin sync completed"),
            Err(e) => tracing::warn!("agent plugin sync failed: {:#}", e),
        }
    }
}

fn init_agent_logging() -> Result<()> {
    let log_dir = omnish_dir().join("logs");
    std::fs::create_dir_all(&log_dir)?;
    let log_path = log_dir.join("agent.log");
    panic_hook::set_log_file(log_path.clone());

    if let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
    {
        use tracing_subscriber::layer::SubscriberExt;
        use tracing_subscriber::util::SubscriberInitExt;
        let filter = tracing_subscriber::EnvFilter::new("debug");
        let layer = tracing_subscriber::fmt::layer()
            .with_writer(std::sync::Mutex::new(file))
            .with_ansi(false);
        let _ = tracing_subscriber::registry()
            .with(filter)
            .with(layer)
            .try_init();
    }
    panic_hook::install();
    Ok(())
}

fn acquire_instance_lock() -> Result<Option<std::fs::File>> {
    let dir = omnish_dir();
    std::fs::create_dir_all(&dir)?;
    let path = dir.join("agent.lock");
    let file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&path)
        .with_context(|| format!("open agent lock {}", path.display()))?;
    match file.try_lock_exclusive() {
        Ok(()) => Ok(Some(file)),
        Err(_) => Ok(None),
    }
}

fn current_user() -> String {
    std::env::var("USER")
        .or_else(|_| std::env::var("USERNAME"))
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "unknown".to_string())
}

fn current_hostname() -> String {
    nix::unistd::gethostname()
        .ok()
        .and_then(|h| h.into_string().ok())
        .filter(|s| !s.trim().is_empty())
        .or_else(|| std::env::var("HOSTNAME").ok())
        .unwrap_or_else(|| "localhost".to_string())
}

fn os_version() -> String {
    std::process::Command::new("uname")
        .arg("-r")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn host_hello(config: &ClientConfig, hostname: &str) -> HostHello {
    HostHello {
        user: current_user(),
        hostname: hostname.to_string(),
        client_addr: config.client_addr.clone(),
        platform: std::env::consts::OS.to_string(),
        os_version: os_version(),
        version: omnish_common::VERSION.to_string(),
        capabilities: vec!["agent_tool".to_string()],
    }
}

fn cancelled_output() -> PluginOutput {
    PluginOutput {
        content: "Tool cancelled".to_string(),
        is_error: true,
        needs_summarization: false,
    }
}

fn timed_out_output(tool_name: &str, timeout_ms: u64) -> PluginOutput {
    PluginOutput {
        content: format!("Tool '{}' timed out after {}ms", tool_name, timeout_ms),
        is_error: true,
        needs_summarization: false,
    }
}

fn cancel_all_active_calls(active: &Mutex<HashMap<String, Arc<AtomicBool>>>) {
    if let Ok(map) = active.lock() {
        for flag in map.values() {
            flag.store(true, Ordering::Relaxed);
        }
    }
}

enum GateError {
    Cancelled,
    TimedOut,
}

async fn acquire_task_gate(
    gate: Arc<tokio::sync::Mutex<()>>,
    cancel: &AtomicBool,
    deadline: Option<tokio::time::Instant>,
) -> Result<tokio::sync::OwnedMutexGuard<()>, GateError> {
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(GateError::Cancelled);
        }
        let step = match deadline {
            Some(deadline) => {
                let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
                if remaining.is_zero() {
                    return Err(GateError::TimedOut);
                }
                remaining.min(Duration::from_millis(10))
            }
            None => Duration::from_millis(10),
        };
        match tokio::time::timeout(step, Arc::clone(&gate).lock_owned()).await {
            Ok(guard) => {
                if cancel.load(Ordering::Relaxed) {
                    drop(guard);
                    return Err(GateError::Cancelled);
                }
                if let Some(deadline) = deadline {
                    if tokio::time::Instant::now() >= deadline {
                        drop(guard);
                        return Err(GateError::TimedOut);
                    }
                }
                return Ok(guard);
            }
            Err(_) => continue,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_agent_tool_call(
    call: AgentToolCall,
    rpc: RpcClient,
    manager: Arc<ClientPluginManager>,
    sandbox: Arc<ClientSandboxConfig>,
    active_calls: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    task_gates: Arc<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    cancel: Arc<AtomicBool>,
    connection_state: AgentConnectionState,
    received_generation: u64,
) {
    let start = std::time::Instant::now();
    if !connection_state.is_current(received_generation) {
        active_calls.lock().unwrap().remove(&call.request_id);
        tracing::info!(
            "dropping task tool call from stale connection request_id={}",
            call.request_id
        );
        return;
    }
    let deadline = if call.timeout_ms > 0 {
        Some(tokio::time::Instant::now() + Duration::from_millis(call.timeout_ms))
    } else {
        None
    };
    let gate = {
        let mut gates = task_gates.lock().unwrap();
        gates
            .entry(call.task_name.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    };
    // Same-task calls are serialized on the agent: a retry after a reconnect
    // waits until the previous plugin process group has exited. Gate waiting
    // shares the call's deadline and is abortable on cancellation.
    let permit = acquire_task_gate(gate, &cancel, deadline).await;
    let output = match permit {
        Ok(permit) => {
            if cancel.load(Ordering::Relaxed)
                || !connection_state.is_current(received_generation)
            {
                drop(permit);
                cancelled_output()
            } else {
                let output =
                    execute_agent_tool_call(&call, manager, sandbox, cancel, deadline).await;
                drop(permit);
                output
            }
        }
        Err(GateError::Cancelled) => cancelled_output(),
        Err(GateError::TimedOut) => timed_out_output(&call.tool_name, call.timeout_ms),
    };
    active_calls.lock().unwrap().remove(&call.request_id);
    if !connection_state.is_current(received_generation) {
        tracing::info!(
            "dropping task tool result from stale connection request_id={}",
            call.request_id
        );
        return;
    }
    tracing::info!(
        "agent tool call task='{}' run_id={} request_id={} host={} tool='{}' error={} duration_ms={}",
        call.task_name,
        call.run_id,
        call.request_id,
        call.host,
        call.tool_name,
        output.is_error,
        start.elapsed().as_millis()
    );
    let result = Message::AgentToolResult(AgentToolResult {
        request_id: call.request_id.clone(),
        call_id: call.call_id.clone(),
        thread_id: call.thread_id.clone(),
        content: output.content,
        is_error: output.is_error,
        needs_summarization: output.needs_summarization,
    });
    if let Err(e) = rpc.call(result).await {
        tracing::warn!(
            "failed to send agent tool result task='{}' run_id={}: {:#}",
            call.task_name,
            call.run_id,
            e
        );
    }
}

async fn execute_agent_tool_call(
    call: &AgentToolCall,
    manager: Arc<ClientPluginManager>,
    sandbox: Arc<ClientSandboxConfig>,
    cancel: Arc<AtomicBool>,
    deadline: Option<tokio::time::Instant>,
) -> PluginOutput {
    let workspace = omnish_common::config::task_workspace_dir(&call.task_name);
    execute_agent_tool_call_in_workspace(
        call, manager, sandbox, cancel, deadline, workspace,
    )
    .await
}

async fn execute_agent_tool_call_in_workspace(
    call: &AgentToolCall,
    manager: Arc<ClientPluginManager>,
    sandbox: Arc<ClientSandboxConfig>,
    cancel: Arc<AtomicBool>,
    deadline: Option<tokio::time::Instant>,
    workspace: std::path::PathBuf,
) -> PluginOutput {
    if cancel.load(Ordering::Relaxed) {
        return cancelled_output();
    }
    if let Some(deadline) = deadline {
        if tokio::time::Instant::now() >= deadline {
            return timed_out_output(&call.tool_name, call.timeout_ms);
        }
    }
    let input: serde_json::Value = match serde_json::from_str(&call.input) {
        Ok(v) => v,
        Err(e) => {
            return PluginOutput {
                content: format!("Invalid tool input JSON: {}", e),
                is_error: true,
                needs_summarization: false,
            };
        }
    };
    if let Err(e) = std::fs::create_dir_all(&workspace) {
        return PluginOutput {
            content: format!(
                "Failed to create task workspace {}: {}",
                workspace.display(),
                e
            ),
            is_error: true,
            needs_summarization: false,
        };
    }

    let mut sandboxed = call.sandboxed;
    if sandboxed {
        if let Some(plugin_cfg) = sandbox.plugins.get(&call.tool_name) {
            if let Some(rule) =
                omnish_common::sandbox_rule::check_bypass_raw(&plugin_cfg.permit_rules, &input)
            {
                sandboxed = false;
                tracing::info!(
                    "agent task tool '{}' sandbox bypassed by local rule: {}",
                    call.tool_name,
                    rule
                );
            }
        }
    }

    let plugin = call.plugin_name.clone();
    let tool = call.tool_name.clone();
    let cwd = workspace.to_string_lossy().to_string();
    let timeout_ms = call.timeout_ms;
    let std_deadline = deadline.map(|d| d.into_std());
    let started = Arc::new(AtomicBool::new(false));
    let started_for_exec = Arc::clone(&started);
    let cancel_for_exec = Arc::clone(&cancel);
    let mut handle = tokio::task::spawn_blocking(move || {
        started_for_exec.store(true, Ordering::SeqCst);
        manager.execute_tool_cancellable_deadline(
            &plugin,
            &tool,
            &input,
            Some(&cwd),
            sandboxed,
            cancel_for_exec,
            std_deadline,
        )
    });

    let output = if let Some(deadline) = deadline {
        match tokio::time::timeout_at(deadline, &mut handle).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => PluginOutput {
                content: format!("Tool thread failed: {}", e),
                is_error: true,
                needs_summarization: false,
            },
            Err(_) => {
                cancel.store(true, Ordering::SeqCst);
                handle.abort();
                // If the blocking task had not begun, do not wait for the
                // pool to pick it up; its first action checks cancel/deadline
                // before spawning anything.
                if !started.load(Ordering::SeqCst) {
                    timed_out_output(&call.tool_name, timeout_ms)
                } else {
                    match handle.await {
                        Ok(mut out) => {
                            out.content = format!(
                                "Tool '{}' timed out after {}ms",
                                call.tool_name, timeout_ms
                            );
                            out.is_error = true;
                            out.needs_summarization = false;
                            out
                        }
                        Err(e) if e.is_cancelled() => {
                            timed_out_output(&call.tool_name, timeout_ms)
                        }
                        Err(e) => PluginOutput {
                            content: format!("Tool thread failed after timeout: {}", e),
                            is_error: true,
                            needs_summarization: false,
                        },
                    }
                }
            }
        }
    } else {
        match handle.await {
            Ok(out) => out,
            Err(e) => PluginOutput {
                content: format!("Tool thread failed: {}", e),
                is_error: true,
                needs_summarization: false,
            },
        }
    };
    clamp_output(output)
}

fn clamp_output(mut output: PluginOutput) -> PluginOutput {
    const MAX_TASK_OUTPUT_BYTES: usize = 100_000;
    if output.content.len() > MAX_TASK_OUTPUT_BYTES {
        let cut = output.content.floor_char_boundary(MAX_TASK_OUTPUT_BYTES);
        output.content.truncate(cut);
        output.content.push_str("\n... (output truncated)");
    }
    output
}

async fn connect_agent(
    daemon_addr: &str,
    token: String,
    hello: HostHello,
    plugin_sync_notify: Arc<tokio::sync::Notify>,
    active_tool_calls: Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>,
    connection_state: AgentConnectionState,
) -> Result<RpcClient> {
    let tls_connector = if daemon_addr.contains(':') {
        let tls_dir = omnish_transport::tls::default_tls_dir();
        let cert_path = tls_dir.join("cert.pem");
        Some(omnish_transport::tls::make_connector(&cert_path)
            .map_err(|e| anyhow::anyhow!("set up TLS: {e}"))?)
    } else {
        None
    };
    let reconnect_state = connection_state.clone();

    RpcClient::connect_with_reconnect_full(
        daemon_addr,
        tls_connector,
        move |rpc| {
            let token = token.clone();
            let hello = hello.clone();
            let plugin_sync_notify = plugin_sync_notify.clone();
            let rpc = rpc.clone();
            Box::pin(async move {
                let auth = crate::call_bounded(&rpc, Message::Auth(Auth {
                    token,
                    protocol_version: PROTOCOL_VERSION,
                }))
                .await
                .context("agent auth")?;
                match auth {
                    Message::AuthResult(r) if r.ok => {
                        if r.protocol_version < MIN_AGENT_PROTOCOL_VERSION {
                            anyhow::bail!(
                                "daemon protocol {} is too old for host agent (need {})",
                                r.protocol_version,
                                MIN_AGENT_PROTOCOL_VERSION
                            );
                        }
                        tracing::debug!(
                            "agent auth ok: daemon_version={} protocol={}",
                            r.daemon_version,
                            r.protocol_version
                        );
                    }
                    Message::AuthResult(r) => {
                        anyhow::bail!(
                            "agent auth rejected (daemon_version={}, protocol={})",
                            r.daemon_version,
                            r.protocol_version
                        );
                    }
                    other => anyhow::bail!(
                        "unexpected auth reply: {:?}",
                        std::mem::discriminant(&other)
                    ),
                }

                let reply = crate::call_bounded(&rpc, Message::HostHello(hello.clone()))
                    .await
                    .context("send HostHello")?;
                match reply {
                    Message::Ack => {}
                    other => anyhow::bail!(
                        "unexpected HostHello reply: {:?}",
                        std::mem::discriminant(&other)
                    ),
                }

                // Trigger the dedicated sync task without blocking the
                // reconnect/registration callback on network I/O.
                plugin_sync_notify.notify_one();
                Ok(())
            })
        },
        Some(move || {
            reconnect_state.reconnect();
            tracing::info!("agent reconnected to daemon");
        }),
        Some(move || {
            connection_state.disconnect();
            tracing::info!("agent disconnected from daemon; cancelling active tool calls");
            cancel_all_active_calls(&active_tool_calls);
        }),
        Some(|msg: &str| tracing::warn!("agent reconnect: {}", msg)),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn host_hello_carries_identity_and_capability() {
        let config = ClientConfig {
            client_addr: Some("huan@box".to_string()),
            ..Default::default()
        };
        let hello = host_hello(&config, "box.local");
        assert_eq!(hello.hostname, "box.local");
        assert_eq!(hello.client_addr.as_deref(), Some("huan@box"));
        assert!(!hello.user.is_empty());
        assert_eq!(hello.platform, std::env::consts::OS);
        assert!(hello.capabilities.iter().any(|c| c == "agent_tool"));
    }

    #[test]
    fn usage_lists_service_subcommands() {
        for sub in ["install", "enable", "disable", "status", "uninstall"] {
            assert!(USAGE.contains(sub));
        }
    }

    #[test]
    fn disconnect_cancels_all_active_calls() {
        let calls = Mutex::new(HashMap::from([
            ("r1".to_string(), Arc::new(AtomicBool::new(false))),
            ("r2".to_string(), Arc::new(AtomicBool::new(false))),
        ]));
        cancel_all_active_calls(&calls);
        let map = calls.lock().unwrap();
        assert!(map.values().all(|flag| flag.load(Ordering::Relaxed)));
    }

    #[test]
    fn disconnect_invalidates_connection_generation() {
        let state = AgentConnectionState::new();
        let gen = state.current_generation();
        assert!(state.is_current(gen));
        state.disconnect();
        assert!(!state.is_current(gen));
        state.reconnect();
        assert!(!state.is_current(gen));
        assert!(state.is_current(state.current_generation()));
    }

    #[tokio::test]
    async fn task_gate_serializes_and_cancels_waiter() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let held = Arc::clone(&gate).lock_owned().await;
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_waiter = Arc::clone(&cancel);
        let gate_for_waiter = Arc::clone(&gate);
        let waiter = tokio::spawn(async move {
            acquire_task_gate(gate_for_waiter, &cancel_for_waiter, None)
                .await
                .is_ok()
        });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!waiter.is_finished());
        cancel.store(true, Ordering::Relaxed);
        let acquired = tokio::time::timeout(Duration::from_millis(300), waiter)
            .await
            .unwrap()
            .unwrap();
        assert!(!acquired);
        drop(held);
        let not_cancelled = AtomicBool::new(false);
        assert!(acquire_task_gate(gate, &not_cancelled, None).await.is_ok());
    }

    #[tokio::test]
    async fn task_gate_wait_counts_toward_deadline() {
        let gate = Arc::new(tokio::sync::Mutex::new(()));
        let _held = Arc::clone(&gate).lock_owned().await;
        let not_cancelled = AtomicBool::new(false);
        let deadline = Some(tokio::time::Instant::now() + Duration::from_millis(50));
        let result = acquire_task_gate(gate, &not_cancelled, deadline).await;
        assert!(matches!(result, Err(GateError::TimedOut)));
    }

    #[test]
    fn timed_out_call_queued_on_busy_blocking_pool_never_starts_plugin() {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(1)
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async {
            let dir = tempfile::tempdir().unwrap();
            let marker = dir.path().join("marker");
            let script = dir.path().join("fake-plugin");
            std::fs::write(
                &script,
                format!("#!/bin/sh\necho done > '{}'\n", marker.display()),
            )
            .unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
                .unwrap();
            let mut mgr = ClientPluginManager::new(false, "bwrap");
            mgr.set_plugin_bin(script);
            let mgr = Arc::new(mgr);
            let sandbox = Arc::new(ClientSandboxConfig {
                enabled: false,
                backend: "bwrap".to_string(),
                plugins: HashMap::new(),
            });
            let workspace = dir.path().join("workspace");
            // Occupy the only blocking thread.
            let blocker = tokio::task::spawn_blocking(|| {
                std::thread::sleep(Duration::from_millis(300));
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            let call = AgentToolCall {
                request_id: "r".to_string(),
                call_id: "c".to_string(),
                thread_id: "t".to_string(),
                run_id: "run".to_string(),
                task_name: "busy_pool_test".to_string(),
                host: "h".to_string(),
                plugin_name: "builtin".to_string(),
                tool_name: "bash".to_string(),
                input: "{}".to_string(),
                sandboxed: false,
                timeout_ms: 50,
            };
            let cancel = Arc::new(AtomicBool::new(false));
            let started = std::time::Instant::now();
            let deadline = Some(tokio::time::Instant::now() + Duration::from_millis(50));
            let output = execute_agent_tool_call_in_workspace(
                &call, mgr, sandbox, cancel, deadline, workspace,
            )
            .await;
            assert!(output.is_error);
            assert!(output.content.contains("timed out"), "{}", output.content);
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "elapsed {:?}",
                started.elapsed()
            );
            assert!(!marker.exists(), "timed out queued plugin started");
            blocker.await.unwrap();
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(
                !marker.exists(),
                "plugin started after blocking pool was freed"
            );
        });
    }

    #[tokio::test]
    async fn heartbeat_timeout_forces_disconnect() {
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("agent-test.sock");
        let listener = tokio::net::UnixListener::bind(&sock).unwrap();
        // A peer that accepts the connection and reads nothing, never sends
        // an Ack (models a silently dead TCP path).
        let accept = tokio::spawn(async move {
            let (_stream, _) = listener.accept().await.unwrap();
            tokio::time::sleep(Duration::from_secs(5)).await;
        });

        let rpc = RpcClient::connect_unix(sock.to_str().unwrap())
            .await
            .unwrap();
        let hello = host_hello(&ClientConfig::default(), "box");
        let start = std::time::Instant::now();
        heartbeat_once_with_timeout(&rpc, &hello, Duration::from_millis(100)).await;
        assert!(start.elapsed() < Duration::from_secs(2));
        assert!(!rpc.is_connected().await);
        accept.abort();
    }
}
