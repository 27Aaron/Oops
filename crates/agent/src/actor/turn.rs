use std::collections::VecDeque;
use std::sync::Arc;

use oops_proto::{Event, HistoryItem, JournalPayload, RecordedToolCall, ThinkingBlock, ToolKind};
use tokio::sync::mpsc;

use super::batch::{BatchSlotResult, ReadOnlySlot, RunningToolBatch};
use super::helpers::{HookTurnStatus, PreHookStatus};
use super::{
    ActiveTurn, AdmitOutcome, PROVIDER_CHANNEL_CAPACITY, RunningToolStep, SessionActor,
    StreamingStep, TOOL_OUTPUT_CHANNEL_CAPACITY, ToolRecordOutcome, TurnContext, TurnPhase,
    TurnStepOutcome,
};
use crate::journal::CompletedTurn;
use crate::llm::{CompletionRequest, Message, ToolCallRequest};
use crate::permission::PermissionCheck;
use crate::tools::{self, PendingAction, PreparedCommand, PreparedTool, ToolOutcome};

fn is_batchable_tool(call: &ToolCallRequest) -> bool {
    match call.name.as_str() {
        "read" | "ls" | "glob" | "grep" => true,
        "subagent" => crate::subagent::is_isolated_or_readonly_subagent(&call.arguments_json),
        _ => false,
    }
}

fn extract_tool_path_arg(arguments_json: &str) -> Option<String> {
    #[derive(serde::Deserialize)]
    struct PathArg {
        path: Option<String>,
    }
    serde_json::from_str::<PathArg>(arguments_json)
        .ok()
        .and_then(|arg| arg.path)
        .filter(|p| !p.trim().is_empty())
}

impl SessionActor {
    pub(super) async fn finish_streaming_step(
        &mut self,
        mut ctx: TurnContext,
        step: StreamingStep,
    ) -> TurnStepOutcome {
        match step.task.await {
            Ok(Ok(())) => {
                let recorded_calls: Vec<RecordedToolCall> = step
                    .tool_calls
                    .iter()
                    .map(|tc| RecordedToolCall {
                        id: tc.id.clone(),
                        name: tc.name.clone(),
                        arguments_json: tc.arguments_json.clone(),
                    })
                    .collect();

                let thinking_blocks = if !step.thinking_blocks.is_empty() {
                    step.thinking_blocks
                } else if !step.thinking_buf.is_empty() {
                    vec![ThinkingBlock::Thinking {
                        text: step.thinking_buf,
                        signature: None,
                    }]
                } else {
                    Vec::new()
                };

                if let Err(err) = self
                    .journal
                    .append(JournalPayload::AssistantMessage {
                        turn_id: ctx.turn_id.clone(),
                        content: step.text_buf.clone(),
                        thinking_blocks: thinking_blocks.clone(),
                        tool_calls: recorded_calls,
                    })
                    .await
                {
                    return self
                        .emit_turn_failed_only(ctx.turn_id, err.to_string())
                        .await;
                }

                for block in &thinking_blocks {
                    if let ThinkingBlock::Thinking { text, .. } = block
                        && !text.is_empty()
                    {
                        ctx.history_items.push(HistoryItem::Thinking {
                            content: text.clone(),
                        });
                    }
                }
                if !step.text_buf.is_empty() {
                    ctx.history_items.push(HistoryItem::Assistant {
                        content: step.text_buf.clone(),
                    });
                }

                ctx.turn_messages.push(Message::Assistant {
                    content: step.text_buf,
                    thinking_blocks,
                    tool_calls: step.tool_calls.clone(),
                });

                if step.tool_calls.is_empty() {
                    if let Err(err) = self
                        .journal
                        .append(JournalPayload::TurnCompleted {
                            turn_id: ctx.turn_id.clone(),
                            usage: (!ctx.turn_usage.is_empty()).then_some(ctx.turn_usage),
                        })
                        .await
                    {
                        return self
                            .emit_turn_failed_only(ctx.turn_id, err.to_string())
                            .await;
                    }
                    self.register_completed_turn_checkpoint(&ctx.turn_id, &ctx.raw_prompt)
                        .await;
                    self.active_turns.push(CompletedTurn {
                        turn_id: ctx.turn_id.clone(),
                        messages: ctx.turn_messages,
                        history_items: ctx.history_items,
                    });
                    self.turn_baseline_context_tokens = None;
                    let compaction_plan = if self.should_auto_compact() {
                        self.plan_compaction(None, true).ok()
                    } else {
                        None
                    };
                    let auto_compacting = compaction_plan.is_some();
                    match self.run_stop_hooks().await {
                        HookTurnStatus::Completed | HookTurnStatus::Cancelled => {}
                        HookTurnStatus::StopActor => return TurnStepOutcome::StopActor,
                    }
                    if !self
                        .emit(Event::TurnCompleted {
                            turn_id: ctx.turn_id,
                            auto_compacting,
                        })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                    if let Some(plan) = compaction_plan {
                        if !self
                            .emit(Event::ContextCompactionStarted { auto: true })
                            .await
                        {
                            return TurnStepOutcome::StopActor;
                        }
                        let compact_step = self.spawn_compaction(plan);
                        return TurnStepOutcome::StartCompaction(Box::new(compact_step));
                    }
                    return TurnStepOutcome::Finished;
                }

                let queue = VecDeque::from(step.tool_calls);
                self.process_tool_queue(ctx, queue).await
            }
            Ok(Err(err)) => {
                if self.fail_turn(ctx.turn_id, err.to_string()).await {
                    TurnStepOutcome::Finished
                } else {
                    TurnStepOutcome::StopActor
                }
            }
            Err(_) => {
                if self
                    .fail_turn(
                        ctx.turn_id,
                        "provider task terminated unexpectedly".to_string(),
                    )
                    .await
                {
                    TurnStepOutcome::Finished
                } else {
                    TurnStepOutcome::StopActor
                }
            }
        }
    }

    pub(super) fn spawn_command_step(
        &self,
        tool_call: ToolCallRequest,
        command: PreparedCommand,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> RunningToolStep {
        let tool_cancel = self.cancel.child_token();
        let task_cancel = tool_cancel.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let (output_tx, output_rx) = mpsc::channel(TOOL_OUTPUT_CHANNEL_CAPACITY);
        let task = tokio::spawn(async move {
            tools::execute_command(workspace_root, command, output_tx, task_cancel).await
        });

        RunningToolStep {
            tool_call,
            tool: oops_proto::ToolKind::Bash,
            cancel: tool_cancel,
            output_rx: Some(output_rx),
            task,
            remaining_calls,
        }
    }

    pub(super) async fn abort_readonly_batch(batch: RunningToolBatch) -> Vec<BatchSlotResult> {
        batch.cancel.cancel();
        batch.task.await.unwrap_or_default()
    }

    pub(super) async fn cancel_readonly_batch(
        &mut self,
        mut ctx: TurnContext,
        batch: RunningToolBatch,
    ) -> bool {
        let outcomes = Self::abort_readonly_batch(batch).await;
        let mut journal_err = None;
        for result in outcomes {
            match self
                .record_and_emit_tool_result_inner(
                    &mut ctx,
                    &result.call,
                    result.tool,
                    result.outcome,
                    false,
                )
                .await
            {
                ToolRecordOutcome::Recorded | ToolRecordOutcome::Cancelled => {}
                ToolRecordOutcome::JournalFailed(err) => {
                    journal_err = Some(err);
                    break;
                }
                ToolRecordOutcome::ChannelClosed => return false,
            }
        }
        let reason = match journal_err {
            Some(err) => format!("turn cancelled (failed to persist tool result: {err})"),
            None => "turn cancelled".to_string(),
        };
        self.fail_turn(ctx.turn_id, reason).await
    }

    pub(super) async fn finish_readonly_batch(
        &mut self,
        mut ctx: TurnContext,
        results: Vec<BatchSlotResult>,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        for result in results {
            match self
                .record_and_emit_tool_result_inner(
                    &mut ctx,
                    &result.call,
                    result.tool,
                    result.outcome,
                    result.executed,
                )
                .await
            {
                ToolRecordOutcome::Recorded => {}
                ToolRecordOutcome::Cancelled => {
                    return if self
                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                        .await
                    {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    };
                }
                ToolRecordOutcome::JournalFailed(err) => {
                    return self
                        .emit_turn_failed_only(ctx.turn_id, err.to_string())
                        .await;
                }
                ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
            }
        }
        self.process_tool_queue(ctx, remaining_calls).await
    }

    pub(super) async fn process_tool_queue(
        &mut self,
        mut ctx: TurnContext,
        mut queue: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        let max_steps = self.config.config.max_tool_steps;
        if ctx.step_count >= max_steps {
            let reason = format!("exceeded maximum tool steps per turn ({max_steps})");
            return if self.fail_turn(ctx.turn_id, reason).await {
                TurnStepOutcome::Finished
            } else {
                TurnStepOutcome::StopActor
            };
        }

        while let Some(front) = queue.front() {
            if is_batchable_tool(front) {
                let mut batch_calls = Vec::new();
                while queue.front().is_some_and(is_batchable_tool) {
                    if let Some(call) = queue.pop_front() {
                        batch_calls.push(call);
                    }
                }

                let mut slots = Vec::with_capacity(batch_calls.len());
                let mut has_async_work = false;
                let mut deferred_call: Option<(ToolCallRequest, PendingAction)> = None;
                let mut batch_iter = batch_calls.into_iter();
                while let Some(call) = batch_iter.next() {
                    match tools::prepare_tool_call(
                        &self.workspace,
                        &self.config.config,
                        &call.name,
                        &call.arguments_json,
                    )
                    .await
                    {
                        PreparedTool::Immediate {
                            tool,
                            summary,
                            outcome,
                        } => {
                            if !self
                                .emit(Event::ToolCallStarted {
                                    turn_id: ctx.turn_id.clone(),
                                    tool_call_id: call.id.clone(),
                                    tool,
                                    summary,
                                })
                                .await
                            {
                                return TurnStepOutcome::StopActor;
                            }
                            slots.push(ReadOnlySlot::Immediate {
                                call,
                                tool,
                                outcome,
                            });
                        }
                        PreparedTool::Read(read) => {
                            match self
                                .run_pre_tool_hooks(&call, Some(read.target_display()))
                                .await
                            {
                                PreHookStatus::Blocked(reason) => {
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool: ToolKind::Read,
                                        outcome: ToolOutcome {
                                            ok: false,
                                            output: format!(
                                                "blocked by PreToolUse hook ({}): {reason}",
                                                read.summary()
                                            ),
                                        },
                                    });
                                    continue;
                                }
                                PreHookStatus::Proceed => {}
                                PreHookStatus::Cancelled => {
                                    return if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    };
                                }
                                PreHookStatus::StopActor => return TurnStepOutcome::StopActor,
                            }
                            match self
                                .permissions
                                .check(ToolKind::Read, Some(read.target_display()))
                            {
                                PermissionCheck::Allowed => {
                                    if !self
                                        .emit(Event::ToolCallStarted {
                                            turn_id: ctx.turn_id.clone(),
                                            tool_call_id: call.id.clone(),
                                            tool: ToolKind::Read,
                                            summary: read.summary().to_string(),
                                        })
                                        .await
                                    {
                                        return TurnStepOutcome::StopActor;
                                    }
                                    has_async_work = true;
                                    slots.push(ReadOnlySlot::Read { call, task: read });
                                }
                                PermissionCheck::Denied(reason) => {
                                    let output = format!("blocked {}: {reason}", read.summary());
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool: ToolKind::Read,
                                        outcome: ToolOutcome { ok: false, output },
                                    });
                                }
                                PermissionCheck::NeedsApproval => {
                                    let rest: Vec<ToolCallRequest> = batch_iter.collect();
                                    for pending_call in rest.into_iter().rev() {
                                        queue.push_front(pending_call);
                                    }
                                    if slots.is_empty() {
                                        deferred_call = Some((call, PendingAction::Read(read)));
                                    } else {
                                        queue.push_front(call);
                                    }
                                    break;
                                }
                            }
                        }
                        PreparedTool::Search(search) => {
                            let tool = search.tool();
                            match self
                                .run_pre_tool_hooks(&call, Some(search.target_display()))
                                .await
                            {
                                PreHookStatus::Blocked(reason) => {
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool,
                                        outcome: ToolOutcome {
                                            ok: false,
                                            output: format!(
                                                "blocked by PreToolUse hook ({}): {reason}",
                                                search.summary()
                                            ),
                                        },
                                    });
                                    continue;
                                }
                                PreHookStatus::Proceed => {}
                                PreHookStatus::Cancelled => {
                                    return if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    };
                                }
                                PreHookStatus::StopActor => return TurnStepOutcome::StopActor,
                            }
                            match self.permissions.check(tool, Some(search.target_display())) {
                                PermissionCheck::Allowed => {
                                    if !self
                                        .emit(Event::ToolCallStarted {
                                            turn_id: ctx.turn_id.clone(),
                                            tool_call_id: call.id.clone(),
                                            tool,
                                            summary: search.summary().to_string(),
                                        })
                                        .await
                                    {
                                        return TurnStepOutcome::StopActor;
                                    }
                                    has_async_work = true;
                                    slots.push(ReadOnlySlot::Search { call, task: search });
                                }
                                PermissionCheck::Denied(reason) => {
                                    let output = format!("blocked {}: {reason}", search.summary());
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool,
                                        outcome: ToolOutcome { ok: false, output },
                                    });
                                }
                                PermissionCheck::NeedsApproval => {
                                    let rest: Vec<ToolCallRequest> = batch_iter.collect();
                                    for pending_call in rest.into_iter().rev() {
                                        queue.push_front(pending_call);
                                    }
                                    if slots.is_empty() {
                                        deferred_call = Some((call, PendingAction::Search(search)));
                                    } else {
                                        queue.push_front(call);
                                    }
                                    break;
                                }
                            }
                        }
                        PreparedTool::Subagent(sub) => {
                            match self
                                .run_pre_tool_hooks(&call, Some(sub.role.as_str()))
                                .await
                            {
                                PreHookStatus::Blocked(reason) => {
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool: ToolKind::Subagent,
                                        outcome: ToolOutcome {
                                            ok: false,
                                            output: format!(
                                                "blocked by PreToolUse hook ({}): {reason}",
                                                sub.summary
                                            ),
                                        },
                                    });
                                    continue;
                                }
                                PreHookStatus::Proceed => {}
                                PreHookStatus::Cancelled => {
                                    return if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    };
                                }
                                PreHookStatus::StopActor => return TurnStepOutcome::StopActor,
                            }
                            match self
                                .permissions
                                .check(ToolKind::Subagent, Some(sub.role.as_str()))
                            {
                                PermissionCheck::Allowed => {
                                    if !self
                                        .emit(Event::ToolCallStarted {
                                            turn_id: ctx.turn_id.clone(),
                                            tool_call_id: call.id.clone(),
                                            tool: ToolKind::Subagent,
                                            summary: sub.summary.clone(),
                                        })
                                        .await
                                    {
                                        return TurnStepOutcome::StopActor;
                                    }
                                    has_async_work = true;
                                    slots.push(ReadOnlySlot::Subagent { call, task: sub });
                                }
                                PermissionCheck::Denied(reason) => {
                                    let output = format!("blocked {}: {reason}", sub.summary);
                                    slots.push(ReadOnlySlot::Immediate {
                                        call,
                                        tool: ToolKind::Subagent,
                                        outcome: ToolOutcome { ok: false, output },
                                    });
                                }
                                PermissionCheck::NeedsApproval => {
                                    let rest: Vec<ToolCallRequest> = batch_iter.collect();
                                    for pending_call in rest.into_iter().rev() {
                                        queue.push_front(pending_call);
                                    }
                                    if slots.is_empty() {
                                        deferred_call = Some((call, PendingAction::Subagent(sub)));
                                    } else {
                                        queue.push_front(call);
                                    }
                                    break;
                                }
                            }
                        }
                        PreparedTool::Mutation(_)
                        | PreparedTool::Command(_)
                        | PreparedTool::Web(_)
                        | PreparedTool::TodoUpdate(_)
                        | PreparedTool::BackgroundTaskOp(_) => {
                            unreachable!(
                                "read-only tools never prepare mutations, commands, todo updates, or bg ops"
                            )
                        }
                    }
                }

                if let Some((call, action)) = deferred_call {
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                            continue;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }

                if !has_async_work {
                    for slot in slots {
                        if let ReadOnlySlot::Immediate {
                            call,
                            tool,
                            outcome,
                        } = slot
                        {
                            match self
                                .record_and_emit_tool_result_inner(
                                    &mut ctx, &call, tool, outcome, false,
                                )
                                .await
                            {
                                ToolRecordOutcome::Recorded => {}
                                ToolRecordOutcome::Cancelled => {
                                    return if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    };
                                }
                                ToolRecordOutcome::JournalFailed(err) => {
                                    return self
                                        .emit_turn_failed_only(ctx.turn_id, err.to_string())
                                        .await;
                                }
                                ToolRecordOutcome::ChannelClosed => {
                                    return TurnStepOutcome::StopActor;
                                }
                            }
                        }
                    }
                    continue;
                }

                let running = self.spawn_readonly_batch(slots, queue);
                return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningToolBatch(running),
                }));
            }

            let Some(call) = queue.pop_front() else {
                break;
            };
            let mcp_info = self.mcp.lock().await.lookup_tool(&call.name).cloned();
            if let Some(mcp_info) = mcp_info {
                let action = PendingAction::Mcp {
                    full_name: mcp_info.full_name.clone(),
                    arguments_json: call.arguments_json.clone(),
                    summary: format!("mcp: {}", mcp_info.full_name),
                };
                match self.admit_action(ctx, call, action, queue).await {
                    AdmitOutcome::ContinueLoop {
                        ctx: next_ctx,
                        remaining,
                    } => {
                        ctx = next_ctx;
                        queue = remaining;
                        continue;
                    }
                    AdmitOutcome::Return(outcome) => return outcome,
                }
            }
            match tools::prepare_tool_call(
                &self.workspace,
                &self.config.config,
                &call.name,
                &call.arguments_json,
            )
            .await
            {
                PreparedTool::Immediate {
                    tool,
                    summary,
                    outcome,
                } => {
                    if !self
                        .emit(Event::ToolCallStarted {
                            turn_id: ctx.turn_id.clone(),
                            tool_call_id: call.id.clone(),
                            tool,
                            summary,
                        })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                    match self
                        .record_and_emit_tool_result_inner(&mut ctx, &call, tool, outcome, false)
                        .await
                    {
                        ToolRecordOutcome::Recorded => {}
                        ToolRecordOutcome::Cancelled => {
                            return if self
                                .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                .await
                            {
                                TurnStepOutcome::Finished
                            } else {
                                TurnStepOutcome::StopActor
                            };
                        }
                        ToolRecordOutcome::JournalFailed(err) => {
                            return self
                                .emit_turn_failed_only(ctx.turn_id, err.to_string())
                                .await;
                        }
                        ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
                    }
                }
                PreparedTool::Read(_) | PreparedTool::Search(_) => {
                    unreachable!("non-batchable tools never prepare read or search tasks")
                }
                PreparedTool::Subagent(sub) => {
                    let action = PendingAction::Subagent(sub);
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::Mutation(mutation) => {
                    let action = PendingAction::Mutation(mutation);
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::Command(command) => {
                    let action = PendingAction::Command(command);
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::Web(web_task) => {
                    let action = PendingAction::Web(web_task);
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::TodoUpdate(items) => {
                    let summary = format!("todo_write ({} items)", items.len());
                    let action = PendingAction::TodoUpdate { items, summary };
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::BackgroundTaskOp(op) => {
                    let target = match &op {
                        crate::bg_tasks::BgTaskOp::List => "task:list".to_string(),
                        crate::bg_tasks::BgTaskOp::Status(id) => format!("task:status {id}"),
                        crate::bg_tasks::BgTaskOp::Output(id) => format!("task:output {id}"),
                        crate::bg_tasks::BgTaskOp::Kill(id) => format!("task:kill {id}"),
                    };
                    let summary = format!("bash {target}");
                    let action = PendingAction::BackgroundTaskOp {
                        op,
                        summary,
                        target,
                    };
                    match self.admit_action(ctx, call, action, queue).await {
                        AdmitOutcome::ContinueLoop {
                            ctx: next_ctx,
                            remaining,
                        } => {
                            ctx = next_ctx;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
            }
        }

        let next_step = self.spawn_model_step(&ctx.turn_messages);
        ctx.step_count += 1;
        TurnStepOutcome::Continue(Box::new(ActiveTurn {
            ctx,
            phase: TurnPhase::Streaming(next_step),
        }))
    }

    pub(super) async fn record_and_emit_tool_result(
        &mut self,
        ctx: &mut TurnContext,
        call: &ToolCallRequest,
        tool: oops_proto::ToolKind,
        outcome: ToolOutcome,
    ) -> ToolRecordOutcome {
        self.record_and_emit_tool_result_inner(ctx, call, tool, outcome, true)
            .await
    }

    pub(super) async fn record_and_emit_tool_result_inner(
        &mut self,
        ctx: &mut TurnContext,
        call: &ToolCallRequest,
        tool: oops_proto::ToolKind,
        mut outcome: ToolOutcome,
        run_post_hooks: bool,
    ) -> ToolRecordOutcome {
        if run_post_hooks {
            match self.run_post_tool_hooks(call, &mut outcome).await {
                HookTurnStatus::Completed => {}
                HookTurnStatus::Cancelled => return ToolRecordOutcome::Cancelled,
                HookTurnStatus::StopActor => return ToolRecordOutcome::ChannelClosed,
            }
        }
        if outcome.ok
            && matches!(
                tool,
                ToolKind::Read
                    | ToolKind::Ls
                    | ToolKind::Glob
                    | ToolKind::Grep
                    | ToolKind::Write
                    | ToolKind::Edit
            )
            && let Some(raw_path) = extract_tool_path_arg(&call.arguments_json)
        {
            let discovered = crate::instructions::discover_subdir_instructions(
                &self.workspace,
                &raw_path,
                &mut self.loaded_instruction_dirs,
            )
            .await;
            if !discovered.is_empty() {
                outcome
                    .output
                    .push_str(&crate::instructions::format_scoped_instructions_suffix(
                        &discovered,
                    ));
            }
        }

        // Persist before mutating turn_messages or emitting ToolCallCompleted.
        if let Err(err) = self
            .journal
            .append(JournalPayload::ToolResult {
                turn_id: ctx.turn_id.clone(),
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
            })
            .await
        {
            return ToolRecordOutcome::JournalFailed(err);
        }

        ctx.turn_messages.push(Message::Tool {
            tool_call_id: call.id.clone(),
            ok: outcome.ok,
            content: outcome.output.clone(),
        });
        ctx.history_items.push(HistoryItem::Tool {
            tool_call_id: call.id.clone(),
            tool,
            summary: call.name.clone(),
            ok: outcome.ok,
            output: outcome.output.clone(),
        });

        if self
            .emit(Event::ToolCallCompleted {
                turn_id: ctx.turn_id.clone(),
                tool_call_id: call.id.clone(),
                tool,
                ok: outcome.ok,
                output: outcome.output,
            })
            .await
        {
            ToolRecordOutcome::Recorded
        } else {
            ToolRecordOutcome::ChannelClosed
        }
    }

    pub(super) fn attach_session_context_index(&self, messages: &mut [Message]) {
        if let Some(index_suffix) = &self.session_context_index
            && let Some(Message::User { content }) = messages.first_mut()
        {
            content.push_str(index_suffix);
        }
    }

    pub(super) fn spawn_model_step(&self, turn_messages: &[Message]) -> StreamingStep {
        let mut messages = self.outbound_history_messages();
        let turn_start = messages.len();
        messages.extend_from_slice(turn_messages);

        self.attach_session_context_index(&mut messages);

        if self.permissions.mode() == oops_proto::PermissionMode::Plan
            && let Some(Message::User { content }) = messages.get_mut(turn_start)
        {
            content.push_str(
                "\n\n<runtime_mode mode=\"plan\">\nPlan mode is active (read-only). Research the codebase thoroughly using read-only tools and present a structured implementation plan covering:\n1. Goal\n2. Scope & affected files\n3. Key design decisions\n4. Verification steps\nDo not attempt file edits or mutating shell commands until the user approves the plan.\n</runtime_mode>",
            );
        }

        let request = CompletionRequest {
            model: self.config.config.model.clone(),
            system_prompt: self.system_prompt.clone(),
            tools: tools::catalog(),
            extra_tools: self.mcp_tool_defs.clone(),
            reasoning_effort: self.config.config.reasoning_effort,
            messages,
        };

        let (delta_tx, delta_rx) = mpsc::channel(PROVIDER_CHANNEL_CAPACITY);
        let step_cancel = self.cancel.child_token();
        let provider = Arc::clone(&self.provider);
        let task_cancel = step_cancel.clone();

        let task = tokio::spawn(async move {
            provider
                .stream_completion(request, delta_tx, task_cancel)
                .await
        });

        StreamingStep {
            cancel: step_cancel,
            delta_rx,
            task,
            text_buf: String::new(),
            thinking_buf: String::new(),
            thinking_blocks: Vec::new(),
            tool_calls: Vec::new(),
        }
    }
}
