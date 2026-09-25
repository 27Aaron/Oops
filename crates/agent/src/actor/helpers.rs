use oops_proto::{Command, Config, Event, HookEvent, JournalPayload, ReasoningEffort, TurnId};
use tokio_util::sync::CancellationToken;

use super::{RunningToolStep, SessionActor, StreamingStep, TurnStepOutcome};
use crate::hooks::{HookPayload, HookRunOutcome};
use crate::journal::strip_provider_specific_signatures;
use crate::llm::ToolCallRequest;
use crate::tools::ToolOutcome;

impl SessionActor {
    pub(super) async fn apply_config_switch(&mut self, next_cfg: Config) -> TurnStepOutcome {
        let next_provider_client = match self.provider_factory {
            Some(factory) => match factory(&next_cfg) {
                Ok(built) => Some(built),
                Err(err) => return self.reject_command(err.to_string()).await,
            },
            None => None,
        };
        let previous_provider = self.config.config.provider;
        let next_provider = next_cfg.provider;
        let next_model = next_cfg.model.clone();
        if let Err(err) = self
            .journal
            .append(JournalPayload::ConfigChanged {
                provider: next_provider,
                model: next_model.clone(),
            })
            .await
        {
            return self.reject_command(err.to_string()).await;
        }
        if let Some(built) = next_provider_client {
            self.provider = built;
        }
        if next_provider != previous_provider {
            strip_provider_specific_signatures(&mut self.active_turns);
        }
        let next_effort = next_cfg.reasoning_effort;
        self.config.config = next_cfg;
        if self
            .emit(Event::ConfigUpdated {
                provider: next_provider,
                model: next_model,
                reasoning_effort: next_effort,
            })
            .await
        {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn apply_reasoning_effort_switch(
        &mut self,
        effort: Option<ReasoningEffort>,
    ) -> TurnStepOutcome {
        if let Err(err) = self
            .journal
            .append(JournalPayload::ReasoningEffortChanged { effort })
            .await
        {
            return self.reject_command(err.to_string()).await;
        }
        self.config.config.switch_reasoning_effort(effort);
        if self
            .emit(Event::ConfigUpdated {
                provider: self.config.config.provider,
                model: self.config.config.model.clone(),
                reasoning_effort: effort,
            })
            .await
        {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn reject_command(&self, reason: String) -> TurnStepOutcome {
        if self.emit(Event::CommandRejected { reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) fn restore_pre_turn_context_tokens(&mut self) {
        if let Some(baseline) = self.turn_baseline_context_tokens.take() {
            self.latest_context_tokens = baseline;
        }
    }

    pub(super) async fn fail_turn(&mut self, turn_id: TurnId, reason: String) -> bool {
        self.restore_pre_turn_context_tokens();
        let emit_reason = match self
            .journal
            .append(JournalPayload::TurnFailed {
                turn_id: turn_id.clone(),
                reason: reason.clone(),
            })
            .await
        {
            Ok(_) => reason,
            Err(err) => format!("{reason} (failed to persist turn failure: {err})"),
        };
        self.emit(Event::TurnFailed {
            turn_id,
            reason: emit_reason,
        })
        .await
    }

    pub(super) async fn emit_turn_failed_only(
        &mut self,
        turn_id: TurnId,
        reason: String,
    ) -> TurnStepOutcome {
        self.restore_pre_turn_context_tokens();
        if self.emit(Event::TurnFailed { turn_id, reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    pub(super) async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }

    pub(super) async fn reject_busy_turn_command(&self, command: &Command) -> bool {
        let reason = match command {
            Command::SwitchModel { .. } => "cannot switch model while a turn is in progress",
            Command::SwitchProvider { .. } => "cannot switch provider while a turn is in progress",
            Command::SwitchReasoningEffort { .. } => {
                "cannot change reasoning effort while a turn is in progress"
            }
            Command::SwitchPermissionMode { .. } => {
                "cannot change permission mode while a turn is in progress"
            }
            Command::Compact { .. } => "cannot compact context while a turn is in progress",
            Command::Rewind { .. } => "cannot rewind session while a turn is in progress",
            Command::BackgroundTaskAction { .. } => {
                "cannot run background task action while a turn is in progress"
            }
            Command::McpAction { .. } => "cannot run MCP action while a turn is in progress",
            Command::RunLocalShell { .. } => {
                "cannot run local shell command while a turn is in progress"
            }
            Command::SubmitPrompt { .. }
            | Command::ResolveApproval { .. }
            | Command::CancelTurn => "another turn is already in progress",
        };
        self.emit(Event::CommandRejected {
            reason: reason.to_string(),
        })
        .await
    }

    pub(super) async fn reject_compacting_command(&self, command: &Command) -> bool {
        let reason = match command {
            Command::SubmitPrompt { .. } => {
                "cannot submit prompt while context compaction is in progress"
            }
            Command::RunLocalShell { .. } => {
                "cannot run local shell command while context compaction is in progress"
            }
            Command::SwitchModel { .. } => {
                "cannot switch model while context compaction is in progress"
            }
            Command::SwitchProvider { .. } => {
                "cannot switch provider while context compaction is in progress"
            }
            Command::SwitchReasoningEffort { .. } => {
                "cannot change reasoning effort while context compaction is in progress"
            }
            Command::SwitchPermissionMode { .. } => {
                "cannot change permission mode while context compaction is in progress"
            }
            Command::Compact { .. } | Command::ResolveApproval { .. } | Command::CancelTurn => {
                "context compaction is already in progress"
            }
            Command::Rewind { .. } => {
                "cannot rewind session while context compaction is in progress"
            }
            Command::BackgroundTaskAction { .. } => {
                "cannot run background task action while context compaction is in progress"
            }
            Command::McpAction { .. } => {
                "cannot run MCP action while context compaction is in progress"
            }
        };
        self.emit(Event::CommandRejected {
            reason: reason.to_string(),
        })
        .await
    }

    pub(super) async fn abort_stream(mut step: StreamingStep) {
        step.cancel.cancel();
        step.delta_rx.close();
        let _ = step.task.await;
    }

    pub(super) async fn abort_running_tool(running: RunningToolStep) -> ToolOutcome {
        running.cancel.cancel();
        running.task.await.unwrap_or_else(|_| ToolOutcome {
            ok: false,
            output: "command cancelled".to_string(),
        })
    }

    pub(super) async fn run_session_start_hooks(&self) -> bool {
        if self.config.config.hooks.is_empty() {
            return true;
        }
        let payload = HookPayload {
            event: HookEvent::SessionStart.as_str(),
            session_id: self.session_id.to_string(),
            workspace_root: self.workspace.root().display().to_string(),
            tool: None,
            target: None,
            arguments: None,
            ok: None,
            output: None,
        };
        let outcome = crate::hooks::run_hooks(
            &self.config.config.hooks,
            HookEvent::SessionStart,
            &payload,
            self.workspace.root(),
            self.cancel.child_token(),
        )
        .await;
        self.emit_hook_warnings(&outcome).await
    }

    pub(super) async fn run_session_end_hooks(&self) {
        if self.config.config.hooks.is_empty() {
            return;
        }
        let payload = HookPayload {
            event: HookEvent::SessionEnd.as_str(),
            session_id: self.session_id.to_string(),
            workspace_root: self.workspace.root().display().to_string(),
            tool: None,
            target: None,
            arguments: None,
            ok: None,
            output: None,
        };
        // Use a fresh token so SessionEnd runs cleanly even when the actor was cancelled.
        let _ = crate::hooks::run_hooks(
            &self.config.config.hooks,
            HookEvent::SessionEnd,
            &payload,
            self.workspace.root(),
            CancellationToken::new(),
        )
        .await;
    }

    pub(super) async fn run_stop_hooks(&self) -> bool {
        if self.config.config.hooks.is_empty() {
            return true;
        }
        let payload = HookPayload {
            event: HookEvent::Stop.as_str(),
            session_id: self.session_id.to_string(),
            workspace_root: self.workspace.root().display().to_string(),
            tool: None,
            target: None,
            arguments: None,
            ok: None,
            output: None,
        };
        let outcome = crate::hooks::run_hooks(
            &self.config.config.hooks,
            HookEvent::Stop,
            &payload,
            self.workspace.root(),
            self.cancel.child_token(),
        )
        .await;
        self.emit_hook_warnings(&outcome).await
    }

    /// Runs `PreToolUse` hooks. Returns `Ok(None)` to proceed, `Ok(Some(reason))` if blocked,
    /// or `Err(())` if the event channel closed while emitting warnings.
    pub(super) async fn run_pre_tool_hooks(
        &self,
        call: &ToolCallRequest,
        target: Option<&str>,
    ) -> Result<Option<String>, ()> {
        if self.config.config.hooks.is_empty() {
            return Ok(None);
        }
        let payload = HookPayload {
            event: HookEvent::PreToolUse.as_str(),
            session_id: self.session_id.to_string(),
            workspace_root: self.workspace.root().display().to_string(),
            tool: Some(call.name.clone()),
            target: target.map(str::to_string),
            arguments: serde_json::from_str(&call.arguments_json).ok(),
            ok: None,
            output: None,
        };
        let outcome = crate::hooks::run_hooks(
            &self.config.config.hooks,
            HookEvent::PreToolUse,
            &payload,
            self.workspace.root(),
            self.cancel.child_token(),
        )
        .await;
        if !self.emit_hook_warnings(&outcome).await {
            return Err(());
        }
        Ok(outcome.blocked_reason)
    }

    /// Runs `PostToolUse` hooks and appends any returned `additional_context` to `outcome.output`.
    /// Returns `false` if the event channel closed while emitting warnings.
    pub(super) async fn run_post_tool_hooks(
        &self,
        call: &ToolCallRequest,
        outcome: &mut ToolOutcome,
    ) -> bool {
        if self.config.config.hooks.is_empty() {
            return true;
        }
        let payload = HookPayload {
            event: HookEvent::PostToolUse.as_str(),
            session_id: self.session_id.to_string(),
            workspace_root: self.workspace.root().display().to_string(),
            tool: Some(call.name.clone()),
            target: None,
            arguments: serde_json::from_str(&call.arguments_json).ok(),
            ok: Some(outcome.ok),
            output: Some(outcome.output.clone()),
        };
        let hook_out = crate::hooks::run_hooks(
            &self.config.config.hooks,
            HookEvent::PostToolUse,
            &payload,
            self.workspace.root(),
            self.cancel.child_token(),
        )
        .await;
        if !self.emit_hook_warnings(&hook_out).await {
            return false;
        }
        let mut extras = hook_out.additional_context;
        if let Some(reason) = hook_out.blocked_reason {
            extras.push(format!("PostToolUse hook flagged issue: {reason}"));
        }
        if !extras.is_empty() {
            outcome.output.push_str("\n\n<hook_context>\n");
            outcome.output.push_str(&extras.join("\n"));
            outcome.output.push_str("\n</hook_context>");
        }
        true
    }

    async fn emit_hook_warnings(&self, outcome: &HookRunOutcome) -> bool {
        for warning in &outcome.warnings {
            if !self
                .emit(Event::Notice {
                    message: warning.clone(),
                })
                .await
            {
                return false;
            }
        }
        true
    }
}
