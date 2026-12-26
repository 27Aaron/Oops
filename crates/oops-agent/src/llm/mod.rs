mod anthropic;
mod http;
mod openai_chat;
mod openai_responses;
mod sse;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use oops_proto::secret::REDACTED;
use oops_proto::{
    Event, Message, OopsError, ProviderKind, SecretString, StopReason, ThinkingConfig, TokenUsage,
    ToolSpec,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::config::ResolvedProviderConfig;
use anthropic::AnthropicClient;
use openai_chat::OpenAiChatClient;
use openai_responses::OpenAiResponsesClient;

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

pub fn build_provider(config: &ResolvedProviderConfig) -> Result<Arc<dyn LlmProvider>, OopsError> {
    match config.provider {
        ProviderKind::Anthropic => Ok(Arc::new(AnthropicClient::from_config(config)?)),
        ProviderKind::OpenAiResponses => Ok(Arc::new(OpenAiResponsesClient::from_config(config)?)),
        ProviderKind::OpenAiChat => Ok(Arc::new(OpenAiChatClient::from_config(config)?)),
    }
}

pub(crate) fn redact_secret(text: &str, secret: &SecretString) -> String {
    let raw = secret.expose();
    if raw.is_empty() {
        return text.to_owned();
    }
    text.replace(raw, REDACTED)
}

pub(crate) fn openai_reasoning_effort(thinking: ThinkingConfig) -> &'static str {
    if thinking.budget_tokens <= 4096 {
        "low"
    } else if thinking.budget_tokens <= 16_384 {
        "medium"
    } else {
        "high"
    }
}

pub(crate) fn format_tool_result_content(content: &str, is_error: bool) -> String {
    if !is_error {
        return content.to_owned();
    }
    if content.is_empty() {
        "[tool_error]".to_owned()
    } else {
        format!("[tool_error]\n{content}")
    }
}
