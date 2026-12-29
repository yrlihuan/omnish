//! Client-side tool execution via short-lived plugin processes.
//! Spawns a fresh process per tool call: writes JSON to stdin, reads JSON from stdout.

use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// Executes client-side tools by spawning short-lived plugin processes.
pub struct ClientPluginManager {
    plugin_bin: std::path::PathBuf,
    /// Resolved effective backend (already checked for availability).
    sandbox_backend: Option<omnish_plugin::SandboxBackendType>,
    /// Full detection result for caller-side messaging.
    sandbox_status: omnish_plugin::SandboxDetectResult,
}

/// Result of executing a plugin tool.
pub struct PluginOutput {
    pub content: String,
    pub is_error: bool,
    pub needs_summarization: bool,
}

#[derive(serde::Deserialize)]
struct PluginResponse {
    content: String,
    #[serde(default)]
    is_error: bool,
    #[serde(default)]
    needs_summarization: bool,
}

impl ClientPluginManager {
    /// Create a new plugin manager.
    ///
    /// - `enabled`: master switch for client-side sandbox. When `false`, all
    ///   tool execution bypasses sandbox regardless of the backend selection.
    /// - `backend_name`: preferred backend from `ClientConfig.sandbox.backend`.
    ///   Availability detection may still mark it unavailable at runtime.
    pub fn new(enabled: bool, backend_name: &str) -> Self {
        let plugin_bin = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.join("omnish-plugin")))
            .unwrap_or_else(|| std::path::PathBuf::from("omnish-plugin"));

        if !enabled {
            // Sandbox explicitly disabled - report as disabled detection result.
            return Self {
                plugin_bin,
                sandbox_backend: None,
                sandbox_status: omnish_plugin::SandboxDetectResult::Disabled,
            };
        }

        let preferred = omnish_plugin::SandboxBackendType::from_config(backend_name)
            .or_else(|| if cfg!(target_os = "macos") {
                omnish_plugin::SandboxBackendType::from_config("macos")
            } else {
                omnish_plugin::SandboxBackendType::from_config("bwrap")
            });
        let status = preferred
            .map(omnish_plugin::detect_backend_status)
            .unwrap_or(omnish_plugin::SandboxDetectResult::Unavailable {
                preferred: omnish_plugin::SandboxBackendType::Bwrap,
            });
        Self {
            plugin_bin,
            sandbox_backend: status.backend(),
            sandbox_status: status,
        }
    }

    /// Detection result for caller-side messaging.
    pub fn sandbox_status(&self) -> omnish_plugin::SandboxDetectResult {
        self.sandbox_status
    }

    #[cfg(test)]
    pub(crate) fn set_plugin_bin(&mut self, path: std::path::PathBuf) {
        self.plugin_bin = path;
    }

    /// Execute a tool via a short-lived plugin process.
    ///
    /// - `plugin_name`: "builtin" or external plugin directory name
    /// - `tool_name`: the specific tool within the plugin
    /// - `input`: tool input JSON
    /// - `cwd`: optional working directory to inject into input
    /// - `sandboxed`: whether to apply platform sandbox
    pub fn execute_tool(
        &self,
        plugin_name: &str,
        tool_name: &str,
        input: &serde_json::Value,
        cwd: Option<&str>,
        sandboxed: bool,
    ) -> PluginOutput {
        self.execute_tool_inner(plugin_name, tool_name, input, cwd, sandboxed, None, None)
    }

    /// Like `execute_tool`, but kills the plugin's process group when `cancel`
    /// becomes true. The watcher runs until the plugin returns, so callers can
    /// wait for the return value to know the process group has been reaped.
    #[allow(dead_code)]
    pub fn execute_tool_cancellable(
        &self,
        plugin_name: &str,
        tool_name: &str,
        input: &serde_json::Value,
        cwd: Option<&str>,
        sandboxed: bool,
        cancel: Arc<AtomicBool>,
    ) -> PluginOutput {
        self.execute_tool_cancellable_deadline(
            plugin_name, tool_name, input, cwd, sandboxed, cancel, None,
        )
    }

    /// Cancellable execution with an absolute deadline checked again right
    /// before spawning the plugin process.
    #[allow(clippy::too_many_arguments)]
    pub fn execute_tool_cancellable_deadline(
        &self,
        plugin_name: &str,
        tool_name: &str,
        input: &serde_json::Value,
        cwd: Option<&str>,
        sandboxed: bool,
        cancel: Arc<AtomicBool>,
        deadline: Option<std::time::Instant>,
    ) -> PluginOutput {
        self.execute_tool_inner(
            plugin_name,
            tool_name,
            input,
            cwd,
            sandboxed,
            Some(cancel),
            deadline,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn execute_tool_inner(
        &self,
        plugin_name: &str,
        tool_name: &str,
        input: &serde_json::Value,
        cwd: Option<&str>,
        sandboxed: bool,
        cancel: Option<Arc<AtomicBool>>,
        deadline: Option<std::time::Instant>,
    ) -> PluginOutput {
        let executable = if plugin_name == "builtin" {
            self.plugin_bin.clone()
        } else {
            omnish_common::config::omnish_dir()
                .join("plugins")
                .join(plugin_name)
                .join(plugin_name)
        };

        // Inject cwd into input if available
        let effective_input = if let Some(cwd) = cwd {
            let mut patched = input.clone();
            if let Some(obj) = patched.as_object_mut() {
                obj.insert("cwd".to_string(), serde_json::Value::String(cwd.to_string()));
            }
            patched
        } else {
            input.clone()
        };

        let request = serde_json::json!({
            "name": tool_name,
            "input": effective_input,
        });

        let data_dir = omnish_common::config::omnish_dir()
            .join("data")
            .join(plugin_name);
        let _ = std::fs::create_dir_all(&data_dir);

        let cwd_path: Option<std::path::PathBuf> = cwd.map(std::path::PathBuf::from);

        let mut cmd = if sandboxed {
            if let Some(backend) = self.sandbox_backend {
                let policy = omnish_plugin::plugin_policy(&data_dir, cwd_path.as_deref());
                match omnish_plugin::sandbox_command(backend, &policy, &executable, &[]) {
                    Ok(c) => c,
                    Err(e) => {
                        return PluginOutput {
                            content: format!("Sandbox setup failed: {}", e),
                            is_error: true,
                            needs_summarization: false,
                        };
                    }
                }
            } else {
                Command::new(&executable)
            }
        } else {
            Command::new(&executable)
        };

        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        // Detach the tool subprocess from omnish's controlling terminal via
        // setsid(). Tools communicate over piped stdin/stdout and never need a
        // tty, but without this a command they run (e.g. `sudo`) can open
        // /dev/tty directly, hijack the user's real terminal to prompt for a
        // password, disable echo / change termios, and - if interrupted before
        // it restores the terminal - leave omnish's raw-mode input broken and
        // racing the subprocess for keystrokes (issue #656). With no controlling
        // terminal, /dev/tty open fails and such tools error out cleanly instead.
        unsafe {
            cmd.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(std::io::Error::last_os_error());
                }
                // Make a chat-run command the OOM killer's first victim so a
                // runaway allocation kills the command, not the omnish client or
                // the interactive shell that share its cgroup - the kernel OOM
                // killer otherwise reaps them as collateral and the tmux window
                // dies. Raising oom_score_adj is always permitted for an
                // unprivileged process, and children (e.g. the bash tool's
                // `bash -c`) inherit it. Best-effort and Linux-only: a missing
                // /proc (e.g. macOS) or write error is ignored.
                let fd = libc::open(
                    c"/proc/self/oom_score_adj".as_ptr(),
                    libc::O_WRONLY,
                );
                if fd >= 0 {
                    let val = b"1000\n";
                    let _ = libc::write(fd, val.as_ptr() as *const libc::c_void, val.len());
                    libc::close(fd);
                }
                Ok(())
            });
        }

        let cancel_check = cancel.clone();
        let expired = || {
            cancel_check
                .as_ref()
                .is_some_and(|c| c.load(Ordering::SeqCst))
                || deadline.is_some_and(|d| std::time::Instant::now() >= d)
        };
        if expired() {
            return PluginOutput {
                content: "Tool cancelled or timed out before start".to_string(),
                is_error: true,
                needs_summarization: false,
            };
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => return PluginOutput {
                content: format!("Failed to spawn plugin '{}': {}", plugin_name, e),
                is_error: true,
                needs_summarization: false,
            },
        };

        // setsid() in pre_exec made the plugin a process-group leader, so a
        // negative pid kills the plugin and all of its children.
        let pid = child.id() as i32;
        let done = Arc::new(AtomicBool::new(false));
        let watcher = cancel.map(|cancel| {
            let done = Arc::clone(&done);
            std::thread::spawn(move || {
                while !done.load(Ordering::Relaxed) {
                    if cancel.load(Ordering::Relaxed) {
                        unsafe {
                            libc::kill(-pid, libc::SIGKILL);
                            libc::kill(pid, libc::SIGKILL);
                        }
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
            })
        });

        // Write request to stdin
        if let Some(mut stdin) = child.stdin.take() {
            let _ = writeln!(stdin, "{}", serde_json::to_string(&request).unwrap());
            // stdin dropped here, closing it
        }

        // Read response from stdout
        let result = if let Some(stdout) = child.stdout.take() {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            match reader.read_line(&mut line) {
                Ok(0) => {
                    // Plugin exited without writing to stdout - collect diagnostics.
                    let status = child.wait().ok();
                    let mut stderr_text = String::new();
                    if let Some(mut se) = child.stderr.take() {
                        use std::io::Read;
                        let _ = se.read_to_string(&mut stderr_text);
                    }
                    let exit_info = status
                        .and_then(|s| s.code())
                        .map(|c| format!(" (exit code {c})"))
                        .unwrap_or_else(|| status.map_or(String::new(), |_| " (killed by signal)".into()));
                    let detail = if stderr_text.trim().is_empty() {
                        String::new()
                    } else {
                        format!(": {}", stderr_text.trim())
                    };
                    PluginOutput {
                        content: format!("Plugin produced no output{exit_info}{detail}"),
                        is_error: true,
                        needs_summarization: false,
                    }
                }
                Ok(_) => match serde_json::from_str::<PluginResponse>(&line) {
                    Ok(resp) => PluginOutput { content: resp.content, is_error: resp.is_error, needs_summarization: resp.needs_summarization },
                    Err(e) => PluginOutput { content: format!("Invalid plugin response: {e}"), is_error: true, needs_summarization: false },
                },
                Err(e) => PluginOutput { content: format!("Failed to read plugin output: {e}"), is_error: true, needs_summarization: false },
            }
        } else {
            PluginOutput { content: "No stdout from plugin".to_string(), is_error: true, needs_summarization: false }
        };

        let _ = child.wait();
        done.store(true, Ordering::Relaxed);
        if let Some(watcher) = watcher {
            let _ = watcher.join();
        }
        if cancel_check.is_some_and(|c| c.load(Ordering::SeqCst)) {
            return PluginOutput {
                content: "Tool cancelled".to_string(),
                is_error: true,
                needs_summarization: false,
            };
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn cancellable_execution_kills_plugin_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("marker");
        let script = dir.path().join("fake-plugin");
        std::fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 0.2\necho done > '{}'\n",
                marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut mgr = ClientPluginManager::new(false, "bwrap");
        mgr.set_plugin_bin(script);
        let cancel = Arc::new(AtomicBool::new(false));
        let cancel_for_thread = Arc::clone(&cancel);
        let handle = std::thread::spawn(move || {
            mgr.execute_tool_cancellable(
                "builtin",
                "bash",
                &serde_json::json!({"command": "x"}),
                None,
                false,
                cancel_for_thread,
            )
        });
        std::thread::sleep(std::time::Duration::from_millis(60));
        cancel.store(true, Ordering::Relaxed);
        let output = handle.join().unwrap();
        assert!(output.is_error);
        assert_eq!(output.content, "Tool cancelled");
        std::thread::sleep(std::time::Duration::from_millis(300));
        assert!(!marker.exists(), "cancelled plugin kept running");
    }
}
