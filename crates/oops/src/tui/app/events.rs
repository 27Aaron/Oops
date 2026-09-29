use std::time::Instant;

use oops_proto::{Event, HistoryItem, PermissionMode, RewindScope};

use super::{
    AppState, COMPLETION_BELL_THRESHOLD, MAX_LIVE_TOOL_OUTPUT_BYTES, ToolStatus, TranscriptItem,
};

impl AppState {
    pub(in crate::tui) fn apply_agent_event(&mut self, event: Event) {
        match event {
            Event::SessionStarted { session_id } => {
                self.turn.session_id = Some(session_id);
            }
            Event::SessionUsageRestored { session_usage } => {
                self.usage.session_usage = session_usage;
            }
            Event::SessionHistory { items } => {
                for item in items {
                    match item {
                        HistoryItem::User { content } => {
                            self.composer.seed_history(&content);
                            self.view.transcript.push(TranscriptItem::User(content));
                        }
                        HistoryItem::Thinking { content } => {
                            self.view.transcript.push(TranscriptItem::Thinking {
                                content,
                                expanded: false,
                            });
                        }
                        HistoryItem::Assistant { content } => {
                            self.view
                                .transcript
                                .push(TranscriptItem::Assistant(content));
                        }
                        HistoryItem::Tool {
                            tool_call_id,
                            summary,
                            ok,
                            output,
                            ..
                        } => {
                            self.view.transcript.push(TranscriptItem::Tool {
                                tool_call_id,
                                summary,
                                diff_preview: None,
                                output,
                                status: if ok {
                                    ToolStatus::Succeeded
                                } else {
                                    ToolStatus::Failed
                                },
                                started_at: None,
                                duration_ms: None,
                                expanded: false,
                            });
                        }
                        HistoryItem::Compacted { summary } => {
                            self.view.transcript.push(TranscriptItem::Compacted {
                                summary,
                                expanded: false,
                            });
                        }
                        HistoryItem::LocalShell {
                            command,
                            ok,
                            output,
                        } => {
                            self.composer.seed_shell_history(&command);
                            self.view.transcript.push(TranscriptItem::LocalShell {
                                command,
                                output,
                                status: if ok {
                                    ToolStatus::Succeeded
                                } else {
                                    ToolStatus::Failed
                                },
                                expanded: false,
                            });
                        }
                    }
                }
            }
            Event::TurnStarted { turn_id } => {
                self.turn.active_turn_id = Some(turn_id);
                self.turn.busy = true;
                self.turn.retry_status = None;
                self.queue.paused = false;
                self.queue.pending_dispatch = false;
                self.turn.turn_started_at = Some(Instant::now());
            }
            Event::TextDelta { delta, .. } => {
                self.turn.retry_status = None;
                if let Some(TranscriptItem::Assistant(buf)) = self.view.transcript.last_mut() {
                    buf.push_str(&delta);
                } else {
                    self.view.transcript.push(TranscriptItem::Assistant(delta));
                }
            }
            Event::ThinkingDelta { delta, .. } => {
                self.turn.retry_status = None;
                if let Some(TranscriptItem::Thinking { content, .. }) =
                    self.view.transcript.last_mut()
                {
                    content.push_str(&delta);
                } else {
                    self.view.transcript.push(TranscriptItem::Thinking {
                        content: delta,
                        expanded: false,
                    });
                }
            }
            Event::RetryScheduled {
                attempt,
                max_attempts,
                delay_ms,
                ..
            } => {
                self.turn.retry_status = Some(format!(
                    "RETRY {attempt}/{max_attempts} ({:.1}s)",
                    delay_ms as f64 / 1000.0
                ));
            }
            Event::ToolCallStarted {
                tool_call_id,
                summary,
                ..
            } => {
                self.turn.retry_status = None;
                let diff_preview = self
                    .take_pending_approval(&tool_call_id)
                    .and_then(|(_, diff)| diff);
                let expanded = diff_preview.is_some();
                self.view.transcript.push(TranscriptItem::Tool {
                    tool_call_id,
                    summary,
                    diff_preview,
                    output: String::new(),
                    status: ToolStatus::Running,
                    started_at: Some(Instant::now()),
                    duration_ms: None,
                    expanded,
                });
            }
            Event::ToolOutputDelta {
                tool_call_id,
                delta,
                ..
            } => {
                if let Some(TranscriptItem::Tool { output, .. }) =
                    self.view.transcript.iter_mut().rev().find(|item| {
                        matches!(
                            item,
                            TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                        )
                    })
                {
                    append_bounded_output(output, &delta);
                }
            }
            Event::ToolCallCompleted {
                tool_call_id,
                tool,
                ok,
                output,
                ..
            } => {
                let status = if ok {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Failed
                };
                if let Some(TranscriptItem::Tool {
                    diff_preview,
                    output: item_out,
                    status: item_status,
                    started_at,
                    duration_ms,
                    expanded,
                    ..
                }) = self.view.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::Tool { tool_call_id: id, .. } if id == &tool_call_id
                    )
                }) {
                    *item_out = output;
                    *item_status = status;
                    *duration_ms = started_at
                        .take()
                        .map(|started| started.elapsed().as_millis() as u64);
                    *expanded = !ok || diff_preview.is_some();
                } else {
                    // Tool was denied before `ToolCallStarted` was emitted.
                    let (summary, diff_preview) = match self.take_pending_approval(&tool_call_id) {
                        Some((saved_summary, diff)) => (saved_summary, diff),
                        None => (tool.as_str().to_string(), None),
                    };
                    self.view.transcript.push(TranscriptItem::Tool {
                        tool_call_id,
                        summary,
                        diff_preview,
                        output,
                        status,
                        started_at: None,
                        duration_ms: None,
                        expanded: !ok,
                    });
                }
            }
            Event::ApprovalRequested { request, .. } => {
                self.turn.pending_approvals.push((
                    request.tool_call_id.clone(),
                    request.summary.clone(),
                    request.diff_preview.clone(),
                ));
                self.modals.open_approval(request);
                self.turn.pending_bell = true;
            }
            Event::UsageUpdated {
                step_usage,
                session_usage,
                ..
            } => {
                self.usage.latest_step_usage = Some(step_usage);
                self.usage.session_usage = session_usage;
                self.usage
                    .per_model_usage
                    .entry((self.runtime.provider, self.runtime.model.clone()))
                    .or_default()
                    .accumulate(step_usage);
            }
            Event::TurnCompleted {
                turn_id,
                auto_compacting,
            } => {
                if self.turn.active_turn_id.as_ref() == Some(&turn_id)
                    || self.turn.active_turn_id.is_none()
                {
                    if self
                        .turn
                        .turn_started_at
                        .take()
                        .is_some_and(|started| started.elapsed() >= COMPLETION_BELL_THRESHOLD)
                    {
                        self.turn.pending_bell = true;
                    }
                    self.turn.active_turn_id = None;
                    self.turn.compacting = auto_compacting;
                    self.turn.busy = auto_compacting;
                    self.turn.retry_status = None;
                    self.modals.clear_turn_overlays();
                    self.turn.pending_approvals.clear();
                    if !auto_compacting
                        && self.runtime.permission_mode == PermissionMode::Plan
                        && let Some(TranscriptItem::Assistant(plan_text)) =
                            self.view.transcript.last()
                        && !plan_text.trim().is_empty()
                    {
                        self.modals.open_plan(plan_text.clone());
                    }
                    if !auto_compacting && !self.queue.paused && !self.queue.prompts.is_empty() {
                        self.queue.pending_dispatch = true;
                    }
                }
            }
            Event::TurnFailed {
                turn_id, reason, ..
            } => {
                if self.turn.active_turn_id.as_ref() == Some(&turn_id)
                    || self.turn.active_turn_id.is_none()
                {
                    self.turn.turn_started_at = None;
                    self.turn.active_turn_id = None;
                    self.turn.compacting = false;
                    self.turn.busy = false;
                    self.turn.retry_status = None;
                    self.modals.clear_turn_overlays();
                    self.turn.pending_approvals.clear();
                    self.pause_queue_on_interruption();
                }
                self.view.transcript.push(TranscriptItem::Error(reason));
            }
            Event::CommandRejected { reason } => {
                if let Some(TranscriptItem::LocalShell {
                    status, expanded, ..
                }) = self.view.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::LocalShell {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                }) {
                    *status = ToolStatus::Failed;
                    *expanded = true;
                }
                if self.turn.active_turn_id.is_none() && !self.turn.compacting {
                    self.turn.busy = false;
                }
                self.view.transcript.push(TranscriptItem::Error(reason));
            }
            Event::ConfigUpdated {
                provider,
                model,
                reasoning_effort,
            } => {
                self.runtime.provider = provider;
                self.runtime.model = model.clone();
                self.runtime.reasoning_effort = reasoning_effort;
                self.record_recent_model(&model);
                if let Some(profile) = self
                    .runtime
                    .provider_profiles
                    .iter_mut()
                    .find(|p| p.provider == provider)
                {
                    profile.model = model.clone();
                }
                let effort_suffix = match reasoning_effort {
                    Some(level) => format!(" (effort: {})", level.as_str()),
                    None => " (effort: off)".to_string(),
                };
                self.view.transcript.push(TranscriptItem::Notice(format!(
                    "Active model: {}:{}{}",
                    provider.as_str(),
                    model,
                    effort_suffix
                )));
                self.view.follow_tail = true;
            }
            Event::PermissionModeUpdated { mode } => {
                self.runtime.permission_mode = mode;
                self.view.transcript.push(TranscriptItem::Notice(format!(
                    "Permission mode: {}",
                    mode.as_str()
                )));
                self.view.follow_tail = true;
            }
            Event::PermissionRulesUpdated { rules } => {
                self.runtime.permission_rules = rules;
            }
            Event::ContextCompactionStarted { .. } => {
                self.turn.compacting = true;
                self.turn.busy = true;
                self.turn.retry_status = None;
            }
            Event::ContextCompacted { summary } => {
                self.turn.compacting = false;
                if self.turn.active_turn_id.is_none() {
                    self.turn.busy = false;
                }
                self.usage.latest_step_usage = None;
                self.view.transcript.push(TranscriptItem::Compacted {
                    summary,
                    expanded: false,
                });
                self.view.follow_tail = true;
                if !self.turn.busy && !self.queue.paused && !self.queue.prompts.is_empty() {
                    self.queue.pending_dispatch = true;
                }
            }
            Event::ContextCompactionFailed { reason, .. } => {
                self.turn.compacting = false;
                if self.turn.active_turn_id.is_none() {
                    self.turn.busy = false;
                }
                self.pause_queue_on_interruption();
                self.view.transcript.push(TranscriptItem::Error(reason));
                self.view.follow_tail = true;
            }
            Event::LocalShellStarted { command } => {
                self.turn.busy = true;
                self.turn.retry_status = None;
                self.view.transcript.push(TranscriptItem::LocalShell {
                    command,
                    output: String::new(),
                    status: ToolStatus::Running,
                    expanded: false,
                });
                self.view.follow_tail = true;
            }
            Event::LocalShellOutputDelta { delta } => {
                if let Some(TranscriptItem::LocalShell { output, .. }) =
                    self.view.transcript.iter_mut().rev().find(|item| {
                        matches!(
                            item,
                            TranscriptItem::LocalShell {
                                status: ToolStatus::Running,
                                ..
                            }
                        )
                    })
                {
                    append_bounded_output(output, &delta);
                }
            }
            Event::LocalShellCompleted {
                command,
                ok,
                output,
            } => {
                let status = if ok {
                    ToolStatus::Succeeded
                } else {
                    ToolStatus::Failed
                };
                if let Some(TranscriptItem::LocalShell {
                    output: item_out,
                    status: item_status,
                    expanded,
                    ..
                }) = self.view.transcript.iter_mut().rev().find(|item| {
                    matches!(
                        item,
                        TranscriptItem::LocalShell {
                            status: ToolStatus::Running,
                            ..
                        }
                    )
                }) {
                    *item_out = output;
                    *item_status = status;
                    *expanded = !ok;
                } else {
                    self.view.transcript.push(TranscriptItem::LocalShell {
                        command,
                        output,
                        status,
                        expanded: !ok,
                    });
                }
                if self.turn.active_turn_id.is_none() && !self.turn.compacting {
                    self.turn.busy = false;
                    if !self.queue.paused && !self.queue.prompts.is_empty() {
                        self.queue.pending_dispatch = true;
                    }
                }
                self.view.follow_tail = true;
            }
            Event::SessionRewound {
                target_turn_id,
                scope,
                restored_files,
                removed_files,
                bash_side_effect_warning,
                history_items,
            } => {
                if scope != RewindScope::FilesOnly {
                    self.view.transcript.clear();
                    self.view.todo_items.clear();
                    self.apply_agent_event(Event::SessionHistory {
                        items: history_items,
                    });
                }
                let notice = crate::tui::status::format_rewind_notice(
                    &target_turn_id,
                    scope,
                    &restored_files,
                    &removed_files,
                    bash_side_effect_warning,
                );
                self.push_notice(notice);
            }
            Event::TodoListUpdated { items } => {
                self.view.todo_items = items;
            }
            Event::BackgroundTaskCompleted {
                task_id,
                command,
                ok,
                exit_code,
                output_tail,
            } => {
                let status = if ok {
                    "ok".to_string()
                } else if let Some(code) = exit_code {
                    format!("exit {code}")
                } else {
                    "stopped".to_string()
                };
                let mut msg = format!("Background task `{task_id}` finished ({status}): {command}");
                if !output_tail.trim().is_empty() {
                    msg.push('\n');
                    msg.push_str(output_tail.trim_end());
                }
                self.push_notice(msg);
            }
            Event::BackgroundTaskReport { message } | Event::Notice { message } => {
                self.push_notice(message);
            }
            Event::SubagentStatus {
                child_session_id,
                role,
                summary,
                done,
            } => {
                let tag = if done { "done" } else { "started" };
                self.view.footer_notice = Some(format!(
                    "[subagent:{role} {child_session_id} {tag}] {summary}"
                ));
            }
        }
    }
}

fn append_bounded_output(output: &mut String, delta: &str) {
    output.push_str(delta);
    if output.len() > MAX_LIVE_TOOL_OUTPUT_BYTES {
        let excess = output.len() - MAX_LIVE_TOOL_OUTPUT_BYTES;
        let mut cut = excess;
        while cut < output.len() && !output.is_char_boundary(cut) {
            cut += 1;
        }
        output.drain(..cut);
    }
}
