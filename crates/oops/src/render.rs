use std::io::{self, Write};

use oops_proto::{Event, StopReason, TodoStatus};

use crate::interactive::{compact_one_line, format_tree_node, sanitize_terminal_text};

const TOOL_PREVIEW_CHARS: usize = 120;

pub(crate) struct OutputRenderer {
    json_mode: bool,
    wrote_text: bool,
    ended_with_newline: bool,
}

impl OutputRenderer {
    pub(crate) fn new(json_mode: bool) -> Self {
        Self {
            json_mode,
            wrote_text: false,
            ended_with_newline: false,
        }
    }

    pub(crate) fn reset_turn(&mut self) {
        self.wrote_text = false;
        self.ended_with_newline = false;
    }

    pub(crate) fn render(
        &mut self,
        event: &Event,
        out: &mut impl Write,
        err: &mut impl Write,
    ) -> io::Result<bool> {
        if self.json_mode {
            let line = serde_json::to_string(event).map_err(io::Error::other)?;
            writeln!(out, "{line}")?;
            out.flush()?;
            return Ok(matches!(
                event,
                Event::TurnCompleted { .. } | Event::Error { .. }
            ));
        }

        match event {
            Event::SessionOpened { session_id } => {
                writeln!(err, "[session] {session_id}")?;
                Ok(false)
            }
            Event::TextDelta { text } => {
                out.write_all(text.as_bytes())?;
                out.flush()?;
                if !text.is_empty() {
                    self.wrote_text = true;
                    self.ended_with_newline = text.ends_with('\n');
                }
                Ok(false)
            }
            Event::ToolCallCompleted {
                name, input_json, ..
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[tool] {} {}",
                    sanitize_terminal_text(name),
                    compact_one_line(input_json, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::ApprovalRequired { tool_name, .. } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[approval required] {}",
                    sanitize_terminal_text(tool_name)
                )?;
                Ok(false)
            }
            Event::ToolExecutionCompleted {
                name,
                output,
                is_error,
                ..
            } => {
                let tag = if *is_error { "tool err" } else { "tool ok" };
                writeln!(
                    err,
                    "[{tag}] {}: {}",
                    sanitize_terminal_text(name),
                    compact_one_line(output, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                reason,
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[retry {attempt}/{max_attempts} in {delay_ms}ms] {}",
                    sanitize_terminal_text(reason)
                )?;
                Ok(false)
            }
            Event::TurnCompleted {
                stop_reason, usage, ..
            } => {
                self.flush_line_break(out)?;
                if *stop_reason == StopReason::Cancelled {
                    writeln!(err, "[cancelled]")?;
                } else {
                    if *stop_reason == StopReason::MaxTurns {
                        writeln!(err, "[stopped: max_turns limit reached]")?;
                    }
                    if usage.input_tokens > 0 || usage.output_tokens > 0 {
                        writeln!(
                            err,
                            "[usage] in={} out={} cache_read={} cache_write={}",
                            usage.input_tokens,
                            usage.output_tokens,
                            usage.cache_read_input_tokens,
                            usage.cache_creation_input_tokens
                        )?;
                    }
                }
                Ok(true)
            }
            Event::Compacted {
                kept_messages,
                summary,
                ..
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[compacted] kept={kept_messages} summary={}",
                    compact_one_line(summary, TOOL_PREVIEW_CHARS)
                )?;
                Ok(false)
            }
            Event::SessionTree { nodes, .. } => {
                self.flush_line_break(out)?;
                for node in nodes {
                    writeln!(err, "{}", format_tree_node(node))?;
                }
                Ok(false)
            }
            Event::BranchSwitched {
                head,
                message_count,
            } => {
                self.flush_line_break(out)?;
                writeln!(
                    err,
                    "[branch] head={} messages={message_count}",
                    sanitize_terminal_text(head.as_str())
                )?;
                Ok(false)
            }
            Event::TodosUpdated { items } => {
                self.flush_line_break(out)?;
                if items.is_empty() {
                    writeln!(err, "[todos] (empty)")?;
                } else {
                    let completed = items
                        .iter()
                        .filter(|item| item.status == TodoStatus::Completed)
                        .count();
                    let active = items
                        .iter()
                        .find(|item| item.status == TodoStatus::InProgress)
                        .map(|item| {
                            format!(
                                " | active: {}",
                                compact_one_line(&item.content, TOOL_PREVIEW_CHARS)
                            )
                        })
                        .unwrap_or_default();
                    writeln!(err, "[todos] {completed}/{} done{active}", items.len())?;
                }
                Ok(false)
            }
            Event::Warning { message } => {
                self.flush_line_break(out)?;
                writeln!(err, "[warning] {}", sanitize_terminal_text(message))?;
                Ok(false)
            }
            Event::Error { message, .. } => {
                self.flush_line_break(out)?;
                writeln!(err, "error: {}", sanitize_terminal_text(message))?;
                Ok(true)
            }
            _ => Ok(false),
        }
    }

    fn flush_line_break(&mut self, out: &mut impl Write) -> io::Result<()> {
        if self.wrote_text && !self.ended_with_newline {
            writeln!(out)?;
            out.flush()?;
            self.ended_with_newline = true;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use oops_proto::{SessionId, TokenUsage, ToolCallId, TurnId};

    use super::*;

    #[test]
    fn renders_plain_text_tools_warnings_and_ndjson_modes() {
        let turn_id = TurnId::from_seq(1);
        let events = [
            Event::SessionOpened {
                session_id: SessionId::parse("sess-1").unwrap(),
            },
            Event::TurnStarted {
                turn_id: turn_id.clone(),
            },
            Event::Warning {
                message: "auto compaction skipped".into(),
            },
            Event::ToolCallCompleted {
                id: ToolCallId::parse("c1").unwrap(),
                name: "read".into(),
                input_json: r#"{"path":"a.rs"}"#.into(),
            },
            Event::ToolExecutionCompleted {
                id: ToolCallId::parse("c1").unwrap(),
                name: "read".into(),
                output: "1| fn main() {}".into(),
                is_error: false,
            },
            Event::TextDelta { text: "hi".into() },
            Event::TurnCompleted {
                turn_id,
                stop_reason: StopReason::EndTurn,
                usage: TokenUsage {
                    input_tokens: 10,
                    output_tokens: 2,
                    ..Default::default()
                },
            },
        ];

        let mut out = Vec::new();
        let mut err = Vec::new();
        let mut plain = OutputRenderer::new(false);
        for (idx, ev) in events.iter().enumerate() {
            let terminal = plain.render(ev, &mut out, &mut err).unwrap();
            assert_eq!(terminal, idx + 1 == events.len());
        }
        assert_eq!(String::from_utf8(out).unwrap(), "hi\n");
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("[session] sess-1"));
        assert!(err_text.contains("[warning] auto compaction skipped"));
        assert!(err_text.contains("[tool] read"));
        assert!(err_text.contains("[tool ok] read"));
        assert!(err_text.contains("in=10 out=2"));

        let mut json_out = Vec::new();
        let mut json_err = Vec::new();
        let mut ndjson = OutputRenderer::new(true);
        for (idx, ev) in events.iter().enumerate() {
            let terminal = ndjson.render(ev, &mut json_out, &mut json_err).unwrap();
            assert_eq!(terminal, idx + 1 == events.len());
        }
        let lines: Vec<&str> = std::str::from_utf8(&json_out).unwrap().lines().collect();
        assert_eq!(lines.len(), 7);
        assert!(lines[0].contains(r#""type":"session_opened""#));
        assert!(lines[2].contains(r#""type":"warning""#));
        assert!(lines[4].contains(r#""type":"tool_execution_completed""#));

        let mut dirty_out = Vec::new();
        let mut dirty_err = Vec::new();
        plain
            .render(
                &Event::ToolExecutionCompleted {
                    id: ToolCallId::parse("c2").unwrap(),
                    name: "bash\x1b[2K".into(),
                    output: "spoof\rSAFE\x1b]52;c;leak\x07\u{202E}".into(),
                    is_error: true,
                },
                &mut dirty_out,
                &mut dirty_err,
            )
            .unwrap();
        let clean_err = String::from_utf8(dirty_err).unwrap();
        assert!(!clean_err.contains('\x1b'));
        assert!(!clean_err.contains('\r'));
        assert!(!clean_err.contains('\u{202E}'));
        assert!(clean_err.contains("spoofSAFE"));

        let mut todo_out = Vec::new();
        let mut todo_err = Vec::new();
        plain
            .render(
                &Event::TodosUpdated {
                    items: vec![
                        oops_proto::TodoItem {
                            id: "1".into(),
                            content: "Done item".into(),
                            status: TodoStatus::Completed,
                        },
                        oops_proto::TodoItem {
                            id: "2".into(),
                            content: "Active\x1b[31m item".into(),
                            status: TodoStatus::InProgress,
                        },
                    ],
                },
                &mut todo_out,
                &mut todo_err,
            )
            .unwrap();
        let todo_text = String::from_utf8(todo_err).unwrap();
        assert!(todo_text.contains("[todos] 1/2 done | active: Active item"));
        assert!(!todo_text.contains('\x1b'));
    }
}
