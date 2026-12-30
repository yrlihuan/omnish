use omnish_context::StreamReader;
use omnish_llm::tool::ToolResult;
use omnish_store::command::CommandRecord;
use std::sync::Arc;

/// Maximum lines to return from get_output to prevent huge responses.
const MAX_OUTPUT_LINES: usize = 500;
/// Maximum bytes to return from get_output.
const MAX_OUTPUT_BYTES: usize = 50_000;

pub struct CommandQueryTool {
    commands: Vec<CommandRecord>,
    stream_reader: Arc<dyn StreamReader>,
}

impl CommandQueryTool {
    pub fn new(
        commands: Vec<CommandRecord>,
        stream_reader: Arc<dyn StreamReader>,
    ) -> Self {
        Self { commands, stream_reader }
    }

    pub fn list_history(&self, count: usize, grep: Option<&str>) -> String {
        let commands = &self.commands;
        if commands.is_empty() {
            return "No commands in history.".to_string();
        }

        let pattern = match grep {
            Some(p) if !p.is_empty() => match regex::RegexBuilder::new(p)
                .case_insensitive(true)
                .build()
            {
                Ok(re) => Some(re),
                Err(e) => return format!("Error: invalid regex {:?}: {}", p, e),
            },
            _ => None,
        };

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;

        // Walk commands newest-first, collect up to `count` matches, then reverse to
        // chronological order. With a grep filter, this means "last N matches" rather
        // than "search within last N commands".
        let mut picked: Vec<(usize, &CommandRecord)> = Vec::new();
        for (idx, cmd) in commands.iter().enumerate().rev() {
            let cmd_line = match cmd.command_line.as_deref() {
                Some(line) if !line.is_empty() => line,
                _ => continue,
            };
            if let Some(re) = &pattern {
                if !re.is_match(cmd_line) {
                    continue;
                }
            }
            picked.push((idx, cmd));
            if picked.len() >= count {
                break;
            }
        }
        picked.reverse();

        if picked.is_empty() {
            return match grep {
                Some(p) if !p.is_empty() => format!("No commands matching {:?}.", p),
                _ => "No commands in history.".to_string(),
            };
        }

        let mut lines = Vec::new();
        for (idx, cmd) in picked {
            let cmd_line = cmd.command_line.as_deref().unwrap_or("");
            let seq = idx + 1; // 1-based
            let exit = cmd.exit_code.map(|c| format!("exit {}", c)).unwrap_or_default();
            let ago = format_ago(now_ms, cmd.started_at);
            lines.push(format!("[seq={}] {}  ({}, {})", seq, cmd_line, exit, ago));
        }
        lines.join("\n")
    }

    /// Build a system-reminder string for the chat user message.
    /// Includes current time, working directory, git status, platform info, and optionally last N commands.
    /// Session attrs (from client probes) provide live_cwd, platform, and os_version.
    /// When `include_commands` is false, the recent commands section is omitted (used in chat mode
    /// where the agent can query commands via tools).
    ///
    /// `session_id` is used to scope the cwd fallback to the current session's commands;
    /// `self.commands` may aggregate commands across all sessions (all hosts), so using
    /// `commands.last()` unconditionally can leak another host's cwd into this reminder.
    pub fn build_system_reminder(&self, session_id: &str, count: usize, session_attrs: &std::collections::HashMap<String, String>, include_commands: bool) -> String {
        let commands = &self.commands;

        let now = chrono::Local::now();
        let today = now.format("%Y-%m-%d").to_string();

        // Current directory: prefer live cwd from client probe, fall back to the most recent
        // command from THIS session (never cross-session, since commands may span all hosts).
        let cwd = session_attrs.get("shell_cwd").map(|s| s.as_str())
            .or_else(|| commands.iter().rev()
                .find(|c| c.session_id == session_id)
                .and_then(|c| c.cwd.as_deref()))
            .unwrap_or("(unknown)");

        // Check if cwd is a git repo
        let is_git_repo = std::process::Command::new("git")
            .args(["rev-parse", "--is-inside-work-tree"])
            .current_dir(cwd)
            .output()
            .map(|o| o.status.success())
            .unwrap_or(false);
        let is_git_repo_str = if is_git_repo { "Yes" } else { "No" };

        // Platform info: prefer client-reported values, fall back to daemon's own
        let default_platform = std::env::consts::OS.to_string();
        let platform = session_attrs.get("platform").unwrap_or(&default_platform);
        let default_os_version = std::process::Command::new("uname")
            .arg("-r")
            .output()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .unwrap_or_else(|_| "unknown".to_string());
        let os_version = session_attrs.get("os_version").unwrap_or(&default_os_version);

        // Hostname: prefer the client-reported value (a thread may continue on a
        // different machine), fall back to the daemon host's own hostname.
        let default_hostname = nix::unistd::gethostname()
            .ok()
            .and_then(|h| h.into_string().ok())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "(unknown)".to_string());
        let hostname = session_attrs
            .get("hostname")
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(&default_hostname);

        if !include_commands {
            return format!(
                "<system-reminder>\nWORKING DIR: {}\n\nIs directory a git repo: {}\n\nPlatform: {}\n\nOS Version: {}\n\nHOSTNAME: {}\n\nToday's date: {}\n</system-reminder>",
                cwd, is_git_repo_str, platform, os_version, hostname, today
            );
        }

        // Last N commands (skip entries with no command_line)
        let start = commands.len().saturating_sub(count);
        let mut cmd_lines = Vec::new();
        for (i, cmd) in commands[start..].iter().enumerate() {
            let cmd_line = match cmd.command_line.as_deref() {
                Some(line) if !line.is_empty() => line,
                _ => continue,
            };
            let seq = start + i + 1;
            let failed = match cmd.exit_code {
                Some(code) if code != 0 => " [FAILED]",
                _ => "",
            };
            cmd_lines.push(format!("[seq={}] {}{}", seq, cmd_line, failed));
        }

        let cmds = if cmd_lines.is_empty() {
            "(none)".to_string()
        } else {
            cmd_lines.join("\n")
        };

        format!(
            "<system-reminder>\nWORKING DIR: {}\n\nIs directory a git repo: {}\n\nPlatform: {}\n\nOS Version: {}\n\nHOSTNAME: {}\n\nToday's date: {}\n\nLAST {} COMMANDS:\n{}\n</system-reminder>",
            cwd, is_git_repo_str, platform, os_version, hostname, today, count, cmds
        )
    }

    fn get_output(&self, seq: usize) -> Result<String, String> {
        let commands = &self.commands;
        if seq == 0 || seq > commands.len() {
            return Err(format!("seq {} out of range (1-{})", seq, commands.len()));
        }
        let cmd = &commands[seq - 1];
        if cmd.stream_length == 0 {
            return Ok("(no output recorded)".to_string());
        }
        let entries = self
            .stream_reader
            .read_command_output(cmd.stream_offset, cmd.stream_length)
            .map_err(|e| format!("reading command output: {}", e))?;
        let mut raw = Vec::new();
        for entry in &entries {
            if entry.direction == 1 { // Output direction
                raw.extend_from_slice(&entry.data);
            }
        }
        let text = omnish_context::strip_ansi(&raw);
        // Skip first line (echoed command)
        let text = match text.find('\n') {
            Some(pos) => text[pos + 1..].trim_start().to_string(),
            None => text,
        };
        // Truncate by lines and bytes
        let mut result = String::new();
        for (line_count, line) in text.lines().enumerate() {
            if line_count >= MAX_OUTPUT_LINES || result.len() + line.len() > MAX_OUTPUT_BYTES {
                result.push_str(&format!("\n... (truncated, {} total lines)", text.lines().count()));
                break;
            }
            if line_count > 0 { result.push('\n'); }
            result.push_str(line);
        }
        Ok(result)
    }

    /// Full detail view of a single command for `/debug command <seq>`.
    pub fn get_command_detail(&self, seq: usize) -> Result<String, String> {
        let commands = &self.commands;
        if seq == 0 || seq > commands.len() {
            return Err(format!("seq {} out of range (1-{})", seq, commands.len()));
        }
        let cmd = &commands[seq - 1];
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        let mut lines = Vec::new();
        lines.push(format!("[seq={}] {}", seq, cmd.command_line.as_deref().unwrap_or("(none)")));
        lines.push(format!("  cwd:    {}", cmd.cwd.as_deref().unwrap_or("(unknown)")));
        lines.push(format!("  exit:   {}", cmd.exit_code.map(|c| c.to_string()).unwrap_or("(none)".into())));
        lines.push(format!("  time:   {}", format_ago(now_ms, cmd.started_at)));
        if let Some(ended) = cmd.ended_at {
            let dur_ms = ended.saturating_sub(cmd.started_at);
            if dur_ms < 1000 {
                lines.push(format!("  dur:    {}ms", dur_ms));
            } else {
                lines.push(format!("  dur:    {:.1}s", dur_ms as f64 / 1000.0));
            }
        }
        lines.push(format!("  id:     {}", cmd.command_id));
        lines.push(String::new());
        lines.push("--- output ---".to_string());
        lines.push(self.get_output(seq)?);
        Ok(lines.join("\n"))
    }

    pub fn execute(&self, tool_name: &str, input: &serde_json::Value) -> ToolResult {
        let tool_use_id = String::new(); // Filled by caller
        match tool_name {
            "omnish_list_history" => {
                let count = input["count"].as_u64().unwrap_or(20) as usize;
                let grep = input["grep"].as_str();
                let content = self.list_history(count, grep);
                ToolResult { tool_use_id, content, is_error: false }
            }
            "omnish_get_output" => {
                let seq = input["seq"].as_u64().unwrap_or(0) as usize;
                if seq == 0 {
                    return ToolResult {
                        tool_use_id,
                        content: "Error: 'seq' is required".to_string(),
                        is_error: true,
                    };
                }
                let command = input["command"].as_str().unwrap_or("");
                if command.is_empty() {
                    return ToolResult {
                        tool_use_id,
                        content: "Error: 'command' is required".to_string(),
                        is_error: true,
                    };
                }
                // Validate command matches the recorded command at this seq
                if seq <= self.commands.len() {
                    let recorded = self.commands[seq - 1].command_line.as_deref().unwrap_or("");
                    if recorded != command {
                        return ToolResult {
                            tool_use_id,
                            content: format!(
                                "Error: command mismatch at seq {}.\n  expected: {}\n  got: {}",
                                seq, recorded, command
                            ),
                            is_error: true,
                        };
                    }
                }
                match self.get_output(seq) {
                    Ok(content) => ToolResult { tool_use_id, content, is_error: false },
                    Err(e) => ToolResult {
                        tool_use_id,
                        content: format!("Error: {}", e),
                        is_error: true,
                    },
                }
            }
            _ => ToolResult {
                tool_use_id,
                content: format!("Error: unknown tool '{}'", tool_name),
                is_error: true,
            },
        }
    }

    /// Register command query tool metadata and definitions with a ToolRegistry.
    /// This is a static method - it doesn't need a CommandQueryTool instance.
    pub fn register(registry: &crate::tool_registry::ToolRegistry) {
        use crate::tool_registry::{ToolMeta, CustomStatusFn};
        use std::sync::Arc;

        let status_fn: CustomStatusFn = Arc::new(|tool_name, input| {
            match tool_name {
                "omnish_list_history" => {
                    let count = input["count"].as_u64().unwrap_or(20);
                    match input["grep"].as_str() {
                        Some(p) if !p.is_empty() => format!("grep {:?}, last {}", p, count),
                        _ => format!("last {}", count),
                    }
                }
                "omnish_get_output" => {
                    let seq = input["seq"].as_u64().unwrap_or(0);
                    let command = input["command"].as_str().unwrap_or("");
                    if command.is_empty() {
                        format!("[{}]", seq)
                    } else {
                        format!("[{}] {}", seq, command)
                    }
                }
                _ => String::new(),
            }
        });

        registry.register(ToolMeta {
            name: "omnish_list_history".to_string(),
            display_name: "History".to_string(),
            formatter: "default".to_string(),
            status_template: String::new(),
            custom_status: Some(status_fn.clone()),
            plugin_type: None,
            plugin_name: None,
            summarization_prompt: None,
            result_images: false,
        });

        registry.register(ToolMeta {
            name: "omnish_get_output".to_string(),
            display_name: "GetOutput".to_string(),
            formatter: "default".to_string(),
            status_template: String::new(),
            custom_status: Some(status_fn),
            plugin_type: None,
            plugin_name: None,
            summarization_prompt: None,
            result_images: false,
        });

        registry.register_def(omnish_llm::tool::ToolDef {
            name: "omnish_list_history".to_string(),
            description: "List recent shell command history.\n\
                \n\
                Use `grep` only when the user explicitly asks about a specific command \
                (e.g. \"find the git command I ran earlier\", \"show me the cargo test invocation\"). \
                For general questions about recent activity, omit `grep` and just list with `count`.\n\
                \n\
                Examples:\n\
                - {\"count\": 50}                  - the last 50 commands, no filter\n\
                - {\"grep\": \"^git\"}             - recent commands starting with `git`\n\
                - {\"grep\": \"cargo (test|build)\"} - recent cargo test/build commands\n\
                - {\"grep\": \"docker\", \"count\": 5} - last 5 docker-related commands".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "count": {
                        "type": "integer",
                        "description": "Number of commands to return (default 20). When `grep` is set, this caps the number of matches returned (newest first)."
                    },
                    "grep": {
                        "type": "string",
                        "description": "Optional case-insensitive Rust regex applied to each command line; only matching commands are returned. Use anchors (^, $) and groups freely. Omit to list recent commands without filtering."
                    }
                }
            }),
            cache: omnish_llm::backend::CacheHint::None,
        });

        registry.register_def(omnish_llm::tool::ToolDef {
            name: "omnish_get_output".to_string(),
            description: "Get the full output of a specific shell command by its sequence number. \
                Use omnish_list_history to find the sequence number first.".to_string(),
            input_schema: serde_json::json!({
                "type": "object",
                "properties": {
                    "seq": {
                        "type": "integer",
                        "description": "Command sequence number (from omnish_list_history or <system-reminder>)"
                    },
                    "command": {
                        "type": "string",
                        "description": "The command string at that seq (must match the recorded command)"
                    }
                },
                "required": ["seq", "command"]
            }),
            cache: omnish_llm::backend::CacheHint::None,
        });
    }

}

fn format_ago(now_ms: u64, started_at: u64) -> String {
    let diff_s = now_ms.saturating_sub(started_at) / 1000;
    if diff_s < 60 { format!("{}s ago", diff_s) }
    else if diff_s < 3600 { format!("{}m ago", diff_s / 60) }
    else if diff_s < 86400 { format!("{}h ago", diff_s / 3600) }
    else { format!("{}d ago", diff_s / 86400) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnish_store::stream::StreamEntry;

    struct DummyReader;
    impl StreamReader for DummyReader {
        fn read_command_output(&self, _offset: u64, _length: u64) -> anyhow::Result<Vec<StreamEntry>> {
            Ok(vec![])
        }
    }

    fn make_cmd(cmd_line: &str, cwd: Option<&str>, exit_code: Option<i32>) -> CommandRecord {
        make_cmd_for_session("s1", cmd_line, cwd, exit_code)
    }

    fn make_cmd_for_session(session_id: &str, cmd_line: &str, cwd: Option<&str>, exit_code: Option<i32>) -> CommandRecord {
        CommandRecord {
            command_id: String::new(),
            session_id: session_id.to_string(),
            command_line: Some(cmd_line.to_string()),
            cwd: cwd.map(|s| s.to_string()),
            started_at: 0,
            ended_at: None,
            output_summary: String::new(),
            stream_offset: 0,
            stream_length: 0,
            exit_code,
        }
    }

    fn make_tool(commands: Vec<CommandRecord>) -> CommandQueryTool {
        CommandQueryTool::new(commands, Arc::new(DummyReader))
    }

    fn make_attrs(cwd: Option<&str>) -> std::collections::HashMap<String, String> {
        let mut attrs = std::collections::HashMap::new();
        if let Some(cwd) = cwd {
            attrs.insert("shell_cwd".to_string(), cwd.to_string());
        }
        attrs
    }

    #[test]
    fn test_cwd_prefers_live_cwd_over_command_record() {
        let tool = make_tool(vec![
            make_cmd("ls", Some("/home/user/old"), Some(0)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(Some("/home/user/live")), true);
        assert!(reminder.contains("WORKING DIR: /home/user/live"));
        assert!(!reminder.contains("/home/user/old"));
    }

    #[test]
    fn test_cwd_falls_back_to_last_command_cwd() {
        let tool = make_tool(vec![
            make_cmd("cd /tmp", Some("/tmp"), Some(0)),
            make_cmd("ls", Some("/home/user/proj"), Some(0)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("WORKING DIR: /home/user/proj"));
    }

    #[test]
    fn test_cwd_fallback_ignores_other_sessions() {
        // Commands aggregated from multiple sessions: the last one globally belongs
        // to another session (could be another host). The fallback must not leak it
        // into the current session's system-reminder.
        let tool = make_tool(vec![
            make_cmd_for_session("s1", "ls", Some("/home/user/proj"), Some(0)),
            make_cmd_for_session("s2", "ls", Some("/other/host/path"), Some(0)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("WORKING DIR: /home/user/proj"));
        assert!(!reminder.contains("/other/host/path"));
    }

    #[test]
    fn test_cwd_unknown_when_only_other_session_commands() {
        // Current session has no commands yet; only another session has recorded any.
        // Fallback must return (unknown), never the other session's cwd.
        let tool = make_tool(vec![
            make_cmd_for_session("other", "ls", Some("/other/host/path"), Some(0)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("WORKING DIR: (unknown)"));
        assert!(!reminder.contains("/other/host/path"));
    }

    #[test]
    fn test_cwd_unknown_when_no_source() {
        let tool = make_tool(vec![
            make_cmd("ls", None, Some(0)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("WORKING DIR: (unknown)"));
    }

    #[test]
    fn test_cwd_unknown_when_no_commands_and_no_live() {
        let tool = make_tool(vec![]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("WORKING DIR: (unknown)"));
    }

    #[test]
    fn test_failed_command_shows_failed_marker() {
        let tool = make_tool(vec![
            make_cmd("cargo build", None, Some(0)),
            make_cmd("cargo test", None, Some(1)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("[seq=1] cargo build\n"));
        assert!(reminder.contains("[seq=2] cargo test [FAILED]"));
    }

    #[test]
    fn test_reminder_limits_to_last_n_commands() {
        let commands: Vec<_> = (1..=10)
            .map(|i| make_cmd(&format!("cmd{}", i), None, Some(0)))
            .collect();
        let tool = make_tool(commands);
        let reminder = tool.build_system_reminder("s1", 3, &make_attrs(None), true);
        assert!(!reminder.contains("cmd7"));
        assert!(reminder.contains("[seq=8] cmd8"));
        assert!(reminder.contains("[seq=9] cmd9"));
        assert!(reminder.contains("[seq=10] cmd10"));
    }

    #[test]
    fn test_reminder_contains_time_and_structure() {
        let tool = make_tool(vec![make_cmd("ls", Some("/tmp"), Some(0))]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.starts_with("<system-reminder>"));
        assert!(reminder.ends_with("</system-reminder>"));
        assert!(reminder.contains("WORKING DIR: /tmp"));
        assert!(reminder.contains("LAST 5 COMMANDS:"));
    }

    #[test]
    fn test_reminder_uses_client_platform_info() {
        let tool = make_tool(vec![]);
        let mut attrs = std::collections::HashMap::new();
        attrs.insert("platform".to_string(), "macos".to_string());
        attrs.insert("os_version".to_string(), "23.1.0".to_string());
        attrs.insert("hostname".to_string(), "workstation".to_string());
        let reminder = tool.build_system_reminder("s1", 5, &attrs, true);
        assert!(reminder.contains("Platform: macos"), "reminder: {}", reminder);
        assert!(reminder.contains("OS Version: 23.1.0"), "reminder: {}", reminder);
        assert!(reminder.contains("HOSTNAME: workstation"), "reminder: {}", reminder);
    }

    #[test]
    fn test_reminder_hostname_falls_back_to_daemon_host() {
        // No client-reported hostname: fall back to the daemon's own hostname
        // rather than emitting an empty HOSTNAME line.
        let tool = make_tool(vec![]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), true);
        assert!(reminder.contains("HOSTNAME: "), "reminder: {}", reminder);
        assert!(!reminder.contains("HOSTNAME: \n"), "reminder: {}", reminder);
    }

    #[test]
    fn test_reminder_without_commands() {
        let tool = make_tool(vec![
            make_cmd("cargo build", None, Some(0)),
            make_cmd("cargo test", None, Some(1)),
        ]);
        let reminder = tool.build_system_reminder("s1", 5, &make_attrs(None), false);
        assert!(reminder.starts_with("<system-reminder>"));
        assert!(reminder.ends_with("</system-reminder>"));
        assert!(!reminder.contains("LAST"));
        assert!(!reminder.contains("cargo build"));
        assert!(!reminder.contains("cargo test"));
        // Should still contain environment info
        assert!(reminder.contains("WORKING DIR:"));
        assert!(reminder.contains("Today's date:"));
        assert!(reminder.contains("Platform:"));
        assert!(reminder.contains("HOSTNAME:"));
    }

    #[test]
    fn test_register_command_query_tools() {
        use crate::tool_registry::ToolRegistry;
        let reg = ToolRegistry::new();
        CommandQueryTool::register(&reg);
        assert_eq!(reg.display_name("omnish_list_history"), "History");
        assert_eq!(reg.display_name("omnish_get_output"), "GetOutput");
        let defs = reg.all_defs();
        assert!(defs.iter().any(|d| d.name == "omnish_list_history"));
        assert!(defs.iter().any(|d| d.name == "omnish_get_output"));
    }

    #[test]
    fn test_register_custom_status_text() {
        use crate::tool_registry::ToolRegistry;
        let reg = ToolRegistry::new();
        CommandQueryTool::register(&reg);
        let input = serde_json::json!({"seq": 3, "command": "git status"});
        assert_eq!(reg.status_text("omnish_get_output", &input), "[3] git status");
        let input2 = serde_json::json!({"count": 10});
        assert_eq!(reg.status_text("omnish_list_history", &input2), "last 10");
        let input3 = serde_json::json!({"count": 5, "grep": "git"});
        assert_eq!(reg.status_text("omnish_list_history", &input3), "grep \"git\", last 5");
    }

    #[test]
    fn test_list_history_no_grep_returns_recent() {
        let commands: Vec<_> = (1..=5)
            .map(|i| make_cmd(&format!("cmd{}", i), None, Some(0)))
            .collect();
        let tool = make_tool(commands);
        let out = tool.list_history(3, None);
        assert!(!out.contains("cmd2"));
        assert!(out.contains("[seq=3] cmd3"));
        assert!(out.contains("[seq=4] cmd4"));
        assert!(out.contains("[seq=5] cmd5"));
    }

    #[test]
    fn test_list_history_grep_filters_by_regex() {
        let tool = make_tool(vec![
            make_cmd("git status", None, Some(0)),
            make_cmd("ls", None, Some(0)),
            make_cmd("git log", None, Some(0)),
            make_cmd("cargo build", None, Some(0)),
            make_cmd("git diff", None, Some(0)),
        ]);
        let out = tool.list_history(10, Some("git"));
        assert!(out.contains("[seq=1] git status"));
        assert!(out.contains("[seq=3] git log"));
        assert!(out.contains("[seq=5] git diff"));
        assert!(!out.contains("ls"));
        assert!(!out.contains("cargo build"));
    }

    #[test]
    fn test_list_history_grep_case_insensitive() {
        let tool = make_tool(vec![
            make_cmd("Git Status", None, Some(0)),
            make_cmd("CARGO build", None, Some(0)),
        ]);
        let out = tool.list_history(10, Some("git"));
        assert!(out.contains("Git Status"));
        assert!(!out.contains("CARGO build"));
    }

    #[test]
    fn test_list_history_grep_count_caps_matches() {
        let commands: Vec<_> = (1..=5)
            .map(|i| make_cmd(&format!("git op{}", i), None, Some(0)))
            .collect();
        let tool = make_tool(commands);
        let out = tool.list_history(2, Some("git"));
        // count=2 keeps the two most recent matches in chronological order
        assert!(!out.contains("op1"));
        assert!(!out.contains("op2"));
        assert!(!out.contains("op3"));
        assert!(out.contains("[seq=4] git op4"));
        assert!(out.contains("[seq=5] git op5"));
    }

    #[test]
    fn test_list_history_grep_regex_anchors() {
        let tool = make_tool(vec![
            make_cmd("git status", None, Some(0)),
            make_cmd("agit status", None, Some(0)),
        ]);
        let out = tool.list_history(10, Some("^git"));
        assert!(out.contains("[seq=1] git status"));
        assert!(!out.contains("agit"));
    }

    #[test]
    fn test_list_history_grep_no_match_message() {
        let tool = make_tool(vec![
            make_cmd("ls", None, Some(0)),
            make_cmd("pwd", None, Some(0)),
        ]);
        let out = tool.list_history(10, Some("git"));
        assert!(out.contains("No commands matching"));
        assert!(out.contains("\"git\""));
    }

    #[test]
    fn test_list_history_invalid_regex_returns_error() {
        let tool = make_tool(vec![make_cmd("ls", None, Some(0))]);
        let out = tool.list_history(10, Some("(unclosed"));
        assert!(out.starts_with("Error: invalid regex"));
    }

    #[test]
    fn test_list_history_empty_grep_treated_as_unset() {
        let tool = make_tool(vec![
            make_cmd("ls", None, Some(0)),
            make_cmd("pwd", None, Some(0)),
        ]);
        let out = tool.list_history(10, Some(""));
        assert!(out.contains("ls"));
        assert!(out.contains("pwd"));
    }

    struct FailingReader;
    impl StreamReader for FailingReader {
        fn read_command_output(&self, _offset: u64, _length: u64) -> anyhow::Result<Vec<StreamEntry>> {
            anyhow::bail!("stream file missing or truncated")
        }
    }

    #[test]
    fn test_command_detail_output_read_error_is_error() {
        let mut cmd = make_cmd("echo hi", None, Some(0));
        cmd.stream_length = 10;
        let tool = CommandQueryTool::new(vec![cmd], Arc::new(FailingReader));
        let err = tool.get_command_detail(1).unwrap_err();
        assert!(err.contains("reading command output"), "{}", err);
        let result = tool.execute(
            "omnish_get_output",
            &serde_json::json!({"seq": 1, "command": "echo hi"}),
        );
        assert!(result.is_error);
        assert!(result.content.contains("reading command output"));
    }

    #[test]
    fn test_command_detail_no_stream_output_is_ok() {
        let tool = make_tool(vec![make_cmd("echo hi", None, Some(0))]);
        let detail = tool.get_command_detail(1).unwrap();
        assert!(detail.contains("(no output recorded)"));
        assert!(tool.get_command_detail(0).is_err());
        assert!(tool.get_command_detail(2).is_err());
    }
}
