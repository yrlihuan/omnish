use crate::osc133_detector::{Osc133Event, Osc133EventKind};
use crate::prompt_detector::{strip_ansi, PromptDetector};
use omnish_store::command::CommandRecord;
use std::collections::VecDeque;

const SUMMARY_HEAD_LINES: usize = 5;
const SUMMARY_TAIL_LINES: usize = 5;

/// Bounded collection of output lines for the pending command.
///
/// `make_summary` only ever needs the first few and last few lines, so keeping
/// every line wastes memory for long-running commands (`top`, `watch`,
/// `tail -f`, ...) that may never reach the next prompt. This keeps the head and
/// tail only, making memory O(1) regardless of how much output is produced.
struct OutputLines {
    head: Vec<String>,
    tail: VecDeque<String>,
    total: usize,
}

impl OutputLines {
    fn new() -> Self {
        Self {
            head: Vec::new(),
            tail: VecDeque::new(),
            total: 0,
        }
    }

    fn push(&mut self, line: String) {
        self.total += 1;
        if self.head.len() < SUMMARY_HEAD_LINES {
            self.head.push(line);
        } else {
            self.tail.push_back(line);
            if self.tail.len() > SUMMARY_TAIL_LINES {
                self.tail.pop_front();
            }
        }
    }

    fn summary(&self) -> String {
        make_summary(&self.head, &self.tail, self.total)
    }
}

struct PendingCommand {
    started_at: u64,
    stream_offset: u64,
    input_buf: Vec<u8>,
    output: OutputLines,
    /// True once we've seen \r or \n in the input (user pressed Enter).
    /// Output before this point is shell echo and should be excluded from the summary.
    entered: bool,
    /// Command line text from OSC 133;B payload (shell's $BASH_COMMAND).
    osc_command_line: Option<String>,
    /// Original user input from OSC 133;B payload (from `history 1`, preserves aliases).
    osc_original_input: Option<String>,
    /// Current working directory from OSC 133;B payload.
    osc_cwd: Option<String>,
}

pub struct CommandTracker {
    session_id: String,
    cwd: Option<String>,
    detector: PromptDetector,
    pending: Option<PendingCommand>,
    next_seq: u32,
    seen_first_prompt: bool,
    osc133_mode: bool,
}

impl CommandTracker {
    pub fn new(session_id: String, cwd: Option<String>) -> Self {
        Self {
            session_id,
            cwd,
            detector: PromptDetector::new(),
            pending: None,
            next_seq: 0,
            seen_first_prompt: false,
            osc133_mode: false,
        }
    }

    pub fn tracking(&self) -> bool {
        self.seen_first_prompt
    }

    pub fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    pub fn feed_input(&mut self, data: &[u8], _timestamp_ms: u64) {
        if let Some(ref mut pending) = self.pending {
            pending.input_buf.extend_from_slice(data);
            if data.contains(&b'\r') || data.contains(&b'\n') {
                pending.entered = true;
            }
        }
    }

    fn finalize_command(
        &mut self,
        pending: PendingCommand,
        timestamp_ms: u64,
        stream_pos: u64,
        exit_code: Option<i32>,
    ) -> CommandRecord {
        let seq = self.next_seq;
        self.next_seq += 1;
        let command_line = pending
            .osc_original_input
            .or(pending.osc_command_line)
            .or_else(|| extract_command_line(&pending.input_buf));
        // Use runtime cwd if available, otherwise fall back to session cwd
        let cwd = pending.osc_cwd.or_else(|| self.cwd.clone());
        let output_summary = pending.output.summary();
        let stream_length = stream_pos - pending.stream_offset;
        CommandRecord {
            command_id: format!("{}:{}", self.session_id, seq),
            session_id: self.session_id.clone(),
            command_line,
            cwd,
            started_at: pending.started_at,
            ended_at: Some(timestamp_ms),
            output_summary,
            stream_offset: pending.stream_offset,
            stream_length,
            exit_code,
        }
    }

    pub fn feed_output(
        &mut self,
        data: &[u8],
        timestamp_ms: u64,
        stream_pos: u64,
    ) -> Vec<CommandRecord> {
        // Append output lines to pending command before prompt detection.
        // Only collect after Enter has been pressed (to exclude shell echo of typed chars).
        // Strip ANSI escape sequences so the summary is human-readable.
        if let Some(ref mut pending) = self.pending {
            if pending.entered {
                let stripped = strip_ansi(data);
                let text = String::from_utf8_lossy(&stripped);
                for line in text.split('\n') {
                    let trimmed = line.trim_end_matches('\r');
                    if !trimmed.is_empty() {
                        pending.output.push(trimmed.to_string());
                    }
                }
            }
        }

        // In osc133 mode, command boundaries come from OSC events, not regex.
        if self.osc133_mode {
            return Vec::new();
        }

        let events = self.detector.feed(data);
        let mut completed = Vec::new();

        for _event in events {
            if !self.seen_first_prompt {
                // First prompt: start tracking, create initial pending command
                self.seen_first_prompt = true;
                self.pending = Some(PendingCommand {
                    started_at: timestamp_ms,
                    stream_offset: stream_pos,
                    input_buf: Vec::new(),
                    output: OutputLines::new(),
                    entered: false,
                    osc_command_line: None,
                    osc_original_input: None,
                    osc_cwd: None,
                });
            } else {
                // Subsequent prompt: finalize pending command, start new one
                if let Some(pending) = self.pending.take() {
                    completed.push(self.finalize_command(pending, timestamp_ms, stream_pos, None));
                }

                self.pending = Some(PendingCommand {
                    started_at: timestamp_ms,
                    stream_offset: stream_pos,
                    input_buf: Vec::new(),
                    output: OutputLines::new(),
                    entered: false,
                    osc_command_line: None,
                    osc_original_input: None,
                    osc_cwd: None,
                });
            }
        }

        completed
    }

    pub fn feed_osc133(
        &mut self,
        event: Osc133Event,
        timestamp_ms: u64,
        stream_pos: u64,
    ) -> Vec<CommandRecord> {
        self.osc133_mode = true;
        let mut completed = Vec::new();

        match event.kind {
            Osc133EventKind::PromptStart => {
                // Finalize previous command if pending and entered
                if let Some(pending) = self.pending.take() {
                    if pending.entered {
                        completed.push(self.finalize_command(pending, timestamp_ms, stream_pos, None));
                    }
                }
                self.seen_first_prompt = true;
                self.pending = Some(PendingCommand {
                    started_at: timestamp_ms,
                    stream_offset: stream_pos,
                    input_buf: Vec::new(),
                    output: OutputLines::new(),
                    entered: false,
                    osc_command_line: None,
                    osc_original_input: None,
                    osc_cwd: None,
                });
            }
            Osc133EventKind::CommandStart { command, cwd, original } => {
                if self.pending.is_none() {
                    // Defensive: PromptStart was lost (e.g. during idle).
                    // Create a pending so the command is not silently dropped.
                    tracing::warn!(
                        "CommandStart without pending (session={}), creating recovery pending seq={}",
                        self.session_id, self.next_seq
                    );
                    self.pending = Some(PendingCommand {
                        started_at: timestamp_ms,
                        stream_offset: stream_pos,
                        input_buf: Vec::new(),
                        output: OutputLines::new(),
                        entered: false,
                        osc_command_line: None,
                        osc_original_input: None,
                        osc_cwd: None,
                    });
                }
                if let Some(ref mut pending) = self.pending {
                    pending.entered = true;
                    pending.started_at = timestamp_ms;
                    pending.osc_command_line = command;
                    pending.osc_original_input = original;
                    pending.osc_cwd = cwd;
                }
            }
            Osc133EventKind::OutputStart => {
                // No special action - output collection happens via feed_output_raw
            }
            Osc133EventKind::CommandEnd { exit_code } => {
                if let Some(pending) = self.pending.take() {
                    completed.push(self.finalize_command(pending, timestamp_ms, stream_pos, Some(exit_code)));
                }
            }
            Osc133EventKind::ReadlineLine { .. } | Osc133EventKind::NoReadline => {
                // Handled by shell_input in omnish-client, not relevant to command tracking
            }
        }

        completed
    }

    /// Feed raw output bytes for summary collection only (no prompt detection).
    /// Use this in osc133 mode where command boundaries come from OSC events.
    pub fn feed_output_raw(&mut self, data: &[u8], _timestamp_ms: u64, _stream_pos: u64) {
        if let Some(ref mut pending) = self.pending {
            if pending.entered {
                let stripped = strip_ansi(data);
                let text = String::from_utf8_lossy(&stripped);
                for line in text.split('\n') {
                    let trimmed = line.trim_end_matches('\r');
                    if !trimmed.is_empty() {
                        pending.output.push(trimmed.to_string());
                    }
                }
            }
        }
    }
}

fn extract_command_line(input: &[u8]) -> Option<String> {
    // Replay editing: process backspace (0x7f, 0x08) and Ctrl-U (0x15) on raw
    // bytes before the first \r/\n to reconstruct the actual command line.
    // ESC sequences (e.g. arrow keys: ESC [ A) are skipped entirely.
    let mut line_bytes: Vec<u8> = Vec::new();
    let mut esc_state: u8 = 0; // 0=normal, 1=saw ESC, 2=in CSI params
    for &b in input {
        if b == b'\r' || b == b'\n' {
            break;
        }
        match esc_state {
            1 => {
                // After ESC: if '[' start CSI, otherwise single-char escape - skip both
                if b == b'[' {
                    esc_state = 2;
                } else {
                    esc_state = 0; // ESC + one char (e.g. ESC O A) - done
                }
                continue;
            }
            2 => {
                // Inside CSI: consume parameter bytes (0x20..=0x3f) and
                // terminate on a letter (0x40..=0x7e)
                if (0x40..=0x7e).contains(&b) {
                    esc_state = 0; // final byte - sequence complete
                }
                continue;
            }
            _ => {}
        }
        if b == 0x1b {
            esc_state = 1;
            continue;
        }
        if b == 0x7f || b == 0x08 {
            line_bytes.pop();
        } else if b == 0x15 {
            line_bytes.clear();
        } else if b >= 0x20 {
            line_bytes.push(b);
        }
    }
    let text = String::from_utf8_lossy(&line_bytes);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn make_summary(head: &[String], tail: &VecDeque<String>, total: usize) -> String {
    if total <= SUMMARY_HEAD_LINES + SUMMARY_TAIL_LINES {
        let mut out = String::new();
        for (i, line) in head.iter().chain(tail.iter()).enumerate() {
            if i > 0 {
                out.push('\n');
            }
            out.push_str(line);
        }
        out
    } else {
        let omitted = total - SUMMARY_HEAD_LINES - SUMMARY_TAIL_LINES;
        let tail = tail.iter().cloned().collect::<Vec<_>>().join("\n");
        format!(
            "{}\n... ({} lines omitted) ...\n{}",
            head.join("\n"),
            omitted,
            tail
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_tracker() -> CommandTracker {
        CommandTracker::new("sess1".into(), None)
    }

    #[test]
    fn test_first_prompt_starts_tracking() {
        let mut tracker = make_tracker();
        let cmds = tracker.feed_output(b"user@host:~$ ", 1000, 0);
        assert!(cmds.is_empty(), "first prompt should not produce a command");
        assert!(tracker.tracking(), "should be tracking after first prompt");
    }

    #[test]
    fn test_simple_command_recorded() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"user@host:~$ ", 1000, 0);
        tracker.feed_input(b"ls -la\r\n", 1001);
        let cmds = tracker.feed_output(
            b"total 0\r\nfile.txt\r\nuser@host:~$ ",
            1002,
            100,
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("ls -la"));
        assert_eq!(cmds[0].started_at, 1000);
        assert_eq!(cmds[0].ended_at, Some(1002));
    }

    #[test]
    fn test_output_summary_head_tail() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"user@host:~$ ", 1000, 0);
        tracker.feed_input(b"long-cmd\r\n", 1001);

        let mut output = String::new();
        for i in 0..20 {
            output.push_str(&format!("line {}\r\n", i));
        }
        output.push_str("user@host:~$ ");

        let cmds = tracker.feed_output(output.as_bytes(), 1002, 100);
        assert_eq!(cmds.len(), 1);
        let summary = &cmds[0].output_summary;
        assert!(summary.contains("line 0"), "summary should contain head");
        assert!(summary.contains("line 19"), "summary should contain tail");
    }

    #[test]
    fn test_output_lines_bounded_for_long_running_command() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);
        tracker.feed_input(b"watch -n1 date\r\n", 1001);

        // A long-running command never reaches the next prompt, so its output
        // must not be retained line by line.
        let mut chunk = String::new();
        for i in 0..10_000 {
            chunk.push_str(&format!("line {i}\r\n"));
        }
        let cmds = tracker.feed_output(chunk.as_bytes(), 1002, 100);
        assert!(cmds.is_empty(), "no command completes without a prompt");

        let pending = tracker.pending.as_ref().unwrap();
        assert_eq!(pending.output.total, 10_000);
        assert_eq!(pending.output.head.len(), SUMMARY_HEAD_LINES);
        assert_eq!(pending.output.tail.len(), SUMMARY_TAIL_LINES);

        let summary = pending.output.summary();
        assert!(summary.contains("line 0"), "summary should keep the head");
        assert!(!summary.contains("line 5000"), "middle lines should be dropped");
        assert!(summary.contains("line 9999"), "summary should keep the tail");
        assert!(summary.contains("9990 lines omitted"));
    }

    #[test]
    fn test_output_summary_keeps_order_when_small() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);
        tracker.feed_input(b"seq 1 7\r\n", 1001);
        let cmds = tracker.feed_output(b"1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n$ ", 1002, 100);
        // The trailing prompt line is collected too, matching prior behavior.
        assert_eq!(cmds[0].output_summary, "1\n2\n3\n4\n5\n6\n7\n$ ");
    }

    #[test]
    fn test_command_id_sequential() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        tracker.feed_input(b"cmd1\r\n", 1001);
        let cmds1 = tracker.feed_output(b"out1\r\n$ ", 1002, 50);
        assert_eq!(cmds1[0].command_id, "sess1:0");

        tracker.feed_input(b"cmd2\r\n", 1003);
        let cmds2 = tracker.feed_output(b"out2\r\n$ ", 1004, 100);
        assert_eq!(cmds2[0].command_id, "sess1:1");
    }

    #[test]
    fn test_no_command_without_prompt() {
        let mut tracker = make_tracker();
        let cmds = tracker.feed_output(b"some random output\r\n", 1000, 0);
        assert!(cmds.is_empty());
    }

    #[test]
    fn test_cwd_from_session() {
        let mut tracker = CommandTracker::new(
            "sess1".into(),
            Some("/home/user/project".into()),
        );
        tracker.feed_output(b"$ ", 1000, 0);
        tracker.feed_input(b"make\r\n", 1001);
        let cmds = tracker.feed_output(b"done\r\n$ ", 1002, 100);
        assert_eq!(cmds[0].cwd.as_deref(), Some("/home/user/project"));
    }

    #[test]
    fn test_stream_offsets_recorded() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 50);
        tracker.feed_input(b"ls\r\n", 1001);
        let cmds = tracker.feed_output(b"out\r\n$ ", 1002, 200);
        assert_eq!(cmds[0].stream_offset, 50);
        assert_eq!(cmds[0].stream_length, 200 - 50);
    }

    // -----------------------------------------------------------------------
    // Bug reproduction tests - based on real terminal data from omnish-commands
    // -----------------------------------------------------------------------

    /// Bug 1: extract_command_line includes interactive keystrokes after \r.
    /// Real data: user types "top\r" then presses "m11q" inside top.
    /// Rust's lines() does NOT split on bare \r, so command_line becomes
    /// "top\rm11q" instead of just "top".
    #[test]
    fn test_bug_command_line_includes_interactive_keystrokes() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        // User types "top" + Enter, then interactive keys inside top
        tracker.feed_input(b"top\r", 1001);
        tracker.feed_input(b"m11q", 1002); // top interactive: toggle memory, press 1 twice, quit

        // top output + next prompt
        let cmds = tracker.feed_output(b"top - 14:50:20\r\nTasks: 300\r\n$ ", 1003, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].command_line.as_deref(),
            Some("top"),
            "command_line should be 'top', not include interactive keystrokes after \\r"
        );
    }

    /// Bug 2: output_summary contains shell echo of individual input characters.
    /// Real terminal: when user types "ls", shell echoes "l" then "s" as separate
    /// output chunks BEFORE the actual command output. These single-char echo lines
    /// pollute the summary.
    #[test]
    fn test_bug_output_summary_includes_input_echo() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        // Simulate character-by-character echo (real PTY behavior)
        tracker.feed_input(b"l", 1001);
        tracker.feed_output(b"l", 1001, 10);   // shell echoes 'l'
        tracker.feed_input(b"s", 1002);
        tracker.feed_output(b"s", 1002, 20);   // shell echoes 's'
        tracker.feed_input(b"\r", 1003);
        tracker.feed_output(b"\r\n", 1003, 30); // echo of Enter

        // Actual command output + next prompt
        let cmds = tracker.feed_output(
            b"\x1b[?2004l\r\nCargo.lock  Cargo.toml  src/\r\n\x1b[?2004h$ ",
            1004, 50,
        );
        assert_eq!(cmds.len(), 1);
        let summary = &cmds[0].output_summary;
        assert!(
            !summary.starts_with("l\ns"),
            "summary should NOT start with echoed input chars, got: {:?}",
            &summary[..summary.len().min(20)]
        );
        assert!(
            summary.contains("Cargo.lock"),
            "summary should contain actual command output"
        );
    }

    /// Bug 3: output_summary contains raw ANSI escape sequences.
    /// Real data shows \x1b[?2004l, \x1b[01;34m, etc. in the summary.
    /// The summary sent to LLM catalog should be human-readable.
    #[test]
    fn test_bug_output_summary_contains_ansi() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);
        tracker.feed_input(b"ls\r\n", 1001);

        // Output with ANSI color codes (typical ls --color output)
        let cmds = tracker.feed_output(
            b"\x1b[?2004l\r\n\x1b[0m\x1b[01;34mconfig\x1b[0m  \x1b[01;34mcrates\x1b[0m  README.md\r\n\x1b[?2004h$ ",
            1002, 100,
        );
        assert_eq!(cmds.len(), 1);
        let summary = &cmds[0].output_summary;
        assert!(
            !summary.contains("\x1b["),
            "summary should NOT contain raw ANSI escapes, got: {:?}",
            summary
        );
        assert!(
            summary.contains("config"),
            "summary should contain the actual text"
        );
        assert!(
            summary.contains("README.md"),
            "summary should contain the actual text"
        );
    }

    /// Combined bug: realistic "ls" session with all three issues.
    /// Mirrors the actual b7bf1aac:0 data from production.
    #[test]
    fn test_bug_realistic_ls_session() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"\x1b[01;32mhuan@fortress\x1b[00m:\x1b[01;34m~/project\x1b[00m$ ", 1000, 0);

        // Character-by-character input with echo
        tracker.feed_input(b"l", 1001);
        tracker.feed_output(b"l", 1001, 50);
        tracker.feed_input(b"s", 1002);
        tracker.feed_output(b"s", 1002, 60);
        tracker.feed_input(b"\r", 1003);
        let cmds = tracker.feed_output(
            b"\r\n\x1b[?2004l\r\nCargo.lock  Cargo.toml  \x1b[0m\x1b[01;34mconfig\x1b[0m  \x1b[01;34mcrates\x1b[0m\r\n\x1b[?2004h\x1b[01;32mhuan@fortress\x1b[00m:\x1b[01;34m~/project\x1b[00m$ ",
            1004, 70,
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("ls"));

        let summary = &cmds[0].output_summary;
        // Should NOT start with echoed "l" and "s"
        assert!(!summary.starts_with("l\n"), "summary should not start with echoed chars");
        // Should NOT contain ANSI
        assert!(!summary.contains("\x1b["), "summary should not contain ANSI escapes");
        // Should contain actual file listing
        assert!(summary.contains("Cargo.lock"), "summary should contain ls output");
    }

    /// Regression: when user accepts a ghost-text completion (e.g. types "git s"
    /// then Tab injects "tatus"), the injected suffix must be fed to the tracker
    /// so command_line records "git status", not "git s".
    #[test]
    fn test_completion_suffix_included_in_command_line() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        // User types "git s"
        tracker.feed_input(b"git s", 1001);
        // Tab completion injects "tatus" (written to PTY by client)
        tracker.feed_input(b"tatus", 1002);
        // User presses Enter
        tracker.feed_input(b"\r", 1003);

        let cmds = tracker.feed_output(b"On branch master\r\n$ ", 1004, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].command_line.as_deref(),
            Some("git status"),
            "command_line should include the completion suffix"
        );
    }

    /// Regression: typing "vim", backspacing all 3 chars, then typing "ls"
    /// was recorded as "vim ls" because backspace (0x7f) wasn't handled.
    #[test]
    fn test_backspace_edits_command_line() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        // User types "vim", backspaces 3 times, types "ls", Enter
        tracker.feed_input(b"vim\x7f\x7f\x7fls\r", 1001);

        let cmds = tracker.feed_output(b"file.txt\r\n$ ", 1002, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("ls"));
    }

    #[test]
    fn test_ctrl_u_clears_line() {
        let mut tracker = make_tracker();
        tracker.feed_output(b"$ ", 1000, 0);

        // User types "wrong-cmd", Ctrl-U, "ls", Enter
        tracker.feed_input(b"wrong-cmd\x15ls\r", 1001);

        let cmds = tracker.feed_output(b"file.txt\r\n$ ", 1002, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("ls"));
    }

    // --- OSC 133 mode tests ---

    #[test]
    fn test_osc133_command_line_from_preexec() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 },
            1000, 0,
        );
        // B payload carries the command from $BASH_COMMAND
        tracker.feed_osc133(
            Osc133Event {
                kind: Osc133EventKind::CommandStart { command: Some("echo hello".into()), cwd: None, original: None },
                start: 0, end: 20,
            },
            1001, 50,
        );
        // User input has arrow-key garbage (simulating history navigation)
        tracker.feed_input(b"\x1b[A\r", 1001);
        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 },
            1002, 60,
        );
        tracker.feed_output_raw(b"hello\r\n", 1002, 70);

        let cmds = tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 },
            1003, 100,
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].command_line.as_deref(),
            Some("echo hello"),
            "osc_command_line from B payload should be preferred over extract_command_line"
        );
    }

    #[test]
    fn test_esc_skipped_in_extract() {
        // Arrow up sends ESC [ A - extract_command_line should skip the whole sequence
        let result = extract_command_line(b"\x1b[A\r");
        assert_eq!(result, None, "ESC sequences should not produce command text");

        // ESC [ A followed by real input
        let result2 = extract_command_line(b"\x1b[Als\r");
        assert_eq!(result2, Some("ls".into()), "real input after ESC sequence should be kept");
    }

    #[test]
    fn test_osc133_simple_command() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 }, 1000, 0);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandStart { command: None, cwd: None, original: None }, start: 0, end: 8 }, 1001, 50);
        tracker.feed_input(b"ls\r", 1001);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 }, 1002, 60);
        tracker.feed_output_raw(b"file.txt\r\n", 1002, 70);

        let cmds = tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 }, 1003, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("ls"));
        assert_eq!(cmds[0].exit_code, Some(0));
        assert_eq!(cmds[0].started_at, 1001); // CommandStart time, not PromptStart
        assert_eq!(cmds[0].ended_at, Some(1003));
    }

    #[test]
    fn test_osc133_nonzero_exit() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 }, 1000, 0);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandStart { command: None, cwd: None, original: None }, start: 0, end: 8 }, 1001, 50);
        tracker.feed_input(b"false\r", 1001);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 }, 1002, 60);
        let cmds = tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 1 }, start: 0, end: 10 }, 1003, 100);
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].exit_code, Some(1));
    }

    #[test]
    fn test_osc133_suppresses_regex_detection() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 }, 1000, 0);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandStart { command: None, cwd: None, original: None }, start: 0, end: 8 }, 1001, 50);
        tracker.feed_input(b"echo $\r", 1001);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 }, 1002, 60);

        // This output contains a prompt-like pattern
        let regex_cmds = tracker.feed_output(b"user@host:~$ \r\n", 1002, 70);
        assert!(regex_cmds.is_empty(), "regex should not fire in osc133 mode");

        let cmds = tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 }, 1003, 100);
        assert_eq!(cmds.len(), 1);
    }

    #[test]
    fn test_osc133_multiple_commands() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        // First command
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 }, 1000, 0);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandStart { command: None, cwd: None, original: None }, start: 0, end: 8 }, 1001, 50);
        tracker.feed_input(b"ls\r", 1001);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 }, 1002, 60);
        let cmds1 = tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 }, 1003, 100);
        assert_eq!(cmds1.len(), 1);
        assert_eq!(cmds1[0].command_id, "sess1:0");

        // Second command
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 }, 1004, 100);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandStart { command: None, cwd: None, original: None }, start: 0, end: 8 }, 1005, 150);
        tracker.feed_input(b"pwd\r", 1005);
        tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 }, 1006, 160);
        let cmds2 = tracker.feed_osc133(Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 }, 1007, 200);
        assert_eq!(cmds2.len(), 1);
        assert_eq!(cmds2[0].command_id, "sess1:1");
    }

    #[test]
    fn test_cwd_from_osc133_overrides_session_cwd() {
        use crate::osc133_detector::*;
        let mut tracker = CommandTracker::new(
            "sess1".into(),
            Some("/initial/cwd".into()), // Session cwd
        );

        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 },
            1000, 0,
        );

        tracker.feed_osc133(
            Osc133Event {
                kind: Osc133EventKind::CommandStart {
                    command: Some("ls".into()),
                    cwd: Some("/runtime/cwd".into()),
                    original: None
                },
                start: 0, end: 20,
            },
            1001, 50,
        );

        tracker.feed_input(b"\r", 1001);

        let cmds = tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 },
            1003, 100,
        );

        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].cwd.as_deref(), Some("/runtime/cwd")); // Should use runtime cwd
    }

    #[test]
    fn test_osc133_original_input_preferred_over_bash_command() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 },
            1000, 0,
        );
        // B payload: $BASH_COMMAND is "ls -la" (alias-expanded), original is "ll"
        tracker.feed_osc133(
            Osc133Event {
                kind: Osc133EventKind::CommandStart {
                    command: Some("ls -la".into()),
                    cwd: None,
                    original: Some("ll".into()),
                },
                start: 0, end: 20,
            },
            1001, 50,
        );
        tracker.feed_input(b"\r", 1001);
        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::OutputStart, start: 0, end: 8 },
            1002, 60,
        );

        let cmds = tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 },
            1003, 100,
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(
            cmds[0].command_line.as_deref(),
            Some("ll"),
            "original user input should be preferred over alias-expanded $BASH_COMMAND"
        );
    }

    /// Regression: after idle, pending may be None when CommandStart arrives.
    /// The tracker should create a recovery pending so the command is not lost.
    #[test]
    fn test_command_start_without_pending_recovers() {
        use crate::osc133_detector::*;
        let mut tracker = make_tracker();

        // Simulate: PromptStart happened (creates pending), then pending was
        // somehow consumed (simulated by directly taking it).
        tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::PromptStart, start: 0, end: 8 },
            1000, 0,
        );
        // Simulate pending being consumed: send a CommandEnd to take it
        let _ = tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 },
            1001, 10,
        );
        // Now pending is None

        // CommandStart arrives without a pending - should recover
        tracker.feed_osc133(
            Osc133Event {
                kind: Osc133EventKind::CommandStart {
                    command: Some("echo 12".into()),
                    cwd: Some("/home/user".into()),
                    original: Some("echo 12".into()),
                },
                start: 0, end: 20,
            },
            2000, 50,
        );

        // CommandEnd should produce a valid record
        let cmds = tracker.feed_osc133(
            Osc133Event { kind: Osc133EventKind::CommandEnd { exit_code: 0 }, start: 0, end: 10 },
            2001, 100,
        );
        assert_eq!(cmds.len(), 1);
        assert_eq!(cmds[0].command_line.as_deref(), Some("echo 12"));
        assert_eq!(cmds[0].cwd.as_deref(), Some("/home/user"));
        assert_eq!(cmds[0].exit_code, Some(0));
    }
}
