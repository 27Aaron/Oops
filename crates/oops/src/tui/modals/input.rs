use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use oops_proto::{ApprovalDecision, Command, PermissionMode, RewindScope};

use crate::tui::composer::LineInputOutcome;

use super::{
    ActiveModal, FeedbackBar, MOUSE_SCROLL_LINES, ModalCtrlC, ModalOutcome, ModalOverlay,
    PAGE_SCROLL_LINES, ScrollPane,
};

fn is_plain(modifiers: KeyModifiers) -> bool {
    !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}

enum FeedbackKeyOutcome {
    Consumed,
    Submit(Option<String>),
}

impl FeedbackBar {
    fn handle_key(&mut self, key: KeyEvent) -> FeedbackKeyOutcome {
        match self.input.handle_key(key) {
            LineInputOutcome::Consumed => FeedbackKeyOutcome::Consumed,
            LineInputOutcome::Cancel => {
                self.exit();
                FeedbackKeyOutcome::Consumed
            }
            LineInputOutcome::Submit => FeedbackKeyOutcome::Submit(self.trimmed_text()),
        }
    }
}

enum ListNavOutcome {
    Consumed,
    Close,
    Confirm,
}

fn handle_list_nav_key(key: KeyEvent, selected: &mut usize, len: usize) -> ListNavOutcome {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        match key.code {
            KeyCode::Char('p' | 'P') => *selected = selected.saturating_sub(1),
            KeyCode::Char('n' | 'N') if *selected + 1 < len => *selected += 1,
            _ => {}
        }
        return ListNavOutcome::Consumed;
    }

    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Esc => ListNavOutcome::Close,
        KeyCode::Char('q') if plain => ListNavOutcome::Close,
        KeyCode::Up => {
            *selected = selected.saturating_sub(1);
            ListNavOutcome::Consumed
        }
        KeyCode::Char('k') if plain => {
            *selected = selected.saturating_sub(1);
            ListNavOutcome::Consumed
        }
        KeyCode::Down => {
            if *selected + 1 < len {
                *selected += 1;
            }
            ListNavOutcome::Consumed
        }
        KeyCode::Char('j') if plain => {
            if *selected + 1 < len {
                *selected += 1;
            }
            ListNavOutcome::Consumed
        }
        KeyCode::Enter => ListNavOutcome::Confirm,
        _ => ListNavOutcome::Consumed,
    }
}

fn handle_scroll_pane_key(key: KeyEvent, pane: &mut ScrollPane, allow_jk: bool) -> bool {
    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Up => pane.scroll_up(1),
        KeyCode::Char('k') if allow_jk && plain => pane.scroll_up(1),
        KeyCode::Down => pane.scroll_down(1),
        KeyCode::Char('j') if allow_jk && plain => pane.scroll_down(1),
        KeyCode::PageUp => pane.scroll_up(PAGE_SCROLL_LINES),
        KeyCode::PageDown => pane.scroll_down(PAGE_SCROLL_LINES),
        KeyCode::Home => pane.scroll_top(),
        KeyCode::End => pane.scroll_bottom(),
        _ => return false,
    }
    true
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
            ActiveModal::Copy(modal) => {
                match handle_list_nav_key(key, &mut modal.selected, modal.entries.len()) {
                    ListNavOutcome::Consumed => ModalOutcome::Consumed,
                    ListNavOutcome::Close => {
                        self.active = None;
                        ModalOutcome::Consumed
                    }
                    ListNavOutcome::Confirm => {
                        let chosen = modal.entries.get(modal.selected).cloned();
                        self.active = None;
                        chosen.map_or(ModalOutcome::Consumed, |entry| {
                            ModalOutcome::CopyToClipboard {
                                label: entry.label,
                                content: entry.content,
                            }
                        })
                    }
                }
            }
            ActiveModal::Sessions(modal) => {
                match handle_list_nav_key(key, &mut modal.selected, modal.sessions.len()) {
                    ListNavOutcome::Consumed => ModalOutcome::Consumed,
                    ListNavOutcome::Close => {
                        self.active = None;
                        ModalOutcome::Consumed
                    }
                    ListNavOutcome::Confirm => {
                        let target_id = modal
                            .sessions
                            .get(modal.selected)
                            .map(|s| s.session_id.clone());
                        self.active = None;
                        target_id.map_or(ModalOutcome::Consumed, ModalOutcome::SwitchSession)
                    }
                }
            }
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
    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Esc => true,
        KeyCode::Char('?' | 'q') if plain => true,
        _ => {
            handle_scroll_pane_key(key, pane, true);
            false
        }
    }
}

enum RewindAction {
    Consumed,
    Close,
    Confirm(Command),
}

fn handle_rewind_key(key: KeyEvent, modal: &mut super::RewindModal) -> RewindAction {
    if !is_plain(key.modifiers) {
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

    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Char('a' | 'A' | 'y' | 'Y') if plain => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowOnce,
            feedback: None,
        },
        KeyCode::Char('s' | 'S') if plain => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowSession,
            feedback: None,
        },
        KeyCode::Char('p' | 'P') if plain => ApprovalStep::Resolve {
            decision: ApprovalDecision::AllowProject,
            feedback: None,
        },
        KeyCode::Char('d' | 'D' | 'n' | 'N') | KeyCode::Esc if plain => ApprovalStep::Resolve {
            decision: ApprovalDecision::Deny,
            feedback: None,
        },
        KeyCode::Char('r' | 'R') if plain => {
            modal.feedback.enter();
            ApprovalStep::Consumed
        }
        _ => {
            handle_scroll_pane_key(key, &mut modal.pane, false);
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

    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Char('a' | 'A' | 'y' | 'Y') if plain => PlanStep::Approve(PermissionMode::Default),
        KeyCode::Char('e' | 'E') if plain => PlanStep::Approve(PermissionMode::AcceptEdits),
        KeyCode::Char('r' | 'R') if plain => {
            modal.feedback.enter();
            PlanStep::Consumed
        }
        KeyCode::Char('q' | 'Q' | 'c' | 'C') | KeyCode::Esc if plain => PlanStep::Close,
        _ => {
            handle_scroll_pane_key(key, &mut modal.pane, false);
            PlanStep::Consumed
        }
    }
}
