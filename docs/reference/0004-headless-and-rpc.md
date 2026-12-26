# 无头执行与 JSON-RPC 2.0 服务

`oops` 提供两种无头前端：`oops run` 面向单回合脚本与管道处理，`oops serve` 面向需要多回合交互、动态审批或回合内转向的外部宿主进程（如编辑器扩展、桌面宿主与自动化编排器）。底层收发的 `Command`、`Event` 与会话 JSONL 字段定义见 [消息与会话持久化契约](0005-wire-contracts.md)。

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

支持**统一封装方法 `command`** 与 **11 个同名简写方法**（完整方法名见 [`Command` 契约全表](0005-wire-contracts.md#command-契约全表)）两种等价形式：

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

所有引擎 `Event`（完整列表见 [`Event` 契约全表](0005-wire-contracts.md#event-契约全表)）均以无 `id` 的 JSON-RPC Notification 形式从 `stdout` 推送，`method` 固定为 `"event"`：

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
