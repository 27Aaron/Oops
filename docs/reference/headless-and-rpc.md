# 无头执行、JSON-RPC 2.0 与消息契约

`oops` 提供两种无头前端：`oops run` 面向单回合脚本与管道处理，`oops serve` 面向需要多回合交互、动态审批或回合内转向的外部宿主进程（如编辑器扩展、桌面宿主与自动化编排器）。所有前端底层共用同一套 `Command`、`Event` 与会话 JSONL 数据契约。

## `oops run` 单回合无头前端

```bash
oops [全局参数] run "<prompt>" [--json]
```

### 输出流约定

- **默认纯文本输出**：
  - `stdout`：仅输出模型的 `TextDelta` 正文内容（非空时保证末尾换行），可直接通过管道传给下游工具。
  - `stderr`：输出 `[session] <id>`、`[tool] <name> <args>`、`[tool ok|tool err] <name>: <output>`（单行截断为 `120` 字符）、`[approval required] <tool>`、`[retry ...]`、`[compacted] ...`、`[warning] ...`、`[cancelled]`、`[stopped: max_turns limit reached]` 或 `error: ...`；回合非取消结束且 Token 用量非零时输出 `[usage] in=... out=... cache_read=... cache_write=...`。
- **`--json` NDJSON 输出**：
  - `stdout`：按事件发生顺序每行输出一条 `Event` JSON，直到收到终态事件（`turn_completed` 或 `error`）。
  - `stderr`：仅输出进程级启动校验或致命 I/O 错误。

### 非交互审批行为

`oops run` 不读取 `stdin`。在 `default` 权限模式下，一旦工具调用触发 `ApprovalRequired`，前端立即自动发送拒绝决策：

```json
{"type":"approve_tool","tool_use_id":"call_1","decision":{"type":"deny","reason":"non-interactive run; pass --yolo or --permission-mode auto-edit"}}
```

模型收到拒绝结果后可改用只读工具完成回答；因此工具被拒本身不会直接令进程退出失败。若自动化任务需要写入工作区文件或运行命令，请在命令行显式传入 `--permission-mode auto-edit` 或 `--yolo`。

### 退出码表

| 退出码 | 触发条件 |
| --- | --- |
| `0` | 回合以 `end_turn`、`max_tokens`、`stop_sequence` 等正常停止原因完成 |
| `1` | 启动配置校验失败、回合收到 `Event::Error`、推理步数触及 `max_turns` 上限，或 `SessionActor` 异常中断 |
| `130` | 收到 `Ctrl+C`（`SIGINT`）导致回合以 `cancelled` 结束，或连续两次 `Ctrl+C` 强制终止 |

## `oops serve` JSON-RPC 2.0 服务

```bash
oops [全局参数] serve
```

`oops serve` 经 `stdin` 读取请求、经 `stdout` 推送响应与事件通知，采用 **每行一条 UTF-8 JSON（NDJSON）** 帧格式，空行忽略，行尾兼容 `\n` 与 `\r\n`。

### 流控与资源边界

| 限制项 | 阈值 | 超限行为 |
| --- | --- | --- |
| `stdin` 单行最大字节数 | `1 MiB`（`1,048,576` 字节） | 丢弃该超长行直至换行符，返回 `-32700` 错误并继续服务后续请求 |
| 待派发命令队列上限 | `64` 条 | 暂停继续读取 `stdin`，向调用方施加流控背压 |
| 出站消息缓冲上限 | `512` 条待写队列 + `256` 槽异步写通道 | 写缓冲满时暂停从 `SessionActor` 拉取事件并暂停读 `stdin`，待 `stdout` 消费后恢复 |

### 请求调用格式

支持**统一封装方法 `command`** 与 **11 个同名简写方法**两种等价形式。

1. **统一封装（`method: "command"`）**：`params` 直接传入带 `"type"` 标签的 `Command` 对象：
   ```json
   {"jsonrpc":"2.0","id":1,"method":"command","params":{"type":"prompt","text":"检查 Cargo.toml"}}
   ```
2. **简写方法（`method: "<command_tag>"`）**：`method` 直接填命令标签，`params` 填其余字段对象（禁止在简写 `params` 内重复传入 `"type"`；无参命令可省略 `params` 或传 `null`）：
   ```json
   {"jsonrpc":"2.0","id":1,"method":"prompt","params":{"text":"检查 Cargo.toml"}}
   {"jsonrpc":"2.0","id":2,"method":"tree"}
   ```

### 受理响应与 Notification 规则

- **带 `id` 的请求**（`id` 可为字符串、数字或 `null`）：命令成功送入 `SessionActor` 通道后立即返回受理确认（无需等待回合执行完毕）：
  ```json
  {"jsonrpc":"2.0","id":1,"result":{"accepted":true}}
  ```
- **省略 `id` 的请求（JSON-RPC Notification）**：成功入队后不返回 `result` 帧；若触发方法不存在（`-32601`）或参数错误（`-32602`）同样不回复；但当整行无法解析（`-32700`）或违反 JSON-RPC 2.0 基础信封结构（`-32600`）时，按 JSON-RPC 2.0 规范以 `"id": null` 返回错误帧。

### JSON-RPC 错误码表

| 错误码 | 含义 | 触发条件 |
| --- | --- | --- |
| `-32700` | Parse error | 单行超过 `1 MiB`、包含非法 UTF-8 字节，或 JSON 语法解析失败 |
| `-32600` | Invalid Request | 顶层非 JSON 对象、包含未知信封字段、`jsonrpc` 字段不等于 `"2.0"`、`id` 类型非字符串/数字/`null`，或缺失字符串类型的 `method` |
| `-32601` | Method not found | `method` 既非 `"command"`，也不属于已知的 11 个 `Command` 标签 |
| `-32602` | Invalid params | `params` 缺失必填项、包含未知字段、简写 `params` 携带 `"type"`、类型不匹配，或 `EntryId` / `ToolCallId` 为空串/纯空白 |
| `-32000` | Actor closed | `SessionActor` 已关闭或服务端正在关机，无法继续派发已排队的命令 |

### 事件通知推送格式

所有引擎 `Event` 均以无 `id` 的 JSON-RPC Notification 形式从 `stdout` 推送，`method` 固定为 `"event"`：

```json
{"jsonrpc":"2.0","method":"event","params":{"type":"session_opened","session_id":"sess-1735200000000-42-1"}}
{"jsonrpc":"2.0","method":"event","params":{"type":"turn_started","turn_id":"turn-1"}}
{"jsonrpc":"2.0","method":"event","params":{"type":"text_delta","text":"OK"}}
{"jsonrpc":"2.0","method":"event","params":{"type":"turn_completed","turn_id":"turn-1","stop_reason":"end_turn","usage":{"input_tokens":18,"output_tokens":4,"cache_read_input_tokens":0,"cache_creation_input_tokens":0}}}
```

### 审批交互闭环示例

当工具调用需要审批时，客户端先收到 `approval_required` 事件通知，随后发送 `approve_tool` 请求即可放行或拒绝：

```json
{"jsonrpc":"2.0","method":"event","params":{"type":"approval_required","tool_use_id":"call_1","tool_name":"bash","preview":{"kind":"command","command":"cargo test","workdir":"crates/oops-proto"}}}
{"jsonrpc":"2.0","id":3,"method":"approve_tool","params":{"tool_use_id":"call_1","decision":{"type":"allow_once"}}}
```

### `stdin` EOF 排空与关闭时序

- **管道自然结束（`stdin` EOF）**：`oops serve` 自动向引擎发送 `drain` 命令进入排空状态。此时引擎拒绝后续新输入（对残余输入发出 `warning`），**待当前活跃回合及已排队的 `follow_up` 全部跑完并冲刷完 `stdout` 事件**后以退出码 `0` 结束；排空期间若产生新的 `approval_required`（因 `stdin` 已关闭无法接收审批答复），服务端自动以 `reason: "stdin closed"` 拒绝该工具调用，防止进程挂死。
- **立即关机**：客户端主动发送 `{"jsonrpc":"2.0","id":99,"method":"shutdown"}` 或向服务进程发送 `SIGINT`（`Ctrl+C`），服务端立即取消在途推理步与工具子进程，在有界超时（`5s` 事件消费 + `2s` 写通道冲刷）内完成关机静默后以退出码 `0` 退出（若 `SessionActor` 异常崩溃则退出码为 `1`）。

## `Command` 契约全表

所有 `Command` 序列化采用 `#[serde(tag = "type", rename_all = "snake_case")]`（反序列化启用严格字段校验）：

| `type` / 简写方法名 | 参数字段 | 运行期行为 | 示例 `Command` JSON |
| --- | --- | --- | --- |
| `prompt` | `text: string` | 空闲态立即启动新回合（空白文本返回 `config` 错误）；忙碌态追加至跟进队列（空白或排空期发出 `warning` 忽略） | `{"type":"prompt","text":"修复编译告警"}` |
| `steer` | `text: string` | 空闲态等同 `prompt`；活跃回合中在当前推理步后或下一工具检查点抢占介入（手动压缩期间转入跟进队列） | `{"type":"steer","text":"改用迭代实现，不引入递归"}` |
| `follow_up` | `text: string` | 空闲态等同 `prompt`；忙碌态追加至跟进队列按 FIFO 顺序启动新回合 | `{"type":"follow_up","text":"完成后补齐文档测试"}` |
| `approve_tool` | `tool_use_id: string`, `decision: ApprovalDecision` | 匹配当前等待审批的 `tool_use_id`（`allow_once`、`allow_session`、带可选 `reason` 的 `deny`）；活跃回合内 ID 不匹配时发出 `warning`，空闲态忽略 | `{"type":"approve_tool","tool_use_id":"call_1","decision":{"type":"deny","reason":"禁止修改锁文件"}}` |
| `set_permission_mode` | `mode: "default" \| "auto-edit" \| "yolo"` | 空闲态与忙碌态均立即更新权限策略；若当前正等待审批且新模式允许放行，立即解除阻塞继续执行 | `{"type":"set_permission_mode","mode":"auto-edit"}` |
| `compact` | 无 | 仅空闲态执行手动上下文压缩；忙碌态发出 `warning` 并忽略 | `{"type":"compact"}` |
| `tree` | 无 | 仅空闲态返回 `session_tree` 事件；忙碌态发出 `warning` 并忽略 | `{"type":"tree"}` |
| `fork` | `entry_id: string` | 仅空闲态将分支头切换至指定闭合节点并发出 `branch_switched`；忙碌态发出 `warning` 并忽略 | `{"type":"fork","entry_id":"e-2"}` |
| `cancel` | 无 | 取消当前活跃回合（以 `cancelled` 完成）或手动压缩（发出 `cancelled` 错误），并清空跟进队列；空闲态无操作 | `{"type":"cancel"}` |
| `drain` | 无 | 进入排空状态：空闲态且跟进队列为空时直接退出，否则待活跃回合与跟进队列全部完成后退出 | `{"type":"drain"}` |
| `shutdown` | 无 | 立即取消在途任务并终止 `SessionActor` | `{"type":"shutdown"}` |

## `Event` 契约全表

所有 `Event` 序列化采用 `#[serde(tag = "type", rename_all = "snake_case")]`：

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
| `warning` | `message` | 非致命告警（如自动压缩失败 `"auto compaction failed: ..."`、忙碌态忽略空闲命令、空白输入或排空期忽略新输入） |
| `error` | `code`, `message`, `retryable` | 终止当前回合或空闲命令的错误（同时清空跟进队列）；`code` 枚举见 [故障排查手册](../guides/troubleshooting.md#标准错误码对照表) |

## 会话 JSONL 持久化格式

会话日志文件（`schema_version = 1`）首行为 `header`，后续每行为追加写入的不可变 `entry` 节点（消息或压缩摘要）：

```json
{"record":"header","schema_version":1,"session_id":"sess-1735200000000-42-1","cwd":"/workspace/demo","model":"claude-sonnet-4-5","created_at_ms":1735200000000}
{"record":"entry","id":"e-1","timestamp_ms":1735200000100,"kind":{"type":"message","message":{"role":"user","content":[{"type":"text","text":"读取 Cargo.toml"}]}}}
{"record":"entry","id":"e-5","parent_id":"e-4","timestamp_ms":1735200005000,"kind":{"type":"compaction","summary":"已完成依赖检查与单元测试验证。","kept_from_entry_id":"e-3"}}
```
