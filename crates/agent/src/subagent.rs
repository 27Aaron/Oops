use std::sync::Arc;

use oops_proto::{Command, Event, PermissionMode, SessionId, ToolKind};
use serde::Deserialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::llm::Provider;
use crate::tools::{PendingAction, PreparedCall, ToolOutcome};
use crate::{AgentRuntime, SessionConfig};

/// Maximum nesting depth allowed for delegated subagents (prevents infinite recursion).
pub const MAX_SUBAGENT_DEPTH: u8 = 2;
/// Maximum number of subagents executed concurrently within a single parent turn.
pub(crate) const MAX_CONCURRENT_SUBAGENTS: usize = 4;
const MAX_SUBAGENT_RESULT_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SubagentRole {
    Explore,
    General,
}

impl SubagentRole {
    #[must_use]
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Explore => "explore",
            Self::General => "general",
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedSubagent {
    pub(crate) role: SubagentRole,
    pub(crate) prompt: String,
    pub(crate) model: Option<String>,
    pub(crate) worktree: bool,
    pub(crate) summary: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentInput {
    role: String,
    prompt: String,
    model: Option<String>,
    #[serde(default)]
    worktree: bool,
}

/// Returns true if a `subagent` tool call is safe to execute concurrently in a read-only/isolated
/// batch (either read-only `explore` role, or isolated `general` with `worktree: true`).
#[must_use]
pub(crate) fn is_isolated_or_readonly_subagent(arguments_json: &str) -> bool {
    #[derive(Deserialize)]
    struct BatchProbe {
        role: Option<String>,
        #[serde(default)]
        worktree: bool,
    }
    let Ok(probe) = serde_json::from_str::<BatchProbe>(arguments_json) else {
        return false;
    };
    let is_explore = probe
        .role
        .as_deref()
        .is_some_and(|r| r.trim().eq_ignore_ascii_case("explore"));
    is_explore || probe.worktree
}

pub(crate) fn prepare(arguments_json: &str) -> PreparedCall {
    let input = match serde_json::from_str::<SubagentInput>(arguments_json) {
        Ok(parsed) => parsed,
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::Subagent,
                summary: "subagent (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid arguments for `subagent`: {err}"),
                },
            };
        }
    };

    let role = match input.role.trim().to_ascii_lowercase().as_str() {
        "explore" => SubagentRole::Explore,
        "general" => SubagentRole::General,
        other => {
            return PreparedCall::Immediate {
                tool: ToolKind::Subagent,
                summary: format!("subagent ({other})"),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!(
                        "unknown subagent role `{other}`; expected `explore` or `general`"
                    ),
                },
            };
        }
    };

    let prompt = input.prompt.trim().to_string();
    if prompt.is_empty() {
        return PreparedCall::Immediate {
            tool: ToolKind::Subagent,
            summary: format!("subagent {}", role.as_str()),
            outcome: ToolOutcome {
                ok: false,
                output: "`prompt` must not be empty".to_string(),
            },
        };
    }

    if input.worktree && role == SubagentRole::Explore {
        return PreparedCall::Immediate {
            tool: ToolKind::Subagent,
            summary: "subagent explore (invalid worktree)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: "`worktree = true` is only supported for the `general` subagent role"
                    .to_string(),
            },
        };
    }

    let preview: String = prompt
        .lines()
        .next()
        .unwrap_or("")
        .chars()
        .take(60)
        .collect();
    let summary = format!("subagent {}: {preview}", role.as_str());
    PreparedCall::Action(PendingAction::Subagent(PreparedSubagent {
        role,
        prompt,
        model: input
            .model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty()),
        worktree: input.worktree,
        summary,
    }))
}

pub(crate) struct SubagentRunContext {
    pub(crate) parent_session_id: SessionId,
    pub(crate) parent_depth: u8,
    pub(crate) parent_config: SessionConfig,
    pub(crate) provider: Arc<dyn Provider>,
    pub(crate) event_tx: mpsc::Sender<Event>,
}

/// Runs a single delegated subagent in an isolated session context and returns only its
/// distilled final conclusion (discarding intermediate reads/searches from the parent context).
pub(crate) async fn execute_subagent(
    ctx: SubagentRunContext,
    task: PreparedSubagent,
    cancel: CancellationToken,
) -> ToolOutcome {
    if cancel.is_cancelled() {
        return ToolOutcome {
            ok: false,
            output: "subagent cancelled".to_string(),
        };
    }

    let parent_depth = ctx.parent_depth;
    if parent_depth >= MAX_SUBAGENT_DEPTH {
        return ToolOutcome {
            ok: false,
            output: format!(
                "maximum subagent nesting depth ({MAX_SUBAGENT_DEPTH}) reached; complete this task directly"
            ),
        };
    }

    let mut child_cfg = ctx.parent_config.clone();
    child_cfg.resume_session = None;
    child_cfg.yolo = child_cfg.config.permission_mode == PermissionMode::Bypass;

    if task.worktree && child_cfg.config.permission_mode == PermissionMode::Plan {
        return ToolOutcome {
            ok: false,
            output: "blocked subagent worktree creation in plan (read-only) mode; switch mode before modifying git worktrees".to_string(),
        };
    }

    let active_worktree = if task.worktree {
        match crate::worktree::PreparedWorktree::create(
            &ctx.parent_config.workspace_root,
            ctx.parent_config.sessions_dir.as_deref(),
            &cancel,
        )
        .await
        {
            Ok(wt) => {
                let scoped_root = if wt.workspace_subdir.as_os_str().is_empty() {
                    wt.path.clone()
                } else {
                    let candidate = wt.path.join(&wt.workspace_subdir);
                    if !tokio::fs::try_exists(&candidate).await.unwrap_or(false) {
                        wt.cleanup().await;
                        return ToolOutcome {
                            ok: false,
                            output: format!(
                                "subagent worktree is missing workspace subdirectory `{}` at HEAD",
                                wt.workspace_subdir.display()
                            ),
                        };
                    }
                    candidate
                };
                child_cfg.workspace_root = scoped_root;
                Some(wt)
            }
            Err(err) => {
                return ToolOutcome {
                    ok: false,
                    output: format!("subagent worktree setup failed: {err}"),
                };
            }
        }
    } else {
        None
    };

    match task.role {
        SubagentRole::Explore => {
            // Explore subagents are strictly read-only and prefer fast_model when configured.
            child_cfg.yolo = false;
            child_cfg.config.permission_mode = PermissionMode::Plan;
            if let Some(model) = task.model.or_else(|| child_cfg.config.fast_model.clone()) {
                let _ = child_cfg.config.switch_model(model);
            }
        }
        SubagentRole::General => {
            if let Some(model) = task.model {
                let _ = child_cfg.config.switch_model(model);
            }
        }
    }

    let mut child_session = match AgentRuntime::start_child_session(
        child_cfg,
        Arc::clone(&ctx.provider),
        ctx.parent_session_id.clone(),
        parent_depth + 1,
    )
    .await
    {
        Ok(handle) => handle,
        Err(err) => {
            if let Some(wt) = &active_worktree {
                wt.cleanup().await;
            }
            return ToolOutcome {
                ok: false,
                output: format!("failed to start {} subagent: {err}", task.role.as_str()),
            };
        }
    };

    let child_id = child_session.session_id().clone();
    let _ = ctx
        .event_tx
        .send(Event::SubagentStatus {
            child_session_id: child_id.clone(),
            role: task.role.as_str().to_string(),
            summary: task.summary.clone(),
            done: false,
        })
        .await;

    let delegated_prompt = match task.role {
        SubagentRole::Explore => format!(
            "[Subagent role: explore (read-only research)]\n{}\n\nReturn a concise, factual summary of findings and exact file paths/line numbers.",
            task.prompt
        ),
        SubagentRole::General => format!(
            "[Subagent role: general]\n{}\n\nReturn a concise summary of changes made and verification results.",
            task.prompt
        ),
    };

    if child_session
        .send(Command::SubmitPrompt {
            prompt: delegated_prompt,
        })
        .await
        .is_err()
    {
        let _ = child_session.shutdown().await;
        if let Some(wt) = &active_worktree {
            wt.cleanup().await;
        }
        let _ = ctx
            .event_tx
            .send(Event::SubagentStatus {
                child_session_id: child_id.clone(),
                role: task.role.as_str().to_string(),
                summary: task.summary.clone(),
                done: true,
            })
            .await;
        return ToolOutcome {
            ok: false,
            output: "subagent failed to accept delegated prompt".to_string(),
        };
    }

    let mut latest_text = String::new();
    let mut final_ok = true;
    let mut failure_reason: Option<String> = None;

    loop {
        tokio::select! {
            () = cancel.cancelled() => {
                let _ = child_session.send(Command::CancelTurn).await;
                let _ = child_session.shutdown().await;
                if let Some(wt) = &active_worktree {
                    wt.cleanup().await;
                }
                let _ = ctx
                    .event_tx
                    .send(Event::SubagentStatus {
                        child_session_id: child_id.clone(),
                        role: task.role.as_str().to_string(),
                        summary: format!("{} (cancelled)", task.summary),
                        done: true,
                    })
                    .await;
                return ToolOutcome {
                    ok: false,
                    output: format!("subagent {} ({child_id}) cancelled", task.role.as_str()),
                };
            }
            maybe_ev = child_session.next_event() => {
                let Some(ev) = maybe_ev else {
                    final_ok = false;
                    failure_reason = Some("subagent channel closed unexpectedly".to_string());
                    break;
                };
                match ev {
                    Event::TextDelta { delta, .. } => {
                        latest_text.push_str(&delta);
                    }
                    Event::ToolCallStarted { .. } => {
                        // Reset accumulated step text so only the distilled final reply is returned.
                        latest_text.clear();
                    }
                    Event::ApprovalRequested { request, .. } => {
                        // Non-interactive subagents deny unapproved actions safely rather than hanging.
                        let _ = child_session
                            .send(Command::ResolveApproval {
                                tool_call_id: request.tool_call_id,
                                decision: oops_proto::ApprovalDecision::Deny,
                                feedback: Some("subagent cannot prompt interactively; use read-only tools or request user action from parent".to_string()),
                            })
                            .await;
                    }
                    Event::TurnCompleted { .. } => break,
                    Event::TurnFailed { reason, .. } => {
                        final_ok = false;
                        failure_reason = Some(reason);
                        break;
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = child_session.shutdown().await;
    let _ = ctx
        .event_tx
        .send(Event::SubagentStatus {
            child_session_id: child_id.clone(),
            role: task.role.as_str().to_string(),
            summary: task.summary.clone(),
            done: true,
        })
        .await;

    if !final_ok {
        let mut extra = String::new();
        if let Some(wt) = &active_worktree {
            match wt.inspect_changes(&CancellationToken::new()).await {
                Ok(report) if report.has_changes => {
                    extra = format!(
                        "\n(leftover worktree preserved at `{}` on branch `{}` because partial changes exist)",
                        wt.path.display(),
                        wt.branch
                    );
                }
                _ => {
                    wt.cleanup().await;
                }
            }
        }
        return ToolOutcome {
            ok: false,
            output: format!(
                "subagent {} ({child_id}) failed: {}{extra}",
                task.role.as_str(),
                failure_reason.unwrap_or_else(|| "unknown error".to_string())
            ),
        };
    }

    let trimmed = latest_text.trim();
    let mut body = if trimmed.len() > MAX_SUBAGENT_RESULT_BYTES {
        let mut cut = MAX_SUBAGENT_RESULT_BYTES;
        while cut > 0 && !trimmed.is_char_boundary(cut) {
            cut -= 1;
        }
        format!(
            "{}\n\n[subagent output truncated at {MAX_SUBAGENT_RESULT_BYTES} bytes]",
            &trimmed[..cut]
        )
    } else if trimmed.is_empty() {
        "(subagent completed with empty response)".to_string()
    } else {
        trimmed.to_string()
    };

    if let Some(wt) = &active_worktree {
        match wt.inspect_changes(&cancel).await {
            Ok(report) if report.has_changes => {
                body.push_str(&format!(
                    "\n\n[worktree preserved]\nbranch: {}\npath: {}\nstatus:\n{}",
                    wt.branch,
                    wt.path.display(),
                    report.status_porcelain
                ));
                if !report.diff_preview.is_empty() {
                    body.push_str(&format!("\ndiff:\n{}", report.diff_preview));
                }
            }
            _ => {
                wt.cleanup().await;
                body.push_str("\n\n[worktree cleaned up: no changes]");
            }
        }
    }

    ToolOutcome {
        ok: true,
        output: format!(
            "[subagent {} | session={child_id}]\n{body}",
            task.role.as_str()
        ),
    }
}
