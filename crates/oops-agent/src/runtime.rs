use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::join_all;
use oops_proto::{
    ApprovalDecision, Command, ContentBlock, Event, Message, OopsError, PermissionMode, Role,
    StopReason, ThinkingConfig, TokenUsage, ToolCallId, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::compact::summarize_messages;
use crate::config::{DEFAULT_KEEP_RECENT_TOKENS, ResolvedProviderConfig};
use crate::instructions::load_workspace_instructions;
use crate::llm::{CompletionRequest, DEFAULT_SYSTEM_PROMPT, LlmProvider};
use crate::permission::{PermissionOutcome, PermissionPolicy, PermissionRequest};
use crate::session::SessionTimeline;
use crate::tools::{ToolContext, ToolOutput, ToolRegistry, default_tools};
use crate::workspace::WorkspaceRoot;

const COMMAND_CHANNEL_CAPACITY: usize = 32;
const EVENT_CHANNEL_CAPACITY: usize = 256;

pub struct SessionConfig {
    pub workspace: WorkspaceRoot,
    pub system_prompt: String,
    pub max_tokens: u32,
    pub max_turns: usize,
    pub context_window: u64,
    pub keep_recent_tokens: u64,
    pub thinking: Option<ThinkingConfig>,
    pub tools: ToolRegistry,
    pub permission_mode: PermissionMode,
    pub timeline: SessionTimeline,
}

impl SessionConfig {
    pub fn from_provider_config(config: &ResolvedProviderConfig, workspace: WorkspaceRoot) -> Self {
        let instructions = load_workspace_instructions(&workspace);
        Self::from_provider_config_with_instructions(config, workspace, instructions.as_deref())
    }

    /// 使用调用方已加载的 `AGENTS.md` 文本构造配置，避免启动阶段重复读盘。
    pub fn from_provider_config_with_instructions(
        config: &ResolvedProviderConfig,
        workspace: WorkspaceRoot,
        instructions: Option<&str>,
    ) -> Self {
        let mut system_prompt = format!(
            "{DEFAULT_SYSTEM_PROMPT}\nWorkspace root: {}",
            workspace.path().display()
        );
        if let Some(instructions) = instructions {
            system_prompt.push_str("\n\n# Project Instructions (AGENTS.md)\n");
            system_prompt.push_str(instructions);
        }
        Self {
            workspace,
            system_prompt,
            max_tokens: config.max_tokens,
            max_turns: config.max_turns.max(1),
            context_window: config.context_window,
            keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
            thinking: config.thinking,
            tools: default_tools(),
            permission_mode: PermissionMode::Default,
            timeline: SessionTimeline::default(),
        }
    }
}

pub struct SessionHandle {
    pub commands: mpsc::Sender<Command>,
    pub events: mpsc::Receiver<Event>,
    task: Option<JoinHandle<()>>,
}

impl SessionHandle {
    /// 由通道对构造句柄（用于测试与外部桩实现）。
    pub fn from_channels(commands: mpsc::Sender<Command>, events: mpsc::Receiver<Event>) -> Self {
        Self {
            commands,
            events,
            task: None,
        }
    }

    /// 发送关机指令并等待 Session Actor 任务优雅退出（发送期间并发排空事件防止通道满死锁）。
    pub async fn shutdown(self) {
        let Self {
            commands,
            mut events,
            task,
        } = self;
        let mut queue = VecDeque::from([Command::Shutdown]);
        drain_and_send_commands(&commands, &mut events, &mut queue).await;
        drop(commands);
        drop(events);
        if let Some(task) = task {
            let _ = task.await;
        }
    }

    /// 在超时预算内排空事件、发送 `Command::Shutdown` 并等待 Actor 退出。
    pub async fn shutdown_with_timeout(self, timeout: Duration) {
        self.shutdown_with_pending(std::iter::empty(), timeout)
            .await;
    }

    /// 在超时预算内先冲刷待发命令队列再确保发送 `Command::Shutdown`，期间并发排空事件避免双向背压死锁。
    pub async fn shutdown_with_pending(
        self,
        pending: impl IntoIterator<Item = Command>,
        timeout: Duration,
    ) {
        let Self {
            commands,
            mut events,
            task,
        } = self;
        let mut queue: VecDeque<Command> = pending.into_iter().collect();
        if !queue.iter().any(|cmd| matches!(cmd, Command::Shutdown)) {
            queue.push_back(Command::Shutdown);
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let _ = tokio::time::timeout_at(
            deadline,
            drain_and_send_commands(&commands, &mut events, &mut queue),
        )
        .await;
        drop(commands);
        drop(events);
        if let Some(task) = task {
            let _ = tokio::time::timeout_at(deadline, task).await;
        }
    }

    /// 在事件通道自然关闭后，在超时预算内等待 Session Actor 任务收尾退出。
    pub async fn wait_quiescent(self, timeout: Duration) {
        if let Some(task) = self.task {
            let _ = tokio::time::timeout(timeout, task).await;
        }
    }
}

async fn drain_and_send_commands(
    commands: &mpsc::Sender<Command>,
    events: &mut mpsc::Receiver<Event>,
    queue: &mut VecDeque<Command>,
) {
    while !queue.is_empty() {
        tokio::select! {
            permit = commands.reserve() => {
                match permit {
                    Ok(permit) => {
                        if let Some(cmd) = queue.pop_front() {
                            permit.send(cmd);
                        }
                    }
                    Err(_) => break,
                }
            }
            maybe_ev = events.recv() => {
                if maybe_ev.is_none() {
                    break;
                }
            }
        }
    }
}

/// 启动独占会话状态的 Tokio Actor。
pub fn spawn_session(provider: Arc<dyn LlmProvider>, config: SessionConfig) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    let task = tokio::spawn(SessionActor::new(provider, config, cmd_rx, event_tx).run());

    SessionHandle {
        commands: cmd_tx,
        events: event_rx,
        task: Some(task),
    }
}

struct PendingToolCall {
    id: ToolCallId,
    name: String,
    input_json: String,
}

enum ApprovalWaitResult {
    Approved,
    Denied(String),
    Cancelled,
    Steered,
}

enum CompactionOutcome {
    Completed,
    Cancelled,
    Shutdown,
}

struct SessionActor {
    provider: Arc<dyn LlmProvider>,
    config: SessionConfig,
    timeline: SessionTimeline,
    policy: PermissionPolicy,
    tool_specs: Vec<oops_proto::ToolSpec>,
    max_turns: usize,
    turn_seq: u64,
    follow_ups: VecDeque<String>,
    cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
    cmd_closed: bool,
    event_closed: bool,
    draining: bool,
    shutdown: bool,
}

impl SessionActor {
    fn new(
        provider: Arc<dyn LlmProvider>,
        mut config: SessionConfig,
        cmd_rx: mpsc::Receiver<Command>,
        event_tx: mpsc::Sender<Event>,
    ) -> Self {
        let timeline = std::mem::take(&mut config.timeline);
        let policy = PermissionPolicy::new(
            config.permission_mode,
            config.workspace.clone(),
            config.tools.clone(),
        );
        let tool_specs = config.tools.specs();
        let max_turns = config.max_turns.max(1);
        Self {
            provider,
            config,
            timeline,
            policy,
            tool_specs,
            max_turns,
            turn_seq: 0,
            follow_ups: VecDeque::new(),
            cmd_rx,
            event_tx,
            cmd_closed: false,
            event_closed: false,
            draining: false,
            shutdown: false,
        }
    }

    async fn run(mut self) {
        if let Some(session_id) = self.timeline.session_id().cloned()
            && !self.send_event(Event::SessionOpened { session_id }).await
        {
            return;
        }

        loop {
            if self.shutdown || self.event_tx.is_closed() {
                break;
            }
            let prompt_text = if let Some(next) = self.follow_ups.pop_front() {
                next
            } else if self.draining {
                break;
            } else {
                let next_cmd = tokio::select! {
                    _ = self.event_tx.closed() => break,
                    cmd = self.cmd_rx.recv() => cmd,
                };
                match next_cmd {
                    Some(Command::Prompt { text })
                    | Some(Command::FollowUp { text })
                    | Some(Command::Steer { text }) => text,
                    Some(Command::SetPermissionMode { mode }) => {
                        self.policy.set_mode(mode);
                        continue;
                    }
                    Some(Command::Compact) => {
                        match self.run_compaction(true, None).await {
                            Ok(CompactionOutcome::Completed) => {}
                            Ok(CompactionOutcome::Cancelled) => {
                                self.follow_ups.clear();
                                if !self.emit_warning("compaction cancelled").await {
                                    break;
                                }
                            }
                            Ok(CompactionOutcome::Shutdown) => break,
                            Err(err) => {
                                if !self.emit_error(&err).await {
                                    break;
                                }
                            }
                        }
                        if self.cmd_closed || self.shutdown {
                            break;
                        }
                        continue;
                    }
                    Some(Command::Tree) => {
                        let ok = match self.timeline.list_tree() {
                            Ok((session_id, head, nodes)) => {
                                self.send_event(Event::SessionTree {
                                    session_id,
                                    head,
                                    nodes,
                                })
                                .await
                            }
                            Err(err) => self.emit_error(&err).await,
                        };
                        if !ok {
                            break;
                        }
                        continue;
                    }
                    Some(Command::Fork { entry_id }) => {
                        let ok = match self.timeline.checkout(&entry_id) {
                            Ok(message_count) => {
                                self.send_event(Event::BranchSwitched {
                                    head: entry_id,
                                    message_count,
                                })
                                .await
                            }
                            Err(err) => self.emit_error(&err).await,
                        };
                        if !ok {
                            break;
                        }
                        continue;
                    }
                    Some(Command::Drain) | Some(Command::Shutdown) | None => break,
                    Some(Command::Cancel) | Some(Command::ApproveTool { .. }) => continue,
                }
            };

            self.turn_seq += 1;
            let turn_id = TurnId::from_seq(self.turn_seq);
            if !self
                .send_event(Event::TurnStarted {
                    turn_id: turn_id.clone(),
                })
                .await
            {
                break;
            }

            if self.run_prompt_turn(&turn_id, prompt_text).await {
                break;
            }
        }
    }

    async fn run_prompt_turn(&mut self, turn_id: &TurnId, prompt_text: String) -> bool {
        let mut turn_usage = TokenUsage::default();
        let mut pending_steer: Option<String> = None;

        if let Some(stop_actor) = self
            .maybe_auto_compact(turn_id, turn_usage, false, &mut pending_steer)
            .await
        {
            return stop_actor;
        }

        self.timeline.stage_user(Message::user_text(prompt_text));
        let mut initial_user_persisted = false;

        for step in 0..self.max_turns {
            if self.event_tx.is_closed() {
                return true;
            }
            // 多步工具循环中每步前检查是否达到自动压缩阈值。
            if step > 0
                && let Some(stop_actor) = self
                    .maybe_auto_compact(turn_id, turn_usage, true, &mut pending_steer)
                    .await
            {
                return stop_actor;
            }

            let request = CompletionRequest {
                system_prompt: self.config.system_prompt.clone(),
                messages: self.timeline.messages().to_vec(),
                tools: self.tool_specs.clone(),
                max_tokens: self.config.max_tokens,
                thinking: self.config.thinking,
            };

            let cancel = CancellationToken::new();
            let mut cancelled = false;
            let provider = Arc::clone(&self.provider);
            let event_tx = self.event_tx.clone();
            let cancel_for_stream = cancel.clone();
            let llm_res = self
                .poll_cancellable(
                    async move {
                        provider
                            .stream_completion(&request, &event_tx, cancel_for_stream)
                            .await
                    },
                    &cancel,
                    &mut cancelled,
                    Some(&mut pending_steer),
                )
                .await;

            let resp = match llm_res {
                Ok(r) => r,
                Err(OopsError::Cancelled) => {
                    if !initial_user_persisted {
                        self.timeline.unstage_user();
                    } else {
                        let _ = self
                            .timeline
                            .close_trailing_user("[turn cancelled by user]");
                    }
                    self.follow_ups.clear();
                    if !self
                        .send_event(Event::TurnCompleted {
                            turn_id: turn_id.clone(),
                            stop_reason: StopReason::Cancelled,
                            usage: turn_usage,
                        })
                        .await
                    {
                        return true;
                    }
                    return self.shutdown;
                }
                Err(err) => {
                    if !initial_user_persisted {
                        self.timeline.unstage_user();
                    } else {
                        let _ = self
                            .timeline
                            .close_trailing_user("[turn aborted due to error]");
                    }
                    self.follow_ups.clear();
                    if !self.emit_error(&err).await {
                        return true;
                    }
                    return self.shutdown;
                }
            };

            turn_usage.accumulate(resp.usage);
            self.timeline.record_input_tokens(resp.usage.input_tokens);

            // 先将 user + assistant 成对落盘并 flush，避免首轮中途取消留下悬空 user 记录。
            let persist_res = if !initial_user_persisted {
                let res = self
                    .timeline
                    .commit_staged_user_and_assistant(resp.message.clone());
                if res.is_ok() {
                    initial_user_persisted = true;
                }
                res
            } else {
                self.timeline.append_assistant(resp.message.clone())
            };
            if let Err(err) = persist_res {
                self.follow_ups.clear();
                if !self.emit_error(&err).await {
                    return true;
                }
                return self.shutdown;
            }

            let tool_calls = extract_tool_calls(&resp.message);
            if tool_calls.is_empty() {
                if cancelled {
                    self.follow_ups.clear();
                    let _ = pending_steer.take();
                } else if let Some(steer_text) = pending_steer.take() {
                    self.follow_ups.push_front(steer_text);
                }
                if !self
                    .send_event(Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: if cancelled {
                            StopReason::Cancelled
                        } else {
                            resp.stop_reason
                        },
                        usage: turn_usage,
                    })
                    .await
                {
                    return true;
                }
                return self.shutdown;
            }

            // 达到轮次上限时补齐错误 ToolResult 与合成 Assistant 并落盘，确保恢复会话时协议配对合法。
            if step + 1 >= self.max_turns {
                let mut blocks = Vec::with_capacity(tool_calls.len());
                for call in tool_calls {
                    let msg = format!("max_turns limit reached ({})", self.max_turns);
                    blocks.push(ContentBlock::ToolResult {
                        tool_use_id: call.id.clone(),
                        content: msg.clone(),
                        is_error: true,
                    });
                    if !self
                        .send_event(Event::ToolExecutionCompleted {
                            id: call.id,
                            name: call.name,
                            output: msg,
                            is_error: true,
                        })
                        .await
                    {
                        return true;
                    }
                }
                let result_msg = Message {
                    role: Role::User,
                    content: blocks,
                };
                if let Err(err) = self.timeline.append_tool_result_or_close(result_msg) {
                    self.follow_ups.clear();
                    if !self.emit_error(&err).await {
                        return true;
                    }
                    return self.shutdown;
                }
                if let Err(err) = self.timeline.close_trailing_user(format!(
                    "[turn stopped: max_turns limit reached ({})]",
                    self.max_turns
                )) {
                    self.follow_ups.clear();
                    if !self.emit_error(&err).await {
                        return true;
                    }
                    return self.shutdown;
                }
                if !self
                    .send_event(Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: StopReason::MaxTurns,
                        usage: turn_usage,
                    })
                    .await
                {
                    return true;
                }
                return self.shutdown;
            }

            let mut result_blocks: Vec<ContentBlock> = Vec::with_capacity(tool_calls.len() + 1);
            let all_read_only = tool_calls.len() > 1
                && tool_calls.iter().all(|c| {
                    self.config.tools.is_read_only(&c.name)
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
                if !self
                    .drain_pending_commands(&mut cancelled, &mut pending_steer)
                    .await
                {
                    return true;
                }
                if self.event_tx.is_closed() {
                    return true;
                }
                if cancelled {
                    if !self
                        .fill_skipped_tools(&tool_calls, "cancelled by user", &mut result_blocks)
                        .await
                    {
                        return true;
                    }
                } else if pending_steer.is_some() {
                    if !self
                        .fill_skipped_tools(
                            &tool_calls,
                            "skipped due to user steering",
                            &mut result_blocks,
                        )
                        .await
                    {
                        return true;
                    }
                } else {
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
                                None => {
                                    Ok(ToolOutput::err(format!("unknown tool `{}`", call.name)))
                                }
                            }
                        }
                    }));

                    let batch_results = self
                        .poll_cancellable(
                            batch_fut,
                            &batch_cancel,
                            &mut cancelled,
                            Some(&mut pending_steer),
                        )
                        .await;

                    for (call, res) in tool_calls.iter().zip(batch_results) {
                        let out = match res {
                            Ok(o) => o,
                            Err(OopsError::Cancelled) => {
                                cancelled = true;
                                ToolOutput::err("cancelled by user")
                            }
                            Err(err) => ToolOutput::err(err.to_string()),
                        };
                        result_blocks.push(ContentBlock::ToolResult {
                            tool_use_id: call.id.clone(),
                            content: out.content.clone(),
                            is_error: out.is_error,
                        });
                        if !self
                            .send_event(Event::ToolExecutionCompleted {
                                id: call.id.clone(),
                                name: call.name.clone(),
                                output: out.content,
                                is_error: out.is_error,
                            })
                            .await
                        {
                            return true;
                        }
                    }
                }
            } else {
                for (idx, call) in tool_calls.iter().enumerate() {
                    if !self
                        .drain_pending_commands(&mut cancelled, &mut pending_steer)
                        .await
                    {
                        return true;
                    }
                    if self.event_tx.is_closed() {
                        return true;
                    }

                    if cancelled {
                        if !self
                            .fill_skipped_tools(
                                &tool_calls[idx..],
                                "cancelled by user",
                                &mut result_blocks,
                            )
                            .await
                        {
                            return true;
                        }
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
                            return true;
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
                        PermissionOutcome::Deny(reason) => {
                            Err(format!("permission denied: {reason}"))
                        }
                        PermissionOutcome::NeedApproval(preview) => {
                            if !self
                                .send_event(Event::ApprovalRequired {
                                    tool_use_id: call.id.clone(),
                                    tool_name: call.name.clone(),
                                    preview,
                                })
                                .await
                            {
                                return true;
                            }
                            match self.wait_for_approval(&perm_req, &mut pending_steer).await {
                                ApprovalWaitResult::Approved => Ok(()),
                                ApprovalWaitResult::Denied(reason) => Err(reason),
                                ApprovalWaitResult::Cancelled => {
                                    cancelled = true;
                                    if self.event_tx.is_closed() {
                                        return true;
                                    }
                                    if !self
                                        .fill_skipped_tools(
                                            &tool_calls[idx..],
                                            "cancelled by user",
                                            &mut result_blocks,
                                        )
                                        .await
                                    {
                                        return true;
                                    }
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
                                        return true;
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
                                        &mut cancelled,
                                        Some(&mut pending_steer),
                                    )
                                    .await;

                                match exec_res {
                                    Ok(out) => out,
                                    Err(OopsError::Cancelled) => {
                                        cancelled = true;
                                        if self.event_tx.is_closed() {
                                            return true;
                                        }
                                        if !self
                                            .fill_skipped_tools(
                                                &tool_calls[idx..],
                                                "cancelled by user",
                                                &mut result_blocks,
                                            )
                                            .await
                                        {
                                            return true;
                                        }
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
                    if !self
                        .send_event(Event::ToolExecutionCompleted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            output: tool_output.content,
                            is_error: tool_output.is_error,
                        })
                        .await
                    {
                        return true;
                    }
                }
            }

            if cancelled {
                let result_msg = Message {
                    role: Role::User,
                    content: result_blocks,
                };
                if let Err(err) = self.timeline.append_tool_result_or_close(result_msg) {
                    self.follow_ups.clear();
                    let _ = self.emit_error(&err).await;
                    return true;
                }
                if let Err(err) = self
                    .timeline
                    .close_trailing_user("[turn cancelled by user]")
                {
                    self.follow_ups.clear();
                    let _ = self.emit_error(&err).await;
                    return true;
                }
                self.follow_ups.clear();
                if !self
                    .send_event(Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: StopReason::Cancelled,
                        usage: turn_usage,
                    })
                    .await
                {
                    return true;
                }
                return self.shutdown;
            }

            // 拼入同一条 user 消息，保持角色严格交替。
            if let Some(steer_text) = pending_steer.take() {
                result_blocks.push(ContentBlock::Text { text: steer_text });
            }

            let result_msg = Message {
                role: Role::User,
                content: result_blocks,
            };
            if let Err(err) = self.timeline.append_tool_result_or_close(result_msg) {
                self.follow_ups.clear();
                if !self.emit_error(&err).await {
                    return true;
                }
                return self.shutdown;
            }
        }

        self.shutdown
    }

    /// 统一驱动所有可取消异步操作（流式推理、并发/串行工具执行、上下文压缩）并泵取运行中命令。
    async fn poll_cancellable<F, T>(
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
                    if !self
                        .emit_warning("session is draining; ignoring new input")
                        .await
                    {
                        self.event_closed = true;
                        self.shutdown = true;
                        *cancelled = true;
                        if let Some(token) = cancel {
                            token.cancel();
                        }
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
                    if !self
                        .emit_warning("session is draining; ignoring new input")
                        .await
                    {
                        self.event_closed = true;
                        self.shutdown = true;
                        *cancelled = true;
                        if let Some(token) = cancel {
                            token.cancel();
                        }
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
                    self.event_closed = true;
                    self.shutdown = true;
                    *cancelled = true;
                    if let Some(token) = cancel {
                        token.cancel();
                    }
                    return false;
                }
            }
        }
        true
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
                        if !self
                            .emit_warning("session is draining; ignoring new input")
                            .await
                        {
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
                        if !self
                            .emit_warning("session is draining; ignoring new input")
                            .await
                        {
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

    async fn maybe_auto_compact(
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
                    return Some(true);
                }
                None
            }
        }
    }

    async fn run_compaction(
        &mut self,
        emit_noop: bool,
        pending_steer: Option<&mut Option<String>>,
    ) -> Result<CompactionOutcome, OopsError> {
        if self.event_tx.is_closed() {
            return Ok(CompactionOutcome::Shutdown);
        }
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
        let cancel_for_sum = cancel.clone();

        let sum_res = self
            .poll_cancellable(
                async move { summarize_messages(&provider, &prefix, cancel_for_sum).await },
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
        &self,
        calls: &[PendingToolCall],
        reason: &str,
        out_blocks: &mut Vec<ContentBlock>,
    ) -> bool {
        for call in calls {
            out_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: reason.to_owned(),
                is_error: true,
            });
            if !self
                .send_event(Event::ToolExecutionCompleted {
                    id: call.id.clone(),
                    name: call.name.clone(),
                    output: reason.to_owned(),
                    is_error: true,
                })
                .await
            {
                return false;
            }
        }
        true
    }

    async fn send_event(&self, event: Event) -> bool {
        self.event_tx.send(event).await.is_ok()
    }

    async fn emit_error(&self, err: &OopsError) -> bool {
        self.send_event(Event::Error {
            code: err.code(),
            message: err.to_string(),
            retryable: err.is_retryable(),
        })
        .await
    }

    async fn emit_warning(&self, message: impl Into<String>) -> bool {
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

fn extract_tool_calls(message: &Message) -> Vec<PendingToolCall> {
    message
        .content
        .iter()
        .filter_map(|block| match block {
            ContentBlock::ToolUse {
                id,
                name,
                input_json,
            } => Some(PendingToolCall {
                id: id.clone(),
                name: name.clone(),
                input_json: input_json.clone(),
            }),
            _ => None,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use std::fs;

    use oops_proto::EntryId;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use oops_proto::{ApprovalPreview, ToolSpec};

    use super::*;
    use crate::config::DEFAULT_CONTEXT_WINDOW;
    use crate::llm::{BoxFuture, CompletionResponse};
    use crate::session::SessionStore;
    use crate::tools::Tool;

    struct ScriptedProvider {
        responses: Mutex<VecDeque<(u64, CompletionResponse)>>,
        seen_requests: Mutex<Vec<Vec<Message>>>,
    }

    impl ScriptedProvider {
        fn new(items: Vec<(u64, CompletionResponse)>) -> Self {
            Self {
                responses: Mutex::new(items.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl LlmProvider for ScriptedProvider {
        fn stream_completion<'a>(
            &'a self,
            request: &'a CompletionRequest,
            events: &'a mpsc::Sender<Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
            Box::pin(async move {
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push(request.messages.clone());
                let (delay_ms, resp) = self
                    .responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected LLM call");
                if delay_ms > 0 {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
                for block in &resp.message.content {
                    if let ContentBlock::Text { text } = block {
                        let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                    }
                }
                Ok(resp)
            })
        }
    }

    struct SlowEchoTool {
        delay_ms: u64,
    }

    impl Tool for SlowEchoTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "slow_echo".into(),
                description: "echo after delay".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            }
        }

        fn execute<'a>(
            &'a self,
            input_json: &'a str,
            ctx: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
            Box::pin(async move {
                tokio::select! {
                    _ = ctx.cancel.cancelled() => return Err(OopsError::Cancelled),
                    _ = tokio::time::sleep(Duration::from_millis(self.delay_ms)) => {}
                }
                Ok(ToolOutput::ok(format!("echo:{input_json}")))
            })
        }
    }

    fn temp_ws(tag: &str) -> (PathBuf, WorkspaceRoot) {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("oops-rt-{tag}-{nanos}"));
        fs::create_dir_all(&dir).unwrap();
        let ws = WorkspaceRoot::new(&dir).unwrap();
        (dir, ws)
    }

    fn text_resp(text: &str) -> CompletionResponse {
        CompletionResponse {
            message: Message::assistant(vec![ContentBlock::Text { text: text.into() }]),
            stop_reason: StopReason::EndTurn,
            usage: TokenUsage {
                input_tokens: 5,
                output_tokens: 3,
                ..Default::default()
            },
        }
    }

    fn tool_resp(calls: Vec<(&str, &str, &str)>) -> CompletionResponse {
        CompletionResponse {
            message: Message::assistant(
                calls
                    .into_iter()
                    .map(|(id, name, input)| ContentBlock::ToolUse {
                        id: ToolCallId::parse(id).unwrap(),
                        name: name.into(),
                        input_json: input.into(),
                    })
                    .collect(),
            ),
            stop_reason: StopReason::ToolUse,
            usage: TokenUsage {
                input_tokens: 10,
                output_tokens: 4,
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn runs_multi_turn_tool_loop_and_flushes_before_turn_completed() {
        let (dir, ws) = temp_ws("loop");
        fs::write(dir.join("hello.txt"), "world\n").unwrap();
        let store = SessionStore::new(dir.join("sessions"));
        let timeline = store.create(&ws, "test-model").unwrap();
        let session_id = timeline.session_id().unwrap().clone();

        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                0,
                tool_resp(vec![("c1", "read", r#"{"path":"hello.txt"}"#)]),
            ),
            (0, text_resp("file says world")),
        ]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: default_tools(),
                permission_mode: PermissionMode::Default,
                timeline,
            },
        );

        assert!(matches!(
            handle.events.recv().await,
            Some(Event::SessionOpened { .. })
        ));
        handle
            .commands
            .send(Command::Prompt {
                text: "read hello.txt".into(),
            })
            .await
            .unwrap();

        let mut saw_tool_ok = false;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::ToolExecutionCompleted {
                    is_error, output, ..
                } => {
                    assert!(!is_error);
                    assert!(output.contains("1| world"));
                    saw_tool_ok = true;
                }
                Event::TurnCompleted {
                    stop_reason: StopReason::EndTurn,
                    usage,
                    ..
                } => {
                    assert_eq!(usage.input_tokens, 15);
                    assert_eq!(usage.output_tokens, 7);
                    let reopened = store.open(&ws, &session_id).unwrap();
                    assert_eq!(reopened.messages().len(), 4);
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_tool_ok);

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn steer_skips_remaining_tools_and_preserves_role_alternation() {
        let (dir, ws) = temp_ws("steer");
        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                0,
                tool_resp(vec![
                    ("c1", "slow_echo", r#"{"n":1}"#),
                    ("c2", "slow_echo", r#"{"n":2}"#),
                ]),
            ),
            (0, text_resp("redirected")),
        ]));

        let mut handle = spawn_session(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "run both".into(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle
            .commands
            .send(Command::Steer {
                text: "stop and answer".into(),
            })
            .await
            .unwrap();

        let mut results = Vec::new();
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::ToolExecutionCompleted {
                    id,
                    output,
                    is_error,
                    ..
                } => results.push((id, output, is_error)),
                Event::TurnCompleted { .. } => break,
                _ => {}
            }
        }

        assert_eq!(results.len(), 2);
        assert!(!results[0].2);
        assert!(results[1].2);
        assert!(results[1].1.contains("steering"));

        {
            let reqs = provider.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let second_msgs = &reqs[1];
            assert_eq!(second_msgs.len(), 3);
            assert_eq!(second_msgs[2].role, Role::User);
            assert!(matches!(
                second_msgs[2].content.last(),
                Some(ContentBlock::Text { text }) if text == "stop and answer"
            ));
        }

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn follow_up_runs_after_active_turn_and_respects_max_turns() {
        let (dir, ws) = temp_ws("followup");
        let provider = Arc::new(ScriptedProvider::new(vec![
            (60, text_resp("first")),
            (0, text_resp("second")),
        ]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 2,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt { text: "one".into() })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        handle
            .commands
            .send(Command::FollowUp { text: "two".into() })
            .await
            .unwrap();

        let mut texts = Vec::new();
        let mut completed = 0;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::TextDelta { text } => texts.push(text),
                Event::TurnCompleted { .. } => {
                    completed += 1;
                    if completed == 2 {
                        break;
                    }
                }
                _ => {}
            }
        }
        assert_eq!(texts, vec!["first", "second"]);

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn enforces_max_turns_and_cancels_running_tool() {
        let (dir, ws) = temp_ws("cancel_and_limit");
        let provider = Arc::new(ScriptedProvider::new(vec![(
            0,
            tool_resp(vec![("c1", "slow_echo", "{}")]),
        )]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 1,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 10 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt { text: "go".into() })
            .await
            .unwrap();
        let mut stop = None;
        while let Some(ev) = handle.events.recv().await {
            if let Event::TurnCompleted { stop_reason, .. } = ev {
                stop = Some(stop_reason);
                break;
            }
        }
        assert_eq!(stop, Some(StopReason::MaxTurns));
        handle.commands.send(Command::Shutdown).await.unwrap();

        let provider2 = Arc::new(ScriptedProvider::new(vec![(
            0,
            tool_resp(vec![("c1", "slow_echo", "{}")]),
        )]));
        let mut handle2 = spawn_session(
            provider2,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 5_000 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        handle2
            .commands
            .send(Command::Prompt {
                text: "slow".into(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(30)).await;
        handle2.commands.send(Command::Cancel).await.unwrap();

        let mut cancelled_stop = None;
        while let Some(ev) = handle2.events.recv().await {
            if let Event::TurnCompleted { stop_reason, .. } = ev {
                cancelled_stop = Some(stop_reason);
                break;
            }
        }
        assert_eq!(cancelled_stop, Some(StopReason::Cancelled));
        handle2.commands.send(Command::Shutdown).await.unwrap();

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approval_flow_supports_deny_and_allow_session() {
        let (dir, ws) = temp_ws("approval");
        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                0,
                tool_resp(vec![
                    ("c1", "write", r#"{"path":"a.txt","content":"nope"}"#),
                    ("c2", "write", r#"{"path":"b.txt","content":"yes1"}"#),
                    ("c3", "write", r#"{"path":"c.txt","content":"yes2"}"#),
                ]),
            ),
            (0, text_resp("done")),
        ]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: default_tools(),
                permission_mode: PermissionMode::Default,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "write files".into(),
            })
            .await
            .unwrap();

        let mut approval_prompts = 0;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::ApprovalRequired {
                    tool_use_id,
                    tool_name,
                    preview,
                } => {
                    approval_prompts += 1;
                    assert_eq!(tool_name, "write");
                    assert!(matches!(preview, ApprovalPreview::Diff { .. }));
                    let decision = if tool_use_id == ToolCallId::parse("c1").unwrap() {
                        ApprovalDecision::Deny {
                            reason: Some("not a.txt".into()),
                        }
                    } else {
                        ApprovalDecision::AllowSession
                    };
                    handle
                        .commands
                        .send(Command::ApproveTool {
                            tool_use_id,
                            decision,
                        })
                        .await
                        .unwrap();
                }
                Event::TurnCompleted { .. } => break,
                _ => {}
            }
        }

        assert_eq!(approval_prompts, 2);
        assert!(!dir.join("a.txt").exists());
        assert_eq!(fs::read_to_string(dir.join("b.txt")).unwrap(), "yes1");
        assert_eq!(fs::read_to_string(dir.join("c.txt")).unwrap(), "yes2");

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn approval_wait_responds_to_cancel_and_mode_switch() {
        let (dir, ws) = temp_ws("approval_ctrl");
        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                0,
                tool_resp(vec![("c1", "write", r#"{"path":"ok.txt","content":"hi"}"#)]),
            ),
            (0, text_resp("written")),
        ]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: default_tools(),
                permission_mode: PermissionMode::Default,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt { text: "go".into() })
            .await
            .unwrap();

        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::ApprovalRequired { .. } => {
                    handle
                        .commands
                        .send(Command::SetPermissionMode {
                            mode: PermissionMode::AutoEdit,
                        })
                        .await
                        .unwrap();
                }
                Event::TurnCompleted {
                    stop_reason: StopReason::EndTurn,
                    ..
                } => break,
                _ => {}
            }
        }
        assert_eq!(fs::read_to_string(dir.join("ok.txt")).unwrap(), "hi");

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn manual_and_auto_compaction_persists_entry() {
        let (dir, ws) = temp_ws("compact_rt");
        let store = SessionStore::new(dir.join("sessions"));
        let timeline = store.create(&ws, "test-model").unwrap();
        let session_id = timeline.session_id().unwrap().clone();

        let provider = Arc::new(ScriptedProvider::new(vec![
            (0, text_resp("reply 1")),
            (0, text_resp("reply 2")),
            (0, text_resp("compacted summary text")),
            (0, text_resp("reply 3")),
        ]));

        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: 10_000,
                keep_recent_tokens: 10,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline,
            },
        );

        assert!(matches!(
            handle.events.recv().await,
            Some(Event::SessionOpened { .. })
        ));

        for prompt in ["first prompt", "second prompt"] {
            handle
                .commands
                .send(Command::Prompt {
                    text: prompt.into(),
                })
                .await
                .unwrap();
            while let Some(ev) = handle.events.recv().await {
                if matches!(ev, Event::TurnCompleted { .. }) {
                    break;
                }
            }
        }

        handle.commands.send(Command::Compact).await.unwrap();
        let compacted = handle.events.recv().await.unwrap();
        assert!(matches!(
            compacted,
            Event::Compacted {
                entry_id: Some(_),
                kept_messages: 2,
                ..
            }
        ));

        handle
            .commands
            .send(Command::Prompt {
                text: "third prompt".into(),
            })
            .await
            .unwrap();
        while let Some(ev) = handle.events.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }

        let reopened = store.open(&ws, &session_id).unwrap();
        assert!(matches!(
            &reopened.messages()[0].content[0],
            ContentBlock::Text { text } if text.contains("compacted summary text")
        ));
        assert_eq!(
            reopened.messages().last().unwrap(),
            &Message::assistant(vec![ContentBlock::Text {
                text: "reply 3".into(),
            }])
        );

        handle.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    struct CountingSleep {
        sleep: std::pin::Pin<Box<tokio::time::Sleep>>,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Future for CountingSleep {
        type Output = ();

        fn poll(
            mut self: std::pin::Pin<&mut Self>,
            cx: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Self::Output> {
            self.polls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.sleep.as_mut().poll(cx)
        }
    }

    struct UncancelableSlowProvider {
        delay_ms: u64,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl LlmProvider for UncancelableSlowProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: &'a CompletionRequest,
            _events: &'a mpsc::Sender<Event>,
            _cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
            let polls = Arc::clone(&self.polls);
            let delay_ms = self.delay_ms;
            Box::pin(async move {
                CountingSleep {
                    sleep: Box::pin(tokio::time::sleep(Duration::from_millis(delay_ms))),
                    polls,
                }
                .await;
                Ok(text_resp("finished after delay"))
            })
        }
    }

    struct UncancelableSlowTool {
        name: &'static str,
        read_only: bool,
        delay_ms: u64,
        polls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl Tool for UncancelableSlowTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.into(),
                description: "ignores cancel briefly".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            }
        }

        fn capability(&self) -> crate::tools::ToolCapability {
            if self.read_only {
                crate::tools::ToolCapability::ReadOnly
            } else {
                crate::tools::ToolCapability::Restricted
            }
        }

        fn execute<'a>(
            &'a self,
            _input_json: &'a str,
            _ctx: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
            let polls = Arc::clone(&self.polls);
            let delay_ms = self.delay_ms;
            Box::pin(async move {
                CountingSleep {
                    sleep: Box::pin(tokio::time::sleep(Duration::from_millis(delay_ms))),
                    polls,
                }
                .await;
                Ok(ToolOutput::ok("done"))
            })
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn closed_cmd_rx_does_not_busy_loop_in_stream_or_tools() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (dir, ws) = temp_ws("cmd_closed_no_spin");

        // 1. LLM 流式读取期间关闭 cmd_rx：若出现紧循环，polls 会飙升至数万次。
        let stream_polls = Arc::new(AtomicUsize::new(0));
        let provider = Arc::new(UncancelableSlowProvider {
            delay_ms: 60,
            polls: Arc::clone(&stream_polls),
        });
        let handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        let SessionHandle {
            commands,
            mut events,
            ..
        } = handle;
        commands
            .send(Command::Prompt { text: "hi".into() })
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(Event::TurnStarted { .. })
        ));
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(commands);
        let mut saw_completed = false;
        while let Some(ev) = events.recv().await {
            if matches!(
                ev,
                Event::TurnCompleted {
                    stop_reason: StopReason::Cancelled,
                    ..
                }
            ) {
                saw_completed = true;
            }
        }
        assert!(saw_completed);
        assert!(
            stream_polls.load(Ordering::SeqCst) < 20,
            "stream select busy-looped: {} polls",
            stream_polls.load(Ordering::SeqCst)
        );

        // 2. 并行只读工具批执行期间关闭 cmd_rx。
        let batch_polls = Arc::new(AtomicUsize::new(0));
        let provider2 = Arc::new(ScriptedProvider::new(vec![(
            0,
            tool_resp(vec![("c1", "read", "{}"), ("c2", "read", "{}")]),
        )]));
        let handle2 = spawn_session(
            provider2,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(UncancelableSlowTool {
                    name: "read",
                    read_only: true,
                    delay_ms: 60,
                    polls: Arc::clone(&batch_polls),
                })]),
                permission_mode: PermissionMode::Default,
                timeline: SessionTimeline::default(),
            },
        );
        let SessionHandle {
            commands: cmd2,
            events: mut ev2,
            ..
        } = handle2;
        cmd2.send(Command::Prompt {
            text: "batch".into(),
        })
        .await
        .unwrap();
        assert!(matches!(ev2.recv().await, Some(Event::TurnStarted { .. })));
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(cmd2);
        let mut saw_batch_cancel = false;
        while let Some(ev) = ev2.recv().await {
            if matches!(
                ev,
                Event::TurnCompleted {
                    stop_reason: StopReason::Cancelled,
                    ..
                }
            ) {
                saw_batch_cancel = true;
            }
        }
        assert!(saw_batch_cancel);
        assert!(
            batch_polls.load(Ordering::SeqCst) < 40,
            "batch select busy-looped: {} polls",
            batch_polls.load(Ordering::SeqCst)
        );

        // 3. 单工具执行期间关闭 cmd_rx。
        let single_polls = Arc::new(AtomicUsize::new(0));
        let provider3 = Arc::new(ScriptedProvider::new(vec![(
            0,
            tool_resp(vec![("c1", "slow_single", "{}")]),
        )]));
        let handle3 = spawn_session(
            provider3,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(UncancelableSlowTool {
                    name: "slow_single",
                    read_only: false,
                    delay_ms: 60,
                    polls: Arc::clone(&single_polls),
                })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        let SessionHandle {
            commands: cmd3,
            events: mut ev3,
            ..
        } = handle3;
        cmd3.send(Command::Prompt {
            text: "single".into(),
        })
        .await
        .unwrap();
        assert!(matches!(ev3.recv().await, Some(Event::TurnStarted { .. })));
        tokio::time::sleep(Duration::from_millis(10)).await;
        drop(cmd3);
        let mut saw_single_cancel = false;
        while let Some(ev) = ev3.recv().await {
            if matches!(
                ev,
                Event::TurnCompleted {
                    stop_reason: StopReason::Cancelled,
                    ..
                }
            ) {
                saw_single_cancel = true;
            }
        }
        assert!(saw_single_cancel);
        assert!(
            single_polls.load(Ordering::SeqCst) < 20,
            "single tool select busy-looped: {} polls",
            single_polls.load(Ordering::SeqCst)
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn reopen_and_fork_preserve_entry_ids_for_compaction_kept_tail() {
        let (dir, ws) = temp_ws("reopen_fork_compact");
        let store = SessionStore::new(dir.join("sessions"));
        let mut timeline = store.create(&ws, "test-model").unwrap();
        let _e1 = timeline
            .append_message(Message::user_text("turn 1"))
            .unwrap();
        let _e2 = timeline
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "reply 1".into(),
            }]))
            .unwrap();
        let _e3 = timeline
            .append_message(Message::user_text("turn 2"))
            .unwrap();
        let e4 = timeline
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "reply 2".into(),
            }]))
            .unwrap()
            .unwrap();
        let _e5 = timeline
            .append_message(Message::user_text("turn 3"))
            .unwrap();
        let _e6 = timeline
            .append_message(Message::assistant(vec![ContentBlock::Text {
                text: "reply 3".into(),
            }]))
            .unwrap();
        let session_id = timeline.session_id().unwrap().clone();
        drop(timeline);

        // 1. 重开会话后直接压缩，验证 kept_from_entry_id 未丢失，再次重开仍保留尾部。
        let reopened_timeline = store.open(&ws, &session_id).unwrap();
        let provider = Arc::new(ScriptedProvider::new(vec![
            (0, text_resp("summary after reopen")),
            (0, text_resp("summary after fork")),
        ]));
        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: 8,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: reopened_timeline,
            },
        );
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::SessionOpened { .. })
        ));

        handle.commands.send(Command::Compact).await.unwrap();
        let ev = handle.events.recv().await.unwrap();
        assert!(matches!(
            ev,
            Event::Compacted {
                entry_id: Some(_),
                kept_messages: 2,
                ..
            }
        ));

        let after_reopen_compact = store.open(&ws, &session_id).unwrap();
        assert!(
            after_reopen_compact
                .messages()
                .iter()
                .any(|m| *m == Message::user_text("turn 3")),
            "expected kept tail turn 3 after reopen+compact, got: {:?}",
            after_reopen_compact.messages()
        );

        // 2. 分叉到 e4 后压缩，验证分叉后的压缩同样保留 kept tail。
        handle
            .commands
            .send(Command::Fork {
                entry_id: e4.clone(),
            })
            .await
            .unwrap();
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::BranchSwitched {
                message_count: 4,
                ..
            })
        ));

        handle.commands.send(Command::Compact).await.unwrap();
        let ev2 = handle.events.recv().await.unwrap();
        assert!(matches!(
            ev2,
            Event::Compacted {
                entry_id: Some(_),
                kept_messages: 2,
                ..
            }
        ));

        handle.commands.send(Command::Shutdown).await.unwrap();
        while handle.events.recv().await.is_some() {}

        let after_fork_compact = store.open(&ws, &session_id).unwrap();
        assert!(
            after_fork_compact
                .messages()
                .iter()
                .any(|m| *m == Message::user_text("turn 2")),
            "expected kept tail turn 2 after fork+compact, got: {:?}",
            after_fork_compact.messages()
        );

        let _ = fs::remove_dir_all(&dir);
    }

    struct ResultScriptedProvider {
        responses: Mutex<VecDeque<(u64, Result<CompletionResponse, OopsError>)>>,
        seen_requests: Mutex<Vec<Vec<Message>>>,
    }

    impl ResultScriptedProvider {
        fn new(items: Vec<(u64, Result<CompletionResponse, OopsError>)>) -> Self {
            Self {
                responses: Mutex::new(items.into()),
                seen_requests: Mutex::new(Vec::new()),
            }
        }
    }

    impl LlmProvider for ResultScriptedProvider {
        fn stream_completion<'a>(
            &'a self,
            request: &'a CompletionRequest,
            events: &'a mpsc::Sender<Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
            Box::pin(async move {
                self.seen_requests
                    .lock()
                    .unwrap()
                    .push(request.messages.clone());
                let (delay_ms, item) = self
                    .responses
                    .lock()
                    .unwrap()
                    .pop_front()
                    .expect("unexpected LLM call");
                if delay_ms > 0 {
                    tokio::select! {
                        _ = cancel.cancelled() => return Err(OopsError::Cancelled),
                        _ = tokio::time::sleep(Duration::from_millis(delay_ms)) => {}
                    }
                }
                if let Ok(ref resp) = item {
                    for block in &resp.message.content {
                        if let ContentBlock::Text { text } = block {
                            let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                        }
                    }
                }
                item
            })
        }
    }

    fn assert_strict_alternation_and_paired_tools(messages: &[Message]) {
        assert!(!messages.is_empty());
        assert_eq!(messages[0].role, Role::User);
        for pair in messages.windows(2) {
            assert_ne!(
                pair[0].role, pair[1].role,
                "consecutive messages with same role: {messages:?}"
            );
            let tool_uses: Vec<&ToolCallId> = pair[0]
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::ToolUse { id, .. } => Some(id),
                    _ => None,
                })
                .collect();
            if !tool_uses.is_empty() {
                let tool_results: Vec<&ToolCallId> = pair[1]
                    .content
                    .iter()
                    .filter_map(|b| match b {
                        ContentBlock::ToolResult { tool_use_id, .. } => Some(tool_use_id),
                        _ => None,
                    })
                    .collect();
                assert_eq!(tool_uses, tool_results, "unpaired tool_use: {messages:?}");
            }
        }
        assert!(
            !messages
                .last()
                .unwrap()
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. })),
            "dangling tool_use at tail: {messages:?}"
        );
    }

    #[tokio::test]
    async fn multi_turn_continuation_preserves_alternation_after_max_turns_cancel_and_step_error() {
        let (dir, ws) = temp_ws("h7_alternation");
        let store = SessionStore::new(dir.join("sessions"));
        let timeline = store.create(&ws, "test-model").unwrap();
        let session_id = timeline.session_id().unwrap().clone();

        // 1. max_turns 触发后继续下一轮 Prompt。
        let provider = Arc::new(ResultScriptedProvider::new(vec![
            (0, Ok(tool_resp(vec![("c1", "slow_echo", "{}")]))),
            (0, Ok(text_resp("recovered after max_turns"))),
        ]));
        let mut handle = spawn_session(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 1,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 5 })]),
                permission_mode: PermissionMode::Yolo,
                timeline,
            },
        );
        assert!(matches!(
            handle.events.recv().await,
            Some(Event::SessionOpened { .. })
        ));
        handle
            .commands
            .send(Command::Prompt { text: "t1".into() })
            .await
            .unwrap();
        while let Some(ev) = handle.events.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
        handle
            .commands
            .send(Command::Prompt { text: "t2".into() })
            .await
            .unwrap();
        while let Some(ev) = handle.events.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
        {
            let reqs = provider.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            assert_strict_alternation_and_paired_tools(&reqs[1]);
        }
        handle.commands.send(Command::Shutdown).await.unwrap();
        while handle.events.recv().await.is_some() {}
        let reopened = store.open(&ws, &session_id).unwrap();
        assert_strict_alternation_and_paired_tools(reopened.messages());

        // 2. step > 0 LLM 报错 + 工具期取消后继续下一轮 Prompt。
        let provider2 = Arc::new(ResultScriptedProvider::new(vec![
            // Turn 1: step 0 工具成功 -> step 1 LLM 报错。
            (0, Ok(tool_resp(vec![("c2", "slow_echo", "{}")]))),
            (0, Err(OopsError::Network("upstream failed".into()))),
            // Turn 2: 工具执行期间取消。
            (0, Ok(tool_resp(vec![("c3", "slow_echo", "{}")]))),
            // Turn 3: 续聊恢复。
            (0, Ok(text_resp("all good"))),
        ]));
        let mut handle2 = spawn_session(
            Arc::clone(&provider2) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        handle2
            .commands
            .send(Command::Prompt {
                text: "err turn".into(),
            })
            .await
            .unwrap();
        while let Some(ev) = handle2.events.recv().await {
            if matches!(ev, Event::Error { .. }) {
                break;
            }
        }
        handle2
            .commands
            .send(Command::Prompt {
                text: "cancel tool turn".into(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle2.commands.send(Command::Cancel).await.unwrap();
        while let Some(ev) = handle2.events.recv().await {
            if matches!(
                ev,
                Event::TurnCompleted {
                    stop_reason: StopReason::Cancelled,
                    ..
                }
            ) {
                break;
            }
        }
        handle2
            .commands
            .send(Command::Prompt {
                text: "final continue".into(),
            })
            .await
            .unwrap();
        while let Some(ev) = handle2.events.recv().await {
            if matches!(ev, Event::TurnCompleted { .. }) {
                break;
            }
        }
        {
            let reqs = provider2.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 4);
            for req in reqs.iter() {
                assert_strict_alternation_and_paired_tools(req);
            }
        }
        handle2.commands.send(Command::Shutdown).await.unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn auto_compact_failure_emits_warning_and_fatal_error_clears_follow_ups() {
        let (dir, ws) = temp_ws("h8_warning_and_followups");

        // 1. 触发自动压缩但摘要请求失败：必须发 Warning 而非 Error，并继续正常完成 turn。
        let provider = Arc::new(ResultScriptedProvider::new(vec![
            (0, Err(OopsError::Network("summary timeout".into()))),
            (0, Ok(text_resp("turn succeeded anyway"))),
        ]));
        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: 100,
                keep_recent_tokens: 10,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::in_memory(vec![
                    Message::user_text("a".repeat(200)),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "b".repeat(200),
                    }]),
                    Message::user_text("recent u"),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "recent a".into(),
                    }]),
                ]),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "next".into(),
            })
            .await
            .unwrap();

        let mut saw_warning = false;
        let mut saw_error = false;
        let mut saw_completed = false;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::Warning { message } => {
                    assert!(message.contains("auto compaction failed"));
                    saw_warning = true;
                }
                Event::Error { .. } => saw_error = true,
                Event::TurnCompleted {
                    stop_reason: StopReason::EndTurn,
                    ..
                } => {
                    saw_completed = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_warning);
        assert!(!saw_error);
        assert!(saw_completed);
        handle.commands.send(Command::Shutdown).await.unwrap();

        // 2. 致命 Error 退出路径必须清空排队中的 follow_ups。
        let provider2 = Arc::new(ResultScriptedProvider::new(vec![(
            60,
            Err(OopsError::Network("fatal llm failure".into())),
        )]));
        let mut handle2 = spawn_session(
            Arc::clone(&provider2) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        handle2
            .commands
            .send(Command::Prompt {
                text: "will fail".into(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(15)).await;
        handle2
            .commands
            .send(Command::FollowUp {
                text: "should be dropped".into(),
            })
            .await
            .unwrap();

        let mut saw_fatal = false;
        while let Some(ev) = handle2.events.recv().await {
            if matches!(ev, Event::Error { .. }) {
                saw_fatal = true;
                break;
            }
        }
        assert!(saw_fatal);
        handle2.commands.send(Command::Shutdown).await.unwrap();
        while let Some(ev) = handle2.events.recv().await {
            assert!(
                !matches!(ev, Event::TurnStarted { .. }),
                "queued follow_up should have been cleared after fatal error"
            );
        }
        assert_eq!(provider2.seen_requests.lock().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn closing_event_rx_aborts_approval_wait_and_tool_loop_immediately() {
        let (dir, ws) = temp_ws("h9_event_rx_closed");

        // 1. 保留 commands 存活但关闭 events：ApprovalRequired 失败后必须立即退出 Actor，不卡在审批也不执行写入。
        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                30,
                tool_resp(vec![(
                    "c1",
                    "write",
                    r#"{"path":"never.txt","content":"no"}"#,
                )]),
            ),
            (0, text_resp("should never run")),
        ]));
        let handle = spawn_session(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: default_tools(),
                permission_mode: PermissionMode::Default,
                timeline: SessionTimeline::default(),
            },
        );
        let SessionHandle {
            commands,
            mut events,
            ..
        } = handle;
        commands
            .send(Command::Prompt {
                text: "write file".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            events.recv().await,
            Some(Event::TurnStarted { .. })
        ));
        // 丢弃事件接收端但保留 commands，Actor 应在短时间内退出并关闭 cmd_rx。
        drop(events);
        tokio::time::timeout(Duration::from_secs(2), commands.closed())
            .await
            .expect("actor should exit promptly when event_rx is dropped");
        assert!(!dir.join("never.txt").exists());
        assert_eq!(provider.seen_requests.lock().unwrap().len(), 1);

        // 2. 多步工具循环中途丢弃 event_rx：必须立即中止循环，不再发起下一步 LLM 调用。
        let provider2 = Arc::new(ScriptedProvider::new(vec![
            (0, tool_resp(vec![("c1", "slow_echo", r#"{"step":1}"#)])),
            (0, text_resp("step 2 must not be called")),
        ]));
        let handle2 = spawn_session(
            Arc::clone(&provider2) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        let SessionHandle {
            commands: cmd2,
            events: mut ev2,
            ..
        } = handle2;
        cmd2.send(Command::Prompt {
            text: "loop".into(),
        })
        .await
        .unwrap();
        assert!(matches!(ev2.recv().await, Some(Event::TurnStarted { .. })));
        tokio::time::sleep(Duration::from_millis(20)).await;
        drop(ev2);
        tokio::time::timeout(Duration::from_secs(2), cmd2.closed())
            .await
            .expect("actor should abort tool loop promptly when event_rx closes");
        assert_eq!(provider2.seen_requests.lock().unwrap().len(), 1);

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn active_turn_warns_on_blocked_cmds_concatenates_steers_and_clears_on_cancel() {
        let (dir, ws) = temp_ws("m8_active_turn_cmds");

        // 1. 活动 turn 中发送 Compact/Tree/Fork/错配 ApproveTool 发 Warning，多条 Steer 追加拼接。
        let provider = Arc::new(ScriptedProvider::new(vec![
            (
                0,
                tool_resp(vec![
                    ("c1", "slow_echo", r#"{"n":1}"#),
                    ("c2", "slow_echo", r#"{"n":2}"#),
                ]),
            ),
            (0, text_resp("steered reply")),
        ]));
        let mut handle = spawn_session(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(SlowEchoTool { delay_ms: 80 })]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );

        handle
            .commands
            .send(Command::Prompt { text: "go".into() })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle.commands.send(Command::Compact).await.unwrap();
        handle.commands.send(Command::Tree).await.unwrap();
        handle
            .commands
            .send(Command::Fork {
                entry_id: EntryId::from_seq(1),
            })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::ApproveTool {
                tool_use_id: ToolCallId::parse("mismatch").unwrap(),
                decision: ApprovalDecision::AllowOnce,
            })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::Steer {
                text: "first steer".into(),
            })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::Steer {
                text: "second steer".into(),
            })
            .await
            .unwrap();

        let mut warnings = Vec::new();
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::Warning { message } => warnings.push(message),
                Event::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        assert_eq!(warnings.len(), 4, "expected 4 warnings, got {warnings:?}");
        assert!(warnings.iter().any(|w| w.contains("compact")));
        assert!(warnings.iter().any(|w| w.contains("tree")));
        assert!(warnings.iter().any(|w| w.contains("fork")));
        assert!(warnings.iter().any(|w| w.contains("approval")));

        {
            let reqs = provider.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 2);
            let steer_msg = reqs[1].last().unwrap();
            assert!(matches!(
                steer_msg.content.last(),
                Some(ContentBlock::Text { text }) if text == "first steer\nsecond steer"
            ));
        }
        handle.commands.send(Command::Shutdown).await.unwrap();

        // 2. tool_calls.is_empty() 且 cancelled == true 时清空 follow_ups 并丢弃 pending_steer。
        let polls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let provider2 = Arc::new(UncancelableSlowProvider {
            delay_ms: 60,
            polls,
        });
        let mut handle2 = spawn_session(
            provider2,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        handle2
            .commands
            .send(Command::Prompt {
                text: "slow text".into(),
            })
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(10)).await;
        handle2
            .commands
            .send(Command::Steer {
                text: "discarded steer".into(),
            })
            .await
            .unwrap();
        handle2
            .commands
            .send(Command::FollowUp {
                text: "discarded follow up".into(),
            })
            .await
            .unwrap();
        handle2.commands.send(Command::Cancel).await.unwrap();

        let mut saw_cancelled = false;
        while let Some(ev) = handle2.events.recv().await {
            if matches!(
                ev,
                Event::TurnCompleted {
                    stop_reason: StopReason::Cancelled,
                    ..
                }
            ) {
                saw_cancelled = true;
                break;
            }
        }
        assert!(saw_cancelled);
        handle2.commands.send(Command::Shutdown).await.unwrap();
        while let Some(ev) = handle2.events.recv().await {
            assert!(
                !matches!(ev, Event::TurnStarted { .. }),
                "cancelled text turn must clear follow_ups and discard pending_steer"
            );
        }

        let _ = fs::remove_dir_all(&dir);
    }

    struct LargeOutputTool;

    impl Tool for LargeOutputTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: "big_out".into(),
                description: "returns large tool output".into(),
                input_schema_json: r#"{"type":"object"}"#.into(),
            }
        }

        fn execute<'a>(
            &'a self,
            _input_json: &'a str,
            _ctx: &'a ToolContext,
        ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
            Box::pin(async move { Ok(ToolOutput::ok("x".repeat(400))) })
        }
    }

    #[tokio::test]
    async fn auto_compaction_triggers_mid_tool_loop_and_manual_compact_is_cancelable() {
        let (dir, ws) = temp_ws("m9_mid_loop_and_cancel");

        // 1. 初始历史低于阈值，但第 1 步工具返回大输出后超过阈值，在第 2 步 LLM 调用前触发自动压缩。
        let provider = Arc::new(ScriptedProvider::new(vec![
            (0, tool_resp(vec![("c1", "big_out", "{}")])),
            (0, text_resp("mid-loop summary")),
            (0, text_resp("final answer after compact")),
        ]));
        let mut handle = spawn_session(
            Arc::clone(&provider) as Arc<dyn LlmProvider>,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 5,
                context_window: 120,
                keep_recent_tokens: 10,
                thinking: None,
                tools: ToolRegistry::new(vec![Arc::new(LargeOutputTool)]),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::in_memory(vec![
                    Message::user_text("old turn"),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "old reply".into(),
                    }]),
                ]),
            },
        );

        handle
            .commands
            .send(Command::Prompt {
                text: "trigger big tool".into(),
            })
            .await
            .unwrap();

        let mut saw_compacted = false;
        while let Some(ev) = handle.events.recv().await {
            match ev {
                Event::Compacted { summary, .. } => {
                    assert_eq!(summary, "mid-loop summary");
                    saw_compacted = true;
                }
                Event::TurnCompleted {
                    stop_reason: StopReason::EndTurn,
                    ..
                } => break,
                _ => {}
            }
        }
        assert!(
            saw_compacted,
            "expected auto-compaction to trigger before step 2 in tool loop"
        );
        {
            let reqs = provider.seen_requests.lock().unwrap();
            assert_eq!(reqs.len(), 3);
            // 第 3 次请求（step 1 的正式 LLM 请求）应以压缩摘要开头并保留工具配对。
            assert!(matches!(
                &reqs[2][0].content[0],
                ContentBlock::Text { text } if text.contains("mid-loop summary")
            ));
            assert_strict_alternation_and_paired_tools(&reqs[2]);
        }
        handle.commands.send(Command::Shutdown).await.unwrap();

        // 2. 手动 Command::Compact 期间可响应 Command::Cancel 与 Command::Shutdown。
        let provider2 = Arc::new(ScriptedProvider::new(vec![
            (5_000, text_resp("slow summary")),
            (5_000, text_resp("slow summary 2")),
        ]));
        let mut handle2 = spawn_session(
            provider2,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 3,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: 8,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::in_memory(vec![
                    Message::user_text("u1"),
                    Message::assistant(vec![ContentBlock::Text { text: "a1".into() }]),
                    Message::user_text("u2"),
                    Message::assistant(vec![ContentBlock::Text { text: "a2".into() }]),
                ]),
            },
        );

        handle2.commands.send(Command::Compact).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle2.commands.send(Command::Cancel).await.unwrap();
        let ev = tokio::time::timeout(Duration::from_secs(2), handle2.events.recv())
            .await
            .expect("compact cancel should not hang")
            .unwrap();
        assert!(matches!(
            ev,
            Event::Warning { message } if message.contains("cancelled")
        ));

        // 再次发起 Compact 期间发 Shutdown，Actor 应立即退出。
        handle2.commands.send(Command::Compact).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
        handle2.commands.send(Command::Shutdown).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle2.events.recv().await.is_some() {}
        })
        .await
        .expect("compact shutdown should exit promptly");

        let _ = fs::remove_dir_all(&dir);
    }

    struct CleanupSignalProvider {
        cleaned: Arc<std::sync::atomic::AtomicBool>,
    }

    impl LlmProvider for CleanupSignalProvider {
        fn stream_completion<'a>(
            &'a self,
            _request: &'a CompletionRequest,
            _events: &'a mpsc::Sender<Event>,
            cancel: CancellationToken,
        ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
            let cleaned = Arc::clone(&self.cleaned);
            Box::pin(async move {
                cancel.cancelled().await;
                tokio::time::sleep(Duration::from_millis(30)).await;
                cleaned.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(OopsError::Cancelled)
            })
        }
    }

    #[tokio::test]
    async fn session_handle_shutdown_waits_for_actor_task_completion() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (dir, ws) = temp_ws("l11_shutdown");

        // 1. 空闲态关机应正常退出。
        let idle_handle = spawn_session(
            Arc::new(ScriptedProvider::new(Vec::new())),
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 2,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        tokio::time::timeout(Duration::from_secs(2), idle_handle.shutdown())
            .await
            .expect("idle shutdown should complete promptly");

        // 2. 运行中关机应等待 Actor 完成取消清理后再返回。
        let cleaned = Arc::new(AtomicBool::new(false));
        let mut active_handle = spawn_session(
            Arc::new(CleanupSignalProvider {
                cleaned: Arc::clone(&cleaned),
            }),
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 2,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        active_handle
            .commands
            .send(Command::Prompt {
                text: "wait".into(),
            })
            .await
            .unwrap();
        assert!(matches!(
            active_handle.events.recv().await,
            Some(Event::TurnStarted { .. })
        ));
        tokio::time::timeout(Duration::from_secs(2), active_handle.shutdown())
            .await
            .expect("active shutdown should finish cleanly");
        assert!(
            cleaned.load(Ordering::SeqCst),
            "shutdown must await actor task completion"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn drain_completes_active_turn_queued_follow_ups_and_compaction_before_exit() {
        let (dir, ws) = temp_ws("drain_graceful");

        // 1. 活跃回合 + FollowUp + Drain：不取消当前工作，跑完两轮后自然关闭事件流退出。
        let provider = Arc::new(ScriptedProvider::new(vec![
            (50, text_resp("first")),
            (20, text_resp("second")),
        ]));
        let mut handle = spawn_session(
            provider,
            SessionConfig {
                workspace: ws.clone(),
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 4,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::default(),
            },
        );
        handle
            .commands
            .send(Command::Prompt { text: "one".into() })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::FollowUp { text: "two".into() })
            .await
            .unwrap();
        handle.commands.send(Command::Drain).await.unwrap();

        let mut completed_reasons = Vec::new();
        while let Some(ev) = handle.events.recv().await {
            if let Event::TurnCompleted { stop_reason, .. } = ev {
                completed_reasons.push(stop_reason);
            }
        }
        assert_eq!(
            completed_reasons,
            vec![StopReason::EndTurn, StopReason::EndTurn]
        );
        handle.wait_quiescent(Duration::from_secs(2)).await;

        // 2. 手动 Compact 执行期间收到 Drain：等待摘要写盘并发出 Compacted 后再优雅退出。
        let provider2 = Arc::new(ScriptedProvider::new(vec![(50, text_resp("drained sum"))]));
        let mut handle2 = spawn_session(
            provider2,
            SessionConfig {
                workspace: ws,
                system_prompt: String::new(),
                max_tokens: 128,
                max_turns: 2,
                context_window: DEFAULT_CONTEXT_WINDOW,
                keep_recent_tokens: 8,
                thinking: None,
                tools: ToolRegistry::default(),
                permission_mode: PermissionMode::Yolo,
                timeline: SessionTimeline::in_memory(vec![
                    Message::user_text("u1"),
                    Message::assistant(vec![ContentBlock::Text { text: "a1".into() }]),
                    Message::user_text("u2"),
                    Message::assistant(vec![ContentBlock::Text { text: "a2".into() }]),
                ]),
            },
        );
        handle2.commands.send(Command::Compact).await.unwrap();
        handle2.commands.send(Command::Drain).await.unwrap();

        let mut saw_compacted = false;
        while let Some(ev) = handle2.events.recv().await {
            if let Event::Compacted { summary, .. } = ev {
                assert_eq!(summary, "drained sum");
                saw_compacted = true;
            }
        }
        assert!(saw_compacted, "Drain must not abort active Compact");
        handle2.wait_quiescent(Duration::from_secs(2)).await;

        let _ = fs::remove_dir_all(&dir);
    }
}
