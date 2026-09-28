use std::collections::VecDeque;
use std::sync::Arc;

use oops_proto::ToolKind;
use tokio::sync::Semaphore;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

use super::SessionActor;
use crate::llm::ToolCallRequest;
use crate::tools::{self, PendingAction, PreparedRead, PreparedSearch, ToolOutcome};

const MAX_CONCURRENT_READONLY_TOOLS: usize = 8;

pub(super) struct BatchSlotResult {
    pub(super) call: ToolCallRequest,
    pub(super) tool: ToolKind,
    pub(super) outcome: ToolOutcome,
    /// `true` only when the tool actually executed (false for pre-hook blocks, denials, or
    /// argument-preparation errors).
    pub(super) executed: bool,
}

/// Action already prepared (and optionally admitted) that must run immediately after a
/// read-only batch completes without being re-prepared or re-checked by `PreToolUse` hooks.
pub(super) enum DeferredBatchFollowup {
    NeedsApproval {
        call: ToolCallRequest,
        action: PendingAction,
    },
    Prepared {
        call: ToolCallRequest,
        action: PendingAction,
    },
}

pub(super) struct RunningToolBatch {
    pub(super) cancel: CancellationToken,
    pub(super) task: JoinHandle<Vec<BatchSlotResult>>,
    pub(super) deferred: Option<DeferredBatchFollowup>,
    pub(super) remaining_calls: VecDeque<ToolCallRequest>,
}

pub(super) enum ReadOnlySlot {
    Immediate {
        call: ToolCallRequest,
        tool: ToolKind,
        outcome: ToolOutcome,
    },
    Read {
        call: ToolCallRequest,
        task: PreparedRead,
    },
    Search {
        call: ToolCallRequest,
        task: PreparedSearch,
    },
    Subagent {
        call: ToolCallRequest,
        task: crate::subagent::PreparedSubagent,
    },
}

pub(super) enum BatchSlotConversion {
    Slot(ReadOnlySlot),
    NonBatchable {
        call: ToolCallRequest,
        action: PendingAction,
    },
}

impl ReadOnlySlot {
    pub(super) fn from_batchable(
        call: ToolCallRequest,
        action: PendingAction,
    ) -> BatchSlotConversion {
        match action {
            PendingAction::Read(task) => BatchSlotConversion::Slot(Self::Read { call, task }),
            PendingAction::Search(task) => BatchSlotConversion::Slot(Self::Search { call, task }),
            PendingAction::Subagent(task)
                if task.role == crate::subagent::SubagentRole::Explore || task.worktree =>
            {
                BatchSlotConversion::Slot(Self::Subagent { call, task })
            }
            other => BatchSlotConversion::NonBatchable {
                call,
                action: other,
            },
        }
    }
}

impl SessionActor {
    pub(super) fn spawn_readonly_batch(
        &self,
        slots: Vec<ReadOnlySlot>,
        deferred: Option<DeferredBatchFollowup>,
        remaining_calls: VecDeque<ToolCallRequest>,
    ) -> RunningToolBatch {
        let batch_cancel = self.cancel.child_token();
        let task_cancel = batch_cancel.clone();
        let workspace_root = self.workspace.root().to_path_buf();
        let allowed_roots = self.workspace.allowed_roots();
        let parent_session_id = self.session_id.clone();
        let parent_depth = self.nesting_depth;
        let parent_config = self.config.clone();
        let parent_provider = Arc::clone(&self.provider);
        let parent_event_tx = self.event_tx.clone();

        let task = tokio::spawn(async move {
            let total = slots.len();
            let mut metadata: Vec<(ToolCallRequest, ToolKind, bool)> = Vec::with_capacity(total);
            let mut outcomes: Vec<Option<ToolOutcome>> = vec![None; total];
            let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_READONLY_TOOLS));
            let subagent_semaphore =
                Arc::new(Semaphore::new(crate::subagent::MAX_CONCURRENT_SUBAGENTS));
            let mut join_set: JoinSet<(usize, ToolOutcome)> = JoinSet::new();

            for (idx, slot) in slots.into_iter().enumerate() {
                match slot {
                    ReadOnlySlot::Immediate {
                        call,
                        tool,
                        outcome,
                    } => {
                        metadata.push((call, tool, false));
                        outcomes[idx] = Some(outcome);
                    }
                    ReadOnlySlot::Read { call, task } => {
                        metadata.push((call, ToolKind::Read, true));
                        let sem = Arc::clone(&semaphore);
                        let cancel = task_cancel.clone();
                        join_set.spawn(async move {
                            let _permit = match tokio::select! {
                                () = cancel.cancelled() => return (idx, ToolOutcome {
                                    ok: false,
                                    output: "read cancelled".to_string(),
                                }),
                                permit = sem.acquire_owned() => permit,
                            } {
                                Ok(permit) => permit,
                                Err(_) => {
                                    return (
                                        idx,
                                        ToolOutcome {
                                            ok: false,
                                            output: "read cancelled".to_string(),
                                        },
                                    );
                                }
                            };
                            let outcome = tools::execute_read(task, cancel).await;
                            (idx, outcome)
                        });
                    }
                    ReadOnlySlot::Search { call, task } => {
                        let tool = task.tool();
                        metadata.push((call, tool, true));
                        let sem = Arc::clone(&semaphore);
                        let cancel = task_cancel.clone();
                        let root = workspace_root.clone();
                        let roots = allowed_roots.clone();
                        join_set.spawn(async move {
                            let _permit = match tokio::select! {
                                () = cancel.cancelled() => return (idx, ToolOutcome {
                                    ok: false,
                                    output: "search cancelled".to_string(),
                                }),
                                permit = sem.acquire_owned() => permit,
                            } {
                                Ok(permit) => permit,
                                Err(_) => {
                                    return (
                                        idx,
                                        ToolOutcome {
                                            ok: false,
                                            output: "search cancelled".to_string(),
                                        },
                                    );
                                }
                            };
                            let outcome = tools::execute_search(root, roots, task, cancel).await;
                            (idx, outcome)
                        });
                    }
                    ReadOnlySlot::Subagent { call, task } => {
                        metadata.push((call, ToolKind::Subagent, true));
                        let sem = Arc::clone(&subagent_semaphore);
                        let cancel = task_cancel.clone();
                        let run_ctx = crate::subagent::SubagentRunContext {
                            parent_session_id: parent_session_id.clone(),
                            parent_depth,
                            parent_config: parent_config.clone(),
                            provider: Arc::clone(&parent_provider),
                            event_tx: parent_event_tx.clone(),
                        };
                        join_set.spawn(async move {
                            let _permit = match tokio::select! {
                                () = cancel.cancelled() => return (idx, ToolOutcome {
                                    ok: false,
                                    output: "subagent cancelled".to_string(),
                                }),
                                permit = sem.acquire_owned() => permit,
                            } {
                                Ok(permit) => permit,
                                Err(_) => {
                                    return (
                                        idx,
                                        ToolOutcome {
                                            ok: false,
                                            output: "subagent cancelled".to_string(),
                                        },
                                    );
                                }
                            };
                            let outcome =
                                crate::subagent::execute_subagent(run_ctx, task, cancel).await;
                            (idx, outcome)
                        });
                    }
                }
            }

            while let Some(res) = join_set.join_next().await {
                if let Ok((idx, outcome)) = res
                    && idx < outcomes.len()
                {
                    outcomes[idx] = Some(outcome);
                }
            }

            metadata
                .into_iter()
                .zip(outcomes)
                .map(|((call, tool, executed), outcome)| BatchSlotResult {
                    call,
                    tool,
                    outcome: outcome.unwrap_or_else(|| ToolOutcome {
                        ok: false,
                        output: "tool task terminated unexpectedly".to_string(),
                    }),
                    executed,
                })
                .collect()
        });

        RunningToolBatch {
            cancel: batch_cancel,
            task,
            deferred,
            remaining_calls,
        }
    }
}
