mod openai_chat;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use oops_proto::{Config, ProviderKind};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::AgentError;

pub use openai_chat::OpenAiChatProvider;

/// Normalized conversation role passed to a [`Provider`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// End-user prompt message.
    User,
    /// Assistant response message.
    Assistant,
}

/// Normalized conversation message owned by the runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Message {
    /// Message author role.
    pub role: Role,
    /// UTF-8 message content.
    pub content: String,
}

/// Normalized model completion request with a stable system prompt prefix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionRequest {
    /// Target model identifier.
    pub model: String,
    /// Stable session system prompt prefix.
    pub system_prompt: String,
    /// Ordered conversation history ending with the active user turn.
    pub messages: Vec<Message>,
}

/// Normalized incremental events streamed by a [`Provider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderEvent {
    /// Incremental assistant text fragment.
    TextDelta(String),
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
        other => Err(AgentError::UnsupportedProvider { provider: other }),
    }
}
