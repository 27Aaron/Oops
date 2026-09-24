use oops_proto::{
    Event, HistoryItem, JournalPayload, RewindScope, ThinkingBlock, ToolKind, TurnId,
};

use super::{SessionActor, TurnContext, TurnStepOutcome};
use crate::journal::CompletedTurn;
use crate::llm::Message;
use crate::tools::{self, PreparedMutation, ToolOutcome};

impl SessionActor {
    pub(super) async fn apply_mutation_with_checkpoint(
        &mut self,
        ctx: &TurnContext,
        mutation: &PreparedMutation,
    ) -> ToolOutcome {
        let preview = first_user_prompt(&ctx.turn_messages);
        self.checkpoints
            .record_pre_image(&ctx.turn_id, &preview, &self.workspace, mutation)
            .await;
        tools::apply_mutation(&self.workspace, mutation).await
    }

    pub(super) async fn record_bash_checkpoint(&mut self, ctx: &TurnContext) {
        let preview = first_user_prompt(&ctx.turn_messages);
        self.checkpoints
            .mark_bash_executed(&ctx.turn_id, &preview)
            .await;
    }

    pub(super) async fn register_completed_turn_checkpoint(
        &mut self,
        turn_id: &TurnId,
        messages: &[Message],
    ) {
        let preview = first_user_prompt(messages);
        self.checkpoints
            .register_completed_turn(turn_id, &preview)
            .await;
    }

    pub(super) async fn handle_rewind(
        &mut self,
        target_turn_id: TurnId,
        scope: RewindScope,
    ) -> TurnStepOutcome {
        let turn_pos = self
            .active_turns
            .iter()
            .position(|t| t.turn_id == target_turn_id);
        if turn_pos.is_none() && scope != RewindScope::FilesOnly {
            return self
                .reject_command(format!("unknown checkpoint turn `{target_turn_id}`"))
                .await;
        }

        let mut restored_files = Vec::new();
        let mut removed_files = Vec::new();
        let mut bash_side_effect_warning = self.checkpoints.had_bash_after(&target_turn_id);

        if matches!(scope, RewindScope::FilesOnly | RewindScope::Both) {
            let truncate_manifest = scope == RewindScope::Both;
            match self
                .checkpoints
                .rewind_files_after(&target_turn_id, &self.workspace, truncate_manifest)
                .await
            {
                Ok(report) => {
                    restored_files = report.restored_files;
                    removed_files = report.removed_files;
                    bash_side_effect_warning = report.bash_side_effect_warning;
                }
                Err(reason) => {
                    return self.reject_command(reason).await;
                }
            }
        }

        let mut history_items = Vec::new();
        if matches!(scope, RewindScope::ConversationOnly | RewindScope::Both) {
            // Persist durability marker BEFORE mutating in-memory turns or emitting completion.
            if let Err(err) = self
                .journal
                .append(JournalPayload::SessionRewound {
                    target_turn_id: target_turn_id.clone(),
                    scope,
                })
                .await
            {
                return self
                    .reject_command(format!("failed to persist rewind entry: {err}"))
                    .await;
            }
            if let Some(pos) = turn_pos {
                self.active_turns.truncate(pos + 1);
            }
            if scope == RewindScope::ConversationOnly {
                self.checkpoints.truncate_after(&target_turn_id).await;
            }
            history_items = rebuild_history_items(&self.compaction_summary, &self.active_turns);
        }

        if self
            .emit(Event::SessionRewound {
                target_turn_id,
                scope,
                restored_files,
                removed_files,
                bash_side_effect_warning,
                history_items,
            })
            .await
        {
            TurnStepOutcome::Finished
        } else {
            TurnStepOutcome::StopActor
        }
    }
}

fn first_user_prompt(messages: &[Message]) -> String {
    messages
        .iter()
        .find_map(|m| match m {
            Message::User { content } => Some(content.clone()),
            _ => None,
        })
        .unwrap_or_default()
}

pub(crate) fn rebuild_history_items(
    compaction_summary: &Option<String>,
    turns: &[CompletedTurn],
) -> Vec<HistoryItem> {
    let mut items = Vec::new();
    if let Some(summary) = compaction_summary {
        items.push(HistoryItem::Compacted {
            summary: summary.clone(),
        });
    }
    for turn in turns {
        for msg in &turn.messages {
            match msg {
                Message::User { content } => {
                    items.push(HistoryItem::User {
                        content: content.clone(),
                    });
                }
                Message::Assistant {
                    content,
                    thinking_blocks,
                    ..
                } => {
                    for block in thinking_blocks {
                        if let ThinkingBlock::Thinking { text, .. } = block
                            && !text.is_empty()
                        {
                            items.push(HistoryItem::Thinking {
                                content: text.clone(),
                            });
                        }
                    }
                    if !content.is_empty() {
                        items.push(HistoryItem::Assistant {
                            content: content.clone(),
                        });
                    }
                }
                Message::Tool {
                    tool_call_id,
                    ok,
                    content,
                } => {
                    items.push(HistoryItem::Tool {
                        tool_call_id: tool_call_id.clone(),
                        tool: ToolKind::Unknown,
                        summary: "tool".to_string(),
                        ok: *ok,
                        output: content.clone(),
                    });
                }
            }
        }
    }
    items
}
