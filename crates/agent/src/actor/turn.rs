use std::collections::VecDeque;
use std::sync::Arc;

use oops_proto::{Event, JournalPayload, RecordedToolCall, ThinkingBlock, TurnId};
use tokio::sync::mpsc;

use super::{
    ActiveTurn, AdmitOutcome, MAX_TOOL_STEPS_PER_TURN, PROVIDER_CHANNEL_CAPACITY, RunningToolStep,
    SessionActor, StreamingStep, TOOL_OUTPUT_CHANNEL_CAPACITY, ToolRecordOutcome, TurnPhase,
    TurnStepOutcome,
};
use crate::journal::CompletedTurn;
use crate::llm::{CompletionRequest, Message, ToolCallRequest};
use crate::tools::{
    self, PendingAction, PreparedCommand, PreparedSearch, PreparedTool, ToolOutcome,
};

impl SessionActor {
    pub(super) async fn finish_streaming_step(
        &mut self,
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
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
                        turn_id: turn_id.clone(),
                        content: step.text_buf.clone(),
                        thinking_blocks: thinking_blocks.clone(),
                        tool_calls: recorded_calls,
                    })
                    .await
                {
                    return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                }

                turn_messages.push(Message::Assistant {
                    content: step.text_buf,
                    thinking_blocks,
                    tool_calls: step.tool_calls.clone(),
                });

                if step.tool_calls.is_empty() {
                    if let Err(err) = self
                        .journal
                        .append(JournalPayload::TurnCompleted {
                            turn_id: turn_id.clone(),
                        })
                        .await
                    {
                        return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                    }
                    self.active_turns.push(CompletedTurn {
                        turn_id: turn_id.clone(),
                        messages: turn_messages,
                    });
                    self.turn_baseline_context_tokens = None;
                    let compaction_plan = if self.should_auto_compact() {
                        self.plan_compaction(None, true).ok()
                    } else {
                        None
                    };
                    let auto_compacting = compaction_plan.is_some();
                    if !self
                        .emit(Event::TurnCompleted {
                            turn_id,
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
                self.process_tool_queue(turn_id, step_count, turn_messages, queue)
                    .await
            }
            Ok(Err(err)) => {
                if self.fail_turn(turn_id, err.to_string()).await {
                    TurnStepOutcome::Finished
                } else {
                    TurnStepOutcome::StopActor
                }
            }
            Err(_) => {
                if self
                    .fail_turn(turn_id, "provider task terminated unexpectedly".to_string())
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

    fn spawn_search_step(
        &self,
        tool_call: ToolCallRequest,
        search: PreparedSearch,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> RunningToolStep {
        let tool = search.tool();
        let tool_cancel = self.cancel.child_token();
        let task_cancel = tool_cancel.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let task = tokio::spawn(async move {
            tools::execute_search(workspace_root, search, task_cancel).await
        });

        RunningToolStep {
            tool_call,
            tool,
            cancel: tool_cancel,
            output_rx: None,
            task,
            remaining_calls,
        }
    }

    pub(super) async fn process_tool_queue(
        &mut self,
        mut turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        mut queue: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        if step_count >= MAX_TOOL_STEPS_PER_TURN {
            let reason =
                format!("exceeded maximum tool steps per turn ({MAX_TOOL_STEPS_PER_TURN})");
            return if self.fail_turn(turn_id, reason).await {
                TurnStepOutcome::Finished
            } else {
                TurnStepOutcome::StopActor
            };
        }

        while let Some(call) = queue.pop_front() {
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
                            turn_id: turn_id.clone(),
                            tool_call_id: call.id.clone(),
                            tool,
                            summary,
                        })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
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
                            return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                        }
                        ToolRecordOutcome::ChannelClosed => return TurnStepOutcome::StopActor,
                    }
                }
                PreparedTool::Search(search) => {
                    let tool = search.tool();
                    if !self
                        .emit(Event::ToolCallStarted {
                            turn_id: turn_id.clone(),
                            tool_call_id: call.id.clone(),
                            tool,
                            summary: search.summary().to_string(),
                        })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                    let running = self.spawn_search_step(call, search, queue);
                    return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                        turn_id,
                        step_count,
                        turn_messages,
                        phase: TurnPhase::RunningTool(running),
                    }));
                }
                PreparedTool::Mutation(mutation) => {
                    let action = PendingAction::Mutation(mutation);
                    match self
                        .admit_action(turn_id, step_count, turn_messages, call, action, queue)
                        .await
                    {
                        AdmitOutcome::ContinueLoop {
                            turn_id: tid,
                            turn_messages: msgs,
                            remaining,
                        } => {
                            turn_id = tid;
                            turn_messages = msgs;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
                PreparedTool::Command(command) => {
                    let action = PendingAction::Command(command);
                    match self
                        .admit_action(turn_id, step_count, turn_messages, call, action, queue)
                        .await
                    {
                        AdmitOutcome::ContinueLoop {
                            turn_id: tid,
                            turn_messages: msgs,
                            remaining,
                        } => {
                            turn_id = tid;
                            turn_messages = msgs;
                            queue = remaining;
                        }
                        AdmitOutcome::Return(outcome) => return outcome,
                    }
                }
            }
        }

        let next_step = self.spawn_model_step(&turn_messages);
        TurnStepOutcome::Continue(Box::new(ActiveTurn {
            turn_id,
            step_count: step_count + 1,
            turn_messages,
            phase: TurnPhase::Streaming(next_step),
        }))
    }

    pub(super) async fn record_and_emit_tool_result(
        &mut self,
        turn_id: &TurnId,
        call: &ToolCallRequest,
        tool: oops_proto::ToolKind,
        outcome: ToolOutcome,
        turn_messages: &mut Vec<Message>,
    ) -> ToolRecordOutcome {
        // Persist before mutating turn_messages or emitting ToolCallCompleted.
        if let Err(err) = self
            .journal
            .append(JournalPayload::ToolResult {
                turn_id: turn_id.clone(),
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
            })
            .await
        {
            return ToolRecordOutcome::JournalFailed(err);
        }

        turn_messages.push(Message::Tool {
            tool_call_id: call.id.clone(),
            ok: outcome.ok,
            content: outcome.output.clone(),
        });

        if self
            .emit(Event::ToolCallCompleted {
                turn_id: turn_id.clone(),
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

    pub(super) fn spawn_model_step(&self, turn_messages: &[Message]) -> StreamingStep {
        let mut messages = self.outbound_history_messages();
        messages.extend_from_slice(turn_messages);

        let request = CompletionRequest {
            model: self.config.config.model.clone(),
            system_prompt: self.system_prompt.clone(),
            tools: tools::catalog(),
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
