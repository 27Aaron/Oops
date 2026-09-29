mod events;
mod input;
pub(in crate::tui) mod slash;

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use oops_agent::{SessionConfig, SessionSummary};
use oops_proto::{
    CheckpointSummary, Command, ModelPricing, PermissionMode, PermissionRules, ProviderKind,
    ReasoningEffort, ResolvedModelProfile, SessionId, TokenUsage, ToolCallId, TurnId,
};
use ratatui::Frame;
use ratatui::layout::Rect;

use crate::tui::completion::{
    CompletionContext, CompletionKind, CompletionPopup, ProviderProfileSummary,
    build_completion_popup,
};
use crate::tui::composer::Composer;
use crate::tui::custom_commands::CustomSlashCommand;
use crate::tui::modals::ModalOverlay;

pub(in crate::tui) use slash::{MemoryAction, SkillsAction};

const MAX_LIVE_TOOL_OUTPUT_BYTES: usize = 64 * 1024;
const COMPLETION_BELL_THRESHOLD: Duration = Duration::from_secs(5);
pub(in crate::tui) const MAX_QUEUED_PROMPTS: usize = 8;

/// Side-effect requests emitted by [`AppState`] for [`crate::tui::runtime`] to execute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum AppEffect {
    SendCommand(Command),
    ClearSession,
    OpenSessionsPicker,
    OpenRewindPicker,
    SwitchSession(SessionId),
    CopyToClipboard { label: String, content: String },
    PasteClipboardImage,
    MemoryCommand(MemoryAction),
    SkillsCommand(SkillsAction),
    OpenExternalEditor,
    Redraw,
    Quit,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::tui) enum ToolStatus {
    Running,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::tui) enum TranscriptItem {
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

/// Local workspace metadata loaded at startup and injected into [`AppState::from_session_config`].
#[derive(Debug, Default)]
pub(in crate::tui) struct TuiBootstrap {
    pub(in crate::tui) config_sources: Vec<String>,
    pub(in crate::tui) loaded_instructions: Vec<String>,
    pub(in crate::tui) persisted_history: Vec<String>,
    pub(in crate::tui) custom_commands: Vec<CustomSlashCommand>,
}

#[derive(Debug)]
struct RuntimeSettings {
    provider: ProviderKind,
    model: String,
    reasoning_effort: Option<ReasoningEffort>,
    workspace_label: String,
    config_sources: Vec<String>,
    loaded_instructions: Vec<String>,
    permission_mode: PermissionMode,
    permission_rules: PermissionRules,
    auto_compact_tokens: Option<u64>,
    model_profiles: BTreeMap<String, ResolvedModelProfile>,
    model_pricing: BTreeMap<String, ModelPricing>,
    provider_profiles: Vec<ProviderProfileSummary>,
    custom_commands: Vec<CustomSlashCommand>,
    recent_models: Vec<String>,
}

#[derive(Debug, Default)]
struct TurnRuntime {
    session_id: Option<SessionId>,
    active_turn_id: Option<TurnId>,
    compacting: bool,
    busy: bool,
    retry_status: Option<String>,
    turn_started_at: Option<Instant>,
    pending_bell: bool,
    pending_approvals: Vec<(ToolCallId, String, Option<String>)>,
}

#[derive(Debug, Default)]
struct UsageTracker {
    latest_step_usage: Option<TokenUsage>,
    session_usage: TokenUsage,
    per_model_usage: BTreeMap<(ProviderKind, String), TokenUsage>,
}

#[derive(Debug)]
struct TranscriptView {
    transcript: Vec<TranscriptItem>,
    todo_items: Vec<oops_proto::TodoItem>,
    scroll_offset: usize,
    max_scroll: usize,
    viewport_height: usize,
    follow_tail: bool,
    footer_notice: Option<String>,
}

impl Default for TranscriptView {
    fn default() -> Self {
        Self {
            transcript: Vec::new(),
            todo_items: Vec::new(),
            scroll_offset: 0,
            max_scroll: 0,
            viewport_height: 0,
            follow_tail: true,
            footer_notice: None,
        }
    }
}

#[derive(Debug, Default)]
struct CompletionState {
    popup: Option<CompletionPopup>,
    dismissed: Option<(CompletionKind, usize)>,
    workspace_files: Vec<String>,
}

#[derive(Debug, Default)]
struct PromptQueue {
    prompts: VecDeque<String>,
    paused: bool,
    pending_dispatch: bool,
}

/// Encapsulated TUI application state machine.
///
/// All fields remain private to `tui::app`; rendering, runtime orchestration,
/// and tests interact exclusively through explicit methods and read-only views.
#[derive(Debug)]
pub(in crate::tui) struct AppState {
    runtime: RuntimeSettings,
    turn: TurnRuntime,
    usage: UsageTracker,
    view: TranscriptView,
    composer: Composer,
    modals: ModalOverlay,
    completion: CompletionState,
    queue: PromptQueue,
}

impl AppState {
    /// Constructs [`AppState`] from resolved [`SessionConfig`] and local startup metadata.
    #[must_use]
    pub(in crate::tui) fn from_session_config(
        config: &SessionConfig,
        bootstrap: TuiBootstrap,
    ) -> Self {
        let mut app = Self::build_core(
            config.config.provider,
            config.config.model.clone(),
            &config.workspace_root,
            config.config.permission_mode,
        );
        app.runtime.reasoning_effort = config.config.reasoning_effort;
        app.runtime.permission_rules = config.config.permissions.clone();
        app.runtime.auto_compact_tokens = config.config.auto_compact_tokens;
        app.runtime.config_sources = bootstrap.config_sources;
        app.runtime.loaded_instructions = bootstrap.loaded_instructions;
        app.runtime.model_profiles = config.config.model_profiles.clone();
        app.runtime.model_pricing = config.config.model_pricing.clone();
        app.runtime.custom_commands = bootstrap.custom_commands;
        app.runtime.provider_profiles = config
            .config
            .provider_profiles
            .iter()
            .map(|(&provider, profile)| ProviderProfileSummary {
                provider,
                model: profile.model.clone(),
                has_api_key: profile.api_key.is_some(),
            })
            .collect();
        for entry in bootstrap.persisted_history {
            app.composer.seed_history(&entry);
        }
        app
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn new(
        provider: ProviderKind,
        model: String,
        workspace_root: &Path,
        bypass: bool,
    ) -> Self {
        let mode = if bypass {
            PermissionMode::Bypass
        } else {
            PermissionMode::Default
        };
        Self::build_core(provider, model, workspace_root, mode)
    }

    fn build_core(
        provider: ProviderKind,
        model: String,
        workspace_root: &Path,
        permission_mode: PermissionMode,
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
            runtime: RuntimeSettings {
                provider,
                model,
                reasoning_effort: None,
                workspace_label,
                config_sources: Vec::new(),
                loaded_instructions: Vec::new(),
                permission_mode,
                permission_rules: PermissionRules::default(),
                auto_compact_tokens: None,
                model_profiles: BTreeMap::new(),
                model_pricing: BTreeMap::new(),
                provider_profiles: Vec::new(),
                custom_commands: Vec::new(),
                recent_models: initial_recent,
            },
            turn: TurnRuntime::default(),
            usage: UsageTracker::default(),
            view: TranscriptView::default(),
            composer: Composer::default(),
            modals: ModalOverlay::default(),
            completion: CompletionState::default(),
            queue: PromptQueue::default(),
        }
    }

    // --- Read-only view accessors ---

    #[must_use]
    pub(in crate::tui) fn provider(&self) -> ProviderKind {
        self.runtime.provider
    }

    #[must_use]
    pub(in crate::tui) fn model(&self) -> &str {
        &self.runtime.model
    }

    #[must_use]
    pub(in crate::tui) fn reasoning_effort(&self) -> Option<ReasoningEffort> {
        self.runtime.reasoning_effort
    }

    #[must_use]
    pub(in crate::tui) fn workspace_label(&self) -> &str {
        &self.runtime.workspace_label
    }

    #[must_use]
    pub(in crate::tui) fn config_sources(&self) -> &[String] {
        &self.runtime.config_sources
    }

    #[must_use]
    pub(in crate::tui) fn loaded_instructions(&self) -> &[String] {
        &self.runtime.loaded_instructions
    }

    #[must_use]
    pub(in crate::tui) fn permission_mode(&self) -> PermissionMode {
        self.runtime.permission_mode
    }

    #[must_use]
    pub(in crate::tui) fn permission_rules(&self) -> &PermissionRules {
        &self.runtime.permission_rules
    }

    #[must_use]
    pub(in crate::tui) fn auto_compact_tokens(&self) -> Option<u64> {
        self.runtime.auto_compact_tokens
    }

    #[must_use]
    pub(in crate::tui) fn is_bypass_mode(&self) -> bool {
        self.runtime.permission_mode == PermissionMode::Bypass
    }

    #[must_use]
    pub(in crate::tui) fn session_id(&self) -> Option<&SessionId> {
        self.turn.session_id.as_ref()
    }

    #[must_use]
    pub(in crate::tui) fn is_compacting(&self) -> bool {
        self.turn.compacting
    }

    #[must_use]
    pub(in crate::tui) fn is_busy(&self) -> bool {
        self.turn.busy
    }

    #[must_use]
    pub(in crate::tui) fn retry_status(&self) -> Option<&str> {
        self.turn.retry_status.as_deref()
    }

    #[must_use]
    pub(in crate::tui) fn latest_step_usage(&self) -> Option<TokenUsage> {
        self.usage.latest_step_usage
    }

    #[must_use]
    pub(in crate::tui) fn session_usage(&self) -> TokenUsage {
        self.usage.session_usage
    }

    #[must_use]
    pub(in crate::tui) fn per_model_usage(&self) -> &BTreeMap<(ProviderKind, String), TokenUsage> {
        &self.usage.per_model_usage
    }

    #[must_use]
    pub(in crate::tui) fn model_pricing(&self) -> &BTreeMap<String, ModelPricing> {
        &self.runtime.model_pricing
    }

    #[must_use]
    pub(in crate::tui) fn transcript(&self) -> &[TranscriptItem] {
        &self.view.transcript
    }

    #[must_use]
    pub(in crate::tui) fn todo_items(&self) -> &[oops_proto::TodoItem] {
        &self.view.todo_items
    }

    #[must_use]
    pub(in crate::tui) fn composer(&self) -> &Composer {
        &self.composer
    }

    #[must_use]
    pub(in crate::tui) fn expanded_composer_text(&self) -> String {
        self.composer.expanded_text()
    }

    #[must_use]
    pub(in crate::tui) fn modals(&self) -> &ModalOverlay {
        &self.modals
    }

    #[must_use]
    pub(in crate::tui) fn completion_popup(&self) -> Option<&CompletionPopup> {
        self.completion.popup.as_ref()
    }

    #[must_use]
    pub(in crate::tui) fn footer_notice(&self) -> Option<&str> {
        self.view.footer_notice.as_deref()
    }

    #[must_use]
    pub(in crate::tui) fn queued_prompts(&self) -> &VecDeque<String> {
        &self.queue.prompts
    }

    #[must_use]
    pub(in crate::tui) fn is_queue_paused(&self) -> bool {
        self.queue.paused
    }

    // --- Render / viewport synchronization ---

    /// Computes the clamped transcript scroll offset for a given viewport and total height.
    #[must_use]
    pub(in crate::tui) fn resolve_transcript_scroll_offset(
        &self,
        viewport_height: usize,
        total_visual_lines: usize,
    ) -> usize {
        let max_scroll = total_visual_lines.saturating_sub(viewport_height);
        if self.view.follow_tail || self.view.scroll_offset > max_scroll {
            max_scroll
        } else {
            self.view.scroll_offset
        }
    }

    /// Updates transcript viewport bounds during render and returns the clamped scroll offset.
    pub(in crate::tui) fn sync_transcript_viewport(
        &mut self,
        viewport_height: usize,
        total_visual_lines: usize,
    ) -> usize {
        let offset = self.resolve_transcript_scroll_offset(viewport_height, total_visual_lines);
        self.view.viewport_height = viewport_height;
        self.view.max_scroll = total_visual_lines.saturating_sub(viewport_height);
        self.view.scroll_offset = offset;
        offset
    }

    /// Renders the currently open blocking modal, if any.
    pub(in crate::tui) fn render_modal(&mut self, frame: &mut Frame, area: Rect) {
        self.modals.render(
            frame,
            area,
            &self.runtime.workspace_label,
            self.turn.session_id.as_ref(),
        );
    }

    // --- Explicit domain mutations ---

    pub(in crate::tui) fn set_workspace_files(&mut self, files: Vec<String>) {
        self.completion.workspace_files = files;
        self.sync_completion_popup();
    }

    pub(in crate::tui) fn reset_for_new_session(&mut self, initial_notice: Option<String>) {
        self.turn = TurnRuntime::default();
        self.usage = UsageTracker::default();
        self.view.transcript.clear();
        self.view.todo_items.clear();
        self.view.scroll_offset = 0;
        self.view.max_scroll = 0;
        self.view.follow_tail = true;
        self.view.footer_notice = None;
        self.modals.clear();
        self.completion.popup = None;
        self.completion.dismissed = None;
        self.queue = PromptQueue::default();
        if let Some(notice) = initial_notice {
            self.view.transcript.push(TranscriptItem::Notice(notice));
        }
    }

    pub(in crate::tui) fn open_rewind_modal(&mut self, checkpoints: Vec<CheckpointSummary>) {
        if checkpoints.is_empty() {
            self.push_notice("No checkpoints recorded in this session yet.".to_string());
            return;
        }
        self.modals.open_rewind(checkpoints);
    }

    pub(in crate::tui) fn open_sessions_modal(&mut self, sessions: Vec<SessionSummary>) {
        if sessions.is_empty() {
            self.push_notice("No saved sessions found for this workspace.".to_string());
            return;
        }
        self.modals.open_sessions(sessions);
    }

    pub(in crate::tui) fn attach_clipboard_image(&mut self, rel_path: &str) {
        self.composer.insert_paste(&format!("@{rel_path} "));
        self.sync_completion_popup();
        self.push_notice(format!("Attached clipboard image: @{rel_path}"));
    }

    pub(in crate::tui) fn apply_external_editor_draft(&mut self, edited: &str) {
        self.composer.apply_external_editor_text(edited);
        self.sync_completion_popup();
        self.view.footer_notice =
            Some("Loaded draft from external editor (press Enter to send).".to_string());
    }

    pub(in crate::tui) fn push_notice(&mut self, notice: String) {
        self.view.transcript.push(TranscriptItem::Notice(notice));
        self.view.follow_tail = true;
    }

    pub(in crate::tui) fn push_error(&mut self, error: String) {
        self.view.transcript.push(TranscriptItem::Error(error));
        self.view.follow_tail = true;
    }

    pub(in crate::tui) fn take_pending_bell(&mut self) -> bool {
        std::mem::take(&mut self.turn.pending_bell)
    }

    pub(in crate::tui) fn dispatch_prompt(&mut self, prompt: String) -> Vec<AppEffect> {
        if let Some(expanded) = self.try_expand_custom_command(&prompt) {
            self.view
                .transcript
                .push(TranscriptItem::User(expanded.clone()));
            self.view.follow_tail = true;
            self.turn.busy = true;
            return vec![AppEffect::SendCommand(Command::SubmitPrompt {
                prompt: expanded,
            })];
        }
        if let Some(slash) = slash::parse_slash_command(&prompt) {
            return self.handle_slash_action(slash);
        }
        self.view
            .transcript
            .push(TranscriptItem::User(prompt.clone()));
        self.view.follow_tail = true;
        self.turn.busy = true;
        vec![AppEffect::SendCommand(Command::SubmitPrompt { prompt })]
    }

    pub(in crate::tui) fn take_queued_dispatch_effects(&mut self) -> Vec<AppEffect> {
        if !self.queue.pending_dispatch {
            return Vec::new();
        }
        self.queue.pending_dispatch = false;
        let mut effects = Vec::new();
        while !self.turn.busy && !self.turn.compacting && !self.queue.paused {
            let Some(next) = self.queue.prompts.pop_front() else {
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

    /// Submits an explicit user prompt directly (e.g. from a CLI startup argument).
    pub(in crate::tui) fn submit_initial_prompt(&mut self, prompt: String) -> Option<Command> {
        if prompt.trim().is_empty() || self.turn.busy {
            return None;
        }
        self.composer.seed_history(&prompt);
        self.view
            .transcript
            .push(TranscriptItem::User(prompt.clone()));
        self.view.follow_tail = true;
        self.turn.busy = true;
        Some(Command::SubmitPrompt { prompt })
    }

    fn record_recent_model(&mut self, model: &str) {
        let trimmed = model.trim();
        if trimmed.is_empty() {
            return;
        }
        self.runtime.recent_models.retain(|m| m != trimmed);
        self.runtime.recent_models.insert(0, trimmed.to_string());
        self.runtime.recent_models.truncate(12);
    }

    fn pause_queue_on_interruption(&mut self) {
        self.queue.pending_dispatch = false;
        if !self.queue.prompts.is_empty() {
            self.queue.paused = true;
            self.view.footer_notice = Some(format!(
                "Queue paused ({} waiting). Press Esc on empty input to edit.",
                self.queue.prompts.len()
            ));
        }
    }

    fn page_scroll_step(&self) -> usize {
        if self.view.viewport_height == 0 {
            10
        } else {
            (self.view.viewport_height * 4 / 5).max(1)
        }
    }

    fn sync_completion_popup(&mut self) {
        let ctx = CompletionContext {
            active_provider: self.runtime.provider,
            active_model: &self.runtime.model,
            active_effort: self.runtime.reasoning_effort,
            active_mode: self.runtime.permission_mode,
            provider_profiles: &self.runtime.provider_profiles,
            custom_commands: &self.runtime.custom_commands,
            recent_models: &self.runtime.recent_models,
            workspace_files: &self.completion.workspace_files,
        };
        let Some(mut next) = build_completion_popup(&self.composer, &ctx) else {
            self.completion.popup = None;
            self.completion.dismissed = None;
            return;
        };

        let trigger_key = (next.kind.clone(), next.replace_start);
        if self.completion.dismissed.as_ref() == Some(&trigger_key) {
            self.completion.popup = None;
            return;
        }
        self.completion.dismissed = None;

        let prev_selected = self
            .completion
            .popup
            .as_ref()
            .filter(|p| p.kind == next.kind && p.replace_start == next.replace_start)
            .map(|p| p.selected)
            .unwrap_or(0);
        next.selected = if next.items.is_empty() {
            0
        } else {
            prev_selected.min(next.items.len() - 1)
        };
        self.completion.popup = Some(next);
    }

    fn take_pending_approval(
        &mut self,
        tool_call_id: &ToolCallId,
    ) -> Option<(String, Option<String>)> {
        let pos = self
            .turn
            .pending_approvals
            .iter()
            .position(|(id, _, _)| id == tool_call_id)?;
        let (_, summary, diff) = self.turn.pending_approvals.remove(pos);
        Some((summary, diff))
    }

    // --- Test-only setup and inspection helpers ---

    #[cfg(test)]
    pub(in crate::tui) fn set_provider_profiles(&mut self, profiles: Vec<ProviderProfileSummary>) {
        self.runtime.provider_profiles = profiles;
        self.sync_completion_popup();
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_model_profiles(
        &mut self,
        profiles: BTreeMap<String, ResolvedModelProfile>,
    ) {
        self.runtime.model_profiles = profiles;
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_custom_commands(&mut self, commands: Vec<CustomSlashCommand>) {
        self.runtime.custom_commands = commands;
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_config_sources(&mut self, sources: Vec<String>) {
        self.runtime.config_sources = sources;
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_loaded_instructions(&mut self, paths: Vec<String>) {
        self.runtime.loaded_instructions = paths;
    }

    #[cfg(test)]
    pub(in crate::tui) fn set_auto_compact_tokens(&mut self, limit: Option<u64>) {
        self.runtime.auto_compact_tokens = limit;
    }

    #[cfg(test)]
    pub(in crate::tui) fn record_recent_model_for_test(&mut self, model: &str) {
        self.record_recent_model(model);
    }

    #[cfg(test)]
    pub(in crate::tui) fn backdate_turn_start(&mut self, elapsed: Duration) {
        self.turn.turn_started_at = Instant::now().checked_sub(elapsed);
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn active_turn_id(&self) -> Option<&TurnId> {
        self.turn.active_turn_id.as_ref()
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn scroll_offset(&self) -> usize {
        self.view.scroll_offset
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn max_scroll(&self) -> usize {
        self.view.max_scroll
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn transcript_viewport_height(&self) -> usize {
        self.view.viewport_height
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn is_following_tail(&self) -> bool {
        self.view.follow_tail
    }

    #[cfg(test)]
    #[must_use]
    pub(in crate::tui) fn page_scroll_step_for_test(&self) -> usize {
        self.page_scroll_step()
    }

    #[cfg(test)]
    pub(in crate::tui) fn clear_composer(&mut self) {
        self.composer.clear();
    }

    #[cfg(test)]
    pub(in crate::tui) fn seed_prompt_history(&mut self, prompt: &str) {
        self.composer.seed_history(prompt);
    }

    #[cfg(test)]
    pub(in crate::tui) fn seed_shell_history(&mut self, command: &str) {
        self.composer.seed_shell_history(command);
    }

    #[cfg(test)]
    pub(in crate::tui) fn exit_shell_mode(&mut self) {
        self.composer.exit_shell_mode();
    }

    #[cfg(test)]
    pub(in crate::tui) fn open_help_modal(&mut self) {
        self.modals.open_help();
    }

    #[cfg(test)]
    pub(in crate::tui) fn open_plan_modal(&mut self, plan_text: String) {
        self.modals.open_plan(plan_text);
    }

    #[cfg(test)]
    pub(in crate::tui) fn open_copy_modal(
        &mut self,
        entries: Vec<crate::tui::markdown::ExtractedCodeBlock>,
    ) {
        self.modals.open_copy(entries);
    }

    #[cfg(test)]
    pub(in crate::tui) fn open_approval_modal(&mut self, request: oops_proto::ApprovalRequest) {
        self.modals.open_approval(request);
    }

    #[cfg(test)]
    pub(in crate::tui) fn clear_modals(&mut self) {
        self.modals.clear();
    }
}
