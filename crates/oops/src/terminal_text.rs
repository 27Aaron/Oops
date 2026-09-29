use std::borrow::Cow;
use std::fmt::Write as _;

use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Sanitizes a single command or preview line for terminal display without hiding any bytes.
///
/// Escapes control characters (including ESC/CSI/OSC triggers, `\r`, and `\x08`) as visible
/// notation so terminal sequences can neither execute nor swallow subsequent text.
pub(crate) fn sanitize_command_line(line: &str, expand_tabs: bool) -> Cow<'_, str> {
    if !line
        .chars()
        .any(|c| c.is_control() && (expand_tabs || c != '\t'))
    {
        return Cow::Borrowed(line);
    }

    let mut out = String::with_capacity(line.len());
    for ch in line.chars() {
        match ch {
            '\t' if expand_tabs => out.push_str("    "),
            '\t' => out.push('\t'),
            '\r' => out.push_str("\\r"),
            c if c.is_control() => {
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{{{code:04x}}}");
                }
            }
            c => out.push(c),
        }
    }
    Cow::Owned(out)
}

/// Strips ANSI CSI/OSC/C1 escape sequences and control bytes while expanding tabs to 4 spaces.
pub(crate) fn strip_ansi_escapes(input: &str) -> Cow<'_, str> {
    if !input.chars().any(char::is_control) {
        return Cow::Borrowed(input);
    }

    let bytes = input.as_bytes();
    let mut out = String::with_capacity(input.len());
    let mut i = 0usize;

    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ params/intermediates (0x20..=0x3f) final (0x40..=0x7e)
                    i += 1;
                    while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                }
                b']' => {
                    // OSC: terminated by BEL (0x07), ST (ESC \), or 8-bit ST (0xC2 0x9C)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        if bytes[i] == 0xc2 && i + 1 < bytes.len() && bytes[i + 1] == 0x9c {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x40..=0x5f => {
                    i += 1;
                }
                _ => {}
            }
            continue;
        }

        if bytes[i] == b'\t' {
            out.push_str("    ");
            i += 1;
            continue;
        }

        let Some(ch) = input.get(i..).and_then(|s| s.chars().next()) else {
            break;
        };
        if ch == '\u{009b}' {
            // 8-bit C1 CSI: skip params/intermediates (0x20..=0x3f) and final (0x40..=0x7e).
            i += ch.len_utf8();
            while i < bytes.len() && (0x20..=0x3f).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() && (0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            continue;
        }
        if ch.is_control() {
            i += ch.len_utf8();
            continue;
        }

        let start = i;
        i += ch.len_utf8();
        while i < bytes.len() {
            let b = bytes[i];
            if b < 0x20 || b == 0x7f {
                break;
            }
            if b < 0x80 {
                i += 1;
            } else {
                let Some(next_ch) = input.get(i..).and_then(|s| s.chars().next()) else {
                    break;
                };
                if next_ch.is_control() {
                    break;
                }
                i += next_ch.len_utf8();
            }
        }
        if let Some(seg) = input.get(start..i) {
            out.push_str(seg);
        }
    }

    Cow::Owned(out)
}

#[must_use]
pub(crate) fn head_to_display_width(text: &str, max_width: usize) -> &str {
    if max_width == 0 || text.is_empty() {
        return "";
    }
    let mut used = 0usize;
    let mut end = 0usize;
    for (idx, ch) in text.char_indices() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_w > max_width {
            break;
        }
        used += ch_w;
        end = idx + ch.len_utf8();
    }
    &text[..end]
}

#[must_use]
pub(crate) fn tail_to_display_width(text: &str, max_width: usize) -> &str {
    if max_width == 0 || text.is_empty() {
        return "";
    }
    let mut used = 0usize;
    let mut start = text.len();
    for (idx, ch) in text.char_indices().rev() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if used + ch_w > max_width {
            break;
        }
        used += ch_w;
        start = idx;
    }
    &text[start..]
}

#[must_use]
pub(crate) fn truncate_display_width(text: &str, max_width: usize) -> String {
    if max_width == 0 || text.is_empty() {
        return String::new();
    }
    if UnicodeWidthStr::width(text) <= max_width {
        return text.to_string();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    format!("{}…", head_to_display_width(text, max_width - 1))
}

pub(crate) fn wrap_styled_lines<'a>(lines: Vec<Line<'a>>, max_width: usize) -> Vec<Line<'a>> {
    let max_w = max_width.max(1);
    let mut out = Vec::with_capacity(lines.len());
    for line in lines {
        wrap_styled_line_into(line, max_w, &mut out);
    }
    out
}

fn wrap_styled_line_into<'a>(line: Line<'a>, max_w: usize, out: &mut Vec<Line<'a>>) {
    if line.spans.is_empty() || line.width() <= max_w {
        out.push(line);
        return;
    }

    if line.spans.len() == 1 {
        if let Some(span) = line.spans.into_iter().next() {
            let style = line.style.patch(span.style);
            match span.content {
                Cow::Borrowed(text) => {
                    for (start, end) in wrap_line_ranges(text, max_w) {
                        out.push(Line::from(Span::styled(&text[start..end], style)));
                    }
                }
                Cow::Owned(text) => {
                    for (start, end) in wrap_line_ranges(&text, max_w) {
                        out.push(Line::from(Span::styled(
                            text[start..end].to_string(),
                            style,
                        )));
                    }
                }
            }
        }
        return;
    }

    let mut full = String::new();
    let mut span_bounds: Vec<(usize, usize, Style)> = Vec::with_capacity(line.spans.len());
    for span in &line.spans {
        let start = full.len();
        full.push_str(span.content.as_ref());
        span_bounds.push((start, full.len(), line.style.patch(span.style)));
    }

    for (row_start, row_end) in wrap_line_ranges(&full, max_w) {
        let mut row_spans = Vec::new();
        for &(s_start, s_end, style) in &span_bounds {
            let ov_start = row_start.max(s_start);
            let ov_end = row_end.min(s_end);
            if ov_start < ov_end {
                row_spans.push(Span::styled(full[ov_start..ov_end].to_string(), style));
            }
        }
        out.push(Line::from(row_spans));
    }
}

pub(crate) fn wrap_line_ranges(text: &str, max_width: usize) -> Vec<(usize, usize)> {
    let max_w = max_width.max(1);
    if text.is_empty() {
        return vec![(0, 0)];
    }

    let mut ranges = Vec::new();
    let mut line_start = 0usize;
    let mut line_w = 0usize;
    let mut last_break: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        let ch_w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if line_w > 0 && line_w + ch_w > max_w {
            if let Some(break_pos) = last_break.filter(|&p| p > line_start) {
                ranges.push((line_start, break_pos));
                line_start = break_pos;
                line_w = UnicodeWidthStr::width(&text[line_start..idx]);
                last_break = None;
                if line_w > 0 && line_w + ch_w > max_w {
                    ranges.push((line_start, idx));
                    line_start = idx;
                    line_w = 0;
                }
            } else {
                ranges.push((line_start, idx));
                line_start = idx;
                line_w = 0;
            }
        }
        line_w += ch_w;
        if ch.is_whitespace() && !text[line_start..idx].trim().is_empty() {
            last_break = Some(idx + ch.len_utf8());
        }
    }

    if line_start < text.len() || ranges.is_empty() {
        ranges.push((line_start, text.len()));
    }
    ranges
}
