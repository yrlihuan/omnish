// crates/omnish-client/src/widgets/menu.rs
//
// Multi-level menu widget for hierarchical option navigation.
// Supports submenu drilling, toggle, select, and text input item types.
// Reuses shared terminal utilities from widgets/common.rs.

use std::os::unix::io::AsRawFd;

use super::common::{self, MAX_VISIBLE};
use super::menu_notice::{self, Notice};
use crate::display::{BOLD, BOLD_REVERSE, DIM, GRAY, GREEN, NEWLINE, RED, RESET};

// ── Layout constants ────────────────────────────────────────────────────

/// How often the idle menu checks for a notice pushed by the daemon.
const NOTICE_POLL: std::time::Duration = std::time::Duration::from_millis(100);

/// Number of non-item lines in the widget: breadcrumb + sep + sep + hint.
const CHROME_LINES: usize = 4;

/// Total lines occupied by the widget for a given item count.
fn total_lines(item_count: usize) -> usize {
    CHROME_LINES + visible_count(item_count)
}

/// Lines below the cursor item: remaining visible items + separator + hint.
fn lines_below_cursor(vis: usize, cursor_vis_pos: usize) -> usize {
    (vis - 1 - cursor_vis_pos) + 2 // remaining items + separator + hint
}

// ── Public types ────────────────────────────────────────────────────────

/// Callback type for handling menu exit events.
type MenuExitHandler<'a> = Option<&'a mut dyn FnMut(&str, Vec<MenuChange>) -> Option<Vec<MenuItem>>>;

/// Callback type for immediate per-item change notification (non-form-mode items).
/// Returns `true` if the change was saved successfully, `false` to revert.
type MenuChangeHandler<'a> = Option<&'a mut dyn FnMut(&MenuChange) -> bool>;

/// Callback invoked on entry and after an accepted toggle, to reload the current
/// menu level's items (e.g. derived status labels that depend on the change).
type MenuReloadHandler<'a> = Option<&'a mut dyn FnMut(&[String]) -> Option<Vec<MenuItem>>>;

/// A single menu item.
#[derive(Clone)]
pub enum MenuItem {
    /// Navigate into a child menu.
    Submenu {
        label: String,
        children: Vec<MenuItem>,
        handler: Option<String>,
        /// When true, TextInput items auto-enter edit on focus and Enter advances to next item.
        form_mode: bool,
        /// Custom label for the auto-appended submit button in form_mode.
        /// None falls back to `config.done`.
        submit_label: Option<String>,
        /// Show enabled state and schedule from the live child values.
        task_summary: bool,
    },
    /// Choose from a fixed set of options.
    Select {
        label: String,
        options: Vec<String>,
        selected: usize,
        /// When an option is selected in form_mode, fill sibling items with these values.
        /// `Vec<(option_name, Vec<(sibling_label, value)>)>`
        prefills: Vec<(String, Vec<(String, String)>)>,
    },
    /// Boolean toggle (Enter flips immediately).
    Toggle {
        label: String,
        value: bool,
    },
    /// Free-form text/number input.
    TextInput {
        label: String,
        value: String,
    },
    /// Action button (e.g. Confirm in form mode).
    Button {
        label: String,
        /// Render in red. Used for destructive actions like Delete.
        destructive: bool,
    },
    /// Non-interactive label for displaying descriptions or section notes.
    Label {
        label: String,
    },
}

impl MenuItem {
    fn label(&self) -> &str {
        match self {
            MenuItem::Submenu { label, .. }
            | MenuItem::Select { label, .. }
            | MenuItem::Toggle { label, .. }
            | MenuItem::TextInput { label, .. }
            | MenuItem::Button { label, .. }
            | MenuItem::Label { label, .. } => label,
        }
    }
}

/// Find the first interactive (non-Label) item index, starting from 0.
fn first_interactive(items: &[MenuItem]) -> usize {
    items.iter().position(|item| !matches!(item, MenuItem::Label { .. })).unwrap_or(0)
}

/// Find the next interactive (non-Label) item index in the given direction.
/// Returns `None` if no interactive item exists in that direction.
fn next_interactive(items: &[MenuItem], from: usize, forward: bool) -> Option<usize> {
    let mut i = from;
    loop {
        if forward {
            if i >= items.len() - 1 { return None; }
            i += 1;
        } else {
            if i == 0 { return None; }
            i -= 1;
        }
        if !matches!(items[i], MenuItem::Label { .. }) {
            return Some(i);
        }
    }
}

fn all_labels(items: &[MenuItem]) -> bool {
    !items.is_empty() && items.iter().all(|item| matches!(item, MenuItem::Label { .. }))
}

/// Next cursor position. Pure-Label menus scroll one item at a time so long
/// read-only lists remain navigable; mixed menus skip Label items.
fn next_cursor(items: &[MenuItem], from: usize, forward: bool) -> Option<usize> {
    if all_labels(items) {
        if forward {
            if from + 1 < items.len() { Some(from + 1) } else { None }
        } else if from > 0 {
            Some(from - 1)
        } else {
            None
        }
    } else {
        next_interactive(items, from, forward)
    }
}

/// Move the cursor and adjust the viewport offset for scrolling.
fn move_cursor(
    items: &[MenuItem],
    cursor: usize,
    scroll_offset: usize,
    forward: bool,
) -> Option<(usize, usize)> {
    let next = next_cursor(items, cursor, forward)?;
    let vis = visible_count(items.len());
    let mut new_scroll = scroll_offset;
    if next < new_scroll {
        new_scroll = next;
    } else if next >= new_scroll + vis {
        new_scroll = next - vis + 1;
    }
    Some((next, new_scroll))
}

/// Result returned when the widget exits.
pub enum MenuResult {
    /// User exited normally (ESC at top level). Contains all modified values.
    Done(Vec<MenuChange>),
    /// User pressed Ctrl-C. Discard all changes.
    Cancelled,
}

/// A single value change made during the menu session.
#[derive(Debug, Clone)]
pub struct MenuChange {
    /// Dot-separated path, e.g. "llm.default" or "shell.developer_mode".
    pub path: String,
    /// New value as a string representation.
    pub value: String,
}

// ── Rendering helpers ───────────────────────────────────────────────────

fn visible_count(total: usize) -> usize {
    total.min(MAX_VISIBLE)
}

fn select_display(options: &[String], value: &str) -> String {
    // User task models use an empty wire value for inheritance. Backend
    // names are literal, even if they match a translated menu option.
    if options.first().is_some_and(String::is_empty) {
        if value.is_empty() {
            crate::i18n::t("config.follow_task_default").to_string()
        } else {
            value.to_string()
        }
    } else {
        crate::i18n::translate_option(value)
    }
}

fn task_summary(children: &[MenuItem]) -> String {
    let mut fields = Vec::new();
    for child in children {
        match child {
            MenuItem::Toggle { value, .. } => {
                fields.push(crate::i18n::t(if *value { "on" } else { "off" }).to_owned());
            }
            MenuItem::Label { label } => fields.push(label.clone()),
            MenuItem::Select { options, selected, .. } if options.first().is_some_and(String::is_empty) => {
                if let Some(value) = options.get(*selected) {
                    fields.push(select_display(options, value));
                }
            }
            MenuItem::Submenu { children, .. } => {
                fields.push(children.iter().filter_map(|c| match c {
                    MenuItem::Toggle { label, value: true } => Some(label.as_str()),
                    _ => None,
                }).collect::<Vec<_>>().join(", "));
            }
            _ => {}
        }
    }
    fields.join("  ")
}

/// Render a menu item line. All values/indicators shown inline after label.
fn render_menu_item(item: &MenuItem, selected: bool, cols: u16) -> String {
    let indent = "  ";
    let label = item.label();

    // Inline suffix: value shown right after label
    let suffix = match item {
        MenuItem::Toggle { value, .. } => {
            if *value {
                format!(" {GREEN}{}{RESET}", crate::i18n::t("on"))
            } else {
                format!(" {GRAY}{}{RESET}", crate::i18n::t("off"))
            }
        }
        MenuItem::TextInput { value, .. } => {
            if value.is_empty() {
                format!(" {GRAY}{}{RESET}", crate::i18n::t("empty"))
            } else {
                format!(" {GRAY}\"{}\"{RESET}", value)
            }
        }
        MenuItem::Select { options, selected: idx, .. } => {
            let val = options
                .get(*idx)
                .map(|s| select_display(options, s))
                .unwrap_or_default();
            format!(" {GRAY}[{}]{RESET}", val)
        }
        MenuItem::Submenu { children, task_summary: true, .. } => {
            format!(" {GRAY}▸  {}{RESET}", task_summary(children))
        }
        MenuItem::Submenu { .. } => format!(" {GRAY}\u{25b8}{RESET}"),
        MenuItem::Button { .. } => String::new(),
        MenuItem::Label { .. } => String::new(),
    };

    // Label items render in dim gray, never highlighted. Collapse newlines
    // (e.g. multi-line TOML parse errors) then clamp to a single terminal line
    // so wrapping does not break row-based cleanup/redraw.
    if matches!(item, MenuItem::Label { .. }) {
        let available = (cols as usize).saturating_sub(indent.len());
        let collapsed = crate::display::collapse_newlines(label);
        let label = crate::display::truncate_cols(&collapsed, available);
        if item.label().contains('\x1b') {
            return format!("\r{indent}{}{RESET}\x1b[K", label);
        }
        return format!("\r{indent}{GRAY}{}{RESET}\x1b[K", label);
    }

    // Button items render without brackets, aligned with other items.
    // Destructive buttons render in red (flag is set by the daemon-side schema
    // via ConfigItemKind::Button { style: ButtonStyle::Destructive }).
    if let MenuItem::Button { destructive, .. } = item {
        if selected {
            if *destructive {
                return format!("\r{}{RED}\x1b[7m{}{RESET}\x1b[K", indent, label);
            }
            return format!("\r{}{BOLD_REVERSE}{}{RESET}\x1b[K", indent, label);
        } else {
            if *destructive {
                return format!("\r{}{RED}{}{RESET}\x1b[K", indent, label);
            }
            return format!("\r{}{}\x1b[K", indent, label);
        }
    }

    let room = (cols as usize).saturating_sub(indent.len());
    // Keep an on/off indicator visible even for long hostnames.
    let label_room = if matches!(item, MenuItem::Toggle { .. }) {
        room.saturating_sub(crate::display::display_width(&suffix))
    } else {
        room
    };
    let label = crate::display::truncate_cols(label, label_room);
    let remaining = room.saturating_sub(crate::display::display_width(&label));
    let suffix = if crate::display::display_width(&suffix) > remaining {
        format!("{}{RESET}", crate::display::truncate_cols(&suffix, remaining))
    } else {
        suffix
    };
    if selected {
        format!("\r{}{BOLD_REVERSE}{}{RESET}{}\x1b[K", indent, label, suffix)
    } else {
        format!("\r{}{}{}\x1b[K", indent, label, suffix)
    }
}

fn render_hint(remaining_below: usize, item: Option<&MenuItem>) -> String {
    use crate::i18n::{t, tf};
    let action = match item {
        None => t("confirm"),  // editing mode
        Some(MenuItem::Submenu { .. }) => t("open"),
        Some(MenuItem::Toggle { .. }) => t("toggle"),
        Some(MenuItem::Select { .. }) => t("select"),
        Some(MenuItem::TextInput { .. }) => t("edit"),
        Some(MenuItem::Button { .. }) => t("confirm"),
        Some(MenuItem::Label { .. }) => "",
    };
    let hint = match item {
        None => tf("hint.enter_confirm_esc_cancel", &[("action", action)]),
        Some(_) => tf("hint.menu_nav", &[("action", action)]),
    };
    if remaining_below > 0 {
        let more = tf("hint.more_below", &[("n", &remaining_below.to_string())]);
        format!(
            "\r{}{}  ({}){}\x1b[K",
            crate::display::DIM, hint, more, crate::display::RESET
        )
    } else {
        format!("\r{}{}{}\x1b[K", crate::display::DIM, hint, crate::display::RESET)
    }
}

/// Breadcrumb title line (with scroll-up indicator).
fn render_title(breadcrumb: &str, scroll_offset: usize, cols: u16) -> String {
    let room = if scroll_offset > 0 { cols.saturating_sub(15) } else { cols };
    let breadcrumb = crate::display::truncate_cols(breadcrumb, room as usize);
    if scroll_offset > 0 {
        format!(
            "\r{BOLD}{}{RESET} {DIM}(\u{25b2} {} more){RESET}\x1b[K",
            breadcrumb, scroll_offset
        )
    } else {
        format!("\r{BOLD}{}{RESET}\x1b[K", breadcrumb)
    }
}

/// Current title line of an active notice (issue #693), if any.
fn notice_line(notice: &Option<Notice>, cols: u16) -> Option<String> {
    notice.as_ref().and_then(|n| n.line(std::time::Instant::now(), cols))
}

/// Render the whole widget. `notice` replaces the breadcrumb title line
/// while a notice is shown.
fn render_full(
    breadcrumb: &str,
    items: &[MenuItem],
    cursor: usize,
    cols: u16,
    scroll_offset: usize,
    notice: Option<&str>,
) -> String {
    let vis = visible_count(items.len());
    let tl = total_lines(items.len());
    let mut out = String::new();

    // Push screen content up
    for _ in 0..tl {
        out.push_str(NEWLINE);
    }
    out.push_str(&format!("\x1b[{}A", tl));

    // Breadcrumb title, or the active notice in its place
    match notice {
        Some(line) => out.push_str(line),
        None => out.push_str(&render_title(breadcrumb, scroll_offset, cols)),
    }
    out.push_str(NEWLINE);

    // Top separator
    out.push_str(&common::render_separator(cols));
    out.push_str(NEWLINE);

    // Visible items
    let end = (scroll_offset + vis).min(items.len());
    for (i, item) in items.iter().enumerate().take(end).skip(scroll_offset) {
        out.push_str(&render_menu_item(item, i == cursor, cols));
        if i < end - 1 {
            out.push_str(NEWLINE);
        }
    }
    out.push_str(NEWLINE);

    // Bottom separator
    let remaining_below = items.len().saturating_sub(end);
    out.push_str(&common::render_separator(cols));
    out.push_str(NEWLINE);

    // Hint
    out.push_str(&render_hint(remaining_below, Some(&items[cursor])));

    out
}

fn render_cleanup(total_items: usize) -> String {
    let tl = total_lines(total_items);
    let up = tl - 1;
    format!("\x1b[{}A\r\x1b[J", up)
}

// ── Text editing (char-aware) ───────────────────────────────────────────

/// Render a text input line in edit mode.
/// Keeps the same layout as the menu item: `  {label} {value}` with value highlighted.
///
/// Uses display width (not byte length) so CJK / fullwidth labels and values
/// are measured in terminal columns - required for correct truncation when
/// the line would overflow `cols`.
fn render_edit_line(label: &str, text: &str, cols: u16) -> String {
    use crate::display::display_width;
    let indent = "  ";
    let prefix_cols = indent.len() + display_width(label) + 1; // "  " + label + " "
    let available = (cols as usize).saturating_sub(prefix_cols + 1);

    // Truncate from the left by dropping chars until the display width fits.
    let chars: Vec<char> = text.chars().collect();
    let total_width: usize = chars.iter().map(|c| char_width(*c)).sum();
    let display_text: String = if total_width > available {
        let mut dropped = 0usize;
        let mut start = 0usize;
        while start < chars.len() && total_width - dropped > available {
            dropped += char_width(chars[start]);
            start += 1;
        }
        chars[start..].iter().collect()
    } else {
        text.to_string()
    };

    use crate::display::{BG_BLACK, WHITE};
    // Dark background + bright text for edit mode (distinct from bold-inverse selected highlight)
    format!(
        "\r{}{} {}{}\x1b[48;5;236m\x1b[38;5;255m{}{RESET}\x1b[K",
        indent, label, BG_BLACK, WHITE, display_text,
    )
}

/// Display width of a single char (0 for control chars).
fn char_width(c: char) -> usize {
    use unicode_width::UnicodeWidthChar;
    c.width().unwrap_or(0)
}

/// Compute terminal column for the cursor within the edit line.
///
/// All offsets are in display columns, not bytes or chars, so CJK / fullwidth
/// characters (which occupy 2 columns each) land the cursor correctly.
fn edit_cursor_col(label: &str, text: &str, char_cursor: usize, cols: u16) -> usize {
    use crate::display::display_width;
    let prefix_cols = 2 + display_width(label) + 1; // "  " + label + " "
    let available = (cols as usize).saturating_sub(prefix_cols + 1);

    // Mirror render_edit_line's left-truncation, measured in display columns.
    let chars: Vec<char> = text.chars().collect();
    let total_width: usize = chars.iter().map(|c| char_width(*c)).sum();
    let mut display_offset = 0usize;
    if total_width > available {
        let mut dropped = 0usize;
        while display_offset < chars.len() && total_width - dropped > available {
            dropped += char_width(chars[display_offset]);
            display_offset += 1;
        }
    }

    // Cursor column = prefix + display width of visible text up to char_cursor.
    let start = display_offset.min(char_cursor);
    let visible_width: usize = chars[start..char_cursor].iter().map(|c| char_width(*c)).sum();
    prefix_cols + visible_width
}

/// Run inline text editor. Returns Some(new_value) on Enter, None on ESC/Ctrl-C.
///
/// Cursor starts at the hint line (bottom of widget). We:
/// 1. Update hint to "Enter confirm  ESC cancel"
/// 2. Move up to the edit line and redraw it with highlight
/// 3. Keep cursor on the edit line throughout editing
/// 4. On exit, move cursor back to the hint line
fn run_text_edit(
    label: &str,
    initial: &str,
    cursor_row_from_bottom: usize,
    cols: u16,
) -> Option<String> {
    let stdin_fd = std::io::stdin().as_raw_fd();
    let mut chars: Vec<char> = initial.chars().collect();
    let mut char_cursor = chars.len();
    let mut buf = [0u8; 4];
    let rfb = cursor_row_from_bottom;

    // -- Phase 1: Setup (cursor starts at hint line) --

    // Update hint line in place (cursor is already there)
    let hint = render_hint(0, None);
    common::write_stdout(b"\r");
    common::write_stdout(hint.as_bytes());

    // Move up to the edit line
    if rfb > 0 {
        common::write_stdout(format!("\x1b[{}A", rfb).as_bytes());
    }

    // Draw edit line content
    let text: String = chars.iter().collect();
    let line = render_edit_line(label, &text, cols);
    common::write_stdout(line.as_bytes());

    // Position cursor within the value
    let col = edit_cursor_col(label, &text, char_cursor, cols);
    common::write_stdout(format!("\r\x1b[{}C", col).as_bytes());

    // Show cursor
    common::write_stdout(b"\x1b[?25h");

    // -- Phase 2: Edit loop (cursor stays on edit line) --

    // Helper: redraw current line and reposition cursor (no vertical movement)
    let redraw_in_place = |chars: &[char], char_cursor: usize| {
        let text: String = chars.iter().collect();
        let line = render_edit_line(label, &text, cols);
        common::write_stdout(line.as_bytes());
        let col = edit_cursor_col(label, &text, char_cursor, cols);
        common::write_stdout(format!("\r\x1b[{}C", col).as_bytes());
    };

    // Helper: exit edit - move back to hint line, hide cursor
    let exit_edit = |rfb: usize| {
        if rfb > 0 {
            common::write_stdout(format!("\x1b[{}B", rfb).as_bytes());
        }
        common::write_stdout(b"\x1b[?25l");
    };

    while let Ok(n) = nix::unistd::read(stdin_fd, &mut buf) {
        if n == 0 { break; }

        match buf[0] {
            b'\r' | b'\n' => {
                exit_edit(rfb);
                return Some(chars.into_iter().collect());
            }
            0x03 => {
                exit_edit(rfb);
                return None;
            }
            0x1b => {
                // Arrow keys may arrive as a single 3-byte read (\x1b[A or \x1bOA),
                // so check buf first before reading more from stdin.
                // Support both CSI (\x1b[) and SS3 (\x1bO) cursor key encodings.
                let seq = if n >= 3 && (buf[1] == b'[' || buf[1] == b'O') {
                    Some([b'[', buf[2]])
                } else {
                    common::parse_esc_seq(stdin_fd)
                };
                if let Some(seq) = seq {
                    if seq[0] == b'[' {
                        match seq[1] {
                            b'D' if char_cursor > 0 => char_cursor -= 1,
                            b'C' if char_cursor < chars.len() => char_cursor += 1,
                            b'H' => char_cursor = 0,
                            b'F' => char_cursor = chars.len(),
                            _ => {}
                        }
                    }
                } else {
                    exit_edit(rfb);
                    return None;
                }
            }
            0x7f | 0x08 => {
                if char_cursor > 0 {
                    chars.remove(char_cursor - 1);
                    char_cursor -= 1;
                }
            }
            b if (0x20..0x80).contains(&b) => {
                for &byte in buf.iter().take(n) {
                    if (0x20..0x80).contains(&byte) {
                        chars.insert(char_cursor, byte as char);
                        char_cursor += 1;
                    }
                }
            }
            b if b >= 0x80 => {
                if let Ok(s) = std::str::from_utf8(&buf[..n]) {
                    for ch in s.chars() {
                        chars.insert(char_cursor, ch);
                        char_cursor += 1;
                    }
                }
            }
            _ => {}
        }

        redraw_in_place(&chars, char_cursor);
    }

    exit_edit(rfb);
    None
}

// ── Select sub-picker ───────────────────────────────────────────────────

/// Run a flat picker for Select items. Returns selected index or None.
fn run_select(title: &str, options: &[String], initial: usize) -> Option<usize> {
    let refs: Vec<&str> = options.iter().map(|s| s.as_str()).collect();
    super::picker::pick_one_at(title, &refs, initial)
}

// ── Navigation helpers ──────────────────────────────────────────────────

/// Navigation stack entry.
struct NavEntry {
    parent_index: usize,
    cursor: usize,
    scroll_offset: usize,
    /// Snapshot of form field values at entry time, restored on ESC.
    form_snapshot: Vec<FieldSnapshot>,
}

/// Snapshot of a single form field for restore-on-ESC.
enum FieldSnapshot {
    Toggle(bool),
    TextInput(String),
    Select(usize),
    Skip,
}

fn snapshot_fields(items: &[MenuItem]) -> Vec<FieldSnapshot> {
    items.iter().map(|item| match item {
        MenuItem::TextInput { value, .. } => FieldSnapshot::TextInput(value.clone()),
        MenuItem::Select { selected, .. } => FieldSnapshot::Select(*selected),
        MenuItem::Toggle { value, .. } => FieldSnapshot::Toggle(*value),
        _ => FieldSnapshot::Skip,
    }).collect()
}

fn restore_fields(items: &mut [MenuItem], snapshot: &[FieldSnapshot]) {
    for (item, snap) in items.iter_mut().zip(snapshot.iter()) {
        match (item, snap) {
            (MenuItem::TextInput { value, .. }, FieldSnapshot::TextInput(orig)) => *value = orig.clone(),
            (MenuItem::Select { selected, .. }, FieldSnapshot::Select(orig)) => *selected = *orig,
            (MenuItem::Toggle { value, .. }, FieldSnapshot::Toggle(orig)) => *value = *orig,
            _ => {}
        }
    }
}

// Save only changed host selections. An unmodified checkbox must not
// overwrite a concurrent edit made since the menu opened.
fn toggle_edits(items: &[MenuItem], original: &[FieldSnapshot], prefix: &str) -> Vec<MenuChange> {
    items.iter().zip(original).filter_map(|(item, before)| {
        match (item, before) {
            (MenuItem::Toggle { label, value }, FieldSnapshot::Toggle(old)) if old != value => {
                Some(MenuChange { path: format!("{prefix}.{label}"), value: value.to_string() })
            }
            _ => None,
        }
    }).collect()
}

// The server refreshes the entire tree on save. Reuse the parent menu only
// when each old index still names the same submenu in the refreshed tree.
fn same_parent(mut items: &[MenuItem], stack: &[NavEntry], breadcrumb: &[String]) -> bool {
    for (entry, name) in stack.iter().zip(breadcrumb.iter().skip(1)) {
        match items.get(entry.parent_index) {
            Some(MenuItem::Submenu { label, children, .. }) if label == name => items = children,
            _ => return false,
        }
    }
    true
}

/// Dispatch a non-form-mode change: call `on_change` if provided, otherwise
/// accumulate in `changes` for batch return on menu exit.
fn dispatch_change(
    change: MenuChange,
    in_form_mode: bool,
    changes: &mut Vec<MenuChange>,
    on_change: &mut MenuChangeHandler,
) -> bool {
    if in_form_mode {
        changes.push(change);
        true
    } else if let Some(ref mut cb) = on_change {
        cb(&change)
    } else {
        changes.push(change);
        true
    }
}

/// Handle TextInput edit: enters inline editor, applies result.
/// Returns (confirmed, change) - confirmed is true if user pressed Enter.
fn handle_text_edit(
    item: &mut MenuItem,
    breadcrumb_parts: &[String],
    row_from_bottom: usize,
    cols: u16,
) -> (bool, Option<MenuChange>) {
    let MenuItem::TextInput { label, value } = item else { return (false, None) };
    let label_clone = label.clone();
    let old_value = value.clone();

    let result = run_text_edit(&label_clone, &old_value, row_from_bottom, cols);
    match result {
        Some(new_val) => {
            *value = new_val.clone();
            let change = if new_val != old_value {
                let path = build_path(breadcrumb_parts, &label_clone);
                Some(MenuChange { path, value: new_val })
            } else {
                None
            };
            (true, change)
        }
        None => {
            *value = old_value;
            (false, None)
        }
    }
}

/// Rebuild `current_items` pointer by traversing nav_stack from root.
fn resolve_level<'a>(items: &'a mut [MenuItem], nav_stack: &[NavEntry]) -> &'a mut [MenuItem] {
    let mut level = items;
    for nav in nav_stack {
        level = match &mut level[nav.parent_index] {
            MenuItem::Submenu { children, .. } => children.as_mut_slice(),
            _ => unreachable!(),
        };
    }
    level
}

fn resolve_level_mut<'a>(
    items: &'a mut Vec<MenuItem>,
    nav_stack: &[NavEntry],
) -> &'a mut Vec<MenuItem> {
    let mut level = items;
    for nav in nav_stack {
        level = match &mut level[nav.parent_index] {
            MenuItem::Submenu { children, .. } => children,
            _ => unreachable!(),
        };
    }
    level
}

// ── Main menu loop ──────────────────────────────────────────────────────

/// Run the multi-level menu widget. Returns changes made or Cancelled.
///
/// `on_change`: if provided, called immediately for each non-form-mode item
/// change (Toggle/Select/TextInput) instead of accumulating them in the
/// returned `MenuResult::Done` vec. If `None`, changes are accumulated and
/// returned on exit (original batch behavior). Form-mode changes always
/// accumulate for the handler callback / Done button regardless.
pub fn run_menu(
    title: &str,
    items: &mut Vec<MenuItem>,
    mut on_handler_exit: MenuExitHandler,
    mut on_change: MenuChangeHandler,
    mut on_reload: MenuReloadHandler,
) -> MenuResult {
    if items.is_empty() {
        return MenuResult::Done(vec![]);
    }

    let cols = common::terminal_cols();
    let mut changes: Vec<MenuChange> = Vec::new();
    let mut nav_stack: Vec<NavEntry> = Vec::new();
    let mut breadcrumb_parts: Vec<String> = vec![title.to_string()];

    // Current level state - skip leading Label items
    let mut cursor: usize = first_interactive(items);
    let mut scroll_offset: usize = 0;

    // Notice in place of the title line (issue #693). The guard drops
    // anything posted before this menu opened and routes daemon notices
    // here while the menu is open.
    let _open_guard = menu_notice::MenuOpenGuard::new();
    let mut notice: Option<Notice> = None;

    // Hide cursor
    common::write_stdout(b"\x1b[?25l");

    // Initial render
    {
        let current_items = resolve_level(items.as_mut_slice(), &nav_stack);
        let bc = breadcrumb_parts.join(" > ");
        let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
        common::write_stdout(full.as_bytes());
    }

    let stdin_fd = std::io::stdin().as_raw_fd();
    let mut byte = [0u8; 3];

    let mut last_item_count = items.len();
    let mut needs_redraw = false;
    let mut pending_auto_edit = false; // form_mode: auto-enter text edit after redraw
    let mut auto_edit_advance = false; // true = advance cursor after auto-edit (Down/Enter), false = stay (Up)
    let mut form_auto_edit_active = true; // form_mode: when false, items require Enter to edit (disabled when cursor reaches Button)

    loop {
        // 1. Read handler name and form_mode FIRST (immutable borrow of items).
        let (current_handler, in_form_mode): (Option<String>, bool) = if !nav_stack.is_empty() {
            let last = nav_stack.last().unwrap();
            let mut node: &[MenuItem] = items.as_slice();
            for entry in &nav_stack[..nav_stack.len() - 1] {
                match &node[entry.parent_index] {
                    MenuItem::Submenu { children, .. } => node = children,
                    _ => break,
                }
            }
            match &node[last.parent_index] {
                MenuItem::Submenu { handler, form_mode, .. } => (
                    handler.clone(),
                    *form_mode,
                ),
                _ => (None, false),
            }
        } else {
            (None, false)
        };

        // 2. Re-derive current_items (mutable borrow of items).
        let current_items: &mut [MenuItem] = {
            let mut slice = items.as_mut_slice();
            for entry in &nav_stack {
                match &mut slice[entry.parent_index] {
                    MenuItem::Submenu { children, .. } => slice = children.as_mut_slice(),
                    _ => unreachable!(),
                }
            }
            slice
        };

        // 2b. Pick up a notice posted by a callback. A pending full redraw
        // below draws it; otherwise repaint the title line in place.
        if let Some((level, text)) = menu_notice::take_pending() {
            notice = Some(Notice::new(level, text));
            if !needs_redraw {
                repaint_title(&breadcrumb_parts.join(" > "), current_items.len(), scroll_offset, cols, &mut notice);
            }
        }

        // 3. Redraw if nav changed (push/pop/handler reset).
        if needs_redraw {
            needs_redraw = false;
            last_item_count = current_items.len();
            let bc = breadcrumb_parts.join(" > ");
            let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
            common::write_stdout(full.as_bytes());
        }

        // 3b. Form mode: auto-enter text edit after redraw
        if pending_auto_edit && in_form_mode && form_auto_edit_active {
            pending_auto_edit = false;
            if cursor < current_items.len() && matches!(current_items[cursor], MenuItem::TextInput { .. }) {
                let vis = visible_count(current_items.len());
                let cursor_vis_pos = cursor - scroll_offset;
                let rfb = lines_below_cursor(vis, cursor_vis_pos);
                let (confirmed, change) = handle_text_edit(
                    &mut current_items[cursor],
                    &breadcrumb_parts,
                    rfb,
                    cols,
                );
                if let Some(change) = change {
                    dispatch_change(change, in_form_mode, &mut changes, &mut on_change);
                }
                // After text edit returns, advance cursor only on confirm (not cancel)
                if confirmed && auto_edit_advance && cursor < current_items.len() - 1 {
                    cursor = next_interactive(current_items, cursor, true).unwrap_or(cursor);
                    if cursor >= scroll_offset + vis {
                        scroll_offset = cursor - vis + 1;
                    }
                    // Chain: if next item is also TextInput, set pending again
                    if matches!(current_items[cursor], MenuItem::Button { .. }) {
                        form_auto_edit_active = false;
                    }
                    if form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. }) {
                        pending_auto_edit = true;
                    }
                }
                // Redraw
                let bc = breadcrumb_parts.join(" > ");
                let tl = total_lines(current_items.len());
                common::write_stdout(format!("\x1b[{}A\r\x1b[J", tl - 1).as_bytes());
                let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
                common::write_stdout(full.as_bytes());
                last_item_count = current_items.len();
                continue;
            }
        }

        // Wait for input. Wake up for each animation frame of the shown
        // notice, and every NOTICE_POLL to pick up a notice pushed by the
        // daemon while no key is pressed.
        loop {
            let now = std::time::Instant::now();
            let frame_in = notice.as_ref().map(|n| n.next_change_in(now));
            let timeout = frame_in.map_or(NOTICE_POLL, |d| d.min(NOTICE_POLL));
            let mut pfd = libc::pollfd { fd: stdin_fd, events: libc::POLLIN, revents: 0 };
            let ms = timeout.as_millis().clamp(1, i32::MAX as u128) as i32;
            if unsafe { libc::poll(&mut pfd, 1, ms) } != 0 {
                break; // input ready (or poll error): read it below
            }
            if let Some((level, text)) = menu_notice::take_pending() {
                notice = Some(Notice::new(level, text));
                repaint_title(&breadcrumb_parts.join(" > "), current_items.len(), scroll_offset, cols, &mut notice);
            } else if frame_in.is_some_and(|d| d <= timeout) {
                repaint_title(&breadcrumb_parts.join(" > "), current_items.len(), scroll_offset, cols, &mut notice);
            }
        }

        let n = match nix::unistd::read(stdin_fd, &mut byte) {
            Ok(n) if n > 0 => n,
            _ => break,
        };

        match byte[0] {
            0x03 => {
                // Ctrl-C: quit entirely
                let cleanup = render_cleanup(last_item_count);
                common::write_stdout(cleanup.as_bytes());
                common::write_stdout(b"\x1b[?25h");
                return MenuResult::Cancelled;
            }
            0x1b => {
                // Arrow keys may arrive as a single 3-byte read (\x1b[A or \x1bOA),
                // so check buf first before reading more from stdin.
                // Support both CSI (\x1b[) and SS3 (\x1bO) cursor key encodings.
                let seq = if n >= 3 && (byte[1] == b'[' || byte[1] == b'O') {
                    Some([b'[', byte[2]])
                } else {
                    common::parse_esc_seq(stdin_fd)
                };
                if let Some(seq) = seq {
                    if seq[0] == b'[' {
                        let vis = visible_count(current_items.len());
                        match seq[1] {
                            b'A' if cursor > 0 => {
                                if let Some((next, new_scroll)) = move_cursor(current_items, cursor, scroll_offset, false) {
                                    let old_cursor = cursor;
                                    let old_scroll = scroll_offset;
                                    cursor = next;
                                    scroll_offset = new_scroll;
                                    if scroll_offset != old_scroll {
                                        let bc = breadcrumb_parts.join(" > ");
                                        full_redraw(&bc, current_items, cursor, cols, scroll_offset, vis, notice_line(&notice, cols).as_deref());
                                    } else {
                                        incremental_redraw(current_items, cursor, old_cursor, vis, scroll_offset, cols);
                                    }
                                    if in_form_mode && form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. }) {
                                        pending_auto_edit = true;
                                        auto_edit_advance = false;
                                    }
                                    if in_form_mode && matches!(current_items[cursor], MenuItem::Button { .. }) {
                                        form_auto_edit_active = false;
                                    }
                                }
                            }
                            b'B' if cursor < current_items.len().saturating_sub(1) => {
                                if let Some((next, new_scroll)) = move_cursor(current_items, cursor, scroll_offset, true) {
                                    let old_cursor = cursor;
                                    let old_scroll = scroll_offset;
                                    cursor = next;
                                    scroll_offset = new_scroll;
                                    if scroll_offset != old_scroll {
                                        let bc = breadcrumb_parts.join(" > ");
                                        full_redraw(&bc, current_items, cursor, cols, scroll_offset, vis, notice_line(&notice, cols).as_deref());
                                    } else {
                                        incremental_redraw(current_items, cursor, old_cursor, vis, scroll_offset, cols);
                                    }
                                    if in_form_mode && form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. }) {
                                        pending_auto_edit = true;
                                        auto_edit_advance = true;
                                    }
                                    if in_form_mode && matches!(current_items[cursor], MenuItem::Button { .. }) {
                                        form_auto_edit_active = false;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                } else {
                    // Bare ESC: go back one level or exit
                    if nav_stack.is_empty() {
                        let cleanup = render_cleanup(last_item_count);
                        common::write_stdout(cleanup.as_bytes());
                        common::write_stdout(b"\x1b[?25h");
                        return MenuResult::Done(changes);
                    }

                    // Handler detection: when leaving a handler submenu, call the callback
                    let mut already_cleaned_up = false;
                    if let Some(ref handler_name) = current_handler {
                        if let Some(ref mut callback) = on_handler_exit {
                            let handler_prefix = breadcrumb_parts[1..].join(".");
                            let handler_changes: Vec<MenuChange> = changes.iter()
                                .filter(|c| c.path.starts_with(&handler_prefix))
                                .cloned()
                                .collect();

                            // Remove handler changes from main changes vec
                            changes.retain(|c| !c.path.starts_with(&handler_prefix));

                            // Host selection is a batch edit. ESC cancels it, Done saves it.
                            if handler_name != "task_targets" && !handler_changes.is_empty() {
                                // Clean up widget BEFORE calling callback so any
                                // stdout output from the callback (e.g. error messages)
                                // doesn't shift the cursor and break cleanup (#469).
                                let cleanup = render_cleanup(last_item_count);
                                common::write_stdout(cleanup.as_bytes());

                                if let Some(new_items) = callback(handler_name, handler_changes) {
                                    common::write_stdout(b"\x1b[J"); // clear any callback output
                                    *items = new_items;
                                    nav_stack.clear();
                                    breadcrumb_parts.truncate(1);
                                    cursor = first_interactive(items);
                                    scroll_offset = 0;
                                    form_auto_edit_active = true;
                                    needs_redraw = true;
                                    continue;
                                }

                                // Handler error: clear any callback output
                                common::write_stdout(b"\x1b[J");
                                already_cleaned_up = true;
                            }
                        }
                    }

                    // Restore form fields from snapshot (preserves edit form
                    // prefills while resetting add form partial input).
                    let entry = nav_stack.pop().unwrap();
                    if !entry.form_snapshot.is_empty() {
                        restore_fields(current_items, &entry.form_snapshot);
                    }
                    cursor = entry.cursor;
                    scroll_offset = entry.scroll_offset;
                    breadcrumb_parts.pop();
                    if !already_cleaned_up {
                        let cleanup = render_cleanup(last_item_count);
                        common::write_stdout(cleanup.as_bytes());
                    }
                    needs_redraw = true;
                    continue;
                }
            }
            b'\r' | b'\n' => {
                let vis = visible_count(current_items.len());
                let cursor_vis_pos = cursor - scroll_offset;
                let row_from_bottom = lines_below_cursor(vis, cursor_vis_pos);
                let mut pending_reload: Option<Vec<MenuItem>> = None;

                match &mut current_items[cursor] {
                    MenuItem::Submenu { label, children, form_mode, submit_label, .. } => {
                        if !*form_mode {
                            if let Some(reload) = &mut on_reload {
                                let mut path = breadcrumb_parts.clone();
                                path.push(label.clone());
                                if let Some(fresh) = reload(&path) {
                                    *children = fresh;
                                }
                            }
                        }
                        if children.is_empty() {
                            continue;
                        }
                        // Auto-append submit button for form_mode submenus.
                        // Use custom submit_label if provided, else default to config.done.
                        if *form_mode {
                            let done_label = submit_label.clone()
                                .unwrap_or_else(|| crate::i18n::t("config.done").to_string());
                            if !children.iter().any(|c| matches!(c, MenuItem::Button { label, .. } if *label == done_label)) {
                                children.push(MenuItem::Button { label: done_label, destructive: false });
                            }
                        }
                        let label_clone = label.clone();
                        let entering_form = *form_mode;
                        let snapshot = if entering_form { snapshot_fields(children) } else { vec![] };
                        // Edit forms have pre-populated TextInputs - don't auto-edit.
                        let has_prefilled = children.iter().any(|c| matches!(c, MenuItem::TextInput { value, .. } if !value.is_empty()));

                        let cleanup = render_cleanup(last_item_count);
                        common::write_stdout(cleanup.as_bytes());

                        nav_stack.push(NavEntry {
                            parent_index: cursor,
                            cursor,
                            scroll_offset,
                            form_snapshot: snapshot,
                        });
                        breadcrumb_parts.push(label_clone);

                        cursor = first_interactive(children);
                        scroll_offset = 0;
                        needs_redraw = true;
                        pending_auto_edit = entering_form && !has_prefilled;
                        auto_edit_advance = true;
                        form_auto_edit_active = !has_prefilled;
                        continue;
                    }
                    MenuItem::Toggle { label, value } => {
                        *value = !*value;
                        let path = build_path(&breadcrumb_parts, label);
                        let change = MenuChange {
                            path,
                            value: value.to_string(),
                        };
                        let accepted = dispatch_change(change, in_form_mode, &mut changes, &mut on_change);
                        if !accepted {
                            *value = !*value;
                        }
                        if accepted && !in_form_mode {
                            if let Some(ref mut reload) = on_reload {
                                if let Some(new_items) = reload(&breadcrumb_parts) {
                                    pending_reload = Some(new_items);
                                }
                            }
                        }

                        if pending_reload.is_some() {
                            // Current level will be replaced and redrawn below.
                        } else if in_form_mode && cursor < current_items.len() - 1 {
                            // Form mode: advance to next interactive item
                            cursor = next_interactive(current_items, cursor, true).unwrap_or(cursor);
                            if cursor >= scroll_offset + vis {
                                scroll_offset = cursor - vis + 1;
                            }
                            if matches!(current_items[cursor], MenuItem::Button { .. }) {
                                form_auto_edit_active = false;
                            }
                            pending_auto_edit = form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. });
                            auto_edit_advance = true;
                            let bc = breadcrumb_parts.join(" > ");
                            let tl = total_lines(current_items.len());
                            common::write_stdout(format!("\x1b[{}A\r\x1b[J", tl - 1).as_bytes());
                            let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
                            common::write_stdout(full.as_bytes());
                        } else {
                            // Normal mode: redraw just the current item (also when
                            // the callback rejected the change: callbacks report
                            // errors through menu_notice, not stdout, #693)
                            common::write_stdout(format!("\x1b[{}A", row_from_bottom).as_bytes());
                            let line = render_menu_item(&current_items[cursor], true, cols);
                            common::write_stdout(line.as_bytes());
                            common::write_stdout(format!("\x1b[{}B", row_from_bottom).as_bytes());
                        }
                    }
                    MenuItem::Select { label, options, selected, prefills } => {
                        let label_clone = label.clone();
                        let options_clone = options.clone();
                        let prefills_clone = prefills.clone();
                        let old_selected = *selected;

                        let cleanup = render_cleanup(last_item_count);
                        common::write_stdout(cleanup.as_bytes());

                        let select_title = format!("{} > {}", breadcrumb_parts.join(" > "), label_clone);
                        let mut prefill_applied = false;
                        // Picker shows translated option labels; the index it
                        // returns still refers to the original English options
                        // array so storage and matching stay locale-independent.
                        let display_options: Vec<String> = options_clone
                            .iter()
                            .map(|s| select_display(&options_clone, s))
                            .collect();
                        if let Some(idx) = run_select(&select_title, &display_options, old_selected) {
                            *selected = idx;
                            if idx != old_selected {
                                let path = build_path(&breadcrumb_parts, &label_clone);
                                let change = MenuChange {
                                    path,
                                    value: options_clone[idx].clone(),
                                };
                                if !dispatch_change(change, in_form_mode, &mut changes, &mut on_change) {
                                    *selected = old_selected;
                                }
                            }

                            // Apply prefills to sibling items
                            if !prefills_clone.is_empty() {
                                let selected_option = &options_clone[idx];
                                if let Some((_, fields)) = prefills_clone.iter().find(|(name, _)| name == selected_option) {
                                    for (sibling_label, value) in fields {
                                        for item in current_items.iter_mut() {
                                            match item {
                                                MenuItem::TextInput { label: l, value: v } if l == sibling_label => {
                                                    *v = value.clone();
                                                }
                                                MenuItem::Select { label: l, options: opts, selected: sel, .. } if l == sibling_label => {
                                                    if value.contains(',') {
                                                        // Comma-separated: replace options list
                                                        *opts = value.split(',').map(|s| s.to_string()).collect();
                                                        *sel = 0;
                                                    } else if let Some(pos) = opts.iter().position(|o| o == value) {
                                                        *sel = pos;
                                                    }
                                                }
                                                _ => {}
                                            }
                                        }
                                    }
                                    // Disable auto-edit so user can review prefilled fields
                                    form_auto_edit_active = false;
                                    prefill_applied = true;
                                }
                            }
                        }

                        if prefill_applied {
                            // Prefill applied: don't auto-advance, let user review filled fields
                        } else if in_form_mode && cursor < current_items.len() - 1 {
                            cursor = next_interactive(current_items, cursor, true).unwrap_or(cursor);
                            if cursor >= scroll_offset + vis {
                                scroll_offset = cursor - vis + 1;
                            }
                            if matches!(current_items[cursor], MenuItem::Button { .. }) {
                                form_auto_edit_active = false;
                            }
                            pending_auto_edit = form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. });
                            auto_edit_advance = true;
                        }

                        let bc = breadcrumb_parts.join(" > ");
                        let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
                        common::write_stdout(full.as_bytes());
                    }
                    MenuItem::TextInput { .. } => {
                        let old_text = match &current_items[cursor] {
                            MenuItem::TextInput { value, .. } => value.clone(),
                            _ => unreachable!(),
                        };
                        let (confirmed, change) = handle_text_edit(
                            &mut current_items[cursor],
                            &breadcrumb_parts,
                            row_from_bottom,
                            cols,
                        );
                        if let Some(change) = change {
                            if !dispatch_change(change, in_form_mode, &mut changes, &mut on_change) {
                                if let MenuItem::TextInput { value, .. } = &mut current_items[cursor] {
                                    *value = old_text;
                                }
                            }
                        }
                        if confirmed && in_form_mode && cursor < current_items.len() - 1 {
                            cursor = next_interactive(current_items, cursor, true).unwrap_or(cursor);
                            if cursor >= scroll_offset + vis {
                                scroll_offset = cursor - vis + 1;
                            }
                            if matches!(current_items[cursor], MenuItem::Button { .. }) {
                                form_auto_edit_active = false;
                            }
                            pending_auto_edit = form_auto_edit_active && matches!(current_items[cursor], MenuItem::TextInput { .. });
                            auto_edit_advance = true;
                        }

                        // Full redraw to restore hint and clean up
                        let bc = breadcrumb_parts.join(" > ");
                        let tl = total_lines(current_items.len());
                        common::write_stdout(format!("\x1b[{}A\r\x1b[J", tl - 1).as_bytes());
                        let full = render_full(&bc, current_items, cursor, cols, scroll_offset, notice_line(&notice, cols).as_deref());
                        common::write_stdout(full.as_bytes());
                    }
                    MenuItem::Label { .. } => {
                        // Non-interactive - do nothing
                    }
                    MenuItem::Button { label: btn_label, .. } => {
                        let btn_label = btn_label.clone();
                        // Button confirm: trigger handler and pop level
                        if let Some(ref handler_name) = current_handler {
                            if let Some(ref mut callback) = on_handler_exit {
                                let handler_prefix = breadcrumb_parts[1..].join(".");
                                if handler_name == "task_targets" {
                                    let entry = nav_stack.last().unwrap();
                                    let edits = toggle_edits(current_items, &entry.form_snapshot, &handler_prefix);
                                    changes.retain(|c| !c.path.starts_with(&handler_prefix));
                                    if !edits.is_empty() {
                                        let Some(refreshed) = callback(handler_name, edits) else {
                                            // Keep the draft open for correction or cancellation.
                                            continue;
                                        };
                                        *items = refreshed;
                                    }
                                    common::write_stdout(render_cleanup(last_item_count).as_bytes());
                                    let entry = nav_stack.pop().unwrap();
                                    breadcrumb_parts.pop();
                                    if same_parent(items, &nav_stack, &breadcrumb_parts) {
                                        cursor = entry.cursor;
                                        scroll_offset = entry.scroll_offset;
                                    } else {
                                        nav_stack.clear();
                                        breadcrumb_parts.truncate(1);
                                        cursor = first_interactive(items);
                                        scroll_offset = 0;
                                    }
                                    form_auto_edit_active = true;
                                    needs_redraw = true;
                                    continue;
                                }
                                // Collect current item values directly (not from changes)
                                // so that default/unchanged Select values are included.
                                let mut handler_changes: Vec<MenuChange> = current_items.iter()
                                    .filter_map(|item| {
                                        let (label, value) = match item {
                                            MenuItem::TextInput { label, value } => (label.clone(), value.clone()),
                                            MenuItem::Select { label, options, selected, .. } => (label.clone(), options[*selected].clone()),
                                            MenuItem::Toggle { label, value } => (label.clone(), value.to_string()),
                                            _ => return None,
                                        };
                                        Some(MenuChange {
                                            path: format!("{}.{}", handler_prefix, label),
                                            value,
                                        })
                                    })
                                    .collect();
                                // Include the pressed button itself as a change with value "true"
                                handler_changes.push(MenuChange {
                                    path: format!("{}.{}", handler_prefix, btn_label),
                                    value: "true".to_string(),
                                });
                                changes.retain(|c| !c.path.starts_with(&handler_prefix));
                                if !handler_changes.is_empty() {
                                    if let Some(new_items) = callback(handler_name, handler_changes) {
                                        *items = new_items;
                                        nav_stack.clear();
                                        breadcrumb_parts.truncate(1);
                                        cursor = first_interactive(items);
                                        scroll_offset = 0;
                                        form_auto_edit_active = true;
                                        let cleanup = render_cleanup(last_item_count);
                                        common::write_stdout(cleanup.as_bytes());
                                        needs_redraw = true;
                                        continue;
                                    }
                                }
                            }
                        }

                        // Callback returned None or no handler: reset form fields
                        for item in current_items.iter_mut() {
                            match item {
                                MenuItem::TextInput { value, .. } => *value = String::new(),
                                MenuItem::Select { selected, .. } => *selected = 0,
                                _ => {}
                            }
                        }

                        if nav_stack.is_empty() {
                            let cleanup = render_cleanup(last_item_count);
                            common::write_stdout(cleanup.as_bytes());
                            common::write_stdout(b"\x1b[?25h");
                            return MenuResult::Done(changes);
                        }

                        // Normal pop
                        let entry = nav_stack.pop().unwrap();
                        cursor = entry.cursor;
                        scroll_offset = entry.scroll_offset;
                        breadcrumb_parts.pop();
                        form_auto_edit_active = true;
                        let cleanup = render_cleanup(last_item_count);
                        common::write_stdout(cleanup.as_bytes());
                        needs_redraw = true;
                        continue;
                    }
                }

                if let Some(new_items) = pending_reload.take() {
                    let cleanup = render_cleanup(last_item_count);
                    common::write_stdout(cleanup.as_bytes());
                    let level = resolve_level_mut(items, &nav_stack);
                    *level = new_items;
                    cursor = first_interactive(level);
                    scroll_offset = 0;
                    last_item_count = level.len();
                    let bc = breadcrumb_parts.join(" > ");
                    let full = render_full(
                        &bc,
                        level,
                        cursor,
                        cols,
                        scroll_offset,
                        notice_line(&notice, cols).as_deref(),
                    );
                    common::write_stdout(full.as_bytes());
                    continue;
                }
            }
            _ => {}
        }

        // Update last_item_count for next iteration
        last_item_count = current_items.len();
    }

    let cleanup = render_cleanup(last_item_count);
    common::write_stdout(cleanup.as_bytes());
    common::write_stdout(b"\x1b[?25h");

    // Deduplicate: keep only the last change for each path (#411)
    let mut seen = std::collections::HashSet::new();
    let mut deduped = Vec::new();
    for change in changes.into_iter().rev() {
        if seen.insert(change.path.clone()) {
            deduped.push(change);
        }
    }
    deduped.reverse();
    MenuResult::Done(deduped)
}

/// Full redraw: move up, clear, re-render.
#[allow(clippy::too_many_arguments)]
fn full_redraw(
    breadcrumb: &str,
    items: &[MenuItem],
    cursor: usize,
    cols: u16,
    scroll_offset: usize,
    vis: usize,
    notice: Option<&str>,
) {
    let tl = CHROME_LINES + vis;
    common::write_stdout(format!("\x1b[{}A\r\x1b[J", tl - 1).as_bytes());
    let full = render_full(breadcrumb, items, cursor, cols, scroll_offset, notice);
    common::write_stdout(full.as_bytes());
}

/// Repaint only the title line with the notice's current frame, or the
/// breadcrumb once the notice has finished (which also clears `notice`).
/// The cursor sits on the hint line before and after.
fn repaint_title(
    breadcrumb: &str,
    item_count: usize,
    scroll_offset: usize,
    cols: u16,
    notice: &mut Option<Notice>,
) {
    let line = match notice_line(notice, cols) {
        Some(line) => line,
        None => {
            *notice = None;
            render_title(breadcrumb, scroll_offset, cols)
        }
    };
    let up = total_lines(item_count) - 1;
    common::write_stdout(format!("\x1b[{}A{}\x1b[{}B", up, line, up).as_bytes());
}

/// Incremental redraw: update only the old and new cursor lines.
fn incremental_redraw(
    items: &[MenuItem],
    new_cursor: usize,
    old_cursor: usize,
    vis: usize,
    scroll_offset: usize,
    cols: u16,
) {
    let old_vis_pos = old_cursor - scroll_offset;
    let up_to_old = lines_below_cursor(vis, old_vis_pos);
    common::write_stdout(format!("\x1b[{}A", up_to_old).as_bytes());
    let line = render_menu_item(&items[old_cursor], false, cols);
    common::write_stdout(line.as_bytes());

    // Cursor may skip over Label items, so compute the actual distance.
    let delta = old_cursor.abs_diff(new_cursor);
    if new_cursor < old_cursor {
        common::write_stdout(format!("\x1b[{}A", delta).as_bytes());
    } else {
        common::write_stdout(format!("\x1b[{}B", delta).as_bytes());
    }
    let line = render_menu_item(&items[new_cursor], true, cols);
    common::write_stdout(line.as_bytes());

    let new_vis_pos = new_cursor - scroll_offset;
    let down = lines_below_cursor(vis, new_vis_pos);
    // Move down to hint line (skip separator) and update hint
    common::write_stdout(format!("\x1b[{}B", down).as_bytes());
    let remaining = items.len().saturating_sub(scroll_offset + vis);
    let hint = render_hint(remaining, Some(&items[new_cursor]));
    common::write_stdout(hint.as_bytes());
}

/// Build dot-separated path from breadcrumb parts and current label.
fn build_path(breadcrumb: &[String], label: &str) -> String {
    let mut parts: Vec<&str> = breadcrumb.iter().skip(1).map(|s| s.as_str()).collect();
    parts.push(label);
    parts.join(".")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn task_target_form_saves_only_deltas_and_cancel_restores_toggles() {
        let mut rows = vec![
            MenuItem::Toggle { label: "alice@a".into(), value: true },
            MenuItem::Toggle { label: "bob@b".into(), value: false },
            MenuItem::Toggle { label: "me@c (offline)".into(), value: true },
        ];
        let before = snapshot_fields(&rows);
        for row in &mut rows[..2] {
            let MenuItem::Toggle { value, .. } = row else { panic!() };
            *value = !*value;
        }
        let edits = toggle_edits(&rows, &before, "task.hosts");
        assert_eq!(edits.len(), 2);
        assert_eq!(edits[0].path, "task.hosts.alice@a");
        assert_eq!(edits[0].value, "false");
        assert_eq!(edits[1].value, "true");
        restore_fields(&mut rows, &before);
        assert!(toggle_edits(&rows, &before, "task.hosts").is_empty());
    }

    #[test]
    fn task_summary_uses_current_values_and_fits_the_terminal() {
        let task = MenuItem::Submenu {
            label: "check".into(), handler: None, form_mode: false, submit_label: None,
            task_summary: true,
            children: vec![
                MenuItem::Toggle { label: "Enabled".into(), value: true },
                MenuItem::Label { label: "0 0 * * * *".into() },
                MenuItem::Select {
                    label: crate::i18n::t("config.model").into(), selected: 1,
                    options: vec![String::new(), "fast".into()], prefills: vec![],
                },
            ],
        };
        let line = common::strip_ansi(&render_menu_item(&task, true, 80));
        assert!(line.contains("check") && line.contains("0 0 * * * *") && line.contains("fast"));
        let small = common::strip_ansi(&render_menu_item(&task, true, 20));
        assert!(crate::display::display_width(small.trim()) <= 20);
    }

    #[test]
    fn test_build_path() {
        let bc = vec!["Config".to_string(), "LLM".to_string()];
        assert_eq!(build_path(&bc, "default"), "LLM.default");

        let bc = vec!["Config".to_string()];
        assert_eq!(build_path(&bc, "proxy"), "proxy");
    }

    #[test]
    fn test_menu_item_label() {
        let item = MenuItem::Toggle {
            label: "enabled".to_string(),
            value: true,
        };
        assert_eq!(item.label(), "enabled");

        let item = MenuItem::Submenu {
            label: "LLM".to_string(),
            children: vec![],
            handler: None,
            form_mode: false,
            submit_label: None,
            task_summary: false,
        };
        assert_eq!(item.label(), "LLM");
    }

    #[test]
    fn test_render_menu_item_submenu() {
        let item = MenuItem::Submenu {
            label: "LLM".to_string(),
            children: vec![],
            handler: None,
            form_mode: false,
            submit_label: None,
            task_summary: false,
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("LLM \u{25b8}"));
    }

    #[test]
    fn test_render_menu_item_toggle_on() {
        crate::i18n::init("en");
        let item = MenuItem::Toggle {
            label: "Enabled".to_string(),
            value: true,
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("Enabled"));
        assert!(text.contains("[ON]"));
    }

    #[test]
    fn test_render_menu_item_toggle_off() {
        crate::i18n::init("en");
        let item = MenuItem::Toggle {
            label: "Enabled".to_string(),
            value: false,
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("[OFF]"));
    }

    #[test]
    fn test_render_menu_item_select() {
        let item = MenuItem::Select {
            label: "Backend".to_string(),
            options: vec!["claude".to_string(), "openai".to_string()],
            selected: 0,
            prefills: vec![],
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("Backend [claude]"));
    }

    #[test]
    fn test_render_menu_item_text_input() {
        let item = MenuItem::TextInput {
            label: "Proxy".to_string(),
            value: "http://proxy:8080".to_string(),
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("Proxy \"http://proxy:8080\""));
    }

    #[test]
    fn test_render_menu_item_text_input_empty() {
        crate::i18n::init("en");
        let item = MenuItem::TextInput {
            label: "Proxy".to_string(),
            value: String::new(),
        };
        let line = render_menu_item(&item, false, 80);
        let text = common::strip_ansi(&line);
        assert!(text.contains("Proxy"));
        assert!(text.contains("(empty)"));
    }

    #[test]
    fn test_render_hint_toggle() {
        crate::i18n::init("en");
        let item = MenuItem::Toggle { label: "X".to_string(), value: true };
        let hint = render_hint(0, Some(&item));
        assert!(hint.contains("move"));
        assert!(hint.contains("toggle"));
        assert!(hint.contains("back"));
    }

    #[test]
    fn test_render_hint_submenu() {
        crate::i18n::init("en");
        let item = MenuItem::Submenu { label: "X".to_string(), children: vec![], handler: None, form_mode: false, submit_label: None, task_summary: false };
        let hint = render_hint(0, Some(&item));
        assert!(hint.contains("open"));
    }

    #[test]
    fn test_render_hint_select() {
        crate::i18n::init("en");
        let item = MenuItem::Select { label: "X".to_string(), options: vec![], selected: 0, prefills: vec![] };
        let hint = render_hint(0, Some(&item));
        assert!(hint.contains("select"));
    }

    #[test]
    fn test_render_hint_text_input() {
        crate::i18n::init("en");
        let item = MenuItem::TextInput { label: "X".to_string(), value: String::new() };
        let hint = render_hint(0, Some(&item));
        assert!(hint.contains("edit"));
    }

    #[test]
    fn test_render_hint_editing() {
        crate::i18n::init("en");
        let hint = render_hint(0, None);
        assert!(hint.contains("confirm"));
        assert!(hint.contains("cancel"));
        assert!(!hint.contains("move"));
    }

    #[test]
    fn test_render_hint_with_scroll() {
        crate::i18n::init("en");
        let item = MenuItem::Toggle { label: "X".to_string(), value: true };
        let hint = render_hint(5, Some(&item));
        assert!(hint.contains("5 more"));
    }

    #[test]
    fn test_render_full_basic() {
        let items = vec![
            MenuItem::Toggle {
                label: "Enabled".to_string(),
                value: true,
            },
            MenuItem::Submenu {
                label: "LLM".to_string(),
                children: vec![],
                handler: None,
                form_mode: false,
                submit_label: None,
                task_summary: false,
            },
        ];
        let output = render_full("Config", &items, 0, 60, 0, None);
        let text = common::strip_ansi(&output);
        assert!(text.contains("Config"));
        assert!(text.contains("Enabled"));
        assert!(text.contains("LLM"));
    }

    #[test]
    fn test_render_full_notice_replaces_title() {
        let items = vec![MenuItem::Toggle { label: "Enabled".to_string(), value: true }];
        let output = render_full("Config > LLM", &items, 0, 60, 0, Some("\rNOTICE TEXT\x1b[K"));
        let text = common::strip_ansi(&output);
        assert!(text.contains("NOTICE TEXT"));
        assert!(!text.contains("Config > LLM"), "notice takes the title line");
        assert!(text.contains("Enabled"));
        // Same number of lines either way, so cursor math is unchanged.
        let plain = render_full("Config > LLM", &items, 0, 60, 0, None);
        assert_eq!(output.matches(NEWLINE).count(), plain.matches(NEWLINE).count());
    }

    #[test]
    fn test_empty_menu_returns_done() {
        let result = run_menu("Empty", &mut vec![], None, None, None);
        match result {
            MenuResult::Done(changes) => assert!(changes.is_empty()),
            MenuResult::Cancelled => panic!("Expected Done"),
        }
    }

    #[test]
    fn test_total_lines() {
        assert_eq!(total_lines(3), 7);  // 4 chrome + 3 items
        assert_eq!(total_lines(15), 14); // 4 chrome + 10 (capped)
    }

    #[test]
    fn test_lines_below_cursor() {
        // 5 visible items, cursor at position 2 (3rd item): 2 remaining + 2 (sep+hint) = 4
        assert_eq!(lines_below_cursor(5, 2), 4);
        // cursor at last item: 0 remaining + 2 = 2
        assert_eq!(lines_below_cursor(5, 4), 2);
    }

    #[test]
    fn test_edit_cursor_col() {
        // layout: "  Proxy hello" - indent(2) + label(5) + space(1) + text
        // cursor at end of "hello" (pos 5)
        let col = edit_cursor_col("Proxy", "hello", 5, 40);
        // 2 + 5 + 1 + 5 = 13
        assert_eq!(col, 13);

        // cursor at start of text (pos 0)
        let col = edit_cursor_col("Proxy", "hello", 0, 40);
        // 2 + 5 + 1 + 0 = 8
        assert_eq!(col, 8);
    }

    /// Regression test for issue #549: CJK label caused the cursor to land
    /// past the end of the value because `label.len()` (bytes) was used
    /// instead of display width.
    #[test]
    fn test_edit_cursor_col_cjk_label() {
        // "模型" = 2 chars, 6 UTF-8 bytes, 4 display columns.
        // Layout: "  模型 deepseek-v4-pro"
        // Expected: indent(2) + label_cols(4) + space(1) + text_cols(15) = 22
        let col = edit_cursor_col("模型", "deepseek-v4-pro", 15, 80);
        assert_eq!(col, 22);

        // Cursor at start of text
        let col = edit_cursor_col("模型", "deepseek-v4-pro", 0, 80);
        // 2 + 4 + 1 = 7
        assert_eq!(col, 7);
    }

    /// CJK characters in the value itself must also be measured in display
    /// columns, not char count.
    #[test]
    fn test_edit_cursor_col_cjk_value() {
        // label "Name" (ASCII, 4 cols); value "你好world" (2 CJK + 5 ASCII = 9 cols, 7 chars).
        // Cursor after "你好wo" (char 4 → 2+2+1+1 = 6 display cols).
        // Expected: indent(2) + 4 + space(1) + 6 = 13
        let col = edit_cursor_col("Name", "你好world", 4, 80);
        assert_eq!(col, 13);

        // Cursor at end of value (char 7 → 9 display cols).
        // Expected: 2 + 4 + 1 + 9 = 16
        let col = edit_cursor_col("Name", "你好world", 7, 80);
        assert_eq!(col, 16);
    }

    /// Left-truncation when the full line would exceed `cols` must also be
    /// measured in display columns.
    #[test]
    fn test_edit_cursor_col_truncation() {
        // cols=15, label "X" (1 col). prefix = 2+1+1 = 4, available = 15-4-1 = 10.
        // text = "0123456789abcdef" (16 ASCII chars, 16 cols). Left-truncate to last 10.
        // With cursor at end (char 16), visible portion is chars[6..16] = "6789abcdef" → 10 cols.
        // Expected column: prefix(4) + 10 = 14.
        let col = edit_cursor_col("X", "0123456789abcdef", 16, 15);
        assert_eq!(col, 14);
    }

    #[test]
    fn test_label_only_menu_scrolls_through_eleven_items() {
        let items: Vec<MenuItem> = (0..11)
            .map(|i| MenuItem::Label { label: format!("host {i}") })
            .collect();
        let vis = visible_count(items.len());
        assert_eq!(vis, 10);

        let mut cursor = first_interactive(&items);
        let mut scroll = 0usize;
        assert_eq!(cursor, 0);

        // Move down to the 11th item; the viewport must scroll to reveal it.
        for _ in 0..10 {
            let (next_cursor, next_scroll) =
                move_cursor(&items, cursor, scroll, true).expect("down");
            cursor = next_cursor;
            scroll = next_scroll;
        }
        assert_eq!(cursor, 10);
        assert_eq!(scroll, 11 - vis);
        assert!(move_cursor(&items, cursor, scroll, true).is_none());

        // Move back up to the first item; viewport returns to the top.
        while cursor > 0 {
            let (next_cursor, next_scroll) =
                move_cursor(&items, cursor, scroll, false).expect("up");
            cursor = next_cursor;
            scroll = next_scroll;
        }
        assert_eq!(cursor, 0);
        assert_eq!(scroll, 0);
        assert!(move_cursor(&items, cursor, scroll, false).is_none());
    }

    #[test]
    fn test_mixed_menu_skips_labels() {
        let items = vec![
            MenuItem::Label { label: "hint".into() },
            MenuItem::Toggle { label: "one".into(), value: true },
            MenuItem::Label { label: "hint2".into() },
            MenuItem::Toggle { label: "two".into(), value: false },
        ];
        assert_eq!(next_cursor(&items, 0, true), Some(1));
        assert_eq!(next_cursor(&items, 1, true), Some(3));
        assert_eq!(next_cursor(&items, 3, true), None);
        assert_eq!(next_cursor(&items, 3, false), Some(1));
    }

    #[test]
    fn test_warning_label_fits_80_cols_and_cleanup_removes_it() {
        let warning = "Warning: enabled in config; service not installed; run /agent enable";
        let items = vec![
            MenuItem::Toggle { label: "Enable background agent".into(), value: true },
            MenuItem::Label { label: "Configured (client.toml): enabled".into() },
            MenuItem::Label { label: "Service: installed=no, enabled=no, active=no".into() },
            MenuItem::Label { label: warning.into() },
        ];

        let rendered = render_full("Config > Agent > This host", &items, 0, 80, 0, None);
        assert!(rendered.contains("run /agent enable"), "repair command should remain visible");
        for line in rendered.split(NEWLINE) {
            assert!(
                crate::display::display_width(line) <= 80,
                "rendered line exceeds 80 columns: {:?}",
                line
            );
        }

        // Every item occupies exactly one line, so cleanup moves up total_lines - 1.
        let cleanup = render_cleanup(items.len());
        assert_eq!(
            cleanup,
            format!("\x1b[{}A\r\x1b[J", total_lines(items.len()) - 1)
        );

        // A very long label is also clamped to one line.
        let long = MenuItem::Label { label: "x".repeat(200) };
        let line = render_menu_item(&long, false, 80);
        assert!(crate::display::display_width(&line) <= 80);
    }

    #[test]
    fn test_multiline_label_collapsed_before_truncation() {
        let label = "Configured (client.toml): error (TOML parse error at line 2, column 11\n  |\nenabled = xxx\n  |           ^^\ninvalid string)";
        let item = MenuItem::Label { label: label.into() };
        let line = render_menu_item(&item, false, 80);
        assert!(!line.contains('\n'), "label must not contain newline: {:?}", line);
        assert_eq!(line.matches('\r').count(), 1, "only the cursor-return prefix expected");
        assert!(crate::display::display_width(&line) <= 80);
        assert!(line.contains("TOML parse error"));

        let items = vec![item];
        let full = render_full("Config > Agent > This host", &items, 0, 80, 0, None);
        let short_items = vec![MenuItem::Label { label: "short".into() }];
        let full_short = render_full("Config > Agent > This host", &short_items, 0, 80, 0, None);
        assert_eq!(full.matches('\n').count(), full_short.matches('\n').count());
        for rendered_line in full.split(NEWLINE) {
            assert!(crate::display::display_width(rendered_line) <= 80);
        }
    }
}
