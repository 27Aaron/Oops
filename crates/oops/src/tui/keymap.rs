use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum GlobalAction {
    CtrlC,
    Redraw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SessionsModalAction {
    Close,
    SelectPrev,
    SelectNext,
    Confirm,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PlanApprovalAction {
    ApproveDefault,
    ApproveAcceptEdits,
    EnterRevise,
    Close,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    ScrollTop,
    ScrollBottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApprovalAction {
    AllowOnce,
    AllowSession,
    AllowProject,
    Deny,
    EnterFeedback,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    ScrollTop,
    ScrollBottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ApprovalFeedbackAction {
    Cancel,
    Submit,
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
    Backspace,
    Delete,
    DeleteWordBack,
    DeleteWordForward,
    DeleteToLineStart,
    DeleteToLineEnd,
    InsertChar(char),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HelpModalAction {
    Close,
    ScrollUp,
    ScrollDown,
    PageUp,
    PageDown,
    ScrollTop,
    ScrollBottom,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompletionPopupAction {
    Dismiss,
    SelectPrev,
    SelectNext,
    AcceptTab,
    AcceptEnter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ComposerAction {
    ToggleCollapsible,
    ToggleDraftStash,
    OpenExternalEditor,
    CyclePermissionMode,
    PopQueuedPrompt,
    Submit,
    InsertNewline,
    MoveLeft,
    MoveRight,
    MoveWordLeft,
    MoveWordRight,
    MoveLineStart,
    MoveLineEnd,
    MoveDocStart,
    MoveDocEnd,
    MoveUpOrHistory,
    MoveDownOrHistory,
    Backspace,
    Delete,
    DeleteOrQuit,
    DeleteWordBack,
    DeleteWordForward,
    DeleteToLineStart,
    DeleteToLineEnd,
    ScrollTranscriptUp,
    ScrollTranscriptDown,
    PageTranscriptUp,
    PageTranscriptDown,
    ScrollTranscriptTop,
    ScrollTranscriptBottom,
    InsertChar(char),
}

#[must_use]
pub(super) fn resolve_global_key(key: KeyEvent) -> Option<GlobalAction> {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return match key.code {
            KeyCode::Char('c' | 'C') => Some(GlobalAction::CtrlC),
            KeyCode::Char('l' | 'L') => Some(GlobalAction::Redraw),
            _ => None,
        };
    }
    None
}

#[must_use]
pub(super) fn resolve_sessions_modal_key(key: KeyEvent) -> Option<SessionsModalAction> {
    if key.modifiers.contains(KeyModifiers::CONTROL)
        && !key
            .modifiers
            .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
    {
        return match key.code {
            KeyCode::Char('p' | 'P') => Some(SessionsModalAction::SelectPrev),
            KeyCode::Char('n' | 'N') => Some(SessionsModalAction::SelectNext),
            _ => None,
        };
    }

    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Esc => Some(SessionsModalAction::Close),
        KeyCode::Char('q') if plain => Some(SessionsModalAction::Close),
        KeyCode::Up => Some(SessionsModalAction::SelectPrev),
        KeyCode::Char('k') if plain => Some(SessionsModalAction::SelectPrev),
        KeyCode::Down => Some(SessionsModalAction::SelectNext),
        KeyCode::Char('j') if plain => Some(SessionsModalAction::SelectNext),
        KeyCode::Enter => Some(SessionsModalAction::Confirm),
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_approval_feedback_key(key: KeyEvent) -> Option<ApprovalFeedbackAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if ctrl && !alt && !super_key {
        return match key.code {
            KeyCode::Char('a' | 'A') => Some(ApprovalFeedbackAction::MoveLineStart),
            KeyCode::Char('e' | 'E') => Some(ApprovalFeedbackAction::MoveLineEnd),
            KeyCode::Char('w' | 'W') | KeyCode::Backspace => {
                Some(ApprovalFeedbackAction::DeleteWordBack)
            }
            KeyCode::Char('u' | 'U') => Some(ApprovalFeedbackAction::DeleteToLineStart),
            KeyCode::Char('k' | 'K') => Some(ApprovalFeedbackAction::DeleteToLineEnd),
            KeyCode::Char('d' | 'D') => Some(ApprovalFeedbackAction::Delete),
            KeyCode::Left => Some(ApprovalFeedbackAction::MoveWordLeft),
            KeyCode::Right => Some(ApprovalFeedbackAction::MoveWordRight),
            KeyCode::Delete => Some(ApprovalFeedbackAction::DeleteWordForward),
            _ => None,
        };
    }

    if alt && !ctrl && !super_key {
        return match key.code {
            KeyCode::Left | KeyCode::Char('b' | 'B') => Some(ApprovalFeedbackAction::MoveWordLeft),
            KeyCode::Right | KeyCode::Char('f' | 'F') => {
                Some(ApprovalFeedbackAction::MoveWordRight)
            }
            KeyCode::Backspace => Some(ApprovalFeedbackAction::DeleteWordBack),
            KeyCode::Char('d' | 'D') | KeyCode::Delete => {
                Some(ApprovalFeedbackAction::DeleteWordForward)
            }
            _ => None,
        };
    }

    match key.code {
        KeyCode::Esc => Some(ApprovalFeedbackAction::Cancel),
        KeyCode::Enter => Some(ApprovalFeedbackAction::Submit),
        KeyCode::Left => Some(ApprovalFeedbackAction::MoveLeft),
        KeyCode::Right => Some(ApprovalFeedbackAction::MoveRight),
        KeyCode::Home => Some(ApprovalFeedbackAction::MoveLineStart),
        KeyCode::End => Some(ApprovalFeedbackAction::MoveLineEnd),
        KeyCode::Backspace => Some(ApprovalFeedbackAction::Backspace),
        KeyCode::Delete => Some(ApprovalFeedbackAction::Delete),
        KeyCode::Char(ch) if !ctrl && !alt && !super_key && !ch.is_control() => {
            Some(ApprovalFeedbackAction::InsertChar(ch))
        }
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_plan_approval_key(key: KeyEvent) -> Option<PlanApprovalAction> {
    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Char('a' | 'A' | 'y' | 'Y') if plain => Some(PlanApprovalAction::ApproveDefault),
        KeyCode::Char('e' | 'E') if plain => Some(PlanApprovalAction::ApproveAcceptEdits),
        KeyCode::Char('r' | 'R') if plain => Some(PlanApprovalAction::EnterRevise),
        KeyCode::Char('q' | 'Q' | 'c' | 'C') | KeyCode::Esc if plain => {
            Some(PlanApprovalAction::Close)
        }
        KeyCode::Up => Some(PlanApprovalAction::ScrollUp),
        KeyCode::Down => Some(PlanApprovalAction::ScrollDown),
        KeyCode::PageUp => Some(PlanApprovalAction::PageUp),
        KeyCode::PageDown => Some(PlanApprovalAction::PageDown),
        KeyCode::Home => Some(PlanApprovalAction::ScrollTop),
        KeyCode::End => Some(PlanApprovalAction::ScrollBottom),
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_approval_key(key: KeyEvent) -> Option<ApprovalAction> {
    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Char('a' | 'A' | 'y' | 'Y') if plain => Some(ApprovalAction::AllowOnce),
        KeyCode::Char('s' | 'S') if plain => Some(ApprovalAction::AllowSession),
        KeyCode::Char('p' | 'P') if plain => Some(ApprovalAction::AllowProject),
        KeyCode::Char('d' | 'D' | 'n' | 'N') | KeyCode::Esc if plain => Some(ApprovalAction::Deny),
        KeyCode::Char('r' | 'R') if plain => Some(ApprovalAction::EnterFeedback),
        KeyCode::Up => Some(ApprovalAction::ScrollUp),
        KeyCode::Down => Some(ApprovalAction::ScrollDown),
        KeyCode::PageUp => Some(ApprovalAction::PageUp),
        KeyCode::PageDown => Some(ApprovalAction::PageDown),
        KeyCode::Home => Some(ApprovalAction::ScrollTop),
        KeyCode::End => Some(ApprovalAction::ScrollBottom),
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_help_modal_key(key: KeyEvent) -> Option<HelpModalAction> {
    let plain = is_plain(key.modifiers);
    match key.code {
        KeyCode::Esc => Some(HelpModalAction::Close),
        KeyCode::Char('?' | 'q') if plain => Some(HelpModalAction::Close),
        KeyCode::Up => Some(HelpModalAction::ScrollUp),
        KeyCode::Char('k') if plain => Some(HelpModalAction::ScrollUp),
        KeyCode::Down => Some(HelpModalAction::ScrollDown),
        KeyCode::Char('j') if plain => Some(HelpModalAction::ScrollDown),
        KeyCode::PageUp => Some(HelpModalAction::PageUp),
        KeyCode::PageDown => Some(HelpModalAction::PageDown),
        KeyCode::Home => Some(HelpModalAction::ScrollTop),
        KeyCode::End => Some(HelpModalAction::ScrollBottom),
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_completion_popup_key(key: KeyEvent) -> Option<CompletionPopupAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if ctrl && !alt && !super_key {
        return match key.code {
            KeyCode::Char('p' | 'P') => Some(CompletionPopupAction::SelectPrev),
            KeyCode::Char('n' | 'N') => Some(CompletionPopupAction::SelectNext),
            _ => None,
        };
    }

    match key.code {
        KeyCode::Esc => Some(CompletionPopupAction::Dismiss),
        KeyCode::BackTab => Some(CompletionPopupAction::SelectPrev),
        KeyCode::Up if !alt => Some(CompletionPopupAction::SelectPrev),
        KeyCode::Down if !alt => Some(CompletionPopupAction::SelectNext),
        KeyCode::Tab if shift => Some(CompletionPopupAction::SelectPrev),
        KeyCode::Tab if !alt && !ctrl => Some(CompletionPopupAction::AcceptTab),
        KeyCode::Enter if !shift && !alt && !ctrl => Some(CompletionPopupAction::AcceptEnter),
        _ => None,
    }
}

#[must_use]
pub(super) fn resolve_composer_key(key: KeyEvent) -> Option<ComposerAction> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    let super_key = key.modifiers.contains(KeyModifiers::SUPER);

    if ctrl && !alt && !super_key {
        return match key.code {
            KeyCode::Char('t' | 'T') => Some(ComposerAction::ToggleCollapsible),
            KeyCode::Char('s' | 'S') => Some(ComposerAction::ToggleDraftStash),
            KeyCode::Char('g' | 'G') => Some(ComposerAction::OpenExternalEditor),
            KeyCode::Char('j' | 'J') => Some(ComposerAction::InsertNewline),
            KeyCode::Char('a' | 'A') => Some(ComposerAction::MoveLineStart),
            KeyCode::Char('e' | 'E') => Some(ComposerAction::MoveLineEnd),
            KeyCode::Char('w' | 'W') | KeyCode::Backspace => Some(ComposerAction::DeleteWordBack),
            KeyCode::Char('u' | 'U') => Some(ComposerAction::DeleteToLineStart),
            KeyCode::Char('k' | 'K') => Some(ComposerAction::DeleteToLineEnd),
            KeyCode::Char('d' | 'D') => Some(ComposerAction::DeleteOrQuit),
            KeyCode::Left => Some(ComposerAction::MoveWordLeft),
            KeyCode::Right => Some(ComposerAction::MoveWordRight),
            KeyCode::Home => Some(ComposerAction::MoveDocStart),
            KeyCode::End => Some(ComposerAction::MoveDocEnd),
            KeyCode::Delete => Some(ComposerAction::DeleteWordForward),
            _ => None,
        };
    }

    if alt && !ctrl && !super_key {
        return match key.code {
            KeyCode::Enter => Some(ComposerAction::InsertNewline),
            KeyCode::Up => Some(ComposerAction::ScrollTranscriptUp),
            KeyCode::Down => Some(ComposerAction::ScrollTranscriptDown),
            KeyCode::Home => Some(ComposerAction::ScrollTranscriptTop),
            KeyCode::End => Some(ComposerAction::ScrollTranscriptBottom),
            KeyCode::Left | KeyCode::Char('b' | 'B') => Some(ComposerAction::MoveWordLeft),
            KeyCode::Right | KeyCode::Char('f' | 'F') => Some(ComposerAction::MoveWordRight),
            KeyCode::Backspace => Some(ComposerAction::DeleteWordBack),
            KeyCode::Char('d' | 'D') | KeyCode::Delete => Some(ComposerAction::DeleteWordForward),
            _ => None,
        };
    }

    match key.code {
        KeyCode::BackTab if !ctrl && !alt && !super_key => {
            Some(ComposerAction::CyclePermissionMode)
        }
        KeyCode::Tab if shift && !ctrl && !alt && !super_key => {
            Some(ComposerAction::CyclePermissionMode)
        }
        KeyCode::Esc if is_plain(key.modifiers) => Some(ComposerAction::PopQueuedPrompt),
        KeyCode::Enter if shift => Some(ComposerAction::InsertNewline),
        KeyCode::Enter if !ctrl && !alt && !super_key => Some(ComposerAction::Submit),
        KeyCode::Backspace => Some(ComposerAction::Backspace),
        KeyCode::Delete => Some(ComposerAction::Delete),
        KeyCode::Left => Some(ComposerAction::MoveLeft),
        KeyCode::Right => Some(ComposerAction::MoveRight),
        KeyCode::Home => Some(ComposerAction::MoveLineStart),
        KeyCode::End => Some(ComposerAction::MoveLineEnd),
        KeyCode::PageUp => Some(ComposerAction::PageTranscriptUp),
        KeyCode::PageDown => Some(ComposerAction::PageTranscriptDown),
        KeyCode::Up => Some(ComposerAction::MoveUpOrHistory),
        KeyCode::Down => Some(ComposerAction::MoveDownOrHistory),
        KeyCode::Char(ch) if !ctrl && !alt && !super_key && !ch.is_control() => {
            Some(ComposerAction::InsertChar(ch))
        }
        _ => None,
    }
}

fn is_plain(modifiers: KeyModifiers) -> bool {
    !modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
}
