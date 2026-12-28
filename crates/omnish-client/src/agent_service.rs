//! Per-user service management for the headless omnish agent.
//!
//! Linux uses a systemd user unit (`omnish-agent.service`), macOS uses a
//! LaunchAgent (`dev.omnish.agent`). No root privileges and no SSH are needed:
//! commands are run locally, typically from a connected omnish client.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::process::Command;

#[cfg(target_os = "linux")]
const SERVICE_NAME: &str = "omnish-agent.service";

#[cfg(target_os = "macos")]
const LAUNCHD_LABEL: &str = "dev.omnish.agent";

/// Result of probing the per-user service manager for the agent service.
#[derive(Debug, Clone, Default)]
pub struct ServiceStatus {
    pub installed: bool,
    /// None means the platform query could not determine enabled state.
    pub enabled: Option<bool>,
    /// None means the platform query could not determine running state.
    pub active: Option<bool>,
    pub location: String,
    /// Error from the status query itself (e.g. systemctl cannot reach the
    /// user bus). Kept separate so we do not misreport unknown as disabled.
    pub detail: Option<String>,
}

/// Desired client.toml state vs actual service state.
#[derive(Debug, Clone)]
pub struct AgentStatusSnapshot {
    pub configured_enabled: bool,
    pub configured_error: Option<String>,
    pub service: ServiceStatus,
    pub warning: Option<String>,
}

fn client_config_path() -> PathBuf {
    std::env::var("OMNISH_CLIENT_CONFIG")
        .map(PathBuf::from)
        .unwrap_or_else(|_| omnish_common::config::omnish_dir().join("client.toml"))
}

/// Persist `[agent] enabled` in client.toml, preserving formatting and
/// taking the same `.toml.lock` as the other client config writers.
pub fn set_client_agent_enabled(enabled: bool) -> Result<()> {
    set_client_agent_enabled_at(&client_config_path(), enabled)
}

fn set_client_agent_enabled_at(path: &Path, enabled: bool) -> Result<()> {
    use fs2::FileExt;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    let lock_path = path.with_extension("toml.lock");
    let lock_file = std::fs::File::create(&lock_path)
        .with_context(|| format!("create {}", lock_path.display()))?;
    lock_file
        .lock_exclusive()
        .with_context(|| format!("lock {}", lock_path.display()))?;

    let content = if path.exists() {
        std::fs::read_to_string(path)
            .with_context(|| format!("read {}", path.display()))?
    } else {
        String::new()
    };
    let mut doc = content.parse::<toml_edit::DocumentMut>()?;
    omnish_common::config_edit::set_toml_nested_in_doc(
        &mut doc,
        "agent.enabled",
        toml_edit::value(enabled),
    )?;
    let output = doc.to_string();
    let output = if output.ends_with('\n') {
        output
    } else {
        format!("{}\n", output)
    };
    std::fs::write(path, output)
        .with_context(|| format!("write {}", path.display()))?;
    Ok(())
}

fn mismatch_warning(desired: bool, status: &ServiceStatus) -> Option<String> {
    if let Some(detail) = status.detail.as_deref() {
        return Some(format!("unable to verify agent service: {detail}"));
    }
    let (Some(enabled), Some(active)) = (status.enabled, status.active) else {
        return Some("unable to determine agent service state; check /agent status".to_string());
    };
    if desired {
        if !status.installed {
            return Some(
                "enabled in config; service not installed; run /agent enable".to_string(),
            );
        }
        if !enabled {
            return Some("enabled in config; service disabled; run /agent enable".to_string());
        }
        if !active {
            return Some("enabled in config; service not running; run /agent enable".to_string());
        }
    } else if active {
        return Some("disabled in config; service still active; run /agent disable".to_string());
    } else if enabled {
        return Some("disabled in config; service still enabled; run /agent disable".to_string());
    }
    None
}

/// Read client.toml and probe the actual service state.
pub fn status_snapshot() -> AgentStatusSnapshot {
    let (configured_enabled, configured_error) = match omnish_common::config::load_client_config() {
        Ok(cfg) => (cfg.agent.enabled, None),
        Err(e) => (false, Some(format!("{e:#}"))),
    };
    let service = query_service_status();
    let warning = if let Some(ref err) = configured_error {
        Some(format!("cannot read client.toml: {err}"))
    } else {
        mismatch_warning(configured_enabled, &service)
    };
    AgentStatusSnapshot {
        configured_enabled,
        configured_error,
        service,
        warning,
    }
}

fn yes_no(b: bool) -> &'static str {
    if b { "yes" } else { "no" }
}

fn yes_no_opt(b: Option<bool>) -> &'static str {
    match b {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    }
}

/// Read-only status report shared by `/agent status` and `omnish agent status`.
pub fn status() -> Result<String> {
    let snap = status_snapshot();
    let mut lines = Vec::new();
    match &snap.configured_error {
        Some(e) => lines.push(format!("configured: error ({e})")),
        None => lines.push(format!(
            "configured: {}",
            if snap.configured_enabled { "enabled" } else { "disabled" }
        )),
    }
    let s = &snap.service;
    if !s.location.is_empty() {
        lines.push(format!("service file: {}", s.location));
    }
    lines.push(format!("installed: {}", yes_no(s.installed)));
    lines.push(format!("enabled: {}", yes_no_opt(s.enabled)));
    lines.push(format!("active: {}", yes_no_opt(s.active)));
    if let Some(detail) = &s.detail {
        lines.push(format!("detail: {detail}"));
    }
    if let Some(w) = &snap.warning {
        lines.push(format!("warning: {w}"));
    }
    Ok(lines.join("\n"))
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn agent_executable() -> Result<PathBuf> {
    let exe = std::env::current_exe().context("resolve current executable")?;
    let s = exe.to_string_lossy().to_string();
    if let Some(stripped) = s.strip_suffix(" (deleted)") {
        Ok(PathBuf::from(stripped))
    } else {
        Ok(exe)
    }
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn home_dir() -> Result<PathBuf> {
    dirs::home_dir().context("resolve home directory")
}

/// Environment overrides that affect how the agent finds its config, auth
/// token, daemon address and plugin/state directory. The service manager does
/// not inherit the invoking shell's environment, so these must be written
/// into the service definition explicitly.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn env_overrides() -> Vec<(String, String)> {
    const KEYS: [&str; 3] = ["OMNISH_HOME", "OMNISH_CLIENT_CONFIG", "OMNISH_SOCKET"];
    KEYS.iter()
        .filter_map(|k| {
            std::env::var(k)
                .ok()
                .filter(|v| !v.is_empty())
                .map(|v| (k.to_string(), v))
        })
        .collect()
}

#[cfg(any(target_os = "macos", test))]
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "linux", test))]
fn systemd_escape_value(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

#[cfg(any(target_os = "linux", test))]
fn render_systemd_unit(exe: &Path, env: &[(String, String)]) -> String {
    let exe_str = exe.to_string_lossy();
    let exec = if exe_str.chars().any(char::is_whitespace) {
        format!("\"{}\"", exe_str.replace('\\', "\\\\").replace('"', "\\\""))
    } else {
        exe_str.to_string()
    };
    let env_block: String = env
        .iter()
        .map(|(k, v)| {
            format!(
                "Environment=\"{}={}\"\n",
                systemd_escape_value(k),
                systemd_escape_value(v)
            )
        })
        .collect();
    format!(
        "[Unit]\n\
         Description=omnish headless agent\n\
         After=network.target\n\
         \n\
         [Service]\n\
         Type=simple\n\
         ExecStart={exec} agent\n\
         {env_block}Restart=on-failure\n\
         RestartSec=3\n\
         \n\
         [Install]\n\
         WantedBy=default.target\n"
    )
}

#[cfg(any(target_os = "macos", test))]
fn render_launchd_plist(label: &str, exe: &Path, env: &[(String, String)]) -> String {
    let env_block = if env.is_empty() {
        String::new()
    } else {
        let mut block = String::from("    <key>EnvironmentVariables</key>\n    <dict>\n");
        for (k, v) in env {
            block.push_str(&format!(
                "        <key>{}</key>\n        <string>{}</string>\n",
                xml_escape(k),
                xml_escape(v)
            ));
        }
        block.push_str("    </dict>\n");
        block
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{}</string>
        <string>agent</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>KeepAlive</key>
    <dict>
        <key>SuccessfulExit</key>
        <false/>
    </dict>
    <key>ProcessType</key>
    <string>Background</string>
{}</dict>
</plist>
"#,
        xml_escape(label),
        xml_escape(&exe.to_string_lossy()),
        env_block,
    )
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn output_error(context: &str, out: &std::process::Output) -> anyhow::Error {
    let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
    let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let detail = if !stderr.is_empty() { stderr } else { stdout };
    if detail.is_empty() {
        anyhow::anyhow!("{} (exit {})", context, out.status)
    } else {
        anyhow::anyhow!("{}: {}", context, detail)
    }
}

#[cfg(target_os = "linux")]
fn unit_path() -> Result<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME") {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home_dir()?.join(".config"),
    };
    Ok(base.join("systemd/user").join(SERVICE_NAME))
}

#[cfg(target_os = "linux")]
fn run_systemctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("systemctl")
        .arg("--user")
        .args(args)
        .output()
        .with_context(|| format!("run systemctl --user {}", args.join(" ")))
}

#[cfg(target_os = "linux")]
fn query_service_status() -> ServiceStatus {
    let mut status = ServiceStatus::default();
    if let Ok(path) = unit_path() {
        status.installed = path.exists();
        status.location = path.display().to_string();
    }
    let mut details: Vec<String> = Vec::new();

    match Command::new("systemctl")
        .args(["--user", "is-enabled", SERVICE_NAME])
        .output()
    {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            let known = [
                "enabled", "enabled-runtime", "disabled", "static", "masked", "indirect",
                "generated", "transient", "bad", "alias", "linked", "linked-runtime",
                "not-found",
            ];
            if known.contains(&stdout.as_str()) {
                status.enabled = Some(stdout == "enabled" || stdout == "enabled-runtime");
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !err.is_empty() {
                    details.push(err);
                } else {
                    details.push(format!(
                        "systemctl is-enabled returned unexpected state '{}'",
                        stdout
                    ));
                }
            }
        }
        Err(e) => details.push(format!("systemctl is-enabled: {e}")),
    }

    match Command::new("systemctl")
        .args(["--user", "is-active", SERVICE_NAME])
        .output()
    {
        Ok(out) => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_ascii_lowercase();
            let known = [
                "active", "activating", "reloading", "inactive", "failed", "deactivating",
                "maintenance", "refreshing", "unknown",
            ];
            if known.contains(&stdout.as_str()) {
                status.active = Some(matches!(stdout.as_str(), "active" | "activating" | "reloading"));
            } else {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                if !err.is_empty() {
                    if !details.contains(&err) {
                        details.push(err);
                    }
                } else {
                    details.push(format!(
                        "systemctl is-active returned unexpected state '{}'",
                        stdout
                    ));
                }
            }
        }
        Err(e) => details.push(format!("systemctl is-active: {e}")),
    }

    if !details.is_empty() {
        status.detail = Some(details.join("; "));
    }
    status
}

#[cfg(target_os = "linux")]
fn write_unit(exe: &Path, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, render_systemd_unit(exe, &env_overrides()))
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(target_os = "linux")]
fn is_missing_unit_error(out: &std::process::Output) -> bool {
    let text = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    );
    let unit = SERVICE_NAME.to_ascii_lowercase();
    // Only ignore failures where the same diagnostic line explicitly says
    // our unit is missing/not loaded. A generic "No such file or directory"
    // from another line (e.g. a failed user-bus connection) must stay an
    // error so uninstall keeps the unit file.
    text.lines().any(|line| {
        let line = line.to_ascii_lowercase();
        line.contains(&unit)
            && (line.contains("not loaded")
                || line.contains("not found")
                || line.contains("does not exist")
                || line.contains("no such file")
                || line.contains("could not find"))
    })
}

#[cfg(target_os = "linux")]
fn ensure_unit() -> Result<PathBuf> {
    let path = unit_path()?;
    // Always rewrite the unit so current OMNISH_* environment overrides are
    // applied (including removed overrides) when enabling/re-enabling.
    let exe = agent_executable()?;
    write_unit(&exe, &path)?;
    let reload = run_systemctl(&["daemon-reload"])?;
    if !reload.status.success() {
        return Err(output_error("systemctl --user daemon-reload failed", &reload));
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
fn apply_enable() -> Result<PathBuf> {
    let path = ensure_unit()?;
    let enable = run_systemctl(&["enable", "--now", SERVICE_NAME])?;
    if !enable.status.success() {
        return Err(output_error("systemctl --user enable --now failed", &enable));
    }
    Ok(path)
}

#[cfg(target_os = "linux")]
fn apply_disable() -> Result<()> {
    let out = run_systemctl(&["disable", "--now", SERVICE_NAME])?;
    if !out.status.success() {
        return Err(output_error("systemctl --user disable --now failed", &out));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
pub fn install() -> Result<String> {
    let path = apply_enable()?;
    set_client_agent_enabled(true)
        .context("agent service started but failed to update client.toml")?;
    Ok(format!(
        "Installed and started {} ({})",
        SERVICE_NAME,
        path.display()
    ))
}

#[cfg(target_os = "linux")]
pub fn enable() -> Result<String> {
    let path = apply_enable()?;
    set_client_agent_enabled(true)
        .context("agent service started but failed to update client.toml")?;
    Ok(format!(
        "Enabled and started {} ({})",
        SERVICE_NAME,
        path.display()
    ))
}

#[cfg(target_os = "linux")]
pub fn disable() -> Result<String> {
    apply_disable()?;
    set_client_agent_enabled(false)
        .context("agent service stopped but failed to update client.toml")?;
    Ok(format!("Disabled and stopped {}", SERVICE_NAME))
}

#[cfg(target_os = "linux")]
pub fn uninstall() -> Result<String> {
    let path = unit_path()?;
    let disable = run_systemctl(&["disable", "--now", SERVICE_NAME])?;
    if !disable.status.success() && !is_missing_unit_error(&disable) {
        return Err(output_error(
            "systemctl --user disable --now failed; unit kept",
            &disable,
        ));
    }
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("remove {}", path.display()))?;
    }
    let reload = run_systemctl(&["daemon-reload"])?;
    if !reload.status.success() {
        return Err(output_error("systemctl --user daemon-reload failed", &reload));
    }
    set_client_agent_enabled(false)
        .context("agent service removed but failed to update client.toml")?;
    Ok(format!("Removed {}", path.display()))
}

#[cfg(target_os = "linux")]
pub fn apply_service_state(enabled: bool) -> Result<()> {
    if enabled {
        apply_enable().map(|_| ())
    } else {
        apply_disable()
    }
}

#[cfg(target_os = "macos")]
fn plist_path() -> Result<PathBuf> {
    Ok(home_dir()?
        .join("Library/LaunchAgents")
        .join(format!("{}.plist", LAUNCHD_LABEL)))
}

#[cfg(target_os = "macos")]
fn run_launchctl(args: &[&str]) -> Result<std::process::Output> {
    Command::new("launchctl")
        .args(args)
        .output()
        .with_context(|| format!("run launchctl {}", args.join(" ")))
}

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DisabledState {
    Disabled,
    Enabled,
    Absent,
    Unknown,
}

#[cfg(any(target_os = "macos", test))]
fn parse_launchctl_disabled(output: &str, label: &str) -> DisabledState {
    let quoted = format!("\"{}\"", label);
    let mut saw_block = false;
    for line in output.lines() {
        let line = line.trim();
        if line.contains("disabled services") {
            saw_block = true;
        }
        if line.contains(&quoted) {
            let Some((_, rhs)) = line.split_once("=>") else {
                return DisabledState::Unknown;
            };
            let value = rhs.trim().to_ascii_lowercase();
            return match value.as_str() {
                "disabled" | "true" => DisabledState::Disabled,
                "enabled" | "false" => DisabledState::Enabled,
                _ => DisabledState::Unknown,
            };
        }
    }
    if saw_block {
        DisabledState::Absent
    } else {
        DisabledState::Unknown
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_plist_bool(xml: &str, key: &str) -> Option<bool> {
    let needle = format!("<key>{}</key>", key);
    let idx = xml.find(&needle)?;
    let rest = xml[idx + needle.len()..].trim_start();
    if rest.starts_with("<true/>") {
        Some(true)
    } else if rest.starts_with("<false/>") {
        Some(false)
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
fn parse_plist_default_enabled(plist: &str) -> Option<bool> {
    // launchd.plist: a job is loaded unless Disabled is true. RunAtLoad only
    // controls whether it starts at load time, so it does not determine
    // enabled state.
    if plist.contains("<key>Disabled</key>") {
        return parse_plist_bool(plist, "Disabled").map(|disabled| !disabled);
    }
    if plist.contains("<dict") && plist.contains("</dict>") {
        Some(true)
    } else {
        None
    }
}

#[cfg(any(target_os = "macos", test))]
fn macos_enabled_from(
    state: DisabledState,
    installed: bool,
    plist: Option<&str>,
) -> Option<bool> {
    match state {
        DisabledState::Disabled => Some(false),
        DisabledState::Enabled => Some(true),
        DisabledState::Absent => {
            if !installed {
                Some(false)
            } else {
                plist.and_then(parse_plist_default_enabled)
            }
        }
        DisabledState::Unknown => None,
    }
}

#[cfg(target_os = "macos")]
fn query_service_status() -> ServiceStatus {
    let mut status = ServiceStatus::default();
    let plist_text = match plist_path() {
        Ok(path) => {
            status.installed = path.exists();
            status.location = path.display().to_string();
            if status.installed {
                std::fs::read_to_string(&path).ok()
            } else {
                None
            }
        }
        Err(_) => None,
    };

    let disabled_state = match run_launchctl(&["print-disabled", &launchd_domain()]) {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            parse_launchctl_disabled(&stdout, LAUNCHD_LABEL)
        }
        Ok(out) => {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            status.detail = Some(if err.is_empty() {
                format!("launchctl print-disabled failed ({})", out.status)
            } else {
                err
            });
            DisabledState::Unknown
        }
        Err(e) => {
            status.detail = Some(format!("launchctl print-disabled: {e}"));
            DisabledState::Unknown
        }
    };
    status.enabled = macos_enabled_from(disabled_state, status.installed, plist_text.as_deref());

    match run_launchctl(&["print", &launchd_service()]) {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout);
            status.active = parse_launchd_running(&stdout);
            if status.active.is_none() && status.detail.is_none() {
                status.detail =
                    Some("could not determine process state from launchctl print".to_string());
            }
        }
        Ok(out) => {
            if is_launchd_missing_error(&out) {
                status.active = Some(false);
            } else if status.detail.is_none() {
                let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
                status.detail = Some(if err.is_empty() {
                    format!("launchctl print failed ({})", out.status)
                } else {
                    err
                });
            }
        }
        Err(e) => {
            if status.detail.is_none() {
                status.detail = Some(format!("launchctl print: {e}"));
            }
        }
    }
    status
}

#[cfg(any(target_os = "macos", test))]
fn parse_launchd_running(output: &str) -> Option<bool> {
    for line in output.lines() {
        let line = line.trim();
        if let Some(rest) = line.strip_prefix("state =") {
            let state = rest.trim().to_ascii_lowercase();
            if state.is_empty() {
                return None;
            }
            return Some(state == "running");
        }
    }
    None
}

#[cfg(target_os = "macos")]
fn launchd_domain() -> String {
    format!("gui/{}", unsafe { libc::getuid() })
}

#[cfg(target_os = "macos")]
fn launchd_service() -> String {
    format!("{}/{}", launchd_domain(), LAUNCHD_LABEL)
}

#[cfg(target_os = "macos")]
fn write_plist(exe: &Path, path: &Path) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create {}", parent.display()))?;
    }
    std::fs::write(path, render_launchd_plist(LAUNCHD_LABEL, exe, &env_overrides()))
        .with_context(|| format!("write {}", path.display()))
}

#[cfg(target_os = "macos")]
fn is_launchd_missing_error(out: &std::process::Output) -> bool {
    let text = format!(
        "{} {}",
        String::from_utf8_lossy(&out.stderr),
        String::from_utf8_lossy(&out.stdout)
    )
    .to_ascii_lowercase();
    text.contains("could not find")
        || text.contains("no such process")
        || text.contains("not found")
        || text.contains("does not exist")
}

#[cfg(target_os = "macos")]
fn bootstrap_plist(path: &Path) -> Result<()> {
    let domain = launchd_domain();
    let service = launchd_service();
    let path_str = path.to_string_lossy().to_string();
    // Remove any existing registration first (ignored if not loaded).
    let _ = run_launchctl(&["bootout", &domain, &path_str]);
    let _ = run_launchctl(&["enable", &service]);
    let out = run_launchctl(&["bootstrap", &domain, &path_str])?;
    if !out.status.success() {
        return Err(output_error("launchctl bootstrap failed", &out));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn apply_enable() -> Result<PathBuf> {
    let path = plist_path()?;
    // Refresh the plist so current OMNISH_* overrides (and removals) apply.
    let exe = agent_executable()?;
    write_plist(&exe, &path)?;
    bootstrap_plist(&path)?;
    Ok(path)
}

#[cfg(target_os = "macos")]
fn apply_disable() -> Result<()> {
    let path = plist_path()?;
    let path_str = path.to_string_lossy().to_string();
    let domain = launchd_domain();
    let service = launchd_service();
    let loaded = run_launchctl(&["print", &service])
        .map(|o| o.status.success())
        .unwrap_or(false);
    let out = run_launchctl(&["bootout", &domain, &path_str])?;
    if !out.status.success() && (loaded || !is_launchd_missing_error(&out)) {
        return Err(output_error("launchctl bootout failed", &out));
    }
    let disabled = run_launchctl(&["disable", &service])?;
    if !disabled.status.success() && !is_launchd_missing_error(&disabled) {
        return Err(output_error("launchctl disable failed", &disabled));
    }
    Ok(())
}

#[cfg(target_os = "macos")]
pub fn install() -> Result<String> {
    let path = apply_enable()?;
    set_client_agent_enabled(true)
        .context("agent service started but failed to update client.toml")?;
    Ok(format!(
        "Installed and started LaunchAgent {} ({})",
        LAUNCHD_LABEL,
        path.display()
    ))
}

#[cfg(target_os = "macos")]
pub fn enable() -> Result<String> {
    let path = apply_enable()?;
    set_client_agent_enabled(true)
        .context("agent service started but failed to update client.toml")?;
    Ok(format!(
        "Enabled and started LaunchAgent {} ({})",
        LAUNCHD_LABEL,
        path.display()
    ))
}

#[cfg(target_os = "macos")]
pub fn disable() -> Result<String> {
    apply_disable()?;
    set_client_agent_enabled(false)
        .context("agent service stopped but failed to update client.toml")?;
    Ok(format!("Disabled and stopped LaunchAgent {}", LAUNCHD_LABEL))
}

#[cfg(target_os = "macos")]
pub fn uninstall() -> Result<String> {
    let path = plist_path()?;
    let path_str = path.to_string_lossy().to_string();
    let domain = launchd_domain();
    let service = launchd_service();
    let loaded = run_launchctl(&["print", &service])
        .map(|o| o.status.success())
        .unwrap_or(false);
    let boot = run_launchctl(&["bootout", &domain, &path_str])?;
    if !boot.status.success() && (loaded || !is_launchd_missing_error(&boot)) {
        return Err(output_error(
            "launchctl bootout failed; plist kept",
            &boot,
        ));
    }
    let disabled = run_launchctl(&["disable", &service])?;
    if !disabled.status.success() && !is_launchd_missing_error(&disabled) {
        return Err(output_error(
            "launchctl disable failed; plist kept",
            &disabled,
        ));
    }
    if path.exists() {
        std::fs::remove_file(&path)
            .with_context(|| format!("remove {}", path.display()))?;
    }
    set_client_agent_enabled(false)
        .context("agent service removed but failed to update client.toml")?;
    Ok(format!("Removed {}", path.display()))
}

#[cfg(target_os = "macos")]
pub fn apply_service_state(enabled: bool) -> Result<()> {
    if enabled {
        apply_enable().map(|_| ())
    } else {
        apply_disable()
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn install() -> Result<String> {
    anyhow::bail!("agent service install is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn enable() -> Result<String> {
    anyhow::bail!("agent service enable is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn disable() -> Result<String> {
    anyhow::bail!("agent service disable is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn uninstall() -> Result<String> {
    anyhow::bail!("agent service uninstall is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn apply_service_state(_enabled: bool) -> Result<()> {
    anyhow::bail!("agent service is not supported on this platform")
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn query_service_status() -> ServiceStatus {
    ServiceStatus {
        detail: Some("agent service is not supported on this platform".to_string()),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn systemd_unit_contains_exec_and_restart_policy() {
        let unit = render_systemd_unit(Path::new("/home/huan/.omnish/bin/omnish"), &[]);
        assert!(unit.contains("ExecStart=/home/huan/.omnish/bin/omnish agent"));
        assert!(unit.contains("Restart=on-failure"));
        assert!(unit.contains("WantedBy=default.target"));
        assert!(!unit.contains("Environment="));
    }

    #[test]
    fn systemd_unit_quotes_path_with_spaces() {
        let unit = render_systemd_unit(Path::new("/home/a b/omnish"), &[]);
        assert!(unit.contains("ExecStart=\"/home/a b/omnish\" agent"));
    }

    #[test]
    fn systemd_unit_includes_env_overrides() {
        let env = vec![
            ("OMNISH_HOME".to_string(), "/tmp/custom home".to_string()),
            ("OMNISH_SOCKET".to_string(), "tcp://host:9500".to_string()),
        ];
        let unit = render_systemd_unit(Path::new("/opt/omnish"), &env);
        assert!(unit.contains("Environment=\"OMNISH_HOME=/tmp/custom home\""));
        assert!(unit.contains("Environment=\"OMNISH_SOCKET=tcp://host:9500\""));
    }

    #[test]
    fn launchd_plist_contains_program_and_keepalive() {
        let plist = render_launchd_plist(
            "dev.omnish.agent",
            Path::new("/Users/huan/.omnish/bin/omnish"),
            &[],
        );
        assert!(plist.contains("<string>dev.omnish.agent</string>"));
        assert!(plist.contains("<string>/Users/huan/.omnish/bin/omnish</string>"));
        assert!(plist.contains("<string>agent</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(plist.contains("<key>SuccessfulExit</key>"));
        assert!(!plist.contains("<key>EnvironmentVariables</key>"));
    }

    #[test]
    fn launchd_plist_includes_env_overrides() {
        let env = vec![
            ("OMNISH_HOME".to_string(), "/tmp/custom&home".to_string()),
            ("OMNISH_CLIENT_CONFIG".to_string(), "/tmp/client.toml".to_string()),
        ];
        let plist = render_launchd_plist(
            "dev.omnish.agent",
            Path::new("/opt/omnish"),
            &env,
        );
        assert!(plist.contains("<key>EnvironmentVariables</key>"));
        assert!(plist.contains("<key>OMNISH_HOME</key>"));
        assert!(plist.contains("<string>/tmp/custom&amp;home</string>"));
        assert!(plist.contains("<key>OMNISH_CLIENT_CONFIG</key>"));
        assert!(plist.contains("<string>/tmp/client.toml</string>"));
    }

    #[test]
    fn xml_escape_handles_special_chars() {
        assert_eq!(xml_escape("a&b<c>\"d'"), "a&amp;b&lt;c&gt;&quot;d&apos;");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn systemd_missing_unit_error_classification() {
        use std::os::unix::process::ExitStatusExt;
        let output = |stderr: &str| std::process::Output {
            status: std::process::ExitStatus::from_raw(1 << 8),
            stdout: Vec::new(),
            stderr: stderr.as_bytes().to_vec(),
        };
        assert!(is_missing_unit_error(&output(
            "Failed to disable unit: Unit omnish-agent.service not loaded."
        )));
        assert!(is_missing_unit_error(&output(
            "Unit file omnish-agent.service does not exist."
        )));
        assert!(!is_missing_unit_error(&output("")));
        // A failed user-bus connection is not evidence that the unit is gone.
        assert!(!is_missing_unit_error(&output(
            "Failed to connect to bus: No such file or directory"
        )));
        // Multi-line output where the unit and the missing-file phrase come
        // from different diagnostics must not count as a missing unit.
        assert!(!is_missing_unit_error(&output(
            "Removed \"/tmp/default.target.wants/omnish-agent.service\".\n\
             Failed to connect to bus: No such file or directory"
        )));
    }

    fn svc(installed: bool, enabled: bool, active: bool) -> ServiceStatus {
        ServiceStatus {
            installed,
            enabled: Some(enabled),
            active: Some(active),
            ..Default::default()
        }
    }

    #[test]
    fn mismatch_warning_reports_unknown_state() {
        let unknown = ServiceStatus {
            installed: true,
            enabled: Some(true),
            active: None,
            ..Default::default()
        };
        assert!(mismatch_warning(true, &unknown)
            .unwrap()
            .contains("unable to determine"));
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn parse_launchd_running_reads_state_line() {
        assert_eq!(
            parse_launchd_running("gui/501/dev.omnish.agent = {\n    state = running\n}"),
            Some(true)
        );
        assert_eq!(
            parse_launchd_running("    state = exited\n"),
            Some(false)
        );
        assert_eq!(parse_launchd_running("no state here\n"), None);
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn parse_launchctl_disabled_states() {
        let label = "dev.omnish.agent";
        assert_eq!(
            parse_launchctl_disabled(
                "disabled services = {\n    \"dev.omnish.agent\" => disabled\n}",
                label
            ),
            DisabledState::Disabled
        );
        assert_eq!(
            parse_launchctl_disabled(
                "disabled services = {\n    \"dev.omnish.agent\" => enabled\n}",
                label
            ),
            DisabledState::Enabled
        );
        assert_eq!(
            parse_launchctl_disabled(
                "disabled services = {\n    \"dev.omnish.agent\" => true\n}",
                label
            ),
            DisabledState::Disabled
        );
        assert_eq!(
            parse_launchctl_disabled("disabled services = {\n}", label),
            DisabledState::Absent
        );
        assert_eq!(parse_launchctl_disabled("unrecognized output", label), DisabledState::Unknown);
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn plist_default_enabled_uses_disabled_not_run_at_load() {
        assert_eq!(
            parse_plist_default_enabled("<dict><key>RunAtLoad</key>\n<true/></dict>"),
            Some(true)
        );
        // RunAtLoad=false is still an enabled on-demand job.
        assert_eq!(
            parse_plist_default_enabled("<dict><key>RunAtLoad</key>\n<false/></dict>"),
            Some(true)
        );
        assert_eq!(
            parse_plist_default_enabled(
                "<dict><key>Disabled</key>\n<true/>\n<key>RunAtLoad</key>\n<true/></dict>"
            ),
            Some(false)
        );
        assert_eq!(
            parse_plist_default_enabled("<dict><key>Disabled</key>\n<false/></dict>"),
            Some(true)
        );
        assert_eq!(parse_plist_default_enabled("not a plist"), None);
    }

    #[cfg(any(target_os = "macos", test))]
    #[test]
    fn macos_enabled_and_not_loaded_vs_disabled_and_not_loaded() {
        let plist = "<dict><key>RunAtLoad</key>\n<true/></dict>";

        // Enabled via plist default but not currently loaded: active is false,
        // enabled must remain true so a disabled config warns about next login.
        let enabled = macos_enabled_from(DisabledState::Absent, true, Some(plist));
        assert_eq!(enabled, Some(true));
        let enabled_not_loaded = ServiceStatus {
            installed: true,
            enabled,
            active: Some(false),
            ..Default::default()
        };
        assert!(mismatch_warning(false, &enabled_not_loaded)
            .unwrap()
            .contains("still enabled"));
        assert!(mismatch_warning(true, &enabled_not_loaded)
            .unwrap()
            .contains("not running"));

        // Explicitly disabled and not loaded: both false, so disabled config is clean.
        let disabled = macos_enabled_from(DisabledState::Disabled, true, Some(plist));
        assert_eq!(disabled, Some(false));
        let disabled_not_loaded = ServiceStatus {
            installed: true,
            enabled: disabled,
            active: Some(false),
            ..Default::default()
        };
        assert!(mismatch_warning(false, &disabled_not_loaded).is_none());
        assert!(mismatch_warning(true, &disabled_not_loaded)
            .unwrap()
            .contains("service disabled"));
    }

    #[test]
    fn mismatch_warning_reports_both_directions() {
        let missing = mismatch_warning(true, &svc(false, false, false)).unwrap();
        assert!(missing.contains("not installed"));
        assert!(missing.contains("/agent enable"));

        let disabled = mismatch_warning(true, &svc(true, false, false)).unwrap();
        assert!(disabled.contains("disabled"));
        assert!(disabled.contains("/agent enable"));

        let stopped = mismatch_warning(true, &svc(true, true, false)).unwrap();
        assert!(stopped.contains("not running"));
        assert!(stopped.contains("/agent enable"));

        let still_active = mismatch_warning(false, &svc(true, true, true)).unwrap();
        assert!(still_active.contains("still active"));
        assert!(still_active.contains("/agent disable"));

        assert!(mismatch_warning(true, &svc(true, true, true)).is_none());
        assert!(mismatch_warning(false, &svc(false, false, false)).is_none());

        let mut unknown = svc(true, false, false);
        unknown.detail = Some("Failed to connect to bus".to_string());
        assert!(mismatch_warning(true, &unknown).unwrap().contains("unable to verify"));
    }

    #[test]
    fn set_client_agent_enabled_preserves_other_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("client.toml");
        std::fs::write(
            &path,
            "daemon_addr = \"/tmp/x\"\n\n[agent]\nenabled = false\n\n[shell]\ncommand_prefix = \":\"\n",
        )
        .unwrap();

        set_client_agent_enabled_at(&path, true).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("command_prefix = \":\""));
        assert!(text.contains("daemon_addr = \"/tmp/x\""));
        let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["agent"]["enabled"].as_bool(), Some(true));

        set_client_agent_enabled_at(&path, false).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let doc = text.parse::<toml_edit::DocumentMut>().unwrap();
        assert_eq!(doc["agent"]["enabled"].as_bool(), Some(false));
    }
}
