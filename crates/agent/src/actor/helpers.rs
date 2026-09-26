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

    pub(super) async fn run_stop_hooks(&mut self) -> HookTurnStatus {
        if self.config.config.hooks.is_empty() {
            return HookTurnStatus::Completed;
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
        match self.run_cancellable_hooks(HookEvent::Stop, &payload).await {
            CancellableHookResult::Completed(outcome) => {
                if self.emit_hook_warnings(&outcome).await {
                    HookTurnStatus::Completed
                } else {
                    HookTurnStatus::StopActor
                }
            }
            CancellableHookResult::Cancelled => HookTurnStatus::Cancelled,
            CancellableHookResult::StopActor => HookTurnStatus::StopActor,
        }
    }

    /// Runs `PreToolUse` hooks while remaining responsive to `Command::CancelTurn`.
    pub(super) async fn run_pre_tool_hooks(
        &mut self,
        call: &ToolCallRequest,
        target: Option<&str>,
    ) -> PreHookStatus {
        if self.config.config.hooks.is_empty() {
            return PreHookStatus::Proceed;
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
        match self
            .run_cancellable_hooks(HookEvent::PreToolUse, &payload)
            .await
        {
            CancellableHookResult::Completed(outcome) => {
                if !self.emit_hook_warnings(&outcome).await {
                    return PreHookStatus::StopActor;
                }
                match outcome.blocked_reason {
                    Some(reason) => PreHookStatus::Blocked(reason),
                    None => PreHookStatus::Proceed,
                }
            }
            CancellableHookResult::Cancelled => PreHookStatus::Cancelled,
            CancellableHookResult::StopActor => PreHookStatus::StopActor,
        }
    }

    /// Runs `PostToolUse` hooks while remaining responsive to `Command::CancelTurn`,
    /// appending any returned `additional_context` to `outcome.output`.
    pub(super) async fn run_post_tool_hooks(
        &mut self,
        call: &ToolCallRequest,
        outcome: &mut ToolOutcome,
    ) -> HookTurnStatus {
        if self.config.config.hooks.is_empty() {
            return HookTurnStatus::Completed;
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
        let hook_out = match self
            .run_cancellable_hooks(HookEvent::PostToolUse, &payload)
            .await
        {
            CancellableHookResult::Completed(out) => out,
            CancellableHookResult::Cancelled => return HookTurnStatus::Cancelled,
            CancellableHookResult::StopActor => return HookTurnStatus::StopActor,
        };
        if !self.emit_hook_warnings(&hook_out).await {
            return HookTurnStatus::StopActor;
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
        HookTurnStatus::Completed
    }

    async fn run_cancellable_hooks(
        &mut self,
        event: HookEvent,
        payload: &HookPayload,
    ) -> CancellableHookResult {
        let hook_cancel = self.cancel.child_token();
        let hooks = self.config.config.hooks.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let hook_fut =
            crate::hooks::run_hooks(&hooks, event, payload, &workspace_root, hook_cancel.clone());
        tokio::pin!(hook_fut);

        loop {
            tokio::select! {
                outcome = &mut hook_fut => return CancellableHookResult::Completed(outcome),
                () = self.cancel.cancelled() => {
                    hook_cancel.cancel();
                    let _ = hook_fut.await;
                    return CancellableHookResult::StopActor;
                }
                maybe_cmd = self.cmd_rx.recv() => {
                    match maybe_cmd {
                        None => {
                            hook_cancel.cancel();
                            let _ = hook_fut.await;
                            return CancellableHookResult::StopActor;
                        }
                        Some(Command::CancelTurn) => {
                            hook_cancel.cancel();
                            let _ = hook_fut.await;
                            return CancellableHookResult::Cancelled;
                        }
                        Some(Command::ResolveApproval { .. }) => {}
                        Some(other) => {
                            if !self.reject_busy_turn_command(&other).await {
                                hook_cancel.cancel();
                                let _ = hook_fut.await;
                                return CancellableHookResult::StopActor;
                            }
                        }
                    }
                }
            }
        }
    }

    pub(super) fn spawn_async_tool_step<F, Fut>(
        &self,
        call: ToolCallRequest,
        tool: oops_proto::ToolKind,
        remaining_calls: std::collections::VecDeque<ToolCallRequest>,
        build_fut: F,
    ) -> super::RunningToolStep
    where
        F: FnOnce(CancellationToken) -> Fut,
        Fut: std::future::Future<Output = ToolOutcome> + Send + 'static,
    {
        let cancel = self.cancel.child_token();
        let task = tokio::spawn(build_fut(cancel.clone()));
        super::RunningToolStep {
            tool_call: call,
            tool,
            cancel,
            output_rx: None,
            task,
            remaining_calls,
        }
    }

    pub(super) async fn handle_background_task_action(
        &mut self,
        action: String,
        task_id: Option<String>,
    ) -> TurnStepOutcome {
        let op = match action.trim().to_ascii_lowercase().as_str() {
            "list" => Ok(crate::bg_tasks::BgTaskOp::List),
            "status" => task_id
                .filter(|s| !s.trim().is_empty())
                .map(crate::bg_tasks::BgTaskOp::Status)
                .ok_or_else(|| "task_id required for status".to_string()),
            "output" => task_id
                .filter(|s| !s.trim().is_empty())
                .map(crate::bg_tasks::BgTaskOp::Output)
                .ok_or_else(|| "task_id required for output".to_string()),
            "kill" => task_id
                .filter(|s| !s.trim().is_empty())
                .map(crate::bg_tasks::BgTaskOp::Kill)
                .ok_or_else(|| "task_id required for kill".to_string()),
            other => Err(format!("unknown background task action `{other}`")),
        };
        match op {
            Ok(op) => match self.bg_tasks.execute_op(op).await {
                Ok(message) => {
                    if self.emit(Event::BackgroundTaskReport { message }).await {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    }
                }
                Err(reason) => self.reject_command(reason).await,
            },
            Err(reason) => self.reject_command(reason).await,
        }
    }

    pub(super) async fn handle_mcp_action(&mut self, action: String) -> TurnStepOutcome {
        let trimmed = action.trim().to_ascii_lowercase();
        let message = match trimmed.as_str() {
            "" | "status" | "list" => self.mcp.lock().await.format_status(),
            "reload" | "reconnect" => {
                let mut mcp = self.mcp.lock().await;
                let report = mcp.reload(self.cancel.child_token()).await;
                self.mcp_tool_defs = mcp.dynamic_tool_definitions();
                report
            }
            other => {
                return self
                    .reject_command(format!(
                        "unknown MCP action `{other}` (expected `status` or `reload`)"
                    ))
                    .await;
            }
        };
        if self.emit(Event::Notice { message }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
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

pub(super) enum PreHookStatus {
    Proceed,
    Blocked(String),
    Cancelled,
    StopActor,
}

pub(super) enum HookTurnStatus {
    Completed,
    Cancelled,
    StopActor,
}

enum CancellableHookResult {
    Completed(HookRunOutcome),
    Cancelled,
    StopActor,
}
