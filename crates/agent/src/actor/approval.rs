use std::collections::VecDeque;

use oops_proto::{ApprovalDecision, ApprovalRequest, Event, ToolCallId, TurnId};

use super::{
    ActiveTurn, AdmitOutcome, PendingApproval, SessionActor, ToolRecordOutcome, TurnPhase,
    TurnStepOutcome,
};
use crate::llm::{Message, ToolCallRequest};
use crate::permission::PermissionCheck;
use crate::tools::{self, PendingAction, ToolOutcome};

impl SessionActor {
    pub(super) async fn handle_approval(
        &mut self,
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        pending: PendingApproval,
        tool_call_id: ToolCallId,
        decision: ApprovalDecision,
    ) -> TurnStepOutcome {
        if pending.tool_call.id != tool_call_id {
            return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                turn_id,
                step_count,
                turn_messages,
                phase: TurnPhase::AwaitingApproval(pending),
            }));
        }

        let tool = pending.action.tool();
        let permitted = self.permissions.apply_decision(tool, decision);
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

        let outcome = ToolOutcome {
            ok: false,
            output: format!("user denied {}", pending.action.summary()),
        };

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
        match self.permissions.check(tool) {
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
        }
    }
}
