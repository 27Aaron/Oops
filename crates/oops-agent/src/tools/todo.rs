use std::collections::HashSet;

use oops_proto::{Event, OopsError, TodoItem, TodoStatus, ToolSpec};
use schemars::JsonSchema;
use serde::Deserialize;
use tokio::sync::Mutex;

use crate::llm::BoxFuture;
use crate::tools::{
    Tool, ToolCapability, ToolContext, ToolOutput, parse_args, tool_input_schema_json,
};

const MAX_TODO_ITEMS: usize = 32;
const MAX_TODO_ID_BYTES: usize = 64;
const MAX_TODO_CONTENT_BYTES: usize = 512;

fn default_merge() -> bool {
    true
}

#[derive(Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
enum TodoStatusArg {
    Pending,
    InProgress,
    Completed,
    Cancelled,
}

impl From<TodoStatusArg> for TodoStatus {
    fn from(value: TodoStatusArg) -> Self {
        match value {
            TodoStatusArg::Pending => Self::Pending,
            TodoStatusArg::InProgress => Self::InProgress,
            TodoStatusArg::Completed => Self::Completed,
            TodoStatusArg::Cancelled => Self::Cancelled,
        }
    }
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct TodoUpdateItem {
    #[schemars(description = "Unique identifier for the checklist item (1..=64 bytes).")]
    id: String,
    #[serde(default)]
    #[schemars(
        description = "Task description (required for new items or when merge=false; optional when updating an existing item with merge=true)."
    )]
    content: Option<String>,
    #[serde(default)]
    #[schemars(
        description = "Item status: pending, in_progress, completed, or cancelled (defaults to pending for new items)."
    )]
    status: Option<TodoStatusArg>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct UpdateTodosArgs {
    #[serde(default = "default_merge")]
    #[schemars(
        description = "When true (default), merge updates by id into the existing checklist so status flips only require {id, status}. When false, replace the entire checklist (pass an empty array to clear)."
    )]
    merge: bool,
    #[schemars(
        description = "Ordered checklist items to create, update, or replace (max 32 items)."
    )]
    todos: Vec<TodoUpdateItem>,
}

/// 会话级实时任务清单工具：状态随当前 `ToolRegistry` 实例隔离，无全局共享单例。
#[derive(Default)]
pub(crate) struct UpdateTodosTool {
    items: Mutex<Vec<TodoItem>>,
}

impl Tool for UpdateTodosTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "update_todos".into(),
            description: "Create or update the live execution checklist shown to the user. Defaults to merge=true so flipping status only needs {id, status}; pass merge=false with an empty list to clear. Prefer keeping at most one item in_progress at a time."
                .into(),
            input_schema_json: tool_input_schema_json::<UpdateTodosArgs>(),
        }
    }

    fn capability(&self) -> ToolCapability {
        ToolCapability::ReadOnly
    }

    fn is_concurrent_safe(&self) -> bool {
        false
    }

    fn execute<'a>(
        &'a self,
        input_json: &'a str,
        _ctx: &'a ToolContext,
    ) -> BoxFuture<'a, Result<ToolOutput, OopsError>> {
        Box::pin(async move {
            let args: UpdateTodosArgs = match parse_args(input_json) {
                Ok(a) => a,
                Err(out) => return Ok(out),
            };

            let mut guard = self.items.lock().await;
            let next = match apply_todo_update(&guard, args.merge, args.todos) {
                Ok(updated) => updated,
                Err(msg) => return Ok(ToolOutput::err(msg)),
            };
            *guard = next.clone();
            drop(guard);

            let summary = format_todo_snapshot(&next);
            Ok(ToolOutput::ok(summary).with_event(Event::TodosUpdated { items: next }))
        })
    }

    fn on_branch_switched(&self) -> BoxFuture<'_, Vec<Event>> {
        Box::pin(async move {
            let mut guard = self.items.lock().await;
            if guard.is_empty() {
                return Vec::new();
            }
            guard.clear();
            vec![Event::TodosUpdated { items: Vec::new() }]
        })
    }
}

/// 事务性应用清单更新：先全量校验所有条目，再产出新快照，避免半成品污染状态。
fn apply_todo_update(
    existing: &[TodoItem],
    merge: bool,
    updates: Vec<TodoUpdateItem>,
) -> Result<Vec<TodoItem>, String> {
    let mut seen_ids = HashSet::with_capacity(updates.len());
    let mut result = if merge {
        existing.to_vec()
    } else {
        Vec::with_capacity(updates.len())
    };

    for item in updates {
        let id = validate_text("todo id", &item.id, MAX_TODO_ID_BYTES)?;
        if !seen_ids.insert(id.clone()) {
            return Err(format!("duplicate todo id `{id}` in request"));
        }

        let content = match item.content {
            Some(raw) => Some(validate_text(
                &format!("todo content for `{id}`"),
                &raw,
                MAX_TODO_CONTENT_BYTES,
            )?),
            None => None,
        };
        let status = item.status.map(TodoStatus::from);

        if let Some(pos) = result
            .iter()
            .position(|existing_item| existing_item.id == id)
        {
            if let Some(new_content) = content {
                result[pos].content = new_content;
            }
            if let Some(new_status) = status {
                result[pos].status = new_status;
            }
        } else {
            let Some(new_content) = content else {
                return Err(format!(
                    "todo `{id}` is new and requires non-empty `content`"
                ));
            };
            result.push(TodoItem {
                id,
                content: new_content,
                status: status.unwrap_or(TodoStatus::Pending),
            });
        }
    }

    if result.len() > MAX_TODO_ITEMS {
        return Err(format!(
            "todo list exceeds maximum of {MAX_TODO_ITEMS} items (got {})",
            result.len()
        ));
    }

    Ok(result)
}

fn validate_text(label: &str, raw: &str, max_bytes: usize) -> Result<String, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("{label} must not be empty"));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(format!("{label} must not contain control characters"));
    }
    if trimmed.len() > max_bytes {
        return Err(format!(
            "{label} exceeds maximum length of {max_bytes} bytes"
        ));
    }
    Ok(trimmed.to_owned())
}

fn format_todo_snapshot(items: &[TodoItem]) -> String {
    if items.is_empty() {
        return "Todos: (empty)".to_owned();
    }
    let completed = items
        .iter()
        .filter(|i| i.status == TodoStatus::Completed)
        .count();
    let mut lines = Vec::with_capacity(items.len() + 1);
    lines.push(format!("Todos ({completed}/{} completed):", items.len()));
    for item in items {
        lines.push(format!(
            "- {} {}: {} ({})",
            item.status.icon(),
            item.id,
            item.content,
            item.status
        ));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::TestDir;

    #[tokio::test]
    async fn supports_merge_replace_clear_and_emits_todos_updated_event() {
        let dir = TestDir::new("todo-lifecycle");
        let ctx = dir.tool_context();
        let tool = UpdateTodosTool::default();

        let created = tool
            .execute(
                r#"{"todos":[{"id":"1","content":"Inspect code","status":"in_progress"},{"id":"2","content":"Write tests"}]}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!created.is_error);
        assert!(created.content.contains("Todos (0/2 completed):"));
        assert!(
            created
                .content
                .contains("- [>] 1: Inspect code (in_progress)")
        );
        assert!(created.content.contains("- [ ] 2: Write tests (pending)"));
        assert_eq!(
            created.events,
            vec![Event::TodosUpdated {
                items: vec![
                    TodoItem {
                        id: "1".into(),
                        content: "Inspect code".into(),
                        status: TodoStatus::InProgress,
                    },
                    TodoItem {
                        id: "2".into(),
                        content: "Write tests".into(),
                        status: TodoStatus::Pending,
                    },
                ],
            }]
        );

        // merge=true 默认允许仅传 id + status 翻转状态，保留原 content 与顺序。
        let merged = tool
            .execute(
                r#"{"todos":[{"id":"1","status":"completed"},{"id":"2","status":"in_progress"}]}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(!merged.is_error);
        assert!(merged.content.contains("Todos (1/2 completed):"));
        assert!(merged.content.contains("- [x] 1: Inspect code (completed)"));
        assert!(
            merged
                .content
                .contains("- [>] 2: Write tests (in_progress)")
        );

        // merge=false 传空数组清空清单。
        let cleared = tool
            .execute(r#"{"merge":false,"todos":[]}"#, &ctx)
            .await
            .unwrap();
        assert!(!cleared.is_error);
        assert_eq!(cleared.content, "Todos: (empty)");
        assert_eq!(
            cleared.events,
            vec![Event::TodosUpdated { items: Vec::new() }]
        );
    }

    #[tokio::test]
    async fn rejects_invalid_inputs_transactionally_without_corrupting_state() {
        let dir = TestDir::new("todo-invalid");
        let ctx = dir.tool_context();
        let tool = UpdateTodosTool::default();

        let seed = tool
            .execute(r#"{"todos":[{"id":"1","content":"Keep me"}]}"#, &ctx)
            .await
            .unwrap();
        assert!(!seed.is_error);

        // 重复 id
        let dup = tool
            .execute(
                r#"{"todos":[{"id":"2","content":"A"},{"id":"2","content":"B"}]}"#,
                &ctx,
            )
            .await
            .unwrap();
        assert!(dup.is_error);
        assert!(dup.content.contains("duplicate todo id"));
        assert!(dup.events.is_empty());

        // 新增条目缺少 content
        let missing_content = tool
            .execute(r#"{"todos":[{"id":"new","status":"completed"}]}"#, &ctx)
            .await
            .unwrap();
        assert!(missing_content.is_error);
        assert!(
            missing_content
                .content
                .contains("requires non-empty `content`")
        );

        // 含控制字符
        let ctrl = tool
            .execute(r#"{"todos":[{"id":"2","content":"bad\nline"}]}"#, &ctx)
            .await
            .unwrap();
        assert!(ctrl.is_error);
        assert!(ctrl.content.contains("control characters"));

        // 超过 32 条上限
        let too_many: Vec<_> = (1..=33)
            .map(|i| serde_json::json!({"id": format!("t{i}"), "content": format!("Task {i}")}))
            .collect();
        let cap_err = tool
            .execute(
                &serde_json::json!({"merge": false, "todos": too_many}).to_string(),
                &ctx,
            )
            .await
            .unwrap();
        assert!(cap_err.is_error);
        assert!(cap_err.content.contains("exceeds maximum of 32 items"));

        // 验证之前的 seed 状态完好无损。
        let check = tool
            .execute(r#"{"todos":[{"id":"1","status":"completed"}]}"#, &ctx)
            .await
            .unwrap();
        assert!(!check.is_error);
        assert!(check.content.contains("Todos (1/1 completed):"));
        assert!(check.content.contains("Keep me"));

        // 切换分支时清空非空清单并产生清空事件，再次调用无多余事件。
        let reset_events = tool.on_branch_switched().await;
        assert_eq!(
            reset_events,
            vec![Event::TodosUpdated { items: Vec::new() }]
        );
        assert!(tool.on_branch_switched().await.is_empty());
    }
}
