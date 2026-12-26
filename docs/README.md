# Oops 文档中心

`oops` 是基于 Rust（`edition = "2024"`，MSRV `1.100`）构建的终端编程智能体。底层由独占会话状态的 Tokio `SessionActor` 驱动，原生适配 Anthropic Messages、OpenAI Responses 与 OpenAI Chat Completions 流式接口，并通过统一的 `Command` / `Event` 消息通道向四种前端暴露一致能力：

| 运行入口 | 适用场景 | 交互形态 |
| --- | --- | --- |
| `oops` | 日常终端编码与审阅 | 全屏 `ratatui` TUI，支持流式展示、Diff/命令审批弹窗、回合中转向（`Steer`）与队列跟进（`FollowUp`） |
| `oops run "<prompt>"` | CI 脚本、批处理与管道组合 | 单轮无头运行；默认 `stdout` 输出正文，加 `--json` 输出完整 `Event` NDJSON 流 |
| `oops repl` | 轻量终端连接、无全屏环境 | 行式交互会话，支持内联审批与 `/mode`、`/compact`、`/tree`、`/fork` |
| `oops serve` | 编辑器插件、桌面端或外部进程集成 | `stdio` JSON-RPC 2.0 服务，双向流式收发 `Command` 与 `Event` |

## 文档导航

按任务目标查阅对应手册：

1. [快速上手](quickstart.md)：构建二进制、配置 API 密钥，跑通四种运行入口。
2. [配置与模型接入](configuration.md)：四层配置优先级、`config.toml` 字段说明、多 Profile 切换、兼容网关 `base_url` 规则、环境变量、CLI 参数及项目 `AGENTS.md` 加载。
3. [交互操作与会话管理](usage.md)：TUI 快捷键、审批弹窗操作、REPL 交互、斜杠命令、树状 JSONL 会话分支（`/tree` 与 `/fork`）与上下文压缩。
4. [无头执行与 JSON-RPC 协议](headless-and-rpc.md)：`oops run` 退出码与输出流约定、`oops serve` JSON-RPC 2.0 协议规范与 `Command` / `Event` 完整字段参考。
5. [工具能力、权限与安全边界](security-and-permissions.md)：6 个内置工具的参数与资源限额、`default` / `auto-edit` / `yolo` 权限判定链、工作区防逃逸、原子写入与子进程环境变量清洗。
6. [架构设计与开发指南](architecture.md)：三层 Crate 单向依赖、核心运行时不变量、流式重试机制、扩展内置工具/模型协议/事件契约的步骤与本地 CI 验证门禁。
7. [故障排查手册](troubleshooting.md)：按报错前缀与错误码检索配置、鉴权、网络、工具拒绝、会话恢复与协议集成的修复方法。

## 按场景直达

- **首次接入官方 API 或自建兼容网关**：阅读 [快速上手](quickstart.md#配置凭据与默认模型) 与 [模型协议与端点拼接](configuration.md#模型协议与端点拼接)。
- **在执行途中纠正方向或回退对话分支**：阅读 [回合中干预](usage.md#回合中干预) 与 [树状会话与分支回溯](usage.md#树状会话与分支回溯)。
- **通过外部程序驱动 `oops`**：阅读 [`oops serve` JSON-RPC 2.0 协议](headless-and-rpc.md#oops-serve-json-rpc-20-协议)。
- **定位运行时报错或权限拦截**：直接检索 [故障排查手册](troubleshooting.md)。
- **参与代码贡献或二次开发**：阅读 [架构设计与开发指南](architecture.md) 与仓库根目录的 [AGENTS.md](../AGENTS.md)。
