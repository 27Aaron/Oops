use std::future::Future;
use std::sync::Arc;

use futures_util::future::join_all;
use oops_proto::{
    ApprovalDecision, Command, ContentBlock, Event, OopsError, StopReason, TokenUsage, TurnId,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::{ApprovalWaitResult, CompactionOutcome, PendingToolCall, SessionActor};
use crate::compact::summarize_messages;
use crate::permission::{PermissionOutcome, PermissionRequest};
use crate::tools::{ToolContext, ToolOutput};

impl SessionActor {
    pub(super) async fn execute_tool_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        let all_read_only = tool_calls.len() > 1
            && tool_calls.iter().all(|c| {
                self.config.tools.is_concurrent_safe(&c.name)
                    && matches!(
                        self.policy.evaluate(&PermissionRequest {
                            tool_use_id: c.id.clone(),
                            tool_name: c.name.clone(),
                            input_json: c.input_json.clone(),
                        }),
                        PermissionOutcome::Allow
                    )
            });

        if all_read_only {
            self.execute_read_only_batch(tool_calls, cancelled, pending_steer)
                .await
        } else {
            self.execute_sequential_batch(tool_calls, cancelled, pending_steer)
                .await
        }
    }

    async fn execute_read_only_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        if !self.drain_pending_commands(cancelled, pending_steer).await || self.event_tx.is_closed()
        {
            self.abort_on_closed_events(None, cancelled);
        }

        let mut result_blocks = Vec::with_capacity(tool_calls.len() + 1);
        if *cancelled {
            self.fill_skipped_tools(tool_calls, "cancelled by user", &mut result_blocks)
                .await;
            return result_blocks;
        }
        if pending_steer.is_some() {
            if !self
                .fill_skipped_tools(
                    tool_calls,
                    "skipped due to user steering",
                    &mut result_blocks,
                )
                .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
            return result_blocks;
        }

        let batch_cancel = CancellationToken::new();
        let batch_fut = join_all(tool_calls.iter().map(|call| {
            let tool = self.config.tools.get(&call.name).cloned();
            let ctx = ToolContext {
                workspace: self.config.workspace.clone(),
                cancel: batch_cancel.clone(),
            };
            async move {
                match tool {
                    Some(t) => t.execute(&call.input_json, &ctx).await,
                    None => Ok(ToolOutput::err(format!("unknown tool `{}`", call.name))),
                }
            }
        }));

        let batch_results = self
            .poll_cancellable(batch_fut, &batch_cancel, cancelled, Some(pending_steer))
            .await;

        for (call, res) in tool_calls.iter().zip(batch_results) {
            let out = match res {
                Ok(o) => o,
                Err(OopsError::Cancelled) => {
                    *cancelled = true;
                    ToolOutput::err("cancelled by user")
                }
                Err(err) => ToolOutput::err(err.to_string()),
            };
            result_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: out.content.clone(),
                is_error: out.is_error,
            });
            if !self.event_closed
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: out.content,
                        is_error: out.is_error,
                    })
                    .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
            for event in out.events {
                if !self.event_closed && !self.send_event(event).await {
                    self.abort_on_closed_events(None, cancelled);
                }
            }
        }
        result_blocks
    }

    async fn execute_sequential_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        let mut result_blocks = Vec::with_capacity(tool_calls.len() + 1);
        for (idx, call) in tool_calls.iter().enumerate() {
            if !self.drain_pending_commands(cancelled, pending_steer).await
                || self.event_tx.is_closed()
            {
                self.abort_on_closed_events(None, cancelled);
            }

            if *cancelled {
                self.fill_skipped_tools(
                    &tool_calls[idx..],
                    "cancelled by user",
                    &mut result_blocks,
                )
                .await;
                break;
            }

            if pending_steer.is_some() {
                if !self
                    .fill_skipped_tools(
                        &tool_calls[idx..],
                        "skipped due to user steering",
                        &mut result_blocks,
                    )
                    .await
                {
                    self.abort_on_closed_events(None, cancelled);
                }
                break;
            }

            let perm_req = PermissionRequest {
                tool_use_id: call.id.clone(),
                tool_name: call.name.clone(),
                input_json: call.input_json.clone(),
            };
            let approved_to_run = match self.policy.evaluate_async(&perm_req).await {
                PermissionOutcome::Allow => Ok(()),
                PermissionOutcome::Deny(reason) => Err(format!("permission denied: {reason}")),
                PermissionOutcome::NeedApproval(preview) => {
                    if !self
                        .send_event(Event::ApprovalRequired {
                            tool_use_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            preview,
                        })
                        .await
                    {
                        self.abort_on_closed_events(None, cancelled);
                        self.fill_skipped_tools(
                            &tool_calls[idx..],
                            "cancelled by user",
                            &mut result_blocks,
                        )
                        .await;
                        break;
                    }
                    match self.wait_for_approval(&perm_req, pending_steer).await {
                        ApprovalWaitResult::Approved => Ok(()),
                        ApprovalWaitResult::Denied(reason) => Err(reason),
                        ApprovalWaitResult::Cancelled => {
                            *cancelled = true;
                            self.fill_skipped_tools(
                                &tool_calls[idx..],
                                "cancelled by user",
                                &mut result_blocks,
                            )
                            .await;
                            break;
                        }
                        ApprovalWaitResult::Steered => {
                            if !self
                                .fill_skipped_tools(
                                    &tool_calls[idx..],
                                    "skipped due to user steering",
                                    &mut result_blocks,
                                )
                                .await
                            {
                                self.abort_on_closed_events(None, cancelled);
                            }
                            break;
                        }
                    }
                }
            };

            let tool_output = match approved_to_run {
                Err(reason) => ToolOutput::err(reason),
                Ok(()) => match self.config.tools.get(&call.name).cloned() {
                    None => ToolOutput::err(format!("unknown tool `{}`", call.name)),
                    Some(tool) => {
                        let tool_cancel = CancellationToken::new();
                        let ctx = ToolContext {
                            workspace: self.config.workspace.clone(),
                            cancel: tool_cancel.clone(),
                        };
                        let input_json = call.input_json.clone();
                        let exec_res = self
                            .poll_cancellable(
                                async move { tool.execute(&input_json, &ctx).await },
                                &tool_cancel,
                                cancelled,
                                Some(pending_steer),
                            )
                            .await;

                        match exec_res {
                            Ok(out) => out,
                            Err(OopsError::Cancelled) => {
                                *cancelled = true;
                                self.fill_skipped_tools(
                                    &tool_calls[idx..],
                                    "cancelled by user",
                                    &mut result_blocks,
                                )
                                .await;
                                break;
                            }
                            Err(err) => ToolOutput::err(err.to_string()),
                        }
                    }
                },
            };

            result_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: tool_output.content.clone(),
                is_error: tool_output.is_error,
            });
            if !self.event_closed
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: tool_output.content,
                        is_error: tool_output.is_error,
                    })
                    .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
            for event in tool_output.events {
                if !self.event_closed && !self.send_event(event).await {
                    self.abort_on_closed_events(None, cancelled);
                }
            }
        }
        result_blocks
    }

    pub(super) async fn poll_cancellable<F, T>(
        &mut self,
        fut: F,
        cancel: &CancellationToken,
        cancelled: &mut bool,
        mut pending_steer: Option<&mut Option<String>>,
    ) -> T
    where
        F: Future<Output = T>,
    {
        tokio::pin!(fut);
        loop {
            tokio::select! {
                res = &mut fut => return res,
                _ = self.event_tx.closed(), if !self.event_closed => {
                    self.event_closed = true;
                    self.shutdown = true;
                    *cancelled = true;
                    cancel.cancel();
                }
                next_cmd = self.cmd_rx.recv(), if !self.cmd_closed => {
                    self.handle_active_command(
                        next_cmd,
                        Some(cancel),
                        cancelled,
                        pending_steer.as_deref_mut(),
                    )
                    .await;
                }
            }
        }
    }

    async fn handle_active_command(
        &mut self,
        next_cmd: Option<Command>,
        cancel: Option<&CancellationToken>,
        cancelled: &mut bool,
        pending_steer: Option<&mut Option<String>>,
    ) -> bool {
        match next_cmd {
            Some(Command::Cancel) => {
                *cancelled = true;
                if let Some(token) = cancel {
                    token.cancel();
                }
            }
            Some(Command::Steer { text }) => {
                if self.draining {
                    if !self.warn_draining_input().await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else if text.trim().is_empty() {
                    if !self.emit_warning("ignoring empty input").await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else if let Some(slot) = pending_steer {
                    append_steer(slot, text);
                } else {
                    self.follow_ups.push_back(text);
                }
            }
            Some(Command::FollowUp { text }) | Some(Command::Prompt { text }) => {
                if self.draining {
                    if !self.warn_draining_input().await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else if text.trim().is_empty() {
                    if !self.emit_warning("ignoring empty input").await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else {
                    self.follow_ups.push_back(text);
                }
            }
            Some(Command::SetPermissionMode { mode }) => {
                self.policy.set_mode(mode);
            }
            Some(Command::Drain) => {
                self.draining = true;
            }
            Some(Command::Shutdown) => {
                self.shutdown = true;
                *cancelled = true;
                if let Some(token) = cancel {
                    token.cancel();
                }
            }
            None => {
                self.cmd_closed = true;
                self.shutdown = true;
                *cancelled = true;
                if let Some(token) = cancel {
                    token.cancel();
                }
            }
            Some(
                cmd @ (Command::ApproveTool { .. }
                | Command::Compact
                | Command::Tree
                | Command::Fork { .. }),
            ) => {
                if let Some(msg) = active_turn_ignored_warning(&cmd)
                    && !self.emit_warning(msg).await
                {
                    self.abort_on_closed_events(cancel, cancelled);
                    return false;
                }
            }
        }
        true
    }

    pub(super) fn abort_on_closed_events(
        &mut self,
        cancel: Option<&CancellationToken>,
        cancelled: &mut bool,
    ) {
        self.event_closed = true;
        self.shutdown = true;
        *cancelled = true;
        if let Some(token) = cancel {
            token.cancel();
        }
    }

    async fn warn_draining_input(&self) -> bool {
        self.emit_warning("session is draining; ignoring new input")
            .await
    }

    async fn drain_pending_commands(
        &mut self,
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> bool {
        if self.cmd_closed {
            self.shutdown = true;
            *cancelled = true;
            return !self.event_tx.is_closed();
        }
        loop {
            match self.cmd_rx.try_recv() {
                Ok(cmd) => {
                    if !self
                        .handle_active_command(Some(cmd), None, cancelled, Some(pending_steer))
                        .await
                    {
                        return false;
                    }
                }
                Err(mpsc::error::TryRecvError::Empty) => break,
                Err(mpsc::error::TryRecvError::Disconnected) => {
                    self.cmd_closed = true;
                    self.shutdown = true;
                    *cancelled = true;
                    break;
                }
            }
        }
        !self.event_tx.is_closed()
    }

    async fn wait_for_approval(
        &mut self,
        request: &PermissionRequest,
        pending_steer: &mut Option<String>,
    ) -> ApprovalWaitResult {
        if self.cmd_closed || self.event_tx.is_closed() {
            self.shutdown = true;
            return ApprovalWaitResult::Cancelled;
        }
        loop {
            let next_cmd = tokio::select! {
                _ = self.event_tx.closed() => {
                    self.event_closed = true;
                    self.shutdown = true;
                    return ApprovalWaitResult::Cancelled;
                }
                cmd = self.cmd_rx.recv() => cmd,
            };
            let Some(cmd) = next_cmd else {
                self.cmd_closed = true;
                self.shutdown = true;
                return ApprovalWaitResult::Cancelled;
            };
            match cmd {
                Command::ApproveTool {
                    tool_use_id,
                    decision,
                } if tool_use_id == request.tool_use_id => match decision {
                    ApprovalDecision::AllowOnce => return ApprovalWaitResult::Approved,
                    ApprovalDecision::AllowSession => {
                        self.policy.allow_for_session(&request.tool_name);
                        return ApprovalWaitResult::Approved;
                    }
                    ApprovalDecision::Deny { reason } => {
                        let msg = match reason.filter(|r| !r.trim().is_empty()) {
                            Some(r) => format!("permission denied by user: {r}"),
                            None => "permission denied by user".to_owned(),
                        };
                        return ApprovalWaitResult::Denied(msg);
                    }
                },
                Command::SetPermissionMode { mode } => {
                    self.policy.set_mode(mode);
                    if matches!(
                        self.policy.evaluate_async(request).await,
                        PermissionOutcome::Allow
                    ) {
                        return ApprovalWaitResult::Approved;
                    }
                }
                Command::Cancel => return ApprovalWaitResult::Cancelled,
                Command::Steer { text } => {
                    if self.draining {
                        if !self.warn_draining_input().await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else if text.trim().is_empty() {
                        if !self.emit_warning("ignoring empty input").await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else {
                        append_steer(pending_steer, text);
                        return ApprovalWaitResult::Steered;
                    }
                }
                Command::FollowUp { text } | Command::Prompt { text } => {
                    if self.draining {
                        if !self.warn_draining_input().await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else if text.trim().is_empty() {
                        if !self.emit_warning("ignoring empty input").await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else {
                        self.follow_ups.push_back(text);
                    }
                }
                Command::Drain => {
                    self.draining = true;
                }
                Command::Shutdown => {
                    self.shutdown = true;
                    return ApprovalWaitResult::Cancelled;
                }
                cmd @ (Command::ApproveTool { .. }
                | Command::Compact
                | Command::Tree
                | Command::Fork { .. }) => {
                    if let Some(msg) = active_turn_ignored_warning(&cmd)
                        && !self.emit_warning(msg).await
                    {
                        self.event_closed = true;
                        self.shutdown = true;
                        return ApprovalWaitResult::Cancelled;
                    }
                }
            }
        }
    }

    pub(super) async fn maybe_auto_compact(
        &mut self,
        turn_id: &TurnId,
        turn_usage: TokenUsage,
        close_trailing_on_cancel: bool,
        pending_steer: &mut Option<String>,
    ) -> Option<bool> {
        if !self
            .timeline
            .should_auto_compact(self.config.context_window)
        {
            return None;
        }
        match self.run_compaction(false, Some(pending_steer)).await {
            Ok(CompactionOutcome::Completed) => None,
            Ok(CompactionOutcome::Cancelled) => {
                if close_trailing_on_cancel {
                    let _ = self
                        .timeline
                        .close_trailing_user("[turn cancelled by user]");
                }
                self.follow_ups.clear();
                let _ = pending_steer.take();
                if !self
                    .send_event(Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: StopReason::Cancelled,
                        usage: turn_usage,
                    })
                    .await
                {
                    return Some(true);
                }
                Some(self.shutdown || self.cmd_closed)
            }
            Ok(CompactionOutcome::Shutdown) => {
                if close_trailing_on_cancel {
                    let _ = self
                        .timeline
                        .close_trailing_user("[turn cancelled by user]");
                }
                self.follow_ups.clear();
                let _ = pending_steer.take();
                if !self.event_tx.is_closed() {
                    let _ = self
                        .send_event(Event::TurnCompleted {
                            turn_id: turn_id.clone(),
                            stop_reason: StopReason::Cancelled,
                            usage: turn_usage,
                        })
                        .await;
                }
                Some(true)
            }
            Err(err) => {
                if !self
                    .emit_warning(format!("auto compaction failed: {err}"))
                    .await
                {
                    if close_trailing_on_cancel {
                        let _ = self
                            .timeline
                            .close_trailing_user("[turn interrupted: client disconnected]");
                    }
                    return Some(true);
                }
                None
            }
        }
    }

    pub(super) async fn run_compaction(
        &mut self,
        emit_noop: bool,
        pending_steer: Option<&mut Option<String>>,
    ) -> Result<CompactionOutcome, OopsError> {
        if self.event_tx.is_closed() {
            return Ok(CompactionOutcome::Shutdown);
        }
        self.timeline.repair_unclosed_turn()?;
        let Some(split) = self
            .timeline
            .select_compaction_split(self.config.keep_recent_tokens)
        else {
            if emit_noop
                && !self
                    .send_event(Event::Compacted {
                        entry_id: None,
                        summary: "nothing to compact yet".into(),
                        kept_messages: self.timeline.messages().len(),
                    })
                    .await
            {
                return Ok(CompactionOutcome::Shutdown);
            }
            return Ok(CompactionOutcome::Completed);
        };

        let cancel = CancellationToken::new();
        let mut cancelled = false;
        let provider = Arc::clone(&self.provider);
        let prefix = self.timeline.messages()[..split].to_vec();
        let event_tx = self.event_tx.clone();
        let cancel_for_sum = cancel.clone();

        let sum_res = self
            .poll_cancellable(
                async move { summarize_messages(&provider, &prefix, &event_tx, cancel_for_sum).await },
                &cancel,
                &mut cancelled,
                pending_steer,
            )
            .await;

        let summary = match sum_res {
            Ok(_) if self.shutdown => return Ok(CompactionOutcome::Shutdown),
            Ok(_) if cancelled => return Ok(CompactionOutcome::Cancelled),
            Ok(summary) => summary,
            Err(OopsError::Cancelled) => {
                return Ok(if self.shutdown {
                    CompactionOutcome::Shutdown
                } else {
                    CompactionOutcome::Cancelled
                });
            }
            Err(err) => {
                if self.shutdown {
                    return Ok(CompactionOutcome::Shutdown);
                }
                return Err(err);
            }
        };

        let compacted = self.timeline.commit_compaction(split, &summary)?;

        if !self
            .send_event(Event::Compacted {
                entry_id: compacted.entry_id,
                summary,
                kept_messages: compacted.kept_messages,
            })
            .await
        {
            return Ok(CompactionOutcome::Shutdown);
        }
        Ok(CompactionOutcome::Completed)
    }

    async fn fill_skipped_tools(
        &mut self,
        calls: &[PendingToolCall],
        reason: &str,
        out_blocks: &mut Vec<ContentBlock>,
    ) -> bool {
        let mut all_sent = !self.event_closed && !self.event_tx.is_closed();
        for call in calls {
            out_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: reason.to_owned(),
                is_error: true,
            });
            if all_sent
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: reason.to_owned(),
                        is_error: true,
                    })
                    .await
            {
                self.event_closed = true;
                all_sent = false;
            }
        }
        all_sent
    }

    pub(super) async fn send_event(&self, event: Event) -> bool {
        self.event_tx.send(event).await.is_ok()
    }

    pub(super) async fn emit_error(&self, err: &OopsError) -> bool {
        self.send_event(Event::Error {
            code: err.code(),
            message: err.to_string(),
            retryable: err.is_retryable(),
        })
        .await
    }

    pub(super) async fn emit_warning(&self, message: impl Into<String>) -> bool {
        self.send_event(Event::Warning {
            message: message.into(),
        })
        .await
    }
}

fn append_steer(pending_steer: &mut Option<String>, text: String) {
    match pending_steer {
        Some(existing) => {
            if !existing.is_empty() && !text.is_empty() {
                existing.push('\n');
            }
            existing.push_str(&text);
        }
        None => *pending_steer = Some(text),
    }
}

fn active_turn_ignored_warning(cmd: &Command) -> Option<&'static str> {
    match cmd {
        Command::Compact => Some("cannot run compact while a turn is active"),
        Command::Tree => Some("cannot list session tree while a turn is active"),
        Command::Fork { .. } => Some("cannot fork branch while a turn is active"),
        Command::ApproveTool { .. } => {
            Some("ignored approval command: no matching pending approval")
        }
        _ => None,
    }
}
