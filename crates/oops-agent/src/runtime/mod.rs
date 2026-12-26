mod turn;

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::Duration;

use oops_proto::{
    Command, ContentBlock, Event, Message, OopsError, PermissionMode, Role, StopReason,
    ThinkingConfig, TokenUsage, ToolCallId, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::config::{DEFAULT_KEEP_RECENT_TOKENS, ResolvedProviderConfig};
use crate::instructions::load_workspace_instructions;
use crate::llm::{CompletionRequest, DEFAULT_SYSTEM_PROMPT, LlmProvider};
use crate::permission::PermissionPolicy;
use crate::session::SessionTimeline;
use crate::tools::{ToolRegistry, default_tools_with_scrubbed_env};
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
                                let mut all_sent = true;
                                for event in self.config.tools.on_branch_switched().await {
                                    if !self.send_event(event).await {
                                        all_sent = false;
                                        break;
                                    }
                                }
                                all_sent
                                    && self
                                        .send_event(Event::BranchSwitched {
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

        // 会话结束前强制清理所有工具关联的后台资源（如后台子进程组），确保停机静默。
        self.config.tools.shutdown_all().await;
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

    /// 达到单回合步数上限时先补齐错误 `ToolResult` 与合成 `Assistant` 消息（持久化会话同步刷盘），再发出完成事件。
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
