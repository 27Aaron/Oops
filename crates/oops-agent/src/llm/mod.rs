pub mod anthropic;
mod sse;

use std::future::Future;
use std::pin::Pin;

use oops_proto::secret::REDACTED;
use oops_proto::{
    Event, Message, OopsError, SecretString, StopReason, ThinkingConfig, TokenUsage, ToolSpec,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub use anthropic::AnthropicClient;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are oops, a concise and precise coding assistant operating inside a local workspace.
Be direct, verify facts before asserting them, and prefer minimal, accurate changes.";

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug, Clone)]
pub struct CompletionRequest {
    pub system_prompt: String,
    pub messages: Vec<Message>,
    pub tools: Vec<ToolSpec>,
    pub max_tokens: u32,
    pub thinking: Option<ThinkingConfig>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResponse {
    pub message: Message,
    pub stop_reason: StopReason,
    pub usage: TokenUsage,
}

pub trait LlmProvider: Send + Sync {
    fn stream_completion<'a>(
        &'a self,
        request: &'a CompletionRequest,
        events: &'a mpsc::Sender<Event>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, Result<CompletionResponse, OopsError>>;
}

pub(crate) fn redact_secret(text: &str, secret: &SecretString) -> String {
    let raw = secret.expose();
    if raw.is_empty() {
        return text.to_owned();
    }
    text.replace(raw, REDACTED)
}
