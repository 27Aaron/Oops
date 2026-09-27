use oops_proto::{Event, HistoryItem, JournalPayload, RewindScope, TurnId};

use super::{SessionActor, TurnContext, TurnStepOutcome};
use crate::journal::CompletedTurn;
use crate::tools::{self, PreparedMutation, ToolOutcome};

impl SessionActor {
    pub(super) async fn apply_mutation_with_checkpoint(
        &mut self,
        ctx: &TurnContext,
        mutation: &PreparedMutation,
    ) -> ToolOutcome {
        self.checkpoints
            .record_pre_image(&ctx.turn_id, &ctx.raw_prompt, &self.workspace, mutation)
            .await;
        tools::apply_mutation(&self.workspace, mutation).await
    }

    pub(super) async fn record_bash_checkpoint(&mut self, ctx: &TurnContext) {
        self.checkpoints
            .mark_bash_executed(&ctx.turn_id, &ctx.raw_prompt)
            .await;
    }

    pub(super) async fn register_completed_turn_checkpoint(
        &mut self,
        turn_id: &TurnId,
        raw_prompt: &str,
    ) {
        self.checkpoints
            .register_completed_turn(turn_id, raw_prompt)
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

        // Validate checkpoint existence, workspace containment, and snapshot blobs BEFORE
        // writing the journal or mutating any files.
        let prepared_files = if matches!(scope, RewindScope::FilesOnly | RewindScope::Both) {
            match self
                .checkpoints
                .prepare_rewind_files_after(&target_turn_id, &self.workspace)
                .await
            {
                Ok(prepared) => Some(prepared),
                Err(reason) => return self.reject_command(reason).await,
            }
        } else {
            None
        };

        let mut bash_side_effect_warning = self.checkpoints.had_bash_after(&target_turn_id);

        if matches!(scope, RewindScope::ConversationOnly | RewindScope::Both) {
            // Persist durability marker BEFORE mutating workspace files, manifest, or turns.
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
            self.loaded_instruction_dirs.clear();
        }

        let mut restored_files = Vec::new();
        let mut removed_files = Vec::new();
        if let Some(prepared) = prepared_files {
            let truncate_manifest = scope == RewindScope::Both;
            match self
                .checkpoints
                .apply_prepared_rewind(prepared, &self.workspace, truncate_manifest)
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

        let history_items = if matches!(scope, RewindScope::ConversationOnly | RewindScope::Both) {
            if scope == RewindScope::ConversationOnly {
                self.checkpoints.truncate_after(&target_turn_id).await;
            }
            rebuild_history_items(&self.compaction_summary, &self.active_turns)
        } else {
            Vec::new()
        };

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
        items.extend(turn.history_items.iter().cloned());
    }
    items
}
