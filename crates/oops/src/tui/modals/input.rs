use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{ApprovalDecision, Command, PermissionMode, RewindScope};

use crate::tui::keymap::{
    ApprovalAction, ApprovalFeedbackAction, HelpModalAction, PlanApprovalAction,
    SessionsModalAction, resolve_approval_feedback_key, resolve_approval_key,
    resolve_help_modal_key, resolve_plan_approval_key, resolve_sessions_modal_key,
};

use super::{
    ActiveModal, FeedbackBar, MOUSE_SCROLL_LINES, ModalCtrlC, ModalOutcome, ModalOverlay,
    PAGE_SCROLL_LINES, ScrollPane,
};

enum FeedbackKeyOutcome {
    Consumed,
    Submit(Option<String>),
}

impl FeedbackBar {
    fn handle_key(&mut self, key: KeyEvent) -> FeedbackKeyOutcome {
        let Some(action) = resolve_approval_feedback_key(key) else {
            return FeedbackKeyOutcome::Consumed;
        };
        match action {
            ApprovalFeedbackAction::Cancel => self.exit(),
            ApprovalFeedbackAction::Submit => {
                return FeedbackKeyOutcome::Submit(self.trimmed_text());
            }
            ApprovalFeedbackAction::MoveLeft => self.input.move_left(),
            ApprovalFeedbackAction::MoveRight => self.input.move_right(),
            ApprovalFeedbackAction::MoveWordLeft => self.input.move_word_left(),
            ApprovalFeedbackAction::MoveWordRight => self.input.move_word_right(),
            ApprovalFeedbackAction::MoveLineStart => self.input.move_start(),
            ApprovalFeedbackAction::MoveLineEnd => self.input.move_end(),
            ApprovalFeedbackAction::Backspace => self.input.backspace(),
            ApprovalFeedbackAction::Delete => self.input.delete(),
            ApprovalFeedbackAction::DeleteWordBack => self.input.delete_word_back(),
            ApprovalFeedbackAction::DeleteWordForward => self.input.delete_word_forward(),
            ApprovalFeedbackAction::DeleteToLineStart => self.input.delete_to_start(),
            ApprovalFeedbackAction::DeleteToLineEnd => self.input.delete_to_end(),
            ApprovalFeedbackAction::InsertChar(ch) => self.input.insert_char(ch),
        }
        FeedbackKeyOutcome::Consumed
    }
}

impl ModalOverlay {
    /// Handles a key event if a modal is open; returns `None` when no modal is active.
    pub(in crate::tui) fn handle_key(&mut self, key: KeyEvent) -> Option<ModalOutcome> {
        let active = self.active.as_mut()?;
        let outcome = match active {
            ActiveModal::Help(modal) => {
                if handle_help_key(key, &mut modal.pane) {
                    self.active = None;
                }
                ModalOutcome::Consumed
            }
            ActiveModal::Copy(modal) => match resolve_sessions_modal_key(key) {
                Some(SessionsModalAction::Close) => {
                    self.active = None;
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::SelectPrev) => {
                    modal.selected = modal.selected.saturating_sub(1);
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::SelectNext) => {
                    if modal.selected + 1 < modal.entries.len() {
                        modal.selected += 1;
                    }
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::Confirm) => {
                    let chosen = modal.entries.get(modal.selected).cloned();
                    self.active = None;
                    chosen.map_or(ModalOutcome::Consumed, |entry| {
                        ModalOutcome::CopyToClipboard {
                            label: entry.label,
                            content: entry.content,
                        }
                    })
                }
                None => ModalOutcome::Consumed,
            },
            ActiveModal::Sessions(modal) => match resolve_sessions_modal_key(key) {
                Some(SessionsModalAction::Close) => {
                    self.active = None;
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::SelectPrev) => {
                    modal.selected = modal.selected.saturating_sub(1);
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::SelectNext) => {
                    if modal.selected + 1 < modal.sessions.len() {
                        modal.selected += 1;
                    }
                    ModalOutcome::Consumed
                }
                Some(SessionsModalAction::Confirm) => {
                    let target_id = modal
                        .sessions
                        .get(modal.selected)
                        .map(|s| s.session_id.clone());
                    self.active = None;
                    target_id.map_or(ModalOutcome::Consumed, ModalOutcome::SwitchSession)
                }
                None => ModalOutcome::Consumed,
            },
            ActiveModal::Rewind(modal) => match handle_rewind_key(key, modal) {
                RewindAction::Consumed => ModalOutcome::Consumed,
                RewindAction::Close => {
                    self.active = None;
                    ModalOutcome::Consumed
                }
                RewindAction::Confirm(command) => {
                    self.active = None;
                    ModalOutcome::SendCommand(command)
                }
            },
            ActiveModal::Approval(modal) => match handle_approval_key(key, modal) {
                ApprovalStep::Consumed => ModalOutcome::Consumed,
                ApprovalStep::Resolve { decision, feedback } => {
                    let tool_call_id = modal.request.tool_call_id.clone();
                    self.active = None;
                    ModalOutcome::SendCommand(Command::ResolveApproval {
                        tool_call_id,
                        decision,
                        feedback,
                    })
                }
            },
            ActiveModal::PlanApproval(modal) => match handle_plan_key(key, modal) {
                PlanStep::Consumed => ModalOutcome::Consumed,
                PlanStep::Close => {
                    self.active = None;
                    ModalOutcome::Consumed
                }
                PlanStep::Approve(mode) => {
                    self.active = None;
                    ModalOutcome::ApprovePlan { mode }
                }
                PlanStep::Revise(feedback) => {
                    self.active = None;
                    feedback.map_or(ModalOutcome::Consumed, |fb| ModalOutcome::RevisePlan {
                        feedback: fb,
                    })
                }
            },
        };
        Some(outcome)
    }

    /// Captures bracketed paste whenever any modal is open.
    pub(in crate::tui) fn handle_paste(&mut self, text: &str) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        match active {
            ActiveModal::Approval(modal) => modal.feedback.paste(text),
            ActiveModal::PlanApproval(modal) => modal.feedback.paste(text),
            ActiveModal::Help(_)
            | ActiveModal::Copy(_)
            | ActiveModal::Sessions(_)
            | ActiveModal::Rewind(_) => {}
        }
        true
    }

    /// Captures mouse-wheel scrolling whenever any modal is open so background
    /// transcript scrolling never leaks behind a modal.
    pub(in crate::tui) fn handle_mouse_scroll(&mut self, up: bool) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        let pane = match active {
            ActiveModal::Help(m) => Some(&mut m.pane),
            ActiveModal::Approval(m) => Some(&mut m.pane),
            ActiveModal::PlanApproval(m) => Some(&mut m.pane),
            ActiveModal::Copy(_) | ActiveModal::Sessions(_) | ActiveModal::Rewind(_) => None,
        };
        if let Some(pane) = pane {
            if up {
                pane.scroll_up(MOUSE_SCROLL_LINES);
            } else {
                pane.scroll_down(MOUSE_SCROLL_LINES);
            }
        }
        true
    }

    /// Handles `Ctrl+C` while a modal is open.
    pub(in crate::tui) fn handle_ctrl_c(&mut self) -> ModalCtrlC {
        let Some(active) = self.active.take() else {
            return ModalCtrlC::NotOpen;
        };
        match active {
            ActiveModal::Approval(_) => ModalCtrlC::CancelApproval,
            ActiveModal::Help(_)
            | ActiveModal::Copy(_)
            | ActiveModal::Sessions(_)
            | ActiveModal::Rewind(_)
            | ActiveModal::PlanApproval(_) => ModalCtrlC::Dismissed,
        }
    }
}

fn handle_help_key(key: KeyEvent, pane: &mut ScrollPane) -> bool {
    let Some(action) = resolve_help_modal_key(key) else {
        return false;
    };
    match action {
        HelpModalAction::Close => return true,
        HelpModalAction::ScrollUp => pane.scroll_up(1),
        HelpModalAction::ScrollDown => pane.scroll_down(1),
        HelpModalAction::PageUp => pane.scroll_up(PAGE_SCROLL_LINES),
        HelpModalAction::PageDown => pane.scroll_down(PAGE_SCROLL_LINES),
        HelpModalAction::ScrollTop => pane.scroll_top(),
        HelpModalAction::ScrollBottom => pane.scroll_bottom(),
    }
    false
}

enum RewindAction {
    Consumed,
    Close,
    Confirm(Command),
}

fn handle_rewind_key(key: KeyEvent, modal: &mut super::RewindModal) -> RewindAction {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER);
    if !plain {
        return RewindAction::Consumed;
    }
    match key.code {
        KeyCode::Esc | KeyCode::Char('q' | 'Q') => RewindAction::Close,
        KeyCode::Up | KeyCode::Char('k') => {
            modal.selected = modal.selected.saturating_sub(1);
            RewindAction::Consumed
        }
        KeyCode::Down | KeyCode::Char('j') => {
            if modal.selected + 1 < modal.checkpoints.len() {
                modal.selected += 1;
            }
            RewindAction::Consumed
        }
        KeyCode::Char('b' | 'B') | KeyCode::Enter => rewind_confirm(modal, RewindScope::Both),
        KeyCode::Char('f' | 'F') => rewind_confirm(modal, RewindScope::FilesOnly),
        KeyCode::Char('c' | 'C') => rewind_confirm(modal, RewindScope::ConversationOnly),
        _ => RewindAction::Consumed,
    }
}

fn rewind_confirm(modal: &super::RewindModal, scope: RewindScope) -> RewindAction {
    let Some(cp) = modal.checkpoints.get(modal.selected) else {
        return RewindAction::Consumed;
    };
    RewindAction::Confirm(Command::Rewind {
        target_turn_id: cp.turn_id.clone(),
        scope,
    })
}

enum ApprovalStep {
    Consumed,
    Resolve {
        decision: ApprovalDecision,
        feedback: Option<String>,
    },
}

fn handle_approval_key(key: KeyEvent, modal: &mut super::ApprovalModal) -> ApprovalStep {
    if modal.feedback.is_active() {
        return match modal.feedback.handle_key(key) {
            FeedbackKeyOutcome::Consumed => ApprovalStep::Consumed,
            FeedbackKeyOutcome::Submit(feedback) => ApprovalStep::Resolve {
                decision: ApprovalDecision::Deny,
                feedback,
            },
        };
    }

    let Some(action) = resolve_approval_key(key) else {
        return ApprovalStep::Consumed;
    };
    match action {
        ApprovalAction::AllowOnce => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowOnce,
            feedback: None,
        },
        ApprovalAction::AllowSession => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowSession,
            feedback: None,
        },
        ApprovalAction::AllowProject => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowProject,
            feedback: None,
        },
        ApprovalAction::Deny => ApprovalStep::Resolve {
            decision: ApprovalDecision::Deny,
            feedback: None,
        },
        ApprovalAction::EnterFeedback => {
            modal.feedback.enter();
            ApprovalStep::Consumed
        }
        ApprovalAction::ScrollUp => {
            modal.pane.scroll_up(1);
            ApprovalStep::Consumed
        }
        ApprovalAction::ScrollDown => {
            modal.pane.scroll_down(1);
            ApprovalStep::Consumed
        }
        ApprovalAction::PageUp => {
            modal.pane.scroll_up(PAGE_SCROLL_LINES);
            ApprovalStep::Consumed
        }
        ApprovalAction::PageDown => {
            modal.pane.scroll_down(PAGE_SCROLL_LINES);
            ApprovalStep::Consumed
        }
        ApprovalAction::ScrollTop => {
            modal.pane.scroll_top();
            ApprovalStep::Consumed
        }
        ApprovalAction::ScrollBottom => {
            modal.pane.scroll_bottom();
            ApprovalStep::Consumed
        }
    }
}

enum PlanStep {
    Consumed,
    Close,
    Approve(PermissionMode),
    Revise(Option<String>),
}

fn handle_plan_key(key: KeyEvent, modal: &mut super::PlanApprovalModal) -> PlanStep {
    if modal.feedback.is_active() {
        return match modal.feedback.handle_key(key) {
            FeedbackKeyOutcome::Consumed => PlanStep::Consumed,
            FeedbackKeyOutcome::Submit(feedback) => PlanStep::Revise(feedback),
        };
    }

    let Some(action) = resolve_plan_approval_key(key) else {
        return PlanStep::Consumed;
    };
    match action {
        PlanApprovalAction::ApproveDefault => PlanStep::Approve(PermissionMode::Default),
        PlanApprovalAction::ApproveAcceptEdits => PlanStep::Approve(PermissionMode::AcceptEdits),
        PlanApprovalAction::EnterRevise => {
            modal.feedback.enter();
            PlanStep::Consumed
        }
        PlanApprovalAction::Close => PlanStep::Close,
        PlanApprovalAction::ScrollUp => {
            modal.pane.scroll_up(1);
            PlanStep::Consumed
        }
        PlanApprovalAction::ScrollDown => {
            modal.pane.scroll_down(1);
            PlanStep::Consumed
        }
        PlanApprovalAction::PageUp => {
            modal.pane.scroll_up(PAGE_SCROLL_LINES);
            PlanStep::Consumed
        }
        PlanApprovalAction::PageDown => {
            modal.pane.scroll_down(PAGE_SCROLL_LINES);
            PlanStep::Consumed
        }
        PlanApprovalAction::ScrollTop => {
            modal.pane.scroll_top();
            PlanStep::Consumed
        }
        PlanApprovalAction::ScrollBottom => {
            modal.pane.scroll_bottom();
            PlanStep::Consumed
        }
    }
}
