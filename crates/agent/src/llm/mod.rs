mod anthropic;
mod http_support;
mod openai_chat;
mod openai_responses;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use oops_proto::{
    Config, ProviderKind, ReasoningEffort, RecordedToolCall, ThinkingBlock, TokenUsage, ToolCallId,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;
use crate::tools::{DynamicToolDefinition, ToolDefinition};

pub use anthropic::AnthropicProvider;
pub use openai_chat::OpenAiChatProvider;
pub use openai_responses::OpenAiResponsesProvider;

/// Normalized tool-call request shared across providers, actor execution, and session journals.
pub type ToolCallRequest = RecordedToolCall;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Message {
    User {
        content: String,
    },
    Assistant {
        content: String,
        /// Ordered thinking and redacted thinking blocks preserved for signed provider replay.
        thinking_blocks: Vec<ThinkingBlock>,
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
    /// Session-mounted MCP tools appended deterministically at the tail (updated only on startup or `/mcp reload`).
    pub extra_tools: Vec<DynamicToolDefinition>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    TextDelta(String),
    ThinkingDelta(String),
    /// Completed ordered thinking or redacted-thinking block for signed provider replay.
    ThinkingBlock(ThinkingBlock),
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

/// Strips provider-specific cryptographic signatures and opaque redacted blocks from
/// assistant messages while retaining human-readable thinking text.
pub(crate) fn strip_thinking_signatures(messages: &mut [Message]) {
    for msg in messages {
        if let Message::Assistant {
            thinking_blocks, ..
        } = msg
        {
            thinking_blocks.retain_mut(|block| match block {
                ThinkingBlock::Thinking { text, signature } => {
                    *signature = None;
                    !text.is_empty()
                }
                ThinkingBlock::Redacted { .. } => false,
            });
        }
    }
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
