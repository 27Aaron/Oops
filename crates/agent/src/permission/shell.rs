use std::collections::VecDeque;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ParsedShellCommand {
    pub(super) segments: Vec<String>,
    pub(super) has_substitution: bool,
    pub(super) has_redirection: bool,
    pub(super) has_unclosed_quote: bool,
}

pub(super) fn matches_command_prefix(segment: &str, pattern: &str) -> bool {
    let seg = segment.trim();
    let pat = pattern.trim();
    if seg == pat {
        return true;
    }
    if let Some(rest) = seg.strip_prefix(pat) {
        return rest.starts_with(char::is_whitespace);
    }
    false
}

/// Splits a shell command into top-level command segments separated by `&&`, `||`, `;`, `|`,
/// `|&`, `&`, or newlines while tracking POSIX quotes, Bash ANSI-C quotes (`$'...'`),
/// comments, command/process substitutions, and redirections.
pub(super) fn parse_shell_command(command: &str) -> ParsedShellCommand {
    let bytes = command.as_bytes();
    let mut segments = Vec::new();
    let mut current = String::new();
    let mut in_single = false;
    let mut in_ansi_single = false;
    let mut in_double = false;
    let mut escaped = false;
    let mut has_substitution = false;
    let mut has_redirection = false;
    let mut i = 0usize;

    while i < bytes.len() {
        let ch = command[i..].chars().next().unwrap_or('\0');
        let ch_len = ch.len_utf8();

        if escaped {
            current.push(ch);
            escaped = false;
            i += ch_len;
            continue;
        }

        if in_ansi_single {
            if ch == '\\' {
                current.push(ch);
                i += ch_len;
                if i < bytes.len() {
                    let next = command[i..].chars().next().unwrap_or('\0');
                    current.push(next);
                    i += next.len_utf8();
                } else {
                    escaped = true;
                }
                continue;
            }
            if ch == '\'' {
                in_ansi_single = false;
            }
            current.push(ch);
            i += ch_len;
            continue;
        }

        if in_single {
            if ch == '\'' {
                in_single = false;
            }
            current.push(ch);
            i += ch_len;
            continue;
        }

        if ch == '\\' {
            escaped = true;
            current.push(ch);
            i += ch_len;
            continue;
        }

        if in_double {
            if ch == '"' {
                in_double = false;
            } else if ch == '`' || (ch == '$' && bytes.get(i + 1) == Some(&b'(')) {
                has_substitution = true;
            }
            current.push(ch);
            i += ch_len;
            continue;
        }

        // Unquoted `#` at start of a word begins a shell comment lasting until newline.
        if ch == '#'
            && (current.is_empty() || current.chars().last().is_some_and(char::is_whitespace))
        {
            while i < bytes.len() && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }

        match ch {
            '$' if bytes.get(i + 1) == Some(&b'\'') => {
                in_ansi_single = true;
                current.push_str("$'");
                i += 2;
            }
            '$' if bytes.get(i + 1) == Some(&b'"') => {
                in_double = true;
                current.push_str("$\"");
                i += 2;
            }
            '\'' => {
                in_single = true;
                current.push(ch);
                i += ch_len;
            }
            '"' => {
                in_double = true;
                current.push(ch);
                i += ch_len;
            }
            '`' => {
                has_substitution = true;
                current.push(ch);
                i += ch_len;
            }
            '$' if bytes.get(i + 1) == Some(&b'(') => {
                has_substitution = true;
                current.push_str("$(");
                i += 2;
            }
            '<' | '>' if bytes.get(i + 1) == Some(&b'(') => {
                has_substitution = true;
                current.push(ch);
                current.push('(');
                i += 2;
            }
            '>' => {
                has_redirection = true;
                current.push(ch);
                i += ch_len;
            }
            ';' | '\n' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                i += ch_len;
            }
            '&' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                if bytes.get(i + 1) == Some(&b'&') {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            '|' => {
                let trimmed = current.trim();
                if !trimmed.is_empty() {
                    segments.push(trimmed.to_string());
                }
                current.clear();
                if matches!(bytes.get(i + 1), Some(b'|' | b'&')) {
                    i += 2;
                } else {
                    i += 1;
                }
            }
            _ => {
                current.push(ch);
                i += ch_len;
            }
        }
    }

    let trimmed = current.trim();
    if !trimmed.is_empty() {
        segments.push(trimmed.to_string());
    }

    ParsedShellCommand {
        segments,
        has_substitution,
        has_redirection,
        has_unclosed_quote: in_single || in_ansi_single || in_double || escaped,
    }
}

/// Extracts inner snippets from `$(...)`, `<(...)`, `>(...)`, and `` `...` `` (including nested
/// substitutions) so `deny`/`ask` rules also catch dangerous commands hidden inside substitutions.
pub(super) fn extract_substituted_commands(command: &str) -> Vec<String> {
    const MAX_EXTRACTED_SNIPPETS: usize = 64;
    let mut out = Vec::new();
    let mut queue = VecDeque::new();
    queue.push_back(command.to_string());

    while let Some(src) = queue.pop_front() {
        let bytes = src.as_bytes();
        let mut i = 0usize;
        let mut in_single = false;
        let mut in_ansi_single = false;
        let mut in_double = false;
        let mut escaped = false;

        while i < bytes.len() && out.len() < MAX_EXTRACTED_SNIPPETS {
            let b = bytes[i];
            if escaped {
                escaped = false;
                i += 1;
                continue;
            }
            if in_ansi_single {
                if b == b'\\' {
                    escaped = true;
                } else if b == b'\'' {
                    in_ansi_single = false;
                }
                i += 1;
                continue;
            }
            if in_single {
                if b == b'\'' {
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if b == b'\\' {
                escaped = true;
                i += 1;
                continue;
            }
            if !in_double && b == b'$' && bytes.get(i + 1) == Some(&b'\'') {
                in_ansi_single = true;
                i += 2;
                continue;
            }
            if !in_double && b == b'\'' {
                in_single = true;
                i += 1;
                continue;
            }
            if b == b'"' {
                in_double = !in_double;
                i += 1;
                continue;
            }

            let is_paren_sub =
                (!in_double && matches!(b, b'<' | b'>') && bytes.get(i + 1) == Some(&b'('))
                    || (b == b'$' && bytes.get(i + 1) == Some(&b'('));
            if is_paren_sub {
                i += 2;
                let start = i;
                let mut depth = 1usize;
                let mut sub_single = false;
                let mut sub_ansi = false;
                let mut sub_double = false;
                let mut sub_escaped = false;
                while i < bytes.len() && depth > 0 {
                    let sb = bytes[i];
                    if sub_escaped {
                        sub_escaped = false;
                        i += 1;
                        continue;
                    }
                    if sub_ansi {
                        if sb == b'\\' {
                            sub_escaped = true;
                        } else if sb == b'\'' {
                            sub_ansi = false;
                        }
                        i += 1;
                        continue;
                    }
                    if sub_single {
                        if sb == b'\'' {
                            sub_single = false;
                        }
                        i += 1;
                        continue;
                    }
                    if sb == b'\\' {
                        sub_escaped = true;
                        i += 1;
                        continue;
                    }
                    if !sub_double && sb == b'$' && bytes.get(i + 1) == Some(&b'\'') {
                        sub_ansi = true;
                        i += 2;
                        continue;
                    }
                    if !sub_double && sb == b'\'' {
                        sub_single = true;
                        i += 1;
                        continue;
                    }
                    if sb == b'"' {
                        sub_double = !sub_double;
                        i += 1;
                        continue;
                    }
                    if !sub_double {
                        if sb == b'(' {
                            depth += 1;
                        } else if sb == b')' {
                            depth -= 1;
                            if depth == 0 {
                                let inner = src[start..i].trim();
                                if !inner.is_empty() {
                                    out.push(inner.to_string());
                                    if out.len() < MAX_EXTRACTED_SNIPPETS {
                                        queue.push_back(inner.to_string());
                                    }
                                }
                                break;
                            }
                        }
                    }
                    i += 1;
                }
            } else if b == b'`' {
                i += 1;
                let start = i;
                let mut bt_escaped = false;
                while i < bytes.len() {
                    if bt_escaped {
                        bt_escaped = false;
                        i += 1;
                        continue;
                    }
                    if bytes[i] == b'\\' {
                        bt_escaped = true;
                        i += 1;
                        continue;
                    }
                    if bytes[i] == b'`' {
                        break;
                    }
                    i += 1;
                }
                if i < bytes.len() {
                    let inner = src[start..i].trim();
                    if !inner.is_empty() {
                        out.push(inner.to_string());
                        if out.len() < MAX_EXTRACTED_SNIPPETS {
                            queue.push_back(inner.to_string());
                        }
                    }
                }
            }
            i += 1;
        }
    }
    out
}
