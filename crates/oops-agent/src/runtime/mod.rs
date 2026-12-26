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
use crate::tools::{ToolContext, ToolOutput, ToolRegistry, default_tools_with_scrubbed_env};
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

    /// 使用已加载的 `AGENTS.md` 文本构造配置，避免重复读盘。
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
            tools: default_tools_with_scrubbed_env(config.credential_env_vars.clone()),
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
    pub fn from_channels(commands: mpsc::Sender<Command>, events: mpsc::Receiver<Event>) -> Self {
        Self {
            commands,
            events,
            task: None,
        }
    }

    /// 发送 `Command::Shutdown` 并等待 Actor 退出；期间排空事件避免双向背压死锁。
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

    /// 在超时预算内发送 `Command::Shutdown` 并等待 Actor 退出，期间排空事件。
    pub async fn shutdown_with_timeout(self, timeout: Duration) {
        self.shutdown_with_pending(std::iter::empty(), timeout)
            .await;
    }

    /// 在超时预算内冲刷 `pending` 与 `Command::Shutdown` 并等待 Actor 退出，期间排空事件。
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
        // 冲刷待发命令与等待 Actor 退出共用同一截止时间，总耗时不超过 `timeout`。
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

    /// 在超时预算内释放通道并等待 Actor 任务自行收尾退出。
    pub async fn wait_quiescent(self, timeout: Duration) {
        let Self {
            commands,
            events,
            task,
        } = self;
        drop(commands);
        drop(events);
        if let Some(task) = task {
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

/// 启动会话 Actor，返回通信与关机句柄。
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
                                if !self
                                    .send_event(Event::Error {
                                        code: oops_proto::ErrorCode::Cancelled,
                                        message: "compaction cancelled".into(),
                                        retryable: false,
                                    })
                                    .await
                                {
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

            if prompt_text.trim().is_empty() {
                if !self
                    .emit_error(&OopsError::Config("prompt text must not be empty".into()))
                    .await
                {
                    break;
                }
                continue;
            }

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

        // 会话结束前强制清理所有后台子进程组，确保停机静默。
        self.config.tools.shutdown_background_processes().await;
    }

    async fn run_prompt_turn(&mut self, turn_id: &TurnId, mut prompt_text: String) -> bool {
        let mut turn_usage = TokenUsage::default();
        let mut pending_steer: Option<String> = None;

        if let Err(err) = self.timeline.repair_unclosed_turn() {
            self.follow_ups.clear();
            if !self.emit_error(&err).await {
                return true;
            }
            return self.shutdown;
        }

        if let Some(stop_actor) = self
            .maybe_auto_compact(turn_id, turn_usage, false, &mut pending_steer)
            .await
        {
            return stop_actor;
        }
        if let Some(steer_text) = pending_steer.take() {
            if !prompt_text.is_empty() && !steer_text.is_empty() {
                prompt_text.push('\n');
            }
            prompt_text.push_str(&steer_text);
        }

        self.timeline.stage_user(Message::user_text(prompt_text));
        let mut initial_user_persisted = false;

        for step in 0..self.max_turns {
            if self.event_tx.is_closed() {
                if initial_user_persisted {
                    let _ = self
                        .timeline
                        .close_trailing_user("[turn interrupted: client disconnected]");
                }
                return true;
            }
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

            // 收到首步回复后成对落盘 user 与 assistant，避免中途取消留下悬空 user 记录。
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

            if !cancelled && step + 1 >= self.max_turns {
                return self.finish_max_turns(turn_id, tool_calls, turn_usage).await;
            }

            let mut result_blocks = self
                .execute_tool_batch(&tool_calls, &mut cancelled, &mut pending_steer)
                .await;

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
                let _ = pending_steer.take();
                if self.event_tx.is_closed()
                    || !self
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

            // 并入同一条 user 消息，维持角色交替。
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

    /// 达到轮次上限时先补齐错误 `ToolResult` 与合成 `Assistant` 落盘，再发送完成事件。
    async fn finish_max_turns(
        &mut self,
        turn_id: &TurnId,
        tool_calls: Vec<PendingToolCall>,
        turn_usage: TokenUsage,
    ) -> bool {
        let msg = format!("max_turns limit reached ({})", self.max_turns);
        let blocks: Vec<ContentBlock> = tool_calls
            .iter()
            .map(|call| ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: msg.clone(),
                is_error: true,
            })
            .collect();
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
        for call in tool_calls {
            if !self
                .send_event(Event::ToolExecutionCompleted {
                    id: call.id,
                    name: call.name,
                    output: msg.clone(),
                    is_error: true,
                })
                .await
            {
                return true;
            }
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
        self.shutdown
    }

    async fn execute_tool_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        let all_read_only = tool_calls.len() > 1
            && tool_calls.iter().all(|c| {
                self.config.tools.is_concurrent_safe(&c.name)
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
            self.execute_read_only_batch(tool_calls, cancelled, pending_steer)
                .await
        } else {
            self.execute_sequential_batch(tool_calls, cancelled, pending_steer)
                .await
        }
    }

    async fn execute_read_only_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        if !self.drain_pending_commands(cancelled, pending_steer).await || self.event_tx.is_closed()
        {
            self.abort_on_closed_events(None, cancelled);
        }

        let mut result_blocks = Vec::with_capacity(tool_calls.len() + 1);
        if *cancelled {
            self.fill_skipped_tools(tool_calls, "cancelled by user", &mut result_blocks)
                .await;
            return result_blocks;
        }
        if pending_steer.is_some() {
            if !self
                .fill_skipped_tools(
                    tool_calls,
                    "skipped due to user steering",
                    &mut result_blocks,
                )
                .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
            return result_blocks;
        }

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
                    None => Ok(ToolOutput::err(format!("unknown tool `{}`", call.name))),
                }
            }
        }));

        let batch_results = self
            .poll_cancellable(batch_fut, &batch_cancel, cancelled, Some(pending_steer))
            .await;

        for (call, res) in tool_calls.iter().zip(batch_results) {
            let out = match res {
                Ok(o) => o,
                Err(OopsError::Cancelled) => {
                    *cancelled = true;
                    ToolOutput::err("cancelled by user")
                }
                Err(err) => ToolOutput::err(err.to_string()),
            };
            result_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: out.content.clone(),
                is_error: out.is_error,
            });
            if !self.event_closed
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: out.content,
                        is_error: out.is_error,
                    })
                    .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
        }
        result_blocks
    }

    async fn execute_sequential_batch(
        &mut self,
        tool_calls: &[PendingToolCall],
        cancelled: &mut bool,
        pending_steer: &mut Option<String>,
    ) -> Vec<ContentBlock> {
        let mut result_blocks = Vec::with_capacity(tool_calls.len() + 1);
        for (idx, call) in tool_calls.iter().enumerate() {
            if !self.drain_pending_commands(cancelled, pending_steer).await
                || self.event_tx.is_closed()
            {
                self.abort_on_closed_events(None, cancelled);
            }

            if *cancelled {
                self.fill_skipped_tools(
                    &tool_calls[idx..],
                    "cancelled by user",
                    &mut result_blocks,
                )
                .await;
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
                    self.abort_on_closed_events(None, cancelled);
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
                PermissionOutcome::Deny(reason) => Err(format!("permission denied: {reason}")),
                PermissionOutcome::NeedApproval(preview) => {
                    if !self
                        .send_event(Event::ApprovalRequired {
                            tool_use_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            preview,
                        })
                        .await
                    {
                        self.abort_on_closed_events(None, cancelled);
                        self.fill_skipped_tools(
                            &tool_calls[idx..],
                            "cancelled by user",
                            &mut result_blocks,
                        )
                        .await;
                        break;
                    }
                    match self.wait_for_approval(&perm_req, pending_steer).await {
                        ApprovalWaitResult::Approved => Ok(()),
                        ApprovalWaitResult::Denied(reason) => Err(reason),
                        ApprovalWaitResult::Cancelled => {
                            *cancelled = true;
                            self.fill_skipped_tools(
                                &tool_calls[idx..],
                                "cancelled by user",
                                &mut result_blocks,
                            )
                            .await;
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
                                self.abort_on_closed_events(None, cancelled);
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
                                cancelled,
                                Some(pending_steer),
                            )
                            .await;

                        match exec_res {
                            Ok(out) => out,
                            Err(OopsError::Cancelled) => {
                                *cancelled = true;
                                self.fill_skipped_tools(
                                    &tool_calls[idx..],
                                    "cancelled by user",
                                    &mut result_blocks,
                                )
                                .await;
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
            if !self.event_closed
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: tool_output.content,
                        is_error: tool_output.is_error,
                    })
                    .await
            {
                self.abort_on_closed_events(None, cancelled);
            }
        }
        result_blocks
    }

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
                    if !self.warn_draining_input().await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else if text.trim().is_empty() {
                    if !self.emit_warning("ignoring empty input").await {
                        self.abort_on_closed_events(cancel, cancelled);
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
                    if !self.warn_draining_input().await {
                        self.abort_on_closed_events(cancel, cancelled);
                        return false;
                    }
                } else if text.trim().is_empty() {
                    if !self.emit_warning("ignoring empty input").await {
                        self.abort_on_closed_events(cancel, cancelled);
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
                    self.abort_on_closed_events(cancel, cancelled);
                    return false;
                }
            }
        }
        true
    }

    fn abort_on_closed_events(&mut self, cancel: Option<&CancellationToken>, cancelled: &mut bool) {
        self.event_closed = true;
        self.shutdown = true;
        *cancelled = true;
        if let Some(token) = cancel {
            token.cancel();
        }
    }

    async fn warn_draining_input(&self) -> bool {
        self.emit_warning("session is draining; ignoring new input")
            .await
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
                        if !self.warn_draining_input().await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else if text.trim().is_empty() {
                        if !self.emit_warning("ignoring empty input").await {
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
                        if !self.warn_draining_input().await {
                            self.event_closed = true;
                            self.shutdown = true;
                            return ApprovalWaitResult::Cancelled;
                        }
                    } else if text.trim().is_empty() {
                        if !self.emit_warning("ignoring empty input").await {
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
                    if close_trailing_on_cancel {
                        let _ = self
                            .timeline
                            .close_trailing_user("[turn interrupted: client disconnected]");
                    }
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
        self.timeline.repair_unclosed_turn()?;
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
        let event_tx = self.event_tx.clone();
        let cancel_for_sum = cancel.clone();

        let sum_res = self
            .poll_cancellable(
                async move { summarize_messages(&provider, &prefix, &event_tx, cancel_for_sum).await },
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
        &mut self,
        calls: &[PendingToolCall],
        reason: &str,
        out_blocks: &mut Vec<ContentBlock>,
    ) -> bool {
        let mut all_sent = !self.event_closed && !self.event_tx.is_closed();
        for call in calls {
            out_blocks.push(ContentBlock::ToolResult {
                tool_use_id: call.id.clone(),
                content: reason.to_owned(),
                is_error: true,
            });
            if all_sent
                && !self
                    .send_event(Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: reason.to_owned(),
                        is_error: true,
                    })
                    .await
            {
                self.event_closed = true;
                all_sent = false;
            }
        }
        all_sent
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
mod tests;
