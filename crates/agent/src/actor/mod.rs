mod approval;
mod batch;
mod compact;
mod helpers;
mod local_shell;
mod rewind;
mod turn;

use helpers::BusyKind;

use std::collections::{HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;

use oops_proto::{
    Command, Config, Event, HistoryItem, ProviderKind, ReasoningEffort, SessionId, ThinkingBlock,
    TokenUsage, TurnFailureKind, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::bg_tasks::{BackgroundTaskManager, BgTaskDone};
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

struct TurnContext {
    turn_id: TurnId,
    step_count: usize,
    raw_prompt: String,
    turn_messages: Vec<Message>,
    history_items: Vec<HistoryItem>,
    turn_usage: TokenUsage,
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
    Cancelled,
    JournalFailed(AgentError),
    ChannelClosed,
}

pub(crate) type ProviderFactory = fn(&Config) -> Result<Arc<dyn Provider>, AgentError>;

pub(crate) struct SessionActorInit {
    pub(crate) session_id: SessionId,
    pub(crate) nesting_depth: u8,
    pub(crate) config: SessionConfig,
    pub(crate) system_prompt: String,
    pub(crate) session_context_index: Option<String>,
    pub(crate) workspace: Workspace,
    pub(crate) permissions: PermissionGate,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) provider_factory: Option<ProviderFactory>,
    pub(crate) journal: SessionJournal,
    pub(crate) checkpoints: CheckpointStore,
    pub(crate) compaction_summary: Option<String>,
    pub(crate) active_turns: Vec<CompletedTurn>,
    pub(crate) replayed_items: Vec<HistoryItem>,
    pub(crate) todo_items: Vec<oops_proto::TodoItem>,
    pub(crate) resumed_config_notice: Option<(ProviderKind, String, Option<ReasoningEffort>)>,
    pub(crate) session_usage: TokenUsage,
    pub(crate) cmd_rx: mpsc::Receiver<Command>,
    pub(crate) event_tx: mpsc::Sender<Event>,
    pub(crate) cancel: CancellationToken,
}

pub(crate) struct SessionActor {
    session_id: SessionId,
    nesting_depth: u8,
    config: SessionConfig,
    system_prompt: String,
    session_context_index: Option<String>,
    loaded_instruction_dirs: HashSet<PathBuf>,
    workspace: Workspace,
    permissions: PermissionGate,
    provider: Arc<dyn Provider>,
    provider_factory: Option<ProviderFactory>,
    journal: SessionJournal,
    checkpoints: CheckpointStore,
    bg_tasks: BackgroundTaskManager,
    bg_done_rx: mpsc::Receiver<BgTaskDone>,
    mcp: Arc<tokio::sync::Mutex<McpManager>>,
    mcp_tool_defs: Vec<DynamicToolDefinition>,
    compaction_summary: Option<String>,
    active_turns: Vec<CompletedTurn>,
    replayed_items: Vec<HistoryItem>,
    todo_items: Vec<oops_proto::TodoItem>,
    resumed_config_notice: Option<(ProviderKind, String, Option<ReasoningEffort>)>,
    session_usage: TokenUsage,
    latest_context_tokens: u64,
    turn_baseline_context_tokens: Option<u64>,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
    cancel: CancellationToken,
}

impl SessionActor {
    pub(crate) fn spawn(init: SessionActorInit) -> JoinHandle<()> {
        let (bg_done_tx, bg_done_rx) = mpsc::channel(16);
        let bg_tasks = BackgroundTaskManager::new(init.cancel.clone(), bg_done_tx);
        let mcp_servers = if init.nesting_depth == 0 {
            init.config.config.mcp_servers.clone()
        } else {
            std::collections::BTreeMap::new()
        };
        let mcp = Arc::new(tokio::sync::Mutex::new(McpManager::new(
            init.workspace.root().to_path_buf(),
            mcp_servers,
        )));
        let actor = Self {
            session_id: init.session_id,
            nesting_depth: init.nesting_depth,
            config: init.config,
            system_prompt: init.system_prompt,
            session_context_index: init.session_context_index,
            loaded_instruction_dirs: HashSet::new(),
            workspace: init.workspace,
            permissions: init.permissions,
            provider: init.provider,
            provider_factory: init.provider_factory,
            journal: init.journal,
            checkpoints: init.checkpoints,
            bg_tasks,
            bg_done_rx,
            mcp,
            mcp_tool_defs: Vec::new(),
            compaction_summary: init.compaction_summary,
            active_turns: init.active_turns,
            replayed_items: init.replayed_items,
            todo_items: init.todo_items,
            resumed_config_notice: init.resumed_config_notice,
            session_usage: init.session_usage,
            latest_context_tokens: 0,
            turn_baseline_context_tokens: None,
            cmd_rx: init.cmd_rx,
            event_tx: init.event_tx,
            cancel: init.cancel,
        };
        tokio::spawn(actor.run())
    }

    async fn run(mut self) {
        self.run_inner().await;
        if self.nesting_depth == 0 {
            self.run_session_end_hooks().await;
            self.mcp.lock().await.shutdown_all().await;
        }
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
        if self.nesting_depth == 0 && !self.run_session_start_hooks().await {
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
        if self.nesting_depth == 0 {
            let mut mcp = self.mcp.lock().await;
            if mcp.has_servers() {
                let errors = mcp.connect_all(self.cancel.child_token()).await;
                self.mcp_tool_defs = mcp.dynamic_tool_definitions();
                drop(mcp);
                for err in errors {
                    if !self.emit(Event::Notice { message: err }).await {
                        return;
                    }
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
        if self.nesting_depth == 0
            && !self.session_usage.is_empty()
            && !self
                .emit(Event::SessionUsageRestored {
                    session_usage: self.session_usage,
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
                                        if !self
                                            .fail_turn(
                                                turn.ctx.turn_id,
                                                TurnFailureKind::Cancelled,
                                                "turn cancelled".to_string(),
                                            )
                                            .await
                                        {
                                            break;
                                        }
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(cmd) => {
                                        turn.phase = TurnPhase::Streaming(step);
                                        if !self.reject_busy_command(BusyKind::Turn, &cmd).await {
                                            if let TurnPhase::Streaming(s) = turn.phase {
                                                Self::abort_stream(s).await;
                                            }
                                            break;
                                        }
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
                                        let outcome = self.finish_streaming_step(turn.ctx, step).await;
                                        if !apply_step_outcome(&mut active_work, outcome) {
                                            break;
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
                                        if !self
                                            .fail_turn(
                                                turn.ctx.turn_id,
                                                TurnFailureKind::Cancelled,
                                                "turn cancelled".to_string(),
                                            )
                                            .await
                                        {
                                            break;
                                        }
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
                                        let outcome = self
                                            .handle_approval(turn.ctx, pending, resolution)
                                            .await;
                                        if !apply_step_outcome(&mut active_work, outcome) {
                                            break;
                                        }
                                    }
                                    Some(cmd) => {
                                        turn.phase = TurnPhase::AwaitingApproval(pending);
                                        if !self.reject_busy_command(BusyKind::Turn, &cmd).await {
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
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
                                            .record_and_emit_tool_result_inner(
                                                &mut turn.ctx,
                                                &tool_call,
                                                tool,
                                                outcome,
                                                false,
                                            )
                                            .await
                                        {
                                            ToolRecordOutcome::Recorded
                                            | ToolRecordOutcome::Cancelled => {
                                                if !self
                                                    .fail_turn(
                                                        turn.ctx.turn_id,
                                                        TurnFailureKind::Cancelled,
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
                                                if !self
                                                    .fail_turn(
                                                        turn.ctx.turn_id,
                                                        TurnFailureKind::Cancelled,
                                                        reason,
                                                    )
                                                    .await
                                                {
                                                    break;
                                                }
                                            }
                                            ToolRecordOutcome::ChannelClosed => break,
                                        }
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(cmd) => {
                                        turn.phase = TurnPhase::RunningTool(running);
                                        if !self.reject_busy_command(BusyKind::Turn, &cmd).await {
                                            if let TurnPhase::RunningTool(r) = turn.phase {
                                                Self::abort_running_tool(r).await;
                                            }
                                            break;
                                        }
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
                                        &mut turn.ctx,
                                        &running.tool_call,
                                        running.tool,
                                        outcome,
                                    )
                                    .await
                                {
                                    ToolRecordOutcome::Recorded => {}
                                    ToolRecordOutcome::Cancelled => {
                                        if !self
                                            .fail_turn(
                                                turn.ctx.turn_id,
                                                TurnFailureKind::Cancelled,
                                                "turn cancelled".to_string(),
                                            )
                                            .await
                                        {
                                            break;
                                        }
                                        continue;
                                    }
                                    ToolRecordOutcome::JournalFailed(err) => {
                                        if matches!(
                                            self.emit_turn_failed_only(
                                                turn.ctx.turn_id,
                                                TurnFailureKind::Other,
                                                err.to_string(),
                                            )
                                            .await,
                                            TurnStepOutcome::StopActor
                                        ) {
                                            break;
                                        }
                                        continue;
                                    }
                                    ToolRecordOutcome::ChannelClosed => break,
                                }
                                let outcome = self
                                    .process_tool_queue(turn.ctx, running.remaining_calls)
                                    .await;
                                if !apply_step_outcome(&mut active_work, outcome) {
                                    break;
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
                                        if !self.cancel_readonly_batch(turn.ctx, batch).await {
                                            break;
                                        }
                                    }
                                    Some(Command::ResolveApproval { .. }) => {
                                        turn.phase = TurnPhase::RunningToolBatch(batch);
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                    Some(cmd) => {
                                        turn.phase = TurnPhase::RunningToolBatch(batch);
                                        if !self.reject_busy_command(BusyKind::Turn, &cmd).await {
                                            if let TurnPhase::RunningToolBatch(b) = turn.phase {
                                                let _ = Self::abort_readonly_batch(b).await;
                                            }
                                            break;
                                        }
                                        active_work = Some(ActiveWork::Turn(turn));
                                    }
                                }
                            }
                            join_res = &mut batch.task => {
                                let results = join_res.unwrap_or_default();
                                let outcome = self
                                    .finish_readonly_batch(
                                        turn.ctx,
                                        results,
                                        batch.deferred,
                                        batch.remaining_calls,
                                    )
                                    .await;
                                if !apply_step_outcome(&mut active_work, outcome) {
                                    break;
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
                                Some(Command::ResolveApproval { .. }) => {
                                    active_work = Some(ActiveWork::Compacting(step));
                                }
                                Some(cmd) => {
                                    if !self.reject_busy_command(BusyKind::Compacting, &cmd).await {
                                        Self::abort_compaction(step).await;
                                        break;
                                    }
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
                                Some(Command::ResolveApproval { .. }) => {
                                    active_work = Some(ActiveWork::LocalShell(running));
                                }
                                Some(cmd) => {
                                    if !self.reject_busy_command(BusyKind::LocalShell, &cmd).await {
                                        let _ = Self::abort_local_shell(running).await;
                                        break;
                                    }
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
                            let outcome = self.handle_idle_command(cmd).await;
                            if !apply_step_outcome(&mut active_work, outcome) {
                                break;
                            }
                        }
                    }
                }
            }
        }
    }
}

fn apply_step_outcome(active_work: &mut Option<ActiveWork>, outcome: TurnStepOutcome) -> bool {
    match outcome {
        TurnStepOutcome::Continue(turn) => {
            *active_work = Some(ActiveWork::Turn(turn));
            true
        }
        TurnStepOutcome::StartCompaction(step) => {
            *active_work = Some(ActiveWork::Compacting(*step));
            true
        }
        TurnStepOutcome::StartLocalShell(shell) => {
            *active_work = Some(ActiveWork::LocalShell(shell));
            true
        }
        TurnStepOutcome::Finished => true,
        TurnStepOutcome::StopActor => false,
    }
}

async fn recv_optional_output(rx: &mut Option<mpsc::Receiver<String>>) -> Option<String> {
    match rx {
        Some(receiver) => receiver.recv().await,
        None => None,
    }
}
