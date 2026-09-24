use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use oops_agent::SessionSummary;
use oops_proto::{
    CheckpointSummary, Command, Event, HistoryItem, ModelPricing, PermissionMode, PermissionRules,
    ProviderKind, ReasoningEffort, ResolvedModelProfile, RewindScope, SessionId, TokenUsage,
    ToolCallId, TurnId,
};

use crate::tui::completion::{
    CompletionContext, CompletionKind, CompletionPopup, ProviderProfileSummary,
    build_completion_popup,
};
use crate::tui::composer::Composer;
use crate::tui::modals::{
    ApprovalModal, CopyModal, HelpModal, PlanApprovalModal, RewindModal, SessionsModal,
};

const MAX_LIVE_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_APPROVAL_FEEDBACK_BYTES: usize = 1024;
const COMPLETION_BELL_THRESHOLD: Duration = Duration::from_secs(5);
pub(super) const MAX_QUEUED_PROMPTS: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum AppEffect {
    SendCommand(Command),
    ClearSession,
    OpenSessionsPicker,
    OpenRewindPicker,
    SwitchSession(SessionId),
    CopyToClipboard { label: String, content: String },
    PersistPermissionRule { bucket: String, rule: String },
    OpenExternalEditor,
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
        started_at: Option<Instant>,
        duration_ms: Option<u64>,
        expanded: bool,
    },
    LocalShell {
        command: String,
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

#[derive(Debug)]
pub(super) struct AppState {
    pub(super) provider: ProviderKind,
    pub(super) provider_label: String,
    pub(super) model: String,
    pub(super) reasoning_effort: Option<ReasoningEffort>,
    pub(super) workspace_label: String,
    pub(super) config_sources: Vec<String>,
    pub(super) loaded_instructions: Vec<String>,
    pub(super) permission_mode: PermissionMode,
    pub(super) permission_rules: PermissionRules,
    pub(super) auto_compact_tokens: Option<u64>,
    pub(super) yolo: bool,
    pub(super) session_id: Option<SessionId>,
    pub(super) active_turn_id: Option<TurnId>,
    pub(super) compacting: bool,
    pub(super) busy: bool,
    pub(super) retry_status: Option<String>,
    pub(super) latest_step_usage: Option<TokenUsage>,
    pub(super) session_usage: TokenUsage,
    pub(super) per_model_usage: BTreeMap<(ProviderKind, String), TokenUsage>,
    pub(super) model_profiles: BTreeMap<String, ResolvedModelProfile>,
    pub(super) model_pricing: BTreeMap<String, ModelPricing>,
    pub(super) transcript: Vec<TranscriptItem>,
    pub(super) todo_items: Vec<oops_proto::TodoItem>,
    pub(super) composer: Composer,
    pub(super) approval_modal: Option<ApprovalModal>,
    pub(super) plan_modal: Option<PlanApprovalModal>,
    pub(super) rewind_modal: Option<RewindModal>,
    pub(super) sessions_modal: Option<SessionsModal>,
    pub(super) help_modal: Option<HelpModal>,
    pub(super) copy_modal: Option<CopyModal>,
    pub(super) completion_popup: Option<CompletionPopup>,
    pub(super) scroll_offset: usize,
    pub(super) max_scroll: usize,
    pub(super) transcript_viewport_height: usize,
    pub(super) follow_tail: bool,
    pub(super) footer_notice: Option<String>,
    pub(super) queued_prompts: VecDeque<String>,
    pub(super) queue_paused: bool,
    pending_queue_dispatch: bool,
    turn_started_at: Option<Instant>,
    pending_bell: bool,
    workspace_files: Vec<String>,
    provider_profiles: Vec<ProviderProfileSummary>,
    recent_models: Vec<String>,
    pub(super) dismissed_completion: Option<(CompletionKind, usize)>,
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

        let initial_recent = if model.trim().is_empty() {
            Vec::new()
        } else {
            vec![model.clone()]
        };

        Self {
            provider,
            provider_label: provider_display_name(provider).to_string(),
            model,
            reasoning_effort: None,
            workspace_label,
            config_sources: Vec::new(),
            loaded_instructions: Vec::new(),
            permission_mode: if yolo {
                PermissionMode::Bypass
            } else {
                PermissionMode::Default
            },
            permission_rules: PermissionRules::default(),
            auto_compact_tokens: None,
            yolo,
            session_id: None,
            active_turn_id: None,
            compacting: false,
            busy: false,
            retry_status: None,
            latest_step_usage: None,
            session_usage: TokenUsage::default(),
            per_model_usage: BTreeMap::new(),
            model_profiles: BTreeMap::new(),
            model_pricing: BTreeMap::new(),
            transcript: Vec::new(),
            todo_items: Vec::new(),
            composer: Composer::default(),
            approval_modal: None,
            plan_modal: None,
            rewind_modal: None,
            sessions_modal: None,
            help_modal: None,
            copy_modal: None,
            completion_popup: None,
            scroll_offset: 0,
            max_scroll: 0,
            transcript_viewport_height: 0,
            follow_tail: true,
            footer_notice: None,
            queued_prompts: VecDeque::new(),
            queue_paused: false,
            pending_queue_dispatch: false,
            turn_started_at: None,
            pending_bell: false,
            workspace_files: Vec::new(),
            provider_profiles: Vec::new(),
            recent_models: initial_recent,
            dismissed_completion: None,
            pending_approvals: Vec::new(),
        }
    }

    pub(super) fn set_provider_profiles(&mut self, profiles: Vec<ProviderProfileSummary>) {
        self.provider_profiles = profiles;
        self.sync_completion_popup();
    }

    pub(super) fn set_model_profiles(&mut self, profiles: BTreeMap<String, ResolvedModelProfile>) {
        self.model_profiles = profiles;
    }

    pub(super) fn set_model_pricing(&mut self, pricing: BTreeMap<String, ModelPricing>) {
        self.model_pricing = pricing;
    }

    pub(super) fn record_recent_model(&mut self, model: &str) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return;
        }
        self.recent_models.retain(|m| m != trimmed);
        self.recent_models.insert(0, trimmed.to_string());
        self.recent_models.truncate(12);
    }

    pub(super) fn set_workspace_files(&mut self, files: Vec<String>) {
        self.workspace_files = files;
        self.sync_completion_popup();
    }

    pub(super) fn reset_for_new_session(&mut self, initial_notice: Option<String>) {
        self.session_id = None;
        self.active_turn_id = None;
        self.compacting = false;
        self.busy = false;
        self.retry_status = None;
        self.latest_step_usage = None;
        self.session_usage = TokenUsage::default();
        self.per_model_usage.clear();
        self.transcript.clear();
        self.todo_items.clear();
        self.approval_modal = None;
        self.plan_modal = None;
        self.rewind_modal = None;
        self.sessions_modal = None;
        self.help_modal = None;
        self.copy_modal = None;
        self.completion_popup = None;
        self.dismissed_completion = None;
        self.pending_approvals.clear();
        self.scroll_offset = 0;
        self.max_scroll = 0;
        self.follow_tail = true;
        self.footer_notice = None;
        self.queued_prompts.clear();
        self.queue_paused = false;
        self.pending_queue_dispatch = false;
        self.turn_started_at = None;
        self.pending_bell = false;
        if let Some(notice) = initial_notice {
            self.transcript.push(TranscriptItem::Notice(notice));
        }
    }

    pub(super) fn open_rewind_modal(&mut self, checkpoints: Vec<CheckpointSummary>) {
        if checkpoints.is_empty() {
            self.push_notice("No checkpoints recorded in this session yet.".to_string());
            return;
        }
        let last = checkpoints.len().saturating_sub(1);
        self.rewind_modal = Some(RewindModal {
            checkpoints,
            selected: last,
        });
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

    pub(super) fn take_pending_bell(&mut self) -> bool {
        std::mem::take(&mut self.pending_bell)
    }

    pub(super) fn pause_queue_on_interruption(&mut self) {
        self.pending_queue_dispatch = false;
        if !self.queued_prompts.is_empty() {
            self.queue_paused = true;
            self.footer_notice = Some(format!(
                "Queue paused ({} waiting). Press Esc on empty input to edit.",
                self.queued_prompts.len()
            ));
        }
    }

    pub(super) fn dispatch_prompt(&mut self, prompt: String) -> Vec<AppEffect> {
        if let Some(slash) = crate::tui::slash::parse_slash_command(&prompt) {
            return self.handle_slash_action(slash);
        }
        self.transcript.push(TranscriptItem::User(prompt.clone()));
        self.follow_tail = true;
        self.busy = true;
        vec![AppEffect::SendCommand(Command::SubmitPrompt { prompt })]
    }

    pub(super) fn take_queued_dispatch_effects(&mut self) -> Vec<AppEffect> {
        if !self.pending_queue_dispatch {
            return Vec::new();
        }
        self.pending_queue_dispatch = false;
        let mut effects = Vec::new();
        while !self.busy && !self.compacting && !self.queue_paused {
            let Some(next) = self.queued_prompts.pop_front() else {
                break;
            };
            let step_effects = self.dispatch_prompt(next);
            let stops_drain = step_effects.iter().any(|effect| {
                matches!(
                    effect,
                    AppEffect::ClearSession
                        | AppEffect::OpenSessionsPicker
                        | AppEffect::SwitchSession(_)
                        | AppEffect::Quit
                )
            });
            effects.extend(step_effects);
            if stops_drain {
                break;
            }
        }
        effects
    }

    #[cfg(test)]
    pub(super) fn backdate_turn_start(&mut self, elapsed: Duration) {
        self.turn_started_at = Instant::now().checked_sub(elapsed);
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
                                started_at: None,
                                duration_ms: None,
                                expanded: false,
                            });
                        }
                        HistoryItem::Compacted { summary } => {
                            self.transcript.push(TranscriptItem::Compacted {
                                summary,
                                expanded: false,
                            });
                        }
                        HistoryItem::LocalShell {
                            command,
                            ok,
                            output,
                        } => {
                            self.composer.seed_shell_history(&command);
                            self.transcript.push(TranscriptItem::LocalShell {
                                command,
                                output,
                                status: if ok {
                                    ToolStatus::Succeeded
                                } else {
                                    ToolStatus::Failed
                                },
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
                self.queue_paused = false;
                self.pending_queue_dispatch = false;
                self.turn_started_at = Some(Instant::now());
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
                    started_at: Some(Instant::now()),
                    duration_ms: None,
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
                    started_at,
                    duration_ms,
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
                    *duration_ms = started_at
                        .take()
                        .map(|started| started.elapsed().as_millis() as u64);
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
                        started_at: None,
                        duration_ms: None,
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
                    feedback_input: crate::tui::composer::LineInput::new(
                        MAX_APPROVAL_FEEDBACK_BYTES,
                    ),
                });
                self.pending_bell = true;
            }
            Event::UsageUpdated {
                step_usage,
                session_usage,
                ..
            } => {
                self.latest_step_usage = Some(step_usage);
                self.session_usage = session_usage;
                self.per_model_usage
                    .entry((self.provider, self.model.clone()))
                    .or_default()
                    .accumulate(step_usage);
            }
            Event::TurnCompleted {
                turn_id,
                auto_compacting,
            } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    if self
                        .turn_started_at
                        .take()
                        .is_some_and(|started| started.elapsed() >= COMPLETION_BELL_THRESHOLD)
                    {
                        self.pending_bell = true;
                    }
                    self.active_turn_id = None;
                    self.compacting = auto_compacting;
                    self.busy = auto_compacting;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                    if !auto_compacting
                        && self.permission_mode == PermissionMode::Plan
                        && let Some(TranscriptItem::Assistant(plan_text)) = self.transcript.last()
                        && !plan_text.trim().is_empty()
                    {
                        self.plan_modal = Some(PlanApprovalModal {
                            plan_text: plan_text.clone(),
                            scroll: 0,
                            max_scroll: 0,
                            feedback_mode: false,
                            feedback_input: crate::tui::composer::LineInput::new(
                                MAX_APPROVAL_FEEDBACK_BYTES,
                            ),
                        });
                    }
                    if !auto_compacting && !self.queue_paused && !self.queued_prompts.is_empty() {
                        self.pending_queue_dispatch = true;
                    }
                }
            }
            Event::TurnFailed { turn_id, reason } => {
                if self.active_turn_id.as_ref() == Some(&turn_id) || self.active_turn_id.is_none() {
                    self.turn_started_at = None;
                    self.active_turn_id = None;
                    self.compacting = false;
                    self.busy = false;
                    self.retry_status = None;
                    self.approval_modal = None;
                    self.pending_approvals.clear();
                    self.pause_queue_on_interruption();
                }
                self.transcript.push(TranscriptItem::Error(reason));
            }
            Event::CommandRejected { reason } => {
                if let Some(TranscriptItem::LocalShell {
                    status, expanded, ..
                }) = self.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::LocalShell {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                }) {
                    *status = ToolStatus::Failed;
                    *expanded = true;
                }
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
                self.provider = provider;
                self.provider_label = provider_display_name(provider).to_string();
                self.model = model.clone();
                self.reasoning_effort = reasoning_effort;
                self.record_recent_model(&model);
                if let Some(profile) = self
                    .provider_profiles
                    .iter_mut()
                    .find(|p| p.provider == provider)
                {
                    profile.model = model.clone();
                }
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
            Event::PermissionModeUpdated { mode } => {
                self.permission_mode = mode;
                self.yolo = mode == PermissionMode::Bypass;
                self.transcript.push(TranscriptItem::Notice(format!(
                    "Permission mode: {}",
                    mode.as_str()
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
                if !self.busy && !self.queue_paused && !self.queued_prompts.is_empty() {
                    self.pending_queue_dispatch = true;
                }
            }
            Event::ContextCompactionFailed { reason, .. } => {
                self.compacting = false;
                if self.active_turn_id.is_none() {
                    self.busy = false;
                }
                self.pause_queue_on_interruption();
                self.transcript.push(TranscriptItem::Error(reason));
                self.follow_tail = true;
            }
            Event::LocalShellStarted { command } => {
                self.busy = true;
                self.retry_status = None;
                self.transcript.push(TranscriptItem::LocalShell {
                    command,
                    output: String::new(),
                    status: ToolStatus::Running,
                    expanded: false,
                });
                self.follow_tail = true;
            }
            Event::LocalShellOutputDelta { delta } => {
                if let Some(TranscriptItem::LocalShell { output, .. }) =
                    self.transcript.iter_mut().rev().find(|item| {
                        matches!(
                            item,
                            TranscriptItem::LocalShell {
                                status: ToolStatus::Running,
                                ..
                            }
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
            Event::LocalShellCompleted {
                command,
                ok,
                output,
            } => {
                let status = if ok {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Failed
                };
                if let Some(TranscriptItem::LocalShell {
                    output: item_out,
                    status: item_status,
                    expanded,
                    ..
                }) = self.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::LocalShell {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                }) {
                    *item_out = output;
                    *item_status = status;
                    *expanded = !ok;
                } else {
                    self.transcript.push(TranscriptItem::LocalShell {
                        command,
                        output,
                        status,
                        expanded: !ok,
                    });
                }
                if self.active_turn_id.is_none() && !self.compacting {
                    self.busy = false;
                    if !self.queue_paused && !self.queued_prompts.is_empty() {
                        self.pending_queue_dispatch = true;
                    }
                }
                self.follow_tail = true;
            }
            Event::SessionRewound {
                target_turn_id,
                scope,
                restored_files,
                removed_files,
                bash_side_effect_warning,
                history_items,
            } => {
                if scope != RewindScope::FilesOnly {
                    self.transcript.clear();
                    self.todo_items.clear();
                    self.apply_agent_event(Event::SessionHistory {
                        items: history_items,
                    });
                }
                let notice = crate::tui::status::format_rewind_notice(
                    &target_turn_id,
                    scope,
                    &restored_files,
                    &removed_files,
                    bash_side_effect_warning,
                );
                self.push_notice(notice);
            }
            Event::TodoListUpdated { items } => {
                self.todo_items = items;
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

    pub(super) fn sync_completion_popup(&mut self) {
        let ctx = CompletionContext {
            active_provider: self.provider,
            active_model: &self.model,
            active_effort: self.reasoning_effort,
            active_mode: self.permission_mode,
            provider_profiles: &self.provider_profiles,
            recent_models: &self.recent_models,
            workspace_files: &self.workspace_files,
        };
        let Some(mut next) = build_completion_popup(&self.composer, &ctx) else {
            self.completion_popup = None;
            self.dismissed_completion = None;
            return;
        };

        let trigger_key = (next.kind.clone(), next.replace_start);
        if self.dismissed_completion.as_ref() == Some(&trigger_key) {
            self.completion_popup = None;
            return;
        }
        self.dismissed_completion = None;

        let prev_selected = self
            .completion_popup
            .as_ref()
            .filter(|p| p.kind == next.kind && p.replace_start == next.replace_start)
            .map(|p| p.selected)
            .unwrap_or(0);
        next.selected = if next.items.is_empty() {
            0
        } else {
            prev_selected.min(next.items.len() - 1)
        };
        self.completion_popup = Some(next);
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
}

fn provider_display_name(provider: ProviderKind) -> &'static str {
    match provider {
        ProviderKind::OpenaiChat => "openai_chat",
        ProviderKind::OpenaiResponses => "openai_responses",
        ProviderKind::Anthropic => "anthropic",
    }
}
