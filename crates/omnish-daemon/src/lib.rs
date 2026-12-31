/// Remove `<thinking>...</thinking>` or `<think>...</think>` blocks,
/// keeping only the text after the closing tag.
pub fn strip_thinking_block(text: &str) -> String {
    let trimmed = text.trim_start();
    for (open, close) in [("<thinking>", "</thinking>"), ("<think>", "</think>")] {
        if let Some(rest) = trimmed.strip_prefix(open) {
            if let Some(end) = rest.find(close) {
                return rest[end + close.len()..].trim_start().to_string();
            }
            return String::new(); // unclosed tag
        }
    }
    text.to_string()
}

pub mod agent_task;
pub mod auto_update;
pub mod update_cache;
pub mod clients_history;
pub mod command_tool;
pub mod compact;
pub mod conversation_mgr;
pub mod daily_notes;
pub mod deploy;
pub mod push;
pub mod disconnect_sweep;
pub mod file_watcher;
pub mod formatter_mgr;
pub mod host_registry;
pub mod house_keeping;
pub mod llm_pool;
pub mod hourly_summary;
pub mod plugin;
pub mod plugin_bundle;
pub mod plugin_bundle_task;
pub mod plugin_config_edit;
pub mod plugin_install;
pub mod session_mgr;
pub mod task_mgr;
pub mod task_store;
pub mod thread_summary;
pub mod tool_registry;
pub mod tools;
pub mod writer_idle;
