use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{ApprovalDecision, Command, PermissionMode, RewindScope};

use crate::tui::app::{AppEffect, AppState, MAX_QUEUED_PROMPTS, TranscriptItem};
use crate::tui::composer::ManualStashOutcome;
use crate::tui::keymap::{
    ApprovalAction, ApprovalFeedbackAction, CompletionPopupAction, ComposerAction, GlobalAction,
    HelpModalAction, PlanApprovalAction, SessionsModalAction, resolve_approval_feedback_key,
    resolve_approval_key, resolve_completion_popup_key, resolve_composer_key, resolve_global_key,
    resolve_help_modal_key, resolve_plan_approval_key, resolve_sessions_modal_key,
};
use crate::tui::modals::HelpModal;

impl AppState {
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        self.footer_notice = None;

        if let Some(action) = resolve_global_key(key) {
            return match action {
                GlobalAction::CtrlC => self.handle_ctrl_c(),
                GlobalAction::Redraw => vec![AppEffect::Redraw],
            };
        }

        if self.help_modal.is_some() {
            self.handle_help_modal_key(key);
            return Vec::new();
        }

        if self.copy_modal.is_some() {
            return self.handle_copy_modal_key(key);
        }

        if self.sessions_modal.is_some() {
            return self.handle_sessions_modal_key(key);
        }

        if self.rewind_modal.is_some() {
            return self.handle_rewind_modal_key(key);
        }

        if self.approval_modal.is_some() {
            return self.handle_approval_modal_key(key);
        }

        if self.plan_modal.is_some() {
            return self.handle_plan_modal_key(key);
        }

        if self.completion_popup.is_some()
            && let Some(effects) = self.try_handle_completion_popup_key(key)
        {
            return effects;
        }

        self.handle_composer_key(key)
    }

    pub(super) fn handle_paste(&mut self, text: &str) {
        self.footer_notice = None;
        if self.help_modal.is_some()
            || self.copy_modal.is_some()
            || self.sessions_modal.is_some()
            || self.rewind_modal.is_some()
        {
            return;
        }
        if let Some(modal) = &mut self.approval_modal {
            if modal.feedback_mode {
                modal.feedback_input.insert_sanitized_paste(text);
            }
            return;
        }
        if let Some(modal) = &mut self.plan_modal {
            if modal.feedback_mode {
                modal.feedback_input.insert_sanitized_paste(text);
            }
            return;
        }
        if self.composer.insert_paste(text) {
            self.footer_notice =
                Some("Collapsed large paste into badge (expands on send).".to_string());
        }
        self.sync_completion_popup();
    }

    pub(super) fn handle_mouse_scroll(&mut self, up: bool) {
        const MOUSE_SCROLL_LINES: usize = 3;
        if let Some(modal) = self.help_modal.as_mut() {
            if up {
                modal.scroll = modal.scroll.saturating_sub(MOUSE_SCROLL_LINES);
            } else {
                modal.scroll = modal
                    .scroll
                    .saturating_add(MOUSE_SCROLL_LINES)
                    .min(modal.max_scroll);
            }
            return;
        }
        if let Some(modal) = self.plan_modal.as_mut() {
            if up {
                modal.scroll = modal.scroll.saturating_sub(MOUSE_SCROLL_LINES);
            } else {
                modal.scroll = modal
                    .scroll
                    .saturating_add(MOUSE_SCROLL_LINES)
                    .min(modal.max_scroll);
            }
            return;
        }
        if let Some(modal) = self.approval_modal.as_mut() {
            if up {
                modal.scroll = modal.scroll.saturating_sub(MOUSE_SCROLL_LINES);
            } else {
                modal.scroll = modal
                    .scroll
                    .saturating_add(MOUSE_SCROLL_LINES)
                    .min(modal.max_scroll);
            }
            return;
        }
        if up {
            self.scroll_up(MOUSE_SCROLL_LINES);
        } else {
            self.scroll_down(MOUSE_SCROLL_LINES);
        }
    }

    pub(super) fn toggle_collapsible_items(&mut self) {
        let any_collapsed = self.transcript.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::Tool {
                    expanded: false,
                    ..
                } | TranscriptItem::LocalShell {
                    expanded: false,
                    ..
                } | TranscriptItem::Thinking {
                    expanded: false,
                    ..
                } | TranscriptItem::Compacted {
                    expanded: false,
                    ..
                }
            )
        });
        for item in &mut self.transcript {
            match item {
                TranscriptItem::Tool { expanded, .. }
                | TranscriptItem::LocalShell { expanded, .. }
                | TranscriptItem::Thinking { expanded, .. }
                | TranscriptItem::Compacted { expanded, .. } => {
                    *expanded = any_collapsed;
                }
                _ => {}
            }
        }
    }

    pub(super) fn scroll_up(&mut self, lines: usize) {
        self.follow_tail = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(lines);
    }

    pub(super) fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll_offset.saturating_add(lines);
        if next >= self.max_scroll {
            self.scroll_offset = self.max_scroll;
            self.follow_tail = true;
        } else {
            self.scroll_offset = next;
        }
    }

    fn handle_ctrl_c(&mut self) -> Vec<AppEffect> {
        if self.help_modal.is_some() {
            self.help_modal = None;
            return Vec::new();
        }
        if self.copy_modal.is_some() {
            self.copy_modal = None;
            return Vec::new();
        }
        if self.sessions_modal.is_some() {
            self.sessions_modal = None;
            return Vec::new();
        }
        if self.rewind_modal.is_some() {
            self.rewind_modal = None;
            return Vec::new();
        }
        if self.plan_modal.is_some() {
            self.plan_modal = None;
            return Vec::new();
        }
        if self.busy || self.approval_modal.is_some() {
            self.approval_modal = None;
            self.pause_queue_on_interruption();
            return vec![AppEffect::SendCommand(Command::CancelTurn)];
        }
        if self.composer.is_shell_mode() {
            self.composer.clear();
            self.composer.exit_shell_mode();
            self.completion_popup = None;
            self.dismissed_completion = None;
            self.footer_notice = Some("Exited shell mode. Press Ctrl+C again to quit.".to_string());
            return Vec::new();
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.completion_popup = None;
            self.dismissed_completion = None;
            self.footer_notice = Some("Input cleared. Press Ctrl+C again to quit.".to_string());
            return Vec::new();
        }
        vec![AppEffect::Quit]
    }

    fn handle_help_modal_key(&mut self, key: KeyEvent) {
        let Some(modal) = &mut self.help_modal else {
            return;
        };
        let Some(action) = resolve_help_modal_key(key) else {
            return;
        };
        match action {
            HelpModalAction::Close => self.help_modal = None,
            HelpModalAction::ScrollUp => modal.scroll = modal.scroll.saturating_sub(1),
            HelpModalAction::ScrollDown => {
                modal.scroll = modal.scroll.saturating_add(1).min(modal.max_scroll);
            }
            HelpModalAction::PageUp => modal.scroll = modal.scroll.saturating_sub(8),
            HelpModalAction::PageDown => {
                modal.scroll = modal.scroll.saturating_add(8).min(modal.max_scroll);
            }
            HelpModalAction::ScrollTop => modal.scroll = 0,
            HelpModalAction::ScrollBottom => modal.scroll = modal.max_scroll,
        }
    }

    fn handle_copy_modal_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(modal) = &mut self.copy_modal else {
            return Vec::new();
        };
        let Some(action) = resolve_sessions_modal_key(key) else {
            return Vec::new();
        };
        match action {
            SessionsModalAction::Close => {
                self.copy_modal = None;
            }
            SessionsModalAction::SelectPrev => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            SessionsModalAction::SelectNext => {
                if modal.selected + 1 < modal.entries.len() {
                    modal.selected += 1;
                }
            }
            SessionsModalAction::Confirm => {
                if let Some(chosen) = modal.entries.get(modal.selected).cloned() {
                    self.copy_modal = None;
                    return vec![AppEffect::CopyToClipboard {
                        label: chosen.label,
                        content: chosen.content,
                    }];
                }
                self.copy_modal = None;
            }
        }
        Vec::new()
    }

    fn handle_rewind_modal_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(modal) = &mut self.rewind_modal else {
            return Vec::new();
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
        match key.code {
            KeyCode::Esc | KeyCode::Char('q' | 'Q') if plain => {
                self.rewind_modal = None;
            }
            KeyCode::Up | KeyCode::Char('k') if plain => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            KeyCode::Down | KeyCode::Char('j') if plain => {
                if modal.selected + 1 < modal.checkpoints.len() {
                    modal.selected += 1;
                }
            }
            KeyCode::Char('b' | 'B') | KeyCode::Enter if plain => {
                if let Some(cp) = modal.checkpoints.get(modal.selected) {
                    let target_turn_id = cp.turn_id.clone();
                    self.rewind_modal = None;
                    return vec![AppEffect::SendCommand(Command::Rewind {
                        target_turn_id,
                        scope: RewindScope::Both,
                    })];
                }
            }
            KeyCode::Char('f' | 'F') if plain => {
                if let Some(cp) = modal.checkpoints.get(modal.selected) {
                    let target_turn_id = cp.turn_id.clone();
                    self.rewind_modal = None;
                    return vec![AppEffect::SendCommand(Command::Rewind {
                        target_turn_id,
                        scope: RewindScope::FilesOnly,
                    })];
                }
            }
            KeyCode::Char('c' | 'C') if plain => {
                if let Some(cp) = modal.checkpoints.get(modal.selected) {
                    let target_turn_id = cp.turn_id.clone();
                    self.rewind_modal = None;
                    return vec![AppEffect::SendCommand(Command::Rewind {
                        target_turn_id,
                        scope: RewindScope::ConversationOnly,
                    })];
                }
            }
            _ => {}
        }
        Vec::new()
    }

    fn handle_sessions_modal_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(modal) = &mut self.sessions_modal else {
            return Vec::new();
        };
        let Some(action) = resolve_sessions_modal_key(key) else {
            return Vec::new();
        };
        match action {
            SessionsModalAction::Close => {
                self.sessions_modal = None;
            }
            SessionsModalAction::SelectPrev => {
                modal.selected = modal.selected.saturating_sub(1);
            }
            SessionsModalAction::SelectNext => {
                if modal.selected + 1 < modal.sessions.len() {
                    modal.selected += 1;
                }
            }
            SessionsModalAction::Confirm => {
                if let Some(chosen) = modal.sessions.get(modal.selected) {
                    let target_id = chosen.session_id.clone();
                    self.sessions_modal = None;
                    return vec![AppEffect::SwitchSession(target_id)];
                }
                self.sessions_modal = None;
            }
        }
        Vec::new()
    }

    fn handle_plan_modal_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(modal) = &mut self.plan_modal else {
            return Vec::new();
        };
        if modal.feedback_mode {
            let Some(action) = resolve_approval_feedback_key(key) else {
                return Vec::new();
            };
            match action {
                ApprovalFeedbackAction::Cancel => modal.feedback_mode = false,
                ApprovalFeedbackAction::Submit => {
                    let trimmed = modal.feedback_input.text().trim().to_string();
                    self.plan_modal = None;
                    if trimmed.is_empty() {
                        return Vec::new();
                    }
                    return self.dispatch_prompt(format!("Please revise the plan: {trimmed}"));
                }
                ApprovalFeedbackAction::MoveLeft => modal.feedback_input.move_left(),
                ApprovalFeedbackAction::MoveRight => modal.feedback_input.move_right(),
                ApprovalFeedbackAction::MoveWordLeft => modal.feedback_input.move_word_left(),
                ApprovalFeedbackAction::MoveWordRight => modal.feedback_input.move_word_right(),
                ApprovalFeedbackAction::MoveLineStart => modal.feedback_input.move_start(),
                ApprovalFeedbackAction::MoveLineEnd => modal.feedback_input.move_end(),
                ApprovalFeedbackAction::Backspace => modal.feedback_input.backspace(),
                ApprovalFeedbackAction::Delete => modal.feedback_input.delete(),
                ApprovalFeedbackAction::DeleteWordBack => modal.feedback_input.delete_word_back(),
                ApprovalFeedbackAction::DeleteWordForward => {
                    modal.feedback_input.delete_word_forward();
                }
                ApprovalFeedbackAction::DeleteToLineStart => modal.feedback_input.delete_to_start(),
                ApprovalFeedbackAction::DeleteToLineEnd => modal.feedback_input.delete_to_end(),
                ApprovalFeedbackAction::InsertChar(ch) => modal.feedback_input.insert_char(ch),
            }
            return Vec::new();
        }

        let Some(action) = resolve_plan_approval_key(key) else {
            return Vec::new();
        };
        match action {
            PlanApprovalAction::ApproveDefault => {
                self.plan_modal = None;
                let mut effects = vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode: PermissionMode::Default,
                })];
                effects.extend(self.dispatch_prompt(
                    "Plan approved. Proceed with implementing the confirmed plan.".to_string(),
                ));
                return effects;
            }
            PlanApprovalAction::ApproveAcceptEdits => {
                self.plan_modal = None;
                let mut effects = vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode: PermissionMode::AcceptEdits,
                })];
                effects.extend(self.dispatch_prompt(
                    "Plan approved. Proceed with implementing the confirmed plan.".to_string(),
                ));
                return effects;
            }
            PlanApprovalAction::EnterRevise => modal.feedback_mode = true,
            PlanApprovalAction::Close => self.plan_modal = None,
            PlanApprovalAction::ScrollUp => modal.scroll = modal.scroll.saturating_sub(1),
            PlanApprovalAction::ScrollDown => {
                modal.scroll = modal.scroll.saturating_add(1).min(modal.max_scroll);
            }
            PlanApprovalAction::PageUp => modal.scroll = modal.scroll.saturating_sub(8),
            PlanApprovalAction::PageDown => {
                modal.scroll = modal.scroll.saturating_add(8).min(modal.max_scroll);
            }
            PlanApprovalAction::ScrollTop => modal.scroll = 0,
            PlanApprovalAction::ScrollBottom => modal.scroll = modal.max_scroll,
        }
        Vec::new()
    }

    fn handle_approval_modal_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(modal) = &mut self.approval_modal else {
            return Vec::new();
        };
        if modal.feedback_mode {
            let Some(action) = resolve_approval_feedback_key(key) else {
                return Vec::new();
            };
            match action {
                ApprovalFeedbackAction::Cancel => modal.feedback_mode = false,
                ApprovalFeedbackAction::Submit => {
                    let id = modal.request.tool_call_id.clone();
                    let trimmed = modal.feedback_input.text().trim();
                    let feedback = (!trimmed.is_empty()).then(|| trimmed.to_string());
                    self.approval_modal = None;
                    return vec![AppEffect::SendCommand(Command::ResolveApproval {
                        tool_call_id: id,
                        decision: ApprovalDecision::Deny,
                        feedback,
                    })];
                }
                ApprovalFeedbackAction::MoveLeft => modal.feedback_input.move_left(),
                ApprovalFeedbackAction::MoveRight => modal.feedback_input.move_right(),
                ApprovalFeedbackAction::MoveWordLeft => modal.feedback_input.move_word_left(),
                ApprovalFeedbackAction::MoveWordRight => modal.feedback_input.move_word_right(),
                ApprovalFeedbackAction::MoveLineStart => modal.feedback_input.move_start(),
                ApprovalFeedbackAction::MoveLineEnd => modal.feedback_input.move_end(),
                ApprovalFeedbackAction::Backspace => modal.feedback_input.backspace(),
                ApprovalFeedbackAction::Delete => modal.feedback_input.delete(),
                ApprovalFeedbackAction::DeleteWordBack => modal.feedback_input.delete_word_back(),
                ApprovalFeedbackAction::DeleteWordForward => {
                    modal.feedback_input.delete_word_forward();
                }
                ApprovalFeedbackAction::DeleteToLineStart => modal.feedback_input.delete_to_start(),
                ApprovalFeedbackAction::DeleteToLineEnd => modal.feedback_input.delete_to_end(),
                ApprovalFeedbackAction::InsertChar(ch) => modal.feedback_input.insert_char(ch),
            }
            return Vec::new();
        }

        let Some(action) = resolve_approval_key(key) else {
            return Vec::new();
        };
        match action {
            ApprovalAction::AllowOnce => {
                let id = modal.request.tool_call_id.clone();
                self.approval_modal = None;
                return vec![AppEffect::SendCommand(Command::ResolveApproval {
                    tool_call_id: id,
                    decision: ApprovalDecision::AllowOnce,
                    feedback: None,
                })];
            }
            ApprovalAction::AllowSession => {
                let id = modal.request.tool_call_id.clone();
                self.approval_modal = None;
                return vec![AppEffect::SendCommand(Command::ResolveApproval {
                    tool_call_id: id,
                    decision: ApprovalDecision::AllowSession,
                    feedback: None,
                })];
            }
            ApprovalAction::AllowProject => {
                let id = modal.request.tool_call_id.clone();
                self.approval_modal = None;
                return vec![AppEffect::SendCommand(Command::ResolveApproval {
                    tool_call_id: id,
                    decision: ApprovalDecision::AllowProject,
                    feedback: None,
                })];
            }
            ApprovalAction::Deny => {
                let id = modal.request.tool_call_id.clone();
                self.approval_modal = None;
                return vec![AppEffect::SendCommand(Command::ResolveApproval {
                    tool_call_id: id,
                    decision: ApprovalDecision::Deny,
                    feedback: None,
                })];
            }
            ApprovalAction::EnterFeedback => modal.feedback_mode = true,
            ApprovalAction::ScrollUp => modal.scroll = modal.scroll.saturating_sub(1),
            ApprovalAction::ScrollDown => {
                modal.scroll = modal.scroll.saturating_add(1).min(modal.max_scroll);
            }
            ApprovalAction::PageUp => modal.scroll = modal.scroll.saturating_sub(8),
            ApprovalAction::PageDown => {
                modal.scroll = modal.scroll.saturating_add(8).min(modal.max_scroll);
            }
            ApprovalAction::ScrollTop => modal.scroll = 0,
            ApprovalAction::ScrollBottom => modal.scroll = modal.max_scroll,
        }
        Vec::new()
    }

    fn try_handle_completion_popup_key(&mut self, key: KeyEvent) -> Option<Vec<AppEffect>> {
        let action = resolve_completion_popup_key(key)?;
        let popup = self.completion_popup.as_mut()?;
        match action {
            CompletionPopupAction::Dismiss => {
                self.dismissed_completion = Some((popup.kind.clone(), popup.replace_start));
                self.completion_popup = None;
                Some(Vec::new())
            }
            CompletionPopupAction::SelectPrev => {
                popup.select_prev();
                Some(Vec::new())
            }
            CompletionPopupAction::SelectNext => {
                popup.select_next();
                Some(Vec::new())
            }
            CompletionPopupAction::AcceptTab | CompletionPopupAction::AcceptEnter => {
                let is_enter = matches!(action, CompletionPopupAction::AcceptEnter);
                let is_mention = matches!(
                    popup.kind,
                    crate::tui::completion::CompletionKind::FileMention
                );
                let is_shell_history = matches!(
                    popup.kind,
                    crate::tui::completion::CompletionKind::ShellHistory
                );
                if is_shell_history && is_enter && !self.composer.is_empty() && !popup.navigated {
                    self.completion_popup = None;
                    return None;
                }
                if let Some(selected) = popup.selected_item().cloned() {
                    let start = popup.replace_start;
                    let end = popup.replace_end.min(self.composer.cursor_byte());
                    let is_dir_mention = is_mention && selected.insert_text.ends_with('/');
                    let replacement = if is_enter && is_dir_mention {
                        format!("{} ", selected.insert_text)
                    } else if is_enter && selected.submit_on_enter {
                        selected.insert_text.trim_end().to_string()
                    } else {
                        selected.insert_text
                    };
                    self.composer.replace_range(start, end, &replacement);
                    self.completion_popup = None;
                    self.dismissed_completion = None;

                    if is_enter && selected.submit_on_enter {
                        return Some(self.submit_composer_prompt());
                    }
                    if selected.reopen_after_insert && !(is_enter && is_dir_mention) {
                        self.sync_completion_popup();
                    }
                    return Some(Vec::new());
                }
                self.completion_popup = None;
                if !is_enter {
                    return Some(Vec::new());
                }
                // Fall through on Enter so unmatched `/typo`, custom `/model`, or raw `@` submits normally.
                None
            }
        }
    }

    fn submit_composer_prompt(&mut self) -> Vec<AppEffect> {
        if self.composer.is_shell_mode() {
            if self.busy {
                self.footer_notice = Some(
                    "Wait for the active turn to finish before running ! commands.".to_string(),
                );
                return Vec::new();
            }
            if let Some(command) = self.composer.take_shell_command() {
                self.completion_popup = None;
                self.dismissed_completion = None;
                self.busy = true;
                self.follow_tail = true;
                return vec![AppEffect::SendCommand(Command::RunLocalShell { command })];
            }
            return Vec::new();
        }
        if self.busy {
            if self.composer.text().trim().is_empty() {
                return Vec::new();
            }
            if self.queued_prompts.len() >= MAX_QUEUED_PROMPTS {
                self.footer_notice = Some(format!(
                    "Prompt queue full (max {MAX_QUEUED_PROMPTS}). Press Esc on empty input to edit."
                ));
                return Vec::new();
            }
            let Some(prompt) = self.composer.take_prompt() else {
                return Vec::new();
            };
            self.completion_popup = None;
            self.dismissed_completion = None;
            self.queued_prompts.push_back(prompt);
            self.footer_notice = Some(format!(
                "Queued prompt ({}/{}). Press Esc on empty input to edit.",
                self.queued_prompts.len(),
                MAX_QUEUED_PROMPTS
            ));
            return Vec::new();
        }
        if let Some(prompt) = self.composer.take_prompt() {
            self.completion_popup = None;
            self.dismissed_completion = None;
            return self.dispatch_prompt(prompt);
        }
        Vec::new()
    }

    fn handle_composer_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(action) = resolve_composer_key(key) else {
            return Vec::new();
        };
        match action {
            ComposerAction::ToggleCollapsible => self.toggle_collapsible_items(),
            ComposerAction::ToggleDraftStash => match self.composer.toggle_manual_stash() {
                ManualStashOutcome::Stashed => {
                    self.completion_popup = None;
                    self.dismissed_completion = None;
                    self.footer_notice =
                        Some("Draft stashed. Press Ctrl+S on empty input to restore.".to_string());
                }
                ManualStashOutcome::Restored => {
                    self.sync_completion_popup();
                    self.footer_notice = Some("Restored stashed draft.".to_string());
                }
                ManualStashOutcome::Empty => {
                    self.footer_notice = Some("Nothing to stash or restore.".to_string());
                }
            },
            ComposerAction::OpenExternalEditor => {
                if self.busy {
                    self.footer_notice = Some(
                        "Wait for the active turn to finish before opening external editor."
                            .to_string(),
                    );
                    return Vec::new();
                }
                self.completion_popup = None;
                self.dismissed_completion = None;
                return vec![AppEffect::OpenExternalEditor];
            }
            ComposerAction::CyclePermissionMode => {
                if self.busy {
                    self.footer_notice = Some(
                        "Wait for the active turn to finish before switching permission mode."
                            .to_string(),
                    );
                    return Vec::new();
                }
                let next_mode = self.permission_mode.cycle_next();
                return vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode: next_mode,
                })];
            }
            ComposerAction::PopQueuedPrompt => {
                if self.composer.is_shell_mode() && self.composer.is_empty() {
                    self.composer.exit_shell_mode();
                    self.sync_completion_popup();
                } else if self.composer.is_empty()
                    && let Some(prompt) = self.queued_prompts.pop_back()
                {
                    self.composer.set_text(prompt);
                    if self.queued_prompts.is_empty() {
                        self.queue_paused = false;
                    }
                    self.sync_completion_popup();
                    self.footer_notice =
                        Some("Popped queued prompt back into composer.".to_string());
                } else if self.busy {
                    self.pause_queue_on_interruption();
                    return vec![AppEffect::SendCommand(Command::CancelTurn)];
                }
            }
            ComposerAction::InsertNewline => {
                self.composer.insert_newline();
                self.sync_completion_popup();
            }
            ComposerAction::Submit => {
                if self.composer.convert_trailing_backslash_to_newline() {
                    self.sync_completion_popup();
                    return Vec::new();
                }
                return self.submit_composer_prompt();
            }
            ComposerAction::Backspace => {
                if self.composer.is_shell_mode() && self.composer.is_empty() {
                    self.composer.exit_shell_mode();
                } else {
                    self.composer.backspace();
                }
                self.sync_completion_popup();
            }
            ComposerAction::Delete => {
                self.composer.delete();
                self.sync_completion_popup();
            }
            ComposerAction::DeleteOrQuit => {
                if self.composer.is_empty() {
                    if !self.busy {
                        return vec![AppEffect::Quit];
                    }
                } else {
                    self.composer.delete();
                    self.sync_completion_popup();
                }
            }
            ComposerAction::DeleteWordBack => {
                self.composer.delete_word_back();
                self.sync_completion_popup();
            }
            ComposerAction::DeleteWordForward => {
                self.composer.delete_word_forward();
                self.sync_completion_popup();
            }
            ComposerAction::DeleteToLineStart => {
                self.composer.delete_to_line_start();
                self.sync_completion_popup();
            }
            ComposerAction::DeleteToLineEnd => {
                self.composer.delete_to_line_end();
                self.sync_completion_popup();
            }
            ComposerAction::MoveLeft => {
                self.composer.move_left();
                self.sync_completion_popup();
            }
            ComposerAction::MoveRight => {
                self.composer.move_right();
                self.sync_completion_popup();
            }
            ComposerAction::MoveWordLeft => {
                self.composer.move_word_left();
                self.sync_completion_popup();
            }
            ComposerAction::MoveWordRight => {
                self.composer.move_word_right();
                self.sync_completion_popup();
            }
            ComposerAction::MoveLineStart => {
                self.composer.move_line_start();
                self.sync_completion_popup();
            }
            ComposerAction::MoveLineEnd => {
                self.composer.move_line_end();
                self.sync_completion_popup();
            }
            ComposerAction::MoveDocStart => {
                self.composer.move_doc_start();
                self.sync_completion_popup();
            }
            ComposerAction::MoveDocEnd => {
                self.composer.move_doc_end();
                self.sync_completion_popup();
            }
            ComposerAction::MoveUpOrHistory => {
                self.composer.move_up_or_history();
                self.sync_completion_popup();
            }
            ComposerAction::MoveDownOrHistory => {
                self.composer.move_down_or_history();
                self.sync_completion_popup();
            }
            ComposerAction::ScrollTranscriptUp => self.scroll_up(1),
            ComposerAction::ScrollTranscriptDown => self.scroll_down(1),
            ComposerAction::PageTranscriptUp => self.scroll_up(self.page_scroll_step()),
            ComposerAction::PageTranscriptDown => self.scroll_down(self.page_scroll_step()),
            ComposerAction::ScrollTranscriptTop => {
                self.follow_tail = false;
                self.scroll_offset = 0;
            }
            ComposerAction::ScrollTranscriptBottom => {
                self.scroll_offset = self.max_scroll;
                self.follow_tail = true;
            }
            ComposerAction::InsertChar('?')
                if self.composer.is_empty() && !self.composer.is_shell_mode() =>
            {
                self.help_modal = Some(HelpModal::default());
            }
            ComposerAction::InsertChar('!')
                if self.composer.is_empty() && !self.composer.is_shell_mode() =>
            {
                self.composer.enter_shell_mode();
                self.sync_completion_popup();
            }
            ComposerAction::InsertChar(ch) => {
                self.composer.insert_char(ch);
                self.sync_completion_popup();
            }
        }
        Vec::new()
    }
}
