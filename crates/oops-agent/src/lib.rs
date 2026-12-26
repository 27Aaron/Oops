mod compact;
mod config;
mod instructions;
mod llm;
mod permission;
mod runtime;
mod session;
#[cfg(test)]
mod test_support;
mod tools;
mod workspace;

pub use config::{
    ConfigOverrides, DEFAULT_ANTHROPIC_BASE_URL, DEFAULT_CONTEXT_WINDOW,
    DEFAULT_KEEP_RECENT_TOKENS, DEFAULT_MAX_RETRIES, DEFAULT_MAX_TOKENS, DEFAULT_MAX_TURNS,
    DEFAULT_OPENAI_BASE_URL, ResolvedProviderConfig, load_provider_config,
};
pub use instructions::{load_workspace_instructions, try_load_workspace_instructions};
pub use llm::{
    BoxFuture, CompletionRequest, CompletionResponse, DEFAULT_SYSTEM_PROMPT, LlmProvider,
    build_provider,
};
pub use runtime::{SessionConfig, SessionHandle, spawn_session};
pub use session::{SessionStore, SessionTimeline};
pub use tools::{
    Tool, ToolCapability, ToolContext, ToolInspection, ToolOutput, ToolRegistry, default_tools,
};
pub use workspace::WorkspaceRoot;
