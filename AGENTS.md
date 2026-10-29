# AGENTS.md

`oops` 是 Rust 编写的终端 Coding Agent（CLI / TUI / stdio JSON-RPC）。

## Workspace 依赖边界

严格保持单向依赖：`oops` -> `oops-agent` -> `oops-proto`。

- `oops-proto`：纯数据契约（ID、块式消息、工具定义、`Command`、`Event`、配置模型、分层错误）。
- `oops-agent`：引擎本体（LLM 协议、Actor 运行时、工具、权限策略、树状 JSONL 会话、上下文压缩、配置加载）。
- `oops`：CLI、TUI 与 `serve`（stdio JSON-RPC）入口，仅通过 `Command` / `Event` 与引擎交互。

## 核心不变量

- **Actor 隔离**：Session 状态独占在 Tokio Actor 中，通过有界通道通信，禁止前后端共享 `Arc<Mutex<SessionState>>`。
- **协议归一化**：各 Provider 的 wire 结构私有于 `oops-agent/src/llm/`，禁止 `serde_json::Value` 渗入领域模型。
- **Prompt Cache 稳定**：会话内固定 System Prompt、工具列表及顺序；禁止后台隐式注入 prompt 或动态增删工具。
- **密钥脱敏**：API key 禁止出现在 `Debug`、日志、`Event` 或错误消息中（统一显示 `[REDACTED]`）。
- **落盘顺序**：会话 JSONL 必须先写入并 `flush`，再向外发送完成事件。
- **安全边界**：文件工具禁止逃出工作区（含 `..` 与 symlink）；`edit` 仅做精确匹配。
- **注释精简**：代码尽量自解释，仅在隐蔽不变量、顺序约束或公开 API 契约处写简短中文注释，不写阶段编号或修改历史。

## 本地验证

所有 Cargo 命令通过 Nix devShell 执行（`rustc 1.100.1` / `edition = "2024"`）：

```bash
nix develop -c cargo fmt --check
nix develop -c cargo clippy --workspace --all-targets -- -D warnings
nix develop -c cargo test --workspace
```

本地联调配置见 `docs/local-test-provider.md`（已 gitignore）；项目仅认 `AGENTS.md`，不建 GitHub CI。
