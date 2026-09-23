use std::collections::VecDeque;

use oops_proto::{ApprovalDecision, ApprovalRequest, Event, ToolCallId, TurnId};

use super::{
    ActiveTurn, AdmitOutcome, PendingApproval, SessionActor, ToolRecordOutcome, TurnPhase,
    TurnStepOutcome,
};
use crate::llm::{Message, ToolCallRequest};
use crate::permission::{PermissionCheck, build_project_allow_rule, persist_project_allow_rule};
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
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        pending: PendingApproval,
        resolution: ApprovalResolution,
    ) -> TurnStepOutcome {
        if pending.tool_call.id != resolution.tool_call_id {
            return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                turn_id,
                step_count,
                turn_messages,
                phase: TurnPhase::AwaitingApproval(pending),
            }));
        }

        let tool = pending.action.tool();
        let target = pending.action.target().to_string();
        if resolution.decision == ApprovalDecision::AllowProject
            && let Some(rule) = build_project_allow_rule(tool, Some(&target))
        {
            let _ = persist_project_allow_rule(self.workspace.root(), &rule).await;
        }
        let permitted = self
            .permissions
            .apply_decision(tool, resolution.decision, Some(&target));
        if permitted {
            return self
                .execute_permitted_action(
                    turn_id,
                    step_count,
                    turn_messages,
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
                &turn_id,
                &pending.tool_call,
                tool,
                outcome,
                &mut turn_messages,
            )
            .await
        {
            ToolRecordOutcome::Recorded => {}
            ToolRecordOutcome::JournalFailed(err) => {
                return self.emit_turn_failed_only(turn_id, err.to_string()).await;
            }
            ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
        }

        self.process_tool_queue(turn_id, step_count, turn_messages, pending.remaining_calls)
            .await
    }

    pub(super) async fn execute_permitted_action(
        &mut self,
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        call: ToolCallRequest,
        action: PendingAction,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        let tool = action.tool();
        if !self
            .emit(Event::ToolCallStarted {
                turn_id: turn_id.clone(),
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
                let outcome = tools::execute_read(read, self.cancel.child_token()).await;
                match self
                    .record_and_emit_tool_result(&turn_id, &call, tool, outcome, &mut turn_messages)
                    .await
                {
                    ToolRecordOutcome::Recorded => {}
                    ToolRecordOutcome::JournalFailed(err) => {
                        return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                    }
                    ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
                }
                self.process_tool_queue(turn_id, step_count, turn_messages, remaining_calls)
                    .await
            }
            PendingAction::Search(search) => {
                let outcome = tools::execute_search(
                    self.workspace.root().to_path_buf(),
                    self.workspace.allowed_roots(),
                    search,
                    self.cancel.child_token(),
                )
                .await;
                match self
                    .record_and_emit_tool_result(&turn_id, &call, tool, outcome, &mut turn_messages)
                    .await
                {
                    ToolRecordOutcome::Recorded => {}
                    ToolRecordOutcome::JournalFailed(err) => {
                        return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                    }
                    ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
                }
                self.process_tool_queue(turn_id, step_count, turn_messages, remaining_calls)
                    .await
            }
            PendingAction::Mutation(mutation) => {
                let outcome = tools::apply_mutation(&self.workspace, &mutation).await;
                match self
                    .record_and_emit_tool_result(&turn_id, &call, tool, outcome, &mut turn_messages)
                    .await
                {
                    ToolRecordOutcome::Recorded => {}
                    ToolRecordOutcome::JournalFailed(err) => {
                        return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                    }
                    ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
                }
                self.process_tool_queue(turn_id, step_count, turn_messages, remaining_calls)
                    .await
            }
            PendingAction::Command(command) => {
                let running = self.spawn_command_step(call, command, remaining_calls);
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    turn_id,
                    step_count,
                    turn_messages,
                    phase: TurnPhase::RunningTool(running),
                }))
            }
        }
    }

    pub(super) async fn admit_action(
        &mut self,
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        call: ToolCallRequest,
        action: PendingAction,
        remaining: VecDeque<ToolCallRequest>,
    ) -> AdmitOutcome {
        let tool = action.tool();
        let target = action.target();
        match self.permissions.check(tool, Some(target)) {
            PermissionCheck::Allowed => {
                if !self
                    .emit(Event::ToolCallStarted {
                        turn_id: turn_id.clone(),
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
                        let outcome = tools::execute_read(read, self.cancel.child_token()).await;
                        match self
                            .record_and_emit_tool_result(
                                &turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(turn_id, err.to_string()).await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop {
                            turn_id,
                            turn_messages,
                            remaining,
                        }
                    }
                    PendingAction::Search(search) => {
                        let outcome = tools::execute_search(
                            self.workspace.root().to_path_buf(),
                            self.workspace.allowed_roots(),
                            search,
                            self.cancel.child_token(),
                        )
                        .await;
                        match self
                            .record_and_emit_tool_result(
                                &turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(turn_id, err.to_string()).await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop {
                            turn_id,
                            turn_messages,
                            remaining,
                        }
                    }
                    PendingAction::Mutation(mutation) => {
                        let outcome = tools::apply_mutation(&self.workspace, &mutation).await;
                        match self
                            .record_and_emit_tool_result(
                                &turn_id,
                                &call,
                                tool,
                                outcome,
                                &mut turn_messages,
                            )
                            .await
                        {
                            ToolRecordOutcome::Recorded => {}
                            ToolRecordOutcome::JournalFailed(err) => {
                                return AdmitOutcome::Return(
                                    self.emit_turn_failed_only(turn_id, err.to_string()).await,
                                );
                            }
                            ToolRecordOutcome::ChannelClosed => {
                                return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                            }
                        }
                        AdmitOutcome::ContinueLoop {
                            turn_id,
                            turn_messages,
                            remaining,
                        }
                    }
                    PendingAction::Command(command) => {
                        let running = self.spawn_command_step(call, command, remaining);
                        AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            turn_id,
                            step_count,
                            turn_messages,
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
                        turn_id: turn_id.clone(),
                        request,
                    })
                    .await
                {
                    return AdmitOutcome::Return(TurnStepOutcome::StopActor);
                }
                AdmitOutcome::Return(TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    turn_id,
                    step_count,
                    turn_messages,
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
                    .record_and_emit_tool_result(&turn_id, &call, tool, outcome, &mut turn_messages)
                    .await
                {
                    ToolRecordOutcome::Recorded => AdmitOutcome::ContinueLoop {
                        turn_id,
                        turn_messages,
                        remaining,
                    },
                    ToolRecordOutcome::JournalFailed(err) => AdmitOutcome::Return(
                        self.emit_turn_failed_only(turn_id, err.to_string()).await,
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
