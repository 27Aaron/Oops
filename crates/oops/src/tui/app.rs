use std::collections::VecDeque;
use std::ffi::OsStr;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use oops_proto::{
    ApprovalDecision, ApprovalPreview, Command, ContentBlock, Event, Message, PermissionMode, Role,
    SessionId, StopReason, TokenUsage, ToolCallId,
};

use ratatui::text::Line;

use crate::interactive::{
    SlashCommand, format_tree_node, parse_slash_command, sanitize_paste_text,
    sanitize_terminal_text,
};
use crate::tui::history::InputHistory;

/// 审批弹窗弹出后的防误触窗口，避免运行中输入按键误授权。
pub const APPROVAL_KEY_GUARD: Duration = Duration::from_millis(250);
const MAX_PASTE_BYTES: usize = 64 * 1024;
const MAX_TOOL_OUTPUT_PREVIEW_LINES: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    Send(Command),
    Quit,
}

#[derive(Debug, Clone)]
pub enum TranscriptItem {
    User(String),
    Assistant {
        text: String,
        thinking: String,
    },
    Tool {
        id: ToolCallId,
        name: String,
        input_json: String,
        output: Option<String>,
        is_error: bool,
    },
    Notice {
        text: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub tool_use_id: ToolCallId,
    pub tool_name: String,
    pub preview: ApprovalPreview,
    pub scroll: u16,
    pub received_at: Instant,
}

#[derive(Default)]
pub(crate) struct TranscriptRenderCache {
    pub(crate) width: usize,
    pub(crate) no_color: bool,
    pub(crate) show_thinking: bool,
    pub(crate) entries: Vec<Option<Vec<Line<'static>>>>,
}

pub struct App {
    pub model: String,
    pub workspace_display: String,
    pub session_id: Option<SessionId>,
    pub permission_mode: PermissionMode,
    pub usage: TokenUsage,
    pub busy: bool,
    pub in_turn: bool,
    pub compacting: bool,
    pub cancel_requested: bool,
    pub show_thinking: bool,
    pub no_color: bool,
    pub spinner_tick: usize,
    pub transcript: Vec<TranscriptItem>,
    pub scroll_from_bottom: u16,
    pub input: String,
    pub cursor: usize,
    pub history: InputHistory,
    pub pending_approvals: VecDeque<PendingApproval>,
    assistant_open: bool,
    pub(crate) render_cache: TranscriptRenderCache,
}

pub fn no_color_from_env_val(val: Option<&OsStr>) -> bool {
    val.is_some_and(|v| !v.is_empty())
}

pub fn no_color_enabled() -> bool {
    no_color_from_env_val(std::env::var_os("NO_COLOR").as_deref())
}

impl App {
    pub fn new(
        model: String,
        workspace_display: String,
        permission_mode: PermissionMode,
        initial_history: &[Message],
    ) -> Self {
        let mut app = Self {
            model,
            workspace_display,
            session_id: None,
            permission_mode,
            usage: TokenUsage::default(),
            busy: false,
            in_turn: false,
            compacting: false,
            cancel_requested: false,
            show_thinking: false,
            no_color: false,
            spinner_tick: 0,
            transcript: Vec::new(),
            scroll_from_bottom: 0,
            input: String::new(),
            cursor: 0,
            history: InputHistory::default(),
            pending_approvals: VecDeque::new(),
            assistant_open: false,
            render_cache: TranscriptRenderCache::default(),
        };
        app.hydrate_history(initial_history);
        app
    }

    pub fn set_history(&mut self, history: InputHistory) {
        self.history = history;
    }

    pub fn take_history(&mut self) -> InputHistory {
        std::mem::take(&mut self.history)
    }

    fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.render_cache.entries.clear();
        self.assistant_open = false;
    }

    fn invalidate_render_item(&mut self, idx: usize) {
        if let Some(slot) = self.render_cache.entries.get_mut(idx) {
            *slot = None;
        }
    }

    /// 处理终端括号粘贴：统一换行、剥离 ANSI 转义序列与控制字符并按上限插入光标处。
    pub fn handle_paste(&mut self, raw: &str) {
        if !self.pending_approvals.is_empty() || raw.is_empty() {
            return;
        }
        let sanitized = sanitize_paste_text(raw);
        let cut = sanitized.floor_char_boundary(MAX_PASTE_BYTES);
        let clean = &sanitized[..cut];
        if clean.is_empty() {
            return;
        }
        self.history.reset_navigation();
        self.input.insert_str(self.cursor, clean);
        self.cursor += clean.len();
    }

    pub fn current_approval(&self) -> Option<&PendingApproval> {
        self.pending_approvals.front()
    }

    fn hydrate_history(&mut self, history: &[Message]) {
        for msg in history {
            match msg.role {
                Role::User => {
                    let mut text_parts = Vec::new();
                    for block in &msg.content {
                        match block {
                            ContentBlock::Text { text } => text_parts.push(text.as_str()),
                            ContentBlock::ToolResult {
                                tool_use_id,
                                content,
                                is_error,
                            } => {
                                self.record_tool_result(
                                    tool_use_id.clone(),
                                    "tool".to_owned(),
                                    content.clone(),
                                    *is_error,
                                );
                            }
                            _ => {}
                        }
                    }
                    if !text_parts.is_empty() {
                        self.transcript
                            .push(TranscriptItem::User(text_parts.join("\n")));
                    }
                }
                Role::Assistant => {
                    let mut text = String::new();
                    let mut thinking = String::new();
                    let mut tools = Vec::new();
                    for block in &msg.content {
                        match block {
                            ContentBlock::Text { text: t } => text.push_str(t),
                            ContentBlock::Thinking { text: t, .. } => thinking.push_str(t),
                            ContentBlock::ToolUse {
                                id,
                                name,
                                input_json,
                            } => tools.push(TranscriptItem::Tool {
                                id: id.clone(),
                                name: name.clone(),
                                input_json: input_json.clone(),
                                output: None,
                                is_error: false,
                            }),
                            _ => {}
                        }
                    }
                    if !text.is_empty() || !thinking.is_empty() {
                        self.transcript
                            .push(TranscriptItem::Assistant { text, thinking });
                    }
                    self.transcript.extend(tools);
                }
            }
        }
    }

    fn record_tool_result(
        &mut self,
        id: ToolCallId,
        fallback_name: String,
        output: String,
        is_error: bool,
    ) {
        let preview_output = trim_tool_output_preview(&output);
        if let Some(idx) = self.transcript.iter().rposition(
            |item| matches!(item, TranscriptItem::Tool { id: item_id, .. } if *item_id == id),
        ) {
            if let TranscriptItem::Tool {
                output: slot,
                is_error: err_slot,
                ..
            } = &mut self.transcript[idx]
            {
                *slot = Some(preview_output);
                *err_slot = is_error;
            }
            self.invalidate_render_item(idx);
        } else {
            self.assistant_open = false;
            self.transcript.push(TranscriptItem::Tool {
                id,
                name: fallback_name,
                input_json: String::new(),
                output: Some(preview_output),
                is_error,
            });
        }
    }

    pub fn on_tick(&mut self) {
        if self.busy {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
        }
    }

    pub fn apply_event(&mut self, event: Event) {
        match event {
            Event::SessionOpened { session_id } => {
                self.session_id = Some(session_id);
            }
            Event::TurnStarted { .. } => {
                self.in_turn = true;
                self.busy = true;
                self.cancel_requested = false;
                self.assistant_open = false;
            }
            Event::TextDelta { text } => {
                self.append_assistant_text(&text);
            }
            Event::ThinkingDelta { text } => {
                self.append_assistant_thinking(&text);
            }
            Event::ToolCallCompleted {
                id,
                name,
                input_json,
            } => {
                self.assistant_open = false;
                self.transcript.push(TranscriptItem::Tool {
                    id,
                    name,
                    input_json,
                    output: None,
                    is_error: false,
                });
            }
            Event::ApprovalRequired {
                tool_use_id,
                tool_name,
                preview,
            } => {
                self.pending_approvals.push_back(PendingApproval {
                    tool_use_id,
                    tool_name,
                    preview,
                    scroll: 0,
                    received_at: Instant::now(),
                });
            }
            Event::ToolExecutionCompleted {
                id,
                name,
                output,
                is_error,
            } => {
                self.record_tool_result(id, name, output, is_error);
            }
            Event::UsageUpdated { usage } => {
                self.usage = usage;
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                reason,
            } => {
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("retry {attempt}/{max_attempts} in {delay_ms}ms: {reason}"),
                    is_error: false,
                });
            }
            Event::TurnCompleted {
                stop_reason, usage, ..
            } => {
                self.in_turn = false;
                self.compacting = false;
                self.busy = false;
                self.cancel_requested = false;
                self.assistant_open = false;
                self.pending_approvals.clear();
                if usage.input_tokens > 0 || usage.output_tokens > 0 {
                    self.usage = usage;
                }
                if stop_reason == StopReason::Cancelled {
                    self.transcript.push(TranscriptItem::Notice {
                        text: "cancelled".into(),
                        is_error: false,
                    });
                } else if stop_reason == StopReason::MaxTurns {
                    self.transcript.push(TranscriptItem::Notice {
                        text: "stopped: max_turns limit reached".into(),
                        is_error: true,
                    });
                }
            }
            Event::Compacted { kept_messages, .. } => {
                if self.compacting {
                    self.compacting = false;
                    self.busy = self.in_turn;
                    self.cancel_requested = false;
                }
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("compacted context (kept {kept_messages} recent messages)"),
                    is_error: false,
                });
            }
            Event::SessionTree { nodes, .. } => {
                if nodes.is_empty() {
                    self.transcript.push(TranscriptItem::Notice {
                        text: "session tree is empty".into(),
                        is_error: false,
                    });
                } else {
                    for node in nodes {
                        self.transcript.push(TranscriptItem::Notice {
                            text: format_tree_node(&node),
                            is_error: false,
                        });
                    }
                }
            }
            Event::BranchSwitched {
                head,
                message_count,
            } => {
                self.clear_transcript();
                self.scroll_from_bottom = 0;
                self.transcript.push(TranscriptItem::Notice {
                    text: format!(
                        "switched branch to {head} ({message_count} messages; cleared previous branch view)"
                    ),
                    is_error: false,
                });
            }
            Event::Warning { message } => {
                self.assistant_open = false;
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("warning: {message}"),
                    is_error: false,
                });
            }
            Event::Error { code, message, .. } => {
                self.in_turn = false;
                self.compacting = false;
                self.busy = false;
                self.cancel_requested = false;
                self.assistant_open = false;
                self.pending_approvals.clear();
                self.transcript.push(TranscriptItem::Notice {
                    text: message,
                    is_error: code != oops_proto::ErrorCode::Cancelled,
                });
            }
            Event::ToolCallStarted { .. } | Event::ToolCallDelta { .. } => {}
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<UiAction> {
        self.handle_key_at(key, Instant::now())
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        if !self.pending_approvals.is_empty() {
            return self.handle_approval_key_at(key, now);
        }

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('c') => {
                    return self.handle_ctrl_c();
                }
                KeyCode::Char('t') => {
                    self.show_thinking = !self.show_thinking;
                    self.transcript.push(TranscriptItem::Notice {
                        text: format!(
                            "thinking display: {}",
                            if self.show_thinking { "on" } else { "off" }
                        ),
                        is_error: false,
                    });
                    return Vec::new();
                }
                KeyCode::Char('u') => {
                    self.input.clear();
                    self.cursor = 0;
                    self.history.reset_navigation();
                    return Vec::new();
                }
                KeyCode::Char('j') => {
                    self.insert_char('\n');
                    return Vec::new();
                }
                _ => return Vec::new(),
            }
        }

        match key.code {
            KeyCode::Esc => {
                if self.busy {
                    return vec![UiAction::Send(Command::Cancel)];
                }
            }
            KeyCode::BackTab => {
                let next = self.permission_mode.next();
                self.permission_mode = next;
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("permission mode -> {next}"),
                    is_error: false,
                });
                return vec![UiAction::Send(Command::SetPermissionMode { mode: next })];
            }
            KeyCode::PageUp => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(8);
            }
            KeyCode::PageDown => {
                self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(8);
            }
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.insert_char('\n');
                } else if key.modifiers.contains(KeyModifiers::ALT) {
                    return self.submit_input(true);
                } else {
                    return self.submit_input(false);
                }
            }
            KeyCode::Up => {
                if !self.history.is_navigating() && self.move_cursor_vertical(-1) {
                    return Vec::new();
                }
                if let Some(prev) = self.history.prev(&self.input) {
                    self.input = prev;
                    self.cursor = self.input.len();
                }
            }
            KeyCode::Down => {
                if !self.history.is_navigating() && self.move_cursor_vertical(1) {
                    return Vec::new();
                }
                if let Some(next) = self.history.next() {
                    self.input = next;
                    self.cursor = self.input.len();
                }
            }
            KeyCode::Backspace => self.delete_char_before(),
            KeyCode::Delete => self.delete_char_at(),
            KeyCode::Left => self.move_cursor_left(),
            KeyCode::Right => self.move_cursor_right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => self.insert_char(c),
            _ => {}
        }

        Vec::new()
    }

    fn handle_ctrl_c(&mut self) -> Vec<UiAction> {
        if self.busy {
            self.pending_approvals.clear();
            if self.cancel_requested {
                return vec![UiAction::Send(Command::Shutdown), UiAction::Quit];
            }
            self.cancel_requested = true;
            self.transcript.push(TranscriptItem::Notice {
                text: "cancelling... press Ctrl-C again to force quit".into(),
                is_error: false,
            });
            return vec![UiAction::Send(Command::Cancel)];
        }
        vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
    }

    fn handle_approval_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        let Some(received_at) = self.pending_approvals.front().map(|m| m.received_at) else {
            return Vec::new();
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if key.kind != KeyEventKind::Press {
                return Vec::new();
            }
            return self.handle_ctrl_c();
        }

        match key.code {
            KeyCode::Up | KeyCode::Char('k') => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.scroll = modal.scroll.saturating_sub(1);
                }
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.scroll = modal.scroll.saturating_add(1);
                }
                Vec::new()
            }
            KeyCode::PageUp => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.scroll = modal.scroll.saturating_sub(8);
                }
                Vec::new()
            }
            KeyCode::PageDown => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.scroll = modal.scroll.saturating_add(8);
                }
                Vec::new()
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc
                if key.kind == KeyEventKind::Press
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if let Some(approval) = self.pending_approvals.pop_front() {
                    vec![UiAction::Send(Command::ApproveTool {
                        tool_use_id: approval.tool_use_id,
                        decision: ApprovalDecision::Deny { reason: None },
                    })]
                } else {
                    Vec::new()
                }
            }
            KeyCode::Char('y') | KeyCode::Char('Y')
                if key.kind == KeyEventKind::Press
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if now.saturating_duration_since(received_at) < APPROVAL_KEY_GUARD {
                    return Vec::new();
                }
                if let Some(approval) = self.pending_approvals.pop_front() {
                    vec![UiAction::Send(Command::ApproveTool {
                        tool_use_id: approval.tool_use_id,
                        decision: ApprovalDecision::AllowOnce,
                    })]
                } else {
                    Vec::new()
                }
            }
            KeyCode::Char('A')
                if key.kind == KeyEventKind::Press
                    && !key
                        .modifiers
                        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                if now.saturating_duration_since(received_at) < APPROVAL_KEY_GUARD {
                    return Vec::new();
                }
                if let Some(approval) = self.pending_approvals.pop_front() {
                    vec![UiAction::Send(Command::ApproveTool {
                        tool_use_id: approval.tool_use_id,
                        decision: ApprovalDecision::AllowSession,
                    })]
                } else {
                    Vec::new()
                }
            }
            _ => Vec::new(),
        }
    }

    fn submit_input(&mut self, as_follow_up: bool) -> Vec<UiAction> {
        let text = self.input.trim().to_owned();
        if text.is_empty() {
            return Vec::new();
        }
        self.history.push(&text);
        self.input.clear();
        self.cursor = 0;
        self.scroll_from_bottom = 0;

        if let Some(slash) = parse_slash_command(&text, true) {
            return match slash {
                SlashCommand::Exit => vec![UiAction::Send(Command::Shutdown), UiAction::Quit],
                SlashCommand::Clear => {
                    self.clear_transcript();
                    Vec::new()
                }
                SlashCommand::Mode(mode) => {
                    self.permission_mode = mode;
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::Notice {
                        text: format!("permission mode -> {mode}"),
                        is_error: false,
                    });
                    vec![UiAction::Send(Command::SetPermissionMode { mode })]
                }
                SlashCommand::Error(err) => {
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::Notice {
                        text: err,
                        is_error: true,
                    });
                    Vec::new()
                }
                SlashCommand::Compact | SlashCommand::Tree | SlashCommand::Fork(_) if self.busy => {
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::Notice {
                        text: "wait for the active operation to finish (or press Esc to cancel)"
                            .into(),
                        is_error: true,
                    });
                    Vec::new()
                }
                SlashCommand::Compact => {
                    self.busy = true;
                    self.compacting = true;
                    self.cancel_requested = false;
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::Notice {
                        text: "compacting context...".into(),
                        is_error: false,
                    });
                    vec![UiAction::Send(Command::Compact)]
                }
                SlashCommand::Tree => vec![UiAction::Send(Command::Tree)],
                SlashCommand::Fork(entry_id) => vec![UiAction::Send(Command::Fork { entry_id })],
            };
        }

        if !self.busy {
            self.assistant_open = false;
            self.transcript.push(TranscriptItem::User(text.clone()));
            self.busy = true;
            self.cancel_requested = false;
            return vec![UiAction::Send(Command::Prompt { text })];
        }

        self.assistant_open = false;
        if as_follow_up {
            self.transcript.push(TranscriptItem::Notice {
                text: format!("[follow-up queued] {text}"),
                is_error: false,
            });
            vec![UiAction::Send(Command::FollowUp { text })]
        } else {
            self.transcript.push(TranscriptItem::Notice {
                text: format!("[steer] {text}"),
                is_error: false,
            });
            vec![UiAction::Send(Command::Steer { text })]
        }
    }

    fn append_assistant_text(&mut self, delta: &str) {
        if self.assistant_open
            && let Some(TranscriptItem::Assistant { text, .. }) = self.transcript.last_mut()
        {
            text.push_str(delta);
            let last_idx = self.transcript.len().saturating_sub(1);
            self.invalidate_render_item(last_idx);
        } else {
            self.assistant_open = true;
            self.transcript.push(TranscriptItem::Assistant {
                text: delta.to_owned(),
                thinking: String::new(),
            });
        }
    }

    fn append_assistant_thinking(&mut self, delta: &str) {
        if self.assistant_open
            && let Some(TranscriptItem::Assistant { thinking, .. }) = self.transcript.last_mut()
        {
            thinking.push_str(delta);
            let last_idx = self.transcript.len().saturating_sub(1);
            self.invalidate_render_item(last_idx);
        } else {
            self.assistant_open = true;
            self.transcript.push(TranscriptItem::Assistant {
                text: String::new(),
                thinking: delta.to_owned(),
            });
        }
    }

    fn insert_char(&mut self, c: char) {
        self.history.reset_navigation();
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn delete_char_before(&mut self) {
        if self.cursor == 0 {
            return;
        }
        self.history.reset_navigation();
        let prev = self
            .input
            .floor_char_boundary(self.cursor.saturating_sub(1));
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete_char_at(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        self.history.reset_navigation();
        let next = self
            .input
            .ceil_char_boundary((self.cursor + 1).min(self.input.len()));
        self.input.drain(self.cursor..next);
    }

    fn move_cursor_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = self
                .input
                .floor_char_boundary(self.cursor.saturating_sub(1));
        }
    }

    fn move_cursor_right(&mut self) {
        if self.cursor < self.input.len() {
            self.cursor = self
                .input
                .ceil_char_boundary((self.cursor + 1).min(self.input.len()));
        }
    }

    /// 在多行输入草稿中按行上下移动光标；若已在首/末行则返回 `false` 以便回退到历史记录翻阅。
    fn move_cursor_vertical(&mut self, dir: isize) -> bool {
        if !self.input.contains('\n') {
            return false;
        }
        let clamped = self.cursor.min(self.input.len());
        let line_start = self.input[..clamped].rfind('\n').map_or(0, |idx| idx + 1);
        let line_end = self.input[clamped..]
            .find('\n')
            .map_or(self.input.len(), |rel| clamped + rel);
        let col_chars = self.input[line_start..clamped].chars().count();

        let (target_start, target_end) = if dir < 0 {
            if line_start == 0 {
                return false;
            }
            let prev_end = line_start - 1;
            let prev_start = self.input[..prev_end].rfind('\n').map_or(0, |idx| idx + 1);
            (prev_start, prev_end)
        } else {
            if line_end >= self.input.len() {
                return false;
            }
            let next_start = line_end + 1;
            let next_end = self.input[next_start..]
                .find('\n')
                .map_or(self.input.len(), |rel| next_start + rel);
            (next_start, next_end)
        };

        let target_line = &self.input[target_start..target_end];
        let byte_offset = target_line
            .char_indices()
            .nth(col_chars)
            .map_or(target_line.len(), |(off, _)| off);
        self.cursor = target_start + byte_offset;
        true
    }
}

fn trim_tool_output_preview(raw: &str) -> String {
    let clean = sanitize_terminal_text(raw);
    let mut lines = clean.lines();
    let mut kept: Vec<&str> = lines.by_ref().take(MAX_TOOL_OUTPUT_PREVIEW_LINES).collect();
    if lines.next().is_some() {
        kept.push("...");
    }
    kept.join("\n")
}

#[cfg(test)]
mod tests {
    use oops_proto::{EntryId, TurnId};

    use super::*;

    fn type_and_enter(app: &mut App, text: &str) -> Vec<UiAction> {
        for c in text.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
    }

    #[test]
    fn ignores_unhandled_ctrl_and_alt_combos_instead_of_inserting_chars() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::ALT));
        app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::NONE));
        assert_eq!(app.input, "z");
    }

    #[test]
    fn double_ctrl_c_and_quit_command_work_while_busy() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(1),
        });
        assert!(app.busy);

        let first = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(first, vec![UiAction::Send(Command::Cancel)]);
        assert!(app.cancel_requested);

        let second = app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(
            second,
            vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
        );

        let mut app2 = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app2.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(2),
        });
        assert_eq!(
            type_and_enter(&mut app2, "/quit"),
            vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
        );
        assert_eq!(
            type_and_enter(&mut app2, "/exit"),
            vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
        );
    }

    #[test]
    fn warning_event_keeps_busy_and_pending_approvals() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(1),
        });
        app.apply_event(Event::ApprovalRequired {
            tool_use_id: ToolCallId::parse("c1").unwrap(),
            tool_name: "bash".into(),
            preview: ApprovalPreview::Generic {
                summary: "cmd".into(),
            },
        });
        app.apply_event(Event::Warning {
            message: "auto compaction skipped".into(),
        });
        assert!(app.busy);
        assert_eq!(app.pending_approvals.len(), 1);
        assert!(matches!(
            app.transcript.last(),
            Some(TranscriptItem::Notice { text, is_error: false }) if text.contains("auto compaction skipped")
        ));
    }

    #[test]
    fn bare_slash_commands_do_not_fall_through_to_llm() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        assert!(type_and_enter(&mut app, "/fork").is_empty());
        assert!(!app.busy);
        assert!(type_and_enter(&mut app, "/mode").is_empty());
        assert!(!app.busy);
        assert!(type_and_enter(&mut app, "/fork a b").is_empty());
        assert!(!app.busy);
        assert!(type_and_enter(&mut app, "/quit extra").is_empty());
        assert!(!app.busy);
    }

    #[test]
    fn compact_sets_busy_and_clears_only_when_not_in_turn() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let actions = type_and_enter(&mut app, "/compact");
        assert_eq!(actions, vec![UiAction::Send(Command::Compact)]);
        assert!(app.busy);
        assert!(app.compacting);

        app.apply_event(Event::Compacted {
            entry_id: None,
            summary: "ok".into(),
            kept_messages: 2,
        });
        assert!(!app.busy);
        assert!(!app.compacting);

        app.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(1),
        });
        app.apply_event(Event::Compacted {
            entry_id: None,
            summary: "auto".into(),
            kept_messages: 4,
        });
        assert!(app.busy);

        let mut app_cancel = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        assert_eq!(
            type_and_enter(&mut app_cancel, "/compact"),
            vec![UiAction::Send(Command::Compact)]
        );
        assert!(app_cancel.busy && app_cancel.compacting);
        app_cancel.apply_event(Event::Error {
            code: oops_proto::ErrorCode::Cancelled,
            message: "compaction cancelled".into(),
            retryable: false,
        });
        assert!(!app_cancel.busy && !app_cancel.compacting);
        assert!(matches!(
            app_cancel.transcript.last(),
            Some(TranscriptItem::Notice {
                is_error: false,
                ..
            })
        ));
    }

    #[test]
    fn hydrate_history_preserves_tools_and_branch_switch_clears_stale_view() {
        let history = vec![
            Message::user_text("read lib.rs"),
            Message {
                role: Role::Assistant,
                content: vec![
                    ContentBlock::Text {
                        text: "Checking file".into(),
                    },
                    ContentBlock::ToolUse {
                        id: ToolCallId::parse("call-1").unwrap(),
                        name: "read".into(),
                        input_json: r#"{"path":"src/lib.rs"}"#.into(),
                    },
                ],
            },
            Message {
                role: Role::User,
                content: vec![ContentBlock::ToolResult {
                    tool_use_id: ToolCallId::parse("call-1").unwrap(),
                    content: "1| pub fn hi() {}".into(),
                    is_error: false,
                }],
            },
        ];

        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &history);
        assert!(app.transcript.iter().any(|item| matches!(
            item,
            TranscriptItem::Tool { id, name, output: Some(out), is_error: false, .. }
            if *id == ToolCallId::parse("call-1").unwrap() && name == "read" && out.contains("pub fn hi")
        )));

        app.scroll_from_bottom = 12;
        app.apply_event(Event::BranchSwitched {
            head: EntryId::from_seq(5),
            message_count: 2,
        });
        assert_eq!(app.scroll_from_bottom, 0);
        assert_eq!(app.transcript.len(), 1);
        assert!(matches!(
            &app.transcript[0],
            TranscriptItem::Notice { text, is_error: false } if text.contains("e-5")
        ));

        app.apply_event(Event::TurnCompleted {
            turn_id: TurnId::from_seq(1),
            stop_reason: StopReason::MaxTurns,
            usage: TokenUsage::default(),
        });
        assert!(matches!(
            app.transcript.last(),
            Some(TranscriptItem::Notice { text, is_error: true }) if text.contains("max_turns")
        ));
    }

    #[test]
    fn paste_normalizes_newlines_and_history_recalls_previous_prompts() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.handle_paste("\x1b[31mfirst\x1b[0m\r\n\x07\u{202E}line");
        assert_eq!(app.input, "first\nline");
        let actions = app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            actions,
            vec![UiAction::Send(Command::Prompt {
                text: "first\nline".into()
            })]
        );

        app.input = "draft".into();
        app.cursor = app.input.len();
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "first\nline");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert_eq!(app.input, "draft");
    }

    #[test]
    fn busy_slash_commands_never_leak_to_steer_and_followup_turns_do_not_merge_bubbles() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        app.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(1),
        });
        app.apply_event(Event::TextDelta {
            text: "first turn reply".into(),
        });

        // 运行中输入 /mode 应立即切换模式，输入 /compact 或 /tree 应本地拦截而非作为 Steer 发给模型。
        assert_eq!(
            type_and_enter(&mut app, "/mode yolo"),
            vec![UiAction::Send(Command::SetPermissionMode {
                mode: PermissionMode::Yolo
            })]
        );
        assert_eq!(app.permission_mode, PermissionMode::Yolo);
        assert!(type_and_enter(&mut app, "/compact").is_empty());
        assert!(type_and_enter(&mut app, "/tree").is_empty());

        app.apply_event(Event::TurnCompleted {
            turn_id: TurnId::from_seq(1),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        });
        // FollowUp 触发的新回合不得直接拼接到上一轮 Assistant 气泡末尾。
        app.apply_event(Event::TurnStarted {
            turn_id: TurnId::from_seq(2),
        });
        app.apply_event(Event::TextDelta {
            text: "second turn reply".into(),
        });

        let assistant_texts: Vec<&str> = app
            .transcript
            .iter()
            .filter_map(|item| match item {
                TranscriptItem::Assistant { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            assistant_texts,
            vec!["first turn reply", "second turn reply"]
        );
    }

    #[test]
    fn multiline_draft_moves_cursor_across_lines_before_recalling_history() {
        let mut app = App::new("m".into(), "/ws".into(), PermissionMode::Default, &[]);
        let _ = type_and_enter(&mut app, "older history");
        app.apply_event(Event::TurnCompleted {
            turn_id: TurnId::from_seq(1),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage::default(),
        });

        app.handle_paste("alpha\nbeta");
        assert_eq!(app.input, "alpha\nbeta");
        assert_eq!(app.cursor, "alpha\nbeta".len());

        // 光标位于第 2 行时按 Up 应移回第 1 行而非覆盖多行草稿。
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        assert_eq!(app.input, "alpha\nbeta");
        assert!(app.cursor <= "alpha".len());
    }
}
