use std::time::Instant;
use std::collections::HashMap;
use omnish_protocol::message::{
    CompletionRequest, CompletionResponse, CompletionSummary, Message,
};

const DEBOUNCE_MS: u64 = 500;
/// Timeout for in-flight completion requests (5 seconds)
const IN_FLIGHT_TIMEOUT_MS: u64 = 5000;
/// Maximum number of concurrent requests allowed
const MAX_CONCURRENT_REQUESTS: usize = 5;

/// State of an active completion request
#[derive(Debug, Clone)]
#[allow(dead_code)]
struct RequestState {
    input: String,
    sent_at: Instant,
    sequence_id: u64,
    /// Best suggestion from the response (if received)
    best_suggestion: Option<String>,
    /// When the response was received
    response_at: Option<Instant>,
}

pub struct ShellCompleter {
    /// Last time input changed.
    last_change: Option<Instant>,
    /// Sequence ID of the last input change.
    pending_seq: u64,
    /// Sequence ID of the last sent request (None = never sent).
    sent_seq: Option<u64>,
    /// Current ghost text suggestion (if any).
    current_ghost: Option<String>,
    /// Active completion requests (sequence_id -> request state)
    active_requests: HashMap<u64, RequestState>,
    /// The input that produced the current ghost.
    ghost_input: String,
    /// When the current ghost text was set.
    ghost_set_at: Option<Instant>,
    /// The input that was sent with the last request.
    sent_input: String,
    /// Last completion info for tracking (sequence_id, prompt, completion, response_time)
    last_completion: Option<CompletionInfo>,
    /// Input that was explicitly dismissed by the user (ESC key).
    /// Prevents re-requesting completion for the same input.
    dismissed_input: Option<String>,
}

/// Info about the last completion response
#[derive(Debug, Clone)]
struct CompletionInfo {
    sequence_id: u64,
    prompt: String,
    completion: String,
    response_time: Instant,
    latency_ms: u64,
}

/// Heuristic: detect when an LLM response looks like a captured shell prompt
/// followed by a command (e.g. `titan:~/docker $ python foo.py`). Returns
/// true if a " $ " or " # " terminator is preceded by content containing `:`,
/// `~`, or `@` - the typical markers of `host:path`, `~/...`, or `user@host`
/// prompt prefixes. Issue #439.
fn looks_like_shell_prompt_dump(s: &str) -> bool {
    for marker in [" $ ", " # "] {
        if let Some(pos) = s.find(marker) {
            let before = &s[..pos];
            if before.contains(':') || before.contains('~') || before.contains('@') {
                return true;
            }
        }
    }
    false
}

impl ShellCompleter {
    pub fn new() -> Self {
        Self {
            last_change: None,
            pending_seq: 0,
            sent_seq: None,
            current_ghost: None,
            active_requests: HashMap::new(),
            ghost_input: String::new(),
            ghost_set_at: None,
            sent_input: String::new(),
            last_completion: None,
            dismissed_input: None,
        }
    }

    /// Reset the debounce timer without processing input changes.
    /// Call this whenever user input activity is detected, even if
    /// `on_input_changed` won't be called (e.g., during pending_rl_report).
    pub fn note_activity(&mut self) {
        self.last_change = Some(Instant::now());
    }

    /// Notify that input changed. Resets debounce timer and clears stale ghost.
    /// Returns `true` if ghost text was cleared (caller should erase it from screen).
    pub fn on_input_changed(&mut self, input: &str, sequence_id: u64) -> bool {
        self.pending_seq = sequence_id;
        self.last_change = Some(Instant::now());

        // Clear dismissed state when input changes
        if self.dismissed_input.as_deref() != Some(input) {
            self.dismissed_input = None;
        }

        // If current ghost is still a prefix match, keep showing it
        if let Some(ref ghost) = self.current_ghost {
            if let Some(extra) = input.strip_prefix(&self.ghost_input) {
                // Verify the extra characters actually match the ghost text
                if let Some(remaining) = ghost.strip_prefix(extra) {
                    if !remaining.is_empty() {
                        // Trim consumed portion so accept() returns only the remaining suffix
                        self.current_ghost = Some(remaining.to_string());
                        self.ghost_input = input.to_string();
                        return false;
                    }
                }
            }
        }
        // Otherwise clear ghost
        let had_ghost = self.current_ghost.is_some();
        self.current_ghost = None;
        had_ghost
    }

    /// Check if debounce timer has expired and we should send a request.
    ///
    /// Logic:
    /// 1. Concurrent limit - don't exceed MAX_CONCURRENT_REQUESTS.
    /// 2. Debounce - wait DEBOUNCE_MS after last input change.
    /// 3. Dedup - if an active request already has the same input, only retry
    ///    after timeout (2× for empty input to reduce spam).
    /// 4. Require new input - sequence_id must have advanced since last send.
    pub fn should_request(&self, current_sequence_id: u64, current_input: &str) -> bool {
        // Don't re-request for explicitly dismissed input
        if self.dismissed_input.as_deref() == Some(current_input) {
            return false;
        }

        if self.active_requests.len() >= MAX_CONCURRENT_REQUESTS {
            return false;
        }

        let debounce_expired = match self.last_change {
            Some(t) => t.elapsed().as_millis() >= DEBOUNCE_MS as u128,
            None => false,
        };
        if !debounce_expired {
            return false;
        }

        // If an active request already covers this input, only allow retry after timeout.
        let timeout = if current_input.is_empty() {
            IN_FLIGHT_TIMEOUT_MS * 2
        } else {
            IN_FLIGHT_TIMEOUT_MS
        };
        for req in self.active_requests.values() {
            if req.input == current_input {
                return req.sent_at.elapsed().as_millis() >= timeout as u128;
            }
        }

        // Only send if there's been new input (first request or sequence advanced).
        match self.sent_seq {
            None => true,
            Some(seq) => current_sequence_id > seq,
        }
    }

    /// Mark that a request was sent.
    pub fn mark_sent(&mut self, sequence_id: u64, input: &str) {
        // Track this request
        self.active_requests.insert(sequence_id, RequestState {
            input: input.to_string(),
            sent_at: Instant::now(),
            sequence_id,
            best_suggestion: None,
            response_at: None,
        });

        self.sent_seq = Some(sequence_id);
        self.sent_input = input.to_string();
    }

    /// Check if a response is relevant given the current input state.
    /// A response is relevant if the current input is compatible with the input
    /// that generated the response (either user kept typing or backspaced).
    fn is_response_relevant(&self, response: &CompletionResponse, current_input: &str) -> bool {
        // Get the input that generated this response
        if let Some(request_state) = self.active_requests.get(&response.sequence_id) {
            let original_input = &request_state.input;

            // Response is relevant if:
            // 1. Current input starts with original input (user kept typing)
            // 2. Current input is a prefix of original input (user backspaced)
            current_input.starts_with(original_input) ||
            original_input.starts_with(current_input)
        } else {
            // Request timed out or was cleaned up - response is not relevant
            false
        }
    }

    /// Get the input that was sent with a specific request.
    fn get_request_input(&self, sequence_id: &u64) -> Option<String> {
        self.active_requests.get(sequence_id).map(|state| state.input.clone())
    }

    /// Process a completion response.
    /// Returns the ghost text to display, if any.
    /// Now supports concurrent requests with intelligent filtering.
    pub fn on_response(&mut self, response: &CompletionResponse, current_input: &str) -> Option<&str> {
        // Reject responses for dismissed input (user explicitly pressed ESC)
        if self.dismissed_input.as_deref() == Some(current_input) {
            self.active_requests.remove(&response.sequence_id);
            crate::event_log::push(format!("on_response seq={}: rejected (dismissed)", response.sequence_id));
            return None;
        }

        // Get the request input before removing the request
        let request_input = self.get_request_input(&response.sequence_id).unwrap_or_else(|| self.sent_input.clone());

        // Check if this response is relevant to current input state
        if !self.is_response_relevant(response, current_input) {
            // Remove the request even if it's not relevant (to clean up)
            self.active_requests.remove(&response.sequence_id);
            crate::event_log::push(format!("on_response seq={}: rejected (not relevant)", response.sequence_id));
            return None;
        }

        // Discard stale response (older than current pending sequence)
        if response.sequence_id < self.pending_seq {
            // Remove the request even if it's stale (to clean up)
            self.active_requests.remove(&response.sequence_id);
            crate::event_log::push(format!("on_response seq={}: rejected (stale: {} < {})", response.sequence_id, response.sequence_id, self.pending_seq));
            return None;
        }

        // Get request state before removing it (for timing check)
        let request_state = self.active_requests.get(&response.sequence_id).cloned();

        // Extract sent_at for latency calculation before removing the request
        let sent_at = request_state.as_ref().map(|rs| rs.sent_at);

        // Remove this completed request from active tracking (only after validation)
        self.active_requests.remove(&response.sequence_id);

        // Issue #21: Don't show ghost text if user has typed after the request was sent
        if let (Some(last_change), Some(rs)) = (self.last_change, request_state) {
            if last_change > rs.sent_at {
                // User typed after request was sent - discard completion
                self.current_ghost = None;
                crate::event_log::push(format!("on_response seq={}: rejected (typed after send)", response.sequence_id));
                return None;
            }
        }

        // Take best suggestion
        // Issue #95/99: if suggestion suffix length < 10 and first is prefix of second, prefer second
        let suggestions = &response.suggestions;
        let mut sorted: Vec<_> = suggestions.iter().collect();
        sorted.sort_by(|a, b| b.confidence.partial_cmp(&a.confidence).unwrap_or(std::cmp::Ordering::Equal));

        let best = if sorted.len() >= 2 {
            let first = sorted[0];
            let second = sorted[1];
            // Calculate suffix length (what LLM adds beyond user's input)
            let suffix_len = first.text.len().saturating_sub(request_input.len());
            if suffix_len < 10 && second.text.starts_with(&first.text) {
                Some(second)
            } else {
                Some(first)
            }
        } else {
            sorted.first().copied()
        };

        if let Some(best) = best {
            if !best.text.is_empty() {
                // Issue #439: defensive filters against common LLM misbehaviour
                // that still technically passes the prefix check below.
                if looks_like_shell_prompt_dump(&best.text) {
                    self.current_ghost = None;
                    crate::event_log::push(format!(
                        "on_response seq={}: rejected (shell prompt dump)",
                        response.sequence_id
                    ));
                    return None;
                }
                if request_input.len() >= 10
                    && best.text.matches(request_input.as_str()).count() > 1
                {
                    self.current_ghost = None;
                    crate::event_log::push(format!(
                        "on_response seq={}: rejected (request_input repeated)",
                        response.sequence_id
                    ));
                    return None;
                }

                // The completion prompt instructs the LLM to return FULL commands
                // (see omnish-llm::template::COMPLETION_INSTRUCTIONS). Only two
                // shapes are acceptable: empty request_input (LLM writes the
                // whole command) or a suggestion that starts with request_input
                // (normal prefix completion). Everything else - suggestion that
                // is a subset of the input, whitespace-only output, typo
                // corrections, or a synthesized suffix-append - is garbage and
                // must not be shown. Issue #439.
                let full_suggestion = if request_input.is_empty() || best.text.starts_with(&request_input) {
                    best.text.clone()
                } else {
                    self.current_ghost = None;
                    crate::event_log::push(format!(
                        "on_response seq={}: rejected (no prefix match)",
                        response.sequence_id
                    ));
                    return None;
                };

                // Check if current input is a prefix of the full suggestion
                if let Some(suffix) = full_suggestion.strip_prefix(current_input) {
                    if suffix.is_empty() {
                        self.current_ghost = None;
                        return None;
                    }
                    // Store completion info for tracking (before updating ghost)
                    // Calculate latency from request sent to response received
                    let response_time = Instant::now();
                    let latency_ms = sent_at
                        .map(|st| response_time.duration_since(st).as_millis() as u64)
                        .unwrap_or(0);

                    self.last_completion = Some(CompletionInfo {
                        sequence_id: response.sequence_id,
                        prompt: request_input.clone(),
                        completion: suffix.to_string(),
                        response_time,
                        latency_ms,
                    });

                    self.current_ghost = Some(suffix.to_string());
                    self.ghost_input = current_input.to_string();
                    self.ghost_set_at = Some(response_time);
                    crate::event_log::push(format!("on_response seq={}: ghost set suffix={:?}", response.sequence_id, suffix));
                    return self.current_ghost.as_deref();
                } else {
                    // Current input is not a prefix of full suggestion
                    // Discard completion according to issue #6
                    self.current_ghost = None;
                    crate::event_log::push(format!("on_response seq={}: rejected (input not prefix of suggestion)", response.sequence_id));
                    return None;
                }
            }
        }

        self.current_ghost = None;
        None
    }

    /// Accept the current ghost text. Returns text to inject into PTY.
    pub fn accept(&mut self) -> Option<String> {
        let ghost = self.current_ghost.take()?;
        self.ghost_input.clear();
        self.ghost_set_at = None;
        Some(ghost)
    }

    /// Dismiss ghost text explicitly (user pressed ESC).
    /// Clears ghost and suppresses re-requesting for the same input.
    /// Returns `true` if ghost text was dismissed (caller should erase it from screen).
    pub fn dismiss(&mut self) -> bool {
        let had_ghost = self.current_ghost.is_some();
        if had_ghost {
            self.dismissed_input = Some(self.ghost_input.clone());
            self.current_ghost = None;
            self.ghost_input.clear();
            self.ghost_set_at = None;
        }
        had_ghost
    }

    /// Clear ghost text and clean up any active requests.
    /// Called when prompt appears or user cancels completion.
    pub fn clear(&mut self) {
        self.current_ghost = None;
        self.ghost_input.clear();
        self.ghost_set_at = None;
        self.dismissed_input = None;
        // Clear active requests when ghost is cleared
        self.active_requests.clear();
        // Set last_change to a time in the past so debounce is expired
        // This allows completion requests to fire immediately after prompt appears
        self.last_change = Some(Instant::now() - std::time::Duration::from_millis(DEBOUNCE_MS + 1));
    }

    /// Build a CompletionSummary for the current completion (if any).
    /// This is used when user accepts or ignores the completion.
    /// Returns the summary and clears the completion info.
    pub fn take_completion_summary(
        &mut self,
        session_id: &str,
        accepted: bool,
        cwd: Option<String>,
    ) -> Option<CompletionSummary> {
        let completion = self.last_completion.take()?;

        let dwell_time_ms = if accepted {
            // Calculate dwell time from response to accept
            Some(completion.response_time.elapsed().as_millis() as u64)
        } else {
            // For ignored completions, we still track dwell time
            Some(completion.response_time.elapsed().as_millis() as u64)
        };

        Some(CompletionSummary {
            session_id: session_id.to_string(),
            sequence_id: completion.sequence_id,
            prompt: completion.prompt,
            completion: completion.completion,
            accepted,
            latency_ms: completion.latency_ms,
            dwell_time_ms,
            cwd,
            extra: HashMap::new(),
        })
    }

    /// Check if the current ghost text has expired.
    pub fn is_ghost_expired(&self, timeout_ms: u64) -> bool {
        match (self.current_ghost.as_ref(), self.ghost_set_at) {
            (Some(_), Some(t)) => t.elapsed().as_millis() >= timeout_ms as u128,
            _ => false,
        }
    }

    /// Current ghost text suffix to display.
    pub fn ghost(&self) -> Option<&str> {
        self.current_ghost.as_deref()
    }

    /// Get the input that produced the current ghost text.
    #[allow(dead_code)]
    pub fn ghost_input(&self) -> &str {
        &self.ghost_input
    }

    /// Get debug state for troubleshooting concurrent requests
    pub fn get_debug_state(&self) -> (usize, Option<u64>, u64, Vec<u64>) {
        let active_request_ids: Vec<u64> = self.active_requests.keys().copied().collect();
        (self.active_requests.len(), self.sent_seq, self.pending_seq, active_request_ids)
    }

    /// Clean up timed-out requests and return count of cleaned requests
    pub fn cleanup_timed_out_requests(&mut self) -> usize {
        let now = Instant::now();
        let timed_out: Vec<u64> = self.active_requests
            .iter()
            .filter(|(_, req)| now.duration_since(req.sent_at).as_millis() >= IN_FLIGHT_TIMEOUT_MS as u128)
            .map(|(seq, _)| *seq)
            .collect();

        let count = timed_out.len();
        for seq in timed_out {
            self.active_requests.remove(&seq);
        }
        count
    }

    /// Build a CompletionRequest message.
    pub fn build_request(
        session_id: &str,
        input: &str,
        sequence_id: u64,
        cwd: Option<String>,
    ) -> Message {
        Message::CompletionRequest(CompletionRequest {
            session_id: session_id.to_string(),
            input: input.to_string(),
            cursor_pos: input.len(),
            sequence_id,
            cwd,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use omnish_protocol::message::CompletionSuggestion;

    #[test]
    fn test_debounce_not_ready_immediately() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git", 1);
        assert!(!c.should_request(1, "git"));
    }

    #[test]
    fn test_debounce_ready_short_input() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("g", 1);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(c.should_request(1, "g"));
    }

    #[test]
    fn test_debounce_ready_empty_input() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("", 1);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(c.should_request(1, ""));
    }

    #[test]
    fn test_debounce_ready_after_timeout() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(c.should_request(5, "git sta"));
    }

    #[test]
    fn test_no_duplicate_request() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        c.mark_sent(5, "git sta");
        assert!(!c.should_request(5, "git sta"));
    }

    #[test]
    fn test_stale_response_discarded() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");
        c.on_input_changed("git status", 10);

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "tus".to_string(),
                confidence: 0.9,
            }],
        };
        assert!(c.on_response(&resp, "git status").is_none());
    }

    #[test]
    fn test_valid_response_sets_ghost() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "git sta");
        assert_eq!(ghost, Some("tus"));
        assert_eq!(c.ghost(), Some("tus"));
    }

    #[test]
    fn test_accept_returns_and_clears() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");

        assert_eq!(c.accept(), Some("tus".to_string()));
        assert!(c.ghost().is_none());
        assert!(c.accept().is_none());
    }

    #[test]
    fn test_clear_removes_ghost() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");
        c.clear();
        assert!(c.ghost().is_none());
    }

    #[test]
    fn test_best_suggestion_selected() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git", 3);
        c.mark_sent(3, "git");

        let resp = CompletionResponse {
            sequence_id: 3,
            suggestions: vec![
                CompletionSuggestion { text: "git status".to_string(), confidence: 0.7 },
                CompletionSuggestion { text: "git stash".to_string(), confidence: 0.9 },
                CompletionSuggestion { text: "git stage".to_string(), confidence: 0.5 },
            ],
        };
        let ghost = c.on_response(&resp, "git");
        assert_eq!(ghost, Some(" stash"));
    }

    /// Issue #95: if first suggestion is prefix of second and length < 10, prefer second
    #[test]
    fn test_issue95_prefer_second_when_first_is_short_prefix() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cd ", 1);
        c.mark_sent(1, "cd ");

        // First suggestion: "cd work" (length 7 < 10), second: "cd workspace"
        // First is prefix of second, should prefer second
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![
                CompletionSuggestion { text: "cd work".to_string(), confidence: 0.9 },
                CompletionSuggestion { text: "cd workspace".to_string(), confidence: 0.8 },
            ],
        };
        let ghost = c.on_response(&resp, "cd ");
        // Should prefer "cd workspace" because "cd work" suffix " work" is short
        // enough (< 10) that the longer candidate wins.
        assert_eq!(ghost, Some("workspace"));
    }

    /// Issue #95: first suggestion length >= 10 (relative to request), don't apply heuristic
    #[test]
    fn test_issue95_no_preference_when_first_long() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cd ", 1);
        c.mark_sent(1, "cd ");

        // First suggestion's suffix beyond "cd " is " verylongtext" (13 >= 10)
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![
                CompletionSuggestion { text: "cd verylongtext".to_string(), confidence: 0.9 },
                CompletionSuggestion { text: "cd workspace".to_string(), confidence: 0.8 },
            ],
        };
        let ghost = c.on_response(&resp, "cd ");
        // Should prefer first (higher confidence), not apply heuristic
        assert_eq!(ghost, Some("verylongtext"));
    }

    #[test]
    fn test_ghost_survives_prefix_typing() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git", 3);
        c.mark_sent(3, "git");

        let resp = CompletionResponse {
            sequence_id: 3,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git");
        assert_eq!(c.ghost(), Some(" status"));

        // User types "git " - ghost trimmed to "status" (consumed " ")
        assert!(!c.on_input_changed("git ", 4));
        assert_eq!(c.ghost(), Some("status"));

        // User types "git s" - ghost trimmed to "tatus"
        assert!(!c.on_input_changed("git s", 5));
        assert_eq!(c.ghost(), Some("tatus"));
    }

    #[test]
    fn test_cjk_ghost_survives_matching_chinese_typing() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("vim ", 1);
        c.mark_sent(1, "vim ");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "vim 中文测试".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "vim ");
        assert_eq!(c.ghost(), Some("中文测试"));

        // Typing the next multi-byte character consumes it from the ghost.
        assert!(!c.on_input_changed("vim 中", 2));
        assert_eq!(c.ghost(), Some("文测试"));
    }

    /// Issue #702: pressing '.' after a CJK completion panicked because the
    /// typed byte length sliced the ghost text at a non-char boundary.
    #[test]
    fn test_cjk_ghost_typing_ascii_dot_does_not_panic() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("vim 中文", 1);
        c.mark_sent(1, "vim 中文");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "vim 中文测试".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "vim 中文");
        assert_eq!(c.ghost(), Some("测试"));

        // Diverging byte length must clear the ghost instead of slicing mid-char.
        assert!(c.on_input_changed("vim 中文.", 2));
        assert!(c.ghost().is_none());
    }

    #[test]
    fn test_on_input_changed_returns_true_when_ghost_cleared() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cargo", 1);
        c.mark_sent(1, "cargo");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "cargo run".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "cargo");
        assert_eq!(c.ghost(), Some(" run"));

        // Typing something that diverges from the ghost should clear it
        assert!(c.on_input_changed("cargo test", 2));
        assert!(c.ghost().is_none());
    }

    #[test]
    fn test_on_input_changed_returns_false_when_no_ghost() {
        let mut c = ShellCompleter::new();
        // No ghost set - clearing nothing should return false
        assert!(!c.on_input_changed("ls", 1));
    }

    /// Regression: LLM returns full command "cargo run" but user already typed
    /// "cargo" - ghost should be " run", not "cargo run".
    #[test]
    fn test_response_strips_input_prefix() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cargo", 1);
        c.mark_sent(1, "cargo");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "cargo run".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "cargo");
        assert_eq!(ghost, Some(" run"));
        assert_eq!(c.ghost(), Some(" run"));
    }

    /// When LLM returns exactly what user typed, ghost should be None.
    #[test]
    fn test_response_exact_match_no_ghost() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("ls", 1);
        c.mark_sent(1, "ls");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "ls".to_string(),
                confidence: 0.9,
            }],
        };
        assert!(c.on_response(&resp, "ls").is_none());
        assert!(c.ghost().is_none());
    }

    /// Regression: after typing matching prefix, Tab should inject only the
    /// remaining suffix, not the full original ghost.
    #[test]
    fn test_accept_after_typing_returns_suffix_only() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("", 1);
        c.mark_sent(1, "");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "cargo run".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "");
        assert_eq!(c.ghost(), Some("cargo run"));

        // User types "cargo" - ghost trimmed to " run"
        for (i, _ch) in "cargo".char_indices() {
            let typed: String = "cargo"[..=i].to_string();
            assert!(!c.on_input_changed(&typed, 2 + i as u64));
        }
        assert_eq!(c.ghost(), Some(" run"));

        // Tab accept should return only " run"
        assert_eq!(c.accept(), Some(" run".to_string()));
    }

    #[test]
    fn test_ghost_expired_after_timeout() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");

        // Not expired immediately
        assert!(!c.is_ghost_expired(10_000));

        // Simulate expiry by backdating ghost_set_at
        c.ghost_set_at = Some(Instant::now() - std::time::Duration::from_secs(11));
        assert!(c.is_ghost_expired(10_000));

        // Clear resets expiry
        c.clear();
        assert!(!c.is_ghost_expired(10_000));
    }

    #[test]
    fn test_ghost_not_expired_without_ghost() {
        let c = ShellCompleter::new();
        assert!(!c.is_ghost_expired(10_000));
    }

    /// Regression: ghost " run" must be cleared when user types "cargo t"
    /// (diverges at the first extra character after the original input).
    #[test]
    fn test_ghost_cleared_on_divergent_extra_chars() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cargo", 1);
        c.mark_sent(1, "cargo");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "cargo run".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "cargo");
        assert_eq!(c.ghost(), Some(" run"));

        // User types "cargo " - matches ghost[0..1] = " ", trimmed to "run"
        assert!(!c.on_input_changed("cargo ", 2));
        assert_eq!(c.ghost(), Some("run"));

        // User types "cargo t" - "t" != ghost[0..1] = "r", must clear
        assert!(c.on_input_changed("cargo t", 3));
        assert!(c.ghost().is_none());
    }

    /// Test scenario: completion request sent with prefix "git st", user continues
    /// typing "at", when completion returns "git status", ghost text should be "us".
    #[test]
    fn test_ghost_calculation_when_input_changes_during_request() {
        let mut c = ShellCompleter::new();

        // Simulate request sent with input "git st", sequence_id 1
        c.on_input_changed("git st", 1);
        c.mark_sent(1, "git st");

        // User continues typing "at" - input is now "git stat"
        // In real scenario, on_input_changed would be called with new sequence_id,
        // but for this test we want to simulate that the response arrives with
        // sequence_id 1 but current input has changed, and the response hasn't
        // been marked stale (e.g., due to race condition).
        // We keep pending_seq = 1 so sequence_id check passes.
        // pending_seq is already 1 from on_input_changed above.

        // LLM returns full command "git status" (based on original input "git st")
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };

        // Current input is "git stat", which is a prefix of "git status"
        let ghost = c.on_response(&resp, "git stat");
        // Should extract suffix "us" ("git status".len() - "git stat".len() = 2)
        assert_eq!(ghost, Some("us"));
        assert_eq!(c.ghost(), Some("us"));
    }

    /// Issue #439: suffix-only LLM responses are no longer accepted. The LLM is
    /// instructed to return FULL commands; anything that does not start with
    /// request_input is treated as garbage (repeated prompt, error echo, etc.).
    #[test]
    fn test_suffix_only_response_rejected() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git st", 1);
        c.mark_sent(1, "git st");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "atus".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "git stat");
        assert_eq!(ghost, None, "Suffix-only response must be rejected");
        assert_eq!(c.ghost(), None);
    }

    /// Issue #439: LLM echoes back a shell prompt line it saw in context.
    /// Even if current_input is empty (so the prefix check trivially passes),
    /// a suggestion shaped like `host:path $ cmd` must be rejected.
    #[test]
    fn test_shell_prompt_dump_rejected_empty_input() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("", 1);
        c.mark_sent(1, "");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "titan:~/docker/qwen_coder $ python simple_test.py 9051 qwen36-35b".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "");
        assert_eq!(ghost, None, "Shell-prompt-shaped suggestion must be rejected");
        assert_eq!(c.ghost(), None);
    }

    /// Issue #439: LLM hallucinates a duplicated command. When request_input
    /// appears more than once as a substring in the suggestion, the
    /// subsequent "ghost" would render a nonsensical repeat, so reject.
    #[test]
    fn test_request_input_repeated_in_suggestion_rejected() {
        let mut c = ShellCompleter::new();
        let long_input = "log stream --style compact --predicate 'subsystem == \"x\"";
        c.on_input_changed(long_input, 1);
        c.mark_sent(1, long_input);

        let mut repeated = String::new();
        for _ in 0..3 {
            repeated.push_str(long_input);
            repeated.push(' ');
        }

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: repeated,
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, long_input);
        assert_eq!(ghost, None, "Repeated-input suggestion must be rejected");
        assert_eq!(c.ghost(), None);
    }

    /// The shell-prompt guard must not fire on ordinary commands that contain
    /// `$` or `#` without the surrounding " $ " / " # " terminator context, or
    /// where the preamble lacks a prompt-like marker.
    #[test]
    fn test_shell_prompt_guard_no_false_positives() {
        // No " $ " terminator at all.
        assert!(!looks_like_shell_prompt_dump("echo $HOME"));
        assert!(!looks_like_shell_prompt_dump("git log --format='%h %s'"));
        // Has " # " but no prompt-like preamble (no :, ~, @).
        assert!(!looks_like_shell_prompt_dump("sudo vim /etc/hosts # comment"));
        // Has " $ " but no prompt-like preamble.
        assert!(!looks_like_shell_prompt_dump("echo a $ b"));
        // Clear shell-prompt dumps.
        assert!(looks_like_shell_prompt_dump("titan:~/docker $ python"));
        assert!(looks_like_shell_prompt_dump("user@host:/tmp $ ls"));
        assert!(looks_like_shell_prompt_dump("host:/etc # cat hosts"));
    }

    /// Test for issue 6: when current input is not a prefix of the full suggestion,
    /// the completion should be discarded.
    #[test]
    fn test_completion_discarded_when_input_not_prefix() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git ", 1);
        c.mark_sent(1, "git ");

        // LLM returns full command "git status", but user has changed input to "ls"
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        // Current input is "ls", which is not a prefix of "git status"
        let ghost = c.on_response(&resp, "ls");
        // According to issue 6, should discard completion (return None)
        // Current implementation returns the full "git status" as ghost (incorrect)
        assert_eq!(ghost, None, "Completion should be discarded when current input is not a prefix of full suggestion");
        assert_eq!(c.ghost(), None);
    }

    // --- Concurrent request tests ---

    #[test]
    fn test_concurrent_requests_allowed() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git", 1);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired

        // First request
        assert!(c.should_request(1, "git"));
        c.mark_sent(1, "git");

        // Second request should be allowed (concurrent)
        c.on_input_changed("git s", 2);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired
        assert!(c.should_request(2, "git s"));
        c.mark_sent(2, "git s");

        assert_eq!(c.active_requests.len(), 2);
    }

    #[test]
    fn test_concurrent_request_limit() {
        let mut c = ShellCompleter::new();

        // Send MAX_CONCURRENT_REQUESTS
        for i in 0..MAX_CONCURRENT_REQUESTS {
            c.on_input_changed(&format!("input{}", i), i as u64);
            c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired
            assert!(c.should_request(i as u64, &format!("input{}", i)));
            c.mark_sent(i as u64, &format!("input{}", i));
        }

        assert_eq!(c.active_requests.len(), MAX_CONCURRENT_REQUESTS);

        // Next request should be blocked
        c.on_input_changed("too_many", MAX_CONCURRENT_REQUESTS as u64);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired
        assert!(!c.should_request(MAX_CONCURRENT_REQUESTS as u64, "too_many"));
    }

    #[test]
    fn test_response_relevance_filtering() {
        let mut c = ShellCompleter::new();

        // Send request for "git st"
        c.on_input_changed("git st", 1);
        c.mark_sent(1, "git st");

        // Response arrives before user continues typing
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };

        // Response should be processed successfully
        let ghost = c.on_response(&resp, "git st");
        assert_eq!(ghost, Some("atus"), "Response should be processed when input hasn't changed");

        // Now user continues typing to "git stat" - the existing ghost should be trimmed
        c.on_input_changed("git stat", 2);
        assert_eq!(c.ghost(), Some("us"), "Ghost should be trimmed when user continues typing");
    }

    #[test]
    fn test_response_irrelevance_filtering() {
        let mut c = ShellCompleter::new();

        // Send request for "git st"
        c.on_input_changed("git st", 1);
        c.mark_sent(1, "git st");

        // User completely changes input to something unrelated
        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };

        // Response should be irrelevant when input completely changed
        let ghost = c.on_response(&resp, "ls -la");
        assert_eq!(ghost, None, "Response should be irrelevant when input completely changed");
    }

    #[test]
    fn test_timed_out_request_cleanup() {
        let mut c = ShellCompleter::new();

        // Send a request
        c.on_input_changed("test", 1);
        c.mark_sent(1, "test");

        assert_eq!(c.active_requests.len(), 1);

        // Manually mark the request as timed out by backdating it
        if let Some(req) = c.active_requests.get_mut(&1) {
            req.sent_at = Instant::now() - std::time::Duration::from_secs(10);
        }

        // should_request should allow new request due to timeout
        c.on_input_changed("test new", 2);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired
        assert!(c.should_request(2, "test new"));

        // Cleanup should remove timed out request
        let cleaned = c.cleanup_timed_out_requests();
        assert_eq!(cleaned, 1);
        assert_eq!(c.active_requests.len(), 0);
    }

    #[test]
    fn test_stale_response_discarded_with_concurrent() {
        let mut c = ShellCompleter::new();

        // Send request 1
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        // User continues typing, sequence advances
        c.on_input_changed("git status", 10);

        // Response for old sequence should be discarded
        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "tus".to_string(),
                confidence: 0.9,
            }],
        };

        assert!(c.on_response(&resp, "git status").is_none());
    }

    #[test]
    fn test_clear_clears_active_requests() {
        let mut c = ShellCompleter::new();

        // Send multiple requests
        for i in 0..3 {
            c.on_input_changed(&format!("input{}", i), i as u64);
            c.mark_sent(i as u64, &format!("input{}", i));
        }

        assert_eq!(c.active_requests.len(), 3);

        // Clear should remove all active requests
        c.clear();
        assert_eq!(c.active_requests.len(), 0);
    }

    #[test]
    fn test_debug_state_shows_concurrent_info() {
        let mut c = ShellCompleter::new();

        // Send some requests
        c.on_input_changed("test1", 1);
        c.mark_sent(1, "test1");
        c.on_input_changed("test2", 2);
        c.mark_sent(2, "test2");

        let (active_count, sent_seq, pending_seq, active_ids) = c.get_debug_state();
        assert_eq!(active_count, 2);
        assert_eq!(sent_seq, Some(2));
        assert_eq!(pending_seq, 2);
        assert_eq!(active_ids.len(), 2);
        assert!(active_ids.contains(&1));
        assert!(active_ids.contains(&2));
    }

    #[test]
    fn test_concurrent_requests_with_different_inputs() {
        let mut c = ShellCompleter::new();

        // Test concurrent requests by sending multiple requests without waiting for responses
        // We need to simulate the scenario where responses arrive before the next input change
        // So we keep pending_seq at the original value for all requests

        // Set up initial state with "git s" as the current input
        c.on_input_changed("git s", 3);
        c.pending_seq = 1; // Reset to simulate race condition where responses arrive before sequence advances

        // Now simulate sending requests with different inputs but same pending_seq
        c.mark_sent(1, "git");
        c.mark_sent(2, "git ");
        c.mark_sent(3, "git s");

        assert_eq!(c.active_requests.len(), 3);

        // Now process responses in order - they should all work with current input "git s"
        let current_input = "git s";

        // Each response returns the full command "git status". The ghost against
        // current_input "git s" is always "tatus".
        let resp1 = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.8,
            }],
        };
        let ghost1 = c.on_response(&resp1, current_input);
        assert_eq!(ghost1, Some("tatus"), "Response 1 should work");

        let resp2 = CompletionResponse {
            sequence_id: 2,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost2 = c.on_response(&resp2, current_input);
        assert_eq!(ghost2, Some("tatus"), "Response 2 should work");

        let resp3 = CompletionResponse {
            sequence_id: 3,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 1.0,
            }],
        };
        let ghost3 = c.on_response(&resp3, current_input);
        assert_eq!(ghost3, Some("tatus"), "Response 3 should work");

        // The final ghost should be from the last response processed
        assert_eq!(c.ghost(), Some("tatus"), "Final ghost should be from last response");
    }

    /// Regression: input="rm 1.txt " (trailing space), LLM returns "rm 1.txt"
    /// (without space). The completion is a prefix of the input, meaning the LLM
    /// has nothing to add - ghost should be None, not a duplicate of the input.
    #[test]
    fn test_completion_subset_of_input_discarded() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("rm 1.txt ", 1);
        c.mark_sent(1, "rm 1.txt ");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "rm 1.txt".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "rm 1.txt ");
        assert_eq!(ghost, None, "Completion that is a prefix of the input should be discarded");
        assert_eq!(c.ghost(), None);
    }

    /// Issue #91: input="cd work", LLM returns " " (just a space)
    /// The suggestion is just a suffix, not starting with request_input,
    /// should be discarded instead of showing meaningless ghost text.
    #[test]
    fn test_completion_suffix_only_discarded() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("cd work", 1);
        c.mark_sent(1, "cd work");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: " ".to_string(),  // LLM returns just a space
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "cd work");
        // Should discard - a single space is not meaningful completion
        assert_eq!(ghost, None, "Completion that is just a suffix should be discarded");
        assert_eq!(c.ghost(), None);
    }

    /// Issue #113: input="vim notes/2026-03-04.", LLM returns "vim notes/2026-03-04/19.md"
    /// The suggestion shares a long common prefix but diverges (. vs /).
    /// Ghost text can't replace chars, so this should be discarded.
    #[test]
    fn test_completion_variant_with_shared_prefix_discarded() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("vim notes/2026-03-04.", 1);
        c.mark_sent(1, "vim notes/2026-03-04.");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "vim notes/2026-03-04/19.md".to_string(),
                confidence: 0.9,
            }],
        };
        let ghost = c.on_response(&resp, "vim notes/2026-03-04.");
        assert_eq!(ghost, None, "Suggestion that diverges from input should be discarded");
        assert_eq!(c.ghost(), None);
    }

    // --- ESC dismiss tests ---

    #[test]
    fn test_dismiss_clears_ghost() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");
        assert_eq!(c.ghost(), Some("tus"));

        // ESC dismiss should clear ghost
        assert!(c.dismiss());
        assert!(c.ghost().is_none());
    }

    #[test]
    fn test_dismiss_without_ghost_returns_false() {
        let mut c = ShellCompleter::new();
        assert!(!c.dismiss());
    }

    #[test]
    fn test_dismiss_suppresses_same_input_request() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");
        c.dismiss();

        // Should not request again for the same input
        c.on_input_changed("git sta", 6);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(!c.should_request(6, "git sta"));
    }

    #[test]
    fn test_dismiss_allows_request_after_input_change() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("git sta", 5);
        c.mark_sent(5, "git sta");

        let resp = CompletionResponse {
            sequence_id: 5,
            suggestions: vec![CompletionSuggestion {
                text: "git status".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "git sta");
        c.dismiss();

        // Input changes - dismissed state should be cleared, requests allowed
        c.on_input_changed("git status ", 6);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(c.should_request(6, "git status "));
    }

    #[test]
    fn test_dismiss_cleared_on_prompt() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("ls", 1);
        c.mark_sent(1, "ls");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "ls -la".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "ls");
        c.dismiss();

        // New prompt (clear) should reset dismissed state
        c.clear();
        c.on_input_changed("ls", 2);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1));
        assert!(c.should_request(2, "ls"));
    }

    #[test]
    fn test_dismiss_blocks_pending_responses() {
        let mut c = ShellCompleter::new();
        c.on_input_changed("echo hel", 1);
        c.mark_sent(1, "echo hel");

        let resp = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "echo hello world".to_string(),
                confidence: 0.9,
            }],
        };
        c.on_response(&resp, "echo hel");
        assert!(c.ghost().is_some());

        // Dismiss ghost text
        assert!(c.dismiss());
        assert!(c.ghost().is_none());

        // A second pending response for the same input should be rejected
        let resp2 = CompletionResponse {
            sequence_id: 1,
            suggestions: vec![CompletionSuggestion {
                text: "echo help".to_string(),
                confidence: 0.8,
            }],
        };
        assert!(c.on_response(&resp2, "echo hel").is_none());
        assert!(c.ghost().is_none());
    }

    #[test]
    fn test_no_duplicate_requests_after_daemon_restart() {
        let mut c = ShellCompleter::new();

        // Simulate daemon restart scenario:
        // 1. Request was sent but daemon restarted
        // 2. Request times out but stays in active_requests
        // 3. No new user input (pending_seq == sent_seq)
        // 4. should_request should return false to prevent duplicate requests

        // Initial state: user typed something, request sent
        c.on_input_changed("git", 24);
        c.mark_sent(24, "git");
        assert_eq!(c.active_requests.len(), 1);

        // Simulate time passing (daemon restart)
        // Manually make the request timed out
        if let Some(req) = c.active_requests.get_mut(&24) {
            req.sent_at = Instant::now() - std::time::Duration::from_secs(10);
        }

        // No new input, same sequence
        assert_eq!(c.pending_seq, 24);
        assert_eq!(c.sent_seq, Some(24));

        // should_request should return false - no new input means no new requests
        assert!(!c.should_request(24, "git"), "Should not allow new requests when there's no new input, even with timed-out requests");

        // Cleanup should remove the timed-out request
        let cleaned = c.cleanup_timed_out_requests();
        assert_eq!(cleaned, 1);
        assert_eq!(c.active_requests.len(), 0);

        // After cleanup, still should not allow requests without new input
        assert!(!c.should_request(24, "git"), "Should still not allow requests without new input");

        // Now simulate new user input
        c.on_input_changed("git s", 25);
        c.last_change = Some(Instant::now() - std::time::Duration::from_secs(1)); // Debounce expired

        // Now should_request should return true
        assert!(c.should_request(25, "git s"), "Should allow new request when there's new input");
    }
}
