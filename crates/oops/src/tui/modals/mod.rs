mod input;
mod render;

use oops_agent::SessionSummary;
use oops_proto::{ApprovalRequest, CheckpointSummary, Command, PermissionMode, SessionId};
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::tui::composer::LineInput;
use crate::tui::markdown::ExtractedCodeBlock;

pub(super) use render::render_completion_popup;

const MAX_APPROVAL_FEEDBACK_BYTES: usize = 1024;
const MOUSE_SCROLL_LINES: usize = 3;
const PAGE_SCROLL_LINES: usize = 8;

/// Result of routing a key event through [`ModalOverlay`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum ModalOutcome {
    Consumed,
    SendCommand(Command),
    SwitchSession(SessionId),
    CopyToClipboard { label: String, content: String },
    ApprovePlan { mode: PermissionMode },
    RevisePlan { feedback: String },
}

/// Result of routing `Ctrl+C` through [`ModalOverlay`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalCtrlC {
    NotOpen,
    Dismissed,
    CancelApproval,
}

#[cfg(test)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ModalKind {
    Approval,
    PlanApproval,
    Rewind,
    Sessions,
    Help,
    Copy,
}

/// Owns the single active blocking overlay in the TUI.
///
/// Enforces that at most one modal is visible at any time, that incoming
/// approval/plan overlays immediately preempt informational modals, and that
/// input/scroll/cursor/footer state never drift across separate modal fields.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct ModalOverlay {
    active: Option<ActiveModal>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ActiveModal {
    Approval(ApprovalModal),
    PlanApproval(PlanApprovalModal),
    Rewind(RewindModal),
    Sessions(SessionsModal),
    Help(HelpModal),
    Copy(CopyModal),
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ScrollPane {
    scroll: usize,
    max_scroll: usize,
}

impl ScrollPane {
    fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    fn scroll_down(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_add(lines).min(self.max_scroll);
    }

    fn scroll_top(&mut self) {
        self.scroll = 0;
    }

    fn scroll_bottom(&mut self) {
        self.scroll = self.max_scroll;
    }

    fn sync_bounds(&mut self, total_rows: usize, visible_rows: usize) {
        self.max_scroll = total_rows.saturating_sub(visible_rows);
        if self.scroll > self.max_scroll {
            self.scroll = self.max_scroll;
        }
    }

    fn title_with_range(
        &self,
        scrolled_prefix: &str,
        scrolled_suffix: &str,
        static_title: &str,
        total_rows: usize,
        visible_rows: usize,
    ) -> String {
        if self.max_scroll > 0 && visible_rows > 0 {
            let start = self.scroll.saturating_add(1).min(total_rows);
            let end = self.scroll.saturating_add(visible_rows).min(total_rows);
            format!(" {scrolled_prefix} ({start}-{end}/{total_rows}{scrolled_suffix}) ")
        } else {
            static_title.to_string()
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FeedbackBar {
    active: bool,
    input: LineInput,
}

impl FeedbackBar {
    fn new(max_bytes: usize) -> Self {
        Self {
            active: false,
            input: LineInput::new(max_bytes),
        }
    }

    fn enter(&mut self) {
        self.active = true;
    }

    fn exit(&mut self) {
        self.active = false;
    }

    fn is_active(&self) -> bool {
        self.active
    }

    fn paste(&mut self, text: &str) {
        if self.active {
            self.input.insert_sanitized_paste(text);
        }
    }

    fn trimmed_text(&self) -> Option<String> {
        let trimmed = self.input.text().trim();
        (!trimmed.is_empty()).then(|| trimmed.to_string())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RewindModal {
    checkpoints: Vec<CheckpointSummary>,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SessionsModal {
    sessions: Vec<SessionSummary>,
    selected: usize,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct HelpModal {
    pane: ScrollPane,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CopyModal {
    entries: Vec<ExtractedCodeBlock>,
    selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ApprovalModal {
    request: ApprovalRequest,
    pane: ScrollPane,
    feedback: FeedbackBar,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PlanApprovalModal {
    plan_text: String,
    pane: ScrollPane,
    feedback: FeedbackBar,
}

impl ModalOverlay {
    /// Opens a blocking tool approval overlay, preempting any open modal.
    pub(super) fn open_approval(&mut self, request: ApprovalRequest) {
        self.active = Some(ActiveModal::Approval(ApprovalModal {
            request,
            pane: ScrollPane::default(),
            feedback: FeedbackBar::new(MAX_APPROVAL_FEEDBACK_BYTES),
        }));
    }

    /// Opens a blocking plan review overlay, preempting any open modal.
    pub(super) fn open_plan(&mut self, plan_text: String) {
        self.active = Some(ActiveModal::PlanApproval(PlanApprovalModal {
            plan_text,
            pane: ScrollPane::default(),
            feedback: FeedbackBar::new(MAX_APPROVAL_FEEDBACK_BYTES),
        }));
    }

    /// Opens the rewind checkpoint picker unless a blocking approval overlay is active.
    pub(super) fn open_rewind(&mut self, checkpoints: Vec<CheckpointSummary>) {
        if self.is_blocking_overlay() || checkpoints.is_empty() {
            return;
        }
        let selected = checkpoints.len().saturating_sub(1);
        self.active = Some(ActiveModal::Rewind(RewindModal {
            checkpoints,
            selected,
        }));
    }

    /// Opens the workspace sessions picker unless a blocking approval overlay is active.
    pub(super) fn open_sessions(&mut self, sessions: Vec<SessionSummary>) {
        if self.is_blocking_overlay() || sessions.is_empty() {
            return;
        }
        self.active = Some(ActiveModal::Sessions(SessionsModal {
            sessions,
            selected: 0,
        }));
    }

    /// Opens the scrollable help overlay unless a blocking approval overlay is active.
    pub(super) fn open_help(&mut self) {
        if self.is_blocking_overlay() {
            return;
        }
        self.active = Some(ActiveModal::Help(HelpModal::default()));
    }

    /// Opens the code-block copy picker unless a blocking approval overlay is active.
    pub(super) fn open_copy(&mut self, entries: Vec<ExtractedCodeBlock>) {
        if self.is_blocking_overlay() || entries.is_empty() {
            return;
        }
        self.active = Some(ActiveModal::Copy(CopyModal {
            entries,
            selected: 0,
        }));
    }

    /// Dismisses any active modal (used when resetting session state).
    pub(super) fn clear(&mut self) {
        self.active = None;
    }

    /// Dismisses turn-scoped approval overlays when a turn completes or fails.
    pub(super) fn clear_turn_overlays(&mut self) {
        if matches!(self.active, Some(ActiveModal::Approval(_))) {
            self.active = None;
        }
    }

    #[must_use]
    pub(super) fn is_open(&self) -> bool {
        self.active.is_some()
    }

    #[must_use]
    pub(super) fn is_approval(&self) -> bool {
        matches!(self.active, Some(ActiveModal::Approval(_)))
    }

    #[must_use]
    fn is_blocking_overlay(&self) -> bool {
        matches!(
            self.active,
            Some(ActiveModal::Approval(_) | ActiveModal::PlanApproval(_))
        )
    }

    #[must_use]
    pub(super) fn footer_hint(&self) -> Option<&'static str> {
        let hint = match self.active.as_ref()? {
            ActiveModal::Help(_) => " [↑/↓/j/k/PgUp/PgDn] Scroll help · [?/Esc/q] Close ",
            ActiveModal::Copy(_) => {
                " [↑/↓/j/k] Select block · [Enter] Copy via OSC 52 · [Esc/q] Close "
            }
            ActiveModal::Approval(_) => {
                " [a] Allow once · [s] Session · [p] Project · [d/Esc] Deny · [r] Reason · [↑/↓] Scroll "
            }
            ActiveModal::PlanApproval(_) => {
                " [a] Approve (default) · [e] Approve (accept-edits) · [r] Revise · [↑/↓] Scroll · [Esc] Stay in plan "
            }
            ActiveModal::Rewind(_) => {
                " [↑/↓/j/k] Select checkpoint · [b] Both · [f] Files · [c] Chat · [Esc/q] Cancel "
            }
            ActiveModal::Sessions(_) => {
                " [↑/↓/j/k] Select session · [Enter] Switch · [Esc/q/Ctrl+C] Close "
            }
        };
        Some(hint)
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame,
        area: Rect,
        workspace_label: &str,
        active_session_id: Option<&SessionId>,
    ) {
        let Some(active) = self.active.as_mut() else {
            return;
        };
        render::render_active_modal(frame, area, active, workspace_label, active_session_id);
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn active_kind(&self) -> Option<ModalKind> {
        self.active.as_ref().map(|modal| match modal {
            ActiveModal::Approval(_) => ModalKind::Approval,
            ActiveModal::PlanApproval(_) => ModalKind::PlanApproval,
            ActiveModal::Rewind(_) => ModalKind::Rewind,
            ActiveModal::Sessions(_) => ModalKind::Sessions,
            ActiveModal::Help(_) => ModalKind::Help,
            ActiveModal::Copy(_) => ModalKind::Copy,
        })
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn scroll_state(&self) -> Option<(usize, usize)> {
        match self.active.as_ref()? {
            ActiveModal::Approval(m) => Some((m.pane.scroll, m.pane.max_scroll)),
            ActiveModal::PlanApproval(m) => Some((m.pane.scroll, m.pane.max_scroll)),
            ActiveModal::Help(m) => Some((m.pane.scroll, m.pane.max_scroll)),
            ActiveModal::Rewind(_) | ActiveModal::Sessions(_) | ActiveModal::Copy(_) => None,
        }
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn active_feedback_text(&self) -> Option<&str> {
        let feedback = match self.active.as_ref()? {
            ActiveModal::Approval(m) => &m.feedback,
            ActiveModal::PlanApproval(m) => &m.feedback,
            _ => return None,
        };
        feedback.is_active().then(|| feedback.input.text())
    }

    #[cfg(test)]
    #[must_use]
    pub(super) fn list_selection(&self) -> Option<(usize, usize)> {
        match self.active.as_ref()? {
            ActiveModal::Copy(m) => Some((m.selected, m.entries.len())),
            ActiveModal::Sessions(m) => Some((m.selected, m.sessions.len())),
            ActiveModal::Rewind(m) => Some((m.selected, m.checkpoints.len())),
            _ => None,
        }
    }
}
