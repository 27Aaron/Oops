use std::collections::VecDeque;
use std::sync::Arc;

use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Event, HistoryItem, JournalPayload,
    RecordedToolCall, SessionId, ToolCallId, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::journal::SessionJournal;
use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ToolCallRequest};
use crate::permission::{PermissionCheck, PermissionGate};
use crate::tools::{self, PendingAction, PreparedCommand, PreparedTool, ToolOutcome};
use crate::workspace::Workspace;
use crate::{AgentError, SessionConfig};

const PROVIDER_CHANNEL_CAPACITY: usize = 64;
const MAX_TOOL_STEPS_PER_TURN: usize = 32;

struct StreamingStep {
    cancel: CancellationToken,
    delta_rx: mpsc::Receiver<ProviderEvent>,
    task: JoinHandle<Result<(), AgentError>>,
    text_buf: String,
    tool_calls: Vec<ToolCallRequest>,
}

struct PendingApproval {
    tool_call: ToolCallRequest,
    action: PendingAction,
    remaining_calls: VecDeque<ToolCallRequest>,
}

struct RunningToolStep {
    tool_call: ToolCallRequest,
    tool: oops_proto::ToolKind,
    cancel: CancellationToken,
    task: JoinHandle<ToolOutcome>,
    remaining_calls: VecDeque<ToolCallRequest>,
}

enum TurnPhase {
    Streaming(StreamingStep),
    AwaitingApproval(PendingApproval),
    RunningTool(RunningToolStep),
}

struct ActiveTurn {
    turn_id: TurnId,
    step_count: usize,
    turn_messages: Vec<Message>,
    phase: TurnPhase,
}

enum TurnStepOutcome {
    Continue(Box<ActiveTurn>),
    Finished,
    StopActor,
}

enum AdmitOutcome {
    ContinueLoop {
        turn_id: TurnId,
        turn_messages: Vec<Message>,
        remaining: VecDeque<ToolCallRequest>,
    },
    Return(TurnStepOutcome),
}

enum ToolRecordOutcome {
    Recorded,
    JournalFailed(AgentError),
    ChannelClosed,
}

pub(crate) struct SessionActor {
    pub(crate) session_id: SessionId,
    pub(crate) config: SessionConfig,
    pub(crate) workspace: Workspace,
    pub(crate) permissions: PermissionGate,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) journal: SessionJournal,
    pub(crate) history: Vec<Message>,
    pub(crate) replayed_items: Vec<HistoryItem>,
    pub(crate) cmd_rx: mpsc::Receiver<Command>,
    pub(crate) event_tx: mpsc::Sender<Event>,
    pub(crate) cancel: CancellationToken,
}

impl SessionActor {
    pub(crate) async fn run(mut self) {
        if !self
            .emit(Event::SessionStarted {
                session_id: self.session_id.clone(),
            })
            .await
        {
            return;
        }

        if !self.replayed_items.is_empty() {
            let items = std::mem::take(&mut self.replayed_items);
            if !self.emit(Event::SessionHistory { items }).await {
                return;
            }
        }

        let mut active_turn: Option<ActiveTurn> = None;

        loop {
            match active_turn.take() {
                Some(mut turn) => match turn.phase {
                    TurnPhase::Streaming(mut step) => {
                        tokio::select! {
                            () = self.cancel.cancelled() => {
                                Self::abort_stream(step).await;
                                break;
                            }
                            maybe_cmd = self.cmd_rx.recv() => {
                                match maybe_cmd {
                                    None => {
                                        Self::abort_stream(step).await;
                                        break;
                                    }
                                    Some(Command::CancelTurn) => {
                                        Self::abort_stream(step).await;
                                        if !self.fail_turn(turn.turn_id, "turn cancelled".to_string()).await {
                                            break;
                                        }
                                    }
                                    Some(Command::SubmitPrompt { .. }) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        if !self.reject_concurrent_prompt().await {
                                            if let TurnPhase::Streaming(s) = turn.phase {
                                                Self::abort_stream(s).await;
                                            }
                                            break;
                                        }
                                        active_turn = Some(turn);
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_turn = Some(turn);
                                    }
                                }
                            }
                            maybe_event = step.delta_rx.recv() => {
                                match maybe_event {
                                    Some(ProviderEvent::TextDelta(delta)) => {
                                        step.text_buf.push_str(&delta);
                                        let turn_id = turn.turn_id.clone();
                                        if !self.emit(Event::TextDelta { turn_id, delta }).await {
                                            Self::abort_stream(step).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_turn = Some(turn);
                                    }
                                    Some(ProviderEvent::ToolCall(call)) => {
                                        step.tool_calls.push(call);
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_turn = Some(turn);
                                    }
                                    None => {
                                        match self.finish_streaming_step(turn.turn_id, turn.step_count, turn.turn_messages, step).await {
                                            TurnStepOutcome::Continue(next_turn) => active_turn = Some(*next_turn),
                                            TurnStepOutcome::Finished => {}
                                            TurnStepOutcome::StopActor => break,
                                        }
                                    }
                                }
                            }
                        }
                    }
                    TurnPhase::AwaitingApproval(pending) => {
                        tokio::select! {
                            () = self.cancel.cancelled() => break,
                            maybe_cmd = self.cmd_rx.recv() => {
                                match maybe_cmd {
                                    None => break,
                                    Some(Command::CancelTurn) => {
                                        if !self.fail_turn(turn.turn_id, "turn cancelled".to_string()).await {
                                            break;
                                        }
                                    }
                                    Some(Command::SubmitPrompt { .. }) => {
                                        turn.phase = TurnPhase::AwaitingApproval(pending);
                                        if !self.reject_concurrent_prompt().await {
                                            break;
                                        }
                                        active_turn = Some(turn);
                                    }
                                    Some(Command::ResolveApproval { tool_call_id, decision }) => {
                                        match self.handle_approval(turn.turn_id, turn.step_count, turn.turn_messages, pending, tool_call_id, decision).await {
                                            TurnStepOutcome::Continue(next_turn) => active_turn = Some(*next_turn),
                                            TurnStepOutcome::Finished => {}
                                            TurnStepOutcome::StopActor => break,
                                        }
                                    }
                                }
                            }
                        }
                    }
                    TurnPhase::RunningTool(mut running) => {
                        tokio::select! {
                            () = self.cancel.cancelled() => {
                                Self::abort_running_tool(running).await;
                                break;
                            }
                            maybe_cmd = self.cmd_rx.recv() => {
                                match maybe_cmd {
                                    None => {
                                        Self::abort_running_tool(running).await;
                                        break;
                                    }
                                    Some(Command::CancelTurn) => {
                                        let tool_call = running.tool_call.clone();
                                        let tool = running.tool;
                                        let outcome = Self::abort_running_tool(running).await;
                                        match self
                                            .record_and_emit_tool_result(
                                                &turn.turn_id,
                                                &tool_call,
                                                tool,
                                                outcome,
                                                &mut turn.turn_messages,
                                            )
                                            .await
                                        {
                                            ToolRecordOutcome::Recorded => {
                                                if !self
                                                    .fail_turn(
                                                        turn.turn_id,
                                                        "turn cancelled".to_string(),
                                                    )
                                                    .await
                                                {
                                                    break;
                                                }
                                            }
                                            ToolRecordOutcome::JournalFailed(err) => {
                                                let reason = format!(
                                                    "turn cancelled (failed to persist tool result: {err})"
                                                );
                                                if !self.fail_turn(turn.turn_id, reason).await {
                                                    break;
                                                }
                                            }
                                            ToolRecordOutcome::ChannelClosed => break,
                                        }
                                    }
                                    Some(Command::SubmitPrompt { .. }) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        if !self.reject_concurrent_prompt().await {
                                            if let TurnPhase::RunningTool(r) = turn.phase {
                                                Self::abort_running_tool(r).await;
                                            }
                                            break;
                                        }
                                        active_turn = Some(turn);
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        active_turn = Some(turn);
                                    }
                                }
                            }
                            join_res = &mut running.task => {
                                let outcome = join_res.unwrap_or_else(|_| ToolOutcome {
                                    ok: false,
                                    output: "tool task terminated unexpectedly".to_string(),
                                });
                                match self
                                    .record_and_emit_tool_result(
                                        &turn.turn_id,
                                        &running.tool_call,
                                        running.tool,
                                        outcome,
                                        &mut turn.turn_messages,
                                    )
                                    .await
                                {
                                    ToolRecordOutcome::Recorded => {}
                                    ToolRecordOutcome::JournalFailed(err) => {
                                        if matches!(
                                            self.emit_turn_failed_only(turn.turn_id, err.to_string()).await,
                                            TurnStepOutcome::StopActor
                                        ) {
                                            break;
                                        }
                                        continue;
                                    }
                                    ToolRecordOutcome::ChannelClosed => break,
                                }
                                match self
                                    .process_tool_queue(
                                        turn.turn_id,
                                        turn.step_count,
                                        turn.turn_messages,
                                        running.remaining_calls,
                                    )
                                    .await
                                {
                                    TurnStepOutcome::Continue(next_turn) => active_turn = Some(*next_turn),
                                    TurnStepOutcome::Finished => {}
                                    TurnStepOutcome::StopActor => break,
                                }
                            }
                        }
                    }
                },
                None => {
                    tokio::select! {
                        () = self.cancel.cancelled() => break,
                        maybe_cmd = self.cmd_rx.recv() => {
                            let Some(cmd) = maybe_cmd else {
                                break;
                            };
                            match self.handle_idle_command(cmd).await {
                                TurnStepOutcome::Continue(turn) => active_turn = Some(*turn),
                                TurnStepOutcome::Finished => {}
                                TurnStepOutcome::StopActor => break,
                            }
                        }
                    }
                }
            }
        }
    }

    async fn handle_idle_command(&mut self, command: Command) -> TurnStepOutcome {
        match command {
            Command::SubmitPrompt { prompt } => {
                if prompt.trim().is_empty() {
                    let ok = self
                        .emit(Event::CommandRejected {
                            reason: "prompt must not be empty".to_string(),
                        })
                        .await;
                    return if ok {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    };
                }

                let turn_id = TurnId::generate();

                // Durability ordering: persist the user prompt before emitting `TurnStarted`.
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::UserMessage {
                        turn_id: turn_id.clone(),
                        content: prompt.clone(),
                    })
                    .await
                {
                    let ok = self
                        .emit(Event::CommandRejected {
                            reason: err.to_string(),
                        })
                        .await;
                    return if ok {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    };
                }

                if !self
                    .emit(Event::TurnStarted {
                        turn_id: turn_id.clone(),
                    })
                    .await
                {
                    return TurnStepOutcome::StopActor;
                }

                let turn_messages = vec![Message::User { content: prompt }];
                let step = self.spawn_model_step(&turn_messages);
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    turn_id,
                    step_count: 1,
                    turn_messages,
                    phase: TurnPhase::Streaming(step),
                }))
            }
            Command::ResolveApproval { .. } | Command::CancelTurn => TurnStepOutcome::Finished,
        }
    }

    async fn finish_streaming_step(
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

                if let Err(err) = self
                    .journal
                    .append(JournalPayload::AssistantMessage {
                        turn_id: turn_id.clone(),
                        content: step.text_buf.clone(),
                        tool_calls: recorded_calls,
                    })
                    .await
                {
                    return self.emit_turn_failed_only(turn_id, err.to_string()).await;
                }

                turn_messages.push(Message::Assistant {
                    content: step.text_buf,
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
                    self.history.extend(turn_messages);
                    return if self.emit(Event::TurnCompleted { turn_id }).await {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    };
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

    async fn handle_approval(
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

    async fn execute_permitted_action(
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

    fn spawn_command_step(
        &self,
        tool_call: ToolCallRequest,
        command: PreparedCommand,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> RunningToolStep {
        let tool_cancel = self.cancel.child_token();
        let task_cancel = tool_cancel.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let task = tokio::spawn(async move {
            tools::execute_command(workspace_root, command, task_cancel).await
        });

        RunningToolStep {
            tool_call,
            tool: oops_proto::ToolKind::Bash,
            cancel: tool_cancel,
            task,
            remaining_calls,
        }
    }

    async fn process_tool_queue(
        &mut self,
        mut turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        mut queue: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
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

        if step_count >= MAX_TOOL_STEPS_PER_TURN {
            let reason =
                format!("exceeded maximum tool steps per turn ({MAX_TOOL_STEPS_PER_TURN})");
            return if self.fail_turn(turn_id, reason).await {
                TurnStepOutcome::Finished
            } else {
                TurnStepOutcome::StopActor
            };
        }

        let next_step = self.spawn_model_step(&turn_messages);
        TurnStepOutcome::Continue(Box::new(ActiveTurn {
            turn_id,
            step_count: step_count + 1,
            turn_messages,
            phase: TurnPhase::Streaming(next_step),
        }))
    }

    async fn admit_action(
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

    async fn record_and_emit_tool_result(
        &mut self,
        turn_id: &TurnId,
        call: &ToolCallRequest,
        tool: oops_proto::ToolKind,
        outcome: ToolOutcome,
        turn_messages: &mut Vec<Message>,
    ) -> ToolRecordOutcome {
        // Durability ordering: persist the tool result before mutating in-memory
        // turn history or emitting `ToolCallCompleted`.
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

    fn spawn_model_step(&self, turn_messages: &[Message]) -> StreamingStep {
        let mut messages = self.history.clone();
        messages.extend_from_slice(turn_messages);

        let request = CompletionRequest {
            model: self.config.config.model.clone(),
            system_prompt: self.config.config.system_prompt.clone(),
            tools: tools::catalog(),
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
            tool_calls: Vec::new(),
        }
    }

    async fn fail_turn(&mut self, turn_id: TurnId, reason: String) -> bool {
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

    async fn emit_turn_failed_only(&self, turn_id: TurnId, reason: String) -> TurnStepOutcome {
        if self.emit(Event::TurnFailed { turn_id, reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    async fn reject_concurrent_prompt(&self) -> bool {
        self.emit(Event::CommandRejected {
            reason: "another turn is already in progress".to_string(),
        })
        .await
    }

    async fn abort_stream(mut step: StreamingStep) {
        step.cancel.cancel();
        step.delta_rx.close();
        let _ = step.task.await;
    }

    async fn abort_running_tool(running: RunningToolStep) -> ToolOutcome {
        running.cancel.cancel();
        running.task.await.unwrap_or_else(|_| ToolOutcome {
            ok: false,
            output: "command cancelled".to_string(),
        })
    }

    async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }
}
