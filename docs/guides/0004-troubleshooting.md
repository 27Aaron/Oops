# 故障排查手册

本文按运行时实际输出的报错前缀、状态提示与错误码归类常见故障，给出原因判定与修复步骤。

## 标准错误码对照表

`Event::Error`（可见于 `oops run --json` 与 `oops serve`）携带以下 10 类 `ErrorCode`：

| `code` | 错误前缀（`stderr` / TUI） | `retryable` | 典型原因与优先检查项 |
| --- | --- | --- | --- |
| `config` | `config error: ...` | `false` | 启动缺少 `model` 或 API Key、TOML 语法/未知字段错误、多 Profile 未指定默认项、项目配置含禁用字段，或空闲态提交了空白提问 |
| `auth` | `authentication error: ...` | `false` | HTTP `401` / `403`（或携带鉴权错误码的响应），API Key 无效、过期，或选错 `provider` 导致鉴权头不匹配 |
| `rate_limited` | `rate limited: ...` | `true` | HTTP `429` / `529` 耗尽 `max_retries` 次退避重试、`Retry-After` 超出 `120s` 单次请求预算，或账户配额耗尽（配额耗尽时 `retryable` 仍按错误码归类，但传输层在首次命中时即停止重试） |
| `network` | `network error: ...` | `true` | DNS 解析失败、连接超时（`30s`）、读流超时（`120s`）、SSE 流中途断开，或网关 `5xx` 耗尽重试 |
| `protocol` | `protocol error: ...` | `false` | 服务端未返回 `text/event-stream`、SSE JSON 帧畸形或超流大小限额、压缩摘要为空，或会话 JSONL 中间行损坏 |
| `tool` | `tool error: ...` | `false` | 工具运行期底层失败，或读取的目标路径不存在 |
| `permission_denied` | `permission denied: ...` | `false` | 路径逃逸工作区（`..`、外部符号链接或悬空符号链接），或工具审批被拒绝 |
| `cancelled` | `cancelled` | `false` | 手动压缩任务被 `Esc` / `Ctrl+C` 或 `cancel` 命令取消（活跃回合被取消时发出 `stop_reason: "cancelled"` 的 `TurnCompleted`） |
| `io` | `io error: ...` | `false` | 会话目录无写权限、磁盘已满，或会话 JSONL `flush` / `sync_data` 失败 |
| `internal` | `internal error: ...` | `false` | 内部阻塞线程池任务异常终止或状态不变量失败 |

## 配置与启动类报错

### `missing model: set --model, OOPS_MODEL, or configure a profile`
- **原因**：未找到任何全局/项目 `config.toml` Profile，同时命令行未传 `--model`、环境变量未设 `OOPS_MODEL`。
- **修复**：临时运行传入 `oops --model <模型名>`，或按 [快速上手](0001-quickstart.md#方式二创建全局配置文件) 创建 `~/.config/oops/config.toml`。

### `missing API key for provider '<provider>'` 或 `--api-key-env is not set or empty`
- **原因**：生效模型协议对应的环境变量为空，或通过 `--provider` 切换了与 Profile 不同的模型协议（跨模型协议切换时会自动忽略原 Profile 的 `api_key_env` 与 `api_key`）。
- **修复**：
  1. 确认当前 shell 已 `export` 对应变量（`anthropic` 默认读 `ANTHROPIC_API_KEY`，`openai-responses` 与 `openai-chat` 默认读 `OPENAI_API_KEY`，通用覆盖读 `OOPS_API_KEY`）。
  2. 若显式传了 `--api-key-env CUSTOM_KEY`，检查 `echo "${#CUSTOM_KEY}"` 是否大于 `0`。

### `multiple profiles configured (...) without default_profile`
- **原因**：配置文件合并后存在 2 个及以上 Profile，未设置顶层 `default_profile`，也未传 `--profile` 或 `OOPS_PROFILE`。
- **修复**：在 `~/.config/oops/config.toml` 顶层添加 `default_profile = "<名称>"`，或启动时指定 `oops --profile <名称>`。

### `project config ... must not set base_url / api_key / api_key_env`
- **原因**：当前工作区下的 `.oops/config.toml` 写入了端点或凭据字段，触发仓库隔离保护（见 [ADR 0004](../adr/0004-untrusted-project-config-isolation.md)）。
- **修复**：将 `base_url`、`api_key_env`、`api_key` 移至全局 `~/.config/oops/config.toml` 或环境变量中，项目 `.oops/config.toml` 仅保留 `model`、`max_tokens`、`context_window`、`thinking`、`max_turns` 等非敏感参数。

### `thinking.budget_tokens (N) must be less than max_tokens (M)`
- **原因**：推理 Token 预算大于或等于 `max_tokens`（默认 `8192`）。
- **修复**：调大 `--max-tokens`（例如 `--max-tokens 16384 --thinking-budget 8192`）或调小 `thinking.budget_tokens`。

### `invalid TOML in <path>:<line>:<col>: unknown field ...`
- **原因**：配置文件启用了 `deny_unknown_fields`（出于安全脱敏，报错不回显原始配置行）。
- **修复**：打开报错指示的文件行列号，核对键名是否在 [配置字段表](0002-configuration.md#configtoml-结构参考) 中（注意区分顶层 `max_turns` 与 `[profiles.<name>]` 内的 `max_tokens`）。

### `warning: failed to load AGENTS.md: ...`
- **原因**：工作区根目录下的 `AGENTS.md` 包含非法 UTF-8 字节、无读取权限，或是指向工作区外部的符号链接（启动阶段仅向 `stderr` 输出该警告并跳过加载，不阻断会话启动，也不产生 `Event::Error`）。
- **修复**：将 `AGENTS.md` 转为工作区内的普通 UTF-8 文件（`file -bi AGENTS.md` 核查编码），不要使用指向工作区外的软链接。

## 网络与兼容网关排障

### 自定义网关报 HTTP `404` 或 `protocol error`（非 `text/event-stream`）
- **原因**：`provider` 模型协议与网关实际支持的路由不匹配，或 `base_url` 填写了完整接口路径而非基础前缀。
- **排查步骤**：
  1. 核对模型协议：仅兼容传统 `/chat/completions` 的网关必须配置 `provider = "openai-chat"`（误设为 `openai-responses` 会请求 `/responses` 导致 `404`）。
  2. 核对 `base_url`：只填到主机或版本前缀（如 `https://gateway.example.com`、`https://gateway.example.com/v1` 或 `https://ark.example.com/api/v3`），**不要**在 `base_url` 末尾手写 `/chat/completions` 或 `/messages`。
  3. 若上游返回 HTML 登录页或拦截页而非 `Content-Type: text/event-stream`，检查代理环境变量（`HTTPS_PROXY`）与网关鉴权策略。

## 工具执行与权限拦截排障

### `oops run` 中工具被拒并提示 `non-interactive run; pass --yolo or --permission-mode auto-edit`
- **原因**：`oops run` 为无头单回合前端，在默认 `default` 权限模式下自动拒绝一切需人工审批的工具调用。
- **修复**：仅需写改工作区文件时加 `--permission-mode auto-edit`；还需无人值守运行 `bash` 命令时加 `--yolo`。

### TUI 审批弹窗按 `y` 或 `A` 没反应
- **原因**：
  1. 弹窗刚出现后的 `250ms` 内处于防误触保护窗口，需稍停顿再按键。
  2. 会话免批快捷键为大写 `A`（`Shift+a`），小写 `a` 不会触发放行。
  3. 对 `bash` 工具按大写 `A` 只会放行当次调用：`bash` 的工具能力分级为 `Restricted`，在 `default` / `auto-edit` 模式下不可获得会话免批。

### `bash` 命令内读不到宿主的 `*_API_KEY`、`*_TOKEN` 或 `*SECRET*` 环境变量
- **原因**：`bash` 工具启动子进程前会自动清洗名称命中敏感模式的环境变量及配置声明的 `api_key_env`，防止凭据泄露进命令输出与会话日志。
- **处理**：这是预期安全边界。若被测命令依赖某个假测试桩变量，请在命令串内显式传入非真实凭据的临时值，不要依赖宿主导出的真实密钥变量。

### `[stopped: max_turns limit reached]`（`oops run` 退出码为 `1`）
- **原因**：单个回合内连续迭代的推理步数达到了 `max_turns`（默认 `50`）。引擎已自动补齐未执行工具的闭合记录并安全持久化。
- **修复**：在 TUI / REPL 中直接输入「继续完成剩余步骤」启动新回合，或在 `config.toml` 顶层调高 `max_turns`。

## 会话恢复与 `oops serve` 集成排障

### `--resume <session_id>` 报错找不到会话、ID 非法或未停在 `/fork` 节点
- **排查步骤**：
  1. `SessionId` 仅允许 ASCII 字母、数字、`-` 与 `_`。
  2. 会话按**规范化工作区路径的哈希值**分目录隔离存储（位于 `$XDG_DATA_HOME/oops/sessions/<hash>/<session_id>.jsonl` 或 `~/.local/share/oops/sessions/<hash>/`）。必须在创建该会话时的**同一工作区根目录**下执行 `--resume`。
  3. 若上次在执行 `/fork <entry_id>` 后未发送新消息即退出，`--resume` 打开时会默认停在 JSONL 文件末尾的最后一条节点，再次执行 `/fork <entry_id>` 即可切回。
  4. 若报 `protocol error` 提示非末尾行损坏，说明 JSONL 文件中间行被外部改动损坏；若只是崩溃导致最后一行截断，`oops` 打开时会自动截断修复。

### `oops serve` 客户端卡住收不到新事件或未退出
- **排查步骤**：
  1. 检查客户端是否持续消费 `stdout`：出站缓冲写满后，服务端会暂停读取 `stdin` 与拉取引擎事件以施加流控背压。
  2. 检查是否遗漏了未答复的 `approval_required` 事件通知：在 `stdin` 仍保持打开的状态下，引擎会一直等待对应的 `approve_tool`（或 `cancel` / `steer` / `shutdown`）请求。
  3. 若通过管道单次投喂请求，写完请求后记得**关闭子进程 `stdin`**（触发自动排空 `drain`）或显式发送 `{"jsonrpc":"2.0","id":2,"method":"drain"}`。
