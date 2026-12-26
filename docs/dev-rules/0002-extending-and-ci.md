# 功能扩展与验证门禁

> **读取时机**：新增内置工具、接入新模型协议、增改 `Command` / `Event` / CLI 契约，或准备提交代码运行本地门禁之前。

中心编排器（`SessionActor`、`PermissionPolicy`、`SseTransport`）禁止编写按工具名或模型协议名硬编码的分支判断，所有能力扩展均通过注册切口接入，并在同一变更中同步契约文档与离线单测（架构红线见 [架构边界与运行时不变量](0001-architecture-invariants.md)）。

## 标准扩展指南

### 1. 新增内置工具

1. 在 `crates/oops-agent/src/tools/` 下新建工具模块，为参数结构体标注 `#[serde(deny_unknown_fields)]`，实现 `Tool` trait：
   - `spec()`：将单工具用法、1-based 行号约定与参数限额完整写入 `ToolSpec::description` 与 `input_schema_json`（不往全局 `DEFAULT_SYSTEM_PROMPT` 堆单工具说明）。
   - `capability()`：按副作用边界声明 `ReadOnly`、`FileEdit` 或 `Restricted`。
   - `inspect()`：使用同一参数结构体校验 `WorkspaceRoot` 路径边界（越界返回 `ToolInspection::WorkspaceEscape`），并在 `build_preview == true` 时构造结构化 `ApprovalPreview`。
   - `execute()`：所有路径经 `ctx.workspace` 解析，阻塞文件或目录操作放入 `tokio::task::spawn_blocking`，长循环与子进程监听 `ctx.cancel`。
   - `is_concurrent_safe()` / `shutdown()`（按需覆盖）：若只读工具会消费或推进会话内状态，返回 `false` 使其串行调度；若工具持有后台子进程等跨回合资源，在 `shutdown()` 中实现幂等回收。
2. 在 [`crates/oops-agent/src/tools/mod.rs`](../../crates/oops-agent/src/tools/mod.rs) 的 `default_tools_with_scrubbed_env` **末尾**追加注册，保持既有工具顺序稳定。
3. 同步更新 [内置工具参考](../reference/0002-tools.md)、[权限模型与安全边界](../reference/0003-security-and-permissions.md) 与 [`docs/README.md`](../README.md) 中的工具清单与参数表（由 `docs_contract.rs` 自动校验 Schema 参数对齐），补齐正常、未知字段、工作区符号链接逃逸、取消与预览截断的接口测试。

### 2. 新增模型协议适配器

1. 在 [`crates/oops-proto/src/config.rs`](../../crates/oops-proto/src/config.rs) 为 `ProviderKind` 增加枚举变体、`as_str`、`FromStr` 及往返序列化测试。
2. 在 [`crates/oops-agent/src/config.rs`](../../crates/oops-agent/src/config.rs) 补充该模型协议的默认 `base_url` 与默认环境变量映射（`*_BASE_URL` / `*_API_KEY`）。
3. 在 `crates/oops-agent/src/llm/` 下新建私有模块，将协议请求/响应 wire 结构体保持在模块私有作用域内，组合 `SseTransport` 实现 `SseFrameHandler` 与 `LlmProvider`，并在 [`crates/oops-agent/src/llm/mod.rs`](../../crates/oops-agent/src/llm/mod.rs) 的 `build_provider` 中挂载。
4. 同步更新 [配置与模型接入](../guides/0002-configuration.md) 与 [CLI 参数与环境变量参考](../reference/0001-cli-and-env.md)，并使用本地回环 HTTP/SSE 桩覆盖正常流式文本/思考/工具调用、取消、畸形帧、限流重试与错误密钥脱敏测试。

### 3. 新增 `Command` 或 `Event` 变体

消息契约变体影响全部前端，必须在同一变更中同步更新：

1. [`crates/oops-proto/src/command.rs`](../../crates/oops-proto/src/command.rs)（同步更新 `Command::tag` 与 `Command::is_known_tag`）或 [`crates/oops-proto/src/event.rs`](../../crates/oops-proto/src/event.rs)，并补充 JSON 往返单测。
2. [`crates/oops-agent/src/runtime/mod.rs`](../../crates/oops-agent/src/runtime/mod.rs) 与 [`turn.rs`](../../crates/oops-agent/src/runtime/turn.rs)：同时覆盖空闲态、活跃回合态、手动压缩态与排空态的状态迁移。
3. 四个前端消费点与契约文档：
   - [`crates/oops/src/run.rs`](../../crates/oops/src/run.rs) 与 [`crates/oops/src/render.rs`](../../crates/oops/src/render.rs)
   - [`crates/oops/src/repl.rs`](../../crates/oops/src/repl.rs) 与 [`crates/oops/src/interactive.rs`](../../crates/oops/src/interactive.rs)
   - [`crates/oops/src/tui/app.rs`](../../crates/oops/src/tui/app.rs) 与 [`crates/oops/src/tui/ui.rs`](../../crates/oops/src/tui/ui.rs)
   - [`crates/oops/src/serve.rs`](../../crates/oops/src/serve.rs)
   - [消息与会话持久化契约](../reference/0005-wire-contracts.md) 中的 `Command` / `Event` 全表。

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
