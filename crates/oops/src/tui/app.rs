use std::collections::VecDeque;
use std::str::FromStr;
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use oops_proto::{
    ApprovalDecision, ApprovalPreview, Command, ContentBlock, EntryId, Event, Message,
    PermissionMode, Role, SessionId, StopReason, TokenUsage, ToolCallId,
};

/// 弹窗弹出后的短防误触窗口，避免 busy 态打字瞬间误授权。
pub const APPROVAL_KEY_GUARD: Duration = Duration::from_millis(250);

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

pub struct App {
    pub model: String,
    pub workspace_display: String,
    pub session_id: Option<SessionId>,
    pub permission_mode: PermissionMode,
    pub usage: TokenUsage,
    pub busy: bool,
    pub show_thinking: bool,
    pub spinner_tick: usize,
    pub transcript: Vec<TranscriptItem>,
    pub scroll_from_bottom: u16,
    pub input: String,
    pub cursor: usize,
    pub pending_approvals: VecDeque<PendingApproval>,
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
            show_thinking: false,
            spinner_tick: 0,
            transcript: Vec::new(),
            scroll_from_bottom: 0,
            input: String::new(),
            cursor: 0,
            pending_approvals: VecDeque::new(),
        };
        app.hydrate_history(initial_history);
        app
    }

    pub fn current_approval(&self) -> Option<&PendingApproval> {
        self.pending_approvals.front()
    }

    fn hydrate_history(&mut self, history: &[Message]) {
        for msg in history {
            match msg.role {
                Role::User => {
                    let text: Vec<&str> = msg
                        .content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect();
                    if !text.is_empty() {
                        self.transcript.push(TranscriptItem::User(text.join("\n")));
                    }
                }
                Role::Assistant => {
                    let mut text = String::new();
                    let mut thinking = String::new();
                    for block in &msg.content {
                        match block {
                            ContentBlock::Text { text: t } => text.push_str(t),
                            ContentBlock::Thinking { text: t, .. } => thinking.push_str(t),
                            _ => {}
                        }
                    }
                    if !text.is_empty() || !thinking.is_empty() {
                        self.transcript
                            .push(TranscriptItem::Assistant { text, thinking });
                    }
                }
            }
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
                self.busy = true;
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
                if let Some(TranscriptItem::Tool {
                    output: slot,
                    is_error: err_slot,
                    ..
                }) = self.transcript.iter_mut().rev().find(|item| {
                    matches!(item, TranscriptItem::Tool { id: item_id, .. } if *item_id == id)
                }) {
                    *slot = Some(output);
                    *err_slot = is_error;
                } else {
                    self.transcript.push(TranscriptItem::Tool {
                        id,
                        name,
                        input_json: String::new(),
                        output: Some(output),
                        is_error,
                    });
                }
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
                self.busy = false;
                self.pending_approvals.clear();
                if usage.input_tokens > 0 || usage.output_tokens > 0 {
                    self.usage = usage;
                }
                if stop_reason == StopReason::Cancelled {
                    self.transcript.push(TranscriptItem::Notice {
                        text: "cancelled".into(),
                        is_error: false,
                    });
                }
            }
            Event::Compacted { kept_messages, .. } => {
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
                        let mark = if node.is_head { "*" } else { " " };
                        let parent = node
                            .parent_id
                            .as_ref()
                            .map(|p| p.as_str())
                            .unwrap_or("root");
                        self.transcript.push(TranscriptItem::Notice {
                            text: format!("{mark} {} <- {parent}: {}", node.id, node.preview),
                            is_error: false,
                        });
                    }
                }
            }
            Event::BranchSwitched {
                head,
                message_count,
            } => {
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("switched branch to {head} ({message_count} messages)"),
                    is_error: false,
                });
            }
            Event::Error { message, .. } => {
                self.busy = false;
                self.pending_approvals.clear();
                self.transcript.push(TranscriptItem::Notice {
                    text: message,
                    is_error: true,
                });
            }
            Event::ToolCallStarted { .. } | Event::ToolCallDelta { .. } | Event::Warning { .. } => {
            }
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
                    if self.busy {
                        return vec![UiAction::Send(Command::Cancel)];
                    }
                    return vec![UiAction::Send(Command::Shutdown), UiAction::Quit];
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
                    return Vec::new();
                }
                KeyCode::Char('j') => {
                    self.insert_char('\n');
                    return Vec::new();
                }
                _ => {}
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
            KeyCode::Backspace => self.delete_char_before(),
            KeyCode::Delete => self.delete_char_at(),
            KeyCode::Left => self.move_cursor_left(),
            KeyCode::Right => self.move_cursor_right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.input.len(),
            KeyCode::Char(c) => self.insert_char(c),
            _ => {}
        }

        Vec::new()
    }

    fn handle_approval_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        let Some(received_at) = self.pending_approvals.front().map(|m| m.received_at) else {
            return Vec::new();
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            if key.kind != KeyEventKind::Press {
                return Vec::new();
            }
            self.pending_approvals.clear();
            return vec![UiAction::Send(Command::Cancel)];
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
        self.input.clear();
        self.cursor = 0;
        self.scroll_from_bottom = 0;

        if !self.busy {
            if matches!(text.as_str(), "/quit" | "/exit") {
                return vec![UiAction::Send(Command::Shutdown), UiAction::Quit];
            }
            if text == "/clear" {
                self.transcript.clear();
                return Vec::new();
            }
            if text == "/compact" {
                self.transcript.push(TranscriptItem::Notice {
                    text: "compacting context...".into(),
                    is_error: false,
                });
                return vec![UiAction::Send(Command::Compact)];
            }
            if text == "/tree" {
                return vec![UiAction::Send(Command::Tree)];
            }
            if let Some(arg) = text.strip_prefix("/fork ") {
                let target = arg.trim();
                if !target.is_empty() {
                    return vec![UiAction::Send(Command::Fork {
                        entry_id: EntryId::new(target),
                    })];
                }
            }
            if let Some(arg) = text.strip_prefix("/mode ") {
                match PermissionMode::from_str(arg) {
                    Ok(mode) => {
                        self.permission_mode = mode;
                        self.transcript.push(TranscriptItem::Notice {
                            text: format!("permission mode -> {mode}"),
                            is_error: false,
                        });
                        return vec![UiAction::Send(Command::SetPermissionMode { mode })];
                    }
                    Err(err) => {
                        self.transcript.push(TranscriptItem::Notice {
                            text: err,
                            is_error: true,
                        });
                        return Vec::new();
                    }
                }
            }
            self.transcript.push(TranscriptItem::User(text.clone()));
            self.busy = true;
            return vec![UiAction::Send(Command::Prompt { text })];
        }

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
        if let Some(TranscriptItem::Assistant { text, .. }) = self.transcript.last_mut() {
            text.push_str(delta);
        } else {
            self.transcript.push(TranscriptItem::Assistant {
                text: delta.to_owned(),
                thinking: String::new(),
            });
        }
    }

    fn append_assistant_thinking(&mut self, delta: &str) {
        if let Some(TranscriptItem::Assistant { thinking, .. }) = self.transcript.last_mut() {
            thinking.push_str(delta);
        } else {
            self.transcript.push(TranscriptItem::Assistant {
                text: String::new(),
                thinking: delta.to_owned(),
            });
        }
    }

    fn insert_char(&mut self, c: char) {
        self.input.insert(self.cursor, c);
        self.cursor += c.len_utf8();
    }

    fn delete_char_before(&mut self) {
        if self.cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.input, self.cursor);
        self.input.drain(prev..self.cursor);
        self.cursor = prev;
    }

    fn delete_char_at(&mut self) {
        if self.cursor >= self.input.len() {
            return;
        }
        let next = next_char_boundary(&self.input, self.cursor);
        self.input.drain(self.cursor..next);
    }

    fn move_cursor_left(&mut self) {
        if self.cursor > 0 {
            self.cursor = prev_char_boundary(&self.input, self.cursor);
        }
    }

    fn move_cursor_right(&mut self) {
        if self.cursor < self.input.len() {
            self.cursor = next_char_boundary(&self.input, self.cursor);
        }
    }
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.saturating_sub(1);
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = (idx + 1).min(s.len());
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}
