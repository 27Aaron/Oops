use std::sync::{Arc, Mutex};

use oops_proto::{Command, Config, Event};
use tempfile::TempDir;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::{CompletionRequest, Message, Provider, ProviderEvent, ProviderFuture};
use crate::memory::{
    MAX_MEMORY_INDEX_BYTES, MemoryScope, build_memory_index_block, clear_memories, delete_memory,
    list_memories, read_memory, save_memory, validate_memory_name,
};
use crate::{AgentRuntime, SessionConfig};

struct MemoryCaptureProvider {
    requests: Mutex<Vec<CompletionRequest>>,
}

impl Provider for MemoryCaptureProvider {
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        _cancel: CancellationToken,
    ) -> ProviderFuture<'a> {
        self.requests.lock().expect("lock").push(request);
        Box::pin(async move {
            let _ = tx.send(ProviderEvent::TextDelta("noted".to_string())).await;
            Ok(())
        })
    }
}

#[test]
fn memory_crud_slug_validation_and_index_size_cap() {
    let ws = TempDir::new().expect("ws");
    let user = TempDir::new().expect("user");

    assert!(validate_memory_name("../escape").is_err());
    assert!(validate_memory_name("has space").is_err());
    assert!(validate_memory_name("").is_err());

    save_memory(
        ws.path(),
        Some(user.path()),
        MemoryScope::Project,
        "build-cmd",
        "Always run cargo test --locked --workspace.",
    )
    .expect("save project memory");
    save_memory(
        ws.path(),
        Some(user.path()),
        MemoryScope::User,
        "tone",
        "Prefer terse explanations.",
    )
    .expect("save user memory");

    let listed = list_memories(ws.path(), Some(user.path()));
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].name, "build-cmd");
    assert_eq!(listed[1].name, "tone");

    let body = read_memory(
        ws.path(),
        Some(user.path()),
        MemoryScope::Project,
        "build-cmd",
    )
    .expect("read");
    assert!(body.contains("cargo test --locked"));

    let index = build_memory_index_block(ws.path(), Some(user.path())).expect("index");
    assert!(index.len() <= MAX_MEMORY_INDEX_BYTES);
    assert!(index.contains("build-cmd"));
    assert!(index.contains("tone"));

    delete_memory(
        ws.path(),
        Some(user.path()),
        MemoryScope::Project,
        "build-cmd",
    )
    .expect("delete");
    assert_eq!(list_memories(ws.path(), Some(user.path())).len(), 1);

    let cleared = clear_memories(ws.path(), Some(user.path()), MemoryScope::User).expect("clear");
    assert_eq!(cleared, 1);
    assert!(build_memory_index_block(ws.path(), Some(user.path())).is_none());
}

#[tokio::test]
async fn new_session_perceives_saved_memory_in_dynamic_tail_without_mutating_static_prefix() {
    let ws = TempDir::new().expect("ws");
    let sessions = TempDir::new().expect("sessions");

    let serialize_tools = |tools: &[crate::tools::ToolDefinition]| {
        serde_json::to_vec(
            &tools
                .iter()
                .map(|t| (t.name, t.description, t.parameters_schema))
                .collect::<Vec<_>>(),
        )
        .expect("serialize tools")
    };

    // Session A (before any project memory exists)
    let prov_a = Arc::new(MemoryCaptureProvider {
        requests: Mutex::new(Vec::new()),
    });
    let mut sess_a = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&prov_a) as Arc<dyn Provider>,
    )
    .await
    .expect("start session A");
    let _ = sess_a.next_event().await;
    sess_a
        .send(Command::SubmitPrompt {
            prompt: "hello A".to_string(),
        })
        .await
        .expect("send A");
    while let Some(ev) = sess_a.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    sess_a.shutdown().await.expect("shutdown A");

    // Save a project memory after Session A
    save_memory(
        ws.path(),
        None,
        MemoryScope::Project,
        "prefs",
        "Use tabs=4 and prefer concise diffs.",
    )
    .expect("save memory");

    // Session B starts fresh in the same workspace -> automatically sees memory index in dynamic tail
    let prov_b = Arc::new(MemoryCaptureProvider {
        requests: Mutex::new(Vec::new()),
    });
    let mut sess_b = AgentRuntime::start_session_with_provider(
        SessionConfig {
            workspace_root: ws.path().to_path_buf(),
            additional_dirs: Vec::new(),
            yolo: false,
            config: Config::default(),
            cli_overrides: Default::default(),
            sessions_dir: Some(sessions.path().to_path_buf()),
            resume_session: None,
            global_instructions_path: Some(sessions.path().join("missing.md")),
        },
        Arc::clone(&prov_b) as Arc<dyn Provider>,
    )
    .await
    .expect("start session B");
    let _ = sess_b.next_event().await;
    sess_b
        .send(Command::SubmitPrompt {
            prompt: "hello B".to_string(),
        })
        .await
        .expect("send B");
    while let Some(ev) = sess_b.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }

    // Adding a memory mid-session must not mutate Session B's cached Turn 1 prefix, and Turn 2
    // must retain the exact byte-identical `messages[0]` (preserving KV cache & `<memory_index>`).
    save_memory(
        ws.path(),
        None,
        MemoryScope::Project,
        "mid-session",
        "Added while Session B is live.",
    )
    .expect("save mid-session memory");

    sess_b
        .send(Command::SubmitPrompt {
            prompt: "follow-up B".to_string(),
        })
        .await
        .expect("send B2");
    while let Some(ev) = sess_b.next_event().await {
        if matches!(ev, Event::TurnCompleted { .. }) {
            break;
        }
    }
    sess_b.shutdown().await.expect("shutdown B");

    let req_a = &prov_a.requests.lock().expect("lock")[0];
    let reqs_b = prov_b.requests.lock().expect("lock");
    let req_b1 = &reqs_b[0];
    let req_b2 = &reqs_b[1];

    // Static system prompt & tool definitions MUST be 100% byte-identical!
    assert_eq!(req_a.system_prompt, req_b1.system_prompt);
    assert_eq!(serialize_tools(req_a.tools), serialize_tools(req_b1.tools));
    assert!(!req_b1.system_prompt.contains("Use tabs=4"));

    // Memory index appears strictly in the dynamic user message of Session B and stays
    // byte-identical across Turn 1 and Turn 2!
    let Message::User { content: user_b1 } = &req_b1.messages[0] else {
        panic!("expected user message");
    };
    assert!(user_b1.contains("<memory_index>"));
    assert!(user_b1.contains("prefs"));
    assert!(user_b1.contains("Use tabs=4 and prefer concise diffs."));
    assert_eq!(
        req_b1.messages[0], req_b2.messages[0],
        "Turn 2 must preserve byte-identical messages[0] prefix with `<memory_index>`"
    );
}

#[cfg(unix)]
#[test]
fn memory_rejects_symlink_escapes_and_oversized_files() {
    let dir = TempDir::new().expect("dir");
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(ws.join(".oops/memory")).expect("mkdir");
    let outside = dir.path().join("secret.md");
    std::fs::write(&outside, "OUTSIDE_SECRET_MEMORY\n").expect("write");
    std::os::unix::fs::symlink(&outside, ws.join(".oops/memory/leak.md")).expect("symlink");
    std::fs::write(
        ws.join(".oops/memory/huge.md"),
        "X".repeat(crate::memory::MAX_MEMORY_ENTRY_BYTES + 64),
    )
    .expect("write huge");

    assert!(crate::memory::list_memories(&ws, None).is_empty());
    assert!(crate::memory::read_memory(&ws, None, MemoryScope::Project, "leak").is_err());
    assert!(crate::memory::read_memory(&ws, None, MemoryScope::Project, "huge").is_err());
    assert!(
        crate::memory::save_memory(&ws, None, MemoryScope::Project, "leak", "overwrite").is_err()
    );
}
