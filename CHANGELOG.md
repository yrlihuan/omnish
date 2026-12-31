# Changelog

## v0.9.6 (2026-12-31)

### Features
- Run `omnish agent` as a per-user background service on Linux or macOS. View online hosts in `/config` and let scheduled tasks call tools on selected hosts without an open shell (#703).
- Create and manage user-defined tasks with `/tasks`. Each task has a TOML file under `~/.omnish/tasks/`, a persistent conversation, and a run log. Use `/config` to view schedules, toggle tasks, and choose target hosts and models (#705, #706).
- Set a model per task or configure `llm.use_cases.task` for all scheduled tasks. Tasks without either setting use `llm.default` (#708).
- Interactive chat can use `omnish_command` to manage user tasks and run selected `/debug` commands (#704).
- Choose DeepSeek for web search and page fetching in the setup wizard. New installations default to DeepSeek. Existing configurations without a provider keep Brave for search and Jina for fetching (#709).

### Fixes
- Keep the last working schedule when a task reload fails. Runs already in progress keep their original settings (#707).
- Save configuration changes atomically and clear credentials and custom endpoints when switching web providers.
- Cache release archives during GitHub and local directory installations. When a client platform is missing from the cache, the Clients menu fetches its package on demand and retries deployment once (#710).

### Compatibility
- Protocol 28 adds host registration and remote tool calls. The minimum compatible protocol remains 25.

## v0.9.5 (2026-12-23)

### Fixes
- **client**: Fix a panic in Chinese ghost completion (#702). `on_input_changed` sliced the ghost text by the byte length of newly typed input; pressing `.` after a CJK suggestion cut inside a multi-byte character and crashed the client. The typed suffix is now matched with `strip_prefix`.
- **tracker**: Bound pending command output lines for long-running commands (`watch`, `tail -f`, `top`, ...). Only the head/tail lines used for the summary are kept, making memory O(1) regardless of output volume.
- **llm**: Truncate error-response previews on a char boundary instead of a fixed byte index, avoiding a panic on Chinese responses.
- **client,daemon**: Guard remaining string slicing against multi-byte input in model date-suffix stripping, API key masking, thread id display, and non-prefix ghost completion providers.

## v0.9.4 (2026-11-30)

### Chores
- **llm**: Refresh provider presets to the current flagships used by `install.sh` and the config provider picker: Anthropic `claude-opus-5-5`, OpenAI `gpt-6.1-sol`, DeepSeek `deepseek-flash`, Moonshot `kimi-k3.1-pro` (cn/global), and MiniMax `MiniMax-M3`. Their `context_window` is raised to 1M tokens (Anthropic 1,000,000; the others 1,048,576).

## v0.9.3 (2026-10-30)

### Fixes
- **client**: Stop the screen emulator from crashing the client on a resize. vt100 0.16.2 panicked (`screen.rs:870`) when a resize left a wide character in the last column and it was then overwritten, which took down long-running sessions printing CJK text. vt100 is upgraded to 0.18, which fixes it, and `ScreenCapture` now runs the emulator under `panic_hook::catch()`: if it panics anyway it is rebuilt at the current size and the client keeps running. Caught panics are still reported to `client.log` (`caught=true`) but no longer reset the terminal or end the session.

## v0.9.2 (2026-10-29)

### Features
- **chat**: Auto compact threads near the context window (#691). When the context reaches `auto_compact_percent` (default 90%) of the backend's `context_window`, the thread is fully compacted before the turn, or between two LLM calls of an agent loop, in which case the model is told to continue the pending work. Usage is estimated from the last call's tokens plus the messages added since. The summary prompts follow opencode's template (objective, decisions, work state, next move, relevant files) and the instruction is wrapped in `<system-compaction>` so the summary no longer reads the compaction as a user interrupt. Auto summaries show as "/compact (auto)" on `/resume`.
- **tools**: `read_image` lets the model view image files (#690). PNG, JPEG, GIF and WebP are detected by magic bytes; images over 1568 px or 3.75 MB are downscaled, keeping PNG sources as PNG. Backends that cannot take images get a text placeholder (`supports_vision`).
- **config**: `/config` gains an LLM > Auto compact submenu (switch plus a threshold limited to 80-95) and an "Accept images" toggle per backend (#692). Text items can declare an integer range; values out of range are rejected without touching daemon.toml.
- **menu**: Notices show in the menu title line as a colored bar that fades out, so a rejected `/config` save is visible instead of being overwritten by the redraw; daemon notices that arrive while `/config` is open show there too (#693)
- **client**: Log panics to `client.log` with the message, a backtrace and the last 200 event-log entries. A main-thread panic also restores the terminal and sends `SessionEnd`. `/test panic [task]` triggers one.

### Fixes
- **transport**: Bound the TCP connect plus TLS handshake (10s) and the re-registration calls of a reconnect. A handshake stalled across a network change used to block the reconnect loop for good; a macOS client stayed disconnected for over 12 minutes after its network came back. Each failed reconnect attempt is now logged to the event log. The daemon runs TLS handshakes in their own bounded task, so one stalled client no longer keeps every other remote client from connecting, and both ends enable TCP keepalive.
- **client,transport**: Detect silently dead daemon connections with a heartbeat timeout and keep chat entry responsive while the connection is down (#689)
- **daemon**: Bound completion and KV warmup LLM calls (10s and 30s, queue time included). A slow upstream let completion requests fill every LLM pool permit, so chat stalled behind them.
- **daemon**: Retry a chat turn once when the model ends it with no text and no tool call, before falling back to the empty-response placeholder
- **daemon**: Summarize threads with the model of their last successful call, falling back to the chat and summarize backends; after every model fails, retry only after 24 hours and once the thread has new messages (#698)
- **llm**: Send `anthropic-version: 2023-06-01`; `2024-04-04` was never a valid version
- **chat**: Run tools in the directory chosen on resume instead of the shell's not-yet-changed cwd (#688)
- **chat**: Keep the next key when it arrives as a turn ends; the stdin watcher is now the only stdin reader while it runs (#696)
- **client**: Do not inject the readline trigger right after a lone ESC, which turned it into `[13337~` on the command line (#697)

### Tests
- **integration**: New tests for auto compaction, `read_image`, the panic hook and the lone-ESC readline trigger (#697); stalled TLS handshake tests in omnish-transport
- **integration**: Make LLM-driven checks independent of the model's wording: vary repeated commands, detect turn ends by the separator, check tool headers for orphans instead of a fixed count

## v0.9.1 (2026-10-09)

### Features
- **chat**: Full `/compact` summarizes the thread into a fresh context (#687). The LLM summary is appended as a user message tagged `_compact`; nothing is deleted, the old log stays in the thread JSONL, and the context is rebuilt from the last summary onward. The summary request replays the last chat turn byte for byte (same model, tools, thinking mode, system prompt and history) with the instruction as the final user message, so prefix caching serves the rest, and falls back to a clipped plain-text transcript when the replay fails (e.g. the thread is near the context window). The command reports the input tokens and how many were cached. The previous tool-result truncation moves to `/compact mini`; the old `compact:<tid>` payload keeps its mini meaning so older clients are unaffected.
- **chat**: `/compact mini` is non-destructive. It only records a boundary (`ThreadMeta::mini_compact_upto`) and the truncation is applied to a copy of the history when an LLM request is built, so storage always keeps the original tool output and no precompact snapshot is written. It now also drops thinking blocks of old rounds (before the last 2 rounds), which were 64% of a 100-round DeepSeek thread: measured on DeepSeek's Anthropic-compatible endpoint, history without old-round thinking is accepted with tools on, cutting input from 105,322 to 72,014 tokens on a 5-round sample.
- **thread**: Soft-delete conversations so they can be listed and restored (#684). `/thread del` tombstones the thread (`deleted_at` on its meta) and keeps every file; `purge_thread()` is the hard delete.
- **resume-search**: Chunk large `/resume ?` searches into requests of at most 50k chars with globally comparable 0.0-1.0 scores, and pool all daemon LLM calls (#685)
- **notes**: Keep daily-note conversations within the same day (#680). Messages and merged blocks carry a `_ts`, conversation collection is windowed by it, and the hourly window follows the actual cron schedule.
- **chat**: Report elapsed time in the user-interrupt marker, e.g. `[Request interrupted by user for tool use after 1m20s]` (#682)

### Fixes
- **tools**: Sort tool definitions by name. `ToolRegistry::all_defs()` iterated a HashMap whose order changes with every daemon restart, and tools lead the request prefix, so every restart invalidated the prompt cache of every thread.
- **compact**: Render the compact summary as markdown on `/resume` instead of raw text (#687)
- **resume**: Normalize hostnames so a macOS `.local` flip after a network drop no longer hides all conversations from `/resume` or reports a spurious host change to the LLM (#683)
- **deploy**: Accept new host keys (`StrictHostKeyChecking=accept-new`) so the first `client -> deploy` to a fresh machine no longer fails host key verification under `BatchMode` (#686)

### Chores
- **resume-search**: Log the built LLM request size for every `/resume ?` search (#651 follow-up)

### Tests
- **integration**: Stop gating `wait_for_chat_response` on seeing the spinner; wait for an idle empty prompt instead, so a turn that finishes inside the caller's post-Enter sleep is no longer a 180s timeout

## v0.9.0 (2026-09-14)

### Features
- **chat,daemon**: Notify the LLM when a resumed thread switches hosts (#679). A one-shot `<event>host changed from X to Y</event>` marker is queued in `ThreadMeta.pending_event` at flush time, on the same value that is persisted, so a late hostname probe is not missed. `ThreadMeta::queue_event` newline-appends markers and removes an identical prior line so the latest state stays last, and `HOSTNAME` joins the per-turn system-reminder so the model knows its host even after `/compact`.
- **chat**: Inject an `<event>` marker on the next turn after a `/thread sandbox on|off` toggle, so the model learns the sandbox state changed (#659)
- **chat**: `Ctrl-O` browses scroll history while a turn is in flight (thinking or tool execution), not just at the input prompt (#665)
- **chat**: `Ctrl-E` toggles compact/detailed tool results inside the `Ctrl-O` browser, re-anchoring the viewport so the message at the top stays put across the switch (#669)
- **plugin**: Install plugins from zip archives, dispatched by magic bytes rather than file extension (#663)
- **debug**: Surface the completion gates (`in_isearch`, `cursor_at_end`, runtime `completion_enabled`) and the last 20 event-log entries in the `/debug client` dump

### Fixes
- **transport,client**: Break the bidirectional flow-control deadlock that silently swallowed keystrokes (#656). Blocking writes inline with the read/pump loops on both sides could wedge a cycle that only ever pended, so the connection never flipped to disconnected and never recovered. Per-keystroke telemetry now goes through a non-blocking `report_or_buffer()`, `RpcClient::try_send()` replaces blocking push dispatch, and the daemon drains server-initiated pushes on a dedicated task.
- **client**: Detach tool subprocesses from the controlling terminal via `setsid()`, so an interactive command (e.g. the bash tool invoking `sudo`) can no longer grab /dev/tty, disable echo and race omnish for keystrokes (#656)
- **client**: Raise `oom_score_adj` to 1000 on tool subprocesses so the kernel OOM killer reaps a runaway chat command instead of the client and shell that share its cgroup
- **chat,daemon**: Show accurate LLM errors instead of a spurious "Daemon connection lost" when a stream ends without a final response (#658). The backend's HTTP status, error type and API message are surfaced, and connection-error retry backoff is reported as "retrying (n/2) in Xs..." instead of a silent spinner.
- **daemon**: Measure parked agent-loop staleness by idle time rather than turn age, and auto-extend the deadline to cover a pending tool's declared timeout, so a turn whose client-side tools run past 30 minutes is no longer killed mid-flight (#660)
- **chat**: Never reclaim a parked agent loop while the owning session still holds a live transport connection (#670)
- **update**: Validate package integrity (full gzip decode including the trailing CRC/ISIZE) before caching, so a zero-byte or truncated mid-copy package can no longer win dedup and wedge auto-update permanently (#657)
- **chat**: Preserve thinking blocks on empty responses, and execute tool calls even when a backend mislabels a tool-calling turn's `stop_reason` as `end_turn`, while still treating MaxTokens as truncation (#662)
- **chat**: Correct input cursor rendering for wrapped and double-width (CJK) text (#667). New `wrap_advance` walks per-glyph widths instead of assuming rows pack perfectly, `position_cursor` follows the terminal's deferred-wrap model so a redraw never climbs past the input block, and the cursor renders on a wrapped wide char rather than the narrow gap preceding it. Verified against vt100.
- **chat**: Record the session's live cwd on thread resume instead of the stale ChatStart snapshot, so answering "cd to the thread's directory" no longer overwrites the thread's stored cwd (#672)
- **edit**: Report the place count in a `replace_all` summary, e.g. "Added 1 line in 11 places" (#671)
- **grep**: Cap tool output at 50 KB with a 2000-char per-line limit, applied as a byte budget during the search rather than after, so a broad content-mode grep can no longer produce a 96 MB tool_result that bloats the thread file and blows the LLM context
- **bash-tool**: Drain stdout and stderr on separate threads while waiting, so a command writing more than the ~64 KiB pipe buffer no longer blocks on write and appears to hang until the timeout

### Tests
- **integration**: Widen the `/debug client` capture window from 30 to 100 lines in `test_basic` case 1 and `verify_issue_147` case 1, after the dump grew a "Recent Events" section (#674)

### Style
- **chat**: Fix clippy 1.94 lints in chat_session tests (`cloned_ref_to_slice_refs`, `useless_vec`)

### Docs
- **claude**: Commit directly on master, no feature branches

## v0.8.18 (2026-08-03)

### Features
- **client,daemon**: `/resume ?` semantic thread search (#651). Semantic search over saved threads routed through the Summarize use case; client-facing strings are localized (i18n) and a stalled LLM call can no longer freeze the picker.
- **shell**: Load the login profile chain when omnish runs as a login shell, for both bash and zsh (#649)
- **chat**: `Ctrl-W` deletes the word before the cursor (#653)
- **client**: Funnel stdout through a single lock-guarded writer (#644)

### Fixes
- **chat,llm**: Avoid bricking threads with empty / thinking-only assistant turns. When the API truncates a response during the thinking phase (MaxTokens), the empty turn is now persisted as a sendable `<event>` marker instead of a `content: null` message that DeepSeek rejects. The OpenAI-compat serializer also emits a non-empty placeholder (only keeping `content: null` when tool_calls carry the turn), so already-affected threads become usable again without editing history.
- **completion**: Keep only the first line of LLM candidates (#654); strip trailing newline from candidates (#652)
- **plugin**: Decode non-UTF-8 files in the read/edit tools (#650)
- **sandbox**: Canonicalize writable paths so bwrap binds the real dirs (#648)

### Prompts
- **chat**: Prefer reading files under CWD before falling back to glob (#655)

### Style
- **client**: Fix clippy `items-after-test-module` in line_prompt.rs

## v0.8.17 (2026-06-22)

### Features
- **protocol,daemon,client**: ServerPush daemon-to-client mechanism with live thread-title push. New generic `ServerPush` message lets the daemon push events to connected clients; `thread_summary` broadcasts `thread_title_update` once a title is generated, the client's push dispatcher task buffers them in `PendingTitles`, applies the pushed title at safe chat render points, and refreshes the tmux/screen window title while the chat prompt is idle. `push_registry` is shared with scheduled tasks via `DaemonContext`. PROTOCOL_VERSION bumped to 26 (MIN_COMPATIBLE_VERSION stays 25).
- **client,daemon**: `/compact` chat command to compact the current thread (#641). Daemon-side `ConversationManager::compact_thread` replaces tool_result payloads with a precompact snapshot via pure compaction logic, the `__cmd:compact` builtin drives it, and the result reports whole-context character reduction.
- **client**: Expand `@path` imports in CLAUDE.md project instructions, inlining referenced files into the chat system prompt (#638)

### Fixes
- **daemon**: Don't evict sessions with a live connection (#645)
- **config**: Wrap plain API key on backend edit and report backend init failures
- **client**: Show all threads in the `/thread del` picker (#642)
- **deploy**: Override `ssh_config` RemoteCommand in deploy.sh so the daemon launch command isn't clobbered

### Tests
- **integration**: Increase wait in test_basic case 8 so the chat prompt has time to render on slow CI, fixing a flake (#646)

### Style
- Fix clippy `field-reassign-with-default` in compact_messages; drop per-keystroke title apply; review polish across ServerPush and compaction paths

## v0.8.16 (2026-06-10)

### Features
- **client,daemon**: Inject project CLAUDE.md into chat system prompt (#626, #637). Client reads `<shell_cwd>/CLAUDE.md` fresh at each message send (new `project_instructions` module, 128 KiB cap with UTF-8-safe truncation) and attaches it to `ChatMessage.project_instructions`; daemon injects it into the system prompt each turn. Reading on ChatMessage rather than ChatStart fixes stale instructions after mid-chat cwd changes (resume cd-to-old, tool-driven cd) by construction - no daemon disk read, no per-thread cache to invalidate. PROTOCOL_VERSION + MIN_COMPATIBLE_VERSION bumped to 25.
- **client**: `/debug log <path>` captures raw stdin bytes (escape-encoded) and event_log entries to a file for diagnosing terminal-app issues (e.g. vim paste failures inside omnish); `/debug log off` disables (#632)
- **llm**: Bump chat max_tokens to 32768 and thinking budget_tokens to 16384

### Fixes
- **llm**: Cap completion suggestions to <= 20 characters on empty input via a hint in the empty-input branch of the user message; system prompt stays constant to preserve KV-cache (#640)
- **client**: Preserve buffered chat prefix across routine PTY output (#639). `note_output()` cleared in_chat/buffer on any PTY byte, so bash's `bind -x` readline-trigger response racing with a typed `:` under CI load dropped the prefix and leaked subsequent input to the shell. Buffer reset now happens only on explicit OSC 133;A/;D prompt events via new `on_prompt()`.
- **llm,daemon**: Tolerate missing TLS close_notify in Anthropic body read (#634). LiteLLM-style ASGI proxies close TCP without close_notify; drain body via `chunk()` and JSON-parse the bytes already received (tagged `close_notify_tolerated=true` in logs), classify the decode error as retryable, and log the full anyhow error chain on Chat LLM failure.
- **client**: Erase every wrap row when dismissing ghost text; `ghost_wrap_rows` computed from start_col, ghost width and terminal width replaces the single-row boolean, fixing stale artifacts when long completions wrap on narrow panes (#629)
- **client**: Exit `wait_for_ctrl_c` when the stop sender is dropped (match `Err(Disconnected)`, not just `Ok`), preventing a leaked spawn_blocking task from silently consuming stdin (#624)

### Tests
- **integration**: New `verify_issue_635.sh` covering arrow-key clear of wrapped ghost text; new `test_interrupt_resume` wrapped-sleep matcher (#623) and 60s tool-header wait (#622); spinner poll at 0.25s (#625); cursor_x polling after chat entry (#627); 2s post-Enter waits (#630); slow keystroke cadence + daemon.toml polling in config test (#631); serialize debug_log tests sharing global logger state (#633); widen pre-prefix wait in verify_issue_127 (#636); `omnish_debug delay <ms> length <N>` combined args
- **protocol**: Round-trip + length sanity guards for `ChatMessage.project_instructions` (#637)

### Style
- Silence clippy `manual_str_repeat` / `manual_repeat_n`

## v0.8.15 (2026-05-15)

### Fixes
- **daemon**: End leaked sessions via disconnect-grace timer plus client SIGHUP/SIGTERM handler. Sessions whose transport connection drops without a preceding `SessionEnd` (tmux kill-session on integration-test clients, SIGTERM, machine reboot) are now marked pending-end on the `Session` struct via `current_conn` / `disconnect_pending_since`; the new `DisconnectSweepTask` ends them after a 1h grace, while same-grace reconnects (network blip, daemon auto-update restart) hit the rebind path and cancel the timer. `load_existing` arms the timer on every active session it reloads, so historical zombies left from earlier code paths self-clean 1h after the next daemon restart. Transport's `RpcServer::serve` gains an optional `on_disconnect` callback; `conn_id` flows to the daemon handler via a tokio `task_local` (`CONN_ID`) without touching the handler signature.
- **client,daemon**: Probe polling now sends an empty `SessionUpdate` every interval as a heartbeat, so idle terminals exercise the TCP write path - kernel retransmit surfaces broken sockets within minutes instead of waiting on user input. `update_attrs` got an empty-attrs fast path that refreshes `last_update` and clears `disconnect_pending_since` without touching disk, keeping the daemon-side cost negligible at 1000+ clients. Any traffic on a session (not just `SessionStart`) now cancels the pending-end timer as a second line of defense.
- **daemon**: `format_sessions_list` no longer hides sessions with zero commands; freshly spawned shells appear as `[active] cmds=0/0` immediately rather than waiting for the first command (avoids looking like the new disconnect-grace machinery was killing live sessions).

## v0.8.14 (2026-05-05)

### Features
- **plugin/grep**: Default 60s timeout (clamped to 1-300s, LLM may opt up to 5min via `timeout` parameter); WalkBuilder driven lazily so deadline check fires per file across both directory traversal and content scanning; explicit `follow_links(false)` locks in no-symlink-following contract; on timeout returns partial result with elapsed/files-scanned trailer (#601)
- **daemon**: Auto-activate plugins on subdirectory add/remove without daemon restart; FileWatcher listens for IN_CREATE/IN_DELETE/IN_MOVED_FROM and PluginManager::rescan reconciles on-disk subdirs against in-memory plugin list; reload_plugins folded into rescan to converge daemon.toml and filesystem event paths (#593)
- **client**: `/model <name>` for direct backend switch without picker; bare `/model` still opens picker; lookup falls back to listing available names on miss
- **llm**: Record LLM responses alongside requests in `~/.omnish/logs/messages/` ({ts}.req.json + {ts}.resp.json paired by timestamp tag); rolling cap raised from 30 to 60 to keep ~30 request/response pairs

### Fixes
- **client**: Treat macOS host and host.local as the same machine on resume by stripping single trailing `.local` suffix on both sides before comparing (#600)
- **client**: Restore cursor column in `erase_ghost_text(wrapped=true)` via `\x1b7...\x1b8` save/restore so subsequent shell echo doesn't overwrite prompt's first character (#599)
- **client**: Replace broken cursor math in tool result rendering with `redraw_tool_section()`; fixes duplicate tool headers when long commands wrap header rows and tools complete within 200ms spinner interval (#592)
- **daemon**: Merge new query into any user-role tail (not just tool_result-only); broadens predicate via `merge_user_query_into_tail` helper to handle three tail shapes (tool_result-only, tool_result+marker+text, plain text) and avoid two consecutive user-role messages
- **daemon**: Supersede stale agent loops via per-thread monotonic generation token; `is_superseded` check at every disk-write/client-send site prevents duplicate tool_use_ids when interrupt+new ChatMessage race into the same thread file
- **daemon**: Merge interrupt into user message to preserve thinking contract; on Ctrl-C during tool use, persist only `user[tool_result*]` snapshot and append interrupt marker + new query as two text blocks to the same user message; matches Claude Code's continue-after-interrupt format (#594)
- **llm**: Capture `reasoning_content` from OpenAI-compat responses as Thinking block (DeepSeek's dedicated field, separate from `content`); prevents 400 "reasoning_content in thinking mode must be passed back" on round-trip; falls back to inline `<think>` tag scanning for Qwen and similar
- **llm**: Coerce `message.content` to string regardless of shape (concatenate text parts when array form is returned) so multimodal-style content isn't silently dropped
- **llm**: Warn once per process on unknown OpenAI-compat response fields outside the known set (role/content/reasoning_content/tool_calls + ignored OpenAI spec fields), with 200-char preview to surface vendor extensions

### Tests
- **integration**: New `test_interrupt_resume.sh` covering interrupt+resume contract across model matrix (serial two-bash-sleep prompt, Ctrl-C mid-tool, /continue, Ctrl-C mid-Thinking, /continue, alternating-role assertion); `TEST_CHAT_MODELS` env repeats per model
- **integration**: Align test_11 with inverted developer_mode semantics (#595); drop explicit `developer_mode = true` and lower `intercept_gap_ms` to 100 so TimeGapGuard reliably allows interception on slow CI runners

### Style
- Resolve clippy warnings across three crates (redundant `&` in openai_compat, missing Default impl on FileWatcher, collapsed `else { if }` in chat_session)
- Fix clippy `doc_lazy_continuation` in `is_opus_4_7_or_later`

## v0.8.13 (2026-04-24)

### Features
- **plugin-sync**: Client auto-syncs plugins from daemon with full-mirror semantics; client-side checksum computation skips same-host self-mutation; scheduled rebuild as ScheduledTask with rebuild-on-check and 500 ms coalescing window to eliminate stale-cache race; PROTOCOL_VERSION bumped to 21 (#588)
- **config**: Install plugin from URL or local tar.gz via config menu; NoticePush carries optional `kind` tag so only initiators see targeted action results; PROTOCOL_VERSION bumped to 22 (#589)
- **chat**: Show `> chat` in tmux title on chat entry (#585); default chat-mode title renamed to `> omnish`
- **resume**: `/resume` defaults to current host unbounded; add `/resume all` for cross-host picker (#583, #584)

### Fixes
- **llm**: Explicit thinking wire values for Anthropic/DeepSeek/Opus 4.7 adaptive mode; thread_summary call sites specify Some(false) rather than rely on backend defaults (#591)
- **completion**: Reject non-prefix, shell-prompt, and repeated suggestions (#439)
- **completion**: Discard non-array LLM responses to prevent error-shaped JSON from flowing through as suggestions (#586)
- **daemon**: thread_summary no longer clobbers concurrent meta writes; added atomic update_meta helper (#587)
- **deploy**: Tag deploy-client notices so only initiators see them (follow-up to #589)

### Refactoring
- **plugin-sync**: Move plugin bundle packager to omnish-common so daemon and client produce identical checksums (#588)
- **plugin-sync**: Plugin bundle rebuild converted to ScheduledTask lifecycle (#588)
- **plugin-sync**: Drop closure-local prev_checksum in bundle task; PluginBundler cache is single source of truth (#588)

### Tests
- **integration**: Avoid tmux server-exit race in session creation with has-session retry (#590)

### Style
- **client**: Fix clippy needless_borrow and match_like_matches_macro

## v0.8.12 (2026-04-23)

### Features
- **deploy**: Deploy clients via SSH from config menu with first-deploy remote-side probing of client.toml, per-target failure exit codes, and host-only targets (#560, #577)
- **deploy**: Arch-aware rollout reusing cached update package and recorded ssh target (#577)
- **chat**: Set tmux window title to `> <word>` during chat mode; `/thread rename` provides sticky title override (#563, #580)
- **chat**: Animate Thinking spinner while waiting for LLM response (#551)
- **completion**: Split completion prompt into cacheable blocks for Anthropic prompt caching (#554)
- **i18n**: Translate `/help` command output (#555)

### Fixes
- **client**: Make markdown NEWLINE boundaries style-safe; fix stray italics/underline after code spans (#582)
- **client**: Enable modifyOtherKeys so Shift+Enter inserts newline in chat (#579)
- **client**: Also set window title under GNU screen (#581)
- **client**: Use plain ANSI green/red for tool status dot; GRAY instead of DIM for tool header param (#578)
- **display**: Use LF+CHA for line breaks to avoid ConEmu+tmux CR drop (#558)
- **display**: Replace em-dash with ASCII hyphen across codebase for terminal compatibility (#556)
- **daemon**: Scope cwd fallback to current session and probe shell_cwd at SessionStart (#564)
- **chat**: `/context chat` no longer strips `<system-reminder>` block via markdown renderer
- **chat**: `/thread stats` no longer falls through to `/thread list` due to match arm order
- **chat**: Keep Thinking spinner visible during tool-use loop
- **chat**: Drain stale completion responses after chat mode exit
- **completion**: Parse only the first balanced JSON array from LLM responses (#571)
- **openai_compat**: Flatten user text blocks so completion prompts reach the server
- **menu**: Use display width for cursor position when editing menu fields (#549)
- **menu**: Auto-append Done button in form_mode submenus with existing buttons (#547)
- **shell_hook**: Write hook files atomically (#562)
- **anthropic**: Use string TTL format for cache_control
- **deploy**: Recognize listen_addr without tcp:// scheme as TCP; propagate per-target failure; drop -n from write_remote_config

### Refactoring
- **daemon**: Bundle handler state into HandlerCtx and extract long match arms (#566)
- **daemon**: Cache recent_frozen_until in build_completion_context
- **llm**: Lift cache_control placement out of Anthropic backend into caller
- **completion**: Each content block is self-contained XML

### Tests
- Drop fragile `/tmp` regex fallback in verify_issue_147 (#572)
- Bump sandbox rule test LLM timeout to 300s for 429 backoff tolerance
- Poll for Bash tool dispatch + widen echo capture in chat interrupt test (#568)
- Dump byte-level pane state when verify_issue_147 fails (#572)
- Wait for Thinking spinner before history navigation (#565); poll thinking spinner instead of fixed sleep (#561)
- Force OMNISH_LANG=en by default in integration tests
- Tighten early-cancel timing and drop fallback skips (#552)

## v0.8.11 (2026-04-16)

### Features
- **i18n**: Multi-language support with English/Simplified Chinese/Traditional Chinese/Japanese/Korean/French/Spanish/Arabic packs; daemon detects system locale and pushes to client (#544, #529)
- **i18n**: Translate config menu submenus, sandbox labels, LLM/Tasks labels, and Done button to Chinese (#544)
- **i18n**: Display native names in language selector, integration test for language switching (#544)
- **i18n**: Daemon scheduled tasks (daily/hourly/thread summary) honor configured language (#529)
- **chat**: `/thread sandbox on|off` per-thread sandbox override - disables Landlock/bwrap for all tool calls in a thread; persists across resume (#535)
- **chat**: `/thread list N` to show up to N most recent threads (default 20) (#542)
- **chat**: Treat early Ctrl-C as input cancellation instead of sending to daemon (#536)
- **chat**: Prioritize chat command completion order (#533)
- **picker**: Support Ctrl-C to cancel picker widget (#532)
- **completion**: Add `prompt_words` and cache rate to completion LLM log messages (#524, #541)

### Fixes
- **chat**: Persist user message immediately and sanitize orphaned tool_use on disconnect (#531)
- **chat**: Sanitize orphaned tool_use before sending chat to API (#543)
- **chat**: Reset tool section state on Ctrl-C interrupt (#534)
- **chat**: Deduplicate interrupt sending and restore CI comments
- **chat**: Correct multi-line erasure for early cancel and widget clear (#537)
- **chat**: Add `/thread sandbox` to help output and completions
- **chat**: Add `/thread help` and improve `/help` output
- **chat**: Show `/resume` and `/model` in `/help` output
- **i18n**: Detect system locale only on daemon side for language default; fix path_map leaf label mismatch (#544)
- **i18n**: Translate "工作階段" to "會話" in zh-tw pack (#529)
- **plugin**: Bash tool falls back to `$HOME` when CWD no longer exists (#540)
- **display**: Default `extended_unicode` to false for better terminal compatibility
- **systemd**: Set `XDG_RUNTIME_DIR` for `systemctl --user` under su/sudo
- **test**: Init i18n to English in widget tests to avoid global state race (#529)
- **test**: Make early-interrupt and erase-lines tests robust against fast LLM responses (#536, #546)
- **test**: Update ghost_complete test to match new completion priority

## v0.8.10 (2026-04-14)

### Features
- **chat**: `/thread sandbox on|off` per-thread sandbox override - disables Landlock/bwrap for all tool calls in a thread; persists across resume (#535)
- **zsh**: Full zsh shell hook support with ZDOTDIR mechanism and OSC 133 integration (#462)
- **ci**: Add Linux ARM (aarch64) release build to GitHub Actions

### Fixes
- **menu/picker**: Support SS3 (application mode) arrow keys for zsh compatibility (#462)
- **chat**: Support SS3 arrow keys in chat input for zsh (#462)
- **ghost**: Flush deferred ghost text immediately after OSC processing (#462)
- **chat**: Avoid sending Ctrl-K to zsh when exiting chat mode (#462)
- **test**: Adjust integration tests for zsh prompt compatibility (#462)
- **test**: Allow ghost text after shell prompt in is_shell_prompt check
- **test**: Use max thread index instead of line count for thread list test

## v0.8.9 (2026-04-13)

### Features
- **config**: Add Delete button for LLM backend editing
- **sandbox**: Use Select pickers for Plugin and Param name in rule forms
- **sandbox**: Unified sandbox rules menu with single Add form and scope selector (#522)
- **sandbox**: Move enabled/backend to client-local config (#520)
- **sandbox**: Push sandbox.backend from daemon to client (#514)
- **sandbox**: Show sandbox engine availability in /config menu (#517)
- **config**: Add Sandbox section to config menu (#514)
- **config**: Promote Sandbox to root menu, add dynamic plugins placeholder
- **sandbox**: Unified multi-backend sandbox abstraction (#511)
- **sandbox**: Warn on chat entry when Landlock sandbox is unavailable (#509)
- **config**: Add extended_unicode config for terminals with limited font coverage

### Fixes
- **ghost**: Clear wrapped ghost text on next line to prevent stale remnants (#526)
- **config**: Skip unmapped handler changes to prevent spurious daemon.toml writes
- **config**: Restore form field values on ESC instead of clearing (#525)
- **sandbox**: Support client-local permit rules for bypass (#522)
- **menu**: Disable auto-edit for pre-populated edit forms
- **menu**: Replace Delete toggle with red Button in rule edit forms (#522)
- **menu**: Incremental redraw skips correct distance over Label items (#522)
- **sandbox**: Stabilize rule handler path matching via schema paths
- **sandbox**: Fix reorder sandbox Rules below availability labels (#522)
- **chat**: Strip thinking blocks from LLM summary responses (#527)
- **chat**: Add Response heading to distinguish from Thinking section (#516)
- **chat**: Only match thinking tags at start of text (#516)
- **plugin**: Improve "no output" diagnostics; display thinking tags (#515, #516)
- **sandbox**: Verify bwrap can create namespaces in is_available (#515)
- **config**: Exclude Label items from config diff to avoid false changes (#519)
- **display**: Truncate_cols now skips ANSI escape sequences when calculating width (#513)
- **display**: Use plain black background for code in markdown rendering (#512)
- **display**: Eliminate terminal flicker during long tool-use sequences (#510)
- **display**: Use bright-black instead of dim for notice text (#505)
- **display**: Centralize ANSI color constants in display.rs (#505)
- **ghost**: Clear ghost text on Left/Home/End arrow keys (#518)
- **ghost**: Discard stale completion responses after command execution (#507)
- **transport**: Add conn_id and path info to RPC connection error logs (#506)
- **summary**: Improve hourly/daily summary prompts to focus on projects and goals (#523)
- **test**: Fix flaky test_external_formatter_sequential ETXTBSY race (#528)
- **test**: Serialize config tests that mutate env vars
- **build**: Conditionally import BwrapUnavailableReason to avoid unused import warning on macOS

### Refactor
- **sandbox**: Deduplicate rule utilities into omnish-common
- **sandbox**: Address code review issues in permit rules implementation
- Move extended_unicode config under [shell] section

### CI & Tests
- Add integration tests for sandbox rules, config backend, picker selection
- Add test_config_backend.sh to integration test pipeline

### Docs
- Update implementation docs for sandbox, config, and thinking tag changes

## v0.8.8 (2026-04-08)

### Features
- **protocol**: Protocol version compatibility range and graceful frame skip (#496)
- **chat**: Add /test disconnect command for testing client-daemon disconnect (#495)
- **widget**: Add Label component to menu widget for non-interactive descriptions
- **spinner**: Add spinner animation for running tool status icons (#478)
- **test**: Add disconnect integration test (#494, #495)

### Fixes
- **sandbox**: Detect kernel version for Landlock ABI selection, skip sandbox on kernel < 5.13 (#502)
- **ci**: Set UTF-8 locale in CI for integration tests (#501)
- **tmux**: Fix tmux window title set to empty when child process exits (#500)
- **config**: Use openai-compat (hyphen) instead of openai_compat in config UI (#499)
- **config**: Tolerate duplicate TOML table headers and deduplicate keys (#498)
- **chat**: Only show "Daemon connection lost" on real disconnects, not normal stream end
- **chat**: Show error and mark tools failed on daemon disconnect (#494)
- **task**: Support standard Linux 5-field cron format in task schedules (#493)

### Refactor
- Rename "exchanges" to "messages" in chat thread resumption display
- Remove dead render_chat_history from display

## v0.8.7 (2026-04-03)

### Features
- **config**: Daemon-to-client config push via ConfigClient message (#490)
- **config**: Move completion_enabled under [shell] section in client config
- **task**: Add defaults layer to ConfigMap, unify task/config default values

### Fixes
- **protocol**: Move ConfigClient to end of Message enum to preserve bincode variant indices
- **config**: Use correct TOML types in client config cache, add string_or_bool deserializer
- **config**: Use flock for client.toml write safety, fix value comparison and cleanup recursion
- **config**: Compact config diff display, remove padding between old and new values
- **config**: Backward compat for old top-level proxy/no_proxy config format
- **menu**: Full redraw on rejected toggle to handle callback output
- **menu**: Remove test menu callback output that corrupted toggle redraw
- **client**: Hide /update from /help, add lock on/off to /test help
- **build**: Atomic tar.gz write in build-tar.sh to prevent daemon picking up partial files
- **clippy**: Resolve too_many_arguments and needless_update warnings

### Chores
- Remove dead /update auto command (#491)
- Remove stale auto_update references from client config and test data
- Add test_config_push.sh to integration tests

### Refactor
- Move proxy/no_proxy under [proxy] section in DaemonConfig
- Encapsulate ConfigMap internals, add delegate methods

## v0.8.6 (2026-03-31)

### Features
- **tool**: Increase bash tool default timeout to 5min, max to 15min (#472)
- **config**: Provider preset selector for Add Backend form (#468)
- **config**: Accept string values for integer config fields (e.g. `context_window = "200000"`)
- **notes**: Midnight hourly note saves as 24.md, daily notes at 00:10

### Fixes
- **llm**: Preserve vendor-specific tool call fields like Gemini thought_signature (#480)
- **llm**: Strip trailing slash from base_url to prevent double-slash 404 (#475)
- **llm**: Show full response body in OpenAI-compat decode/error messages (#475)
- **llm**: Fix Gemini backend_type mismatch and context_window type (#473)
- **chat**: Remove runtime sanitization that injects phantom interrupt tool_result (#479)
- **chat**: Remove redundant 600s agent loop timeout (#477)
- **chat**: Sanitize orphaned tool_use blocks to prevent API rejection (#471)
- **chat**: Extend pending agent loop cleanup timeout to 30 minutes (#472)
- **menu**: Prevent duplicate breadcrumb after preset provider select + ESC (#469)
- **config**: Support dotted backend names (e.g. gemini-3.1) in /config menu and TOML keys
- **config**: Fix /config showing stale backend use_proxy value (#476)
- **context**: Unify /context command with actual job logic (#481)
- **completion**: Revert: allow empty input completion requests (#470)

### Refactor
- **config**: Remove schedule_hour and periodic_summary config options (#481)

## v0.8.5 (2026-03-27)

### Features
- **client**: Event log entries for update checks, disconnects, and reconnects (#431)
- **client**: `/config` command with menu-based daemon configuration
- **daemon**: Handle ConfigQuery/ConfigUpdate messages for remote configuration
- **config**: Config schema parsing and config item builder for dynamic menu generation
- **menu**: Handler submenu support with `on_handler_exit` callback, form mode for auto-edit and cursor advance
- **update**: Download packages from GitHub releases, per-host transfer lock, hostname in protocol (#346)
- **update**: Protocol-based update polling, download, and local cache management (#346)
- **daemon**: Scheduled update downloads and periodic cache scan (#346)
- **tool**: Duplicate code finder tool (#375)

### Fixes
- **update**: Prevent multi-process tmp file collision with PID-unique filenames (#438)
- **update**: Add error context to download and install steps (#438)
- **sandbox**: Switch macOS profile from deny-default to allow-default (#437)
- **sandbox**: Add sysctl-read and missing permissions to macOS sandbox profile (#437)
- **config**: Add default values for LLM backend config fields (#440)
- **client**: Remove client-side auto_update config - update checks always enabled (#433)
- **transport**: Stop reconnect loop after repeated auth failures (#431)
- **transport**: Reject clients with mismatched protocol version (#346)
- **client**: Correct notice message on protocol mismatch
- **sandbox**: Upgrade Landlock ABI from V1 to V5 to fix EXDEV
- **client**: Suppress notices during alternate screen (vim, less, htop)
- **client**: Ghost text rendering fixes - deferred render, readline redraw handling
- **daemon**: Retry on LLM connection errors and save progress on failure (#407)
- **client**: Show resume picker when `::` has no last_thread_id (#406)
- **client**: Invert developer_mode semantics - default blocks chat when line has content (#393)
- **daemon**: EMFILE handling - dump fd stats instead of crashing
- **menu**: Navigation rendering, batched ASCII input, text editor quality improvements
- **tool**: Remove `[stderr]` prefix from bash tool output (#427)

### Refactoring
- **update**: Share update utilities, unify auth, support cross-version upgrades
- **client**: Pass cursor and thread-id via env vars on client restart
- **menu**: Extract shared terminal utilities

### Tests
- Integration tests for menu widget, ghost text, and interceptor
- Stricter clippy checks, CI improvements

## v0.8.4 (2026-03-23)

### Features
- **plugin**: Web search formatter - strips HTML tags, shows clean `[Title](URL)` with descriptions (#405)
- **client**: `/test multi_level_picker` - 3-level cascading picker for testing menu interactions

### Fixes
- **plugin**: Formatter must output single-line JSON (`jq -c`) to match daemon's line-based protocol
- **ci**: Fix daemon socket path (`~` not expanded by Rust), use `OMNISH_SOCKET` with absolute path
- **ci**: Copy omnish-plugin binary and plugins dir before starting daemon
- **ci**: Add scheduled integration tests on GitLab CI
- **daemon**: Improve omnish_debug completion matching

### Tests
- Fix CWD detection, chat prompt detection, tool header display, and ScrollView hint matching in integration tests
- Enhance clippy check with stricter warnings
- Fix shell prompt detection for root user in CI

## v0.8.3 (2026-03-22)

### Features
- **daemon**: Custom plugin formatter support via long-running subprocess binaries (#404)
- **daemon**: FormatterManager for unified built-in and external formatter registry
- **daemon**: External formatters communicate via newline-delimited JSON on stdin/stdout with mpsc queue
- **daemon**: Plugins can declare `formatter_binary` in tool.json for custom formatters
- **daemon**: Compact result hint shows (+N more lines) for truncated output (#403)

### Fixes
- **daemon**: System-reminder uses client platform/OS info instead of daemon's (#402)
- **daemon**: Edit tool diff shows only changed lines, not full old/new string (#400)
- **daemon**: Remove TIME field from system-reminder
- **client**: `/debug commands` argument parsing (#396)
- **client**: DEBUG trap moved after bind-x to avoid recording init commands (#395)
- **client**: Developer mode prevents `:` and `::` when command line has content (#393)

### Refactoring
- **plugin**: Move ToolFormatter trait and built-in formatters (Default, Read, Edit) to omnish-plugin
- **daemon**: Simplify FormatInput/FormatOutput - remove fields handled by caller (status_icon, param_desc, display_name, status_template)
- **daemon**: Replace formatter.rs with FormatterManager, decouple StatusIcon from formatters

### Other
- Increase plugin timeout from 30s to 600s
- Add global proxy/no_proxy support for outbound requests (#359)
- Auto-install bundled plugins when tool config has api_key (#397)
- Improve /resume prompt UX with colored host/path display

---

## v0.8.2 (2026-03-21)

### Features
- **daemon**: ToolRegistry for unified tool metadata management - replaces scattered display_name/status_text methods
- **daemon**: PluginManager.register_all() and CommandQueryTool::register() for ToolRegistry population
- **client**: `/debug commands` to show recent shell command history
- **client**: `/debug command <seq>` to show full command details and output
- **client**: Improve thread resume UX with lock-aware picker and configurable disabled icon
- **client**: Truncate long tool results to head 20 + tail 20 when >50 lines (#387)
- **client**: Stream agent loop messages and add daemon-side cancel (#384)
- **client**: Improve Ctrl+C interrupt display and resume cd (#384, #372, #383)
- **client**: Completion cursor awareness - suppress ghost text when cursor not at end of line (#66)
- **daemon**: Increase agent tool call limit from 30 to 100
- **plugin**: Add well-known writable paths to sandbox (#383)

### Fixes
- **tracker**: Recover pending command when CommandStart arrives without PromptStart (#392)
- **tracker**: Use CommandStart timestamp for started_at instead of PromptStart
- **tracker**: Assign seq at finalize time so unused prompts don't consume seq numbers
- **tracker**: Handle escaped semicolons in OSC 133;B command parsing (#391)
- **client**: Fix tool display corruption when output exceeds terminal width (#386)
- **client**: Skip technical error message when `::` resume hits locked thread
- **client**: Check cancel flag between daemon tool executions (#384)
- **client**: Resolve file redirects against intended cwd during chat (#372)
- **client**: Filter empty/unknown commands from system-reminder and history (#385)
- **daemon**: Improve omnish_get_output display to match bash tool style

### Refactoring
- **daemon**: Agent loop uses ToolRegistry for all tool metadata
- **daemon**: Override reload and reconstruct_history flow through ToolRegistry
- **daemon**: Remove redundant metadata methods from PluginManager and CommandQueryTool

---

## v0.8.1 (2026-03-19)

### Features
- **plugin**: macOS sandbox-exec support for plugin subprocesses (#345)
- **plugin**: `sandbox_profile()` and `build_sandbox_profile()` with path escaping and deduplication (#345)

### Fixes
- **common**: Restore build.rs git state tracking with dirty detection (revert 33056cd)
- **plugin**: Deduplicate sandbox profile rules when cwd == repo root (#345)
- **plugin**: Strip control characters in sandbox paths instead of panicking (#345)

### CI
- Add changelog to GitHub release page (#348)

### Docs
- Emphasize coding assistant and agent features in README (#347)
- Reorganize plans and specs under docs/superpowers/

---

## v0.8.0 (2026-03-18)

### Features
- **daemon**: Incremental tool status updates during parallel tool use - each tool sends status as it completes (#344)
- **client**: Parallel tool status redraw - full section erase-and-rerender approach with `redraw_tool_section()`, intermediate results processed from `rpc.call()` (#342)
- **client**: `/test picker` command for integration tests (#343)

### Fixes
- **client**: Parallel tool calls update status icon in place with output below header (#342)
- **common**: `build.rs` always re-runs to detect dirty version

### Docs
- Architecture overview document
- Implementation docs updated for v0.7.x changes (llm, protocol, common, transport, client, daemon)

---

## v0.7.4 (2026-03-18)

### Fixes
- **client**: Picker scroll_offset overflow causes duplicate items when pre-selected item is scrolled (#337)
- **client**: Resume separator missing `ctrl+o` hint (#341)
- **daemon**: Agent loop uses wrong backend after client-side tool resumption (#339)
- **daemon**: Preserve thinking blocks in OpenAI-compat tool use loop (#339)
- **daemon**: Enforce sandbox on all tools, remove sandboxed opt-out (#322)

### Other
- **client**: Deferred thread creation until first message in chat mode (#336)
- **client**: Integration test for picker scroll rendering (`verify_issue_337.sh`)

---

## v0.7.3 (2026-03-18)

### Features
- **client**: `/model` picker command for per-thread model selection in chat mode (#154)
- **daemon**: `__cmd:models` builtin command listing available backends with selected flag (#154)
- **protocol**: `ChatMessage.model` field for backend override, protocol v7 (#154)
- **llm**: `MultiBackend` stores named backends, supports `list_backends`/`get_backend_by_name` (#154)
- **client**: `pick_one_at` picker widget with pre-selected index (#154)
- **client**: Ghost text hint with model name in chat mode (#334)
- **daemon**: Preserve thinking blocks in assistant messages (#335)

---

## v0.7.2 (2026-03-18)

### Features
- **daemon**: `/debug daemon` command showing version, tasks, and auto-update status (#326)
- **daemon**: `omnish_debug` canned completion response for end-to-end ghost text testing (#328)
- **test**: Ghost text completion integration test using omnish_debug (#328)

### Fixes
- **client**: Defer ghost text render to survive bash readline redraw (#327)
- **client**: All command outputs skip markdown rendering to preserve formatting (#329)
- **client**: `/debug client` output missing blank lines between sections (#329)
- **client**: Remove unused auto_trigger feature (#330)
- **install**: Prevent duplicate `[tasks.auto_update]` section in daemon.toml
- **install**: Fix config/daemon.toml auto_update section name

---

## v0.7.1 (2026-03-18)

### Features
- **client**: `/integrate` command for tmux, screen, ssh integration (#318)
- **daemon**: Graceful shutdown and restart after auto-update (#325)
- **common**: Generic `set_toml_value` helper, persist `/update auto` setting (#324)
- **install**: Set `max_content_chars` per provider (deepseek=130k, completion=32k)

### Fixes
- **install**: Prevent self-replacement corruption during upgrade (`{ ... exit; }` wrapper)
- **install**: Remove old binaries before copy to avoid "Text file busy" error
- **install**: Remove remote binaries before scp to avoid overwrite failure

---

## v0.7.0 (2026-03-18)

### Features
- **install**: Generate daemon.toml/client.toml with all config options as commented defaults (#323)
- **client**: New user onboarding welcome message (#317)
- **install**: Show directory and client info in completion message (#317)
- **client**: Numbered diff display for edit tool output (#321)

### Fixes
- **install**: Deploy exits on first client due to `((0++))` under `set -e` (#320)
- **daemon**: Rename `source_dir` to `check_url` for auto-update source config

---

## v0.6.9 (2026-03-18)

### Features
- **install**: `--dir=<path>` flag to install from local directory containing tar.gz files (#316)
- **daemon**: Auto-update supports local directory source via `source_dir` config

### Fixes
- **install**: Prevent ssh/scp from stealing tty input during client deployment (BatchMode=yes)
- **install**: Move server IP selection to right after TCP address choice
- **daemon**: Default stderr log level to debug to match file output

---

## v0.6.8 (2026-03-17)

### Features
- **install**: Retry loop for backend config preview instead of aborting
- **install**: API type selection (OpenAI-compat vs Anthropic) for custom providers
- **install**: Bash re-exec guard for sh/dash invocations

### Fixes
- **llm**: Tolerate individual backend init failures - bad config no longer breaks all backends (#315)
- **install**: Skip deploy when `--upgrade` finds no update (exit code 2)
- **install**: Skip manual PATH hint when user declines shell profile update

### Performance
- Enable thin LTO and size optimization for release builds (~30% smaller binaries)

---

## v0.6.7 (2026-03-17)

### Features
- **daemon**: Include thread conversations in hourly notes context (#251)
- **client**: Configurable `resume_prefix` for resuming last thread (#314)
- **client**: Improve ctrl+o hint - show "to expand", hide in browse mode (#299)
- **plugin**: Add git repo root to sandbox writable paths (#312)
- **install**: Private IP selection, auto-update prompt, cleaner output

---

## v0.6.6 (2026-03-17)

### Features
- **install**: Add `--upgrade` flag for non-interactive updates (replaces standalone update.sh)
- **install**: Interactive client deployment via scp with SSH connectivity check
- **install**: Generate client.toml on server with full config options
- **install**: Prepend demonstration warning to installed tool.json and chat.json
- **daemon**: Periodic auto-update from GitHub with client distribution (#308)
- **ci**: Add macOS build to GitHub CI for client binaries (#307)

### Refactoring
- Move static assets (tool.json, chat.json) from daemon binary to tar package
- Split update/deploy into separate scripts; then consolidate update into install.sh --upgrade

---

## v0.6.5 (2026-03-17)

### Features
- **daemon**: Periodic thread summary generation task (#301)
- **daemon**: Claude Code-style numbered diff for edit formatter (#300)
- **daemon**: Read formatter shows numbered lines for N<=10, summary for N>10 (#298)
- **daemon**: Edit formatter shows old_string on error
- **client**: Show thread summary and title in `/thread list` (#306)
- **plugin**: Read tool output uses `cat -n` format (tab separator) (#305)
- **plugin**: Add edit-over-write preference hint to write tool description
- **install**: Add `install.sh` for automated server deployment with interactive LLM configuration
- **install**: Support `OMNISH_HOME` env var to override default `~/.omnish` directory
- **daemon**: `--init` flag for credential generation without starting server

### Bug Fixes
- **daemon**: Edit diff shows full lines instead of raw old_string (#303)
- **daemon**: Edit formatter shows diff for deletions and duplicate text (#300)
- **llm**: CJK char truncation panic in langfuse (#302)
- **client**: Indent LLM response lines to align with bullet prefix (#297)
- **client**: Apply bullet prefix and indent to intermediate LLM text (#297)
- **client**: Remove "+N lines" hint after result_compact
- **client**: Add empty line before response in browse mode (#296)
- **client**: Correct page-up/down key order in browse hint (#296)

### Build & CI
- Fix GitHub release permissions and update action version

---

## v0.6.4 (2026-03-16)

### Features
- **client**: Markdown rendering in chat responses (#272)
- **client**: ScrollView widget with compact/browse mode for long chat responses (#274)
- **client**: Full conversation history on `/resume` with ScrollView (#275)
- **client**: ChatLayout region-based widget layout manager for unified chat rendering
- **client**: Alternate screen for scroll view browse mode (#281)
- **client**: Combine tool status and chat response in scroll view (#284)
- **client**: Visual markers for user/tool/response in chat (#285)
- **client**: Preserve chat history across query rounds (#286)
- **client**: Unified tool output format with ⎿ gutter and head-first truncation (#287)
- **client**: Dismiss ghost completion with ESC key (#259)
- **client**: Ctrl-F/Ctrl-B page scrolling in browse mode (#282)
- **client**: Wait for Enter after each test case in `-w` mode (#289)
- **daemon**: Structured ChatToolStatus with display fields (#292)
- **daemon**: Formatter module with built-in tool formatters (#292)
- **daemon**: Structured history reconstruction for `/resume` (#293)
- **plugin**: Display name and formatter fields in tool metadata (#292)
- **plugin**: Edit formatter shows colored context diff output (#295)

### Bug Fixes
- **client**: Position cursor after "> " prefix when entering chat mode (#277)
- **client**: Use relative cursor movement for editor redraw (#278)
- **client**: Preserve shell prompt when entering chat mode (#279)
- **client**: Handle visual line wrapping in editor redraw (#283)
- **client**: Panic on CJK char boundary when truncating tool status (#288)
- **client**: Let long lines wrap in browse mode instead of clipping (#288)
- **client**: ESC dismiss - consume key and flush DSR detector (#259)
- **client**: Include user input lines in chat browse history (#290)
- **client**: Color only the > prompt, not user text in browse history (#290)
- **daemon**: Read formatter shows "Read N lines" in compact output (#294)
- **daemon**: Edit context diff - tool returns snippet, formatter parses it (#295)
- **plugin**: Add /dev/null to Landlock writable paths (#273)

### Performance
- **client**: Fire-and-forget completion summary RPC to avoid blocking event loop

### Refactoring
- **client**: Extract chat logic into ChatSession, use natural scrollback
- **client**: Unify truncation into `display::truncate_cols` with CJK support (#288)
- **client**: Inline ScrollView hint and Ctrl+O browse into chat input
- **client**: Move browse key handling into `ScrollView::run_browse()`
- **client**: Resolve all clippy warnings across workspace

### Build & CI
- **ci**: Add GitHub Actions CI workflow (stable only)

---

## v0.6.3 (2026-03-13)

### Features
- **plugin**: Add grep tool with regex search, glob/type filters, context lines, multiline mode, and pagination (#271)
- **plugin**: Add glob tool for file pattern matching (#265)
- **plugin**: Update bash tool description and timeout handling - timeout now in milliseconds, 30000 char truncation (#268)
- **plugin**: Update read tool limits to 2000 lines / 2000 chars per line (#267)
- **plugin**: Update edit tool description with usage guidelines (#269)
- **plugin**: Update write tool description (#270)
- **client**: Timing-based `::` resume shortcut for chat (#261)

### Bug Fixes
- **plugin**: Fix read tool panic on multi-byte UTF-8 character truncation (#266)
- **tls**: Use native root certs for TLS proxy compatibility (rustls-tls-native-roots)
- **client**: Remove redundant prompt from prefix buffering phase, tune prefix timeout to 250ms (#261)
- **llm**: Add missing usage field in mock LlmResponse constructors

### Refactoring
- **plugin**: Replace hand-rolled grep with ripgrep crates (grep-regex, grep-searcher, ignore)
- **plugin**: Move plugin assets from `plugins/builtin/` to `assets/`

---

## v0.6.2 (2026-03-13)

### Features
- **llm**: Parse usage from LLM API responses - input/output tokens, cache read/creation tokens from both Anthropic and OpenAI-compat backends (issue #263)
- **llm**: Enable thinking mode for chat (issue #262)
- **client**: Add configurable shortcut to resume last conversation (issue #261)
- **daemon**: Add system-reminder to `/context chat` display
- **daemon**: Embed chat prompt JSON in binary, install to `~/.omnish/` on startup (issue #257)
- **daemon**: Parallel tool execution when LLM requests multiple tools (issue #248)
- **client**: Allow Ctrl-C to interrupt agent tool-calling loop (issue #241)
- **client**: Adjust `/template chat` and `/context chat` behavior (issue #250)
- **daemon**: Redesign chat system-reminder with time, cwd, and last 5 commands (issue #249)
- **daemon**: Keep line status visible after operation completes
- **plugin**: Allow plugins to write to current working directory
- **plugin**: Hot-reload prompt.json / tool.override.json via inotify
- **plugin**: Support prompt.json for user-specified tool descriptions
- **plugin**: Support multi-line description arrays in tool.json
- **plugin**: Auto-install builtin tool.json on first daemon startup
- **llm**: Add environment info to chat system-reminder

### Refactoring
- **daemon**: Rename prompt.json to tool.override.json, add chat.override.json support (issue #254)
- **daemon**: Redesign chat system prompt based on Claude Code patterns
- **plugin**: Remove Plugin trait, simplify to inherent methods and tool.json definitions
- **plugin**: Rewrite PluginManager to load from tool.json files

### Bug Fixes
- **llm**: Record actual input content in Langfuse instead of char count (issue #260)
- **build**: Make inotify usage conditional for cross-platform compilation
- **daemon**: Increase agent loop timeout from 60s to 600s (issue #237)
- **client**: Support redirect and limit for `/debug client` and `/update auto` (issue #239)

---

## v0.6.0 (2026-03-11)

### Features
- **client**: Transparent self-restart via `execvp` with `/update` command - preserves PTY connection across binary updates (issue #217)
- **client**: Auto-update when binary changes on disk - periodic mtime check with idle detection (issue #223)
- **client**: `/update auto` runtime toggle for auto-update (not persisted)
- **plugin**: Add privileged mode for `write` and `edit` tools to bypass Landlock sandbox (issue #219)
- **tools**: Add `edit` tool for exact string replacement (issue #216)
- **tools**: Add `write` tool for file creation
- **bash**: Set cwd to shell's current directory for bash tool execution
- **client**: `/resume` picker shows all threads with dynamic viewport (issue #220)
- **widgets**: `InlineNotice` widget for non-intrusive notifications above cursor
- **widgets**: Deferred notice queue with flush-on-chat-exit for chat mode
- **daemon**: Increase max tool call iterations from 5 to 30

### Bug Fixes
- **client**: Fix `/update` message rendering in raw terminal mode (use `\r\n` and InlineNotice)
- **client**: Strip " (deleted)" suffix from `/proc/self/exe` on Linux
- **client**: Prevent completion request flood after `/update`  (issue #224)
- **update**: Codesign binary on macOS before exec to avoid SIGKILL
- **plugin**: Gate landlock and prctl behind `cfg(target_os = "linux")` for macOS support
- **notice**: Route all `[omnish]` messages through notice system

### Refactoring
- **plugin**: Extract shared spawn/sandbox/JSON-RPC into omnish-plugin lib
- **daemon**: Remove re-export stubs, import tools from omnish-plugin directly
- **plugin**: Trim edit tool system prompt

### Build & CI
- **ci**: Run tests on regular commits, build+release only on tags

---

## v0.5.5 (2026-03-10)

### Features
- **client**: Rename binary from `omnish-client` to `omnish` (issue #200)
- **plugin**: Sandbox external plugins with Landlock - restrict write access to plugin data dir and /tmp (issue #176)
- **plugin**: Add `omnish-plugin` binary crate for official plugins via subprocess + JSON-RPC (issue #198)
- **plugin**: Let plugins provide their own system prompt fragments (issue #199)
- **plugin**: Support customized prompts via `PROMPT.md` / `PROMPT_*.md` files (issue #209)
- **plugin**: Move tool status text into Plugin trait; forward via JSON-RPC `tool/status_text`
- **plugin**: Set process name to `omnish-plugin(<tool>)` for visibility (issue #208)
- **client**: Use `omnish-plugin` subprocess for client-side tool execution with Landlock sandbox
- **llm**: Add PromptManager for composable system prompt fragments (identity, chat_mode, commands, tool_status, guidelines)
- **llm**: Add optional Langfuse observability integration
- **daemon**: Forward LLM text blocks to client during tool_use as status messages
- **widgets**: Enhance LineStatus with truncation, append, and max lines

### Bug Fixes
- **llm**: Retry on 429/529 with exponential backoff and retry-after header (issue #207)
- **llm**: Only log chat messages to `logs/messages/` (issue #205)
- **client**: Fix `/context > file` redirect not working in chat mode (issue #210)
- **client**: Remove duplicate status line on ChatToolCall
- **daemon**: Remove debug log for skipping active session cleanup (issue #206)
- **langfuse**: Treat secret_key as direct value, not shell command

### Performance
- **daemon**: Increase worker threads from 16 to 30 (issue #204)

---

## v0.5.4 (2026-03-10)

### Features
- **protocol**: Add protocol version mismatch warning between client and daemon (issue #117)
- **plugin**: Add PluginType classification (DaemonTool/ClientTool) for client-side tool execution (issue #195)
- **daemon**: Built-in bash tool for chat agent - executes commands on the user's machine
- **daemon**: Agent loop pause/resume architecture for forwarding tool calls to client
- **protocol**: Add ChatToolCall and ChatToolResult messages for client-side tool forwarding

### Bug Fixes
- **protocol**: Use String instead of serde_json::Value in ChatToolCall for bincode compatibility

---

## v0.5.2 (2026-03-09)

### Features
- **llm**: Save full LLM request payloads to `~/.omnish/logs/messages/` with timestamp filenames, rolling to keep last 30 (issue #170)
- **client**: Paste blocks integrated into LineEditor as FFFC placeholders - cursor can navigate around paste blocks and insert text before/after them (issue #188)

### Bug Fixes
- **client**: Exec shell directly when stdin is not a tty (issue #193)
- **widgets**: Fix LineStatus off-by-one erase leaving residual text

### Build & CI
- **build**: Replace aws-lc-rs with ring for musl static binary support (issue #190)
- **ci**: Add GitLab CI configuration with check, test, build-release stages (issue #192)
- **ci**: Add release stage with downloadable static binary links on tag push
- **refactor**: Fix clippy warnings across workspace

---

## v0.5.1 (2026-03-09)

### Features
- **widgets**: `LineEditor` - full-featured chat input with cursor movement (←/→/↑/↓, Home/End, Ctrl-A/E), word jump (Ctrl-←/→), word delete, and multi-line editing (issue #180)
- **client**: Multi-line paste via bracketed paste mode; fast-paste detection as fallback; large pastes collapsed to `[pasted text N chars]` marker
- **client**: Shift+Enter / Ctrl+J inserts newline in chat input
- **widgets**: `LineStatus` - temporary single-line status display that erases itself completely on `clear()`, fixing residual `(thinking...)` and tool-status lines (issue #183)

### Bug Fixes
- **client**: Paste block backspace display and cursor positioning
- **client**: Track terminal cursor row for correct multi-line redraw
- **daemon**: Use char boundary for `/thread list` question truncation

### Refactoring
- **widgets**: Move picker into `widgets/` module alongside LineEditor and LineStatus
- **client**: Integrate paste blocks into LineEditor as placeholder characters

### Removals
- **tools**: Remove `omnish-commands` diagnostic binary

---

## v0.5.0 (2026-03-08)

### Features
- **daemon**: Agent loop with tool execution - LLM can call `command_query` tool to inspect command output, up to 5 iterations (issue #161)
- **daemon**: Rewrite ConversationManager to raw JSON storage format for KV cache-optimized conversation replay (issue #166)
- **protocol**: ChatToolStatus message type for streaming tool-use status to client
- **transport**: Streaming multi-message RPC responses with end-of-stream sentinel
- **client**: Stream ChatToolStatus messages during agent tool execution
- **client**: `/thread del` uses multi-select picker widget when no index given (issue #168)
- **template**: Add Tools section to CHAT_SYSTEM_PROMPT documenting command_query usage
- **template**: Move `/template chat` to daemon request, show actual tool definitions (issue #164)
- **context**: Wrap workingDirectory in `<system-reminder>` tags for auto-complete (issue #167)
- **daemon**: Include recent command list directly in chat context (issue #165)

### Bug Fixes
- **llm**: Use config `base_url` for Anthropic backend, upgrade API version to 2024-04-04
- **transport**: Fix stream memory leak - add Ack sentinel for multi-message RPC cleanup
- **daemon**: Don't persist `<system-reminder>` in thread JSONL files (issue #169)
- **daemon**: Replace newlines in `/thread list` question preview
- **client**: Sort picker indices numerically, not lexicographically

### Breaking Changes
- **storage**: Chat thread JSONL format changed from `{role, content, ts}` to raw Anthropic API JSON. Old thread files must be deleted (`rm ~/.local/share/omnish/threads/*.jsonl`).

---

## v0.4.1 (2026-03-06)

### Bug Fixes
- **client**: `/context` with pipe (e.g. `| tail -n 5`) now correctly uses thread-aware routing in chat mode after `/resume` (issue #144, #145)
- **client**: Backspace only exits chat mode before first message is sent; suppressed visual artifacts on empty buffer backspace (issue #127)
- **client**: Default to 10 lines when `| head` or `| tail` has no number argument
- **client**: Parse redirect before limit to support both together

### Features
- **client**: Support `| head`/`| tail` with `-n N` and `-nN` syntax for command output
- **client**: Add shell cwd to `/debug client` output (issue #146)

### Testing & Tooling
- **tools**: Add shared integration test library (`lib.sh`) with tmux helpers, assertions, and test runner
- **tools**: Add integration tests for issue #127 and #144
- **tools**: Fix test tmux config to use bash as default shell instead of installed omnish

---

## v0.4.0 (2026-03-04)

### Features
- **client**: Multi-turn chat mode with `/chat`, `/resume`, `/conversations`, `/threads` (issue #110, #111, #121, #128, #129)
- **client**: Deferred thread creation - thread only created on first message (issue #130)
- **client**: `/context` in chat mode shows current thread's conversation (issue #136)
- **client**: Ctrl-C interrupts pending chat LLM request (issue #123)
- **client**: Ctrl-D and backspace-on-empty exit chat mode (issue #120, #124)
- **client**: `/resume [N]` to select and resume conversations by index (issue #111, #133)
- **llm**: System prompt for chat mode with command awareness (issue #140)
- **llm**: Multi-turn conversation support in Anthropic and OpenAI backends (issue #110)
- **protocol**: ChatStart/ChatReady/ChatMessage/ChatResponse message types (issue #110)
- **daemon**: ConversationManager for thread storage and retrieval (issue #110)
- **daemon**: Load conversations into memory at startup (issue #131)
- **daemon**: Relative time display in `/conversations` (issue #139)
- **daemon**: JSON command responses with display field (issue #134)
- **client**: Ghost completion restored in chat mode (issue #119)
- **client**: `/debug client` restored in chat mode via closure (issue #115)
- **completion**: Disable thinking mode for auto-completion requests (issue #118)

### Bug Fixes
- **client**: Handle multi-byte UTF-8 in backspace (issue #141)
- **client**: Enter chat mode immediately on prefix match (issue #116)
- **client**: Process initial message from interceptor in chat loop (issue #114)
- **client**: Render /commands inline in chat mode without PTY cleanup (issue #114)
- **client**: Clear full readline on chat exit to prevent stale command execution (issue #125)
- **client**: Track isearch mode with dedicated flag, not timeout (issue #88)
- **client**: Skip readline trigger when user typed since completion request (issue #88)
- **client**: Discard completion suggestions that diverge from input (issue #113)
- **client**: Discard completion responses during emacs-isearch mode (issue #88)
- **client**: Remove debug state header/footer from output (issue #135)
- **client**: `/resume` shows last exchange of resumed conversation (issue #137)
- **client**: Auto-fetch conversations when `/resume N` cache is empty (issue #133)
- **daemon**: Resolve interrupted chat exchanges on load (issue #126)
- **daemon**: Suppress noisy rustls debug logs (issue #132)
- **llm**: Pass `enable_thinking=false` to vLLM (issue #118)

---

## v0.3.0 (2026-03-01)

### Features
- **context**: `/context <scenario>` command for viewing different context types (completion, chat, daily-notes, hourly-notes)
- **context**: `/template <name>` command for viewing prompt templates
- **client**: `/version` command
- **transport**: TLS support for TCP connections
- **transport**: Socket permissions (0600) and peer UID verification
- **transport**: Token authentication for RPC server
- **protocol**: Auth and AuthFailed message variants
- **common**: Auth token generation and loading utilities
- **context**: Reuse existing context building functions for hourly/daily notes
- **completion**: Proactive KV cache warmup on context prefix change
- **completion**: XML tags with hostname:cwd prompt format
- **completion**: Concurrent completion requests with intelligent filtering
- **completion**: Prefer full command for 2nd suggestion (issue #93, #95)
- **context**: Per-command output char limit and reduced max_line_width
- **daemon**: Daily notes include hourly notes as LLM context (issue #63)
- **daemon**: Completion sampling infrastructure and logic (issue #101)
- **store**: JSONL sample writer thread (issue #101)
- **client**: Completion enabled toggle in client config
- **debug**: Show version in `/debug client` output
- **version**: Auto-embed git version via build.rs
- **template**: Hourly-notes template

### Bug Fixes
- **completion**: Reset debounce on all input activity (issue #100)
- **completion**: Subtract input prefix length in issue #95 check (issue #99)
- **completion**: Suppress ghost text when cursor not at end of input
- **completion**: Freeze history section between elastic resets for KV cache
- **context**: Trim leading whitespace from command output
- **daemon**: Release sessions read lock before disk I/O in cleanup (issue #61)
- **daemon**: Eliminate lock contention causing all clients to freeze (issue #61)
- **daemon**: Use local timezone for cron scheduler
- **hook**: Bind readline trigger in emacs-isearch keymap (issue #88)
- **llm**: Unify completion prompt template for KV cache stability
- **llm**: Handle `<think>` tag at start of response without leading newline
- **client**: Discard completion that is a subset of current input
- **client**: Clear stale readline content on prompt return
- **client**: Clear pending_rl_report on prompt (issue #34)
- **client**: Auto-clear pending_rl_report after 1s timeout (issue #57)
- **context**: Replace home directory with ~ in paths
- **daily-notes**: Use local timezone, include hourly notes in LLM context only
- **shell-hook**: Suppress error when emacs-isearch keymap not available
- **completion**: Avoid suggesting && chained commands unless in history
- **daemon**: Truncate completion suggestions at && when input has none (issue #107)
- **chat**: Only include recent commands with output in chat context (issue #109)
- **macOS**: Full macOS support for shell probes

---

## v0.2.0 (2026-02-24)

### Features
- **version**: Auto-embed git version via build.rs and `--version` flag
- **daemon**: Highlight current session in `/sessions` output

---

## v0.1.1 (2026-02-22)

Initial tagged release with core functionality:

### Features
- **core**: PTY proxy with forkpty, raw mode, and window resize
- **core**: Client-daemon architecture with Unix socket transport
- **core**: Binary framed protocol with bincode serialization
- **core**: Session manager with metadata and binary stream storage
- **llm**: LlmBackend trait with Anthropic and OpenAI-compatible backends
- **context**: Two-tier context (history + detailed commands) with elastic window
- **context**: Strategy/formatter pattern for context building
- **tracker**: Command boundary detection via OSC 133 + regex fallback
- **client**: Ghost text completion with Tab accept
- **client**: Chat mode with `:` prefix and inline prompt UI
- **client**: `/debug`, `/sessions`, `/context` commands
- **client**: Input interceptor with alternate screen suppression
- **daemon**: Daily notes with command log and LLM summary
- **daemon**: Session eviction for inactive sessions
- **transport**: RPC client/server with reconnection and exponential backoff
- **store**: Command recording and persistence
