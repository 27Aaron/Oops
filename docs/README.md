# Oops 文档中心

`oops` 是基于 Rust（`edition = "2024"`，MSRV `1.100`）构建的终端编程智能体。底层由独占会话状态的 Tokio `SessionActor` 驱动，原生适配 `anthropic`、`openai-responses` 与 `openai-chat` 三种模型协议，并通过统一的 `Command` / `Event` 消息通道驱动四种前端：

| 前端 | 适用场景 | 交互形态 |
| --- | --- | --- |
| `oops` | 日常终端编码与审阅 | 全屏 `ratatui` TUI，支持流式展示、Diff/命令审批弹窗、回合内转向（`Steer`）与排队跟进（`FollowUp`） |
| `oops run "<prompt>"` | CI 脚本、批处理与管道组合 | 单回合无头执行；默认 `stdout` 输出正文，加 `--json` 输出完整 `Event` NDJSON 流 |
| `oops repl` | 轻量终端连接、无全屏环境 | 行式交互会话，支持内联审批与 `/mode`、`/compact`、`/tree`、`/fork` |
| `oops serve` | 编辑器扩展、桌面宿主或编排器集成 | `stdio` JSON-RPC 2.0 服务，双向流式收发 `Command` 与 `Event` |

全仓统一领域概念定义见 [领域术语表（`glossary.md`）](glossary.md)。

## 使用指南（`guides/`）

1. [0001：快速上手](guides/0001-quickstart.md)：构建二进制、配置凭据与默认模型，验证四种前端。
2. [0002：配置与模型接入](guides/0002-configuration.md)：五层配置优先级、`config.toml` 字段与多 Profile 切换、模型协议与 `base_url` 版本拼接、项目级配置限制及工作区 `AGENTS.md` 加载。
3. [0003：交互操作与会话管理](guides/0003-usage.md)：TUI 布局与快捷键、审批弹窗、REPL 内联交互、斜杠命令、回合中干预、树状会话分叉（`/tree` 与 `/fork`）及上下文压缩。
4. [0004：故障排查手册](guides/0004-troubleshooting.md)：按报错前缀、标准错误码与集成现象定位配置、网关、权限审批、会话恢复及 JSON-RPC 流控问题。

## 契约与安全参考（`reference/`）

1. [0001：CLI 参数与环境变量参考](reference/0001-cli-and-env.md)：前端子命令、全局命令行开关、互斥规则与宿主环境变量字典。
2. [0002：内置工具参考](reference/0002-tools.md)：8 个内置工具的逐项参数 Schema、返回格式、截断/落盘规则与后台进程协作流。
3. [0003：权限模型与安全边界](reference/0003-security-and-permissions.md)：`default` / `auto-edit` / `yolo` 五步权限决策链、工作区路径守卫、输出落盘与本地文件权限、凭据脱敏与 `bash` 环境变量清洗。
4. [0004：无头执行与 JSON-RPC 2.0 服务](reference/0004-headless-and-rpc.md)：`oops run` 输出流与退出码、`oops serve` JSON-RPC 2.0 传输、流控背压、错误码与 EOF 排空时序。
5. [0005：消息与会话持久化契约](reference/0005-wire-contracts.md)：`oops-proto` 暴露的 `Command`（11 种）、`Event`（17 种）全字段表与会话 JSONL `JournalRecord` 持久化格式。

## 架构规范与工程决策（`dev-rules/` & `adr/`）

- 开发规范（`dev-rules/`）：
  1. [0001：架构边界与运行时不变量](dev-rules/0001-architecture-invariants.md)：三层 Crate 单向依赖、六条核心架构不变量、`SessionActor` 推理步调度与 `SseTransport` 流式重试机制。
  2. [0002：功能扩展与验证门禁](dev-rules/0002-extending-and-ci.md)：新增内置工具、模型协议适配器与 `Command` / `Event` 变体的标准步骤，以及离线测试与本地 CI 门禁。
- 架构决策记录（`adr/`）：
  1. [0001：单所有者 SessionActor 与有界双工消息通道](adr/0001-single-owner-session-actor.md)
  2. [0002：追加式树状 JSONL 会话日志作为唯一上下文真值](adr/0002-append-only-tree-session-journal.md)
  3. [0003：会话期内固定系统提示词与工具表结构](adr/0003-static-prompt-and-tool-surface.md)
  4. [0004：项目级配置剥离服务端点与凭据字段](adr/0004-untrusted-project-config-isolation.md)
- [AGENTS.md](../AGENTS.md)：仓库日常编码与提交准则。
