# 消息与会话持久化契约

本文定义 [`oops-proto`](../../crates/oops-proto/src/lib.rs) 暴露的三类稳定序列化契约：前端发往引擎的 `Command`（11 种）、引擎推向前端的 `Event`（18 种），以及磁盘追加式会话日志 `JournalRecord`（`schema_version = 1`）。所有前端（TUI、REPL、`oops run`、`oops serve`）均共用同一套定义；JSON-RPC 2.0 信封封装规则见 [无头执行与 JSON-RPC 2.0 服务](0004-headless-and-rpc.md)。

## `Command` 契约全表

所有 `Command` 序列化采用 `#[serde(tag = "type", rename_all = "snake_case")]`，反序列化启用严格未知字段拒绝（`deny_unknown_fields`）：

| `type` / JSON-RPC 简写方法名 | 参数字段 | 运行期行为 | 示例 `Command` JSON |
| --- | --- | --- | --- |
| `prompt` | `text: string` | 空闲态立即启动新回合（空白文本返回 `config` 错误）；忙碌态追加至跟进队列（空白或排空期发出 `warning` 忽略） | `{"type":"prompt","text":"修复编译告警"}` |
| `steer` | `text: string` | 空闲态等同 `prompt`；活跃回合中在当前推理步后或下一工具检查点抢占介入（手动压缩期间转入跟进队列） | `{"type":"steer","text":"改用迭代实现，不引入递归"}` |
| `follow_up` | `text: string` | 空闲态等同 `prompt`；忙碌态追加至跟进队列按 FIFO 顺序启动新回合 | `{"type":"follow_up","text":"完成后补齐文档测试"}` |
| `approve_tool` | `tool_use_id: string`, `decision: ApprovalDecision` | 匹配当前等待审批的 `tool_use_id`（`allow_once`、`allow_session`、带可选 `reason` 的 `deny`）；活跃回合内 ID 不匹配时发出 `warning`，空闲态忽略 | `{"type":"approve_tool","tool_use_id":"call_1","decision":{"type":"deny","reason":"禁止修改锁文件"}}` |
| `set_permission_mode` | `mode: "default" \| "auto-edit" \| "yolo"` | 空闲态与忙碌态均立即更新权限策略（兼容 `"auto_edit"`）；若当前正等待审批且新模式允许放行，立即解除阻塞继续执行 | `{"type":"set_permission_mode","mode":"auto-edit"}` |
| `compact` | 无 | 仅空闲态执行手动上下文压缩；忙碌态发出 `warning` 并忽略 | `{"type":"compact"}` |
| `tree` | 无 | 仅空闲态返回 `session_tree` 事件；忙碌态发出 `warning` 并忽略 | `{"type":"tree"}` |
| `fork` | `entry_id: string` | 仅空闲态将分支头切换至指定闭合节点并发出 `branch_switched`；忙碌态发出 `warning` 并忽略 | `{"type":"fork","entry_id":"e-2"}` |
| `cancel` | 无 | 取消当前活跃回合（以 `cancelled` 完成）或手动压缩（发出 `cancelled` 错误），并清空跟进队列；空闲态无操作 | `{"type":"cancel"}` |
| `drain` | 无 | 进入排空状态：空闲态且跟进队列为空时直接退出，否则待活跃回合与跟进队列全部完成后退出 | `{"type":"drain"}` |
| `shutdown` | 无 | 立即取消在途任务并终止 `SessionActor` | `{"type":"shutdown"}` |

## `Event` 契约全表

所有 `Event` 序列化采用 `#[serde(tag = "type", rename_all = "snake_case")]`（可见于 `oops run --json` 的 NDJSON 输出流与 `oops serve` 的 `"method": "event"` 通知帧）：

| `type` | 关键字段 | 触发时机 |
| --- | --- | --- |
| `session_opened` | `session_id` | 启用 JSONL 持久化时，`SessionActor` 启动后发出的首条事件 |
| `turn_started` | `turn_id` | 新回合开始执行（含排队的 `follow_up` 启动时） |
| `text_delta` | `text` | 流式收到模型正文增量片段 |
| `thinking_delta` | `text` | 流式收到模型推理（Thinking / Reasoning）增量片段 |
| `tool_call_started` | `id`, `name` | 模型开始流式输出某个工具调用块 |
| `tool_call_delta` | `id`, `input_json_delta` | 流式收到工具参数 JSON 片段 |
| `tool_call_completed` | `id`, `name`, `input_json` | 单个工具调用块参数接收完毕 |
| `approval_required` | `tool_use_id`, `tool_name`, `preview` | 工具需人工审批；`preview.kind` 为 `diff`（`path`, `unified_diff`）、`command`（`command`, 可选 `workdir`）或 `generic`（`summary`） |
| `tool_execution_completed` | `id`, `name`, `output`, `is_error` | 工具执行完毕（含被拒绝、因转向/取消跳过或返回业务错误，此时 `is_error: true`） |
| `usage_updated` | `usage` | 单推理步流式响应收到 Token 用量统计（`input_tokens`, `output_tokens`, `cache_read_input_tokens`, `cache_creation_input_tokens`） |
| `retry_scheduled` | `attempt`, `max_attempts`, `delay_ms`, `reason` | 建立 SSE 流前的瞬态错误触发退避重试等待前发出 |
| `turn_completed` | `turn_id`, `stop_reason`, `usage` | 回合消息完成持久化（持久化模式下 `flush` + `sync_data`）后发出，`usage` 为整回合累计值；`stop_reason` 为 `"end_turn"`、`"tool_use"`、`"max_tokens"`、`"max_turns"`、`"stop_sequence"`、`"cancelled"` 或上游自定义字符串 |
| `compacted` | 可选 `entry_id`, `summary`, `kept_messages` | 自动或手动压缩完成后发出（`--no-session` 内存模式或手动 `/compact` 因历史尚短无需切分时省略 `entry_id`，后者 `summary` 为 `"nothing to compact yet"`） |
| `session_tree` | `session_id`, 可选 `head`, `nodes` | 响应 `tree` 命令，返回全部 `BranchNode` 列表 |
| `branch_switched` | `head`, `message_count` | 响应 `fork` 命令，成功切换活跃分支头后发出 |
| `todos_updated` | `items` | `update_todos` 工具更新任务清单或 `/fork` 切换分支重置非空清单时发出；每项含 `id`、`content` 与 `status` |
| `warning` | `message` | 非致命告警（如自动压缩失败 `"auto compaction failed: ..."`、忙碌态忽略空闲命令、空白输入或排空期忽略新输入） |
| `error` | `code`, `message`, `retryable` | 终止当前回合或空闲命令的错误（同时清空跟进队列）；`code` 枚举见 [故障排查手册](../guides/0004-troubleshooting.md#标准错误码对照表) |

## 会话 JSONL 持久化格式

持久化会话文件（`SESSION_SCHEMA_VERSION = 1`，设计取舍见 [ADR 0002](../adr/0002-append-only-tree-session-journal.md)）位于 `$XDG_DATA_HOME/oops/sessions/<workspace_hash>/<session_id>.jsonl`。首行固定为 `header`，后续每行为追加写入的不可变 `entry` 节点（`message` 或 `compaction`）：

```json
{"record":"header","schema_version":1,"session_id":"sess-1735200000000-42-1","cwd":"/workspace/demo","model":"claude-sonnet-4-5","created_at_ms":1735200000000}
{"record":"entry","id":"e-1","timestamp_ms":1735200000100,"kind":{"type":"message","message":{"role":"user","content":[{"type":"text","text":"读取 Cargo.toml"}]}}}
{"record":"entry","id":"e-5","parent_id":"e-4","timestamp_ms":1735200005000,"kind":{"type":"compaction","summary":"已完成依赖检查与单元测试验证。","kept_from_entry_id":"e-3"}}
```

读取安全性约束：
- **崩溃尾行自愈**：打开已有会话时，若最后一行因断电或强杀出现半行 JSON 截断，加载器自动回退截断至最后一条完整记录并刷盘。
- **中间损坏硬报错**：若首行 `header` 缺失、`schema_version` 不兼容，或文件非末尾行解析失败，直接返回 `OopsError::Protocol` 拒绝加载，绝不静默跳过损坏历史。
