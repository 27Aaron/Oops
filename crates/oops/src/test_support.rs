use std::fs;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use oops_agent::{
    ConfigOverrides, LlmProvider, ResolvedProviderConfig, SessionConfig, WorkspaceRoot,
    build_provider,
};
use oops_proto::{PermissionMode, ProviderKind, SecretString};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

static COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TestDir {
    path: PathBuf,
}

impl TestDir {
    pub(crate) fn new(tag: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let pid = std::process::id();
        let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!("oops-cli-test-{tag}-{pid}-{nanos}-{seq}"));
        fs::create_dir_all(&path).expect("failed to create cli test temp dir");
        Self { path }
    }

    pub(crate) fn workspace(&self) -> WorkspaceRoot {
        WorkspaceRoot::new(&self.path).expect("failed to resolve WorkspaceRoot")
    }
}

impl Deref for TestDir {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.path
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn sse_http_response(body: &str) -> String {
    format!(
        "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}",
        body.len(),
        body
    )
}

pub(crate) fn sse_text_body(text: &str) -> String {
    let escaped = serde_json::to_string(text).unwrap();
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"content\":{escaped}}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"stop\"}}],\"usage\":{{\"prompt_tokens\":12,\"completion_tokens\":4}}}}\n\n\
         data: [DONE]\n\n"
    )
}

pub(crate) fn sse_tool_call_body(call_id: &str, name: &str, args_json: &str) -> String {
    let escaped_args = serde_json::to_string(args_json).unwrap();
    format!(
        "data: {{\"choices\":[{{\"index\":0,\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"{call_id}\",\"type\":\"function\",\"function\":{{\"name\":\"{name}\",\"arguments\":{escaped_args}}}}}]}},\"finish_reason\":null}}]}}\n\n\
         data: {{\"choices\":[{{\"index\":0,\"delta\":{{}},\"finish_reason\":\"tool_calls\"}}],\"usage\":{{\"prompt_tokens\":10,\"completion_tokens\":5}}}}\n\n\
         data: [DONE]\n\n"
    )
}

pub(crate) async fn spawn_mock_provider(sse_bodies: Vec<String>) -> Arc<dyn LlmProvider> {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for body in sse_bodies {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut req_buf = vec![0u8; 8192];
            let _ = stream.read(&mut req_buf).await;
            let resp = sse_http_response(&body);
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    let cfg = ResolvedProviderConfig::from_overrides(&ConfigOverrides {
        provider: Some(ProviderKind::OpenAiChat),
        base_url: Some(format!("http://{addr}")),
        model: Some("mock-model".into()),
        max_tokens: Some(1024),
        api_key: Some(SecretString::new("sk-mock")),
        ..Default::default()
    })
    .unwrap()
    .with_max_retries(0);
    build_provider(&cfg).unwrap()
}

pub(crate) fn make_session_config(workspace: WorkspaceRoot, mode: PermissionMode) -> SessionConfig {
    let cfg = ResolvedProviderConfig::from_overrides(&ConfigOverrides {
        provider: Some(ProviderKind::OpenAiChat),
        base_url: Some("http://127.0.0.1:1".into()),
        model: Some("mock-model".into()),
        max_tokens: Some(1024),
        api_key: Some(SecretString::new("sk-mock")),
        ..Default::default()
    })
    .unwrap()
    .with_max_retries(0);
    let mut session_cfg = SessionConfig::from_provider_config(&cfg, workspace);
    session_cfg.max_turns = 8;
    session_cfg.permission_mode = mode;
    session_cfg
}
