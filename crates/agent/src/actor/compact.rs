use std::sync::Arc;

use oops_proto::{Event, JournalPayload, TurnId};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{PROVIDER_CHANNEL_CAPACITY, SessionActor};
use crate::AgentError;
use crate::journal::strip_provider_specific_signatures;
use crate::llm::{CompletionRequest, Message, ProviderEvent};
use crate::tools;

pub(super) struct CompactionPlan {
    request: CompletionRequest,
    split_index: usize,
    preserved_turn_ids: Vec<TurnId>,
    auto: bool,
}

pub(super) struct CompactingStep {
    pub(super) cancel: CancellationToken,
    pub(super) delta_rx: mpsc::Receiver<ProviderEvent>,
    pub(super) task: JoinHandle<Result<(), AgentError>>,
    pub(super) summary_buf: String,
    pub(super) split_index: usize,
    pub(super) preserved_turn_ids: Vec<TurnId>,
    pub(super) auto: bool,
}

pub(super) fn compaction_summary_message(summary: &str) -> Message {
    Message::User {
        content: format!(
            "[Compacted conversation summary]\n\
             Earlier turns in this session were compacted into the following summary:\n\n\
             {summary}"
        ),
    }
}

fn build_compaction_prompt(focus: Option<&str>) -> String {
    let mut prompt = String::from(
        "Compact the conversation history above into a concise, accurate handoff summary so work \
         can continue seamlessly without re-reading earlier turns. Do NOT call any tools.\n\n\
         Include:\n\
         - User goals and constraints\n\
         - Key decisions and technical findings\n\
         - Files inspected, created, or modified (with exact paths)\n\
         - Pending tasks, failing checks, or next steps",
    );
    if let Some(hint) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str("\n\nAdditional focus instructions from the user:\n");
        prompt.push_str(hint);
    }
    prompt
}

impl SessionActor {
    pub(super) fn outbound_history_messages(&self) -> Vec<Message> {
        let mut messages = Vec::new();
        if let Some(summary) = &self.compaction_summary {
            messages.push(compaction_summary_message(summary));
        }
        for turn in &self.active_turns {
            messages.extend(turn.messages.iter().cloned());
        }
        messages
    }

    pub(super) fn should_auto_compact(&self) -> bool {
        self.config.config.auto_compact_tokens.is_some_and(|limit| {
            self.latest_context_tokens >= limit
                && (!self.active_turns.is_empty() || self.compaction_summary.is_some())
        })
    }

    pub(super) fn plan_compaction(
        &self,
        focus: Option<&str>,
        auto: bool,
    ) -> Result<CompactionPlan, String> {
        if self.active_turns.is_empty() && self.compaction_summary.is_none() {
            return Err("nothing to compact yet".to_string());
        }

        let keep_count = match self.active_turns.len() {
            0 | 1 => 0,
            2 => 1,
            _ => 2,
        };
        let split_index = self.active_turns.len().saturating_sub(keep_count);
        let preserved_turn_ids: Vec<TurnId> = self.active_turns[split_index..]
            .iter()
            .map(|t| t.turn_id.clone())
            .collect();

        let mut messages = Vec::new();
        if let Some(prev_summary) = &self.compaction_summary {
            messages.push(compaction_summary_message(prev_summary));
        }
        for turn in &self.active_turns[..split_index] {
            messages.extend(turn.messages.iter().cloned());
        }
        messages.push(Message::User {
            content: build_compaction_prompt(focus),
        });
        self.attach_session_context_index(&mut messages);

        // Reuse the session system prompt and tool catalog (including MCP tools) to keep the
        // prompt-cache prefix warm; prefer the configured `fast_model` when available.
        let compaction_model = self
            .config
            .config
            .fast_model
            .clone()
            .unwrap_or_else(|| self.config.config.model.clone());
        let request = CompletionRequest {
            model: compaction_model,
            system_prompt: self.system_prompt.clone(),
            tools: tools::catalog(),
            extra_tools: self.mcp_tool_defs.clone(),
            reasoning_effort: self.config.config.reasoning_effort,
            messages,
        };

        Ok(CompactionPlan {
            request,
            split_index,
            preserved_turn_ids,
            auto,
        })
    }

    pub(super) fn spawn_compaction(&self, plan: CompactionPlan) -> CompactingStep {
        let (delta_tx, delta_rx) = mpsc::channel(PROVIDER_CHANNEL_CAPACITY);
        let step_cancel = self.cancel.child_token();
        let provider = Arc::clone(&self.provider);
        let task_cancel = step_cancel.clone();
        let request = plan.request;

        let task = tokio::spawn(async move {
            provider
                .stream_completion(request, delta_tx, task_cancel)
                .await
        });

        CompactingStep {
            cancel: step_cancel,
            delta_rx,
            task,
            summary_buf: String::new(),
            split_index: plan.split_index,
            preserved_turn_ids: plan.preserved_turn_ids,
            auto: plan.auto,
        }
    }

    pub(super) async fn finish_compaction(&mut self, step: CompactingStep) -> bool {
        let auto = step.auto;
        match step.task.await {
            Ok(Ok(())) => {
                let summary = step.summary_buf.trim().to_string();
                if summary.is_empty() {
                    return self
                        .emit(Event::ContextCompactionFailed {
                            reason: "context compaction produced an empty summary".to_string(),
                            auto,
                        })
                        .await;
                }

                // Persist before mutating active turns or emitting ContextCompacted.
                if let Err(err) = self
                    .journal
                    .append(JournalPayload::ContextCompacted {
                        summary: summary.clone(),
                        preserved_turn_ids: step.preserved_turn_ids,
                    })
                    .await
                {
                    return self
                        .emit(Event::ContextCompactionFailed {
                            reason: format!("failed to persist context compaction: {err}"),
                            auto,
                        })
                        .await;
                }

                self.compaction_summary = Some(summary.clone());
                self.active_turns = self.active_turns.split_off(step.split_index);
                strip_provider_specific_signatures(&mut self.active_turns);
                self.loaded_instruction_dirs.clear();
                self.latest_context_tokens = 0;

                self.emit(Event::ContextCompacted { summary }).await
            }
            Ok(Err(err)) => {
                self.emit(Event::ContextCompactionFailed {
                    reason: format!("context compaction failed: {err}"),
                    auto,
                })
                .await
            }
            Err(_) => {
                self.emit(Event::ContextCompactionFailed {
                    reason: "context compaction task terminated unexpectedly".to_string(),
                    auto,
                })
                .await
            }
        }
    }

    pub(super) async fn abort_compaction(mut step: CompactingStep) {
        step.cancel.cancel();
        step.delta_rx.close();
        let _ = step.task.await;
    }
}
