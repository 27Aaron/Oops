use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

use crate::terminal_text::strip_ansi_escapes;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ExtractedCodeBlock {
    pub(super) label: String,
    pub(super) content: String,
}

#[must_use]
pub(super) fn render_markdown_lines(input: &str) -> Vec<Line<'static>> {
    let raw_lines: Vec<&str> = input.split('\n').collect();
    let mut out = Vec::new();
    let mut active_fence: Option<(char, String)> = None;
    let mut i = 0usize;

    while i < raw_lines.len() {
        let clean = strip_ansi_escapes(raw_lines[i]).into_owned();
        let trimmed = clean.trim_start();

        if let Some((fence_ch, ref lang)) = active_fence {
            if is_closing_fence(trimmed, fence_ch) {
                out.push(Line::from(Span::styled(
                    "  ╰────────────────────",
                    Style::default().fg(Color::DarkGray),
                )));
                active_fence = None;
            } else {
                let mut spans = vec![Span::styled("  │ ", Style::default().fg(Color::DarkGray))];
                spans.extend(highlight_code_line(lang, &clean));
                out.push(Line::from(spans));
            }
            i += 1;
            continue;
        }

        if let Some((fence_ch, lang)) = parse_opening_fence(trimmed) {
            active_fence = Some((fence_ch, lang.to_string()));
            let header = if lang.is_empty() {
                "  ╭─ code ─────────────".to_string()
            } else {
                format!("  ╭─ {lang} ──────────")
            };
            out.push(Line::from(Span::styled(
                header,
                Style::default().fg(Color::Cyan),
            )));
            i += 1;
            continue;
        }

        // Markdown pipe table: header row followed immediately by `| --- | --- |` divider row.
        if let Some(header_cells) = parse_table_row(trimmed)
            && i + 1 < raw_lines.len()
            && is_table_separator(&strip_ansi_escapes(raw_lines[i + 1]))
        {
            let mut body_rows: Vec<Vec<String>> = Vec::new();
            let mut next = i + 2;
            while next < raw_lines.len() {
                let row_clean = strip_ansi_escapes(raw_lines[next]);
                if let Some(cells) = parse_table_row(row_clean.trim_start()) {
                    body_rows.push(cells);
                    next += 1;
                } else {
                    break;
                }
            }
            out.extend(render_table_lines(&header_cells, &body_rows));
            i = next;
            continue;
        }

        if is_horizontal_rule(trimmed) {
            out.push(Line::from(Span::styled(
                "────────────────────────",
                Style::default().fg(Color::DarkGray),
            )));
            i += 1;
            continue;
        }

        if let Some((level, heading_text)) = parse_heading(trimmed) {
            let color = if level <= 2 { Color::Cyan } else { Color::Blue };
            let style = Style::default().fg(color).add_modifier(Modifier::BOLD);
            let spans = parse_inline_spans(heading_text, style);
            out.push(Line::from(spans));
            i += 1;
            continue;
        }

        if let Some(quote_rest) = trimmed
            .strip_prefix("> ")
            .or_else(|| (trimmed == ">").then_some(""))
        {
            let mut spans = vec![Span::styled("│ ", Style::default().fg(Color::DarkGray))];
            spans.extend(parse_inline_spans(
                quote_rest,
                Style::default()
                    .fg(Color::Gray)
                    .add_modifier(Modifier::ITALIC),
            ));
            out.push(Line::from(spans));
            i += 1;
            continue;
        }

        let indent_len = clean.len() - trimmed.len();
        let indent = &clean[..indent_len];

        if let Some(item_rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
            .or_else(|| trimmed.strip_prefix("+ "))
        {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled("• ", Style::default().fg(Color::Cyan)),
            ];
            spans.extend(parse_inline_spans(item_rest, Style::default()));
            out.push(Line::from(spans));
            i += 1;
            continue;
        }

        if let Some((num_prefix, item_rest)) = parse_ordered_list(trimmed) {
            let mut spans = vec![
                Span::raw(indent.to_string()),
                Span::styled(format!("{num_prefix} "), Style::default().fg(Color::Cyan)),
            ];
            spans.extend(parse_inline_spans(item_rest, Style::default()));
            out.push(Line::from(spans));
            i += 1;
            continue;
        }

        out.push(Line::from(parse_inline_spans(&clean, Style::default())));
        i += 1;
    }

    out
}

#[must_use]
pub(super) fn extract_code_blocks(input: &str) -> Vec<ExtractedCodeBlock> {
    let mut blocks = Vec::new();
    let mut active_fence: Option<(char, String, Vec<String>)> = None;

    for raw_line in input.split('\n') {
        let trimmed = raw_line.trim_start();
        if let Some((fence_ch, lang, mut lines)) = active_fence.take() {
            if is_closing_fence(trimmed, fence_ch) {
                let content = lines.join("\n");
                let line_count = lines.len();
                let preview = lines
                    .iter()
                    .find(|l| !l.trim().is_empty())
                    .map(|l| l.trim().chars().take(36).collect::<String>())
                    .unwrap_or_default();
                let lang_tag = if lang.is_empty() {
                    "code"
                } else {
                    lang.as_str()
                };
                let label = if preview.is_empty() {
                    format!("{lang_tag} ({line_count} lines)")
                } else {
                    format!("{lang_tag} ({line_count}L): {preview}")
                };
                blocks.push(ExtractedCodeBlock { label, content });
            } else {
                lines.push(raw_line.to_string());
                active_fence = Some((fence_ch, lang, lines));
            }
            continue;
        }

        if let Some((fence_ch, lang)) = parse_opening_fence(trimmed) {
            active_fence = Some((fence_ch, lang.to_string(), Vec::new()));
        }
    }

    blocks
}

fn parse_opening_fence(trimmed: &str) -> Option<(char, &str)> {
    let fence_ch = if trimmed.starts_with("```") {
        '`'
    } else if trimmed.starts_with("~~~") {
        '~'
    } else {
        return None;
    };
    let rest = trimmed.trim_start_matches(fence_ch);
    if trimmed.len() - rest.len() < 3 {
        return None;
    }
    let info = rest.trim();
    if fence_ch == '`' && info.contains('`') {
        return None;
    }
    let lang = info.split_whitespace().next().unwrap_or("");
    Some((fence_ch, lang))
}

fn is_closing_fence(trimmed: &str, fence_ch: char) -> bool {
    let rest = trimmed.trim_start_matches(fence_ch);
    trimmed.len() - rest.len() >= 3 && rest.trim().is_empty()
}

fn is_horizontal_rule(trimmed: &str) -> bool {
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if compact.len() < 3 {
        return false;
    }
    let mut chars = compact.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && chars.all(|c| c == first)
}

fn parse_heading(trimmed: &str) -> Option<(usize, &str)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = trimmed.get(hashes..)?;
    let text = rest.strip_prefix(' ')?;
    Some((hashes, text.trim_end()))
}

fn parse_ordered_list(trimmed: &str) -> Option<(&str, &str)> {
    let digits_end = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digits_end == 0 || digits_end > 4 {
        return None;
    }
    let after_digits = trimmed.get(digits_end..)?;
    let rest = after_digits.strip_prefix(". ")?;
    Some((&trimmed[..digits_end + 1], rest))
}

fn parse_inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    if text.is_empty() {
        return vec![Span::styled(String::new(), base)];
    }

    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut plain = String::new();
    let mut idx = 0usize;

    while idx < text.len() {
        let rest = &text[idx..];

        // Inline code: `...`
        if rest.starts_with('`')
            && let Some(close_rel) = rest[1..].find('`')
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let code = &rest[1..1 + close_rel];
            spans.push(Span::styled(code.to_string(), base.fg(Color::Yellow)));
            idx += close_rel + 2;
            continue;
        }

        // Bold: **...**
        if rest.starts_with("**")
            && let Some(close_rel) = rest[2..].find("**")
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let inner = &rest[2..2 + close_rel];
            spans.push(Span::styled(
                inner.to_string(),
                base.add_modifier(Modifier::BOLD),
            ));
            idx += close_rel + 4;
            continue;
        }

        // Italic: *...* (single asterisk not followed by space or another `*`)
        if rest.starts_with('*')
            && !rest.starts_with("**")
            && let Some(next_ch) = rest[1..].chars().next()
            && !next_ch.is_whitespace()
            && let Some(close_rel) = find_closing_single_star(&rest[1..])
            && close_rel > 0
        {
            flush_plain(&mut plain, base, &mut spans);
            let inner = &rest[1..1 + close_rel];
            spans.push(Span::styled(
                inner.to_string(),
                base.add_modifier(Modifier::ITALIC),
            ));
            idx += close_rel + 2;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            plain.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }

    flush_plain(&mut plain, base, &mut spans);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn find_closing_single_star(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'*' {
            let prev_is_space = s[..i].chars().next_back().is_some_and(char::is_whitespace);
            let next_is_star = bytes.get(i + 1) == Some(&b'*');
            if !prev_is_space && !next_is_star {
                return Some(i);
            }
        }
    }
    None
}

fn flush_plain(buf: &mut String, style: Style, out: &mut Vec<Span<'static>>) {
    if !buf.is_empty() {
        out.push(Span::styled(std::mem::take(buf), style));
    }
}

fn parse_table_row(trimmed: &str) -> Option<Vec<String>> {
    if !trimmed.contains('|') {
        return None;
    }
    let inner = trimmed
        .strip_prefix('|')
        .unwrap_or(trimmed)
        .strip_suffix('|')
        .unwrap_or(trimmed.strip_prefix('|').unwrap_or(trimmed));
    let cells: Vec<String> = inner.split('|').map(|c| c.trim().to_string()).collect();
    if cells.len() < 2 {
        return None;
    }
    Some(cells)
}

fn is_table_separator(line: &str) -> bool {
    let Some(cells) = parse_table_row(line.trim()) else {
        return false;
    };
    cells.iter().all(|cell| {
        let stripped = cell.trim_matches(':');
        stripped.len() >= 3 && stripped.chars().all(|c| c == '-')
    })
}

fn render_table_lines(header: &[String], rows: &[Vec<String>]) -> Vec<Line<'static>> {
    let col_count = header
        .len()
        .max(rows.iter().map(Vec::len).max().unwrap_or(0));
    let mut widths = vec![0usize; col_count];
    for (idx, cell) in header.iter().enumerate() {
        widths[idx] = widths[idx].max(cell.chars().count());
    }
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            widths[idx] = widths[idx].max(cell.chars().count());
        }
    }

    let mut out = Vec::with_capacity(rows.len() + 2);
    let sep_style = Style::default().fg(Color::DarkGray);
    let header_style = Style::default()
        .fg(Color::Cyan)
        .add_modifier(Modifier::BOLD);

    let mut header_spans = vec![Span::raw("  ")];
    for (idx, width) in widths.iter().enumerate() {
        if idx > 0 {
            header_spans.push(Span::styled(" │ ", sep_style));
        }
        let text = header.get(idx).map(String::as_str).unwrap_or("");
        let pad = width.saturating_sub(text.chars().count());
        header_spans.push(Span::styled(
            format!("{text}{}", " ".repeat(pad)),
            header_style,
        ));
    }
    out.push(Line::from(header_spans));

    let divider: String = widths
        .iter()
        .map(|w| "─".repeat((*w).max(1)))
        .collect::<Vec<_>>()
        .join("─┼─");
    out.push(Line::from(Span::styled(format!("  {divider}"), sep_style)));

    for row in rows {
        let mut row_spans = vec![Span::raw("  ")];
        for (idx, width) in widths.iter().enumerate() {
            if idx > 0 {
                row_spans.push(Span::styled(" │ ", sep_style));
            }
            let text = row.get(idx).map(String::as_str).unwrap_or("");
            let pad = width.saturating_sub(text.chars().count());
            row_spans.extend(parse_inline_spans(text, Style::default()));
            if pad > 0 {
                row_spans.push(Span::raw(" ".repeat(pad)));
            }
        }
        out.push(Line::from(row_spans));
    }

    out
}

fn highlight_code_line(lang: &str, line: &str) -> Vec<Span<'static>> {
    let base = Style::default().fg(Color::White);
    let comment_style = Style::default().fg(Color::DarkGray);
    let string_style = Style::default().fg(Color::Green);
    let keyword_style = Style::default()
        .fg(Color::Magenta)
        .add_modifier(Modifier::BOLD);
    let number_style = Style::default().fg(Color::Yellow);

    let hash_comments = matches!(
        lang.to_ascii_lowercase().as_str(),
        "py" | "python" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" | "rb" | "ruby" | "nix"
    );

    let mut spans = Vec::new();
    let mut plain = String::new();
    let mut idx = 0usize;

    while idx < line.len() {
        let rest = &line[idx..];

        // Line comments (`//`, or `#` for scripting/config languages)
        if rest.starts_with("//") || (hash_comments && rest.starts_with('#')) {
            flush_plain(&mut plain, base, &mut spans);
            spans.push(Span::styled(rest.to_string(), comment_style));
            break;
        }

        // Quoted string literal
        if rest.starts_with('"') || rest.starts_with('\'') {
            let quote = rest.as_bytes()[0];
            flush_plain(&mut plain, base, &mut spans);
            let mut end = 1usize;
            let bytes = rest.as_bytes();
            let mut escaped = false;
            while end < bytes.len() {
                if escaped {
                    escaped = false;
                } else if bytes[end] == b'\\' {
                    escaped = true;
                } else if bytes[end] == quote {
                    end += 1;
                    break;
                }
                end += 1;
            }
            while end < rest.len() && !rest.is_char_boundary(end) {
                end += 1;
            }
            spans.push(Span::styled(rest[..end].to_string(), string_style));
            idx += end;
            continue;
        }

        // Identifier / keyword
        if let Some(first) = rest.chars().next()
            && (first.is_ascii_alphabetic() || first == '_')
        {
            let word_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
                .count();
            let word = &rest[..word_len];
            if is_code_keyword(word) {
                flush_plain(&mut plain, base, &mut spans);
                spans.push(Span::styled(word.to_string(), keyword_style));
            } else {
                plain.push_str(word);
            }
            idx += word_len;
            continue;
        }

        // Numeric literal
        if let Some(first) = rest.chars().next()
            && first.is_ascii_digit()
            && plain
                .chars()
                .next_back()
                .is_none_or(|c| !c.is_ascii_alphanumeric() && c != '_')
        {
            let num_len = rest
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'.')
                .count();
            flush_plain(&mut plain, base, &mut spans);
            spans.push(Span::styled(rest[..num_len].to_string(), number_style));
            idx += num_len;
            continue;
        }

        if let Some(ch) = rest.chars().next() {
            plain.push(ch);
            idx += ch.len_utf8();
        } else {
            break;
        }
    }

    flush_plain(&mut plain, base, &mut spans);
    if spans.is_empty() {
        spans.push(Span::styled(String::new(), base));
    }
    spans
}

fn is_code_keyword(word: &str) -> bool {
    matches!(
        word,
        "fn" | "pub"
            | "let"
            | "mut"
            | "const"
            | "static"
            | "struct"
            | "enum"
            | "trait"
            | "impl"
            | "type"
            | "where"
            | "use"
            | "mod"
            | "match"
            | "if"
            | "else"
            | "for"
            | "in"
            | "while"
            | "loop"
            | "break"
            | "continue"
            | "return"
            | "async"
            | "await"
            | "move"
            | "ref"
            | "self"
            | "Self"
            | "super"
            | "crate"
            | "def"
            | "class"
            | "import"
            | "from"
            | "as"
            | "try"
            | "except"
            | "finally"
            | "with"
            | "yield"
            | "function"
            | "var"
            | "export"
            | "default"
            | "interface"
            | "true"
            | "false"
            | "null"
            | "nil"
            | "None"
            | "Some"
            | "Ok"
            | "Err"
    )
}
