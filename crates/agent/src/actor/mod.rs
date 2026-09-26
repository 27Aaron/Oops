mod approval;
mod batch;
mod compact;
mod helpers;
mod local_shell;
pub(crate) mod rewind;
mod turn;

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{
    Command, Config, Event, HistoryItem, JournalPayload, ProviderKind, ReasoningEffort, SessionId,
    ThinkingBlock, TokenUsage, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::bg_tasks::{BackgroundTaskManager, BgTaskDone, BgTaskOp};
use crate::checkpoint::CheckpointStore;
use crate::journal::{CompletedTurn, SessionJournal};
use crate::llm::{Message, Provider, ProviderEvent, ToolCallRequest};
use crate::mcp::McpManager;
use crate::permission::PermissionGate;
use crate::tools::{DynamicToolDefinition, PendingAction, ToolOutcome};
use crate::workspace::Workspace;
use crate::{AgentError, SessionConfig};

const PROVIDER_CHANNEL_CAPACITY: usize = 64;
const TOOL_OUTPUT_CHANNEL_CAPACITY: usize = 32;

struct StreamingStep {
    cancel: CancellationToken,
    delta_rx: mpsc::Receiver<ProviderEvent>,
    task: JoinHandle<Result<(), AgentError>>,
    text_buf: String,
    thinking_buf: String,
    thinking_blocks: Vec<ThinkingBlock>,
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
    output_rx: Option<mpsc::Receiver<String>>,
    task: JoinHandle<ToolOutcome>,
    remaining_calls: VecDeque<ToolCallRequest>,
}

enum TurnPhase {
    Streaming(StreamingStep),
    AwaitingApproval(PendingApproval),
    RunningTool(RunningToolStep),
    RunningToolBatch(batch::RunningToolBatch),
}

pub(super) struct TurnContext {
    pub(super) turn_id: TurnId,
    pub(super) step_count: usize,
    pub(super) turn_messages: Vec<Message>,
    pub(super) turn_usage: TokenUsage,
}

struct ActiveTurn {
    ctx: TurnContext,
    phase: TurnPhase,
}

enum ActiveWork {
    Turn(Box<ActiveTurn>),
    Compacting(compact::CompactingStep),
    LocalShell(local_shell::RunningLocalShell),
}

enum TurnStepOutcome {
    Continue(Box<ActiveTurn>),
    StartCompaction(Box<compact::CompactingStep>),
    StartLocalShell(local_shell::RunningLocalShell),
    Finished,
    StopActor,
}

enum AdmitOutcome {
    ContinueLoop {
        ctx: TurnContext,
        remaining: VecDeque<ToolCallRequest>,
    },
    Return(TurnStepOutcome),
}

enum ToolRecordOutcome {
    Recorded,
    JournalFailed(AgentError),
    ChannelClosed,
}

pub(crate) type ProviderFactory = fn(&Config) -> Result<Arc<dyn Provider>, AgentError>;

pub(crate) struct SessionActor {
    pub(crate) session_id: SessionId,
    pub(crate) nesting_depth: u8,
    pub(crate) config: SessionConfig,
    pub(crate) system_prompt: String,
    pub(crate) loaded_instruction_dirs: HashSet<PathBuf>,
    pub(crate) workspace: Workspace,
    pub(crate) permissions: PermissionGate,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) provider_factory: Option<ProviderFactory>,
    pub(crate) journal: SessionJournal,
    pub(crate) checkpoints: CheckpointStore,
    pub(crate) bg_tasks: BackgroundTaskManager,
    pub(crate) bg_done_rx: mpsc::Receiver<BgTaskDone>,
    pub(crate) mcp: McpManager,
    pub(crate) mcp_tool_defs: Vec<DynamicToolDefinition>,
    pub(crate) compaction_summary: Option<String>,
    pub(crate) active_turns: Vec<CompletedTurn>,
    pub(crate) replayed_items: Vec<HistoryItem>,
    pub(crate) todo_items: Vec<oops_proto::TodoItem>,
    pub(crate) resumed_config_notice: Option<(ProviderKind, String, Option<ReasoningEffort>)>,
    pub(crate) session_usage: TokenUsage,
    pub(crate) latest_context_tokens: u64,
    pub(crate) turn_baseline_context_tokens: Option<u64>,
    pub(crate) cmd_rx: mpsc::Receiver<Command>,
    pub(crate) event_tx: mpsc::Sender<Event>,
    pub(crate) cancel: CancellationToken,
}

impl SessionActor {
    pub(crate) async fn run(mut self) {
        self.run_inner().await;
        self.run_session_end_hooks().await;
        self.mcp.shutdown_all().await;
        // Close and drain completion notifications before joining background tasks so no task can
        // block on `bg_done_tx.send()` during shutdown.
        self.bg_done_rx.close();
        while self.bg_done_rx.try_recv().is_ok() {}
        self.bg_tasks.shutdown_all().await;
    }

    async fn run_inner(&mut self) {
        if !self
            .emit(Event::SessionStarted {
                session_id: self.session_id.clone(),
            })
            .await
        {
            return;
        }
        if !self.run_session_start_hooks().await {
            return;
        }
        if self.config.config.sandbox.enabled {
            let availability = crate::sandbox::detect_sandbox();
            match crate::sandbox::evaluate_startup_check(&self.config.config.sandbox, &availability)
            {
                crate::sandbox::SandboxStartupCheck::FallbackWarning(message)
                | crate::sandbox::SandboxStartupCheck::Error(message) => {
                    if !self.emit(Event::Notice { message }).await {
                        return;
                    }
                }
                crate::sandbox::SandboxStartupCheck::Disabled
                | crate::sandbox::SandboxStartupCheck::Active { .. } => {}
            }
        }
        if self.mcp.has_servers() {
            let errors = self.mcp.connect_all(self.cancel.child_token()).await;
            self.mcp_tool_defs = self.mcp.dynamic_tool_definitions();
            for err in errors {
                if !self.emit(Event::Notice { message: err }).await {
                    return;
                }
            }
        }

        if !self.replayed_items.is_empty() {
            let items = std::mem::take(&mut self.replayed_items);
            if !self.emit(Event::SessionHistory { items }).await {
                return;
            }
        }
        if !self.todo_items.is_empty()
            && !self
                .emit(Event::TodoListUpdated {
                    items: self.todo_items.clone(),
                })
                .await
        {
            return;
        }

        if let Some((provider, model, reasoning_effort)) = self.resumed_config_notice.take()
            && !self
                .emit(Event::ConfigUpdated {
                    provider,
                    model,
                    reasoning_effort,
                })
                .await
        {
            return;
        }

        let mut active_work: Option<ActiveWork> = None;

        loop {
            match active_work.take() {
                Some(ActiveWork::Turn(mut turn)) => match turn.phase {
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
                                        if !self.fail_turn(turn.ctx.turn_id, "turn cancelled".to_string()).await {
                                            break;
                                        }
                                    }
                                    Some(
                                        cmd @ (Command::SubmitPrompt { .. }
                                        | Command::RunLocalShell { .. }
                                        | Command::SwitchModel { .. }
                                        | Command::SwitchProvider { .. }
                                        | Command::SwitchReasoningEffort { .. }
                                        | Command::SwitchPermissionMode { .. }
                                        | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. }),
                                    ) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        if !self.reject_busy_turn_command(&cmd).await {
                                            if let TurnPhase::Streaming(s) = turn.phase {
                                                Self::abort_stream(s).await;
                                            }
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                }
                            }
                            maybe_event = step.delta_rx.recv() => {
                                match maybe_event {
                                    Some(ProviderEvent::TextDelta(delta)) => {
                                        step.text_buf.push_str(&delta);
                                        let turn_id = turn.ctx.turn_id.clone();
                                        if !self.emit(Event::TextDelta { turn_id, delta }).await {
                                            Self::abort_stream(step).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(ProviderEvent::ThinkingDelta(delta)) => {
                                        step.thinking_buf.push_str(&delta);
                                        let turn_id = turn.ctx.turn_id.clone();
                                        if !self.emit(Event::ThinkingDelta { turn_id, delta }).await {
                                            Self::abort_stream(step).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(ProviderEvent::ThinkingBlock(block)) => {
                                        let keep = match &block {
                                            ThinkingBlock::Thinking { text, signature } => {
                                                !text.is_empty()
                                                    || signature
                                                        .as_deref()
                                                        .is_some_and(|s| !s.is_empty())
                                            }
                                            ThinkingBlock::Redacted { data } => !data.is_empty(),
                                        };
                                        if keep {
                                            step.thinking_blocks.push(block);
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(ProviderEvent::ToolCall(call)) => {
                                        step.tool_calls.push(call);
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(ProviderEvent::Usage(step_usage)) => {
                                        self.session_usage.accumulate(step_usage);
                                        turn.ctx.turn_usage.accumulate(step_usage);
                                        self.latest_context_tokens = step_usage.context_tokens();
                                        let turn_id = turn.ctx.turn_id.clone();
                                        if !self
                                            .emit(Event::UsageUpdated {
                                                turn_id,
                                                step_usage,
                                                session_usage: self.session_usage,
                                            })
                                            .await
                                        {
                                            Self::abort_stream(step).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(ProviderEvent::RetryScheduled {
                                        attempt,
                                        max_attempts,
                                        delay_ms,
                                        reason,
                                    }) => {
                                        let turn_id = turn.ctx.turn_id.clone();
                                        if !self
                                            .emit(Event::RetryScheduled {
                                                turn_id,
                                                attempt,
                                                max_attempts,
                                                delay_ms,
                                                reason,
                                            })
                                            .await
                                        {
                                            Self::abort_stream(step).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    None => {
                                        match self.finish_streaming_step(turn.ctx, step).await {
                                            TurnStepOutcome::Continue(next_turn) => active_work = Some(ActiveWork::Turn(next_turn)),
                                            TurnStepOutcome::StartCompaction(compact_step) => active_work = Some(ActiveWork::Compacting(*compact_step)),
                                            TurnStepOutcome::StartLocalShell(shell) => active_work = Some(ActiveWork::LocalShell(shell)),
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
                                        if !self.fail_turn(turn.ctx.turn_id, "turn cancelled".to_string()).await {
                                            break;
                                        }
                                    }
                                    Some(
                                        cmd @ (Command::SubmitPrompt { .. }
                                        | Command::RunLocalShell { .. }
                                        | Command::SwitchModel { .. }
                                        | Command::SwitchProvider { .. }
                                        | Command::SwitchReasoningEffort { .. }
                                        | Command::SwitchPermissionMode { .. }
                                        | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. }),
                                    ) => {
                                        turn.phase = TurnPhase::AwaitingApproval(pending);
                                        if !self.reject_busy_turn_command(&cmd).await {
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(Command::ResolveApproval {
                                        tool_call_id,
                                        decision,
                                        feedback,
                                    }) => {
                                        let resolution = approval::ApprovalResolution {
                                            tool_call_id,
                                            decision,
                                            feedback,
                                        };
                                        match self
                                            .handle_approval(turn.ctx, pending, resolution)
                                            .await
                                        {
                                            TurnStepOutcome::Continue(next_turn) => active_work = Some(ActiveWork::Turn(next_turn)),
                                            TurnStepOutcome::StartCompaction(compact_step) => active_work = Some(ActiveWork::Compacting(*compact_step)),
                                            TurnStepOutcome::StartLocalShell(shell) => active_work = Some(ActiveWork::LocalShell(shell)),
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
                                                &turn.ctx.turn_id,
                                                &tool_call,
                                                tool,
                                                outcome,
                                                &mut turn.ctx.turn_messages,
                                            )
                                            .await
                                        {
                                            ToolRecordOutcome::Recorded => {
                                                if !self
                                                    .fail_turn(
                                                        turn.ctx.turn_id,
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
                                                if !self.fail_turn(turn.ctx.turn_id, reason).await {
                                                    break;
                                                }
                                            }
                                            ToolRecordOutcome::ChannelClosed => break,
                                        }
                                    }
                                    Some(
                                        cmd @ (Command::SubmitPrompt { .. }
                                        | Command::RunLocalShell { .. }
                                        | Command::SwitchModel { .. }
                                        | Command::SwitchProvider { .. }
                                        | Command::SwitchReasoningEffort { .. }
                                        | Command::SwitchPermissionMode { .. }
                                        | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. }),
                                    ) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        if !self.reject_busy_turn_command(&cmd).await {
                                            if let TurnPhase::RunningTool(r) = turn.phase {
                                                Self::abort_running_tool(r).await;
                                            }
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                }
                            }
                            maybe_delta = recv_optional_output(&mut running.output_rx), if running.output_rx.is_some() => {
                                match maybe_delta {
                                    Some(delta) => {
                                        if !self
                                            .emit(Event::ToolOutputDelta {
                                                turn_id: turn.ctx.turn_id.clone(),
                                                tool_call_id: running.tool_call.id.clone(),
                                                delta,
                                            })
                                            .await
                                        {
                                            Self::abort_running_tool(running).await;
                                            break;
                                        }
                                        turn.phase = TurnPhase::RunningTool(running);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    None => {
                                        running.output_rx = None;
                                        turn.phase = TurnPhase::RunningTool(running);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                }
                            }
                            join_res = &mut running.task => {
                                let mut channel_alive = true;
                                if let Some(rx) = &mut running.output_rx {
                                    while let Ok(delta) = rx.try_recv() {
                                        if !self
                                            .emit(Event::ToolOutputDelta {
                                                turn_id: turn.ctx.turn_id.clone(),
                                                tool_call_id: running.tool_call.id.clone(),
                                                delta,
                                            })
                                            .await
                                        {
                                            channel_alive = false;
                                            break;
                                        }
                                    }
                                }
                                if !channel_alive {
                                    break;
                                }
                                let outcome = join_res.unwrap_or_else(|_| ToolOutcome {
                                    ok: false,
                                    output: "tool task terminated unexpectedly".to_string(),
                                });
                                match self
                                    .record_and_emit_tool_result(
                                        &turn.ctx.turn_id,
                                        &running.tool_call,
                                        running.tool,
                                        outcome,
                                        &mut turn.ctx.turn_messages,
                                    )
                                    .await
                                {
                                    ToolRecordOutcome::Recorded => {}
                                    ToolRecordOutcome::JournalFailed(err) => {
                                        if matches!(
                                            self.emit_turn_failed_only(turn.ctx.turn_id, err.to_string()).await,
                                            TurnStepOutcome::StopActor
                                        ) {
                                            break;
                                        }
                                        continue;
                                    }
                                    ToolRecordOutcome::ChannelClosed => break,
                                }
                                match self
                                    .process_tool_queue(turn.ctx, running.remaining_calls)
                                    .await
                                {
                                    TurnStepOutcome::Continue(next_turn) => active_work = Some(ActiveWork::Turn(next_turn)),
                                    TurnStepOutcome::StartCompaction(compact_step) => active_work = Some(ActiveWork::Compacting(*compact_step)),
                                    TurnStepOutcome::StartLocalShell(shell) => active_work = Some(ActiveWork::LocalShell(shell)),
                                    TurnStepOutcome::Finished => {}
                                    TurnStepOutcome::StopActor => break,
                                }
                            }
                        }
                    }
                    TurnPhase::RunningToolBatch(mut batch) => {
                        tokio::select! {
                            () = self.cancel.cancelled() => {
                                let _ = Self::abort_readonly_batch(batch).await;
                                break;
                            }
                            maybe_cmd = self.cmd_rx.recv() => {
                                match maybe_cmd {
                                    None => {
                                        let _ = Self::abort_readonly_batch(batch).await;
                                        break;
                                    }
                                    Some(Command::CancelTurn) => {
                                        if !self
                                            .cancel_readonly_batch(
                                                turn.ctx.turn_id,
                                                turn.ctx.turn_messages,
                                                batch,
                                            )
                                            .await
                                        {
                                            break;
                                        }
                                    }
                                    Some(
                                        cmd @ (Command::SubmitPrompt { .. }
                                        | Command::RunLocalShell { .. }
                                        | Command::SwitchModel { .. }
                                        | Command::SwitchProvider { .. }
                                        | Command::SwitchReasoningEffort { .. }
                                        | Command::SwitchPermissionMode { .. }
                                        | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. }),
                                    ) => {
                                        turn.phase = TurnPhase::RunningToolBatch(batch);
                                        if !self.reject_busy_turn_command(&cmd).await {
                                            if let TurnPhase::RunningToolBatch(b) = turn.phase {
                                                let _ = Self::abort_readonly_batch(b).await;
                                            }
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::RunningToolBatch(batch);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                }
                            }
                            join_res = &mut batch.task => {
                                let results = join_res.unwrap_or_default();
                                match self
                                    .finish_readonly_batch(
                                        turn.ctx,
                                        results,
                                        batch.remaining_calls,
                                    )
                                    .await
                                {
                                    TurnStepOutcome::Continue(next_turn) => active_work = Some(ActiveWork::Turn(next_turn)),
                                    TurnStepOutcome::StartCompaction(compact_step) => active_work = Some(ActiveWork::Compacting(*compact_step)),
                                    TurnStepOutcome::StartLocalShell(shell) => active_work = Some(ActiveWork::LocalShell(shell)),
                                    TurnStepOutcome::Finished => {}
                                    TurnStepOutcome::StopActor => break,
                                }
                            }
                        }
                    }
                },
                Some(ActiveWork::Compacting(mut step)) => {
                    tokio::select! {
                        () = self.cancel.cancelled() => {
                            Self::abort_compaction(step).await;
                            break;
                        }
                        maybe_cmd = self.cmd_rx.recv() => {
                            match maybe_cmd {
                                None => {
                                    Self::abort_compaction(step).await;
                                    break;
                                }
                                Some(Command::CancelTurn) => {
                                    let auto = step.auto;
                                    Self::abort_compaction(step).await;
                                    if !self
                                        .emit(Event::ContextCompactionFailed {
                                            reason: "context compaction cancelled".to_string(),
                                            auto,
                                        })
                                        .await
                                    {
                                        break;
                                    }
                                }
                                Some(
                                    cmd @ (Command::SubmitPrompt { .. }
                                    | Command::RunLocalShell { .. }
                                    | Command::SwitchModel { .. }
                                    | Command::SwitchProvider { .. }
                                    | Command::SwitchReasoningEffort { .. }
                                    | Command::SwitchPermissionMode { .. }
                                    | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. }),
                                ) => {
                                    if !self.reject_compacting_command(&cmd).await {
                                        Self::abort_compaction(step).await;
                                        break;
                                    }
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                                Some(Command::ResolveApproval { .. }) => {
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                            }
                        }
                        maybe_event = step.delta_rx.recv() => {
                            match maybe_event {
                                Some(ProviderEvent::TextDelta(delta)) => {
                                    step.summary_buf.push_str(&delta);
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                                Some(ProviderEvent::Usage(usage)) => {
                                    self.session_usage.accumulate(usage);
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                                Some(_) => {
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                                None => {
                                    if !self.finish_compaction(step).await {
                                        break;
                                    }
                                }
                            }
                        }
                    }
                }
                Some(ActiveWork::LocalShell(mut running)) => {
                    tokio::select! {
                        () = self.cancel.cancelled() => {
                            let _ = Self::abort_local_shell(running).await;
                            break;
                        }
                        maybe_cmd = self.cmd_rx.recv() => {
                            match maybe_cmd {
                                None => {
                                    let _ = Self::abort_local_shell(running).await;
                                    break;
                                }
                                Some(Command::CancelTurn) => {
                                    let command = running.command.clone();
                                    let outcome = Self::abort_local_shell(running).await;
                                    if !self.finish_local_shell(command, outcome).await {
                                        break;
                                    }
                                }
                                Some(
                                    Command::SubmitPrompt { .. }
                                    | Command::RunLocalShell { .. }
                                    | Command::SwitchModel { .. }
                                    | Command::SwitchProvider { .. }
                                    | Command::SwitchReasoningEffort { .. }
                                    | Command::SwitchPermissionMode { .. }
                                    | Command::Compact { .. } | Command::Rewind { .. } | Command::BackgroundTaskAction { .. } | Command::McpAction { .. },
                                ) => {
                                    if !self
                                        .emit(Event::CommandRejected {
                                            reason: "a local shell command is already running"
                                                .to_string(),
                                        })
                                        .await
                                    {
                                        let _ = Self::abort_local_shell(running).await;
                                        break;
                                    }
                                    active_work = Some(ActiveWork::LocalShell(running));
                                }
                                Some(Command::ResolveApproval { .. }) => {
                                    active_work = Some(ActiveWork::LocalShell(running));
                                }
                            }
                        }
                        maybe_delta = recv_optional_output(&mut running.output_rx), if running.output_rx.is_some() => {
                            match maybe_delta {
                                Some(delta) => {
                                    if !self.emit(Event::LocalShellOutputDelta { delta }).await {
                                        let _ = Self::abort_local_shell(running).await;
                                        break;
                                    }
                                    active_work = Some(ActiveWork::LocalShell(running));
                                }
                                None => {
                                    running.output_rx = None;
                                    active_work = Some(ActiveWork::LocalShell(running));
                                }
                            }
                        }
                        join_res = &mut running.task => {
                            let mut channel_alive = true;
                            if let Some(rx) = &mut running.output_rx {
                                while let Ok(delta) = rx.try_recv() {
                                    if !self.emit(Event::LocalShellOutputDelta { delta }).await {
                                        channel_alive = false;
                                        break;
                                    }
                                }
                            }
                            if !channel_alive {
                                break;
                            }
                            let outcome = join_res.unwrap_or_else(|_| ToolOutcome {
                                ok: false,
                                output: "local shell task terminated unexpectedly".to_string(),
                            });
                            if !self.finish_local_shell(running.command, outcome).await {
                                break;
                            }
                        }
                    }
                }
                None => {
                    tokio::select! {
                        () = self.cancel.cancelled() => break,
                        Some(done) = self.bg_done_rx.recv() => {
                            if !self
                                .emit(Event::BackgroundTaskCompleted {
                                    task_id: done.task_id,
                                    command: done.command,
                                    ok: done.ok,
                                    exit_code: done.exit_code,
                                    output_tail: done.output_tail,
                                })
                                .await
                            {
                                break;
                            }
                        }
                        maybe_cmd = self.cmd_rx.recv() => {
                            let Some(cmd) = maybe_cmd else {
                                break;
                            };
                            match self.handle_idle_command(cmd).await {
                                TurnStepOutcome::Continue(turn) => active_work = Some(ActiveWork::Turn(turn)),
                                TurnStepOutcome::StartCompaction(step) => active_work = Some(ActiveWork::Compacting(*step)),
                                TurnStepOutcome::StartLocalShell(shell) => active_work = Some(ActiveWork::LocalShell(shell)),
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

                self.turn_baseline_context_tokens = Some(self.latest_context_tokens);
                let turn_messages = vec![Message::User {
                    content: outbound_prompt,
                }];
                let step = self.spawn_model_step(&turn_messages);
                TurnStepOutcome::Continue(Box::new(ActiveTurn {
                    ctx: TurnContext {
                        turn_id,
                        step_count: 1,
                        turn_messages,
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
            Command::BackgroundTaskAction { action, task_id } => {
                let op = match action.trim().to_ascii_lowercase().as_str() {
                    "list" => Ok(BgTaskOp::List),
                    "status" => task_id
                        .filter(|s| !s.trim().is_empty())
                        .map(BgTaskOp::Status)
                        .ok_or_else(|| "task_id required for status".to_string()),
                    "output" => task_id
                        .filter(|s| !s.trim().is_empty())
                        .map(BgTaskOp::Output)
                        .ok_or_else(|| "task_id required for output".to_string()),
                    "kill" => task_id
                        .filter(|s| !s.trim().is_empty())
                        .map(BgTaskOp::Kill)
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
            Command::McpAction { action } => {
                let trimmed = action.trim().to_ascii_lowercase();
                let message = match trimmed.as_str() {
                    "" | "status" | "list" => self.mcp.format_status(),
                    "reload" | "reconnect" => {
                        let report = self.mcp.reload(self.cancel.child_token()).await;
                        self.mcp_tool_defs = self.mcp.dynamic_tool_definitions();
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
            Command::ResolveApproval { .. } | Command::CancelTurn => TurnStepOutcome::Finished,
        }
    }
}

async fn recv_optional_output(rx: &mut Option<mpsc::Receiver<String>>) -> Option<String> {
    match rx {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}
