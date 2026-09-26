use std::collections::VecDeque;
use std::sync::Arc;

use oops_proto::{ApprovalDecision, ApprovalRequest, Event, JournalPayload, ToolCallId};

use super::batch::ReadOnlySlot;
use super::helpers::PreHookStatus;

use super::{
    ActiveTurn, AdmitOutcome, PendingApproval, SessionActor, ToolRecordOutcome, TurnContext,
    TurnPhase, TurnStepOutcome,
};
use crate::llm::ToolCallRequest;
use crate::permission::{PermissionCheck, build_project_allow_rules, persist_project_allow_rule};
use crate::tools::{self, PendingAction, ToolOutcome};

const MAX_DENIAL_FEEDBACK_BYTES: usize = 1024;

pub(super) struct ApprovalResolution {
    pub(super) tool_call_id: ToolCallId,
    pub(super) decision: ApprovalDecision,
    pub(super) feedback: Option<String>,
}

impl SessionActor {
    pub(super) async fn handle_approval(
        &mut self,
        mut ctx: TurnContext,
        pending: PendingApproval,
        resolution: ApprovalResolution,
    ) -> TurnStepOutcome {
        if pending.tool_call.id != resolution.tool_call_id {
            return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                ctx,
                phase: TurnPhase::AwaitingApproval(pending),
            }));
        }

        let tool = pending.action.tool();
        let target = pending.action.target().to_string();
        if resolution.decision == ApprovalDecision::AllowProject {
            match build_project_allow_rules(tool, Some(&target)) {
                Ok(rules) => {
                    let trust_store = crate::trust::resolve_session_trust_store(
                        self.config.sessions_dir.as_deref(),
                    );
                    for rule in rules {
                        if let Err(err) = persist_project_allow_rule(
                            self.workspace.root(),
                            &rule,
                            trust_store.as_deref(),
                        )
                        .await
                        {
                            let _ = self
                                .emit(Event::Notice {
                                    message: format!(
                                        "Approved once, but failed to persist project rule `{rule}`: {err}"
                                    ),
                                })
                                .await;
                        }
                    }
                }
                Err(reason) => {
                    let _ = self.emit(Event::Notice { message: reason }).await;
                }
            }
        }
        let permitted = self
            .permissions
            .apply_decision(tool, resolution.decision, Some(&target));
        if permitted {
            return self
                .execute_permitted_action(
                    ctx,
                    pending.tool_call,
                    pending.action,
                    pending.remaining_calls,
                )
                .await;
        }

        let output = match sanitize_denial_feedback(resolution.feedback.as_deref()) {
            Some(reason) => format!("user denied {}: {reason}", pending.action.summary()),
            None => format!("user denied {}", pending.action.summary()),
        };
        let outcome = ToolOutcome { ok: false, output };

        match self
            .record_and_emit_tool_result(
                &ctx.turn_id,
                &pending.tool_call,
                tool,
                outcome,
                &mut ctx.turn_messages,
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

        self.process_tool_queue(ctx, pending.remaining_calls).await
    }

    pub(super) async fn execute_permitted_action(
        &mut self,
        mut ctx: TurnContext,
        call: ToolCallRequest,
        action: PendingAction,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        let tool = action.tool();
        if !self
            .emit(Event::ToolCallStarted {
                turn_id: ctx.turn_id.clone(),
                tool_call_id: call.id.clone(),
                tool,
                summary: action.summary().to_string(),
            })
            .await
        {
            return TurnStepOutcome::StopActor;
        }

        match action {
            PendingAction::Read(read) => {
                let running = self.spawn_async_tool_step(call, tool, remaining_calls, |cancel| {
                    tools::execute_read(read, cancel)
                });
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
            PendingAction::Search(search) => {
                let root = self.workspace.root().to_path_buf();
                let allowed_roots = self.workspace.allowed_roots();
                let running = self.spawn_async_tool_step(call, tool, remaining_calls, |cancel| {
                    tools::execute_search(root, allowed_roots, search, cancel)
                });
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
            PendingAction::Mutation(mutation) => {
                let outcome = self.apply_mutation_with_checkpoint(&ctx, &mutation).await;
                match self
                    .record_and_emit_tool_result(
                        &ctx.turn_id,
                        &call,
                        tool,
                        outcome,
                        &mut ctx.turn_messages,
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
                self.process_tool_queue(ctx, remaining_calls).await
            }
            PendingAction::Command(command) => {
                self.record_bash_checkpoint(&ctx).await;
                if command.run_in_background {
                    let outcome = match self.bg_tasks.spawn_with_sandbox(
                        self.workspace.root().to_path_buf(),
                        &command.writable_dirs,
                        &command.sandbox,
                        command.unsandboxed,
                        command.command.clone(),
                    ) {
                        Ok(task_id) => ToolOutcome {
                            ok: true,
                            output: format!(
                                "started background task `{task_id}` for command: {}",
                                command.command
                            ),
                        },
                        Err(err) => ToolOutcome {
                            ok: false,
                            output: err,
                        },
                    };
                    match self
                        .record_and_emit_tool_result(
                            &ctx.turn_id,
                            &call,
                            tool,
                            outcome,
                            &mut ctx.turn_messages,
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
                    return self.process_tool_queue(ctx, remaining_calls).await;
                }
                let running = self.spawn_command_step(call, command, remaining_calls);
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
            PendingAction::Web(web_task) => {
                let running = self.spawn_async_tool_step(call, tool, remaining_calls, |cancel| {
                    tools::web::execute(web_task, cancel)
                });
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
            PendingAction::Subagent(sub) => {
                let running = self.spawn_readonly_batch(
                    vec![ReadOnlySlot::Subagent { call, task: sub }],
                    remaining_calls,
                );
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningToolBatch(running),
                }))
            }
            PendingAction::TodoUpdate { items, .. } => {
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::TodoListUpdated {
                        items: items.clone(),
                    })
                    .await
                {
                    return self
                        .emit_turn_failed_only(ctx.turn_id, err.to_string())
                        .await;
                }
                self.todo_items = items.clone();
                if !self
                    .emit(Event::TodoListUpdated {
                        items: items.clone(),
                    })
                    .await
                {
                    return TurnStepOutcome::StopActor;
                }
                let outcome = ToolOutcome {
                    ok: true,
                    output: tools::format_todo_outcome(&items),
                };
                match self
                    .record_and_emit_tool_result(
                        &ctx.turn_id,
                        &call,
                        tool,
                        outcome,
                        &mut ctx.turn_messages,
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
                self.process_tool_queue(ctx, remaining_calls).await
            }
            PendingAction::BackgroundTaskOp { op, .. } => {
                let outcome = match self.bg_tasks.execute_op(op).await {
                    Ok(output) => ToolOutcome { ok: true, output },
                    Err(output) => ToolOutcome { ok: false, output },
                };
                match self
                    .record_and_emit_tool_result(
                        &ctx.turn_id,
                        &call,
                        tool,
                        outcome,
                        &mut ctx.turn_messages,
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
                self.process_tool_queue(ctx, remaining_calls).await
            }
            PendingAction::Mcp {
                full_name,
                arguments_json,
                ..
            } => {
                let mcp = Arc::clone(&self.mcp);
                let running = self.spawn_async_tool_step(
                    call,
                    tool,
                    remaining_calls,
                    move |cancel| async move {
                        let mut guard = mcp.lock().await;
                        guard.call_tool(&full_name, &arguments_json, cancel).await
                    },
                );
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
        }
    }

    pub(super) async fn admit_action(
        &mut self,
        mut ctx: TurnContext,
        call: ToolCallRequest,
        action: PendingAction,
        remaining: VecDeque<ToolCallRequest>,
    ) -> AdmitOutcome {
        let tool = action.tool();
        let target = action.target();
        match self.run_pre_tool_hooks(&call, Some(target)).await {
            PreHookStatus::Blocked(reason) => {
                let outcome = ToolOutcome {
                    ok: false,
                    output: format!(
                        "blocked by PreToolUse hook ({}): {reason}",
                        action.summary()
                    ),
                };
                return match self
                    .record_and_emit_tool_result_inner(
                        &ctx.turn_id,
                        &call,
                        tool,
                        outcome,
                        &mut ctx.turn_messages,
                        false,
                    )
                    .await
                {
                    ToolRecordOutcome::Recorded | ToolRecordOutcome::Cancelled => {
                        AdmitOutcome::ContinueLoop { ctx, remaining }
                    }
                    ToolRecordOutcome::JournalFailed(err) => AdmitOutcome::Return(
                        self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                            .await,
                    ),
                    ToolRecordOutcome::ChannelClosed => {
                        AdmitOutcome::Return(TurnStepOutcome::StopActor)
                    }
                };
            }
            PreHookStatus::Proceed => {}
            PreHookStatus::Cancelled => {
                return AdmitOutcome::Return(
                    if self
                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                        .await
                    {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    },
                );
            }
            PreHookStatus::StopActor => return AdmitOutcome::Return(TurnStepOutcome::StopActor),
        }
        let unsandboxed_escape = matches!(
            &action,
            PendingAction::Command(cmd) if cmd.unsandboxed && cmd.sandbox.enabled
        );
        let check = match self.permissions.check(tool, Some(target)) {
            PermissionCheck::Allowed
                if unsandboxed_escape
                    && self.permissions.mode() != oops_proto::PermissionMode::Bypass =>
            {
                PermissionCheck::NeedsApproval
            }
            other => other,
        };
        match check {
            PermissionCheck::Allowed => {
                if !self
                    .emit(Event::ToolCallStarted {
                        turn_id: ctx.turn_id.clone(),
                        tool_call_id: call.id.clone(),
                        tool,
                        summary: action.summary().to_string(),
                    })
                    .await
                {
                    return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                }
                match action {
                    PendingAction::Read(read) => {
                        let running = self.spawn_async_tool_step(call, tool, remaining, |cancel| {
                            tools::execute_read(read, cancel)
                        });
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningTool(running),
                        })))
                    }
                    PendingAction::Search(search) => {
                        let root = self.workspace.root().to_path_buf();
                        let allowed_roots = self.workspace.allowed_roots();
                        let running = self.spawn_async_tool_step(call, tool, remaining, |cancel| {
                            tools::execute_search(root, allowed_roots, search, cancel)
                        });
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningTool(running),
                        })))
                    }
                    PendingAction::Mutation(mutation) => {
                        let outcome = self.apply_mutation_with_checkpoint(&ctx, &mutation).await;
                        match self
                            .record_and_emit_tool_result(
                                &ctx.turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut ctx.turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::Cancelled => {
                                return AdmitOutcome::Return(
                                    if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    },
                                );
                            }
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                                        .await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop { ctx, remaining }
                    }
                    PendingAction::Command(command) => {
                        self.record_bash_checkpoint(&ctx).await;
                        if command.run_in_background {
                            let outcome = match self.bg_tasks.spawn_with_sandbox(
                                self.workspace.root().to_path_buf(),
                                &command.writable_dirs,
                                &command.sandbox,
                                command.unsandboxed,
                                command.command.clone(),
                            ) {
                                Ok(task_id) => ToolOutcome {
                                    ok: true,
                                    output: format!(
                                        "started background task `{task_id}` for command: {}",
                                        command.command
                                    ),
                                },
                                Err(err) => ToolOutcome {
                                    ok: false,
                                    output: err,
                                },
                            };
                            match self
                                .record_and_emit_tool_result(
                                    &ctx.turn_id,
                                    &call,
                                    tool,
                                    outcome,
                                    &mut ctx.turn_messages,
                                )
                                .await
                            {
                                ToolRecordOutcome::Recorded => {}
                                ToolRecordOutcome::Cancelled => {
                                    return AdmitOutcome::Return(
                                        if self
                                            .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                            .await
                                        {
                                            TurnStepOutcome::Finished
                                        } else {
                                            TurnStepOutcome::StopActor
                                        },
                                    );
                                }
                                ToolRecordOutcome::JournalFailed(err) => {
                                    return AdmitOutcome::Return(
                                        self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                                            .await,
                                    );
                                }
                                ToolRecordOutcome::ChannelClosed => {
                                    return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                                }
                            }
                            return AdmitOutcome::ContinueLoop { ctx, remaining };
                        }
                        let running = self.spawn_command_step(call, command, remaining);
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningTool(running),
                        })))
                    }
                    PendingAction::Web(web_task) => {
                        let running = self.spawn_async_tool_step(call, tool, remaining, |cancel| {
                            tools::web::execute(web_task, cancel)
                        });
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningTool(running),
                        })))
                    }
                    PendingAction::Subagent(sub) => {
                        let running = self.spawn_readonly_batch(
                            vec![ReadOnlySlot::Subagent { call, task: sub }],
                            remaining,
                        );
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningToolBatch(running),
                        })))
                    }
                    PendingAction::TodoUpdate { items, .. } => {
                        if let Err(err) = self
                            .journal
                            .append(JournalPayload::TodoListUpdated {
                                items: items.clone(),
                            })
                            .await
                        {
                            return AdmitOutcome::Return(
                                self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                                    .await,
                            );
                        }
                        self.todo_items = items.clone();
                        if !self
                            .emit(Event::TodoListUpdated {
                                items: items.clone(),
                            })
                            .await
                        {
                            return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                        }
                        let outcome = ToolOutcome {
                            ok: true,
                            output: tools::format_todo_outcome(&items),
                        };
                        match self
                            .record_and_emit_tool_result(
                                &ctx.turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut ctx.turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::Cancelled => {
                                return AdmitOutcome::Return(
                                    if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    },
                                );
                            }
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                                        .await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop { ctx, remaining }
                    }
                    PendingAction::BackgroundTaskOp { op, .. } => {
                        let outcome = match self.bg_tasks.execute_op(op).await {
                            Ok(output) => ToolOutcome { ok: true, output },
                            Err(output) => ToolOutcome { ok: false, output },
                        };
                        match self
                            .record_and_emit_tool_result(
                                &ctx.turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut ctx.turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::Cancelled => {
                                return AdmitOutcome::Return(
                                    if self
                                        .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                                        .await
                                    {
                                        TurnStepOutcome::Finished
                                    } else {
                                        TurnStepOutcome::StopActor
                                    },
                                );
                            }
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                                        .await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop { ctx, remaining }
                    }
                    PendingAction::Mcp {
                        full_name,
                        arguments_json,
                        ..
                    } => {
                        let mcp = Arc::clone(&self.mcp);
                        let running = self.spawn_async_tool_step(
                            call,
                            tool,
                            remaining,
                            move |cancel| async move {
                                let mut guard = mcp.lock().await;
                                guard.call_tool(&full_name, &arguments_json, cancel).await
                            },
                        );
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            ctx,
                            phase: TurnPhase::RunningTool(running),
                        })))
                    }
                }
            }
            PermissionCheck::NeedsApproval => {
                let request = ApprovalRequest {
                    tool_call_id: call.id.clone(),
                    tool,
                    summary: action.summary().to_string(),
                    diff_preview: action.diff_preview(),
                    command: action.command(),
                };
                if !self
                    .emit(Event::ApprovalRequested {
                        turn_id: ctx.turn_id.clone(),
                        request,
                    })
                    .await
                {
                    return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                }
                AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx,
                    phase: TurnPhase::AwaitingApproval(PendingApproval {
                        tool_call: call,
                        action,
                        remaining_calls: remaining,
                    }),
                })))
            }
            PermissionCheck::Denied(reason) => {
                let outcome = ToolOutcome {
                    ok: false,
                    output: format!("blocked {}: {reason}", action.summary()),
                };
                match self
                    .record_and_emit_tool_result(
                        &ctx.turn_id,
                        &call,
                        tool,
                        outcome,
                        &mut ctx.turn_messages,
                    )
                    .await
                {
                    ToolRecordOutcome::Recorded => AdmitOutcome::ContinueLoop { ctx, remaining },
                    ToolRecordOutcome::Cancelled => AdmitOutcome::Return(
                        if self
                            .fail_turn(ctx.turn_id, "turn cancelled".to_string())
                            .await
                        {
                            TurnStepOutcome::Finished
                        } else {
                            TurnStepOutcome::StopActor
                        },
                    ),
                    ToolRecordOutcome::JournalFailed(err) => AdmitOutcome::Return(
                        self.emit_turn_failed_only(ctx.turn_id, err.to_string())
                            .await,
                    ),
                    ToolRecordOutcome::ChannelClosed => {
                        AdmitOutcome::Return(TurnStepOutcome::StopActor)
                    }
                }
            }
        }
    }
}

fn sanitize_denial_feedback(raw: Option<&str>) -> Option<String> {
    let raw = raw?;
    let mut cleaned = String::with_capacity(raw.len().min(MAX_DENIAL_FEEDBACK_BYTES));
    let mut prev_space = false;

    for ch in raw.chars() {
        let mapped = match ch {
            '\r' | '\n' | '\t' => ' ',
            c if c.is_control() => continue,
            c => c,
        };
        if mapped == ' ' {
            if prev_space {
                continue;
            }
            prev_space = true;
        } else {
            prev_space = false;
        }
        if cleaned.len() + mapped.len_utf8() > MAX_DENIAL_FEEDBACK_BYTES {
            break;
        }
        cleaned.push(mapped);
    }

    let trimmed = cleaned.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}
