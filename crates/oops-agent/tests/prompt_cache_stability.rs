use std::collections::VecDeque;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_agent::{
    BoxFuture, CompletionRequest, CompletionResponse, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_SYSTEM_PROMPT, LlmProvider, SessionConfig, SessionStore,
    WorkspaceRoot, default_tools, spawn_session,
};
use oops_proto::{
    Command, ContentBlock, Event, Message, OopsError, PermissionMode, StopReason, TokenUsage,
    ToolCallId, ToolSpec,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const FNV_OFFSET_BASIS: u64 = 0xcbf29ce484222325;
const FNV_PRIME: u64 = 0x100000001b3;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "oops-cache-test-{tag}-{}-{nanos}-{seq}",
            std::process::id()
        ));
        if let Err(err) = fs::create_dir_all(&root) {
            panic!("temp workspace should be created: {err}");
        }
        Self { root }
    }

    fn workspace(&self) -> WorkspaceRoot {
        match WorkspaceRoot::new(&self.root) {
            Ok(ws) => ws,
            Err(err) => panic!("temp workspace root should resolve: {err}"),
        }
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// 顺序与 schema 敏感的确定性前缀指纹：任何系统提示词、工具顺序或 schema 变动都会改变指纹。
fn stable_prefix_fingerprint(system_prompt: &str, tools: &[ToolSpec]) -> u64 {
    let mut hash = FNV_OFFSET_BASIS;
    let feed = |hash: &mut u64, tag: &[u8], payload: &[u8]| {
        for &b in tag {
            *hash = (*hash ^ u64::from(b)).wrapping_mul(FNV_PRIME);
        }
        *hash = (*hash ^ 0x1f).wrapping_mul(FNV_PRIME);
        for &b in payload {
            *hash = (*hash ^ u64::from(b)).wrapping_mul(FNV_PRIME);
        }
        *hash = (*hash ^ 0xff).wrapping_mul(FNV_PRIME);
    };

    feed(&mut hash, b"system", system_prompt.as_bytes());
    for tool in tools {
        feed(&mut hash, b"tool.name", tool.name.as_bytes());
        feed(&mut hash, b"tool.desc", tool.description.as_bytes());
        feed(&mut hash, b"tool.schema", tool.input_schema_json.as_bytes());
    }
    hash
}

#[derive(Clone)]
struct CapturedRequest {
    system_prompt: String,
    tools: Vec<ToolSpec>,
    messages: Vec<Message>,
}

struct RecordingProvider {
    responses: Mutex<VecDeque<CompletionResponse>>,
    captured: Mutex<Vec<CapturedRequest>>,
}

impl RecordingProvider {
    fn new(responses: Vec<CompletionResponse>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            captured: Mutex::new(Vec::new()),
        }
    }

    fn captured(&self) -> Vec<CapturedRequest> {
        match self.captured.lock() {
            Ok(guard) => guard.clone(),
            Err(err) => panic!("captured mutex poisoned: {err}"),
        }
    }
}

impl LlmProvider for RecordingProvider {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        _cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>> {
        Box::pin(async move {
            match self.captured.lock() {
                Ok(mut guard) => guard.push(CapturedRequest {
                    system_prompt: request.system_prompt.clone(),
                    tools: request.tools.clone(),
                    messages: request.messages.clone(),
                }),
                Err(err) => panic!("captured mutex poisoned: {err}"),
            }
            let resp = match self.responses.lock() {
                Ok(mut guard) => match guard.pop_front() {
                    Some(resp) => resp,
                    None => panic!("unexpected LLM call"),
                },
                Err(err) => panic!("responses mutex poisoned: {err}"),
            };
            for block in &resp.message.content {
                if let ContentBlock::Text { text } = block {
                    let _ = events.send(Event::TextDelta { text: text.clone() }).await;
                }
            }
            Ok(resp)
        })
    }
}

fn text_resp(text: &str) -> CompletionResponse {
    CompletionResponse {
        message: Message::assistant(vec![ContentBlock::Text { text: text.into() }]),
        stop_reason: StopReason::EndTurn,
        usage: TokenUsage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        },
    }
}

fn tool_resp(id: &str, name: &str, input_json: &str) -> CompletionResponse {
    let id = match ToolCallId::parse(id) {
        Ok(id) => id,
        Err(err) => panic!("valid tool call id `{id}`: {err}"),
    };
    CompletionResponse {
        message: Message::assistant(vec![ContentBlock::ToolUse {
            id,
            name: name.into(),
            input_json: input_json.into(),
        }]),
        stop_reason: StopReason::ToolUse,
        usage: TokenUsage {
            input_tokens: 12,
            output_tokens: 6,
            ..Default::default()
        },
    }
}

async fn wait_for_turn_completed(events: &mut mpsc::Receiver<Event>) {
    while let Some(event) = events.recv().await {
        match event {
            Event::TurnCompleted { .. } => return,
            Event::Error { message, .. } => panic!("unexpected runtime error: {message}"),
            _ => {}
        }
    }
    panic!("event stream ended before TurnCompleted");
}

#[test]
fn prefix_fingerprint_detects_prompt_order_and_schema_drift() {
    let tools = default_tools().specs();
    let baseline = stable_prefix_fingerprint(DEFAULT_SYSTEM_PROMPT, &tools);

    let mut reordered = tools.clone();
    reordered.swap(0, 1);
    assert_ne!(
        baseline,
        stable_prefix_fingerprint(DEFAULT_SYSTEM_PROMPT, &reordered),
        "reordering tools must invalidate the prefix fingerprint"
    );

    let mut mutated_desc = tools.clone();
    mutated_desc[0].description.push_str(" extra");
    assert_ne!(
        baseline,
        stable_prefix_fingerprint(DEFAULT_SYSTEM_PROMPT, &mutated_desc),
        "mutating tool description must invalidate the prefix fingerprint"
    );

    let mut mutated_schema = tools.clone();
    mutated_schema[0].input_schema_json.push(' ');
    assert_ne!(
        baseline,
        stable_prefix_fingerprint(DEFAULT_SYSTEM_PROMPT, &mutated_schema),
        "mutating tool schema must invalidate the prefix fingerprint"
    );

    assert_ne!(
        baseline,
        stable_prefix_fingerprint(&format!("{DEFAULT_SYSTEM_PROMPT}\n"), &tools),
        "mutating system prompt must invalidate the prefix fingerprint"
    );
}

#[tokio::test]
async fn prompt_prefix_and_tool_order_stay_fixed_across_turns_and_permission_modes() {
    let temp = TempWorkspace::new("stability");
    fs::write(temp.root.join("note.txt"), "hello cache\n").expect("fixture file should write");
    let ws = temp.workspace();
    let store = SessionStore::new(temp.root.join("sessions"));
    let timeline = store
        .create(&ws, "test-model")
        .expect("session timeline should create");

    let provider = Arc::new(RecordingProvider::new(vec![
        tool_resp("call_1", "read", r#"{"path":"note.txt"}"#),
        tool_resp(
            "call_2",
            "update_todos",
            r#"{"todos":[{"id":"1","content":"Inspect note.txt","status":"completed"}]}"#,
        ),
        text_resp("read done"),
        text_resp("auto-edit reply"),
        text_resp("yolo reply"),
        text_resp("default reply"),
    ]));

    let config = SessionConfig {
        workspace: ws,
        system_prompt: format!("{DEFAULT_SYSTEM_PROMPT}\nWorkspace root: test"),
        max_tokens: 1024,
        max_turns: 8,
        context_window: DEFAULT_CONTEXT_WINDOW,
        keep_recent_tokens: DEFAULT_KEEP_RECENT_TOKENS,
        thinking: None,
        tools: default_tools(),
        permission_mode: PermissionMode::Default,
        timeline,
    };

    let mut handle = spawn_session(provider.clone(), config);

    handle
        .commands
        .send(Command::Prompt {
            text: "inspect note.txt".into(),
        })
        .await
        .unwrap();
    let mut saw_todos_updated = false;
    while let Some(event) = handle.events.recv().await {
        match event {
            Event::TodosUpdated { items } => {
                assert_eq!(items.len(), 1);
                assert_eq!(items[0].id, "1");
                assert_eq!(items[0].content, "Inspect note.txt");
                saw_todos_updated = true;
            }
            Event::TurnCompleted { .. } => break,
            Event::Error { message, .. } => panic!("unexpected runtime error: {message}"),
            _ => {}
        }
    }
    assert!(
        saw_todos_updated,
        "update_todos should emit Event::TodosUpdated without approval in default mode"
    );

    for (mode, prompt) in [
        (PermissionMode::AutoEdit, "second turn"),
        (PermissionMode::Yolo, "third turn"),
        (PermissionMode::Default, "fourth turn"),
    ] {
        handle
            .commands
            .send(Command::SetPermissionMode { mode })
            .await
            .unwrap();
        handle
            .commands
            .send(Command::Prompt {
                text: prompt.into(),
            })
            .await
            .unwrap();
        wait_for_turn_completed(&mut handle.events).await;
    }

    handle.shutdown().await;

    let captured = provider.captured();
    assert_eq!(captured.len(), 6, "expected 6 model requests");

    let expected_order = [
        "read",
        "write",
        "edit",
        "bash",
        "glob",
        "grep",
        "read_background_process",
        "stop_background_process",
        "update_todos",
    ];
    let baseline_fp = stable_prefix_fingerprint(&captured[0].system_prompt, &captured[0].tools);

    for (idx, req) in captured.iter().enumerate() {
        let names: Vec<&str> = req.tools.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(
            names, expected_order,
            "request {idx} drifted from canonical builtin tool order"
        );
        assert_eq!(
            stable_prefix_fingerprint(&req.system_prompt, &req.tools),
            baseline_fp,
            "request {idx} broke prompt/tool KV cache prefix stability"
        );
        assert_eq!(req.system_prompt, captured[0].system_prompt);
        assert_eq!(req.tools, captured[0].tools);

        for tool in &req.tools {
            let schema: serde_json::Value = serde_json::from_str(&tool.input_schema_json)
                .unwrap_or_else(|err| panic!("tool `{}` schema is invalid JSON: {err}", tool.name));
            assert_eq!(schema["type"], "object");
            assert_eq!(schema["additionalProperties"], false);
        }
    }

    // 常规回合内消息前缀必须严格单调追加，保证服务端 KV Cache 可连续命中。
    for pair in captured.windows(2) {
        let prev = &pair[0].messages;
        let next = &pair[1].messages;
        assert!(
            next.len() > prev.len(),
            "consecutive request must append messages"
        );
        assert_eq!(
            &next[..prev.len()],
            prev.as_slice(),
            "consecutive request mutated prior message prefix"
        );
    }
}
