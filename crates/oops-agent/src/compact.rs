use std::sync::Arc;

use oops_proto::{ContentBlock, Event, Message, OopsError, Role};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, LlmProvider};

const COMPACT_SYSTEM_PROMPT: &str = "\
Summarize the earlier conversation concisely for a coding agent continuing this session.
Preserve: user goals, key architectural decisions, modified file paths, unresolved bugs, and verification results.
Do not invent facts or omit concrete file paths and identifiers.";

const COMPACT_MAX_TOKENS: u32 = 2048;
const MAX_SUMMARY_TEXT_BYTES: usize = 4_000;
const MAX_SUMMARY_TOOL_INPUT_BYTES: usize = 1_000;
const MAX_SUMMARY_TOOL_RESULT_BYTES: usize = 1_000;
const MAX_INITIAL_GOAL_BYTES: usize = 6_000;
const MAX_SUMMARY_TRANSCRIPT_BYTES: usize = 32_000;

pub(crate) fn estimate_message_tokens(msg: &Message) -> u64 {
    let weighted_bytes: usize = msg
        .content
        .iter()
        .map(|b| match b {
            ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => {
                weighted_byte_len(text)
            }
            ContentBlock::ToolUse {
                name, input_json, ..
            } => weighted_byte_len(name).saturating_add(weighted_byte_len(input_json)),
            ContentBlock::ToolResult { content, .. } => weighted_byte_len(content),
        })
        .sum();
    ((weighted_bytes / 4) as u64).max(1) + 8
}

/// 字节加权估算：ASCII 按 1 倍、非 ASCII 按 2 倍计入，减少中文场景下的低估。
fn weighted_byte_len(text: &str) -> usize {
    let non_ascii = text.bytes().filter(|b| !b.is_ascii()).count();
    text.len().saturating_add(non_ascii)
}

pub(crate) fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message_tokens).sum()
}

/// 消息数不少于 4 条且上下文达到窗口 80% 时返回 `true`。
pub(crate) fn should_auto_compact(
    messages: &[Message],
    last_input_tokens: u64,
    context_window: u64,
) -> bool {
    if context_window == 0 || messages.len() < 4 {
        return false;
    }
    let threshold = (context_window.saturating_mul(4)) / 5;
    let estimated = estimate_messages_tokens(messages).max(last_input_tokens);
    estimated >= threshold
}

/// 保留末尾约 `keep_recent_tokens` 原文；切分点只落在不含 `ToolResult` 的 `User` 边界。
pub(crate) fn select_compaction_split(
    messages: &[Message],
    keep_recent_tokens: u64,
) -> Option<usize> {
    if messages.len() < 2 {
        return None;
    }

    let mut kept_tokens = 0u64;
    let mut split_idx = messages.len();

    for idx in (0..messages.len()).rev() {
        let msg_tokens = estimate_message_tokens(&messages[idx]);
        if is_clean_user_turn(&messages[idx]) && kept_tokens >= keep_recent_tokens {
            split_idx = idx;
            break;
        }
        kept_tokens = kept_tokens.saturating_add(msg_tokens);
        if is_clean_user_turn(&messages[idx]) {
            split_idx = idx;
        }
    }

    if split_idx == 0 {
        split_idx = (1..messages.len())
            .rev()
            .find(|&i| is_clean_user_turn(&messages[i]))?;
    }

    if split_idx >= messages.len() {
        return None;
    }
    Some(split_idx)
}

pub(crate) fn build_compacted_history(summary: &str, kept_tail: Vec<Message>) -> Vec<Message> {
    let mut out = Vec::with_capacity(kept_tail.len() + 2);
    out.push(Message::user_text(format!(
        "[compacted conversation summary]\n{}",
        summary.trim()
    )));
    // 保持 user/assistant 交替；`kept_tail` 为空时也需补齐合成 Assistant。
    if kept_tail.is_empty() || kept_tail.first().is_some_and(|m| m.role == Role::User) {
        out.push(Message::assistant(vec![ContentBlock::Text {
            text: "Understood. Continuing from the compacted summary.".into(),
        }]));
    }
    out.extend(kept_tail);
    out
}

pub(crate) async fn summarize_messages(
    provider: &Arc<dyn LlmProvider>,
    messages: &[Message],
    events: &mpsc::Sender<Event>,
    cancel: CancellationToken,
) -> Result<String, OopsError> {
    let transcript = format_transcript_for_summary(messages);
    let req = CompletionRequest {
        system_prompt: COMPACT_SYSTEM_PROMPT.to_owned(),
        messages: vec![Message::user_text(transcript)],
        tools: Vec::new(),
        max_tokens: COMPACT_MAX_TOKENS,
        thinking: None,
    };
    let (sink_tx, mut sink_rx) = mpsc::channel(64);
    let cancel_for_forward = cancel.clone();
    let forward_fut = async {
        while let Some(ev) = sink_rx.recv().await {
            if matches!(ev, Event::RetryScheduled { .. }) {
                tokio::select! {
                    biased;
                    _ = cancel_for_forward.cancelled() => {}
                    _ = events.send(ev) => {}
                }
            }
        }
    };
    let stream_fut = async {
        let res = provider.stream_completion(&req, &sink_tx, cancel).await;
        drop(sink_tx);
        res
    };
    let (resp, ()) = tokio::join!(stream_fut, forward_fut);

    let resp = resp?;
    let summary: String = resp
        .message
        .content
        .into_iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n");
    if summary.trim().is_empty() {
        return Err(OopsError::Protocol("compaction summary was empty".into()));
    }
    Ok(summary)
}

fn is_clean_user_turn(msg: &Message) -> bool {
    msg.role == Role::User
        && !msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
}

fn format_transcript_for_summary(messages: &[Message]) -> String {
    const HEADER: &str = "Conversation to summarize:\n\n";
    const TRUNC_MARKER: &str = "\n...[transcript truncated]\n\n";

    let mut out = String::from(HEADER);
    if messages.is_empty() {
        return out;
    }

    let first = format_message_for_summary(&messages[0]);
    if messages.len() == 1 {
        if out.len().saturating_add(first.len()) <= MAX_SUMMARY_TRANSCRIPT_BYTES {
            out.push_str(&first);
        } else {
            let rem = MAX_SUMMARY_TRANSCRIPT_BYTES.saturating_sub(out.len());
            out.push_str(&first[..first.floor_char_boundary(rem)]);
            out.push_str(TRUNC_MARKER);
        }
        return out;
    }

    // 保留首条消息锚定初始目标，并从 split 向前倒序填充预算以保留近期关键决策与修改上下文。
    let capped_first_len = first.floor_char_boundary(MAX_INITIAL_GOAL_BYTES.min(first.len()));
    let truncated_prefix_len = HEADER
        .len()
        .saturating_add(capped_first_len)
        .saturating_add(TRUNC_MARKER.len());

    let mut recent_rev: Vec<String> = Vec::new();
    let mut recent_bytes = 0usize;
    let mut all_fit_if_untruncated = true;
    for msg in messages[1..].iter().rev() {
        let formatted = format_message_for_summary(msg);
        if truncated_prefix_len
            .saturating_add(recent_bytes)
            .saturating_add(formatted.len())
            <= MAX_SUMMARY_TRANSCRIPT_BYTES
        {
            recent_bytes += formatted.len();
            recent_rev.push(formatted);
        } else {
            all_fit_if_untruncated = false;
            break;
        }
    }

    if all_fit_if_untruncated
        && HEADER
            .len()
            .saturating_add(first.len())
            .saturating_add(recent_bytes)
            <= MAX_SUMMARY_TRANSCRIPT_BYTES
    {
        out.push_str(&first);
        for chunk in recent_rev.iter().rev() {
            out.push_str(chunk);
        }
        return out;
    }

    out.push_str(&first[..capped_first_len]);
    out.push_str(TRUNC_MARKER);

    if recent_rev.is_empty() {
        let last = format_message_for_summary(&messages[messages.len() - 1]);
        let rem = MAX_SUMMARY_TRANSCRIPT_BYTES.saturating_sub(out.len());
        if rem > 0 {
            let start = last.ceil_char_boundary(last.len().saturating_sub(rem));
            out.push_str(&last[start..]);
        }
    } else {
        for chunk in recent_rev.iter().rev() {
            out.push_str(chunk);
        }
    }
    out
}

fn format_message_for_summary(msg: &Message) -> String {
    let role = match msg.role {
        Role::User => "USER",
        Role::Assistant => "ASSISTANT",
    };
    let mut out = format!("{role}:\n");
    for block in &msg.content {
        match block {
            ContentBlock::Text { text } => {
                let preview = truncate_utf8(text, MAX_SUMMARY_TEXT_BYTES);
                out.push_str(&preview);
                out.push('\n');
            }
            ContentBlock::Thinking { .. } => continue,
            ContentBlock::ToolUse {
                name, input_json, ..
            } => {
                let preview = truncate_utf8(input_json, MAX_SUMMARY_TOOL_INPUT_BYTES);
                out.push_str(&format!("[tool_use {name}] {preview}\n"));
            }
            ContentBlock::ToolResult {
                content, is_error, ..
            } => {
                let preview = truncate_utf8(content, MAX_SUMMARY_TOOL_RESULT_BYTES);
                let tag = if *is_error { "tool_err" } else { "tool_ok" };
                out.push_str(&format!("[{tag}] {preview}\n"));
            }
        }
    }
    out.push('\n');
    out
}

fn truncate_utf8(raw: &str, max_bytes: usize) -> String {
    if raw.len() <= max_bytes {
        return raw.to_owned();
    }
    let cut = raw.floor_char_boundary(max_bytes);
    format!("{}...[truncated]", &raw[..cut])
}

#[cfg(test)]
mod tests {
    use oops_proto::ToolCallId;

    use super::*;

    #[test]
    fn split_never_breaks_tool_use_and_tool_result_pair() {
        let msgs = vec![
            Message::user_text("turn 1"),
            Message::assistant(vec![ContentBlock::ToolUse {
                id: ToolCallId::parse("c1").unwrap(),
                name: "read".into(),
                input_json: "{}".into(),
            }]),
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: ToolCallId::parse("c1").unwrap(),
                    content: "x".repeat(200),
                    is_error: false,
                }],
            },
            Message::assistant(vec![ContentBlock::Text {
                text: "done 1".into(),
            }]),
            Message::user_text("turn 2"),
            Message::assistant(vec![ContentBlock::Text {
                text: "done 2".into(),
            }]),
        ];

        let split = select_compaction_split(&msgs, 10).unwrap();
        assert_eq!(split, 4);
        assert!(is_clean_user_turn(&msgs[split]));
    }

    #[test]
    fn compacted_history_preserves_role_alternation() {
        let history = build_compacted_history("summary", vec![Message::user_text("recent")]);
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].role, Role::User);
        assert_eq!(history[1].role, Role::Assistant);
        assert_eq!(history[2].role, Role::User);

        let empty_tail = build_compacted_history("summary", Vec::new());
        assert_eq!(empty_tail.len(), 2);
        assert_eq!(empty_tail[0].role, Role::User);
        assert_eq!(empty_tail[1].role, Role::Assistant);
    }

    #[test]
    fn non_ascii_token_estimation_weights_cjk_higher_than_ascii_byte_div_4() {
        let ascii_msg = Message::user_text("a".repeat(300));
        let cjk_msg = Message::user_text("中".repeat(100)); // 300 字节 UTF-8
        let ascii_tokens = estimate_message_tokens(&ascii_msg);
        let cjk_tokens = estimate_message_tokens(&cjk_msg);
        assert_eq!(ascii_tokens, 75 + 8);
        assert_eq!(cjk_tokens, 150 + 8);
        assert!(cjk_tokens > ascii_tokens);
    }

    #[test]
    fn format_transcript_caps_text_tool_input_and_total_length_utf8_safely() {
        let huge_text = "你好世界".repeat(2_000);
        let huge_json = format!(r#"{{"code":"{}"}}"#, "x".repeat(3_000));
        let msgs: Vec<Message> = (0..20)
            .flat_map(|_| {
                vec![
                    Message::user_text(huge_text.clone()),
                    Message::assistant(vec![ContentBlock::ToolUse {
                        id: ToolCallId::parse("c1").unwrap(),
                        name: "write".into(),
                        input_json: huge_json.clone(),
                    }]),
                ]
            })
            .collect();

        let transcript = format_transcript_for_summary(&msgs);
        assert!(transcript.contains("...[truncated]"));
        assert!(transcript.contains("...[transcript truncated]"));
        assert!(transcript.len() <= MAX_SUMMARY_TRANSCRIPT_BYTES + 128);
    }

    #[test]
    fn format_transcript_preserves_initial_goal_and_most_recent_turns_within_budget() {
        let mut msgs = vec![
            Message::user_text("INITIAL_GOAL_MARKER: refactor session storage"),
            Message::assistant(vec![ContentBlock::Text {
                text: "Acknowledged.".into(),
            }]),
        ];
        for i in 0..30 {
            msgs.push(Message::user_text(format!(
                "middle turn {i} {}",
                "filler ".repeat(300)
            )));
            msgs.push(Message::assistant(vec![ContentBlock::Text {
                text: format!("middle reply {i} {}", "detail ".repeat(300)),
            }]));
        }
        msgs.push(Message::user_text(
            "RECENT_DECISION_MARKER: keep append-only JSONL",
        ));
        msgs.push(Message::assistant(vec![ContentBlock::Text {
            text: "RECENT_FILE_MARKER: modified crates/oops-agent/src/session.rs".into(),
        }]));

        let transcript = format_transcript_for_summary(&msgs);
        assert!(transcript.contains("INITIAL_GOAL_MARKER"));
        assert!(
            transcript.contains("RECENT_DECISION_MARKER")
                && transcript.contains("RECENT_FILE_MARKER"),
            "recent pre-split turns were dropped from compaction transcript:\n{transcript}"
        );
        assert!(transcript.len() <= MAX_SUMMARY_TRANSCRIPT_BYTES + 128);
    }
}
