# 架构设计与开发指南

本文面向参与 `oops` 维护与扩展的开发者，梳理三层 Crate 依赖边界、运行时核心不变量、流式传输机制、标准扩展切口与本地 CI 验证门禁。领域术语定义见 [`docs/glossary.md`](../glossary.md)，日常编码规范以 [`AGENTS.md`](../../AGENTS.md) 为准。

## Workspace 分层与模块地图

Workspace 严格维持单向依赖（由 `crates/oops/tests/dependency_boundary.rs` 自动守护），禁止反向引用或跨层泄漏职责：

```text
oops (二进制入口与四种薄前端)
  └──▶ oops-agent (SessionActor 运行时、LLM 传输与模型协议适配、工具、权限、会话与配置)
         └──▶ oops-proto (零 I/O 纯数据契约、强类型 ID 与错误枚举)
```

| Crate | 模块路径 | 核心职责 | 严禁承载的内容 |
| --- | --- | --- | --- |
| `oops-proto` | [`crates/oops-proto/src/id.rs`](../../crates/oops-proto/src/id.rs) | `SessionId`、`EntryId`、`TurnId`、`ToolCallId` 强类型校验与序列化 | Tokio 运行时、HTTP/文件 I/O、模型协议私有 wire 结构、TOML 解析、`serde_json::Value` 领域字段、权限策略逻辑 |
| | [`crates/oops-proto/src/message.rs`](../../crates/oops-proto/src/message.rs) | 块式 `Message`（`Text` / `Thinking` / `ToolUse` / `ToolResult`）、`ToolSpec`、`StopReason`、`TokenUsage` | |
| | [`crates/oops-proto/src/command.rs`](../../crates/oops-proto/src/command.rs) / [`event.rs`](../../crates/oops-proto/src/event.rs) | 前后端唯一消息契约 `Command`（11 种）与 `Event`（17 种） | |
| | [`crates/oops-proto/src/permission.rs`](../../crates/oops-proto/src/permission.rs) / [`session.rs`](../../crates/oops-proto/src/session.rs) | `PermissionMode`、`ApprovalPreview`、树状 JSONL `JournalRecord` | |
| | [`crates/oops-proto/src/config.rs`](../../crates/oops-proto/src/config.rs) / [`secret.rs`](../../crates/oops-proto/src/secret.rs) / [`error.rs`](../../crates/oops-proto/src/error.rs) | `ProviderKind`、`ThinkingConfig`、`SecretString`（`[REDACTED]`）、`OopsError` / `ErrorCode` | |
| `oops-agent` | [`crates/oops-agent/src/runtime/`](../../crates/oops-agent/src/runtime/mod.rs) | 独占会话状态的 `SessionActor`（`mod.rs`、`turn.rs`）、`SessionConfig` 与无死锁 `SessionHandle` | `clap` CLI 参数、`ratatui` / `crossterm` 终端渲染、JSON-RPC 2.0 封包或前端视图状态 |
| | [`crates/oops-agent/src/llm/`](../../crates/oops-agent/src/llm/mod.rs) | `LlmProvider`、`SseTransport` / `SseFrameHandler`（`http.rs`、`retry_after.rs`、`sse.rs`）与三个私有模型协议适配器（`anthropic.rs`、`openai_responses.rs`、`openai_chat.rs`） | |
| | [`crates/oops-agent/src/tools/`](../../crates/oops-agent/src/tools/mod.rs) | `Tool` / `ToolRegistry`、8 个内置工具（含后台进程管理与输出落盘）与 `atomic_write_file` | |
| | [`crates/oops-agent/src/workspace.rs`](../../crates/oops-agent/src/workspace.rs) / [`permission.rs`](../../crates/oops-agent/src/permission.rs) | `WorkspaceRoot` 路径守卫、`PermissionPolicy` 决策链 | |
| | [`crates/oops-agent/src/session.rs`](../../crates/oops-agent/src/session.rs) / [`compact.rs`](../../crates/oops-agent/src/compact.rs) | `SessionStore`、`SessionTimeline` 树状 JSONL 回放与修复、上下文估算与安全切分压缩 | |
| | [`crates/oops-agent/src/config.rs`](../../crates/oops-agent/src/config.rs) / [`instructions.rs`](../../crates/oops-agent/src/instructions.rs) | 分层配置合并校验（`ResolvedProviderConfig`）、`AGENTS.md` 有界加载 | |
| `oops` | [`crates/oops/src/main.rs`](../../crates/oops/src/main.rs) | `clap` CLI 解析、配置装配与前端路由 | 直接持有 `Arc<Mutex<SessionState>>`、操作模型协议 wire 类型、直接调用工具或复制引擎队列/权限策略 |
| | [`crates/oops/src/run.rs`](../../crates/oops/src/run.rs) / [`repl.rs`](../../crates/oops/src/repl.rs) / [`render.rs`](../../crates/oops/src/render.rs) | 单回合无头执行、行式 REPL 与纯文本/NDJSON 事件渲染器 | |
| | [`crates/oops/src/interactive.rs`](../../crates/oops/src/interactive.rs) | REPL 与 TUI 共用的 `/` 命令解析、终端文本净化与 `Ctrl+C` 监听器 | |
| | [`crates/oops/src/tui/`](../../crates/oops/src/tui/mod.rs) | `TerminalGuard` 生命周期与事件循环（`mod.rs`）、纯状态机（`app.rs`）、界面绘制（`ui.rs`）、Markdown 渲染（`markdown.rs`）与输入历史（`history.rs`） | |
| | [`crates/oops/src/serve.rs`](../../crates/oops/src/serve.rs) | `stdio` JSON-RPC 2.0 异步读写循环、流控背压与 EOF 自动排空 | |

## 核心架构不变量与决策记录

修改任何跨模块代码时，必须同时守住以下 6 条硬约束（背后的取舍记录于 `docs/adr/`）：

1. **单一状态所有者（[ADR 0001](../adr/0001-single-owner-session-actor.md)）**：`SessionTimeline`、`PermissionPolicy` 与跟进队列仅由 `SessionActor` 任务独占，前后端仅通过有界 `mpsc` 通道（`Command: 32`，`Event: 256`）通信，严禁引入共享锁状态或全局可变单例。
2. **模型可见即日志可重放（[ADR 0002](../adr/0002-append-only-tree-session-journal.md)）**：发往模型的每一次请求都必须能由会话固定的 `system_prompt` 加 `SessionTimeline` 当前活跃分支无损重建；严禁注入未记录的隐式提示词，也不依赖服务端的 `store` / `previous_response_id` 远端会话状态。
3. **Prompt / KV Cache 稳定性（[ADR 0003](../adr/0003-static-prompt-and-tool-surface.md)）**：`system_prompt`、工具列表顺序与 `ToolSpec` JSON Schema 在整个会话生命周期内恒定不变；权限模式切换只在 `PermissionPolicy` 与运行时准入处拦截，绝不动态改写或增删暴露给模型的工具表。
4. **先持久化后发完成事件**：在启用持久化的会话中，每条 `Message` 与 `Compaction` 节点必须先写入 JSONL 并完成 `flush` 与 `sync_data`，随后才能向前端发出 `TurnCompleted` 或 `Compacted` 事件。
5. **全路径角色交替与工具配对闭合**：无论正常结束、`Cancel`、`Steer`、中途报错、触及 `max_turns`、写盘失败、压缩还是 `/fork`，内存与磁盘历史都必须保持严格的 `User` / `Assistant` 交替与 `ToolUse` ↔ `ToolResult` 一一配对。
6. **关机静默（Quiescence）**：所有后台任务均有明确所有者与 `CancellationToken` 传播路径；`bash` 取消/超时须等待进程组终止并读尽管道；`SessionHandle::shutdown*`、`tui/mod.rs` 与 `serve.rs` 在发送 `Shutdown` 期间必须并发消费 `events`（或冲刷 `stdout`），防止双工有界通道互相阻塞死锁。

## 运行时与传输层关键机制

### `SessionActor` 推理步与工具调度

单个回合内最多迭代 `max_turns` 个推理步（默认 `50`）：

- **首步成对提交防悬空**：回合首个推理步流式响应成功返回 `Assistant` 回复后，才将首条暂存的 `User` 消息与该 `Assistant` 回复连续提交（持久化模式下刷盘落盘）；若首步推理在完成前被 `Cancel`，直接丢弃内存中的暂存 `User` 消息，不在会话树中留下孤立提问。
- **只读无状态批次并发，其余严格串行**：仅当模型单步返回 `> 1` 个工具调用，且**全部**满足 `ToolCapability::ReadOnly`、`Tool::is_concurrent_safe() == true` 并被 `PermissionPolicy` 直接放行时，使用 `join_all` 并发执行；只要包含消费会话状态的只读工具（如 `read_background_process`）、`FileEdit` / `Restricted` 工具或需审批项，整批按返回顺序串行执行，并在每个工具执行前设置 `Cancel` 与 `Steer` 检查点（被跳过的工具自动补齐带原因的 `ToolResult`）。会话退出时经 `ToolRegistry::shutdown_all` 依次触发各工具清理钩子，由后台进程管理器并行回收全部活跃子进程组。
- **超步数闭合**：当连续工具调用到达 `max_turns` 仍未收敛时，引擎为该步未执行的工具补齐 `is_error: true` 的 `ToolResult` 与合成 `Assistant` 收尾消息，并以 `StopReason::MaxTurns` 发出 `TurnCompleted`。

### `SseTransport` 流式传输与重试规则

[`crates/oops-agent/src/llm/http.rs`](../../crates/oops-agent/src/llm/http.rs) 统一收口三个模型协议适配器的网络生命周期：

- **超时、重定向、流内存与错误体限额**：TCP/TLS 连接超时 `30s`，TCP keepalive `30s`，流式分块读取超时 `120s`，显式禁用 HTTP 自动重定向（防止认证头在 3xx 跳转时透传）；SSE 解析器限制单行 `4 MiB`、单帧 `16 MiB`，单次 SSE 响应累计载荷上限 `32 MiB`（单文本/思考块 `8 MiB`，单工具参数 JSON `4 MiB`；Anthropic 内容块与 OpenAI 工具调用数上限均为 `256`）；错误响应体读取含密钥长度余量的有界字节后经 `redact_secret` 脱敏并截断至 `8 KiB`。
- **重试范围与退避**：对单次流式请求（单个推理步或单次压缩请求）在建流前遇到的连接瞬断、请求超时、HTTP `408`、可恢复 `429` / `529`（命中 `insufficient_quota`、`billing_hard_limit_reached`、`invalid_api_key` 等不可重试错误码时立即终止）及 `5xx` 执行带约 `±14%` 抖动的指数退避重试（基数 `500ms`，指数退避单次上限 `16s`，**单次流式请求总重试时间预算 `120s`**）；服务端给出的 `retry-after-ms`、`Retry-After` 以及 HTTP `429` 下的限流重置头/JSON 提示（上限 `24h`，`0ms` 保底 `250ms`）在剩余预算内原样遵守，超出剩余预算时立即快速失败；每次等待前发出 `Event::RetryScheduled` 且全程响应 `CancellationToken`。
- **流式零重放**：响应状态码为 2xx 且通过 `text/event-stream` 校验进入 SSE 帧消费阶段后，一旦连接中断直接报错返回，**绝不自动重试**，防止前端收到重复增量文本或重复触发工具执行。

## 标准扩展指南

中心编排器（`SessionActor`、`PermissionPolicy`、`SseTransport`）禁止编写按工具名或模型协议名硬编码的分支判断，所有扩展通过各自注册切口接入。

### 1. 新增内置工具

1. 在 `crates/oops-agent/src/tools/` 下新建工具模块，为参数结构体标注 `#[serde(deny_unknown_fields)]`，实现 `Tool` trait：
   - `spec()`：将单工具用法、1-based 行号约定与参数限额完整写入 `ToolSpec::description` 与 `input_schema_json`（不往全局 `DEFAULT_SYSTEM_PROMPT` 堆单工具说明）。
   - `capability()`：按副作用边界声明 `ReadOnly`、`FileEdit` 或 `Restricted`。
   - `inspect()`：使用同一参数结构体校验 `WorkspaceRoot` 路径边界（越界返回 `ToolInspection::WorkspaceEscape`），并在 `build_preview == true` 时构造结构化 `ApprovalPreview`。
   - `execute()`：所有路径经 `ctx.workspace` 解析，阻塞文件或目录操作放入 `tokio::task::spawn_blocking`，长循环与子进程监听 `ctx.cancel`。
   - `is_concurrent_safe()` / `shutdown()`（按需覆盖）：若只读工具会消费或推进会话内状态，返回 `false` 使其串行调度；若工具持有后台子进程等跨回合资源，在 `shutdown()` 中实现幂等回收。
2. 在 [`crates/oops-agent/src/tools/mod.rs`](../../crates/oops-agent/src/tools/mod.rs) 的 `default_tools_with_scrubbed_env` **末尾**追加注册，保持既有工具顺序稳定。
3. 同步更新 [内置工具参考](../reference/tools.md)、[权限模型与安全边界](../reference/security-and-permissions.md) 与 [`docs/README.md`](../README.md) 中的内置工具清单，补齐正常、未知字段、工作区符号链接逃逸、取消与预览截断的接口测试。

### 2. 新增模型协议适配器

1. 在 [`crates/oops-proto/src/config.rs`](../../crates/oops-proto/src/config.rs) 为 `ProviderKind` 增加枚举变体、`as_str`、`FromStr` 及往返序列化测试。
2. 在 [`crates/oops-agent/src/config.rs`](../../crates/oops-agent/src/config.rs) 补充该模型协议的默认 `base_url` 与默认环境变量映射（`*_BASE_URL` / `*_API_KEY`）。
3. 在 `crates/oops-agent/src/llm/` 下新建私有模块，将协议请求/响应 wire 结构体保持在模块私有作用域内，组合 `SseTransport` 实现 `SseFrameHandler` 与 `LlmProvider`，并在 [`crates/oops-agent/src/llm/mod.rs`](../../crates/oops-agent/src/llm/mod.rs) 的 `build_provider` 中挂载。
4. 使用本地回环 HTTP/SSE 桩覆盖正常流式文本/思考/工具调用、取消、畸形帧、限流重试与错误密钥脱敏测试。

### 3. 新增 `Command` 或 `Event` 变体

消息契约变体影响全部前端，必须在同一变更中同步更新：

1. [`crates/oops-proto/src/command.rs`](../../crates/oops-proto/src/command.rs)（同步更新 `Command::tag` 与 `Command::is_known_tag`）或 [`crates/oops-proto/src/event.rs`](../../crates/oops-proto/src/event.rs)，并补充 JSON 往返单测。
2. [`crates/oops-agent/src/runtime/mod.rs`](../../crates/oops-agent/src/runtime/mod.rs) 与 [`turn.rs`](../../crates/oops-agent/src/runtime/turn.rs)：同时覆盖空闲态、活跃回合态、手动压缩态与排空态的状态迁移。
3. 四个前端消费点与契约文档：
   - [`crates/oops/src/run.rs`](../../crates/oops/src/run.rs) 与 [`crates/oops/src/render.rs`](../../crates/oops/src/render.rs)
   - [`crates/oops/src/repl.rs`](../../crates/oops/src/repl.rs) 与 [`crates/oops/src/interactive.rs`](../../crates/oops/src/interactive.rs)
   - [`crates/oops/src/tui/app.rs`](../../crates/oops/src/tui/app.rs) 与 [`crates/oops/src/tui/ui.rs`](../../crates/oops/src/tui/ui.rs)
   - [`crates/oops/src/serve.rs`](../../crates/oops/src/serve.rs)
   - [无头执行、JSON-RPC 2.0 与消息契约](../reference/headless-and-rpc.md) 中的 `Command` / `Event` 全表。

## 本地开发与 CI 验证门禁

所有测试必须 100% 离线确定性运行（文件系统测试使用临时目录 `TestDir`，异步同步使用通道或 `CancellationToken`，禁止依赖外部网络或脆弱 `sleep`）。每次完成代码或文档改动后，按序运行与 [`.github/workflows/ci.yml`](../../.github/workflows/ci.yml) 一致的全套门禁：

```bash
git diff --check
nix develop -c cargo fmt --all --check
nix develop -c cargo deny check
nix develop -c cargo clippy --locked --workspace --all-targets -- -D warnings
nix develop -c cargo nextest run --locked --no-fail-fast --workspace
nix develop -c cargo test --locked --workspace --doc
RUSTDOCFLAGS="-D warnings" nix develop -c cargo doc --locked --no-deps --workspace
```
