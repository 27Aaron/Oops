use crossterm::event::KeyEvent;
use oops_proto::{ApprovalDecision, Command};

use crate::tui::app::{AppEffect, AppState, TranscriptItem};
use crate::tui::keymap::{
    ApprovalAction, ApprovalFeedbackAction, ComposerAction, GlobalAction, MentionPopupAction,
    SessionsModalAction, resolve_approval_feedback_key, resolve_approval_key, resolve_composer_key,
    resolve_global_key, resolve_mention_popup_key, resolve_sessions_modal_key,
};
use crate::tui::slash::parse_slash_command;

impl AppState {
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        self.footer_notice = None;

        if let Some(action) = resolve_global_key(key) {
            return match action {
                GlobalAction::CtrlC => self.handle_ctrl_c(),
                GlobalAction::Redraw => vec![AppEffect::Redraw],
            };
        }

        if self.sessions_modal.is_some() {
            return self.handle_sessions_modal_key(key);
        }

        if self.approval_modal.is_some() {
            return self.handle_approval_modal_key(key);
        }

        if self.mention_popup.is_some()
            && let Some(effects) = self.try_handle_mention_popup_key(key)
        {
            return effects;
        }

        self.handle_composer_key(key)
    }

    pub(super) fn handle_paste(&mut self, text: &str) {
        self.footer_notice = None;
        if self.sessions_modal.is_some() {
            return;
        }
        if let Some(modal) = &mut self.approval_modal {
            if modal.feedback_mode {
                modal.feedback_input.insert_sanitized_paste(text);
            }
            return;
        }
        self.composer.insert_str(text);
        self.sync_mention_popup();
    }

    fn handle_ctrl_c(&mut self) -> Vec<AppEffect> {
        if self.sessions_modal.is_some() {
            self.sessions_modal = None;
            return Vec::new();
        }
        if self.busy || self.approval_modal.is_some() {
            self.approval_modal = None;
            return vec![AppEffect::SendCommand(Command::CancelTurn)];
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.mention_popup = None;
            self.dismissed_mention_at = None;
            self.footer_notice = Some("Input cleared. Press Ctrl+C again to quit.".to_string());
            return Vec::new();
        }
        vec![AppEffect::Quit]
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

    fn try_handle_mention_popup_key(&mut self, key: KeyEvent) -> Option<Vec<AppEffect>> {
        let action = resolve_mention_popup_key(key)?;
        let popup = self.mention_popup.as_mut()?;
        match action {
            MentionPopupAction::Dismiss => {
                self.dismissed_mention_at = Some(popup.at_byte);
                self.mention_popup = None;
                Some(Vec::new())
            }
            MentionPopupAction::SelectPrev => {
                popup.select_prev();
                Some(Vec::new())
            }
            MentionPopupAction::SelectNext => {
                popup.select_next();
                Some(Vec::new())
            }
            MentionPopupAction::AcceptTab | MentionPopupAction::AcceptEnter => {
                if let Some(selected) = popup.selected_path().map(ToOwned::to_owned) {
                    let start = popup.at_byte;
                    let end = self.composer.cursor_byte();
                    self.composer
                        .replace_range(start, end, &format!("@{selected} "));
                    self.mention_popup = None;
                    self.dismissed_mention_at = None;
                    return Some(Vec::new());
                }
                self.mention_popup = None;
                if matches!(action, MentionPopupAction::AcceptTab) {
                    return Some(Vec::new());
                }
                // Fall through on Enter so unmatched `@` text still submits.
                None
            }
        }
    }

    fn handle_composer_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let Some(action) = resolve_composer_key(key) else {
            return Vec::new();
        };
        match action {
            ComposerAction::ToggleCollapsible => self.toggle_collapsible_items(),
            ComposerAction::InsertNewline => {
                self.composer.insert_newline();
                self.sync_mention_popup();
            }
            ComposerAction::Submit => {
                if self.composer.convert_trailing_backslash_to_newline() {
                    self.sync_mention_popup();
                    return Vec::new();
                }
                if self.busy {
                    return Vec::new();
                }
                if let Some(prompt) = self.composer.take_prompt() {
                    self.mention_popup = None;
                    self.dismissed_mention_at = None;
                    if let Some(slash) = parse_slash_command(&prompt) {
                        return self.handle_slash_action(slash);
                    }
                    self.transcript.push(TranscriptItem::User(prompt.clone()));
                    self.follow_tail = true;
                    self.busy = true;
                    return vec![AppEffect::SendCommand(Command::SubmitPrompt { prompt })];
                }
            }
            ComposerAction::Backspace => {
                self.composer.backspace();
                self.sync_mention_popup();
            }
            ComposerAction::Delete => {
                self.composer.delete();
                self.sync_mention_popup();
            }
            ComposerAction::DeleteOrQuit => {
                if self.composer.is_empty() {
                    if !self.busy {
                        return vec![AppEffect::Quit];
                    }
                } else {
                    self.composer.delete();
                    self.sync_mention_popup();
                }
            }
            ComposerAction::DeleteWordBack => {
                self.composer.delete_word_back();
                self.sync_mention_popup();
            }
            ComposerAction::DeleteWordForward => {
                self.composer.delete_word_forward();
                self.sync_mention_popup();
            }
            ComposerAction::DeleteToLineStart => {
                self.composer.delete_to_line_start();
                self.sync_mention_popup();
            }
            ComposerAction::DeleteToLineEnd => {
                self.composer.delete_to_line_end();
                self.sync_mention_popup();
            }
            ComposerAction::MoveLeft => {
                self.composer.move_left();
                self.sync_mention_popup();
            }
            ComposerAction::MoveRight => {
                self.composer.move_right();
                self.sync_mention_popup();
            }
            ComposerAction::MoveWordLeft => {
                self.composer.move_word_left();
                self.sync_mention_popup();
            }
            ComposerAction::MoveWordRight => {
                self.composer.move_word_right();
                self.sync_mention_popup();
            }
            ComposerAction::MoveLineStart => {
                self.composer.move_line_start();
                self.sync_mention_popup();
            }
            ComposerAction::MoveLineEnd => {
                self.composer.move_line_end();
                self.sync_mention_popup();
            }
            ComposerAction::MoveDocStart => {
                self.composer.move_doc_start();
                self.sync_mention_popup();
            }
            ComposerAction::MoveDocEnd => {
                self.composer.move_doc_end();
                self.sync_mention_popup();
            }
            ComposerAction::MoveUpOrHistory => {
                self.composer.move_up_or_history();
                self.sync_mention_popup();
            }
            ComposerAction::MoveDownOrHistory => {
                self.composer.move_down_or_history();
                self.sync_mention_popup();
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
            ComposerAction::InsertChar(ch) => {
                self.composer.insert_char(ch);
                self.sync_mention_popup();
            }
        }
        Vec::new()
    }
}
