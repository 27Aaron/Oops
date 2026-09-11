use std::path::Path;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Event, HistoryItem, ProviderKind, SessionId,
    TokenUsage, ToolCallId, ToolKind, TurnId,
};

const MAX_LIVE_TOOL_OUTPUT_BYTES: usize = 64 * 1024;

/// Side effect requested by the pure TUI state machine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppEffect {
    /// Dispatch a protocol command to `oops-agent`.
    SendCommand(Command),
    /// Exit the TUI cleanly and restore terminal state.
    Quit,
}

/// Execution state of a tool entry shown in the transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolStatus {
    Running,
    Succeeded,
    Failed,
}

/// Single entry in the main single-column conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptItem {
    User(String),
    Thinking {
        content: String,
        expanded: bool,
    },
    Assistant(String),
    Tool {
        tool_call_id: ToolCallId,
        tool: ToolKind,
        summary: String,
        diff_preview: Option<String>,
        output: String,
        status: ToolStatus,
        expanded: bool,
    },
    Error(String),
}

/// Interactive approval modal state displayed over the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ApprovalModal {
    pub request: ApprovalRequest,
    pub scroll: u16,
    pub max_scroll: u16,
    pub feedback_mode: bool,
    pub feedback_input: String,
}

/// Multi-line UTF-8-safe prompt composer.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Composer {
    text: String,
    /// Byte offset into `text` (always on a valid UTF-8 char boundary).
    cursor: usize,
}

impl Composer {
    #[must_use]
    pub fn text(&self) -> &str {
        &self.text
    }

    #[must_use]
    pub fn cursor_byte(&self) -> usize {
        self.cursor
    }

    pub fn insert_char(&mut self, ch: char) {
        self.text.insert(self.cursor, ch);
        self.cursor += ch.len_utf8();
    }

    pub fn insert_str(&mut self, raw: &str) {
        let mut normalized = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            match ch {
                '\r' => {
                    if chars.peek() == Some(&'\n') {
                        chars.next();
                    }
                    normalized.push('\n');
                }
                '\n' => normalized.push('\n'),
                '\t' => normalized.push_str("    "),
                c if c.is_control() => {}
                c => normalized.push(c),
            }
        }
        if normalized.is_empty() {
            return;
        }
        self.text.insert_str(self.cursor, &normalized);
        self.cursor += normalized.len();
    }

    pub fn insert_newline(&mut self) {
        self.insert_char('\n');
    }

    pub fn backspace(&mut self) {
        if self.cursor == 0 {
            return;
        }
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.text.drain(prev_idx..self.cursor);
            self.cursor = prev_idx;
        }
    }

    pub fn delete(&mut self) {
        if self.cursor >= self.text.len() {
            return;
        }
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.text.drain(self.cursor..self.cursor + ch.len_utf8());
        }
    }

    pub fn move_left(&mut self) {
        if let Some((prev_idx, _)) = self.text[..self.cursor].char_indices().next_back() {
            self.cursor = prev_idx;
        }
    }

    pub fn move_right(&mut self) {
        if let Some(ch) = self.text[self.cursor..].chars().next() {
            self.cursor += ch.len_utf8();
        }
    }

    pub fn move_home(&mut self) {
        self.cursor = 0;
    }

    pub fn move_end(&mut self) {
        self.cursor = self.text.len();
    }

    pub fn take_prompt(&mut self) -> Option<String> {
        if self.text.trim().is_empty() {
            return None;
        }
        self.cursor = 0;
        Some(std::mem::take(&mut self.text))
    }
}

/// Pure, event-driven state machine for the Oops single-column TUI.
#[derive(Debug)]
pub struct AppState {
    pub provider_label: String,
    pub model: String,
    pub workspace_label: String,
    pub yolo: bool,
    pub session_id: Option<SessionId>,
    pub active_turn_id: Option<TurnId>,
    pub busy: bool,
    pub retry_status: Option<String>,
    pub latest_step_usage: Option<TokenUsage>,
    pub session_usage: TokenUsage,
    pub transcript: Vec<TranscriptItem>,
    pub composer: Composer,
    pub approval_modal: Option<ApprovalModal>,
    pub scroll_offset: usize,
    pub max_scroll: usize,
    pub follow_tail: bool,
    pending_approvals: Vec<(ToolCallId, String, Option<String>)>,
}

impl AppState {
    /// Creates initial TUI state from resolved session metadata.
    #[must_use]
    pub fn new(provider: ProviderKind, model: String, workspace_root: &Path, yolo: bool) -> Self {
        let provider_label = match provider {
            ProviderKind::OpenaiChat => "openai_chat",
            ProviderKind::OpenaiResponses => "openai_responses",
            ProviderKind::Anthropic => "anthropic",
        }
        .to_string();

        let workspace_label = workspace_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| workspace_root.display().to_string());

        Self {
            provider_label,
            model,
            workspace_label,
            yolo,
            session_id: None,
            active_turn_id: None,
            busy: false,
            retry_status: None,
            latest_step_usage: None,
            session_usage: TokenUsage::default(),
            transcript: Vec::new(),
            composer: Composer::default(),
            approval_modal: None,
            scroll_offset: 0,
            max_scroll: 0,
            follow_tail: true,
            pending_approvals: Vec::new(),
        }
    }

    /// Updates UI state from an incoming `oops-proto::Event`.
    pub fn apply_agent_event(&mut self, event: Event) {
        match event {
            Event::SessionStarted { session_id } => {
                self.session_id = Some(session_id);
            }
            Event::SessionHistory { items } => {
                for item in items {
                    match item {
                        HistoryItem::User { content } => {
                            self.transcript.push(TranscriptItem::User(content));
                        }
                        HistoryItem::Thinking { content } => {
                            self.transcript.push(TranscriptItem::Thinking {
                                content,
                                expanded: false,
                            });
                        }
                        HistoryItem::Assistant { content } => {
                            self.transcript.push(TranscriptItem::Assistant(content));
                        }
                        HistoryItem::Tool {
                            tool_call_id,
                            tool,
                            summary,
                            ok,
                            output,
                        } => {
                            self.transcript.push(TranscriptItem::Tool {
                                tool_call_id,
                                tool,
                                summary,
                                diff_preview: None,
                                output,
                                status: if ok {
                                    ToolStatus::Succeeded
                                } else {
                                    ToolStatus::Failed
                                },
                                expanded: false,
                            });
                        }
                    }
                }
            }
            Event::TurnStarted { turn_id } => {
                self.active_turn_id = Some(turn_id);
                self.busy = true;
                self.retry_status = None;
            }
            Event::TextDelta { delta, .. } => {
                self.retry_status = None;
                if let Some(TranscriptItem::Assistant(buf)) = self.transcript.last_mut() {
                    buf.push_str(&delta);
                } else {
                    self.transcript.push(TranscriptItem::Assistant(delta));
                }
            }
            Event::ThinkingDelta { delta, .. } => {
                self.retry_status = None;
                if let Some(TranscriptItem::Thinking { content, .. }) = self.transcript.last_mut() {
                    content.push_str(&delta);
                } else {
                    self.transcript.push(TranscriptItem::Thinking {
                        content: delta,
                        expanded: false,
                    });
                }
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                self.retry_status = Some(format!(
                    "RETRY {attempt}/{max_attempts} ({:.1}s)",
                    delay_ms as f64 / 1000.0
                ));
            }
            Event::ToolCallStarted {
                tool_call_id,
                tool,
                summary,
                ..
            } => {
                self.retry_status = None;
                let diff_preview = self
                    .take_pending_approval(&tool_call_id)
                    .and_then(|(_, diff)| diff);
                let expanded = diff_preview.is_some();
                self.transcript.push(TranscriptItem::Tool {
                    tool_call_id,
                    tool,
                    summary,
                    diff_preview,
                    output: String::new(),
                    status: ToolStatus::Running,
                    expanded,
                });
            }
            Event::ToolOutputDelta {
                tool_call_id,
                delta,
                ..
            } => {
                if let Some(TranscriptItem::Tool { output, .. }) =
                    self.transcript.iter_mut().rev().find(|item| {
                        matches!(
                            item,
                            TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                        )
                    })
                {
                    output.push_str(&delta);
                    if output.len() > MAX_LIVE_TOOL_OUTPUT_BYTES {
                        let excess = output.len() - MAX_LIVE_TOOL_OUTPUT_BYTES;
                        let mut cut = excess;
                        while cut < output.len() && !output.is_char_boundary(cut) {
                            cut += 1;
                        }
                        output.drain(..cut);
                    }
                }
            }
            Event::ToolCallCompleted {
                tool_call_id,
                tool,
                ok,
                output,
                ..
            } => {
                let status = if ok {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Failed
                };
                if let Some(TranscriptItem::Tool {
                    diff_preview,
                    output: item_out,
                    status: item_status,
                    expanded,
                    ..
                }) = self.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                    )
                }) {
                    *item_out = output;
                    *item_status = status;
                    *expanded = !ok || diff_preview.is_some();
                } else {
                    // Tool was denied before `ToolCallStarted` was emitted.
                    let (summary, diff_preview) = match self.take_pending_approval(&tool_call_id) {
                        Some((saved_summary, diff)) => (saved_summary, diff),
                        None => (format!("{tool:?}").to_ascii_lowercase(), None),
                    };
                    self.transcript.push(TranscriptItem::Tool {
                        tool_call_id,
                        tool,
                        summary,
                        diff_preview,
                        output,
                        status,
                        expanded: !ok,
                    });
                }
            }
            Event::ApprovalRequested { request, .. } => {
                self.pending_approvals.push((
                    request.tool_call_id.clone(),
                    request.summary.clone(),
                    request.diff_preview.clone(),
                ));
                self.approval_modal = Some(ApprovalModal {
                    request,
                    scroll: 0,
                    max_scroll: 0,
                    feedback_mode: false,
                    feedback_input: String::new(),
                });
            }
            Event::UsageUpdated {
                step_usage,
                session_usage,
                ..
            } => {
                self.latest_step_usage = Some(step_usage);
                self.session_usage = session_usage;
            }
            Event::TurnCompleted { turn_id } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    self.active_turn_id = None;
                    self.busy = false;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                }
            }
            Event::TurnFailed { turn_id, reason } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    self.active_turn_id = None;
                    self.busy = false;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                }
                self.transcript.push(TranscriptItem::Error(reason));
            }
            Event::CommandRejected { reason } => {
                if self.active_turn_id.is_none() {
                    self.busy = false;
                }
                self.transcript.push(TranscriptItem::Error(reason));
            }
        }
    }

    /// Processes a terminal key event and returns protocol commands or quit effects.
    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        // Ctrl+C always cancels an active turn or exits when idle.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('C'))
        {
            if self.busy || self.approval_modal.is_some() {
                self.approval_modal = None;
                return vec![AppEffect::SendCommand(Command::CancelTurn)];
            }
            return vec![AppEffect::Quit];
        }

        // Route all input to the approval modal when one is active.
        if let Some(modal) = &mut self.approval_modal {
            if modal.feedback_mode {
                match key.code {
                    KeyCode::Esc => {
                        modal.feedback_mode = false;
                    }
                    KeyCode::Enter => {
                        let id = modal.request.tool_call_id.clone();
                        let trimmed = modal.feedback_input.trim();
                        let feedback = (!trimmed.is_empty()).then(|| trimmed.to_string());
                        self.approval_modal = None;
                        return vec![AppEffect::SendCommand(Command::ResolveApproval {
                            tool_call_id: id,
                            decision: ApprovalDecision::Deny,
                            feedback,
                        })];
                    }
                    KeyCode::Backspace => {
                        modal.feedback_input.pop();
                    }
                    KeyCode::Char(ch)
                        if !key.modifiers.contains(KeyModifiers::CONTROL)
                            && !ch.is_control()
                            && modal.feedback_input.len() + ch.len_utf8() <= 1024 =>
                    {
                        modal.feedback_input.push(ch);
                    }
                    _ => {}
                }
                return Vec::new();
            }

            match key.code {
                KeyCode::Char('a' | 'A' | 'y' | 'Y') => {
                    let id = modal.request.tool_call_id.clone();
                    self.approval_modal = None;
                    return vec![AppEffect::SendCommand(Command::ResolveApproval {
                        tool_call_id: id,
                        decision: ApprovalDecision::AllowOnce,
                        feedback: None,
                    })];
                }
                KeyCode::Char('s' | 'S') => {
                    let id = modal.request.tool_call_id.clone();
                    self.approval_modal = None;
                    return vec![AppEffect::SendCommand(Command::ResolveApproval {
                        tool_call_id: id,
                        decision: ApprovalDecision::AllowSession,
                        feedback: None,
                    })];
                }
                KeyCode::Char('d' | 'D' | 'n' | 'N') | KeyCode::Esc => {
                    let id = modal.request.tool_call_id.clone();
                    self.approval_modal = None;
                    return vec![AppEffect::SendCommand(Command::ResolveApproval {
                        tool_call_id: id,
                        decision: ApprovalDecision::Deny,
                        feedback: None,
                    })];
                }
                KeyCode::Char('r' | 'R') => {
                    modal.feedback_mode = true;
                }
                KeyCode::Up => {
                    modal.scroll = modal.scroll.saturating_sub(1);
                }
                KeyCode::Down => {
                    modal.scroll = modal.scroll.saturating_add(1).min(modal.max_scroll);
                }
                KeyCode::PageUp => {
                    modal.scroll = modal.scroll.saturating_sub(8);
                }
                KeyCode::PageDown => {
                    modal.scroll = modal.scroll.saturating_add(8).min(modal.max_scroll);
                }
                _ => {}
            }
            return Vec::new();
        }

        // Global transcript shortcuts when no modal is open.
        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('t') | KeyCode::Char('T'))
        {
            self.toggle_all_tools();
            return Vec::new();
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('j') | KeyCode::Char('J'))
        {
            self.composer.insert_newline();
            return Vec::new();
        }

        match key.code {
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT)
                    || key.modifiers.contains(KeyModifiers::ALT)
                {
                    self.composer.insert_newline();
                    return Vec::new();
                }
                if self.busy {
                    return Vec::new();
                }
                if let Some(prompt) = self.composer.take_prompt() {
                    self.transcript.push(TranscriptItem::User(prompt.clone()));
                    self.follow_tail = true;
                    self.busy = true;
                    return vec![AppEffect::SendCommand(Command::SubmitPrompt { prompt })];
                }
            }
            KeyCode::Backspace => self.composer.backspace(),
            KeyCode::Delete => self.composer.delete(),
            KeyCode::Left => self.composer.move_left(),
            KeyCode::Right => self.composer.move_right(),
            KeyCode::Home => self.composer.move_home(),
            KeyCode::End => self.composer.move_end(),
            KeyCode::PageUp => self.scroll_up(10),
            KeyCode::PageDown => self.scroll_down(10),
            KeyCode::Up => self.scroll_up(1),
            KeyCode::Down => self.scroll_down(1),
            KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.composer.insert_char(ch);
            }
            _ => {}
        }

        Vec::new()
    }

    /// Inserts bracketed-paste text into the composer (or modal feedback input).
    pub fn handle_paste(&mut self, text: &str) {
        if let Some(modal) = &mut self.approval_modal {
            if modal.feedback_mode {
                for ch in text.chars() {
                    let mapped = match ch {
                        '\r' | '\n' | '\t' => ' ',
                        c if c.is_control() => continue,
                        c => c,
                    };
                    if modal.feedback_input.len() + mapped.len_utf8() > 1024 {
                        break;
                    }
                    modal.feedback_input.push(mapped);
                }
            }
            return;
        }
        self.composer.insert_str(text);
    }

    /// Toggles collapsed/expanded visibility across all tool and thinking blocks.
    pub fn toggle_all_tools(&mut self) {
        let any_collapsed = self.transcript.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::Tool {
                    expanded: false,
                    ..
                } | TranscriptItem::Thinking {
                    expanded: false,
                    ..
                }
            )
        });
        for item in &mut self.transcript {
            match item {
                TranscriptItem::Tool { expanded, .. }
                | TranscriptItem::Thinking { expanded, .. } => {
                    *expanded = any_collapsed;
                }
                _ => {}
            }
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.follow_tail = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll_offset.saturating_add(lines);
        if next >= self.max_scroll {
            self.scroll_offset = self.max_scroll;
            self.follow_tail = true;
        } else {
            self.scroll_offset = next;
        }
    }

    fn take_pending_approval(
        &mut self,
        tool_call_id: &ToolCallId,
    ) -> Option<(String, Option<String>)> {
        let pos = self
            .pending_approvals
            .iter()
            .position(|(id, _, _)| id == tool_call_id)?;
        let (_, summary, diff) = self.pending_approvals.remove(pos);
        Some((summary, diff))
    }
}
