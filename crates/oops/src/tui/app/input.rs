use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::Command;

use crate::tui::completion::CompletionKeyAction;
use crate::tui::composer::ManualStashOutcome;
use crate::tui::modals::{ModalCtrlC, ModalOutcome};

use super::{AppEffect, AppState, MAX_QUEUED_PROMPTS, TranscriptItem};

fn is_plain(modifiers: KeyModifiers) -> bool {
    !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

impl AppState {
    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        self.view.footer_notice = None;

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && !key
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
        {
            match key.code {
                KeyCode::Char('c' | 'C') => return self.handle_ctrl_c(),
                KeyCode::Char('l' | 'L') => return vec![AppEffect::Redraw],
                _ => {}
            }
        }

        if let Some(outcome) = self.modals.handle_key(key) {
            return self.apply_modal_outcome(outcome);
        }

        if let Some(effects) = self.try_handle_completion_popup_key(key) {
            return effects;
        }

        self.handle_composer_key(key)
    }

    pub(in crate::tui) fn handle_paste(&mut self, text: &str) {
        self.view.footer_notice = None;
        if self.modals.handle_paste(text) {
            return;
        }
        if self.composer.insert_paste(text) {
            self.view.footer_notice =
                Some("Collapsed large paste into badge (expands on send).".to_string());
        }
        self.sync_completion_popup();
    }

    pub(in crate::tui) fn handle_mouse_scroll(&mut self, up: bool) {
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

    pub(in crate::tui) fn toggle_collapsible_items(&mut self) {
        let any_collapsed = self.view.transcript.iter().any(|item| {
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
        for item in &mut self.view.transcript {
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

    pub(in crate::tui) fn scroll_up(&mut self, lines: usize) {
        self.view.follow_tail = false;
        self.view.scroll_offset = self.view.scroll_offset.saturating_sub(lines);
    }

    pub(in crate::tui) fn scroll_down(&mut self, lines: usize) {
        let next = self.view.scroll_offset.saturating_add(lines);
        if next >= self.view.max_scroll {
            self.view.scroll_offset = self.view.max_scroll;
            self.view.follow_tail = true;
        } else {
            self.view.scroll_offset = next;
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
        if self.turn.busy {
            self.pause_queue_on_interruption();
            return vec![AppEffect::SendCommand(Command::CancelTurn)];
        }
        if self.composer.is_shell_mode() {
            self.composer.clear();
            self.composer.exit_shell_mode();
            self.completion.popup = None;
            self.completion.dismissed = None;
            self.view.footer_notice =
                Some("Exited shell mode. Press Ctrl+C again to quit.".to_string());
            return Vec::new();
        }
        if !self.composer.is_empty() {
            self.composer.clear();
            self.completion.popup = None;
            self.completion.dismissed = None;
            self.view.footer_notice =
                Some("Input cleared. Press Ctrl+C again to quit.".to_string());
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
        let action = self
            .completion
            .popup
            .as_mut()?
            .handle_key(key, &mut self.composer);
        match action {
            CompletionKeyAction::Ignored => None,
            CompletionKeyAction::KeepOpen => Some(Vec::new()),
            CompletionKeyAction::Dismissed(kind, replace_start) => {
                self.completion.dismissed = Some((kind, replace_start));
                self.completion.popup = None;
                Some(Vec::new())
            }
            CompletionKeyAction::Accepted { reopen, submit } => {
                self.completion.popup = None;
                self.completion.dismissed = None;
                if submit {
                    return Some(self.submit_composer_prompt());
                }
                if reopen {
                    self.sync_completion_popup();
                }
                Some(Vec::new())
            }
            CompletionKeyAction::CloseAndFallThrough => {
                self.completion.popup = None;
                None
            }
            CompletionKeyAction::CloseConsumed => {
                self.completion.popup = None;
                Some(Vec::new())
            }
        }
    }

    fn submit_composer_prompt(&mut self) -> Vec<AppEffect> {
        if self.composer.is_shell_mode() {
            if self.turn.busy {
                self.view.footer_notice = Some(
                    "Wait for the active turn to finish before running ! commands.".to_string(),
                );
                return Vec::new();
            }
            if let Some(command) = self.composer.take_shell_command() {
                self.completion.popup = None;
                self.completion.dismissed = None;
                self.turn.busy = true;
                self.view.follow_tail = true;
                return vec![AppEffect::SendCommand(Command::RunLocalShell { command })];
            }
            return Vec::new();
        }
        if self.turn.busy {
            if self.composer.text().trim().is_empty() {
                return Vec::new();
            }
            if self.queue.prompts.len() >= MAX_QUEUED_PROMPTS {
                self.view.footer_notice = Some(format!(
                    "Prompt queue full (max {MAX_QUEUED_PROMPTS}). Press Esc on empty input to edit."
                ));
                return Vec::new();
            }
            let Some(prompt) = self.composer.take_prompt() else {
                return Vec::new();
            };
            self.completion.popup = None;
            self.completion.dismissed = None;
            self.queue.prompts.push_back(prompt);
            self.view.footer_notice = Some(format!(
                "Queued prompt ({}/{}). Press Esc on empty input to edit.",
                self.queue.prompts.len(),
                MAX_QUEUED_PROMPTS
            ));
            return Vec::new();
        }
        if let Some(prompt) = self.composer.take_prompt() {
            self.completion.popup = None;
            self.completion.dismissed = None;
            return self.dispatch_prompt(prompt);
        }
        Vec::new()
    }

    fn handle_composer_key(&mut self, key: KeyEvent) -> Vec<AppEffect> {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);
        let shift = key.modifiers.contains(KeyModifiers::SHIFT);
        let super_key = key.modifiers.contains(KeyModifiers::SUPER);

        if ctrl && !alt && !super_key {
            match key.code {
                KeyCode::Char('t' | 'T') => {
                    self.toggle_collapsible_items();
                    return Vec::new();
                }
                KeyCode::Char('s' | 'S') => {
                    self.handle_draft_stash_toggle();
                    return Vec::new();
                }
                KeyCode::Char('g' | 'G') => {
                    if self.turn.busy {
                        self.view.footer_notice = Some(
                            "Wait for the active turn to finish before opening external editor."
                                .to_string(),
                        );
                        return Vec::new();
                    }
                    self.completion.popup = None;
                    self.completion.dismissed = None;
                    return vec![AppEffect::OpenExternalEditor];
                }
                KeyCode::Char('d' | 'D') if self.composer.is_empty() => {
                    return if self.turn.busy {
                        Vec::new()
                    } else {
                        vec![AppEffect::Quit]
                    };
                }
                _ => {}
            }
        }

        if alt && !ctrl && !super_key {
            match key.code {
                KeyCode::Up => {
                    self.scroll_up(1);
                    return Vec::new();
                }
                KeyCode::Down => {
                    self.scroll_down(1);
                    return Vec::new();
                }
                KeyCode::Home => {
                    self.view.follow_tail = false;
                    self.view.scroll_offset = 0;
                    return Vec::new();
                }
                KeyCode::End => {
                    self.view.scroll_offset = self.view.max_scroll;
                    self.view.follow_tail = true;
                    return Vec::new();
                }
                _ => {}
            }
        }

        if is_plain(key.modifiers) {
            match key.code {
                KeyCode::BackTab => return self.handle_cycle_permission_mode(),
                KeyCode::Tab if shift => return self.handle_cycle_permission_mode(),
                KeyCode::Esc => return self.handle_escape_key(),
                KeyCode::Enter if !shift => {
                    if self.composer.convert_trailing_backslash_to_newline() {
                        self.sync_completion_popup();
                        return Vec::new();
                    }
                    return self.submit_composer_prompt();
                }
                KeyCode::PageUp => {
                    self.scroll_up(self.page_scroll_step());
                    return Vec::new();
                }
                KeyCode::PageDown => {
                    self.scroll_down(self.page_scroll_step());
                    return Vec::new();
                }
                KeyCode::Char('?')
                    if self.composer.is_empty() && !self.composer.is_shell_mode() =>
                {
                    self.modals.open_help();
                    return Vec::new();
                }
                KeyCode::Char('!')
                    if self.composer.is_empty() && !self.composer.is_shell_mode() =>
                {
                    self.composer.enter_shell_mode();
                    self.sync_completion_popup();
                    return Vec::new();
                }
                _ => {}
            }
        }

        if self.composer.handle_edit_key(key) {
            self.sync_completion_popup();
        }
        Vec::new()
    }

    fn handle_draft_stash_toggle(&mut self) {
        match self.composer.toggle_manual_stash() {
            ManualStashOutcome::Stashed => {
                self.completion.popup = None;
                self.completion.dismissed = None;
                self.view.footer_notice =
                    Some("Draft stashed. Press Ctrl+S on empty input to restore.".to_string());
            }
            ManualStashOutcome::Restored => {
                self.sync_completion_popup();
                self.view.footer_notice = Some("Restored stashed draft.".to_string());
            }
            ManualStashOutcome::Empty => {
                self.view.footer_notice = Some("Nothing to stash or restore.".to_string());
            }
        }
    }

    fn handle_cycle_permission_mode(&mut self) -> Vec<AppEffect> {
        if self.turn.busy {
            self.view.footer_notice = Some(
                "Wait for the active turn to finish before switching permission mode.".to_string(),
            );
            return Vec::new();
        }
        let next_mode = self.runtime.permission_mode.cycle_next();
        vec![AppEffect::SendCommand(Command::SwitchPermissionMode {
            mode: next_mode,
        })]
    }

    fn handle_escape_key(&mut self) -> Vec<AppEffect> {
        if self.composer.is_shell_mode() && self.composer.is_empty() {
            self.composer.exit_shell_mode();
            self.sync_completion_popup();
        } else if self.composer.is_empty()
            && let Some(prompt) = self.queue.prompts.pop_back()
        {
            self.composer.set_text(prompt);
            if self.queue.prompts.is_empty() {
                self.queue.paused = false;
            }
            self.sync_completion_popup();
            self.view.footer_notice = Some("Popped queued prompt back into composer.".to_string());
        } else if self.turn.busy {
            self.pause_queue_on_interruption();
            return vec![AppEffect::SendCommand(Command::CancelTurn)];
        }
        Vec::new()
    }
}
