use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use oops_proto::{ApprovalDecision, Command};

use crate::interactive::{SlashCommand, parse_slash_command};
use crate::tui::app::{
    APPROVAL_KEY_GUARD, ActiveOverlay, App, ApprovalAction, PendingApproval, QUIT_CONFIRM_WINDOW,
    TranscriptItem, TurnActivity, UiAction,
};

const SCROLL_WHEEL_LINES: usize = 3;
const SCROLL_KEY_LINES: usize = 3;
const SCROLL_PAGE_LINES: usize = 10;

impl App {
    /// 审批卡片普通模式/非输入框浮层打开期间忽略粘贴；拒绝理由模式与主输入框正常净化并插入。
    pub fn handle_paste(&mut self, raw: &str) {
        if raw.is_empty() {
            return;
        }
        if let Some(approval) = self.pending_approvals.front_mut() {
            if approval.reason_mode {
                approval.insert_reason_paste(raw);
            }
            return;
        }
        if !matches!(self.overlay, ActiveOverlay::None) {
            return;
        }
        if self.editor.insert_paste(raw) {
            self.quit_armed_at = None;
            self.slash_palette.reset();
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) -> bool {
        let delta = match mouse.kind {
            MouseEventKind::ScrollUp => -(SCROLL_WHEEL_LINES as isize),
            MouseEventKind::ScrollDown => SCROLL_WHEEL_LINES as isize,
            _ => return false,
        };

        if let Some(approval) = self.pending_approvals.front_mut() {
            if delta < 0 {
                approval.scroll = approval.scroll.saturating_sub(delta.unsigned_abs());
            } else {
                approval.scroll = approval.scroll.saturating_add(delta as usize);
            }
            return true;
        }

        if let ActiveOverlay::TreePicker(picker) = &mut self.overlay {
            if !picker.nodes.is_empty() {
                let step = if delta < 0 { -1 } else { 1 };
                picker.selected = (picker.selected as isize + step)
                    .clamp(0, (picker.nodes.len() - 1) as isize)
                    as usize;
            }
            return true;
        }

        if matches!(self.overlay, ActiveOverlay::Help) {
            return false;
        }

        if delta < 0 {
            self.scroll_transcript_up(delta.unsigned_abs());
        } else {
            self.scroll_transcript_down(delta as usize);
        }
        true
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Vec<UiAction> {
        self.handle_key_at(key, Instant::now())
    }

    pub fn handle_key_at(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        if !self.pending_approvals.is_empty() {
            return self.handle_approval_key_at(key, now);
        }

        if !matches!(self.overlay, ActiveOverlay::None) {
            return self.handle_overlay_key(key, now);
        }

        if !(key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c')) {
            self.quit_armed_at = None;
        }

        let palette_visible = self.slash_palette.is_visible(self.editor.as_str());

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.handle_ctrl_key(key, now);
        }

        if key.modifiers.contains(KeyModifiers::ALT) {
            return self.handle_alt_key(key, now);
        }

        match key.code {
            KeyCode::F(1) => {
                self.overlay = ActiveOverlay::Help;
                Vec::new()
            }
            KeyCode::Esc => {
                if palette_visible {
                    self.slash_palette.dismiss();
                } else if self.busy {
                    self.cancel_requested = true;
                    self.activity = TurnActivity::Cancelling;
                    self.set_toast("Cancelling…", false, now);
                    return vec![UiAction::Send(Command::Cancel)];
                } else if self.scroll_from_bottom > 0 {
                    self.scroll_to_bottom();
                }
                Vec::new()
            }
            KeyCode::BackTab => {
                let next = self.permission_mode.next();
                self.permission_mode = next;
                self.set_toast(format!("Permission mode -> {next}"), false, now);
                vec![UiAction::Send(Command::SetPermissionMode { mode: next })]
            }
            KeyCode::Tab if palette_visible => {
                if let Some(cand) = self.slash_palette.selected_candidate(self.editor.as_str()) {
                    self.editor.set_text(cand.completion_text);
                    self.slash_palette.reset();
                }
                Vec::new()
            }
            KeyCode::PageUp => {
                self.scroll_transcript_up(SCROLL_PAGE_LINES);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll_transcript_down(SCROLL_PAGE_LINES);
                Vec::new()
            }
            KeyCode::Up if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll_transcript_up(SCROLL_KEY_LINES);
                Vec::new()
            }
            KeyCode::Down if key.modifiers.contains(KeyModifiers::SHIFT) => {
                self.scroll_transcript_down(SCROLL_KEY_LINES);
                Vec::new()
            }
            KeyCode::Enter => {
                if key.modifiers.contains(KeyModifiers::SHIFT) {
                    self.editor.insert_char('\n');
                    self.slash_palette.reset();
                    return Vec::new();
                }
                if palette_visible
                    && let Some(cand) = self.slash_palette.selected_candidate(self.editor.as_str())
                {
                    self.editor.set_text(cand.completion_text);
                    self.slash_palette.reset();
                    if cand.submit_immediately {
                        return self.submit_input(false, now);
                    }
                    if !self.slash_palette.is_visible(self.editor.as_str()) {
                        self.set_toast(
                            format!("Finish `{}` and press Enter", cand.label),
                            false,
                            now,
                        );
                    }
                    return Vec::new();
                }
                if self.editor.expand_trailing_backslash_newline() {
                    self.slash_palette.reset();
                    return Vec::new();
                }
                self.submit_input(false, now)
            }
            KeyCode::Up => {
                if palette_visible {
                    self.slash_palette.move_selection(self.editor.as_str(), -1);
                } else {
                    self.editor.move_up_or_history();
                    self.slash_palette.reset();
                }
                Vec::new()
            }
            KeyCode::Down => {
                if palette_visible {
                    self.slash_palette.move_selection(self.editor.as_str(), 1);
                } else {
                    self.editor.move_down_or_history();
                    self.slash_palette.reset();
                }
                Vec::new()
            }
            KeyCode::Backspace => {
                self.editor.delete_char_before();
                self.slash_palette.reset();
                self.slash_palette.sync_selection(self.editor.as_str());
                Vec::new()
            }
            KeyCode::Delete => {
                self.editor.delete_char_at();
                self.slash_palette.reset();
                self.slash_palette.sync_selection(self.editor.as_str());
                Vec::new()
            }
            KeyCode::Left => {
                self.editor.move_left();
                Vec::new()
            }
            KeyCode::Right => {
                self.editor.move_right();
                Vec::new()
            }
            KeyCode::Home => {
                if self.editor.is_empty() {
                    self.scroll_transcript_up(usize::MAX / 4);
                } else {
                    self.editor.move_line_start();
                }
                Vec::new()
            }
            KeyCode::End => {
                if self.editor.is_empty() && self.scroll_from_bottom > 0 {
                    self.scroll_to_bottom();
                } else {
                    self.editor.move_line_end();
                }
                Vec::new()
            }
            KeyCode::Char(c) => {
                self.editor.insert_char(c);
                self.slash_palette.reset();
                self.slash_palette.sync_selection(self.editor.as_str());
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_ctrl_key(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        match key.code {
            KeyCode::Char('c') => self.handle_ctrl_c(now),
            KeyCode::Char('d') => {
                if !self.busy && self.editor.is_empty() {
                    vec![UiAction::Send(Command::Shutdown), UiAction::Quit]
                } else {
                    self.editor.delete_char_at();
                    Vec::new()
                }
            }
            KeyCode::Char('t') => {
                self.show_thinking = !self.show_thinking;
                self.set_toast(
                    if self.show_thinking {
                        "Thinking expanded"
                    } else {
                        "Thinking collapsed"
                    },
                    false,
                    now,
                );
                Vec::new()
            }
            KeyCode::Char('o') => {
                self.expand_tools = !self.expand_tools;
                self.set_toast(
                    if self.expand_tools {
                        "Tool outputs expanded"
                    } else {
                        "Tool outputs collapsed"
                    },
                    false,
                    now,
                );
                Vec::new()
            }
            KeyCode::Char('a') => {
                self.editor.move_line_start();
                Vec::new()
            }
            KeyCode::Char('e') => {
                self.editor.move_line_end();
                Vec::new()
            }
            KeyCode::Char('w') => {
                self.editor.delete_word_before();
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Char('u') => {
                self.editor.kill_to_line_start();
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Char('k') => {
                self.editor.kill_to_line_end();
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Char('j') => {
                self.editor.insert_char('\n');
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Enter => self.submit_input(true, now),
            KeyCode::Up => {
                self.scroll_transcript_up(SCROLL_KEY_LINES);
                Vec::new()
            }
            KeyCode::Down => {
                self.scroll_transcript_down(SCROLL_KEY_LINES);
                Vec::new()
            }
            KeyCode::PageUp => {
                self.scroll_transcript_up(SCROLL_PAGE_LINES * 3);
                Vec::new()
            }
            KeyCode::PageDown => {
                self.scroll_to_bottom();
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_alt_key(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        match key.code {
            KeyCode::Enter => self.submit_input(true, now),
            KeyCode::Left | KeyCode::Char('b') => {
                self.editor.move_word_left();
                Vec::new()
            }
            KeyCode::Right | KeyCode::Char('f') => {
                self.editor.move_word_right();
                Vec::new()
            }
            KeyCode::Backspace => {
                self.editor.delete_word_before();
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Char('d') => {
                self.editor.delete_word_after();
                self.slash_palette.reset();
                Vec::new()
            }
            KeyCode::Up => {
                self.scroll_transcript_up(SCROLL_KEY_LINES);
                Vec::new()
            }
            KeyCode::Down => {
                self.scroll_transcript_down(SCROLL_KEY_LINES);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_overlay_key(&mut self, key: KeyEvent, now: Instant) -> Vec<UiAction> {
        if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
            self.overlay = ActiveOverlay::None;
            return Vec::new();
        }

        match &mut self.overlay {
            ActiveOverlay::Help => {
                if matches!(
                    key.code,
                    KeyCode::Esc | KeyCode::Enter | KeyCode::Char('q') | KeyCode::F(1)
                ) {
                    self.overlay = ActiveOverlay::None;
                }
                Vec::new()
            }
            ActiveOverlay::TreePicker(picker) => match key.code {
                KeyCode::Esc | KeyCode::Char('q') => {
                    self.overlay = ActiveOverlay::None;
                    Vec::new()
                }
                KeyCode::Up | KeyCode::Char('k') => {
                    picker.selected = picker.selected.saturating_sub(1);
                    Vec::new()
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !picker.nodes.is_empty() {
                        picker.selected = (picker.selected + 1).min(picker.nodes.len() - 1);
                    }
                    Vec::new()
                }
                KeyCode::PageUp => {
                    picker.selected = picker.selected.saturating_sub(6);
                    Vec::new()
                }
                KeyCode::PageDown => {
                    if !picker.nodes.is_empty() {
                        picker.selected = (picker.selected + 6).min(picker.nodes.len() - 1);
                    }
                    Vec::new()
                }
                KeyCode::Enter => {
                    let chosen = picker.nodes.get(picker.selected).cloned();
                    self.overlay = ActiveOverlay::None;
                    if let Some(node) = chosen {
                        if node.is_head {
                            self.set_toast(
                                format!("Already on branch head {}", node.id),
                                false,
                                now,
                            );
                            Vec::new()
                        } else {
                            vec![UiAction::Send(Command::Fork { entry_id: node.id })]
                        }
                    } else {
                        Vec::new()
                    }
                }
                _ => Vec::new(),
            },
            ActiveOverlay::None => Vec::new(),
        }
    }

    fn handle_ctrl_c(&mut self, now: Instant) -> Vec<UiAction> {
        if self.busy {
            self.pending_approvals.clear();
            if self.cancel_requested {
                return vec![UiAction::Send(Command::Shutdown), UiAction::Quit];
            }
            self.cancel_requested = true;
            self.activity = TurnActivity::Cancelling;
            self.set_toast("Cancelling… press Ctrl+C again to force quit", false, now);
            return vec![UiAction::Send(Command::Cancel)];
        }

        if !self.editor.is_empty() {
            self.editor.clear();
            self.slash_palette.reset();
            self.quit_armed_at = None;
            self.set_toast("Input cleared", false, now);
            return Vec::new();
        }

        if let Some(armed) = self.quit_armed_at
            && now.saturating_duration_since(armed) < QUIT_CONFIRM_WINDOW
        {
            return vec![UiAction::Send(Command::Shutdown), UiAction::Quit];
        }

        self.quit_armed_at = Some(now);
        self.set_toast("Press Ctrl+C again (or Ctrl+D) to quit", false, now);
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
            return self.handle_ctrl_c(now);
        }

        let in_reason_mode = self
            .pending_approvals
            .front()
            .is_some_and(|m| m.reason_mode);
        if in_reason_mode {
            return self.handle_approval_reason_key(key);
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

        match key.code {
            KeyCode::Up | KeyCode::Char('k') if no_ctrl_alt => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.scroll = modal.scroll.saturating_sub(1);
                }
                Vec::new()
            }
            KeyCode::Down | KeyCode::Char('j') if no_ctrl_alt => {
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
            KeyCode::Left | KeyCode::BackTab => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.cycle_action(-1);
                }
                Vec::new()
            }
            KeyCode::Right | KeyCode::Tab => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.cycle_action(1);
                }
                Vec::new()
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press && no_ctrl_alt => {
                let selected = self
                    .pending_approvals
                    .front()
                    .map(|m| m.selected)
                    .unwrap_or(ApprovalAction::Deny);
                match selected {
                    ApprovalAction::AllowOnce => {
                        self.confirm_allow(received_at, now, ApprovalDecision::AllowOnce)
                    }
                    ApprovalAction::AllowSession => {
                        self.confirm_allow(received_at, now, ApprovalDecision::AllowSession)
                    }
                    ApprovalAction::Deny => {
                        self.pop_approval(ApprovalDecision::Deny { reason: None })
                    }
                    ApprovalAction::DenyWithReason => {
                        if let Some(modal) = self.pending_approvals.front_mut() {
                            modal.reason_mode = true;
                            modal.hint = None;
                        }
                        Vec::new()
                    }
                }
            }
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Esc
                if key.kind == KeyEventKind::Press && no_ctrl_alt =>
            {
                self.pop_approval(ApprovalDecision::Deny { reason: None })
            }
            KeyCode::Char('d') | KeyCode::Char('D')
                if key.kind == KeyEventKind::Press && no_ctrl_alt =>
            {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.selected = ApprovalAction::DenyWithReason;
                    modal.reason_mode = true;
                    modal.hint = None;
                }
                Vec::new()
            }
            KeyCode::Char('y') | KeyCode::Char('Y')
                if key.kind == KeyEventKind::Press && no_ctrl_alt =>
            {
                self.confirm_allow(received_at, now, ApprovalDecision::AllowOnce)
            }
            KeyCode::Char('A') if key.kind == KeyEventKind::Press && no_ctrl_alt => {
                let allowed = self
                    .pending_approvals
                    .front()
                    .is_some_and(PendingApproval::supports_session_allow);
                if !allowed {
                    if let Some(modal) = self.pending_approvals.front_mut() {
                        modal.hint = Some(
                            "Session allow applies only to file edits (press y to allow once)"
                                .into(),
                        );
                    }
                    return Vec::new();
                }
                self.confirm_allow(received_at, now, ApprovalDecision::AllowSession)
            }
            KeyCode::Char('a') if key.kind == KeyEventKind::Press && no_ctrl_alt => {
                if let Some(modal) = self.pending_approvals.front_mut() {
                    modal.hint = Some(if modal.supports_session_allow() {
                        "Press Shift+A to allow this tool for the session".into()
                    } else {
                        "Session allow applies only to file edits (press y to allow once)".into()
                    });
                }
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn handle_approval_reason_key(&mut self, key: KeyEvent) -> Vec<UiAction> {
        let Some(modal) = self.pending_approvals.front_mut() else {
            return Vec::new();
        };

        if key.modifiers.contains(KeyModifiers::CONTROL) {
            match key.code {
                KeyCode::Char('u') => {
                    modal.reason_input.clear();
                    modal.reason_cursor = 0;
                }
                KeyCode::Char('a') => modal.reason_cursor = 0,
                KeyCode::Char('e') => modal.reason_cursor = modal.reason_input.len(),
                _ => {}
            }
            return Vec::new();
        }

        match key.code {
            KeyCode::Esc => {
                modal.reason_mode = false;
                Vec::new()
            }
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                let reason = modal.reason_input.trim().to_owned();
                let reason_opt = (!reason.is_empty()).then_some(reason);
                self.pop_approval(ApprovalDecision::Deny { reason: reason_opt })
            }
            KeyCode::Backspace => {
                if modal.reason_cursor > 0 {
                    let prev = modal
                        .reason_input
                        .floor_char_boundary(modal.reason_cursor.saturating_sub(1));
                    modal.reason_input.drain(prev..modal.reason_cursor);
                    modal.reason_cursor = prev;
                }
                Vec::new()
            }
            KeyCode::Delete => {
                if modal.reason_cursor < modal.reason_input.len() {
                    let next = modal.reason_input.ceil_char_boundary(
                        (modal.reason_cursor + 1).min(modal.reason_input.len()),
                    );
                    modal.reason_input.drain(modal.reason_cursor..next);
                }
                Vec::new()
            }
            KeyCode::Left => {
                if modal.reason_cursor > 0 {
                    modal.reason_cursor = modal
                        .reason_input
                        .floor_char_boundary(modal.reason_cursor.saturating_sub(1));
                }
                Vec::new()
            }
            KeyCode::Right => {
                if modal.reason_cursor < modal.reason_input.len() {
                    modal.reason_cursor = modal.reason_input.ceil_char_boundary(
                        (modal.reason_cursor + 1).min(modal.reason_input.len()),
                    );
                }
                Vec::new()
            }
            KeyCode::Home => {
                modal.reason_cursor = 0;
                Vec::new()
            }
            KeyCode::End => {
                modal.reason_cursor = modal.reason_input.len();
                Vec::new()
            }
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                modal.insert_reason_char(c);
                Vec::new()
            }
            _ => Vec::new(),
        }
    }

    fn confirm_allow(
        &mut self,
        received_at: Instant,
        now: Instant,
        decision: ApprovalDecision,
    ) -> Vec<UiAction> {
        if now.saturating_duration_since(received_at) < APPROVAL_KEY_GUARD {
            return Vec::new();
        }
        self.pop_approval(decision)
    }

    fn pop_approval(&mut self, decision: ApprovalDecision) -> Vec<UiAction> {
        if let Some(approval) = self.pending_approvals.pop_front() {
            vec![UiAction::Send(Command::ApproveTool {
                tool_use_id: approval.tool_use_id,
                decision,
            })]
        } else {
            Vec::new()
        }
    }

    /// 忙碌态默认 `Enter` 发送 `FollowUp`（不打断当前工具链），`Alt+Enter`/`Ctrl+Enter` 触发立即 `Steer`。
    fn submit_input(&mut self, steer_now: bool, now: Instant) -> Vec<UiAction> {
        let text = self.editor.as_str().trim().to_owned();
        if text.is_empty() {
            return Vec::new();
        }
        self.editor.history.push(&text);
        self.editor.clear();
        self.slash_palette.reset();
        self.scroll_to_bottom();

        if let Some(slash) = parse_slash_command(&text, true) {
            return self.execute_slash_command(slash, now);
        }

        if !self.busy {
            self.assistant_open = false;
            self.transcript.push(TranscriptItem::User(text.clone()));
            self.busy = true;
            self.cancel_requested = false;
            self.pending_initial_turn = true;
            self.activity = TurnActivity::Generating;
            self.turn_started_at = Some(now);
            return vec![UiAction::Send(Command::Prompt { text })];
        }

        if steer_now && self.in_turn {
            self.assistant_open = false;
            self.transcript.push(TranscriptItem::Steer(text.clone()));
            vec![UiAction::Send(Command::Steer { text })]
        } else {
            self.queued_follow_ups.push_back(text.clone());
            self.set_toast(
                format!("Queued follow-up ({})", self.queued_follow_ups.len()),
                false,
                now,
            );
            vec![UiAction::Send(Command::FollowUp { text })]
        }
    }

    fn execute_slash_command(&mut self, slash: SlashCommand, now: Instant) -> Vec<UiAction> {
        match slash {
            SlashCommand::Help => {
                self.overlay = ActiveOverlay::Help;
                Vec::new()
            }
            SlashCommand::Exit => vec![UiAction::Send(Command::Shutdown), UiAction::Quit],
            SlashCommand::Clear => {
                self.clear_transcript();
                self.set_toast("Transcript cleared", false, now);
                Vec::new()
            }
            SlashCommand::ToggleThinking => {
                self.show_thinking = !self.show_thinking;
                self.set_toast(
                    if self.show_thinking {
                        "Thinking expanded"
                    } else {
                        "Thinking collapsed"
                    },
                    false,
                    now,
                );
                Vec::new()
            }
            SlashCommand::ToggleTools => {
                self.expand_tools = !self.expand_tools;
                self.set_toast(
                    if self.expand_tools {
                        "Tool outputs expanded"
                    } else {
                        "Tool outputs collapsed"
                    },
                    false,
                    now,
                );
                Vec::new()
            }
            SlashCommand::Steer(msg) => {
                if self.in_turn {
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::Steer(msg.clone()));
                    vec![UiAction::Send(Command::Steer { text: msg })]
                } else if self.busy {
                    self.queued_follow_ups.push_back(msg.clone());
                    self.set_toast("Queued follow-up after compaction", false, now);
                    vec![UiAction::Send(Command::FollowUp { text: msg })]
                } else {
                    self.assistant_open = false;
                    self.transcript.push(TranscriptItem::User(msg.clone()));
                    self.busy = true;
                    self.cancel_requested = false;
                    self.pending_initial_turn = true;
                    self.activity = TurnActivity::Generating;
                    self.turn_started_at = Some(now);
                    vec![UiAction::Send(Command::Prompt { text: msg })]
                }
            }
            SlashCommand::Mode(mode) => {
                self.permission_mode = mode;
                self.set_toast(format!("Permission mode -> {mode}"), false, now);
                vec![UiAction::Send(Command::SetPermissionMode { mode })]
            }
            SlashCommand::Error(err) => {
                self.set_toast(err, true, now);
                Vec::new()
            }
            SlashCommand::Compact | SlashCommand::Tree | SlashCommand::Fork(_) if self.busy => {
                self.set_toast(
                    "Wait for the active operation to finish (or press Esc to cancel)",
                    true,
                    now,
                );
                Vec::new()
            }
            SlashCommand::Compact => {
                self.busy = true;
                self.compacting = true;
                self.cancel_requested = false;
                self.activity = TurnActivity::Compacting;
                self.turn_started_at = Some(now);
                self.assistant_open = false;
                self.set_toast("Compacting context…", false, now);
                vec![UiAction::Send(Command::Compact)]
            }
            SlashCommand::Tree => vec![UiAction::Send(Command::Tree)],
            SlashCommand::Fork(entry_id) => vec![UiAction::Send(Command::Fork { entry_id })],
        }
    }
}
