//! Core agent engine for Oops.
//!
//! Exposes an actor-owned session seam communicating strictly through `oops-proto`
//! commands and events over bounded channels.

mod config;
mod error;
mod journal;
pub mod llm;
mod permission;
pub mod tools;
mod workspace;

#[cfg(test)]
mod tests_session;
#[cfg(test)]
mod tests_tools;

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{
    ApprovalDecision, ApprovalRequest, Command, Config, Event, JournalPayload, RecordedToolCall,
    SessionId, ToolCallId, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub use config::{load_config, load_config_with};
pub use error::AgentError;
use journal::SessionJournal;
pub use journal::{default_sessions_dir, journal_path};
use llm::{CompletionRequest, Message, Provider, ProviderEvent, ToolCallRequest};
use permission::{PermissionCheck, PermissionGate};
use tools::{PreparedMutation, PreparedTool};
use workspace::Workspace;

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 128;
const PROVIDER_CHANNEL_CAPACITY: usize = 64;
const MAX_TOOL_STEPS_PER_TURN: usize = 32;

/// Configuration required to start or resume an [`AgentRuntime`] session.
#[derive(Debug, Clone)]
pub struct SessionConfig {
    /// Bounded project directory root for workspace operations.
    pub workspace_root: PathBuf,
    /// When `true`, skips interactive approval prompts for gated tools.
    pub yolo: bool,
    /// Resolved model and runtime configuration.
    pub config: Config,
    /// Directory where session JSONL journals are stored (defaults to XDG data dir).
    pub sessions_dir: Option<PathBuf>,
    /// Existing session identifier to resume, or `None` to start a fresh session.
    pub resume_session: Option<SessionId>,
}

/// Entry point for creating or resuming Oops agent sessions.
#[derive(Debug, Default)]
pub struct AgentRuntime;

impl AgentRuntime {
    /// Starts or resumes an actor-owned session using the provider specified by `config.config`.
    pub async fn start_session(config: SessionConfig) -> Result<SessionHandle, AgentError> {
        let provider = llm::build_provider(&config.config)?;
        Self::start_session_with_provider(config, provider).await
    }

    /// Starts or resumes an actor-owned session with an explicit [`Provider`] implementation.
    ///
    /// This is the primary seam for injecting deterministic mock providers in tests
    /// or custom provider adapters.
    pub async fn start_session_with_provider(
        config: SessionConfig,
        provider: Arc<dyn Provider>,
    ) -> Result<SessionHandle, AgentError> {
        let workspace = Workspace::new(&config.workspace_root).await?;

        let sessions_dir = match config.sessions_dir.clone() {
            Some(dir) => dir,
            None => default_sessions_dir()?,
        };

        let (session_id, journal, history) = match config.resume_session.clone() {
            Some(existing_id) => {
                let (journal, history) =
                    SessionJournal::open_existing(&sessions_dir, &existing_id).await?;
                (existing_id, journal, history)
            }
            None => {
                let new_id = SessionId::generate();
                let journal =
                    SessionJournal::create(&sessions_dir, &new_id, &config.config.model).await?;
                (new_id, journal, Vec::new())
            }
        };

        let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
        let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);
        let cancel = CancellationToken::new();
        let permissions = PermissionGate::new(config.yolo);

        let actor = SessionActor {
            session_id: session_id.clone(),
            config,
            workspace,
            permissions,
            provider,
            journal,
            history,
            cmd_rx,
            event_tx,
            cancel: cancel.clone(),
        };

        let task = tokio::spawn(actor.run());

        Ok(SessionHandle {
            session_id,
            cmd_tx,
            event_rx,
            cancel,
            task: Some(task),
        })
    }
}

/// Handle to a running session actor.
///
/// Owns the actor's cancellation token and join handle so tasks are never orphaned.
pub struct SessionHandle {
    session_id: SessionId,
    cmd_tx: mpsc::Sender<Command>,
    event_rx: mpsc::Receiver<Event>,
    cancel: CancellationToken,
    task: Option<JoinHandle<()>>,
}

impl SessionHandle {
    /// Returns the identifier of this session.
    #[must_use]
    pub fn session_id(&self) -> &SessionId {
        &self.session_id
    }

    /// Sends a command to the session actor.
    pub async fn send(&self, command: Command) -> Result<(), AgentError> {
        self.cmd_tx
            .send(command)
            .await
            .map_err(|_| AgentError::SessionClosed)
    }

    /// Receives the next event emitted by the session actor, or `None` once closed.
    pub async fn next_event(&mut self) -> Option<Event> {
        self.event_rx.recv().await
    }

    /// Signals cancellation and awaits clean actor shutdown. Idempotent.
    pub async fn shutdown(&mut self) -> Result<(), AgentError> {
        self.cancel.cancel();
        if let Some(task) = self.task.take() {
            task.await.map_err(|_| AgentError::SessionPanicked)?;
        }
        Ok(())
    }
}

impl Drop for SessionHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct StreamingStep {
    cancel: CancellationToken,
    delta_rx: mpsc::Receiver<ProviderEvent>,
    task: JoinHandle<Result<(), AgentError>>,
    text_buf: String,
    tool_calls: Vec<ToolCallRequest>,
}

struct PendingApproval {
    tool_call: ToolCallRequest,
    mutation: PreparedMutation,
    remaining_calls: VecDeque<ToolCallRequest>,
}

enum TurnPhase {
    Streaming(StreamingStep),
    AwaitingApproval(PendingApproval),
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

struct SessionActor {
    session_id: SessionId,
    config: SessionConfig,
    workspace: Workspace,
    permissions: PermissionGate,
    provider: Arc<dyn Provider>,
    journal: SessionJournal,
    history: Vec<Message>,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
    cancel: CancellationToken,
}

impl SessionActor {
    async fn run(mut self) {
        if !self
            .emit(Event::SessionStarted {
                session_id: self.session_id.clone(),
            })
            .await
        {
            return;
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
                let turn_id = TurnId::generate();

                if prompt.trim().is_empty() {
                    if !self
                        .emit(Event::TurnStarted {
                            turn_id: turn_id.clone(),
                        })
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                    let ok = self
                        .emit(Event::TurnFailed {
                            turn_id,
                            reason: "prompt must not be empty".to_string(),
                        })
                        .await;
                    return if ok {
                        TurnStepOutcome::Finished
                    } else {
                        TurnStepOutcome::StopActor
                    };
                }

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
                        .emit(Event::TurnFailed {
                            turn_id,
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

        let permitted = self
            .permissions
            .apply_decision(pending.mutation.tool, decision);
        let outcome = if permitted {
            if !self
                .emit(Event::ToolCallStarted {
                    turn_id: turn_id.clone(),
                    tool_call_id: pending.tool_call.id.clone(),
                    tool: pending.mutation.tool,
                    summary: pending.mutation.summary.clone(),
                })
                .await
            {
                return TurnStepOutcome::StopActor;
            }
            tools::apply_mutation(&self.workspace, &pending.mutation).await
        } else {
            tools::ToolOutcome {
                ok: false,
                output: format!(
                    "user denied {} ({})",
                    pending.tool_call.name, pending.mutation.relative_display
                ),
            }
        };

        if !self
            .record_and_emit_tool_result(
                &turn_id,
                &pending.tool_call,
                pending.mutation.tool,
                outcome,
                &mut turn_messages,
            )
            .await
        {
            return TurnStepOutcome::StopActor;
        }

        self.process_tool_queue(turn_id, step_count, turn_messages, pending.remaining_calls)
            .await
    }

    async fn process_tool_queue(
        &mut self,
        turn_id: TurnId,
        step_count: usize,
        mut turn_messages: Vec<Message>,
        mut queue: VecDeque<ToolCallRequest>,
    ) -> TurnStepOutcome {
        while let Some(call) = queue.pop_front() {
            match tools::prepare_tool_call(&self.workspace, &call.name, &call.arguments_json).await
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
                    if !self
                        .record_and_emit_tool_result(
                            &turn_id,
                            &call,
                            tool,
                            outcome,
                            &mut turn_messages,
                        )
                        .await
                    {
                        return TurnStepOutcome::StopActor;
                    }
                }
                PreparedTool::Mutation(mutation) => match self.permissions.check(mutation.tool) {
                    PermissionCheck::Allowed => {
                        if !self
                            .emit(Event::ToolCallStarted {
                                turn_id: turn_id.clone(),
                                tool_call_id: call.id.clone(),
                                tool: mutation.tool,
                                summary: mutation.summary.clone(),
                            })
                            .await
                        {
                            return TurnStepOutcome::StopActor;
                        }
                        let outcome = tools::apply_mutation(&self.workspace, &mutation).await;
                        if !self
                            .record_and_emit_tool_result(
                                &turn_id,
                                &call,
                                mutation.tool,
                                outcome,
                                &mut turn_messages,
                            )
                            .await
                        {
                            return TurnStepOutcome::StopActor;
                        }
                    }
                    PermissionCheck::NeedsApproval => {
                        let request = ApprovalRequest {
                            tool_call_id: call.id.clone(),
                            tool: mutation.tool,
                            summary: mutation.summary.clone(),
                            diff_preview: Some(mutation.diff_preview.clone()),
                        };
                        if !self
                            .emit(Event::ApprovalRequested {
                                turn_id: turn_id.clone(),
                                request,
                            })
                            .await
                        {
                            return TurnStepOutcome::StopActor;
                        }
                        return TurnStepOutcome::Continue(Box::new(ActiveTurn {
                            turn_id,
                            step_count,
                            turn_messages,
                            phase: TurnPhase::AwaitingApproval(PendingApproval {
                                tool_call: call,
                                mutation,
                                remaining_calls: queue,
                            }),
                        }));
                    }
                },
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

    async fn record_and_emit_tool_result(
        &mut self,
        turn_id: &TurnId,
        call: &ToolCallRequest,
        tool: oops_proto::ToolKind,
        outcome: tools::ToolOutcome,
        turn_messages: &mut Vec<Message>,
    ) -> bool {
        let _ = self
            .journal
            .append(JournalPayload::ToolResult {
                turn_id: turn_id.clone(),
                tool_call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
            })
            .await;

        turn_messages.push(Message::Tool {
            tool_call_id: call.id.clone(),
            content: outcome.output.clone(),
        });

        self.emit(Event::ToolCallCompleted {
            turn_id: turn_id.clone(),
            tool_call_id: call.id.clone(),
            tool,
            ok: outcome.ok,
            output: outcome.output,
        })
        .await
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
        let _ = self
            .journal
            .append(JournalPayload::TurnFailed {
                turn_id: turn_id.clone(),
                reason: reason.clone(),
            })
            .await;
        self.emit(Event::TurnFailed { turn_id, reason }).await
    }

    async fn emit_turn_failed_only(&self, turn_id: TurnId, reason: String) -> TurnStepOutcome {
        if self.emit(Event::TurnFailed { turn_id, reason }).await {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }

    async fn reject_concurrent_prompt(&self) -> bool {
        self.emit(Event::TurnFailed {
            turn_id: TurnId::generate(),
            reason: "another turn is already in progress".to_string(),
        })
        .await
    }

    async fn abort_stream(mut step: StreamingStep) {
        step.cancel.cancel();
        step.delta_rx.close();
        let _ = step.task.await;
    }

    async fn emit(&self, event: Event) -> bool {
        tokio::select! {
            () = self.cancel.cancelled() => false,
            res = self.event_tx.send(event) => res.is_ok(),
        }
    }
}
