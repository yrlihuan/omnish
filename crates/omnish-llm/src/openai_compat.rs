use crate::backend::{ContentBlock, LlmBackend, LlmRequest, LlmResponse, StopReason, Usage};
use crate::tool::ToolCall;
use anyhow::Result;
use async_trait::async_trait;
use std::time::Duration;

/// Maximum number of retries for rate-limit (429) errors.
const MAX_RETRIES: u32 = 3;
/// Default backoff duration when no retry-after header is present.
const DEFAULT_BACKOFF: Duration = Duration::from_secs(5);
/// Maximum backoff duration to cap retry-after values.
const MAX_BACKOFF: Duration = Duration::from_secs(60);

pub struct OpenAiCompatBackend {
    pub config_name: String,
    pub model: String,
    pub api_key: String,
    pub base_url: String,
    pub client: reqwest::Client,
    pub max_content_chars: Option<usize>,
    /// From the backend config (`supports_vision`, default true).
    pub supports_vision: bool,
    /// From the backend config (`context_window`, tokens).
    pub context_window: Option<usize>,
}

/// Messages for a multi-turn request: internal fields stripped, images
/// replaced by text when the backend has no vision (issue #690), then
/// converted from the stored Anthropic format.
fn multi_turn_messages(req: &LlmRequest, supports_vision: bool) -> Vec<serde_json::Value> {
    let raw: Vec<serde_json::Value> = req
        .extra_messages
        .iter()
        .map(|m| {
            let mut content = m.content.clone();
            crate::backend::strip_internal_fields(&mut content);
            if !supports_vision {
                crate::backend::omit_images(&mut content);
            }
            content
        })
        .collect();
    convert_extra_messages(&raw)
}

/// OpenAI `image_url` part for an Anthropic base64 image block.
fn image_url_part(block: &serde_json::Value) -> Option<serde_json::Value> {
    let source = &block["source"];
    if source["type"].as_str() != Some("base64") {
        return None;
    }
    Some(serde_json::json!({
        "type": "image_url",
        "image_url": {"url": format!(
            "data:{};base64,{}",
            source["media_type"].as_str()?,
            source["data"].as_str()?
        )},
    }))
}

/// Top-level fields we know how to interpret in `choices[0].message`. Any key
/// outside this set triggers a one-shot telemetry warn so a future vendor
/// extension (the next `reasoning_content`-style field) gets surfaced rather
/// than silently dropped on the floor.
const KNOWN_MESSAGE_FIELDS: &[&str] = &[
    "role",
    "content",
    "reasoning_content",
    "tool_calls",
    "refusal",      // OpenAI safety null-or-string
    "function_call", // legacy single-call form
    "audio",        // multimodal placeholder
    "annotations",  // OpenAI citations
    "name",         // tool/function role echo
];

/// Warn once per unknown field per process. Without de-duplication a single
/// vendor would log thousands of identical warns - this turns it into a
/// signal we'll actually notice on the first response and can act on.
fn warn_unknown_message_fields(message: &serde_json::Value) {
    use std::sync::OnceLock;
    use std::sync::Mutex;
    use std::collections::HashSet;

    static SEEN: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    let obj = match message.as_object() {
        Some(o) => o,
        None => return,
    };
    let seen = SEEN.get_or_init(|| Mutex::new(HashSet::new()));
    for key in obj.keys() {
        if KNOWN_MESSAGE_FIELDS.iter().any(|k| k == key) {
            continue;
        }
        let mut guard = seen.lock().unwrap();
        if guard.insert(key.clone()) {
            // Sample value preview to help debugging without leaking long content.
            let preview: String = match obj.get(key) {
                Some(v) => {
                    let s = serde_json::to_string(v).unwrap_or_default();
                    if s.len() > 200 { format!("{}...", &s[..s.floor_char_boundary(200)]) } else { s }
                }
                None => "null".to_string(),
            };
            tracing::warn!(
                "openai_compat: unknown response field '{}' (preview: {}); \
                 review whether it should be normalized into a ContentBlock",
                key, preview
            );
        }
    }
}

/// Build the assistant content blocks from an OpenAI-compat `choices[0].message`.
///
/// Reasoning: DeepSeek (and other OpenAI-compat servers with native thinking
/// support) return reasoning in a dedicated `reasoning_content` field, distinct
/// from `content`. We must capture it as a Thinking block so the next round-trip
/// via convert_extra_messages can write it back; otherwise the server rejects
/// with "reasoning_content in the thinking mode must be passed back to the API".
///
/// Falls back to inline `<think>` tag scanning for servers (e.g. some Qwen
/// builds) that embed thinking inside `content` without a separate field.
/// Coerce `content` to a single string regardless of whether the server
/// returned a plain string, null, or a multi-part array (multimodal-style
/// `[{"type":"text","text":"..."}, ...]`). Logs once per process if a
/// non-string shape is encountered, so we know an array path actually
/// fires in the wild.
fn coerce_content_to_string(value: &serde_json::Value) -> String {
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicBool, Ordering};
    static SAW_ARRAY: OnceLock<AtomicBool> = OnceLock::new();

    if let Some(s) = value.as_str() {
        return s.to_string();
    }
    if let Some(arr) = value.as_array() {
        let logged = SAW_ARRAY.get_or_init(|| AtomicBool::new(false));
        if !logged.swap(true, Ordering::Relaxed) {
            tracing::warn!(
                "openai_compat: response `content` is an array; concatenating text parts. \
                 Sample: {}",
                serde_json::to_string(arr).unwrap_or_default().chars().take(300).collect::<String>()
            );
        }
        return arr
            .iter()
            .filter_map(|b| {
                if b["type"].as_str() == Some("text") {
                    b["text"].as_str().map(|s| s.to_string())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn parse_message_content_blocks(
    message: &serde_json::Value,
    enable_thinking: Option<bool>,
) -> Vec<ContentBlock> {
    warn_unknown_message_fields(message);
    let mut content_blocks = Vec::new();

    if enable_thinking != Some(false) {
        if let Some(rc) = message["reasoning_content"].as_str() {
            if !rc.is_empty() {
                content_blocks.push(ContentBlock::Thinking {
                    thinking: rc.to_string(),
                    signature: None,
                });
            }
        }
    }

    let raw_content = coerce_content_to_string(&message["content"]);
    if !raw_content.is_empty() {
        let already_have_thinking = content_blocks
            .iter()
            .any(|b| matches!(b, ContentBlock::Thinking { .. }));
        let (think, text) = if enable_thinking == Some(false) || already_have_thinking {
            (None, raw_content)
        } else {
            extract_thinking(&raw_content)
        };
        if let Some(thinking) = think {
            content_blocks.push(ContentBlock::Thinking { thinking, signature: None });
        }
        if !text.is_empty() {
            content_blocks.push(ContentBlock::Text(text));
        }
    }

    content_blocks
}

/// Extract thinking from content and return (thinking, cleaned_content)
fn extract_thinking(content: &str) -> (Option<String>, String) {
    let trimmed = content.trim_start();
    let tag_start = "<think>";
    let tag_end = "</think>";

    if let Some(start) = trimmed.find(tag_start) {
        if let Some(end) = trimmed[start..].find(tag_end) {
            let thinking = trimmed[start + tag_start.len()..start + end].trim().to_string();
            let before = trimmed[..start].to_string();
            let after = trimmed[start + end + tag_end.len()..].to_string();
            let cleaned = (before + &after).trim().to_string();
            let thinking = if thinking.is_empty() { None } else { Some(thinking) };
            return (thinking, cleaned);
        }
    }
    (None, content.to_string())
}

/// Convert Anthropic-format extra_messages to OpenAI-format messages.
///
/// Anthropic format stores tool interactions as:
///   - assistant: `{"role":"assistant","content":[{"type":"tool_use","id":..,"name":..,"input":..}, {"type":"text","text":..}]}`
///   - user: `{"role":"user","content":[{"type":"tool_result","tool_use_id":..,"content":..}]}`
///
/// OpenAI format uses:
///   - assistant: `{"role":"assistant","tool_calls":[{"id":..,"type":"function","function":{"name":..,"arguments":..}}]}`
///   - tool: `{"role":"tool","tool_call_id":..,"content":..}`
fn convert_extra_messages(extra: &[serde_json::Value]) -> Vec<serde_json::Value> {
    let mut out = Vec::new();
    for msg in extra {
        let role = msg["role"].as_str().unwrap_or("");
        match role {
            "assistant" => {
                if let Some(content_arr) = msg["content"].as_array() {
                    let mut text_parts = Vec::new();
                    let mut thinking_parts = Vec::new();
                    let mut tool_calls = Vec::new();
                    for block in content_arr {
                        match block["type"].as_str() {
                            Some("tool_use") => {
                                let mut tc = serde_json::json!({
                                    "id": block["id"],
                                    "type": "function",
                                    "function": {
                                        "name": block["name"],
                                        "arguments": serde_json::to_string(&block["input"]).unwrap_or_default(),
                                    }
                                });
                                // Preserve vendor-specific extra fields (e.g. Gemini thought_signature)
                                if let Some(obj) = block.as_object() {
                                    if let Some(tc_obj) = tc.as_object_mut() {
                                        for (k, v) in obj {
                                            if !matches!(k.as_str(), "type" | "id" | "name" | "input") {
                                                tc_obj.insert(k.clone(), v.clone());
                                            }
                                        }
                                    }
                                }
                                tool_calls.push(tc);
                            }
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    if !t.is_empty() {
                                        text_parts.push(t.to_string());
                                    }
                                }
                            }
                            Some("thinking") => {
                                if let Some(t) = block["thinking"].as_str() {
                                    if !t.is_empty() {
                                        thinking_parts.push(t.to_string());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    let mut m = serde_json::Map::new();
                    m.insert("role".into(), serde_json::json!("assistant"));
                    if !text_parts.is_empty() {
                        m.insert("content".into(), serde_json::json!(text_parts.join("\n")));
                    } else if !tool_calls.is_empty() {
                        // Legal: assistant content may be null when tool_calls
                        // carry the turn.
                        m.insert("content".into(), serde_json::Value::Null);
                    } else {
                        // No text AND no tool_calls (e.g. a thinking-only turn
                        // truncated by MaxTokens). `content: null`/empty is
                        // rejected by DeepSeek and bricks the thread, so emit a
                        // non-empty placeholder to keep the message sendable.
                        m.insert("content".into(), serde_json::json!("<event>empty response</event>"));
                    }
                    if !thinking_parts.is_empty() {
                        m.insert("reasoning_content".into(), serde_json::json!(thinking_parts.join("\n")));
                    }
                    if !tool_calls.is_empty() {
                        m.insert("tool_calls".into(), serde_json::json!(tool_calls));
                    }
                    out.push(serde_json::Value::Object(m));
                } else {
                    // Plain text assistant message
                    out.push(msg.clone());
                }
            }
            "user" => {
                if let Some(content_arr) = msg["content"].as_array() {
                    // Tool results become separate "tool" role messages (must
                    // precede any subsequent user text in OpenAI's ordering).
                    // Text blocks are joined into a single "user" message so
                    // OpenAI-compatible servers that don't accept a content
                    // array still see the content (and those that do aren't
                    // harmed by the single string).
                    //
                    // Images (issue #690): Chat Completions tool messages are
                    // text-only, so a tool_result's images move into a user
                    // message after the tool messages as `image_url` parts,
                    // labelled with the tool call they came from.
                    let mut text_parts: Vec<String> = Vec::new();
                    let mut image_parts: Vec<serde_json::Value> = Vec::new();
                    for block in content_arr {
                        match block["type"].as_str() {
                            Some("tool_result") => {
                                let text = match &block["content"] {
                                    serde_json::Value::Array(inner) => {
                                        let images: Vec<serde_json::Value> =
                                            inner.iter().filter_map(image_url_part).collect();
                                        if !images.is_empty() {
                                            image_parts.push(serde_json::json!({
                                                "type": "text",
                                                "text": format!(
                                                    "Image returned by tool call {}:",
                                                    block["tool_use_id"].as_str().unwrap_or("")
                                                ),
                                            }));
                                            image_parts.extend(images);
                                        }
                                        inner
                                            .iter()
                                            .filter_map(|b| b["text"].as_str())
                                            .collect::<Vec<_>>()
                                            .join("\n")
                                    }
                                    other => other.as_str().unwrap_or("").to_string(),
                                };
                                out.push(serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": block["tool_use_id"],
                                    "content": text,
                                }));
                            }
                            Some("image") => image_parts.extend(image_url_part(block)),
                            Some("text") => {
                                if let Some(t) = block["text"].as_str() {
                                    if !t.is_empty() {
                                        text_parts.push(t.to_string());
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                    if !image_parts.is_empty() {
                        image_parts.extend(
                            text_parts.iter().map(|t| serde_json::json!({"type": "text", "text": t})),
                        );
                        out.push(serde_json::json!({"role": "user", "content": image_parts}));
                    } else if !text_parts.is_empty() {
                        out.push(serde_json::json!({
                            "role": "user",
                            "content": text_parts.join("\n\n"),
                        }));
                    }
                } else {
                    // Plain text user message
                    out.push(msg.clone());
                }
            }
            _ => {
                out.push(msg.clone());
            }
        }
    }
    out
}

#[async_trait]
impl LlmBackend for OpenAiCompatBackend {
    async fn complete(&self, req: &LlmRequest) -> Result<LlmResponse> {
        let client = &self.client;

        let mut messages: Vec<serde_json::Value> = if req.extra_messages.is_empty() {
            // Single-turn fallback.
            let user_content = crate::template::build_user_content(
                &req.context,
                req.query.as_deref(),
            );
            vec![serde_json::json!({"role": "user", "content": user_content})]
        } else {
            // Multi-turn / agent loop: extract content, then convert Anthropic→OpenAI format.
            multi_turn_messages(req, self.supports_vision)
        };

        // Prepend system message if provided
        if let Some(ref system) = req.system_prompt {
            messages.insert(0, serde_json::json!({"role": "system", "content": system.text}));
        }

        // Build request body
        let mut body_map = serde_json::Map::new();
        body_map.insert("model".to_string(), serde_json::Value::String(self.model.clone()));
        body_map.insert("messages".to_string(), serde_json::Value::Array(messages));

        // Add tools if provided (OpenAI format)
        if !req.tools.is_empty() {
            let tools_json: Vec<serde_json::Value> = req.tools
                .iter()
                .map(|t| serde_json::json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                }))
                .collect();
            body_map.insert("tools".to_string(), serde_json::Value::Array(tools_json));
        }

        // Add thinking control for models like Qwen3
        if req.enable_thinking == Some(false) {
            let mut chat_template_kwargs = serde_json::Map::new();
            chat_template_kwargs.insert("enable_thinking".to_string(), serde_json::Value::Bool(false));
            body_map.insert("chat_template_kwargs".to_string(), serde_json::Value::Object(chat_template_kwargs));
        }

        let body = serde_json::Value::Object(body_map);
        let log_tag = crate::message_log::log_request(&body, req.use_case);

        /// Parse `retry-after` header value (seconds) from response headers.
        fn parse_retry_after(resp: &reqwest::Response) -> Option<Duration> {
            let val = resp.headers().get("retry-after")?.to_str().ok()?;
            let secs: f64 = val.parse().ok()?;
            Some(Duration::from_secs_f64(secs.min(MAX_BACKOFF.as_secs_f64())))
        }

        // Retry loop for connection errors and 429 (rate limit) errors
        let mut last_error = None;
        for attempt in 0..=MAX_RETRIES {
            let resp = match client
                .post(format!("{}/chat/completions", self.base_url.trim_end_matches('/')))
                .header("Authorization", format!("Bearer {}", self.api_key))
                .header("Content-Type", "application/json")
                .json(&body)
                .send()
                .await
            {
                Ok(r) => r,
                Err(e) if e.is_connect() || e.is_request() => {
                    let backoff = DEFAULT_BACKOFF * 2u32.pow(attempt);
                    let backoff = backoff.min(MAX_BACKOFF);
                    tracing::warn!(
                        "OpenAI API connection error (attempt {}/{}): {} - retrying in {:.1}s",
                        attempt + 1, MAX_RETRIES + 1, e, backoff.as_secs_f64()
                    );
                    last_error = Some(anyhow::anyhow!("OpenAI API connection error: {}", e));
                    if attempt < MAX_RETRIES {
                        tokio::time::sleep(backoff).await;
                        continue;
                    }
                    return Err(last_error.unwrap());
                }
                Err(e) => return Err(e.into()),
            };

            let status = resp.status();
            let status_code = status.as_u16();

            // Retry on 429 (rate limit)
            if status_code == 429 {
                let backoff = parse_retry_after(&resp)
                    .unwrap_or(DEFAULT_BACKOFF * 2u32.pow(attempt));
                let backoff = backoff.min(MAX_BACKOFF);

                let json: serde_json::Value = resp.json().await.unwrap_or_default();
                let error_msg = json["error"]["message"]
                    .as_str()
                    .unwrap_or("rate limited");
                tracing::warn!(
                    "OpenAI API 429 (attempt {}/{}): {} - retrying in {:.1}s",
                    attempt + 1, MAX_RETRIES + 1, error_msg, backoff.as_secs_f64()
                );
                last_error = Some(anyhow::anyhow!(
                    "OpenAI API error ({}): {}",
                    status, error_msg
                ));

                if attempt < MAX_RETRIES {
                    tokio::time::sleep(backoff).await;
                    continue;
                }
                return Err(last_error.unwrap());
            }

            let resp_text = resp.text().await?;
            let json: serde_json::Value = serde_json::from_str(&resp_text)
                .map_err(|e| {
                    let preview = if resp_text.len() > 1000 {
                        let cut = resp_text.floor_char_boundary(1000);
                        format!("{}...(truncated, total {} bytes)", &resp_text[..cut], resp_text.len())
                    } else {
                        resp_text.clone()
                    };
                    anyhow::anyhow!(
                        "OpenAI API response decode error ({}): {} - body: {}",
                        status, e, preview
                    )
                })?;
            crate::message_log::log_response(log_tag.as_deref(), &json);

            // Check for other API errors
            if !status.is_success() {
                // Try OpenAI format first, then fall back to full body
                let error_msg = json["error"]["message"]
                    .as_str()
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| {
                        let body = resp_text.chars().take(1000).collect::<String>();
                        if resp_text.len() > 1000 {
                            format!("{}...(truncated)", body)
                        } else {
                            body
                        }
                    });
                return Err(anyhow::anyhow!(
                    "OpenAI API error ({}): {}",
                    status,
                    error_msg
                ));
            }

            let message = &json["choices"][0]["message"];

            // Parse finish_reason / stop_reason
            let finish_reason = json["choices"][0]["finish_reason"].as_str().unwrap_or("stop");
            let stop_reason = match finish_reason {
                "tool_calls" => StopReason::ToolUse,
                "length" => StopReason::MaxTokens,
                _ => StopReason::EndTurn,
            };

            // Parse content blocks
            let mut content_blocks = parse_message_content_blocks(message, req.enable_thinking);

            // Tool calls
            if let Some(tool_calls) = message["tool_calls"].as_array() {
                for tc in tool_calls {
                    let id = tc["id"].as_str().unwrap_or("").to_string();
                    let name = tc["function"]["name"].as_str().unwrap_or("").to_string();
                    let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    let input: serde_json::Value = serde_json::from_str(args_str)
                        .unwrap_or(serde_json::json!({}));
                    // Capture vendor-specific extra fields (e.g. Gemini thought_signature)
                    let extra: serde_json::Map<String, serde_json::Value> = tc.as_object()
                        .map(|obj| obj.iter()
                            .filter(|(k, _)| !matches!(k.as_str(), "id" | "type" | "function" | "index"))
                            .map(|(k, v)| (k.clone(), v.clone()))
                            .collect())
                        .unwrap_or_default();
                    content_blocks.push(ContentBlock::ToolUse(ToolCall { id, name, input, extra }));
                }
            }

            if content_blocks.is_empty() && stop_reason == StopReason::EndTurn {
                return Err(anyhow::anyhow!("Invalid response format: no content blocks found"));
            }

            let usage = json["usage"].as_object().map(|u| Usage {
                input_tokens: u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                output_tokens: u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                cache_read_input_tokens: u.get("cached_tokens").and_then(|v| v.as_u64()).unwrap_or(0),
                cache_creation_input_tokens: 0,
            });

            return Ok(LlmResponse {
                content: content_blocks,
                stop_reason,
                model: self.model.clone(),
                usage,
            });
        }

        Err(last_error.unwrap_or_else(|| anyhow::anyhow!("OpenAI API: max retries exhausted")))
    }

    fn name(&self) -> &str {
        &self.config_name
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn max_content_chars(&self) -> Option<usize> {
        self.max_content_chars
    }

    fn supports_vision(&self) -> bool {
        self.supports_vision
    }

    fn context_window(&self) -> Option<usize> {
        self.context_window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_extract_thinking_with_thinking_tags() {
        let input = "\n<think>\nThe user wants to run a command.\n</think>\nYou can run it with: cargo build";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_some());
        assert_eq!(thinking.unwrap(), "The user wants to run a command.");
        assert_eq!(content, "You can run it with: cargo build");
    }

    #[test]
    fn test_extract_thinking_without_thinking_tags() {
        let input = "Just a plain response without thinking.";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_none());
        assert_eq!(content, "Just a plain response without thinking.");
    }

    #[test]
    fn test_extract_thinking_only_thinking_no_content() {
        let input = "\n<think>\nOnly thinking here.\n</think>";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_some());
        assert_eq!(thinking.unwrap(), "Only thinking here.");
        assert!(content.is_empty());
    }

    #[test]
    fn test_extract_thinking_multiple_thinking_blocks() {
        // Only the first thinking block is extracted
        let input = "<think>\nFirst thinking.\n</think>\nContent\n</think>\nSecond thinking.";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_some());
        assert_eq!(thinking.unwrap(), "First thinking.");
        assert_eq!(content, "Content\n</think>\nSecond thinking.");
    }

    #[test]
    fn test_extract_thinking_empty_input() {
        let input = "";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_none());
        assert_eq!(content, "");
    }

    #[test]
    fn test_extract_thinking_thinking_at_end() {
        let input = "Some content\n<think>\nThinking at end\n</think>";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_some());
        assert_eq!(thinking.unwrap(), "Thinking at end");
        assert_eq!(content, "Some content");
    }

    #[test]
    fn test_extract_thinking_starts_with_think_no_newline() {
        let input = "<think>\nDeepSeek thinking here.\n</think>\nThe answer is 42.";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_some());
        assert_eq!(thinking.unwrap(), "DeepSeek thinking here.");
        assert_eq!(content, "The answer is 42.");
    }

    #[test]
    fn test_extract_thinking_empty_think_block() {
        let input = "<think>\n</think>\nSome content";
        let (thinking, content) = extract_thinking(input);

        assert!(thinking.is_none());
        assert_eq!(content, "Some content");
    }

    #[test]
    fn test_convert_extra_messages_tool_use() {
        let extra = vec![
            serde_json::json!({
                "role": "user",
                "content": "what files are here?"
            }),
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Let me check"},
                    {"type": "tool_use", "id": "call_1", "name": "command_query", "input": {"action": "list_history"}}
                ]
            }),
            serde_json::json!({
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "call_1", "content": "file1.txt\nfile2.txt"}
                ]
            }),
            serde_json::json!({
                "role": "assistant",
                "content": "Here are the files: file1.txt and file2.txt"
            }),
        ];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 4);

        // Plain user message passes through
        assert_eq!(converted[0]["role"], "user");
        assert_eq!(converted[0]["content"], "what files are here?");

        // Assistant with tool_use → OpenAI format
        assert_eq!(converted[1]["role"], "assistant");
        assert_eq!(converted[1]["content"], "Let me check");
        assert!(converted[1]["tool_calls"].is_array());
        let tc = &converted[1]["tool_calls"][0];
        assert_eq!(tc["id"], "call_1");
        assert_eq!(tc["type"], "function");
        assert_eq!(tc["function"]["name"], "command_query");

        // tool_result → "tool" role message
        assert_eq!(converted[2]["role"], "tool");
        assert_eq!(converted[2]["tool_call_id"], "call_1");
        assert_eq!(converted[2]["content"], "file1.txt\nfile2.txt");

        // Plain assistant message passes through
        assert_eq!(converted[3]["role"], "assistant");
    }

    #[test]
    fn test_convert_thinking_only_assistant_not_null_content() {
        // A thinking-only assistant turn (e.g. MaxTokens truncated the response
        // during the thinking phase) must NOT serialize to `content: null`,
        // which DeepSeek rejects and which permanently bricks the thread.
        let extra = vec![
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Let me reason about this..."}
                ]
            }),
        ];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["role"], "assistant");
        // content is a non-empty string placeholder, never null.
        assert!(converted[0]["content"].is_string());
        assert!(!converted[0]["content"].as_str().unwrap().is_empty());
        assert!(!converted[0].as_object().unwrap().contains_key("tool_calls"));
        // Thinking is still echoed as reasoning_content for round-tripping.
        assert_eq!(converted[0]["reasoning_content"], "Let me reason about this...");
    }

    #[test]
    fn test_convert_thinking_plus_tool_use_keeps_null_content() {
        // When tool_calls carry the turn, `content: null` is legal and should
        // be preserved (no text was produced alongside the tool call).
        let extra = vec![
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "I should list files."},
                    {"type": "tool_use", "id": "call_1", "name": "command_query", "input": {}}
                ]
            }),
        ];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 1);
        assert!(converted[0]["content"].is_null());
        assert!(converted[0]["tool_calls"].is_array());
    }

    #[test]
    fn test_parse_message_content_captures_reasoning_content() {
        // DeepSeek-style: reasoning lives in `reasoning_content`, not in `content`.
        // Without this capture the assistant message persisted to disk would
        // omit the thinking block, and the next request would fail with
        // "reasoning_content in the thinking mode must be passed back".
        let msg = serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "reasoning_content": "Let me think about it...",
        });
        let blocks = parse_message_content_blocks(&msg, Some(true));
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            ContentBlock::Thinking { thinking, .. } => assert_eq!(thinking, "Let me think about it..."),
            other => panic!("expected Thinking first, got {:?}", other),
        }
        match &blocks[1] {
            ContentBlock::Text(t) => assert_eq!(t, "Done."),
            other => panic!("expected Text second, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_message_content_falls_back_to_inline_think_tag() {
        // Qwen-style: no reasoning_content field, thinking embedded as <think>.
        let msg = serde_json::json!({
            "role": "assistant",
            "content": "<think>Reasoning here.</think>\nAnswer.",
        });
        let blocks = parse_message_content_blocks(&msg, Some(true));
        assert_eq!(blocks.len(), 2);
        match &blocks[0] {
            ContentBlock::Thinking { thinking, .. } => assert_eq!(thinking, "Reasoning here."),
            other => panic!("expected Thinking first, got {:?}", other),
        }
    }

    #[test]
    fn test_parse_message_content_skips_thinking_when_disabled() {
        // enable_thinking=Some(false) means do not synthesize Thinking blocks
        // even if the server returned reasoning_content.
        let msg = serde_json::json!({
            "role": "assistant",
            "content": "Done.",
            "reasoning_content": "ignored",
        });
        let blocks = parse_message_content_blocks(&msg, Some(false));
        assert_eq!(blocks.len(), 1);
        assert!(matches!(&blocks[0], ContentBlock::Text(_)));
    }

    #[test]
    fn test_parse_message_content_array_form() {
        // Some OpenAI-compat servers return content as a multimodal-style
        // array even for assistant text. Coerce to a single text block
        // instead of silently dropping it.
        let msg = serde_json::json!({
            "role": "assistant",
            "content": [
                {"type": "text", "text": "第 2 次完成。"},
                {"type": "text", "text": "继续第 3 次："},
            ],
            "tool_calls": [{"id":"x","type":"function","function":{"name":"bash","arguments":"{}"}}],
        });
        let blocks = parse_message_content_blocks(&msg, Some(true));
        let text = blocks.iter().find_map(|b| match b {
            ContentBlock::Text(t) => Some(t.as_str()),
            _ => None,
        });
        assert!(text.is_some(), "array-form content should be coerced into a Text block");
        assert!(text.unwrap().contains("第 2 次完成"));
        assert!(text.unwrap().contains("继续第 3 次"));
    }

    #[test]
    fn test_parse_message_content_prefers_reasoning_content_over_inline_tag() {
        // Some servers emit BOTH a reasoning_content field and an inline
        // <think> tag; treat reasoning_content as authoritative and leave
        // the content text untouched.
        let msg = serde_json::json!({
            "role": "assistant",
            "content": "<think>inline</think>\nFinal.",
            "reasoning_content": "structured",
        });
        let blocks = parse_message_content_blocks(&msg, Some(true));
        let thinkings: Vec<&str> = blocks.iter().filter_map(|b| match b {
            ContentBlock::Thinking { thinking, .. } => Some(thinking.as_str()),
            _ => None,
        }).collect();
        assert_eq!(thinkings, vec!["structured"]);
        // The inline <think> tag is preserved in the text since we already
        // captured the structured one.
        let text = blocks.iter().find_map(|b| match b {
            ContentBlock::Text(t) => Some(t.as_str()),
            _ => None,
        }).unwrap();
        assert!(text.contains("<think>inline</think>"));
    }

    #[test]
    fn test_convert_extra_messages_thinking_blocks() {
        let extra = vec![
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Let me analyze this..."},
                    {"type": "text", "text": "I'll check the files"},
                    {"type": "tool_use", "id": "call_1", "name": "glob", "input": {"pattern": "*.rs"}}
                ]
            }),
        ];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["role"], "assistant");
        assert_eq!(converted[0]["content"], "I'll check the files");
        assert_eq!(converted[0]["reasoning_content"], "Let me analyze this...");
        assert!(converted[0]["tool_calls"].is_array());
        assert_eq!(converted[0]["tool_calls"][0]["id"], "call_1");
    }

    #[test]
    fn test_convert_extra_messages_no_text_in_tool_use() {
        let extra = vec![
            serde_json::json!({
                "role": "assistant",
                "content": [
                    {"type": "tool_use", "id": "call_2", "name": "read_file", "input": {"path": "/tmp/test"}}
                ]
            }),
        ];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 1);
        // content should be null when no text
        assert!(converted[0]["content"].is_null());
        assert_eq!(converted[0]["tool_calls"][0]["id"], "call_2");
    }

    #[test]
    fn test_convert_extra_messages_user_text_blocks_joined() {
        // Completion requests pack context sections into a single user
        // message with multiple {type:"text"} blocks. The OpenAI converter
        // must flatten them into one user string, otherwise the body is
        // sent with zero user messages (-> empty "[]" replies or 400).
        let extra = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "text", "text": "<stable prefix>"},
                {"type": "text", "text": "<remainder>"},
                {"type": "text", "text": "Current input: `git`"},
            ]
        })];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 1);
        assert_eq!(converted[0]["role"], "user");
        let content = converted[0]["content"].as_str().expect("content should be a string");
        assert!(content.contains("<stable prefix>"));
        assert!(content.contains("<remainder>"));
        assert!(content.contains("Current input: `git`"));
    }

    #[test]
    fn test_convert_extra_messages_user_mixed_tool_result_and_text() {
        // A user turn with both a tool_result and follow-up text should
        // emit the tool message first, then a separate user text message.
        let extra = vec![serde_json::json!({
            "role": "user",
            "content": [
                {"type": "tool_result", "tool_use_id": "call_1", "content": "ok"},
                {"type": "text", "text": "thanks, now summarize"}
            ]
        })];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0]["role"], "tool");
        assert_eq!(converted[0]["tool_call_id"], "call_1");
        assert_eq!(converted[1]["role"], "user");
        assert_eq!(converted[1]["content"], "thanks, now summarize");
    }

    #[test]
    fn test_convert_image_tool_result() {
        let extra = vec![serde_json::json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "Image: a"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}]}
        ]})];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 2);
        assert_eq!(converted[0], serde_json::json!({"role": "tool", "tool_call_id": "t1", "content": "Image: a"}));
        assert_eq!(converted[1], serde_json::json!({"role": "user", "content": [
            {"type": "text", "text": "Image returned by tool call t1:"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
        ]}));
    }

    #[test]
    fn test_convert_image_tool_result_with_merged_user_text() {
        let extra = vec![serde_json::json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "Image: a"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}]},
            {"type": "text", "text": "next question"}
        ]})];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted.len(), 2);
        let parts = converted[1]["content"].as_array().unwrap();
        assert_eq!(parts[1]["type"], "image_url");
        assert_eq!(parts[2], serde_json::json!({"type": "text", "text": "next question"}));
    }

    #[test]
    fn test_convert_array_tool_result_text_is_kept() {
        // Array-form text content (e.g. truncated results) used to become "".
        let extra = vec![serde_json::json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "line 1"}, {"type": "text", "text": "line 2"}]}
        ]})];
        let converted = convert_extra_messages(&extra);
        assert_eq!(converted, vec![serde_json::json!({"role": "tool", "tool_call_id": "t1", "content": "line 1\nline 2"})]);
    }

    #[test]
    fn test_multi_turn_messages_omits_images_without_vision() {
        let mut req = crate::backend::LlmRequest {
            context: String::new(), query: None, trigger: crate::backend::TriggerType::Manual,
            session_ids: vec![], use_case: crate::backend::UseCase::Chat, max_content_chars: None,
            system_prompt: None, enable_thinking: None, tools: vec![], extra_messages: vec![],
        };
        req.extra_messages = vec![crate::backend::TaggedMessage::new(serde_json::json!({"role": "user", "content": [
            {"type": "tool_result", "tool_use_id": "t1", "content": [{"type": "text", "text": "Image: a"}, {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}}]}
        ]}), crate::backend::CacheHint::None)];
        let with = multi_turn_messages(&req, true);
        assert_eq!(with.len(), 2, "tool + image user message");
        let without = multi_turn_messages(&req, false);
        assert_eq!(without.len(), 1, "no image user message");
        assert_eq!(without[0]["content"], format!("Image: a\n{}", crate::backend::IMAGE_OMITTED_TEXT));
    }
}
