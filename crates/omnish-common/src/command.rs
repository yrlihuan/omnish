//! Shared slash-command parsing helpers used by both the interactive client
//! and the daemon-side `omnish_command` tool.

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutputLimit {
    pub kind: OutputLimitKind,
    pub count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OutputLimitKind {
    Head,
    Tail,
}

/// Find `op` outside single/double quotes and backslash escapes.
pub fn find_operator_outside_quotes(input: &str, op: &str, last: bool) -> Option<usize> {
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut found = None;
    let mut i = 0;
    while i < input.len() {
        let c = input[i..].chars().next()?;
        let len = c.len_utf8();
        if escaped {
            escaped = false;
            i += len;
            continue;
        }
        match c {
            '\\' if !in_single => escaped = true,
            '\'' if !in_double => in_single = !in_single,
            '"' if !in_single => in_double = !in_double,
            _ if !in_single && !in_double => {
                if input[i..].starts_with(op) {
                    found = Some(i);
                    if !last {
                        return found;
                    }
                    i += op.len();
                    continue;
                }
            }
            _ => {}
        }
        i += len;
    }
    found
}

/// Parse redirect suffix: "some text > /path/to/file" -> ("some text", Some("/path/to/file"))
pub fn parse_redirect(input: &str) -> (&str, Option<&str>) {
    if let Some(pos) = find_operator_outside_quotes(input, " > ", true) {
        let path = input[pos + 3..].trim();
        if !path.is_empty() {
            return (&input[..pos], Some(path));
        }
    }
    (input, None)
}

/// Parse head/tail limit suffix: "cmd | head -n 10" -> ("cmd", Some(Head, 10))
/// Supports: | head -n N, | head -nN, | head N, | tail -n N, | tail -nN, | tail N
pub fn parse_limit(input: &str) -> (&str, Option<OutputLimit>) {
    if let Some(pos) = find_operator_outside_quotes(input, " | ", false) {
        let suffix = &input[pos + 3..];
        let base = input[..pos].trim_end();

        let parts: Vec<&str> = suffix.split_whitespace().collect();
        if parts.is_empty() {
            return (input, None);
        }

        let parse_count = |s: &str| -> Option<usize> {
            if let Some(n) = s.strip_prefix("-n") {
                if n.is_empty() {
                    None
                } else {
                    n.parse().ok()
                }
            } else {
                s.parse().ok()
            }
        };

        let (kind, count) = match parts[0] {
            "head" => {
                let n = if parts.len() >= 2 {
                    if parts[1] == "-n" {
                        parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(10)
                    } else {
                        parse_count(parts[1]).unwrap_or(10)
                    }
                } else {
                    10
                };
                (OutputLimitKind::Head, n)
            }
            "tail" => {
                let n = if parts.len() >= 2 {
                    if parts[1] == "-n" {
                        parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(10)
                    } else {
                        parse_count(parts[1]).unwrap_or(10)
                    }
                } else {
                    10
                };
                (OutputLimitKind::Tail, n)
            }
            _ => return (input, None),
        };

        return (base, Some(OutputLimit { kind, count }));
    }
    (input, None)
}

/// Apply output limit to text (head or tail).
pub fn apply_limit(text: &str, limit: &OutputLimit) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let count = limit.count.min(lines.len());

    let selected = match limit.kind {
        OutputLimitKind::Head => &lines[..count],
        OutputLimitKind::Tail => &lines[lines.len() - count..],
    };

    selected.join("\n")
}

/// Shell-like argument splitting with single/double quote and escape support.
pub fn shell_split(input: &str) -> Result<Vec<String>, String> {
    let mut args = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut has_token = false;
    let mut chars = input.chars().peekable();

    while let Some(c) = chars.next() {
        match c {
            '\'' if !in_double => {
                in_single = !in_single;
                has_token = true;
            }
            '"' if !in_single => {
                in_double = !in_double;
                has_token = true;
            }
            '\\' if !in_single => {
                if in_double {
                    match chars.peek().copied() {
                        Some('"') | Some('\\') | Some('\'') => {
                            current.push(chars.next().unwrap());
                        }
                        _ => current.push('\\'),
                    }
                } else if let Some(next) = chars.next() {
                    current.push(next);
                } else {
                    return Err("trailing backslash".to_string());
                }
                has_token = true;
            }
            c if c.is_whitespace() && !in_single && !in_double => {
                if has_token {
                    args.push(std::mem::take(&mut current));
                    has_token = false;
                }
            }
            c => {
                current.push(c);
                has_token = true;
            }
        }
    }
    if in_single || in_double {
        return Err("unterminated quote".to_string());
    }
    if has_token {
        args.push(current);
    }
    Ok(args)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn operators_inside_quotes_are_ignored() {
        let input = r#"/tasks new demo --prompt "CPU > 80% | head -5""#;
        assert!(parse_redirect(input).1.is_none());
        assert!(parse_limit(input).1.is_none());
        let input = r#"/context > /tmp/out"#;
        assert_eq!(parse_redirect(input), ("/context", Some("/tmp/out")));
        let input = r#"/context | tail 5 > /tmp/out"#;
        let (base, redirect) = parse_redirect(input);
        assert_eq!(redirect, Some("/tmp/out"));
        let (base, limit) = parse_limit(base);
        assert_eq!(base, "/context");
        assert_eq!(limit.unwrap().count, 5);
    }
}
