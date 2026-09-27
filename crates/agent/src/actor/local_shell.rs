use std::time::Duration;

use oops_proto::{Event, HistoryItem, JournalPayload, TurnId};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use super::{SessionActor, TOOL_OUTPUT_CHANNEL_CAPACITY, TurnStepOutcome};
use crate::journal::{CompletedTurn, format_local_shell_context};
use crate::tools::{self, ToolOutcome};

pub(super) struct RunningLocalShell {
    pub(super) command: String,
    pub(super) cancel: CancellationToken,
    pub(super) output_rx: Option<mpsc::Receiver<String>>,
    pub(super) task: JoinHandle<ToolOutcome>,
}

impl SessionActor {
    pub(super) async fn start_local_shell(&mut self, command: String) -> TurnStepOutcome {
        if command.trim().is_empty() {
            return self
                .reject_command("local shell command must not be empty".to_string())
                .await;
        }

        if !self
            .emit(Event::LocalShellStarted {
                command: command.clone(),
            })
            .await
        {
            return TurnStepOutcome::StopActor;
        }

        let prepared = tools::prepare_local_shell_command(
            &command,
            Duration::from_secs(self.config.config.bash_timeout_secs),
            self.config.config.bash_max_output_bytes,
        );
        let shell_cancel = self.cancel.child_token();
        let task_cancel = shell_cancel.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let (output_tx, output_rx) = mpsc::channel(TOOL_OUTPUT_CHANNEL_CAPACITY);
        let task = tokio::spawn(async move {
            tools::execute_command(workspace_root, prepared, output_tx, task_cancel).await
        });

        TurnStepOutcome::StartLocalShell(RunningLocalShell {
            command,
            cancel: shell_cancel,
            output_rx: Some(output_rx),
            task,
        })
    }

    pub(super) async fn finish_local_shell(
        &mut self,
        command: String,
        outcome: ToolOutcome,
    ) -> bool {
        // Persist durably before adding to model context or emitting LocalShellCompleted.
        let entry_id = match self
            .journal
            .append(JournalPayload::LocalShell {
                command: command.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
            })
            .await
        {
            Ok(id) => id,
            Err(err) => {
                return self
                    .emit(Event::CommandRejected {
                        reason: format!("failed to persist local shell result: {err}"),
                    })
                    .await;
            }
        };

        let context_msg = format_local_shell_context(&command, outcome.ok, &outcome.output);
        self.active_turns.push(CompletedTurn {
            turn_id: TurnId::from(&entry_id),
            messages: vec![context_msg],
            history_items: vec![HistoryItem::LocalShell {
                command: command.clone(),
                ok: outcome.ok,
                output: outcome.output.clone(),
            }],
        });

        self.emit(Event::LocalShellCompleted {
            command,
            ok: outcome.ok,
            output: outcome.output,
        })
        .await
    }

    pub(super) async fn abort_local_shell(running: RunningLocalShell) -> ToolOutcome {
        running.cancel.cancel();
        running.task.await.unwrap_or_else(|_| ToolOutcome {
            ok: false,
            output: "command cancelled".to_string(),
        })
    }
}
