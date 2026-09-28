use oops_proto::{
    BackgroundTaskAction, Command, Config, Event, HistoryItem, HookEvent, JournalPayload,
    McpAction, ReasoningEffort, TokenUsage, TurnFailureKind, TurnId,
};
use tokio_util::sync::CancellationToken;

use super::{
    ActiveTurn, RunningToolStep, SessionActor, StreamingStep, TurnContext, TurnPhase,
    TurnStepOutcome,
};
use crate::hooks::{HookPayload, HookRunOutcome};
use crate::journal::strip_provider_specific_signatures;
use crate::llm::{Message, ToolCallRequest};
use crate::tools::ToolOutcome;

#[derive(Clone, Copy)]
pub(super) enum BusyKind {
    Turn,
    Compacting,
    LocalShell,
}

impl SessionActor {
    pub(super) async fn handle_idle_command(&mut self, command: Command) -> TurnStepOutcome {
        match command {
            Command::SubmitPrompt { prompt } => {
                if prompt.trim().is_empty() {
                    return self
                        .reject_command("prompt must not be empty".to_string())
                        .await;
                }

                let turn_id = TurnId::generate();
                let outbound_prompt =
                    crate::mentions::expand_prompt_mentions(&self.workspace, &prompt).await;
                let mentions_expanded = outbound_prompt != prompt;

                // Persist raw prompt before emitting TurnStarted.
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::UserMessage {
                        turn_id: turn_id.clone(),
                        content: prompt.clone(),
                        mentions_expanded,
                    })
                    .await
                {
                    return self.reject_command(err.to_string()).await;
                }

                if !self
                    .emit(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return TurnStepOutcome::StopActor;
                }

                self.turn_baseline_context_tokens = Some(self.latest_context_tokens);
                let turn_messages = vec![Message::User {
                    content: outbound_prompt,
                }];
                let history_items = vec![HistoryItem::User {
                    content: prompt.clone(),
                }];
                let step = self.spawn_model_step(&turn_messages);
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx: TurnContext {
                        turn_id,
                        step_count: 1,
                        raw_prompt: prompt,
                        turn_messages,
                        history_items,
                        turn_usage: TokenUsage::default(),
                    },
                    phase: TurnPhase::Streaming(step),
                }))
            }
            Command::SwitchModel { model } => {
                let mut next_cfg = self.config.config.clone();
                if let Err(err) = next_cfg.switch_model(model) {
                    return self.reject_command(err.to_string()).await;
                }
                self.apply_config_switch(next_cfg).await
            }
            Command::SwitchProvider { provider, model } => {
                let mut next_cfg = self.config.config.clone();
                if let Err(err) = next_cfg.switch_provider(provider, model) {
                    return self.reject_command(err.to_string()).await;
                }
                self.apply_config_switch(next_cfg).await
            }
            Command::SwitchReasoningEffort { effort } => {
                self.apply_reasoning_effort_switch(effort).await
            }
            Command::SwitchPermissionMode { mode } => {
                self.permissions.set_mode(mode);
                self.config.config.permission_mode = mode;
                self.config.yolo = mode == oops_proto::PermissionMode::Bypass;
                if self.emit(Event::PermissionModeUpdated { mode }).await {
                    TurnStepOutcome::Finished
                } else {
                    TurnStepOutcome::StopActor
                }
            }
            Command::AddPermissionRule { bucket, rule } => {
                let trimmed = rule.trim().to_string();
                let trust_store =
                    crate::trust::resolve_session_trust_store(self.config.sessions_dir.as_deref());
                if let Err(err) = crate::permission::persist_project_permission_rule_with_trust(
                    self.workspace.root(),
                    bucket,
                    &trimmed,
                    trust_store.as_deref(),
                )
                .await
                {
                    return self.reject_command(err).await;
                }
                self.permissions.add_rule(bucket, &trimmed);
                self.config
                    .config
                    .permissions
                    .insert_unique(bucket, &trimmed);
                if !self
                    .emit(Event::PermissionRulesUpdated {
                        rules: self.config.config.permissions.clone(),
                    })
                    .await
                {
                    return TurnStepOutcome::StopActor;
                }
                if self
                    .emit(Event::Notice {
                        message: format!(
                            "Saved and activated `[permissions].{}` rule `{trimmed}`.",
                            bucket.as_str()
                        ),
                    })
                    .await
                {
                    TurnStepOutcome::Finished
                } else {
                    TurnStepOutcome::StopActor
                }
            }
            Command::Compact { focus } => match self.plan_compaction(focus.as_deref(), false) {
                Ok(plan) => {
                    if !self
                        .emit(Event::ContextCompactionStarted { auto: false })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                    TurnStepOutcome::StartCompaction(Box::new(self.spawn_compaction(plan)))
                }
                Err(reason) => self.reject_command(reason).await,
            },
            Command::RunLocalShell { command } => self.start_local_shell(command).await,
            Command::Rewind {
                target_turn_id,
                scope,
            } => self.handle_rewind(target_turn_id, scope).await,
            Command::BackgroundTaskAction { action } => {
                self.handle_background_task_action(action).await
            }
            Command::McpAction { action } => self.handle_mcp_action(action).await,
            Command::ResolveApproval { .. } | Command::CancelTurn => TurnStepOutcome::Finished,
        }
    }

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

    pub(super) async fn fail_turn(
        &mut self,
        turn_id: TurnId,
        kind: TurnFailureKind,
        reason: String,
    ) -> bool {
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
            kind,
            reason: emit_reason,
        })
        .await
    }

    pub(super) async fn emit_turn_failed_only(
        &mut self,
        turn_id: TurnId,
        kind: TurnFailureKind,
        reason: String,
    ) -> TurnStepOutcome {
        self.restore_pre_turn_context_tokens();
        if self
            .emit(Event::TurnFailed {
                turn_id,
                kind,
                reason,
            })
            .await
        {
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

    pub(super) async fn reject_busy_command(&self, kind: BusyKind, command: &Command) -> bool {
        let reason = match (kind, command) {
            (BusyKind::LocalShell, _) => "a local shell command is already running".to_string(),
            (
                BusyKind::Turn,
                Command::SubmitPrompt { .. }
                | Command::ResolveApproval { .. }
                | Command::CancelTurn,
            ) => "another turn is already in progress".to_string(),
            (
                BusyKind::Compacting,
                Command::Compact { .. } | Command::ResolveApproval { .. } | Command::CancelTurn,
            ) => "context compaction is already in progress".to_string(),
            (kind, cmd) => {
                let action = match cmd {
                    Command::SubmitPrompt { .. } => "submit prompt",
                    Command::RunLocalShell { .. } => "run local shell command",
                    Command::SwitchModel { .. } => "switch model",
                    Command::SwitchProvider { .. } => "switch provider",
                    Command::SwitchReasoningEffort { .. } => "change reasoning effort",
                    Command::SwitchPermissionMode { .. } => "change permission mode",
                    Command::AddPermissionRule { .. } => "update permission rules",
                    Command::Compact { .. } => "compact context",
                    Command::Rewind { .. } => "rewind session",
                    Command::BackgroundTaskAction { .. } => "run background task action",
                    Command::McpAction { .. } => "run MCP action",
                    Command::ResolveApproval { .. } | Command::CancelTurn => "process command",
                };
                let phase = match kind {
                    BusyKind::Turn => "a turn",
                    BusyKind::Compacting => "context compaction",
                    BusyKind::LocalShell => "a local shell command",
                };
                format!("cannot {action} while {phase} is in progress")
            }
        };
        self.emit(Event::CommandRejected { reason }).await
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
                            if !self.reject_busy_command(BusyKind::Turn, &other).await {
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
        action: BackgroundTaskAction,
    ) -> TurnStepOutcome {
        let op = match action {
            BackgroundTaskAction::List => Ok(crate::bg_tasks::BgTaskOp::List),
            BackgroundTaskAction::Status { task_id } => {
                let id = task_id.trim();
                if id.is_empty() {
                    Err("task_id required for status".to_string())
                } else {
                    Ok(crate::bg_tasks::BgTaskOp::Status(id.to_string()))
                }
            }
            BackgroundTaskAction::Output { task_id } => {
                let id = task_id.trim();
                if id.is_empty() {
                    Err("task_id required for output".to_string())
                } else {
                    Ok(crate::bg_tasks::BgTaskOp::Output(id.to_string()))
                }
            }
            BackgroundTaskAction::Kill { task_id } => {
                let id = task_id.trim();
                if id.is_empty() {
                    Err("task_id required for kill".to_string())
                } else {
                    Ok(crate::bg_tasks::BgTaskOp::Kill(id.to_string()))
                }
            }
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

    pub(super) async fn handle_mcp_action(&mut self, action: McpAction) -> TurnStepOutcome {
        let message = match action {
            McpAction::Status => self.mcp.lock().await.format_status(),
            McpAction::Reload => {
                let mut mcp = self.mcp.lock().await;
                let report = mcp.reload(self.cancel.child_token()).await;
                self.mcp_tool_defs = mcp.dynamic_tool_definitions();
                report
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
