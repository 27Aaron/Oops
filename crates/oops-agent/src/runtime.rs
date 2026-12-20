use std::collections::VecDeque;
use std::sync::Arc;

use futures_util::future::join_all;
use oops_proto::{
    ApprovalDecision, Command, ContentBlock, DEFAULT_KEEP_RECENT_TOKENS, EntryId, Event, Message,
    OopsError, PermissionMode, ResolvedProviderConfig, Role, StopReason, ThinkingConfig,
    TokenUsage, ToolCallId, TurnId,
};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::compact::{
    build_compacted_history, estimate_messages_tokens, select_compaction_split,
    should_auto_compact, summarize_messages,
};
use crate::instructions::load_workspace_instructions;
use crate::llm::{CompletionRequest, DEFAULT_SYSTEM_PROMPT, LlmProvider};
use crate::permission::{PermissionOutcome, PermissionPolicy, PermissionRequest};
use crate::session::SessionJournal;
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
    pub journal: Option<SessionJournal>,
    pub initial_history: Vec<Message>,
}

impl SessionConfig {
    pub fn from_provider_config(config: &ResolvedProviderConfig, workspace: WorkspaceRoot) -> Self {
        let mut system_prompt = format!(
            "{DEFAULT_SYSTEM_PROMPT}\nWorkspace root: {}",
            workspace.path().display()
        );
        if let Some(instructions) = load_workspace_instructions(&workspace) {
            system_prompt.push_str("\n\n# Project Instructions (AGENTS.md)\n");
            system_prompt.push_str(&instructions);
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
            journal: None,
            initial_history: Vec::new(),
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

    /// 发送关机指令并等待 Session Actor 任务优雅退出。
    pub async fn shutdown(self) {
        let _ = self.commands.send(Command::Shutdown).await;
        drop(self.commands);
        drop(self.events);
        if let Some(task) = self.task {
            let _ = task.await;
        }
    }
}

/// 启动独占会话状态的 Tokio Actor。
pub fn spawn_session(provider: Arc<dyn LlmProvider>, config: SessionConfig) -> SessionHandle {
    let (cmd_tx, cmd_rx) = mpsc::channel(COMMAND_CHANNEL_CAPACITY);
    let (event_tx, event_rx) = mpsc::channel(EVENT_CHANNEL_CAPACITY);

    let task = tokio::spawn(run_actor(provider, config, cmd_rx, event_tx));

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

struct HistoryState {
    messages: Vec<Message>,
    entry_ids: Vec<Option<EntryId>>,
    last_input_tokens: u64,
}

impl HistoryState {
    fn from_initial(messages: Vec<Message>) -> Self {
        let len = messages.len();
        Self {
            messages,
            entry_ids: vec![None; len],
            last_input_tokens: 0,
        }
    }

    fn from_pairs(pairs: Vec<(Message, Option<EntryId>)>) -> Self {
        let (messages, entry_ids) = pairs.into_iter().unzip();
        Self {
            messages,
            entry_ids,
            last_input_tokens: 0,
        }
    }

    fn push(&mut self, message: Message, entry_id: Option<EntryId>) {
        self.messages.push(message);
        self.entry_ids.push(entry_id);
    }

    fn pop(&mut self) {
        self.messages.pop();
        self.entry_ids.pop();
    }
}

async fn run_actor(
    provider: Arc<dyn LlmProvider>,
    mut config: SessionConfig,
    mut cmd_rx: mpsc::Receiver<Command>,
    event_tx: mpsc::Sender<Event>,
) {
    let mut journal = config.journal.take();
    let initial_fallback = std::mem::take(&mut config.initial_history);
    // 优先从 journal 恢复带真实 EntryId 的活动分支，避免重开后压缩丢失 kept_from_entry_id。
    let mut history = match journal
        .as_ref()
        .and_then(|j| j.replay_active_branch_with_ids().ok())
    {
        Some(pairs) if !pairs.is_empty() || initial_fallback.is_empty() => {
            HistoryState::from_pairs(pairs)
        }
        _ => HistoryState::from_initial(initial_fallback),
    };
    let mut policy = PermissionPolicy::new(
        config.permission_mode,
        config.workspace.clone(),
        config.tools.clone(),
    );
    let tool_specs = config.tools.specs();
    let max_turns = config.max_turns.max(1);
    let mut turn_seq: u64 = 0;
    let mut follow_ups: VecDeque<String> = VecDeque::new();

    if let Some(j) = journal.as_ref()
        && !send_event(
            &event_tx,
            Event::SessionOpened {
                session_id: j.session_id().clone(),
            },
        )
        .await
    {
        return;
    }

    loop {
        if event_tx.is_closed() {
            break;
        }
        let prompt_text = if let Some(next) = follow_ups.pop_front() {
            next
        } else {
            let next_cmd = tokio::select! {
                _ = event_tx.closed() => break,
                cmd = cmd_rx.recv() => cmd,
            };
            match next_cmd {
                Some(Command::Prompt { text })
                | Some(Command::FollowUp { text })
                | Some(Command::Steer { text }) => text,
                Some(Command::SetPermissionMode { mode }) => {
                    policy.set_mode(mode);
                    continue;
                }
                Some(Command::Compact) => {
                    let mut cmd_closed = false;
                    match run_compaction(
                        &provider,
                        &mut history,
                        &mut journal,
                        config.keep_recent_tokens,
                        true,
                        &mut cmd_rx,
                        &event_tx,
                        &mut policy,
                        &mut follow_ups,
                        &mut cmd_closed,
                        None,
                    )
                    .await
                    {
                        Ok(CompactionOutcome::Completed) => {}
                        Ok(CompactionOutcome::Cancelled) => {
                            follow_ups.clear();
                            if !emit_warning(&event_tx, "compaction cancelled").await {
                                break;
                            }
                        }
                        Ok(CompactionOutcome::Shutdown) => break,
                        Err(err) => {
                            if !emit_error(&event_tx, &err).await {
                                break;
                            }
                        }
                    }
                    if cmd_closed {
                        break;
                    }
                    continue;
                }
                Some(Command::Tree) => {
                    let ok = match journal.as_ref() {
                        Some(j) => match j.list_tree() {
                            Ok(nodes) => {
                                send_event(
                                    &event_tx,
                                    Event::SessionTree {
                                        session_id: j.session_id().clone(),
                                        head: j.head().cloned(),
                                        nodes,
                                    },
                                )
                                .await
                            }
                            Err(err) => emit_error(&event_tx, &err).await,
                        },
                        None => {
                            emit_error(
                                &event_tx,
                                &OopsError::Config("session persistence is disabled".into()),
                            )
                            .await
                        }
                    };
                    if !ok {
                        break;
                    }
                    continue;
                }
                Some(Command::Fork { entry_id }) => {
                    let ok = match journal.as_mut() {
                        Some(j) => match j.checkout(&entry_id) {
                            Ok((messages, entry_ids)) => {
                                let count = messages.len();
                                history.last_input_tokens = estimate_messages_tokens(&messages);
                                history.messages = messages;
                                history.entry_ids = entry_ids;
                                send_event(
                                    &event_tx,
                                    Event::BranchSwitched {
                                        head: entry_id,
                                        message_count: count,
                                    },
                                )
                                .await
                            }
                            Err(err) => emit_error(&event_tx, &err).await,
                        },
                        None => {
                            emit_error(
                                &event_tx,
                                &OopsError::Config("session persistence is disabled".into()),
                            )
                            .await
                        }
                    };
                    if !ok {
                        break;
                    }
                    continue;
                }
                Some(Command::Shutdown) | None => break,
                Some(Command::Cancel) | Some(Command::ApproveTool { .. }) => continue,
            }
        };

        turn_seq += 1;
        let turn_id = TurnId::new(format!("turn-{turn_seq}"));
        if !send_event(
            &event_tx,
            Event::TurnStarted {
                turn_id: turn_id.clone(),
            },
        )
        .await
        {
            break;
        }

        let shutdown = run_prompt_turn(
            &provider,
            &config,
            &mut policy,
            &tool_specs,
            max_turns,
            &turn_id,
            prompt_text,
            &mut history,
            &mut journal,
            &mut follow_ups,
            &mut cmd_rx,
            &event_tx,
        )
        .await;

        if shutdown {
            break;
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_prompt_turn(
    provider: &Arc<dyn LlmProvider>,
    config: &SessionConfig,
    policy: &mut PermissionPolicy,
    tool_specs: &[oops_proto::ToolSpec],
    max_turns: usize,
    turn_id: &TurnId,
    prompt_text: String,
    history: &mut HistoryState,
    journal: &mut Option<SessionJournal>,
    follow_ups: &mut VecDeque<String>,
    cmd_rx: &mut mpsc::Receiver<Command>,
    event_tx: &mpsc::Sender<Event>,
) -> bool {
    let mut turn_usage = TokenUsage::default();
    let mut pending_steer: Option<String> = None;
    let mut shutdown = false;
    let mut cmd_closed = false;
    let mut event_closed = false;

    if should_auto_compact(
        &history.messages,
        history.last_input_tokens,
        config.context_window,
    ) {
        match run_compaction(
            provider,
            history,
            journal,
            config.keep_recent_tokens,
            false,
            cmd_rx,
            event_tx,
            policy,
            follow_ups,
            &mut cmd_closed,
            Some(&mut pending_steer),
        )
        .await
        {
            Ok(CompactionOutcome::Completed) => {}
            Ok(CompactionOutcome::Cancelled) => {
                follow_ups.clear();
                let _ = pending_steer.take();
                if !send_event(
                    event_tx,
                    Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: StopReason::Cancelled,
                        usage: turn_usage,
                    },
                )
                .await
                {
                    return true;
                }
                return shutdown || cmd_closed;
            }
            Ok(CompactionOutcome::Shutdown) => {
                follow_ups.clear();
                let _ = pending_steer.take();
                if !event_tx.is_closed() {
                    let _ = send_event(
                        event_tx,
                        Event::TurnCompleted {
                            turn_id: turn_id.clone(),
                            stop_reason: StopReason::Cancelled,
                            usage: turn_usage,
                        },
                    )
                    .await;
                }
                return true;
            }
            Err(err) => {
                if !emit_warning(event_tx, format!("auto compaction failed: {err}")).await {
                    return true;
                }
            }
        }
    }

    let initial_user_msg = Message::user_text(prompt_text);
    history.push(initial_user_msg.clone(), None);
    let mut initial_user_persisted = false;

    for step in 0..max_turns {
        if event_tx.is_closed() {
            return true;
        }
        // 多步工具循环中每步前检查是否达到自动压缩阈值。
        if step > 0
            && should_auto_compact(
                &history.messages,
                history.last_input_tokens,
                config.context_window,
            )
        {
            match run_compaction(
                provider,
                history,
                journal,
                config.keep_recent_tokens,
                false,
                cmd_rx,
                event_tx,
                policy,
                follow_ups,
                &mut cmd_closed,
                Some(&mut pending_steer),
            )
            .await
            {
                Ok(CompactionOutcome::Completed) => {}
                Ok(CompactionOutcome::Cancelled) => {
                    let _ = close_trailing_user(history, journal, "[turn cancelled by user]");
                    follow_ups.clear();
                    let _ = pending_steer.take();
                    if !send_event(
                        event_tx,
                        Event::TurnCompleted {
                            turn_id: turn_id.clone(),
                            stop_reason: StopReason::Cancelled,
                            usage: turn_usage,
                        },
                    )
                    .await
                    {
                        return true;
                    }
                    return shutdown || cmd_closed;
                }
                Ok(CompactionOutcome::Shutdown) => {
                    let _ = close_trailing_user(history, journal, "[turn cancelled by user]");
                    follow_ups.clear();
                    let _ = pending_steer.take();
                    if !event_tx.is_closed() {
                        let _ = send_event(
                            event_tx,
                            Event::TurnCompleted {
                                turn_id: turn_id.clone(),
                                stop_reason: StopReason::Cancelled,
                                usage: turn_usage,
                            },
                        )
                        .await;
                    }
                    return true;
                }
                Err(err) => {
                    if !emit_warning(event_tx, format!("auto compaction failed: {err}")).await {
                        return true;
                    }
                }
            }
        }
        let request = CompletionRequest {
            system_prompt: config.system_prompt.clone(),
            messages: history.messages.clone(),
            tools: tool_specs.to_vec(),
            max_tokens: config.max_tokens,
            thinking: config.thinking,
        };

        let cancel = CancellationToken::new();
        let mut stream_fut = provider.stream_completion(&request, event_tx, cancel.clone());
        let mut cancelled = false;

        let llm_res = loop {
            tokio::select! {
                res = &mut stream_fut => break res,
                _ = event_tx.closed(), if !event_closed => {
                    event_closed = true;
                    shutdown = true;
                    cancelled = true;
                    cancel.cancel();
                }
                next_cmd = cmd_rx.recv(), if !cmd_closed => {
                    match next_cmd {
                        Some(Command::Cancel) => {
                            cancelled = true;
                            cancel.cancel();
                        }
                        Some(Command::Steer { text }) => {
                            append_steer(&mut pending_steer, text);
                        }
                        Some(Command::FollowUp { text }) | Some(Command::Prompt { text }) => {
                            follow_ups.push_back(text);
                        }
                        Some(Command::SetPermissionMode { mode }) => {
                            policy.set_mode(mode);
                        }
                        Some(Command::Shutdown) => {
                            shutdown = true;
                            cancelled = true;
                            cancel.cancel();
                        }
                        None => {
                            cmd_closed = true;
                            shutdown = true;
                            cancelled = true;
                            cancel.cancel();
                        }
                        Some(cmd @ (Command::ApproveTool { .. }
                        | Command::Compact
                        | Command::Tree
                        | Command::Fork { .. })) => {
                            if let Some(msg) = active_turn_ignored_warning(&cmd)
                                && !emit_warning(event_tx, msg).await
                            {
                                event_closed = true;
                                shutdown = true;
                                cancelled = true;
                                cancel.cancel();
                            }
                        }
                    }
                }
            }
        };

        let resp = match llm_res {
            Ok(r) => r,
            Err(OopsError::Cancelled) => {
                if !initial_user_persisted {
                    history.pop();
                } else {
                    let _ = close_trailing_user(history, journal, "[turn cancelled by user]");
                }
                follow_ups.clear();
                if !send_event(
                    event_tx,
                    Event::TurnCompleted {
                        turn_id: turn_id.clone(),
                        stop_reason: StopReason::Cancelled,
                        usage: turn_usage,
                    },
                )
                .await
                {
                    return true;
                }
                return shutdown;
            }
            Err(err) => {
                if !initial_user_persisted {
                    history.pop();
                } else {
                    let _ = close_trailing_user(history, journal, "[turn aborted due to error]");
                }
                follow_ups.clear();
                if !emit_error(event_tx, &err).await {
                    return true;
                }
                return shutdown;
            }
        };

        turn_usage.accumulate(resp.usage);
        if resp.usage.input_tokens > 0 {
            history.last_input_tokens = resp.usage.input_tokens;
        }

        // 先将 user + assistant 成对落盘并 flush，避免首轮中途取消留下悬空 user 记录。
        if !initial_user_persisted {
            match persist_message(journal, &initial_user_msg) {
                Ok(entry_id) => {
                    if let Some(slot) = history.entry_ids.last_mut() {
                        *slot = entry_id;
                    }
                }
                Err(err) => {
                    history.pop();
                    follow_ups.clear();
                    if !emit_error(event_tx, &err).await {
                        return true;
                    }
                    return shutdown;
                }
            }
            initial_user_persisted = true;
        }
        let assistant_entry_id = match persist_message(journal, &resp.message) {
            Ok(id) => id,
            Err(err) => {
                // 保持内存历史以 Assistant 结尾，避免后续 Prompt 触发连续 User。
                if history
                    .messages
                    .last()
                    .is_some_and(|m| m.role == Role::User)
                {
                    history.push(
                        synthetic_assistant_message("[turn aborted due to persistence error]"),
                        None,
                    );
                }
                follow_ups.clear();
                if !emit_error(event_tx, &err).await {
                    return true;
                }
                return shutdown;
            }
        };
        history.push(resp.message.clone(), assistant_entry_id);

        let tool_calls = extract_tool_calls(&resp.message);
        if tool_calls.is_empty() {
            if cancelled {
                follow_ups.clear();
                let _ = pending_steer.take();
            } else if let Some(steer_text) = pending_steer.take() {
                follow_ups.push_front(steer_text);
            }
            if !send_event(
                event_tx,
                Event::TurnCompleted {
                    turn_id: turn_id.clone(),
                    stop_reason: if cancelled {
                        StopReason::Cancelled
                    } else {
                        resp.stop_reason
                    },
                    usage: turn_usage,
                },
            )
            .await
            {
                return true;
            }
            return shutdown;
        }

        // 达到轮次上限时补齐错误 ToolResult 与合成 Assistant 并落盘，确保恢复会话时协议配对合法。
        if step + 1 >= max_turns {
            let mut blocks = Vec::with_capacity(tool_calls.len());
            for call in tool_calls {
                let msg = format!("max_turns limit reached ({max_turns})");
                blocks.push(ContentBlock::ToolResult {
                    tool_use_id: call.id.clone(),
                    content: msg.clone(),
                    is_error: true,
                });
                if !send_event(
                    event_tx,
                    Event::ToolExecutionCompleted {
                        id: call.id,
                        name: call.name,
                        output: msg,
                        is_error: true,
                    },
                )
                .await
                {
                    return true;
                }
            }
            let result_msg = Message {
                role: Role::User,
                content: blocks,
            };
            if let Err(err) = persist_tool_result_and_close_on_err(history, journal, result_msg) {
                follow_ups.clear();
                if !emit_error(event_tx, &err).await {
                    return true;
                }
                return shutdown;
            }
            if let Err(err) = close_trailing_user(
                history,
                journal,
                format!("[turn stopped: max_turns limit reached ({max_turns})]"),
            ) {
                follow_ups.clear();
                if !emit_error(event_tx, &err).await {
                    return true;
                }
                return shutdown;
            }
            if !send_event(
                event_tx,
                Event::TurnCompleted {
                    turn_id: turn_id.clone(),
                    stop_reason: StopReason::Unknown("max_turns".into()),
                    usage: turn_usage,
                },
            )
            .await
            {
                return true;
            }
            return shutdown;
        }

        let mut result_blocks: Vec<ContentBlock> = Vec::with_capacity(tool_calls.len() + 1);
        let all_read_only = tool_calls.len() > 1
            && tool_calls.iter().all(|c| {
                config.tools.is_read_only(&c.name)
                    && matches!(
                        policy.evaluate(&PermissionRequest {
                            tool_use_id: c.id.clone(),
                            tool_name: c.name.clone(),
                            input_json: c.input_json.clone(),
                        }),
                        PermissionOutcome::Allow
                    )
            });

        if all_read_only {
            if !drain_pending_commands(
                cmd_rx,
                event_tx,
                policy,
                &mut cancelled,
                &mut shutdown,
                &mut cmd_closed,
                &mut pending_steer,
                follow_ups,
            )
            .await
            {
                return true;
            }
            if event_tx.is_closed() {
                return true;
            }
            if cancelled {
                if !fill_skipped_tools(
                    &tool_calls,
                    "cancelled by user",
                    &mut result_blocks,
                    event_tx,
                )
                .await
                {
                    return true;
                }
            } else if pending_steer.is_some() {
                if !fill_skipped_tools(
                    &tool_calls,
                    "skipped due to user steering",
                    &mut result_blocks,
                    event_tx,
                )
                .await
                {
                    return true;
                }
            } else {
                let batch_cancel = CancellationToken::new();
                let mut batch_fut = Box::pin(join_all(tool_calls.iter().map(|call| {
                    let tool = config.tools.get(&call.name).cloned();
                    let ctx = ToolContext {
                        workspace: config.workspace.clone(),
                        cancel: batch_cancel.clone(),
                    };
                    async move {
                        match tool {
                            Some(t) => t.execute(&call.input_json, &ctx).await,
                            None => Ok(ToolOutput::err(format!("unknown tool `{}`", call.name))),
                        }
                    }
                })));

                let batch_results = loop {
                    tokio::select! {
                        results = &mut batch_fut => break results,
                        _ = event_tx.closed(), if !event_closed => {
                            event_closed = true;
                            shutdown = true;
                            cancelled = true;
                            batch_cancel.cancel();
                        }
                        next_cmd = cmd_rx.recv(), if !cmd_closed => {
                            match next_cmd {
                                Some(Command::Cancel) => {
                                    cancelled = true;
                                    batch_cancel.cancel();
                                }
                                Some(Command::Steer { text }) => {
                                    append_steer(&mut pending_steer, text);
                                }
                                Some(Command::FollowUp { text })
                                | Some(Command::Prompt { text }) => follow_ups.push_back(text),
                                Some(Command::SetPermissionMode { mode }) => policy.set_mode(mode),
                                Some(Command::Shutdown) => {
                                    shutdown = true;
                                    cancelled = true;
                                    batch_cancel.cancel();
                                }
                                None => {
                                    cmd_closed = true;
                                    shutdown = true;
                                    cancelled = true;
                                    batch_cancel.cancel();
                                }
                                Some(cmd @ (Command::ApproveTool { .. }
                                | Command::Compact
                                | Command::Tree
                                | Command::Fork { .. })) => {
                                    if let Some(msg) = active_turn_ignored_warning(&cmd)
                                        && !emit_warning(event_tx, msg).await
                                    {
                                        event_closed = true;
                                        shutdown = true;
                                        cancelled = true;
                                        batch_cancel.cancel();
                                    }
                                }
                            }
                        }
                    }
                };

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
                    if !send_event(
                        event_tx,
                        Event::ToolExecutionCompleted {
                            id: call.id.clone(),
                            name: call.name.clone(),
                            output: out.content,
                            is_error: out.is_error,
                        },
                    )
                    .await
                    {
                        return true;
                    }
                }
            }
        } else {
            for (idx, call) in tool_calls.iter().enumerate() {
                if !drain_pending_commands(
                    cmd_rx,
                    event_tx,
                    policy,
                    &mut cancelled,
                    &mut shutdown,
                    &mut cmd_closed,
                    &mut pending_steer,
                    follow_ups,
                )
                .await
                {
                    return true;
                }
                if event_tx.is_closed() {
                    return true;
                }

                if cancelled {
                    if !fill_skipped_tools(
                        &tool_calls[idx..],
                        "cancelled by user",
                        &mut result_blocks,
                        event_tx,
                    )
                    .await
                    {
                        return true;
                    }
                    break;
                }

                if pending_steer.is_some() {
                    if !fill_skipped_tools(
                        &tool_calls[idx..],
                        "skipped due to user steering",
                        &mut result_blocks,
                        event_tx,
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
                let approved_to_run = match policy.evaluate_async(&perm_req).await {
                    PermissionOutcome::Allow => Ok(()),
                    PermissionOutcome::Deny(reason) => Err(format!("permission denied: {reason}")),
                    PermissionOutcome::NeedApproval(preview) => {
                        if !send_event(
                            event_tx,
                            Event::ApprovalRequired {
                                tool_use_id: call.id.clone(),
                                tool_name: call.name.clone(),
                                preview,
                            },
                        )
                        .await
                        {
                            return true;
                        }
                        match wait_for_approval(
                            &perm_req,
                            policy,
                            cmd_rx,
                            event_tx,
                            &mut shutdown,
                            &mut cmd_closed,
                            &mut pending_steer,
                            follow_ups,
                        )
                        .await
                        {
                            ApprovalWaitResult::Approved => Ok(()),
                            ApprovalWaitResult::Denied(reason) => Err(reason),
                            ApprovalWaitResult::Cancelled => {
                                cancelled = true;
                                if event_tx.is_closed() {
                                    return true;
                                }
                                if !fill_skipped_tools(
                                    &tool_calls[idx..],
                                    "cancelled by user",
                                    &mut result_blocks,
                                    event_tx,
                                )
                                .await
                                {
                                    return true;
                                }
                                break;
                            }
                            ApprovalWaitResult::Steered => {
                                if !fill_skipped_tools(
                                    &tool_calls[idx..],
                                    "skipped due to user steering",
                                    &mut result_blocks,
                                    event_tx,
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
                    Ok(()) => match config.tools.get(&call.name) {
                        None => ToolOutput::err(format!("unknown tool `{}`", call.name)),
                        Some(tool) => {
                            let tool_cancel = CancellationToken::new();
                            let ctx = ToolContext {
                                workspace: config.workspace.clone(),
                                cancel: tool_cancel.clone(),
                            };
                            let mut exec_fut = tool.execute(&call.input_json, &ctx);

                            let exec_res = loop {
                                tokio::select! {
                                    res = &mut exec_fut => break res,
                                    _ = event_tx.closed(), if !event_closed => {
                                        event_closed = true;
                                        shutdown = true;
                                        cancelled = true;
                                        tool_cancel.cancel();
                                    }
                                    next_cmd = cmd_rx.recv(), if !cmd_closed => {
                                        match next_cmd {
                                            Some(Command::Cancel) => {
                                                cancelled = true;
                                                tool_cancel.cancel();
                                            }
                                            Some(Command::Steer { text }) => {
                                                append_steer(&mut pending_steer, text);
                                            }
                                            Some(Command::FollowUp { text })
                                            | Some(Command::Prompt { text }) => {
                                                follow_ups.push_back(text);
                                            }
                                            Some(Command::SetPermissionMode { mode }) => {
                                                policy.set_mode(mode);
                                            }
                                            Some(Command::Shutdown) => {
                                                shutdown = true;
                                                cancelled = true;
                                                tool_cancel.cancel();
                                            }
                                            None => {
                                                cmd_closed = true;
                                                shutdown = true;
                                                cancelled = true;
                                                tool_cancel.cancel();
                                            }
                                            Some(cmd @ (Command::ApproveTool { .. }
                                            | Command::Compact
                                            | Command::Tree
                                            | Command::Fork { .. })) => {
                                                if let Some(msg) = active_turn_ignored_warning(&cmd)
                                                    && !emit_warning(event_tx, msg).await
                                                {
                                                    event_closed = true;
                                                    shutdown = true;
                                                    cancelled = true;
                                                    tool_cancel.cancel();
                                                }
                                            }
                                        }
                                    }
                                }
                            };

                            match exec_res {
                                Ok(out) => out,
                                Err(OopsError::Cancelled) => {
                                    cancelled = true;
                                    if event_tx.is_closed() {
                                        return true;
                                    }
                                    if !fill_skipped_tools(
                                        &tool_calls[idx..],
                                        "cancelled by user",
                                        &mut result_blocks,
                                        event_tx,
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
                if !send_event(
                    event_tx,
                    Event::ToolExecutionCompleted {
                        id: call.id.clone(),
                        name: call.name.clone(),
                        output: tool_output.content,
                        is_error: tool_output.is_error,
                    },
                )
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
            if let Err(err) = persist_tool_result_and_close_on_err(history, journal, result_msg) {
                follow_ups.clear();
                let _ = emit_error(event_tx, &err).await;
                return true;
            }
            if let Err(err) = close_trailing_user(history, journal, "[turn cancelled by user]") {
                follow_ups.clear();
                let _ = emit_error(event_tx, &err).await;
                return true;
            }
            follow_ups.clear();
            if !send_event(
                event_tx,
                Event::TurnCompleted {
                    turn_id: turn_id.clone(),
                    stop_reason: StopReason::Cancelled,
                    usage: turn_usage,
                },
            )
            .await
            {
                return true;
            }
            return shutdown;
        }

        // 拼入同一条 user 消息，保持角色严格交替。
        if let Some(steer_text) = pending_steer.take() {
            result_blocks.push(ContentBlock::Text { text: steer_text });
        }

        let result_msg = Message {
            role: Role::User,
            content: result_blocks,
        };
        if let Err(err) = persist_tool_result_and_close_on_err(history, journal, result_msg) {
            follow_ups.clear();
            if !emit_error(event_tx, &err).await {
                return true;
            }
            return shutdown;
        }
    }

    shutdown
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_approval(
    request: &PermissionRequest,
    policy: &mut PermissionPolicy,
    cmd_rx: &mut mpsc::Receiver<Command>,
    event_tx: &mpsc::Sender<Event>,
    shutdown: &mut bool,
    cmd_closed: &mut bool,
    pending_steer: &mut Option<String>,
    follow_ups: &mut VecDeque<String>,
) -> ApprovalWaitResult {
    if *cmd_closed || event_tx.is_closed() {
        *shutdown = true;
        return ApprovalWaitResult::Cancelled;
    }
    loop {
        let next_cmd = tokio::select! {
            _ = event_tx.closed() => {
                *shutdown = true;
                return ApprovalWaitResult::Cancelled;
            }
            cmd = cmd_rx.recv() => cmd,
        };
        let Some(cmd) = next_cmd else {
            *cmd_closed = true;
            *shutdown = true;
            return ApprovalWaitResult::Cancelled;
        };
        match cmd {
            Command::ApproveTool {
                tool_use_id,
                decision,
            } if tool_use_id == request.tool_use_id => match decision {
                ApprovalDecision::AllowOnce => return ApprovalWaitResult::Approved,
                ApprovalDecision::AllowSession => {
                    policy.allow_for_session(&request.tool_name);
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
                policy.set_mode(mode);
                if matches!(
                    policy.evaluate_async(request).await,
                    PermissionOutcome::Allow
                ) {
                    return ApprovalWaitResult::Approved;
                }
            }
            Command::Cancel => return ApprovalWaitResult::Cancelled,
            Command::Steer { text } => {
                append_steer(pending_steer, text);
                return ApprovalWaitResult::Steered;
            }
            Command::FollowUp { text } | Command::Prompt { text } => follow_ups.push_back(text),
            Command::Shutdown => {
                *shutdown = true;
                return ApprovalWaitResult::Cancelled;
            }
            cmd @ (Command::ApproveTool { .. }
            | Command::Compact
            | Command::Tree
            | Command::Fork { .. }) => {
                if let Some(msg) = active_turn_ignored_warning(&cmd)
                    && !emit_warning(event_tx, msg).await
                {
                    *shutdown = true;
                    return ApprovalWaitResult::Cancelled;
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drain_pending_commands(
    cmd_rx: &mut mpsc::Receiver<Command>,
    event_tx: &mpsc::Sender<Event>,
    policy: &mut PermissionPolicy,
    cancelled: &mut bool,
    shutdown: &mut bool,
    cmd_closed: &mut bool,
    pending_steer: &mut Option<String>,
    follow_ups: &mut VecDeque<String>,
) -> bool {
    if *cmd_closed {
        *shutdown = true;
        *cancelled = true;
        return !event_tx.is_closed();
    }
    loop {
        match cmd_rx.try_recv() {
            Ok(cmd) => match cmd {
                Command::Cancel => *cancelled = true,
                Command::Steer { text } => append_steer(pending_steer, text),
                Command::FollowUp { text } | Command::Prompt { text } => follow_ups.push_back(text),
                Command::SetPermissionMode { mode } => policy.set_mode(mode),
                Command::Shutdown => {
                    *shutdown = true;
                    *cancelled = true;
                }
                cmd @ (Command::ApproveTool { .. }
                | Command::Compact
                | Command::Tree
                | Command::Fork { .. }) => {
                    if let Some(msg) = active_turn_ignored_warning(&cmd)
                        && !emit_warning(event_tx, msg).await
                    {
                        *shutdown = true;
                        *cancelled = true;
                        return false;
                    }
                }
            },
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                *cmd_closed = true;
                *shutdown = true;
                *cancelled = true;
                break;
            }
        }
    }
    !event_tx.is_closed()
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

async fn fill_skipped_tools(
    calls: &[PendingToolCall],
    reason: &str,
    out_blocks: &mut Vec<ContentBlock>,
    event_tx: &mpsc::Sender<Event>,
) -> bool {
    for call in calls {
        out_blocks.push(ContentBlock::ToolResult {
            tool_use_id: call.id.clone(),
            content: reason.to_owned(),
            is_error: true,
        });
        if !send_event(
            event_tx,
            Event::ToolExecutionCompleted {
                id: call.id.clone(),
                name: call.name.clone(),
                output: reason.to_owned(),
                is_error: true,
            },
        )
        .await
        {
            return false;
        }
    }
    true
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

#[allow(clippy::too_many_arguments)]
async fn run_compaction(
    provider: &Arc<dyn LlmProvider>,
    history: &mut HistoryState,
    journal: &mut Option<SessionJournal>,
    keep_recent_tokens: u64,
    emit_noop: bool,
    cmd_rx: &mut mpsc::Receiver<Command>,
    event_tx: &mpsc::Sender<Event>,
    policy: &mut PermissionPolicy,
    follow_ups: &mut VecDeque<String>,
    cmd_closed: &mut bool,
    mut pending_steer: Option<&mut Option<String>>,
) -> Result<CompactionOutcome, OopsError> {
    if event_tx.is_closed() {
        return Ok(CompactionOutcome::Shutdown);
    }
    let Some(split) = select_compaction_split(&history.messages, keep_recent_tokens) else {
        if emit_noop
            && !send_event(
                event_tx,
                Event::Compacted {
                    entry_id: None,
                    summary: "nothing to compact yet".into(),
                    kept_messages: history.messages.len(),
                },
            )
            .await
        {
            return Ok(CompactionOutcome::Shutdown);
        }
        return Ok(CompactionOutcome::Completed);
    };

    let cancel = CancellationToken::new();
    let mut cancelled = false;
    let mut shutdown = false;
    let mut event_closed = false;

    let sum_res = {
        let mut sum_fut = Box::pin(summarize_messages(
            provider,
            &history.messages[..split],
            cancel.clone(),
        ));
        loop {
            tokio::select! {
                res = &mut sum_fut => break res,
                _ = event_tx.closed(), if !event_closed => {
                    event_closed = true;
                    shutdown = true;
                    cancelled = true;
                    cancel.cancel();
                }
                next_cmd = cmd_rx.recv(), if !*cmd_closed => {
                    match next_cmd {
                        Some(Command::Cancel) => {
                            cancelled = true;
                            cancel.cancel();
                        }
                        Some(Command::Shutdown) => {
                            shutdown = true;
                            cancelled = true;
                            cancel.cancel();
                        }
                        None => {
                            *cmd_closed = true;
                            shutdown = true;
                            cancelled = true;
                            cancel.cancel();
                        }
                        Some(Command::SetPermissionMode { mode }) => {
                            policy.set_mode(mode);
                        }
                        Some(Command::Steer { text }) => {
                            if let Some(slot) = pending_steer.as_deref_mut() {
                                append_steer(slot, text);
                            } else {
                                follow_ups.push_back(text);
                            }
                        }
                        Some(Command::FollowUp { text }) | Some(Command::Prompt { text }) => {
                            follow_ups.push_back(text);
                        }
                        Some(cmd @ (Command::ApproveTool { .. }
                        | Command::Compact
                        | Command::Tree
                        | Command::Fork { .. })) => {
                            if let Some(msg) = active_turn_ignored_warning(&cmd)
                                && !emit_warning(event_tx, msg).await
                            {
                                event_closed = true;
                                shutdown = true;
                                cancelled = true;
                                cancel.cancel();
                            }
                        }
                    }
                }
            }
        }
    };

    let summary = match sum_res {
        Ok(_) if shutdown => return Ok(CompactionOutcome::Shutdown),
        Ok(_) if cancelled => return Ok(CompactionOutcome::Cancelled),
        Ok(summary) => summary,
        Err(OopsError::Cancelled) => {
            return Ok(if shutdown {
                CompactionOutcome::Shutdown
            } else {
                CompactionOutcome::Cancelled
            });
        }
        Err(err) => {
            if shutdown {
                return Ok(CompactionOutcome::Shutdown);
            }
            return Err(err);
        }
    };

    let kept_from = history.entry_ids.get(split).cloned().flatten();
    let entry_id = if let Some(j) = journal.as_mut() {
        Some(j.append_compaction(&summary, kept_from)?)
    } else {
        None
    };

    let kept_tail = history.messages.split_off(split);
    let kept_entry_ids = history.entry_ids.split_off(split);
    let kept_count = kept_tail.len();
    let compacted_msgs = build_compacted_history(&summary, kept_tail);
    let synthetic_prefix = compacted_msgs.len().saturating_sub(kept_count);
    let mut new_ids = vec![None; synthetic_prefix];
    new_ids.extend(kept_entry_ids);

    history.last_input_tokens = estimate_messages_tokens(&compacted_msgs);
    history.messages = compacted_msgs;
    history.entry_ids = new_ids;

    if !send_event(
        event_tx,
        Event::Compacted {
            entry_id,
            summary,
            kept_messages: kept_count,
        },
    )
    .await
    {
        return Ok(CompactionOutcome::Shutdown);
    }
    Ok(CompactionOutcome::Completed)
}

fn synthetic_assistant_message(text: impl Into<String>) -> Message {
    Message::assistant(vec![ContentBlock::Text { text: text.into() }])
}

fn close_trailing_user(
    history: &mut HistoryState,
    journal: &mut Option<SessionJournal>,
    note: impl Into<String>,
) -> Result<(), OopsError> {
    if !history
        .messages
        .last()
        .is_some_and(|m| m.role == Role::User)
    {
        return Ok(());
    }
    let closing = synthetic_assistant_message(note);
    match persist_message(journal, &closing) {
        Ok(entry_id) => {
            history.push(closing, entry_id);
            Ok(())
        }
        Err(err) => {
            history.push(closing, None);
            Err(err)
        }
    }
}

fn persist_tool_result_and_close_on_err(
    history: &mut HistoryState,
    journal: &mut Option<SessionJournal>,
    result_msg: Message,
) -> Result<(), OopsError> {
    match persist_message(journal, &result_msg) {
        Ok(entry_id) => {
            history.push(result_msg, entry_id);
            Ok(())
        }
        Err(err) => {
            // 落盘失败时在内存补齐 ToolResult 与合成 Assistant，防止残留悬空 ToolUse。
            history.push(result_msg, None);
            history.push(
                synthetic_assistant_message("[turn aborted due to persistence error]"),
                None,
            );
            Err(err)
        }
    }
}

fn persist_message(
    journal: &mut Option<SessionJournal>,
    message: &Message,
) -> Result<Option<EntryId>, OopsError> {
    if let Some(j) = journal.as_mut() {
        return Ok(Some(j.append_message(message)?));
    }
    Ok(None)
}

async fn send_event(event_tx: &mpsc::Sender<Event>, event: Event) -> bool {
    event_tx.send(event).await.is_ok()
}

async fn emit_error(event_tx: &mpsc::Sender<Event>, err: &OopsError) -> bool {
    send_event(
        event_tx,
        Event::Error {
            code: err.code(),
            message: err.to_string(),
            retryable: err.is_retryable(),
        },
    )
    .await
}

async fn emit_warning(event_tx: &mpsc::Sender<Event>, message: impl Into<String>) -> bool {
    send_event(
        event_tx,
        Event::Warning {
            message: message.into(),
        },
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    use oops_proto::{ApprovalPreview, DEFAULT_CONTEXT_WINDOW, ToolSpec};

    use super::*;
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
                        id: ToolCallId::new(id),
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
        let journal = store.create(&ws, "test-model").unwrap();
        let session_id = journal.session_id().clone();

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
                journal: Some(journal),
                initial_history: Vec::new(),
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
                    let (_, reopened) = store.open(&ws, &session_id).unwrap();
                    assert_eq!(reopened.len(), 4);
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
        assert_eq!(stop, Some(StopReason::Unknown("max_turns".into())));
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                    let decision = if tool_use_id == ToolCallId::new("c1") {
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
                journal: None,
                initial_history: Vec::new(),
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
        let journal = store.create(&ws, "test-model").unwrap();
        let session_id = journal.session_id().clone();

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
                journal: Some(journal),
                initial_history: Vec::new(),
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

        let (_, reopened) = store.open(&ws, &session_id).unwrap();
        assert!(matches!(
            &reopened[0].content[0],
            ContentBlock::Text { text } if text.contains("compacted summary text")
        ));
        assert_eq!(
            reopened.last().unwrap(),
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

    impl std::future::Future for CountingSleep {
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
        let mut journal = store.create(&ws, "test-model").unwrap();
        let _e1 = journal
            .append_message(&Message::user_text("turn 1"))
            .unwrap();
        let _e2 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "reply 1".into(),
            }]))
            .unwrap();
        let _e3 = journal
            .append_message(&Message::user_text("turn 2"))
            .unwrap();
        let e4 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "reply 2".into(),
            }]))
            .unwrap();
        let _e5 = journal
            .append_message(&Message::user_text("turn 3"))
            .unwrap();
        let _e6 = journal
            .append_message(&Message::assistant(vec![ContentBlock::Text {
                text: "reply 3".into(),
            }]))
            .unwrap();
        let session_id = journal.session_id().clone();
        drop(journal);

        // 1. 重开会话后直接压缩，验证 kept_from_entry_id 未丢失，再次重开仍保留尾部。
        let (reopened_journal, reopened_history) = store.open(&ws, &session_id).unwrap();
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
                journal: Some(reopened_journal),
                initial_history: reopened_history,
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

        let (_, after_reopen_compact) = store.open(&ws, &session_id).unwrap();
        assert!(
            after_reopen_compact
                .iter()
                .any(|m| *m == Message::user_text("turn 3")),
            "expected kept tail turn 3 after reopen+compact, got: {after_reopen_compact:?}"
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

        let (_, after_fork_compact) = store.open(&ws, &session_id).unwrap();
        assert!(
            after_fork_compact
                .iter()
                .any(|m| *m == Message::user_text("turn 2")),
            "expected kept tail turn 2 after fork+compact, got: {after_fork_compact:?}"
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
        let journal = store.create(&ws, "test-model").unwrap();
        let session_id = journal.session_id().clone();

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
                journal: Some(journal),
                initial_history: Vec::new(),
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
        let (_, reopened) = store.open(&ws, &session_id).unwrap();
        assert_strict_alternation_and_paired_tools(&reopened);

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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: vec![
                    Message::user_text("a".repeat(200)),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "b".repeat(200),
                    }]),
                    Message::user_text("recent u"),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "recent a".into(),
                    }]),
                ],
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
                entry_id: EntryId::new("e-1"),
            })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::ApproveTool {
                tool_use_id: ToolCallId::new("mismatch"),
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: vec![
                    Message::user_text("old turn"),
                    Message::assistant(vec![ContentBlock::Text {
                        text: "old reply".into(),
                    }]),
                ],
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
                journal: None,
                initial_history: vec![
                    Message::user_text("u1"),
                    Message::assistant(vec![ContentBlock::Text { text: "a1".into() }]),
                    Message::user_text("u2"),
                    Message::assistant(vec![ContentBlock::Text { text: "a2".into() }]),
                ],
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
                journal: None,
                initial_history: Vec::new(),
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
                journal: None,
                initial_history: Vec::new(),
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
}
