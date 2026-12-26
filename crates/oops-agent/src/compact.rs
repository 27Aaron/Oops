use std::sync::Arc;

use oops_proto::{ContentBlock, Message, OopsError, Role};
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

/// ASCII 按 1x 字节、非 ASCII（如 CJK）按 2x 字节加权，避免低估中文 token 占用。
fn weighted_byte_len(text: &str) -> usize {
    let non_ascii = text.bytes().filter(|b| !b.is_ascii()).count();
    text.len().saturating_add(non_ascii)
}

pub(crate) fn estimate_messages_tokens(messages: &[Message]) -> u64 {
    messages.iter().map(estimate_message_tokens).sum()
}

/// 上下文达到窗口 80% 时返回 `true`。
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

/// 保留末尾约 `keep_recent_tokens` 原文，切分点仅落在非 `ToolResult` 的 `User` 边界。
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
    // 保持 user/assistant 严格交替；kept_tail 为空时同样补齐合成 Assistant，避免下次 Prompt 连续 User。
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
    let drain = tokio::spawn(async move { while sink_rx.recv().await.is_some() {} });

    let resp = provider.stream_completion(&req, &sink_tx, cancel).await;
    drop(sink_tx);
    let _ = drain.await;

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
    let mut out = String::from("Conversation to summarize:\n\n");
    for msg in messages {
        let role = match msg.role {
            Role::User => "USER",
            Role::Assistant => "ASSISTANT",
        };
        if !push_within_budget(&mut out, &format!("{role}:\n")) {
            return out;
        }
        for block in &msg.content {
            let chunk = match block {
                ContentBlock::Text { text } => {
                    let preview = truncate_utf8(text, MAX_SUMMARY_TEXT_BYTES);
                    format!("{preview}\n")
                }
                ContentBlock::Thinking { .. } => continue,
                ContentBlock::ToolUse {
                    name, input_json, ..
                } => {
                    let preview = truncate_utf8(input_json, MAX_SUMMARY_TOOL_INPUT_BYTES);
                    format!("[tool_use {name}] {preview}\n")
                }
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    let preview = truncate_utf8(content, MAX_SUMMARY_TOOL_RESULT_BYTES);
                    let tag = if *is_error { "tool_err" } else { "tool_ok" };
                    format!("[{tag}] {preview}\n")
                }
            };
            if !push_within_budget(&mut out, &chunk) {
                return out;
            }
        }
        if !push_within_budget(&mut out, "\n") {
            return out;
        }
    }
    out
}

fn push_within_budget(out: &mut String, chunk: &str) -> bool {
    const TRUNC_MARKER: &str = "\n...[transcript truncated]\n";
    if out.len().saturating_add(chunk.len()) <= MAX_SUMMARY_TRANSCRIPT_BYTES {
        out.push_str(chunk);
        return true;
    }
    let remaining = MAX_SUMMARY_TRANSCRIPT_BYTES.saturating_sub(out.len());
    if remaining > 0 {
        let cut = chunk.floor_char_boundary(remaining);
        out.push_str(&chunk[..cut]);
    }
    out.push_str(TRUNC_MARKER);
    false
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
        let cjk_msg = Message::user_text("中".repeat(100)); // 300 UTF-8 bytes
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
        assert!(transcript.len() <= MAX_SUMMARY_TRANSCRIPT_BYTES + 64);
    }
}
