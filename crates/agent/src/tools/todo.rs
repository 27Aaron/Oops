use std::collections::HashSet;

use oops_proto::{TodoItem, TodoStatus, ToolKind};
use serde::Deserialize;

use super::{PendingAction, PreparedCall, ToolOutcome};

const MAX_TODO_ITEMS: usize = 100;
const MAX_ITEM_CONTENT_BYTES: usize = 512;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TodoWriteArgs {
    items: Vec<TodoItem>,
}

pub(crate) fn prepare(arguments_json: &str) -> PreparedCall {
    let parsed: TodoWriteArgs = match serde_json::from_str(arguments_json) {
        Ok(args) => args,
        Err(err) => {
            return PreparedCall::Immediate {
                tool: ToolKind::TodoWrite,
                summary: "todo_write (invalid arguments)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("invalid `todo_write` arguments: {err}"),
                },
            };
        }
    };

    if parsed.items.len() > MAX_TODO_ITEMS {
        return PreparedCall::Immediate {
            tool: ToolKind::TodoWrite,
            summary: "todo_write (too many items)".to_string(),
            outcome: ToolOutcome {
                ok: false,
                output: format!("`todo_write` supports at most {MAX_TODO_ITEMS} items"),
            },
        };
    }

    let mut seen_ids = HashSet::with_capacity(parsed.items.len());
    let mut normalized = Vec::with_capacity(parsed.items.len());
    for item in parsed.items {
        let id = item.id.trim().to_string();
        let content = item.content.trim().to_string();
        if id.is_empty() || content.is_empty() {
            return PreparedCall::Immediate {
                tool: ToolKind::TodoWrite,
                summary: "todo_write (empty field)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: "each todo item must have a non-empty `id` and `content`".to_string(),
                },
            };
        }
        if content.len() > MAX_ITEM_CONTENT_BYTES {
            return PreparedCall::Immediate {
                tool: ToolKind::TodoWrite,
                summary: "todo_write (content too long)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!(
                        "todo item `{id}` content exceeds {MAX_ITEM_CONTENT_BYTES} bytes"
                    ),
                },
            };
        }
        if !seen_ids.insert(id.clone()) {
            return PreparedCall::Immediate {
                tool: ToolKind::TodoWrite,
                summary: "todo_write (duplicate id)".to_string(),
                outcome: ToolOutcome {
                    ok: false,
                    output: format!("duplicate todo item id `{id}`"),
                },
            };
        }
        normalized.push(TodoItem {
            id,
            content,
            status: item.status,
        });
    }

    let summary = format!("todo_write ({} items)", normalized.len());
    PreparedCall::Action(PendingAction::TodoUpdate {
        items: normalized,
        summary,
    })
}

#[must_use]
pub(crate) fn format_todo_outcome(items: &[TodoItem]) -> String {
    let mut pending = 0usize;
    let mut in_progress = 0usize;
    let mut completed = 0usize;
    let mut blocked = 0usize;
    for item in items {
        match item.status {
            TodoStatus::Pending => pending += 1,
            TodoStatus::InProgress => in_progress += 1,
            TodoStatus::Completed => completed += 1,
            TodoStatus::Blocked => blocked += 1,
        }
    }
    format!(
        "updated task list ({} total: {} completed, {} in_progress, {} pending, {} blocked)",
        items.len(),
        completed,
        in_progress,
        pending,
        blocked
    )
}
