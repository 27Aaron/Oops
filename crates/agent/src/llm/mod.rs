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

/// Normalized tool call requested by a model completion step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallRequest {
    /// Provider-assigned identifier for correlating tool results.
    pub id: ToolCallId,
    /// Name of the tool requested by the model.
    pub name: String,
    /// Raw JSON arguments string supplied by the model.
    pub arguments_json: String,
}

/// Normalized conversation message owned by the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    /// End-user prompt message.
    User {
        /// UTF-8 prompt content.
        content: String,
    },
    /// Assistant step output with optional text, reasoning/thinking blocks, and tool calls.
    Assistant {
        /// UTF-8 assistant text (may be empty when invoking tools).
        content: String,
        /// Optional reasoning/thinking text produced in this step.
        thinking: Option<String>,
        /// Optional cryptographic signature authenticating `thinking` for signed replay.
        thinking_signature: Option<String>,
        /// Optional opaque redacted thinking payloads for signed provider replay.
        redacted_thinking: Vec<String>,
        /// Ordered tool calls emitted in this assistant step.
        tool_calls: Vec<ToolCallRequest>,
    },
    /// Tool execution result correlated to a prior assistant tool call.
    Tool {
        /// Identifier matching the originating [`ToolCallRequest`].
        tool_call_id: ToolCallId,
        /// Whether the tool invocation succeeded.
        ok: bool,
        /// Bounded UTF-8 tool result or error message.
        content: String,
    },
}

/// Normalized model completion request with a stable system prompt prefix and static tool list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    /// Target model identifier.
    pub model: String,
    /// Stable session system prompt prefix.
    pub system_prompt: String,
    /// Static, deterministically ordered tool catalog for prompt/KV cache stability.
    pub tools: &'static [ToolDefinition],
    /// Optional reasoning/extended-thinking effort tier.
    pub reasoning_effort: Option<ReasoningEffort>,
    /// Ordered conversation history ending with the active turn state.
    pub messages: Vec<Message>,
}

/// Normalized incremental events streamed by a [`Provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    /// Incremental assistant text fragment.
    TextDelta(String),
    /// Incremental assistant reasoning/thinking fragment.
    ThinkingDelta(String),
    /// Incremental cryptographic signature authenticating a thinking block.
    ThinkingSignature(String),
    /// Opaque redacted thinking payload received from a provider.
    RedactedThinking(String),
    /// Completed tool call decoded from the assistant response stream.
    ToolCall(ToolCallRequest),
    /// Normalized token and prompt-cache usage decoded from the provider stream.
    Usage(TokenUsage),
    /// Ephemeral notice emitted before waiting to retry a transient pre-stream failure.
    RetryScheduled {
        /// 1-based retry attempt number.
        attempt: u32,
        /// Maximum configured retry attempts.
        max_attempts: u32,
        /// Scheduled backoff delay in milliseconds.
        delay_ms: u64,
        /// Sanitized transient failure reason.
        reason: String,
    },
}

/// Boxed future returned by [`Provider::stream_completion`].
pub type ProviderFuture<'a> = Pin<Box<dyn Future<Output = Result<(), AgentError>> + Send + 'a>>;

/// Normalized streaming LLM protocol boundary.
pub trait Provider: Send + Sync {
    /// Streams a completion into `tx` until completion, error, or `cancel` firing.
    fn stream_completion<'a>(
        &'a self,
        request: CompletionRequest,
        tx: mpsc::Sender<ProviderEvent>,
        cancel: CancellationToken,
    ) -> ProviderFuture<'a>;
}

/// Builds the concrete [`Provider`] configured in [`Config`].
pub fn build_provider(config: &Config) -> Result<Arc<dyn Provider>, AgentError> {
    match config.provider {
        ProviderKind::OpenaiChat => Ok(Arc::new(OpenAiChatProvider::new(config)?)),
        ProviderKind::OpenaiResponses => Ok(Arc::new(OpenAiResponsesProvider::new(config)?)),
        ProviderKind::Anthropic => Ok(Arc::new(AnthropicProvider::new(config)?)),
    }
}
