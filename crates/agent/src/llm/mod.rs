mod anthropic;
mod http_support;
mod openai_chat;
mod openai_responses;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use oops_proto::{Config, ProviderKind, ReasoningEffort, TokenUsage, ToolCallId};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::tools::ToolDefinition;

pub use anthropic::AnthropicProvider;
pub use openai_chat::OpenAiChatProvider;
pub use openai_responses::OpenAiResponsesProvider;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    pub id: ToolCallId,
    pub name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    User {
        content: String,
    },
    Assistant {
        content: String,
        thinking: Option<String>,
        /// Provider cryptographic signature authenticating `thinking` for replay.
        thinking_signature: Option<String>,
        /// Opaque redacted thinking blocks preserved for signed provider replay.
        redacted_thinking: Vec<String>,
        tool_calls: Vec<ToolCallRequest>,
    },
    Tool {
        tool_call_id: ToolCallId,
        ok: bool,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    pub model: String,
    pub system_prompt: String,
    /// Static, deterministically ordered tool catalog for prompt-cache stability.
    pub tools: &'static [ToolDefinition],
    pub reasoning_effort: Option<ReasoningEffort>,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ThinkingSignature(String),
    RedactedThinking(String),
    ToolCall(ToolCallRequest),
    Usage(TokenUsage),
    /// Ephemeral notice emitted before sleeping for a pre-stream retry.
    RetryScheduled {
        /// 1-based attempt number.
        attempt: u32,
        max_attempts: u32,
        delay_ms: u64,
        reason: String,
    },
}

pub type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>>;

/// Normalized streaming LLM protocol boundary.
pub trait Provider: Send + Sync {
    /// Streams events into `tx` until completion, error, or `cancel`.
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a>;
}

pub fn build_provider(config: &Config) -> Result<Arc<dyn Provider>, AgentError> {
    match config.provider {
        ProviderKind::OpenaiChat => Ok(Arc::new(OpenAiChatProvider::new(config)?)),
        ProviderKind::OpenaiResponses => Ok(Arc::new(OpenAiResponsesProvider::new(config)?)),
        ProviderKind::Anthropic => Ok(Arc::new(AnthropicProvider::new(config)?)),
    }
}
