# 故障排查手册

本文按运行时实际输出的报错前缀、状态提示与协议错误码归类常见故障，给出原因判定与恢复步骤。

## 标准错误码对照表

`Event::Error`（可见于 `oops run --json` 与 `oops serve`）携带以下 10 类 `ErrorCode`：

| `code` | 错误前缀（`stderr` / TUI） | `retryable` | 典型原因与优先检查项 |
| --- | --- | --- | --- |
| `config` | `config error: ...` | `false` | 缺少 `model` 或 API Key、TOML 语法/未知字段错误、Profile 未指定、项目配置含禁用字段 |
| `auth` | `authentication error: ...` | `false` | HTTP `401` / `403`，API Key 无效、过期，或选错 `provider` 导致鉴权头不匹配 |
| `rate_limited` | `rate limited: ...` | `true` | HTTP `429`（或过载状态码）在耗尽 `max_retries` 次退避重试后仍未恢复 |
| `network` | `network error: ...` | `true` | DNS 解析失败、连接超时（`30s`）、读流超时（`120s`）或网关 `5xx` 耗尽重试 |
| `protocol` | `protocol error: ...` | `false` | 服务端未返回 `text/event-stream`、SSE JSON 帧畸形、压缩摘要为空或会话日志中部损坏 |
| `tool` | `tool error: ...` | `false` | 工具运行期底层失败 |
| `permission_denied` | `permission denied: ...` | `false` | 路径逃逸工作区（`..` 或外部符号链接），或审批被拒绝 |
| `cancelled` | `cancelled` | `false` | 用户按 `Esc` / `Ctrl+C` 或客户端发送 `cancel` / `shutdown` |
| `io` | `io error: ...` | `false` | 会话目录无写权限、磁盘已满，或 `AGENTS.md` 非合法 UTF-8 |
| `internal` | `internal error: ...` | `false` | 后台阻塞线程池任务异常终止 |

## 配置与启动类报错

### `missing model: set --model, OOPS_MODEL, or configure a profile`
- **原因**：未找到任何全局/项目 `config.toml` Profile，同时命令行未传 `--model`、环境变量未设 `OOPS_MODEL`。
- **修复**：临时运行传入 `oops --model <模型名>`，或按 [快速上手](quickstart.md#方式二创建全局配置文件推荐) 创建 `~/.config/oops/config.toml`。

### `missing API key for provider '<provider>'` 或 `--api-key-env is not set or empty`
- **原因**：生效协议对应的环境变量为空，或通过 `--provider` 临时切换了与 Profile 不同的协议（跨协议切换时会自动忽略原 Profile 的 `api_key_env` 与 `api_key`）。
- **修复**：
  1. 确认当前 shell 已 `export` 对应变量（`anthropic` 默认读 `ANTHROPIC_API_KEY`，OpenAI 协议默认读 `OPENAI_API_KEY`，通用覆盖读 `OOPS_API_KEY`）。
  2. 若显式传了 `--api-key-env CUSTOM_KEY`，检查 `echo "${#CUSTOM_KEY}"` 是否大于 `0`。

### `multiple profiles configured (...) without default_profile`
- **原因**：配置文件合并后存在 2 个及以上 Profile，但未设置顶层 `default_profile`，也未传 `--profile` 或 `OOPS_PROFILE`。
- **修复**：在 `~/.config/oops/config.toml` 顶层添加 `default_profile = "<名称>"`，或启动时指定 `oops --profile <名称>`。

### `project config ... must not set base_url / api_key / api_key_env`
- **原因**：当前仓库下的 `.oops/config.toml` 写入了端点或凭据字段，触发防恶意仓库隔离保护。
- **修复**：将 `base_url`、`api_key_env`、`api_key` 移至全局 `~/.config/oops/config.toml` 或环境变量中，仓库内 `.oops/config.toml` 仅保留 `model`、`max_tokens`、`context_window`、`thinking`、`max_turns` 等非敏感参数。

### `thinking.budget_tokens (N) must be less than max_tokens (M)`
- **原因**：推理 Token 预算大于或等于 `max_tokens`（默认 `8192`）。
- **修复**：调大 `--max-tokens`（例如 `--max-tokens 16384 --thinking-budget 8192`）或调小 `thinking.budget_tokens`。

### `invalid TOML in <path>:<line>:<col>: unknown field ...`
- **原因**：配置文件启用了 `deny_unknown_fields`（出于安全脱敏，报错不会打印原始配置行）。
- **修复**：打开报错指示的文件行号，核对键名是否在 [配置字段表](configuration.md#configtoml-结构参考) 中（例如注意区分顶层 `max_turns` 与 `[profiles.<name>]` 内的 `max_tokens`）。

### `warning: failed to load AGENTS.md: ...`
- **原因**：工作区根目录下的 `AGENTS.md` 包含非法 UTF-8 字节、无读取权限，或是指向工作区外部的符号链接。
- **修复**：将 `AGENTS.md` 转为普通 UTF-8 文件（`file -bi AGENTS.md` 核查编码），不要使用指向仓库外的软链接。

## 网络与兼容网关排障

### 自定义网关报 HTTP `404` 或 `protocol error`（非 `text/event-stream`）
- **原因**：`provider` 协议类型与网关实际支持的路由不匹配，或 `base_url` 填写了完整接口路径而非基础前缀。
- **排查步骤**：
  1. 核对网关协议：仅兼容传统 `/chat/completions` 的第三方服务必须配置 `provider = "openai-chat"`（若误设为 `openai-responses` 会请求 `/responses` 导致 `404`）。
  2. 核对 `base_url`：只填到主机或版本前缀（如 `https://gateway.example.com`、`https://gateway.example.com/v1` 或 `https://ark.example.com/api/v3`），**不要**在 `base_url` 末尾手写 `/chat/completions` 或 `/messages`。
  3. 若上游返回 HTML 登录页或网关拦截 JSON 而非 `Content-Type: text/event-stream`，检查代理环境变量（`HTTPS_PROXY`）与网关鉴权网关策略。

## 工具执行与权限拦截排障

### `oops run` 中工具失败并提示 `non-interactive run; pass --yolo or --permission-mode auto-edit`
- **原因**：`oops run` 为非交互批处理模式，在默认 `default` 权限模式下会自动拒绝一切写文件与 `bash` 审批请求。
- **修复**：仅需写改工作区文件时加 `--permission-mode auto-edit`；还需无人值守运行 `bash` 命令时加 `--yolo`。

### TUI 审批弹窗按 `y` 或 `A` 没反应
- **原因**：
  1. 弹窗刚出现后的 `250ms` 内处于防误触保护窗口，需稍停顿再按键。
  2. 会话级放行快捷键为大写 `A`（`Shift+a`），小写 `a` 不会触发审批。
  3. 对 `bash` 工具按 `A` 只会放行当次调用，`bash` 属于 `Restricted` 工具，出于安全策略不支持在 `default` / `auto-edit` 模式下获得全会话免批。

### `bash` 命令内读不到宿主的 `*_API_KEY`、`*_TOKEN` 或 `*SECRET*` 环境变量
- **原因**：`bash` 工具启动子进程前会自动清洗名称匹配敏感规则的环境变量与配置中声明的 `api_key_env`，防止密钥泄漏进命令输出与会话日志。
- **处理**：这是预期安全行为。若被测命令依赖某个假测试密钥（如单测桩），请在命令串内显式传入无敏感内含的临时值，不要依赖宿主导出的真实凭据变量。

### `[stopped: max_turns limit reached]`（`oops run` 退出码为 `1`）
- **原因**：单轮用户请求连续执行的「推理 + 工具调用」步数达到了 `max_turns`（默认 `50`）。引擎已自动补齐未执行工具的闭合记录并安全落盘。
- **修复**：在 TUI / REPL 中直接输入「继续完成剩余步骤」启动下一轮，或在 `config.toml` 顶层调高 `max_turns`。

## 会话恢复与 `oops serve` 集成排障

### `--resume <session_id>` 报错找不到会话或 ID 非法
- **排查步骤**：
  1. `SessionId` 仅允许 ASCII 字母、数字、`-` 与 `_`。
  2. 会话按**规范化工作区路径的哈希值**分目录隔离存储（位于 `$XDG_DATA_HOME/oops/sessions/<hash>/<session_id>.jsonl` 或 `~/.local/share/oops/sessions/<hash>/`）。必须在创建该会话时的**同一工作区根目录**下执行 `--resume`。
  3. 若报 `protocol error` 提示非末尾行损坏，说明 JSONL 文件中间行被外部编辑器改坏；若只是上次崩溃导致最后一行截断，`oops` 打开时会自动修复。

### `oops serve` 客户端卡住收不到新事件或未退出
- **排查步骤**：
  1. 检查客户端是否持续消费 `stdout`：出站缓冲积压达 `512` 条时，服务端会暂停读取 `stdin` 与引擎事件施加背压。
  2. 检查是否遗漏了未答复的 `approval_required` 事件通知：在 `stdin` 仍保持打开的状态下，引擎会一直等待对应的 `approve_tool`（或 `cancel` / `steer` / `shutdown`）请求。
  3. 若通过管道单次投喂请求，写完请求后记得**关闭子进程 `stdin`**（触发自动 `drain`）或显式发送 `{"jsonrpc":"2.0","id":2,"method":"drain"}`。
