use crossterm::event::KeyEvent;
use oops_proto::Command;

use crate::tui::app::{AppEffect, AppState, MAX_QUEUED_PROMPTS, TranscriptItem};
use crate::tui::composer::ManualStashOutcome;
use crate::tui::keymap::{
    CompletionPopupAction, ComposerAction, GlobalAction, resolve_completion_popup_key,
    resolve_composer_key, resolve_global_key,
};
use crate::tui::modals::{ModalCtrlC, ModalOutcome};

impl AppState {
    pub(super) fn handle_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        self.footer_notice = None;

        if let Some(action) = resolve_global_key(key) {
            return match action {
                GlobalAction::CtrlC => self.handle_ctrl_c(),
                GlobalAction::Redraw => vec![AppEffect::Redraw],
            };
        }

        if let Some(outcome) = self.modals.handle_key(key) {
            return self.apply_modal_outcome(outcome);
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
        if self.modals.handle_paste(text) {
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
        if self.modals.handle_mouse_scroll(up) {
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
        match self.modals.handle_ctrl_c() {
            ModalCtrlC::Dismissed => return Vec::new(),
            ModalCtrlC::CancelApproval => {
                self.pause_queue_on_interruption();
                return vec![AppEffect::SendCommand(Command::CancelTurn)];
            }
            ModalCtrlC::NotOpen => {}
        }
        if self.busy {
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

    fn apply_modal_outcome(&mut self, outcome: ModalOutcome) -> Vec<AppEffect> {
        match outcome {
            ModalOutcome::Consumed => Vec::new(),
            ModalOutcome::SendCommand(command) => vec![AppEffect::SendCommand(command)],
            ModalOutcome::SwitchSession(session_id) => vec![AppEffect::SwitchSession(session_id)],
            ModalOutcome::CopyToClipboard { label, content } => {
                vec![AppEffect::CopyToClipboard { label, content }]
            }
            ModalOutcome::ApprovePlan { mode } => {
                let mut effects = vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
                    mode,
                })];
                effects.extend(self.dispatch_prompt(
                    "Plan approved. Proceed with implementing the confirmed plan.".to_string(),
                ));
                effects
            }
            ModalOutcome::RevisePlan { feedback } => {
                self.dispatch_prompt(format!("Please revise the plan: {feedback}"))
            }
        }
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
                self.modals.open_help();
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
