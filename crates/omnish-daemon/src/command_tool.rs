//! Daemon-side `omnish_command` tool: lets interactive-chat LLMs invoke a
//! whitelisted omnish slash command as if typed at the `>` prompt.

use crate::task_store::{
    is_builtin_task_name, parse_task_session_args, TaskSessionAction,
};
use crate::tool_registry::ToolRegistry;
use omnish_common::command::{parse_limit, parse_redirect, shell_split, OutputLimit};
use std::sync::Arc;

pub const TOOL_NAME: &str = "omnish_command";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AllowedModelCommand {
    Tasks(String),
    Debug(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DebugCommand {
    Help,
    Session,
    Daemon,
    Commands(usize),
    Command(usize),
}

fn parse_debug_tokens(tokens: &[String]) -> Result<DebugCommand, String> {
    let Some(sub) = tokens.first().map(String::as_str) else {
        return Err("missing /debug subcommand; call '/debug help'".to_string());
    };
    match sub {
        "help" => {
            if tokens.len() != 1 {
                return Err("usage: /debug help".to_string());
            }
            Ok(DebugCommand::Help)
        }
        "session" => {
            if tokens.len() != 1 {
                return Err("usage: /debug session".to_string());
            }
            Ok(DebugCommand::Session)
        }
        "daemon" => {
            if tokens.len() != 1 {
                return Err("usage: /debug daemon".to_string());
            }
            Ok(DebugCommand::Daemon)
        }
        "commands" => {
            if tokens.len() > 2 {
                return Err("usage: /debug commands [count]".to_string());
            }
            let count = match tokens.get(1) {
                Some(count) => {
                    let parsed = count
                        .parse::<usize>()
                        .map_err(|_| format!("invalid command count '{}'", count))?;
                    if parsed == 0 {
                        return Err("command count must be greater than 0".to_string());
                    }
                    parsed
                }
                None => 30,
            };
            Ok(DebugCommand::Commands(count))
        }
        "command" => {
            if tokens.len() != 2 {
                return Err("usage: /debug command <seq>".to_string());
            }
            let seq = tokens[1]
                .parse::<usize>()
                .map_err(|_| format!("invalid command sequence '{}'", tokens[1]))?;
            Ok(DebugCommand::Command(seq))
        }
        "events" | "client" | "log" => Err(format!(
            "'/debug {}' is not available via omnish_command; call '/debug help'",
            sub
        )),
        other => Err(format!(
            "command '/debug {}' is not allowed via omnish_command; call '/debug help'",
            other
        )),
    }
}

/// Parse the daemon-side `/debug` handler subcommand.
pub fn parse_debug_sub(sub: &str) -> Result<DebugCommand, String> {
    let tokens = shell_split(sub)?;
    if tokens.len() == 1 && tokens[0] == "debug_help" {
        return Ok(DebugCommand::Help);
    }
    parse_debug_tokens(&tokens)
}

pub fn debug_handler_sub(command: &DebugCommand) -> String {
    match command {
        DebugCommand::Help => "debug_help".to_string(),
        DebugCommand::Session => "session".to_string(),
        DebugCommand::Daemon => "daemon".to_string(),
        DebugCommand::Commands(count) => format!("commands {}", count),
        DebugCommand::Command(seq) => format!("command {}", seq),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedModelCommand {
    pub command: AllowedModelCommand,
    pub limit: Option<OutputLimit>,
}

fn task_args_have_purge(args: &[String]) -> bool {
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg == "--purge" || arg.starts_with("--purge=") {
            return true;
        }
        if matches!(
            arg.as_str(),
            "--schedule" | "--targets" | "--prompt" | "--timeout" | "--timeout-secs" | "--tail"
        ) {
            i += 1;
        }
    }
    false
}

fn validate_tasks_args(args: &[String]) -> Result<(), String> {
    if task_args_have_purge(args) {
        return Err("'--purge' is not allowed via omnish_command".to_string());
    }
    if args.is_empty() {
        return Ok(());
    }
    let sub = args[0].as_str();
    match sub {
        "help" => {
            if args.len() != 1 {
                return Err("usage: /tasks help".to_string());
            }
            Ok(())
        }
        "hosts" => {
            if args.len() != 1 {
                return Err("usage: /tasks hosts".to_string());
            }
            Ok(())
        }
        "show" => {
            if args.len() != 2 {
                return Err("usage: /tasks show <name>".to_string());
            }
            Ok(())
        }
        "new" => {
            if args.len() < 2 {
                return Err("usage: /tasks new <name> --schedule <cron> --targets <targets> --prompt <prompt>".to_string());
            }
            let name = &args[1];
            if is_builtin_task_name(name) {
                return Err(format!(
                    "cannot create built-in task '{}' via omnish_command",
                    name
                ));
            }
            Ok(())
        }
        "delete" => {
            if args.len() != 2 {
                return Err(
                    "usage: /tasks delete <name> (only <name> is allowed via omnish_command)"
                        .to_string(),
                );
            }
            if is_builtin_task_name(&args[1]) {
                return Err(format!(
                    "managing built-in task '{}' is not allowed via omnish_command",
                    args[1]
                ));
            }
            Ok(())
        }
        "session" => {
            let session = parse_task_session_args(args)?;
            if is_builtin_task_name(&session.name) {
                return Err(format!(
                    "managing built-in task '{}' is not allowed via omnish_command",
                    session.name
                ));
            }
            if session.action == TaskSessionAction::Reset {
                return Err("'/tasks session reset' is not allowed via omnish_command".to_string());
            }
            Ok(())
        }
        "edit" | "enable" | "disable" | "run" | "stop" => {
            if args.len() < 2 {
                return Err(format!("usage: /tasks {} <name>", sub));
            }
            let name = &args[1];
            if is_builtin_task_name(name) {
                return Err(format!(
                    "managing built-in task '{}' is not allowed via omnish_command",
                    name
                ));
            }
            Ok(())
        }
        "logs" => {
            if args.len() < 2 {
                return Err("usage: /tasks logs <name> [run_id] [--tail N]".to_string());
            }
            Ok(())
        }
        other => Err(format!(
            "command '/tasks {}' is not allowed via omnish_command; call '/tasks help'",
            other
        )),
    }
}

/// Parse and validate a model-supplied command against the fixed whitelist.
pub fn parse_model_command(input: &str) -> Result<ParsedModelCommand, String> {
    let input = input.trim();
    if input.is_empty() {
        return Err("command is empty; call '/tasks help' or '/debug help'".to_string());
    }
    if input.starts_with("__cmd:") {
        return Err("internal __cmd: commands are not allowed".to_string());
    }
    if !input.starts_with('/') {
        return Err("command must start with '/'; supported commands: /tasks, /debug".to_string());
    }
    let (without_redirect, redirect) = parse_redirect(input);
    if redirect.is_some() {
        return Err("output redirection ('>') is not allowed via omnish_command".to_string());
    }
    let (command_str, limit) = parse_limit(without_redirect);
    let command_str = command_str.trim();
    let tokens = shell_split(command_str)?;
    let Some(first) = tokens.first() else {
        return Err("command is empty; call '/tasks help' or '/debug help'".to_string());
    };
    match first.as_str() {
        "/tasks" => {
            validate_tasks_args(&tokens[1..])?;
            let remainder = command_str.strip_prefix("/tasks").unwrap_or("").trim();
            let handler_sub = if remainder.is_empty() {
                "tasks".to_string()
            } else {
                format!("tasks {}", remainder)
            };
            Ok(ParsedModelCommand {
                command: AllowedModelCommand::Tasks(handler_sub),
                limit,
            })
        }
        "/debug" => {
            let parsed_debug = parse_debug_tokens(&tokens[1..])?;
            Ok(ParsedModelCommand {
                command: AllowedModelCommand::Debug(debug_handler_sub(&parsed_debug)),
                limit,
            })
        }
        other => Err(format!(
            "command '{}' is not allowed via omnish_command; supported commands: /tasks, /debug",
            other
        )),
    }
}

pub fn register(registry: &ToolRegistry) {
    use crate::tool_registry::{CustomStatusFn, ToolMeta};

    let status_fn: CustomStatusFn = Arc::new(|_tool_name, input| {
        let command = input["command"].as_str().unwrap_or("");
        if command.chars().count() > 80 {
            let mut out: String = command.chars().take(80).collect();
            out.push_str("...");
            out
        } else {
            command.to_string()
        }
    });

    registry.register(ToolMeta {
        name: TOOL_NAME.to_string(),
        display_name: "Command".to_string(),
        formatter: "default".to_string(),
        status_template: String::new(),
        custom_status: Some(status_fn),
        plugin_type: None,
        plugin_name: None,
        summarization_prompt: None,
        result_images: false,
    });

    registry.register_def(omnish_llm::tool::ToolDef {
        name: TOOL_NAME.to_string(),
        description: "Run an allowed omnish command as if typed at the '>' prompt. \
            Supported whitelist: /tasks and /debug. Call '/tasks help' or '/debug help' \
            first for syntax and restrictions. Output redirection and internal __cmd: \
            commands are rejected."
            .to_string(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "command": {
                    "type": "string",
                    "description": "Full omnish slash command, for example '/tasks help' or '/debug help'."
                }
            },
            "required": ["command"]
        }),
        cache: omnish_llm::backend::CacheHint::None,
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tasks_command_and_preserves_quoted_prompt() {
        let parsed = parse_model_command(
            r#"/tasks new demo --schedule "0 * * * *" --targets test@host --prompt "CPU > 80% | head -5""#,
        )
        .unwrap();
        assert_eq!(
            parsed.command,
            AllowedModelCommand::Tasks(
                r#"tasks new demo --schedule "0 * * * *" --targets test@host --prompt "CPU > 80% | head -5""#
                    .to_string()
            )
        );
        assert!(parsed.limit.is_none());
    }

    #[test]
    fn rejects_redirect_internal_and_disallowed_commands() {
        assert!(parse_model_command("/tasks delete demo --purge").is_err());
        assert!(parse_model_command("/tasks delete demo --disabled").is_err());
        assert!(parse_model_command("/tasks session demo reset").is_err());
        assert!(parse_model_command("/tasks session demo reset=false").is_err());
        assert!(parse_model_command("/tasks session demo compact=false").is_err());
        assert!(parse_model_command("/tasks enable auto_update").is_err());
        assert!(parse_model_command("/tasks delete demo > /tmp/out").is_err());
        assert!(parse_model_command("__cmd:tasks").is_err());
        assert!(parse_model_command("/config").is_err());
        assert!(parse_model_command("/debug events").is_err());
        assert!(parse_model_command("/debug log /tmp/x").is_err());
    }

    #[test]
    fn parses_allowed_debug_commands() {
        assert_eq!(
            parse_model_command("/debug help").unwrap().command,
            AllowedModelCommand::Debug("debug_help".to_string())
        );
        assert_eq!(
            parse_model_command("/debug session").unwrap().command,
            AllowedModelCommand::Debug("session".to_string())
        );
        assert_eq!(
            parse_model_command("/debug commands").unwrap().command,
            AllowedModelCommand::Debug("commands 30".to_string())
        );
        assert_eq!(
            parse_model_command("/debug commands 5").unwrap().command,
            AllowedModelCommand::Debug("commands 5".to_string())
        );
        assert_eq!(
            parse_model_command("/debug command 12").unwrap().command,
            AllowedModelCommand::Debug("command 12".to_string())
        );
        assert!(parse_model_command("/debug command").is_err());
        assert!(parse_model_command("/debug commands abc").is_err());
        assert!(parse_model_command("/debug commands 0").is_err());
    }
}
