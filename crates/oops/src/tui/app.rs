use std::path::Path;

use oops_agent::SessionSummary;
use oops_proto::{
    ApprovalRequest, Command, Event, HistoryItem, ProviderKind, ReasoningEffort, SessionId,
    TokenUsage, ToolCallId, TurnId,
};

use crate::tui::composer::{Composer, LineInput, MentionPopup, fuzzy_match_paths};
use crate::tui::slash::{SlashAction, help_text};

const MAX_LIVE_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_APPROVAL_FEEDBACK_BYTES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppEffect {
    SendCommand(Command),
    ClearSession,
    OpenSessionsPicker,
    SwitchSession(SessionId),
    Redraw,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ToolStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum TranscriptItem {
    User(String),
    Thinking {
        content: String,
        expanded: bool,
    },
    Assistant(String),
    Tool {
        tool_call_id: ToolCallId,
        summary: String,
        diff_preview: Option<String>,
        output: String,
        status: ToolStatus,
        expanded: bool,
    },
    Compacted {
        summary: String,
        expanded: bool,
    },
    Notice(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SessionsModal {
    pub(super) sessions: Vec<SessionSummary>,
    pub(super) selected: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApprovalModal {
    pub(super) request: ApprovalRequest,
    pub(super) scroll: usize,
    pub(super) max_scroll: usize,
    pub(super) feedback_mode: bool,
    pub(super) feedback_input: LineInput,
}

#[derive(Debug)]
pub(super) struct AppState {
    pub(super) provider_label: String,
    pub(super) model: String,
    pub(super) reasoning_effort: Option<ReasoningEffort>,
    pub(super) workspace_label: String,
    pub(super) yolo: bool,
    pub(super) session_id: Option<SessionId>,
    pub(super) active_turn_id: Option<TurnId>,
    pub(super) compacting: bool,
    pub(super) busy: bool,
    pub(super) retry_status: Option<String>,
    pub(super) latest_step_usage: Option<TokenUsage>,
    pub(super) transcript: Vec<TranscriptItem>,
    pub(super) composer: Composer,
    pub(super) approval_modal: Option<ApprovalModal>,
    pub(super) sessions_modal: Option<SessionsModal>,
    pub(super) mention_popup: Option<MentionPopup>,
    pub(super) scroll_offset: usize,
    pub(super) max_scroll: usize,
    pub(super) transcript_viewport_height: usize,
    pub(super) follow_tail: bool,
    pub(super) footer_notice: Option<String>,
    workspace_files: Vec<String>,
    pub(super) dismissed_mention_at: Option<usize>,
    pending_approvals: Vec<(ToolCallId, String, Option<String>)>,
}

impl AppState {
    #[must_use]
    pub(super) fn new(
        provider: ProviderKind,
        model: String,
        workspace_root: &Path,
        yolo: bool,
    ) -> Self {
        let workspace_label = workspace_root
            .file_name()
            .and_then(|name| name.to_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| workspace_root.display().to_string());

        Self {
            provider_label: provider_display_name(provider).to_string(),
            model,
            reasoning_effort: None,
            workspace_label,
            yolo,
            session_id: None,
            active_turn_id: None,
            compacting: false,
            busy: false,
            retry_status: None,
            latest_step_usage: None,
            transcript: Vec::new(),
            composer: Composer::default(),
            approval_modal: None,
            sessions_modal: None,
            mention_popup: None,
            scroll_offset: 0,
            max_scroll: 0,
            transcript_viewport_height: 0,
            follow_tail: true,
            footer_notice: None,
            workspace_files: Vec::new(),
            dismissed_mention_at: None,
            pending_approvals: Vec::new(),
        }
    }

    pub(super) fn set_workspace_files(&mut self, files: Vec<String>) {
        self.workspace_files = files;
        self.sync_mention_popup();
    }

    pub(super) fn reset_for_new_session(&mut self, initial_notice: Option<String>) {
        self.session_id = None;
        self.active_turn_id = None;
        self.compacting = false;
        self.busy = false;
        self.retry_status = None;
        self.latest_step_usage = None;
        self.transcript.clear();
        self.approval_modal = None;
        self.sessions_modal = None;
        self.mention_popup = None;
        self.dismissed_mention_at = None;
        self.pending_approvals.clear();
        self.scroll_offset = 0;
        self.max_scroll = 0;
        self.follow_tail = true;
        self.footer_notice = None;
        if let Some(notice) = initial_notice {
            self.transcript.push(TranscriptItem::Notice(notice));
        }
    }

    pub(super) fn open_sessions_modal(&mut self, sessions: Vec<SessionSummary>) {
        if sessions.is_empty() {
            self.push_notice("No saved sessions found for this workspace.".to_string());
            return;
        }
        self.sessions_modal = Some(SessionsModal {
            sessions,
            selected: 0,
        });
    }

    pub(super) fn push_notice(&mut self, notice: String) {
        self.transcript.push(TranscriptItem::Notice(notice));
        self.follow_tail = true;
    }

    pub(super) fn push_error(&mut self, error: String) {
        self.transcript.push(TranscriptItem::Error(error));
        self.follow_tail = true;
    }

    /// Submits an explicit user prompt directly (e.g. from a CLI startup argument).
    pub(super) fn submit_initial_prompt(&mut self, prompt: String) -> Option<Command> {
        if prompt.trim().is_empty() || self.busy {
            return None;
        }
        self.composer.seed_history(&prompt);
        self.transcript.push(TranscriptItem::User(prompt.clone()));
        self.follow_tail = true;
        self.busy = true;
        Some(Command::SubmitPrompt { prompt })
    }

    pub(super) fn apply_agent_event(&mut self, event: Event) {
        match event {
            Event::SessionStarted { session_id } => {
                self.session_id = Some(session_id);
            }
            Event::SessionHistory { items } => {
                for item in items {
                    match item {
                        HistoryItem::User { content } => {
                            self.composer.seed_history(&content);
                            self.transcript.push(TranscriptItem::User(content));
                        }
                        HistoryItem::Thinking { content } => {
                            self.transcript.push(TranscriptItem::Thinking {
                                content,
                                expanded: false,
                            });
                        }
                        HistoryItem::Assistant { content } => {
                            self.transcript.push(TranscriptItem::Assistant(content));
                        }
                        HistoryItem::Tool {
                            tool_call_id,
                            summary,
                            ok,
                            output,
                            ..
                        } => {
                            self.transcript.push(TranscriptItem::Tool {
                                tool_call_id,
                                summary,
                                diff_preview: None,
                                output,
                                status: if ok {
                                    ToolStatus::Succeeded
                                } else {
                                    ToolStatus::Failed
                                },
                                expanded: false,
                            });
                        }
                        HistoryItem::Compacted { summary } => {
                            self.transcript.push(TranscriptItem::Compacted {
                                summary,
                                expanded: false,
                            });
                        }
                    }
                }
            }
            Event::TurnStarted { turn_id } => {
                self.active_turn_id = Some(turn_id);
                self.busy = true;
                self.retry_status = None;
            }
            Event::TextDelta { delta, .. } => {
                self.retry_status = None;
                if let Some(TranscriptItem::Assistant(buf)) = self.transcript.last_mut() {
                    buf.push_str(&delta);
                } else {
                    self.transcript.push(TranscriptItem::Assistant(delta));
                }
            }
            Event::ThinkingDelta { delta, .. } => {
                self.retry_status = None;
                if let Some(TranscriptItem::Thinking { content, .. }) = self.transcript.last_mut() {
                    content.push_str(&delta);
                } else {
                    self.transcript.push(TranscriptItem::Thinking {
                        content: delta,
                        expanded: false,
                    });
                }
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                self.retry_status = Some(format!(
                    "RETRY {attempt}/{max_attempts} ({:.1}s)",
                    delay_ms as f64 / 1000.0
                ));
            }
            Event::ToolCallStarted {
                tool_call_id,
                summary,
                ..
            } => {
                self.retry_status = None;
                let diff_preview = self
                    .take_pending_approval(&tool_call_id)
                    .and_then(|(_, diff)| diff);
                let expanded = diff_preview.is_some();
                self.transcript.push(TranscriptItem::Tool {
                    tool_call_id,
                    summary,
                    diff_preview,
                    output: String::new(),
                    status: ToolStatus::Running,
                    expanded,
                });
            }
            Event::ToolOutputDelta {
                tool_call_id,
                delta,
                ..
            } => {
                if let Some(TranscriptItem::Tool { output, .. }) =
                    self.transcript.iter_mut().rev().find(|item| {
                        matches!(
                            item,
                            TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                        )
                    })
                {
                    output.push_str(&delta);
                    if output.len() > MAX_LIVE_TOOL_OUTPUT_BYTES {
                        let excess = output.len() - MAX_LIVE_TOOL_OUTPUT_BYTES;
                        let mut cut = excess;
                        while cut < output.len() && !output.is_char_boundary(cut) {
                            cut += 1;
                        }
                        output.drain(..cut);
                    }
                }
            }
            Event::ToolCallCompleted {
                tool_call_id,
                tool,
                ok,
                output,
                ..
            } => {
                let status = if ok {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Failed
                };
                if let Some(TranscriptItem::Tool {
                    diff_preview,
                    output: item_out,
                    status: item_status,
                    expanded,
                    ..
                }) = self.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                    )
                }) {
                    *item_out = output;
                    *item_status = status;
                    *expanded = !ok || diff_preview.is_some();
                } else {
                    // Tool was denied before `ToolCallStarted` was emitted.
                    let (summary, diff_preview) = match self.take_pending_approval(&tool_call_id) {
                        Some((saved_summary, diff)) => (saved_summary, diff),
                        None => (format!("{tool:?}").to_ascii_lowercase(), None),
                    };
                    self.transcript.push(TranscriptItem::Tool {
                        tool_call_id,
                        summary,
                        diff_preview,
                        output,
                        status,
                        expanded: !ok,
                    });
                }
            }
            Event::ApprovalRequested { request, .. } => {
                self.pending_approvals.push((
                    request.tool_call_id.clone(),
                    request.summary.clone(),
                    request.diff_preview.clone(),
                ));
                self.approval_modal = Some(ApprovalModal {
                    request,
                    scroll: 0,
                    max_scroll: 0,
                    feedback_mode: false,
                    feedback_input: LineInput::new(MAX_APPROVAL_FEEDBACK_BYTES),
                });
            }
            Event::UsageUpdated { step_usage, .. } => {
                self.latest_step_usage = Some(step_usage);
            }
            Event::TurnCompleted {
                turn_id,
                auto_compacting,
            } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    self.active_turn_id = None;
                    self.compacting = auto_compacting;
                    self.busy = auto_compacting;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                }
            }
            Event::TurnFailed { turn_id, reason } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    self.active_turn_id = None;
                    self.compacting = false;
                    self.busy = false;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                }
                self.transcript.push(TranscriptItem::Error(reason));
            }
            Event::CommandRejected { reason } => {
                if self.active_turn_id.is_none() && !self.compacting {
                    self.busy = false;
                }
                self.transcript.push(TranscriptItem::Error(reason));
            }
            Event::ConfigUpdated {
                provider,
                model,
                reasoning_effort,
            } => {
                self.provider_label = provider_display_name(provider).to_string();
                self.model = model.clone();
                self.reasoning_effort = reasoning_effort;
                let effort_suffix = match reasoning_effort {
                    Some(level) => format!(" (effort: {})", level.as_str()),
                    None => " (effort: off)".to_string(),
                };
                self.transcript.push(TranscriptItem::Notice(format!(
                    "Active model: {}:{}{}",
                    self.provider_label, model, effort_suffix
                )));
                self.follow_tail = true;
            }
            Event::ContextCompactionStarted { .. } => {
                self.compacting = true;
                self.busy = true;
                self.retry_status = None;
            }
            Event::ContextCompacted { summary } => {
                self.compacting = false;
                if self.active_turn_id.is_none() {
                    self.busy = false;
                }
                self.latest_step_usage = None;
                self.transcript.push(TranscriptItem::Compacted {
                    summary,
                    expanded: false,
                });
                self.follow_tail = true;
            }
            Event::ContextCompactionFailed { reason, .. } => {
                self.compacting = false;
                if self.active_turn_id.is_none() {
                    self.busy = false;
                }
                self.transcript.push(TranscriptItem::Error(reason));
                self.follow_tail = true;
            }
        }
    }

    pub(super) fn page_scroll_step(&self) -> usize {
        if self.transcript_viewport_height == 0 {
            10
        } else {
            (self.transcript_viewport_height * 4 / 5).max(1)
        }
    }

    pub(super) fn sync_mention_popup(&mut self) {
        let Some((at_byte, query_slice)) = self.composer.active_mention_query() else {
            self.mention_popup = None;
            self.dismissed_mention_at = None;
            return;
        };
        if self.dismissed_mention_at == Some(at_byte) {
            self.mention_popup = None;
            return;
        }
        self.dismissed_mention_at = None;
        let query = query_slice.to_string();
        let matches = fuzzy_match_paths(&self.workspace_files, &query);
        let prev_selected = self
            .mention_popup
            .as_ref()
            .filter(|p| p.at_byte == at_byte)
            .map(|p| p.selected)
            .unwrap_or(0);
        let selected = if matches.is_empty() {
            0
        } else {
            prev_selected.min(matches.len() - 1)
        };
        self.mention_popup = Some(MentionPopup {
            at_byte,
            query,
            matches,
            selected,
        });
    }

    pub(super) fn toggle_collapsible_items(&mut self) {
        let any_collapsed = self.transcript.iter().any(|item| {
            matches!(
                item,
                TranscriptItem::Tool {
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

    fn take_pending_approval(
        &mut self,
        tool_call_id: &ToolCallId,
    ) -> Option<(String, Option<String>)> {
        let pos = self
            .pending_approvals
            .iter()
            .position(|(id, _, _)| id == tool_call_id)?;
        let (_, summary, diff) = self.pending_approvals.remove(pos);
        Some((summary, diff))
    }

    pub(super) fn handle_slash_action(&mut self, action: SlashAction) -> Vec<AppEffect> {
        match action {
            SlashAction::Help => {
                self.push_notice(help_text());
                Vec::new()
            }
            SlashAction::Clear => vec![AppEffect::ClearSession],
            SlashAction::Sessions => vec![AppEffect::OpenSessionsPicker],
            SlashAction::SwitchModel(model) => {
                vec![AppEffect::SendCommand(Command::SwitchModel { model })]
            }
            SlashAction::SwitchProvider { provider, model } => {
                vec![AppEffect::SendCommand(Command::SwitchProvider {
                    provider,
                    model,
                })]
            }
            SlashAction::SwitchEffort(effort) => {
                vec![AppEffect::SendCommand(Command::SwitchReasoningEffort {
                    effort,
                })]
            }
            SlashAction::Compact(focus) => {
                self.busy = true;
                self.follow_tail = true;
                vec![AppEffect::SendCommand(Command::Compact { focus })]
            }
            SlashAction::Invalid(msg) => {
                self.push_error(msg);
                Vec::new()
            }
        }
    }
}

fn provider_display_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenaiChat => "openai_chat",
        ProviderKind::OpenaiResponses => "openai_responses",
        ProviderKind::Anthropic => "anthropic",
    }
}
