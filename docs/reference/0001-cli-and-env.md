# CLI 参数与环境变量参考

本文汇总 `oops` 二进制的全部前端子命令、全局命令行参数及宿主环境变量。配置合并优先级与 `config.toml` 写法见 [配置与模型接入](../guides/0002-configuration.md)。

## 前端入口与子命令

全局参数可置于子命令之前或之后：

| 命令形式 | 对应前端 | 子命令专属参数 |
| --- | --- | --- |
| `oops [全局参数]` | 全屏 `ratatui` TUI（默认前端） | 无 |
| `oops [全局参数] run <PROMPT> [--json]` | 单回合无头前端 | `<PROMPT>`：必填用户提问文本；`--json`：将完整 `Event` 流按 NDJSON 输出至 `stdout` |
| `oops [全局参数] repl` | 行式交互前端 | 无 |
| `oops [全局参数] serve` | `stdio` JSON-RPC 2.0 服务前端 | 无 |

## 全局 CLI 参数

出于多用户进程列表安全考虑，CLI 不提供明文 `--api-key` 参数；所有前端共用以下全局参数：

| 参数 | 取值 | 互斥参数 | 说明 |
| --- | --- | --- | --- |
| `--config <PATH>` | 文件路径 | 无 | 显式指定全局 `config.toml` 路径（覆盖 `OOPS_CONFIG` 与 `XDG_CONFIG_HOME`；文件缺失直接报错） |
| `--profile <NAME>` | 字符串 | 无 | 选择生效的 Profile（覆盖 `OOPS_PROFILE` 与 `default_profile`） |
| `--provider <PROVIDER>` | `anthropic` \| `openai-responses` \| `openai-chat` | 无 | 指定模型协议（覆盖 `OOPS_PROVIDER`，不区分大小写并兼容下划线别名） |
| `--base-url <URL>` | HTTP/HTTPS URL | 无 | 指定模型服务端点（覆盖 `OOPS_BASE_URL` 与模型协议默认端点变量） |
| `--model <MODEL>` | 字符串 | 无 | 指定模型标识符（覆盖 `OOPS_MODEL` 与 Profile 中的 `model`） |
| `--api-key-env <VAR>` | 环境变量名 | 无 | 从指定环境变量读取 API Key（为空时直接报错），并将该变量名加入 `bash` 子进程清洗名单 |
| `--max-tokens <TOKENS>` | 正整数 | 无 | 覆盖单步模型回复的最大输出 Token 数 |
| `--thinking-budget <TOKENS>` | 正整数 | 无 | 启用或覆盖推理 Token 预算（须严格小于生效的 `max_tokens`） |
| `--permission-mode <MODE>` | `default` \| `auto-edit` \| `yolo` | `--yolo` | 指定初始权限模式（兼容 `auto_edit`） |
| `--yolo` | 布尔开关 | `--permission-mode` | `--permission-mode yolo` 的简写 |
| `--resume <SESSION_ID>` | 会话 ID | `--no-session` | 按 ID 恢复当前工作区下已持久化的历史会话（仅允许 ASCII 字母、数字、`-`、`_`） |
| `--no-session` | 布尔开关 | `--resume` | 禁用 JSONL 会话与 TUI 输入历史落盘，仅在内存中运行 |

## 环境变量参考

| 环境变量 | 生效范围 | 作用与回退规则 |
| --- | --- | --- |
| `OOPS_CONFIG` | 配置定位 | 显式指定全局 `config.toml` 路径（低于 `--config`，非空且文件不存在时直接报错） |
| `OOPS_PROFILE` | Profile 选择 | 指定生效的 Profile 名称（低于 `--profile`，高于 `default_profile`） |
| `OOPS_PROVIDER` | 模型协议 | 覆盖模型协议类型（低于 `--provider`） |
| `OOPS_BASE_URL` | 端点解析 | 覆盖模型 API `base_url`（低于 `--base-url`，优先于 `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`） |
| `ANTHROPIC_BASE_URL` | 端点解析 | `anthropic` 模型协议下的端点覆盖（高于同模型协议 Profile 的 `base_url`） |
| `OPENAI_BASE_URL` | 端点解析 | `openai-responses` 与 `openai-chat` 模型协议下的端点覆盖（高于同模型协议 Profile 的 `base_url`） |
| `OOPS_MODEL` | 模型选择 | 覆盖模型标识符（低于 `--model`，高于 Profile 中的 `model`） |
| `OOPS_API_KEY` | 凭据解析 | 通用 API Key 覆盖（低于 `--api-key-env`，优先于 Profile `api_key_env` 与模型协议默认密钥变量） |
| `ANTHROPIC_API_KEY` | 凭据解析 | `anthropic` 模型协议默认读取的密钥变量 |
| `OPENAI_API_KEY` | 凭据解析 | `openai-responses` 与 `openai-chat` 模型协议默认读取的密钥变量 |
| `XDG_CONFIG_HOME` | 路径定位 | 为非空绝对路径时，默认全局配置文件定位至 `$XDG_CONFIG_HOME/oops/config.toml` |
| `XDG_DATA_HOME` | 路径定位 | 为非空绝对路径时，会话日志与 TUI 历史存放于 `$XDG_DATA_HOME/oops/`；否则回退至 `~/.local/share/oops/` |
| `HOME` | 路径定位 | `XDG_CONFIG_HOME` / `XDG_DATA_HOME` 未生效时，定位用户主目录下的 `.config` 与 `.local/share` |
| `NO_COLOR` | 终端渲染 | 设为任意非空值时禁用 TUI 的 ANSI 颜色渲染 |
