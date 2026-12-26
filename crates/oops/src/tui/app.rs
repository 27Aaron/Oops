use std::collections::VecDeque;
use std::ffi::OsStr;
use std::time::{Duration, Instant};

use oops_proto::{
    ApprovalPreview, BranchNode, Command, ContentBlock, Event, Message, PermissionMode, Role,
    SessionId, StopReason, TodoItem, TokenUsage, ToolCallId,
};
use ratatui::text::Line;

use crate::interactive::{sanitize_paste_text, sanitize_terminal_text};
use crate::tui::editor::InputEditor;
use crate::tui::history::InputHistory;
use crate::tui::slash::SlashPalette;

/// 审批卡片弹出后的防误触窗口，避免运行中输入按键误授权。
pub const APPROVAL_KEY_GUARD: Duration = Duration::from_millis(250);
/// 空闲态双击 Ctrl+C 退出的确认窗口。
pub const QUIT_CONFIRM_WINDOW: Duration = Duration::from_secs(2);
const TOAST_DURATION: Duration = Duration::from_secs(3);
const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
const MAX_STORED_TOOL_OUTPUT_BYTES: usize = 24 * 1024;
const MAX_STORED_TOOL_OUTPUT_LINES: usize = 200;
const MAX_DENY_REASON_BYTES: usize = 2048;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiAction {
    Send(Command),
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRunState {
    Preparing,
    Running,
    Done,
    Error,
}

#[derive(Debug, Clone)]
pub enum TranscriptItem {
    User(String),
    Steer(String),
    Assistant {
        text: String,
        thinking: String,
    },
    Tool {
        id: ToolCallId,
        name: String,
        input_json: String,
        output: Option<String>,
        state: ToolRunState,
    },
    Notice {
        text: String,
        is_error: bool,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnActivity {
    Idle,
    Thinking,
    Generating,
    PreparingTool,
    RunningTool,
    Compacting,
    Cancelling,
}

impl TurnActivity {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Thinking => "thinking",
            Self::Generating => "generating",
            Self::PreparingTool => "preparing tool",
            Self::RunningTool => "running tool",
            Self::Compacting => "compacting context",
            Self::Cancelling => "cancelling",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalAction {
    AllowOnce,
    AllowSession,
    Deny,
    DenyWithReason,
}

#[derive(Debug, Clone)]
pub struct PendingApproval {
    pub tool_use_id: ToolCallId,
    pub tool_name: String,
    pub preview: ApprovalPreview,
    pub scroll: usize,
    pub received_at: Instant,
    pub selected: ApprovalAction,
    pub reason_mode: bool,
    pub reason_input: String,
    pub reason_cursor: usize,
    pub hint: Option<String>,
}

impl PendingApproval {
    fn new(tool_use_id: ToolCallId, tool_name: String, preview: ApprovalPreview) -> Self {
        Self {
            tool_use_id,
            tool_name,
            preview,
            scroll: 0,
            received_at: Instant::now(),
            selected: ApprovalAction::AllowOnce,
            reason_mode: false,
            reason_input: String::new(),
            reason_cursor: 0,
            hint: None,
        }
    }

    /// 仅文件编辑 Diff 预览支持会话级免批，避免对 `bash` 等受限工具误导展示该选项。
    pub fn supports_session_allow(&self) -> bool {
        matches!(self.preview, ApprovalPreview::Diff { .. })
    }

    pub fn available_actions(&self) -> Vec<ApprovalAction> {
        let mut actions = vec![ApprovalAction::AllowOnce];
        if self.supports_session_allow() {
            actions.push(ApprovalAction::AllowSession);
        }
        actions.push(ApprovalAction::Deny);
        actions.push(ApprovalAction::DenyWithReason);
        actions
    }

    pub(crate) fn cycle_action(&mut self, delta: isize) {
        let actions = self.available_actions();
        let idx = actions
            .iter()
            .position(|&a| a == self.selected)
            .unwrap_or(0);
        let next = (idx as isize + delta).rem_euclid(actions.len() as isize) as usize;
        self.selected = actions[next];
        self.hint = None;
    }

    pub(crate) fn insert_reason_char(&mut self, ch: char) {
        if self.reason_input.len().saturating_add(ch.len_utf8()) > MAX_DENY_REASON_BYTES {
            return;
        }
        self.reason_cursor = self.reason_cursor.min(self.reason_input.len());
        self.reason_input.insert(self.reason_cursor, ch);
        self.reason_cursor += ch.len_utf8();
    }

    pub(crate) fn insert_reason_paste(&mut self, raw: &str) {
        let clean = sanitize_paste_text(raw).replace('\n', " ");
        let remaining = MAX_DENY_REASON_BYTES.saturating_sub(self.reason_input.len());
        let cut = clean.floor_char_boundary(remaining);
        let piece = &clean[..cut];
        if piece.is_empty() {
            return;
        }
        self.reason_cursor = self.reason_cursor.min(self.reason_input.len());
        self.reason_input.insert_str(self.reason_cursor, piece);
        self.reason_cursor += piece.len();
    }
}

#[derive(Debug, Clone)]
pub struct TreePickerState {
    pub nodes: Vec<BranchNode>,
    pub selected: usize,
    pub scroll: usize,
}

#[derive(Debug, Clone)]
pub enum ActiveOverlay {
    None,
    Help,
    TreePicker(TreePickerState),
}

#[derive(Debug, Clone)]
pub struct Toast {
    pub text: String,
    pub is_error: bool,
    pub expires_at: Instant,
}

#[derive(Default)]
pub(crate) struct TranscriptRenderCache {
    pub(crate) width: usize,
    pub(crate) no_color: bool,
    pub(crate) show_thinking: bool,
    pub(crate) expand_tools: bool,
    pub(crate) entries: Vec<Option<Vec<Line<'static>>>>,
}

pub struct App {
    pub model: String,
    pub workspace_display: String,
    pub session_id: Option<SessionId>,
    pub context_window: u64,
    pub permission_mode: PermissionMode,
    pub usage: TokenUsage,
    pub last_step_input_tokens: u64,
    pub busy: bool,
    pub in_turn: bool,
    pub compacting: bool,
    pub cancel_requested: bool,
    pub activity: TurnActivity,
    pub turn_started_at: Option<Instant>,
    pub show_thinking: bool,
    pub expand_tools: bool,
    pub no_color: bool,
    pub spinner_tick: usize,
    pub transcript: Vec<TranscriptItem>,
    pub todos: Vec<TodoItem>,
    pub queued_follow_ups: VecDeque<String>,
    pub scroll_from_bottom: usize,
    pub(crate) last_rendered_rows: usize,
    pub(crate) unseen_output: bool,
    pub(crate) editor: InputEditor,
    pub(crate) slash_palette: SlashPalette,
    pub pending_approvals: VecDeque<PendingApproval>,
    pub overlay: ActiveOverlay,
    pub toast: Option<Toast>,
    pub(crate) quit_armed_at: Option<Instant>,
    pub(crate) pending_initial_turn: bool,
    pub(crate) assistant_open: bool,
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
            context_window: DEFAULT_CONTEXT_WINDOW,
            permission_mode,
            usage: TokenUsage::default(),
            last_step_input_tokens: 0,
            busy: false,
            in_turn: false,
            compacting: false,
            cancel_requested: false,
            activity: TurnActivity::Idle,
            turn_started_at: None,
            show_thinking: false,
            expand_tools: false,
            no_color: false,
            spinner_tick: 0,
            transcript: Vec::new(),
            todos: Vec::new(),
            queued_follow_ups: VecDeque::new(),
            scroll_from_bottom: 0,
            last_rendered_rows: 0,
            unseen_output: false,
            editor: InputEditor::default(),
            slash_palette: SlashPalette::default(),
            pending_approvals: VecDeque::new(),
            overlay: ActiveOverlay::None,
            toast: None,
            quit_armed_at: None,
            pending_initial_turn: false,
            assistant_open: false,
            render_cache: TranscriptRenderCache::default(),
        };
        app.hydrate_history(initial_history);
        app
    }

    pub fn set_context_window(&mut self, context_window: u64) {
        if context_window > 0 {
            self.context_window = context_window;
        }
    }

    pub fn input(&self) -> &str {
        self.editor.as_str()
    }

    #[cfg(test)]
    pub(crate) fn cursor(&self) -> usize {
        self.editor.cursor
    }

    pub fn set_history(&mut self, history: InputHistory) {
        self.editor.history = history;
    }

    pub fn take_history(&mut self) -> InputHistory {
        std::mem::take(&mut self.editor.history)
    }

    pub fn current_approval(&self) -> Option<&PendingApproval> {
        self.pending_approvals.front()
    }

    pub fn current_toast(&self, now: Instant) -> Option<&Toast> {
        self.toast.as_ref().filter(|t| t.expires_at > now)
    }

    pub fn set_toast(&mut self, text: impl Into<String>, is_error: bool, now: Instant) {
        self.toast = Some(Toast {
            text: text.into(),
            is_error,
            expires_at: now + TOAST_DURATION,
        });
    }

    pub(crate) fn clear_transcript(&mut self) {
        self.transcript.clear();
        self.render_cache.entries.clear();
        self.scroll_from_bottom = 0;
        self.last_rendered_rows = 0;
        self.unseen_output = false;
        self.assistant_open = false;
    }

    fn invalidate_render_item(&mut self, idx: usize) {
        if let Some(slot) = self.render_cache.entries.get_mut(idx) {
            *slot = None;
        }
    }

    pub fn scroll_transcript_up(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_add(lines);
    }

    pub fn scroll_transcript_down(&mut self, lines: usize) {
        self.scroll_from_bottom = self.scroll_from_bottom.saturating_sub(lines);
        if self.scroll_from_bottom == 0 {
            self.unseen_output = false;
        }
    }

    pub fn scroll_to_bottom(&mut self) {
        self.scroll_from_bottom = 0;
        self.unseen_output = false;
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
                                state: ToolRunState::Done,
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
        let stored_output = bound_tool_output(&output);
        let state = if is_error {
            ToolRunState::Error
        } else {
            ToolRunState::Done
        };
        if let Some(idx) = self.transcript.iter().rposition(
            |item| matches!(item, TranscriptItem::Tool { id: item_id, .. } if *item_id == id),
        ) {
            if let TranscriptItem::Tool {
                output: slot,
                state: state_slot,
                ..
            } = &mut self.transcript[idx]
            {
                *slot = Some(stored_output);
                *state_slot = state;
            }
            self.invalidate_render_item(idx);
        } else {
            self.assistant_open = false;
            self.transcript.push(TranscriptItem::Tool {
                id,
                name: fallback_name,
                input_json: String::new(),
                output: Some(stored_output),
                state,
            });
        }
    }

    /// 驱动忙碌动画并清理过期提示；返回是否有视觉状态变化需要重绘。
    pub fn on_tick(&mut self, now: Instant) -> bool {
        let mut changed = false;
        if self.busy {
            self.spinner_tick = self.spinner_tick.wrapping_add(1);
            changed = true;
        }
        if let Some(toast) = &self.toast
            && now >= toast.expires_at
        {
            self.toast = None;
            changed = true;
        }
        if let Some(armed) = self.quit_armed_at
            && now.saturating_duration_since(armed) >= QUIT_CONFIRM_WINDOW
        {
            self.quit_armed_at = None;
        }
        changed
    }

    pub fn apply_event(&mut self, event: Event) {
        let now = Instant::now();
        match event {
            Event::SessionOpened { session_id } => {
                self.session_id = Some(session_id);
            }
            Event::TurnStarted { .. } => {
                self.in_turn = true;
                self.busy = true;
                self.cancel_requested = false;
                self.assistant_open = false;
                self.activity = TurnActivity::Generating;
                self.turn_started_at = Some(now);
                if self.pending_initial_turn {
                    self.pending_initial_turn = false;
                } else if let Some(queued_prompt) = self.queued_follow_ups.pop_front() {
                    self.transcript.push(TranscriptItem::User(queued_prompt));
                }
            }
            Event::TextDelta { text } => {
                self.activity = TurnActivity::Generating;
                self.append_assistant_text(&text);
            }
            Event::ThinkingDelta { text } => {
                self.activity = TurnActivity::Thinking;
                self.append_assistant_thinking(&text);
            }
            Event::ToolCallStarted { id, name } => {
                self.assistant_open = false;
                self.activity = TurnActivity::PreparingTool;
                self.transcript.push(TranscriptItem::Tool {
                    id,
                    name,
                    input_json: String::new(),
                    output: None,
                    state: ToolRunState::Preparing,
                });
            }
            Event::ToolCallDelta { .. } => {
                self.activity = TurnActivity::PreparingTool;
            }
            Event::ToolCallCompleted {
                id,
                name,
                input_json,
            } => {
                self.assistant_open = false;
                self.activity = TurnActivity::RunningTool;
                if let Some(idx) = self.transcript.iter().rposition(|item| {
                    matches!(item, TranscriptItem::Tool { id: item_id, .. } if *item_id == id)
                }) {
                    if let TranscriptItem::Tool {
                        name: name_slot,
                        input_json: input_slot,
                        state: state_slot,
                        ..
                    } = &mut self.transcript[idx]
                    {
                        *name_slot = name;
                        *input_slot = input_json;
                        *state_slot = ToolRunState::Running;
                    }
                    self.invalidate_render_item(idx);
                } else {
                    self.transcript.push(TranscriptItem::Tool {
                        id,
                        name,
                        input_json,
                        output: None,
                        state: ToolRunState::Running,
                    });
                }
            }
            Event::ApprovalRequired {
                tool_use_id,
                tool_name,
                preview,
            } => {
                self.pending_approvals.push_back(PendingApproval::new(
                    tool_use_id,
                    tool_name,
                    preview,
                ));
            }
            Event::ToolExecutionCompleted {
                id,
                name,
                output,
                is_error,
            } => {
                self.record_tool_result(id, name, output, is_error);
                if self.in_turn && !self.cancel_requested {
                    self.activity = TurnActivity::Generating;
                }
            }
            Event::UsageUpdated { usage } => {
                if usage.input_tokens > 0 {
                    self.last_step_input_tokens = usage.input_tokens;
                }
                self.usage = usage;
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                reason,
            } => {
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("Retry {attempt}/{max_attempts} in {delay_ms}ms: {reason}"),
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
                self.pending_initial_turn = false;
                self.activity = TurnActivity::Idle;
                self.turn_started_at = None;
                self.assistant_open = false;
                self.pending_approvals.clear();
                if usage.input_tokens > 0 || usage.output_tokens > 0 {
                    self.usage = usage;
                }
                if stop_reason == StopReason::Cancelled {
                    self.queued_follow_ups.clear();
                    self.transcript.push(TranscriptItem::Notice {
                        text: "Turn cancelled".into(),
                        is_error: false,
                    });
                } else if stop_reason == StopReason::MaxTurns {
                    self.transcript.push(TranscriptItem::Notice {
                        text: "Stopped: max_turns limit reached".into(),
                        is_error: true,
                    });
                }
            }
            Event::Compacted { kept_messages, .. } => {
                if self.compacting {
                    self.compacting = false;
                    self.busy = self.in_turn;
                    self.cancel_requested = false;
                    if !self.in_turn {
                        self.activity = TurnActivity::Idle;
                        self.turn_started_at = None;
                    }
                }
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("Compacted context (kept {kept_messages} recent messages)"),
                    is_error: false,
                });
            }
            Event::SessionTree { head, nodes, .. } => {
                if nodes.is_empty() {
                    self.set_toast("Session tree is empty", false, now);
                } else {
                    let selected = head
                        .as_ref()
                        .and_then(|h| nodes.iter().position(|n| &n.id == h))
                        .or_else(|| nodes.iter().position(|n| n.is_head))
                        .unwrap_or_else(|| nodes.len().saturating_sub(1));
                    self.overlay = ActiveOverlay::TreePicker(TreePickerState {
                        nodes,
                        selected,
                        scroll: 0,
                    });
                }
            }
            Event::BranchSwitched {
                head,
                message_count,
            } => {
                self.overlay = ActiveOverlay::None;
                self.clear_transcript();
                self.todos.clear();
                self.transcript.push(TranscriptItem::Notice {
                    text: format!(
                        "Switched branch to {head} ({message_count} messages; previous view cleared)"
                    ),
                    is_error: false,
                });
            }
            Event::TodosUpdated { items } => {
                self.todos = items;
            }
            Event::Warning { message } => {
                self.assistant_open = false;
                self.transcript.push(TranscriptItem::Notice {
                    text: format!("Warning: {message}"),
                    is_error: false,
                });
            }
            Event::Error { code, message, .. } => {
                self.in_turn = false;
                self.compacting = false;
                self.busy = false;
                self.cancel_requested = false;
                self.pending_initial_turn = false;
                self.activity = TurnActivity::Idle;
                self.turn_started_at = None;
                self.assistant_open = false;
                self.pending_approvals.clear();
                self.queued_follow_ups.clear();
                self.transcript.push(TranscriptItem::Notice {
                    text: message,
                    is_error: code != oops_proto::ErrorCode::Cancelled,
                });
            }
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
}

fn bound_tool_output(raw: &str) -> String {
    let clean = sanitize_terminal_text(raw);
    let cut = clean.floor_char_boundary(MAX_STORED_TOOL_OUTPUT_BYTES);
    let bounded = &clean[..cut];
    let mut lines = bounded.lines();
    let mut kept: Vec<&str> = lines.by_ref().take(MAX_STORED_TOOL_OUTPUT_LINES).collect();
    if lines.next().is_some() || cut < clean.len() {
        kept.push("… [output truncated]");
    }
    kept.join("\n")
}

#[cfg(test)]
#[path = "app_tests.rs"]
mod tests;
