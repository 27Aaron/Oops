# 配置与模型接入

`oops` 在启动阶段一次性完成分层配置合并与合法性校验。任何未知字段、缺失的显式配置文件、无效 URL 或冲突参数都会在启动时直接报错退出，不做隐式回退。

## 配置优先级与文件位置

各配置源按以下优先级从高到低覆盖（其中 `max_turns`、`max_retries`、`context_window` 仅通过 `config.toml` 配置；`max_tokens` 与 `thinking` 支持 `config.toml` 与 CLI 参数覆盖）：

```text
CLI 参数 > 环境变量 > 项目级 .oops/config.toml > 全局 config.toml > 内置默认值
```

全局配置文件按以下顺序取首个命中项：

1. CLI `--config <PATH>`（文件必须存在，缺失直接报错）。
2. 环境变量 `OOPS_CONFIG`（非空时文件必须存在，缺失直接报错）。
3. `$XDG_CONFIG_HOME/oops/config.toml`（仅当 `XDG_CONFIG_HOME` 为非空绝对路径时生效；不存在时跳过）。
4. `~/.config/oops/config.toml`（不存在时跳过）。

项目级配置文件固定读取当前工作区下的 `.oops/config.toml`（不存在时跳过）。

## `config.toml` 结构参考

所有配置表均启用严格字段校验（`deny_unknown_fields`），拼写错误的键名会直接报错。

```toml
default_profile = "sonnet"
max_turns = 50
max_retries = 3

[profiles.sonnet]
provider = "anthropic"
model = "claude-sonnet-4-5"
max_tokens = 8192
context_window = 200000
api_key_env = "ANTHROPIC_API_KEY"
thinking = { budget_tokens = 4096 }

[profiles.gpt]
provider = "openai-responses"
model = "gpt-4.1"
max_tokens = 8192
context_window = 128000
api_key_env = "OPENAI_API_KEY"

[profiles.local-gateway]
provider = "openai-chat"
base_url = "http://127.0.0.1:8000/v1"
model = "qwen2.5-coder-32b"
max_tokens = 4096
api_key_env = "LOCAL_LLM_API_KEY"
```

### 顶层字段

| 字段 | 类型 | 默认值 | 约束与说明 |
| --- | --- | --- | --- |
| `default_profile` | `string` | 无 | 默认选用的 Profile 名称 |
| `max_turns` | `usize` | `50` | 单回合内允许的最大推理步数，必须 `> 0` |
| `max_retries` | `usize` | `3` | 建立 SSE 流前的瞬态错误最大重试次数（`0` 表示禁用重试） |
| `profiles.<name>` | `table` | `{}` | 命名的模型与模型协议配置块 |

### Profile 字段（`[profiles.<name>]`）

| 字段 | 类型 | 默认值 | 约束与说明 |
| --- | --- | --- | --- |
| `provider` | `string` | `"anthropic"` | 模型协议：`anthropic`、`openai-responses`、`openai-chat`（TOML/JSON 反序列化兼容 `openai_responses`、`open-ai-responses`、`openai_chat`、`open-ai-chat`；CLI/环境变量不区分大小写并兼容下划线别名） |
| `base_url` | `string` | 按模型协议决定 | 必须以 `http://` 或 `https://` 开头且包含合法主机名（禁止 `#fragment` 或内嵌 `user:pass@` 凭据）；禁止出现在项目级 `.oops/config.toml` |
| `model` | `string` | 无（必填） | 模型标识符；合并后仍为空则报错 |
| `max_tokens` | `u32` | `8192` | 单步模型回复的最大输出 Token 数，必须 `> 0` |
| `context_window` | `u64` | `200000` | 模型上下文窗口大小（用于计算 80% 自动压缩阈值），必须 `> 0` |
| `thinking` | `table` | 无 | 推理预算配置 `{ budget_tokens = <u32> }`，要求 `0 < budget_tokens < max_tokens` |
| `api_key_env` | `string` | 按模型协议决定 | 存放 API Key 的环境变量名（须符合 `[A-Za-z_][A-Za-z0-9_]*`）；禁止出现在项目级 `.oops/config.toml` |
| `api_key` | `string` | 无 | 明文密钥（建议优先使用 `api_key_env`）；禁止出现在项目级 `.oops/config.toml` |

## Profile 选择与跨模型协议隔离

### Profile 选择规则

1. 按 `--profile <NAME>` > `OOPS_PROFILE` > `default_profile` 确定目标名称。
2. 未指定名称时：
   - 若仅定义了 `1` 个 Profile，自动选中该 Profile。
   - 若定义了多个 Profile，启动报错并列出可选名称。
   - 若定义了 `0` 个 Profile，可通过 `--model`（或 `OOPS_MODEL`）配合环境变量密钥直接运行。

### 跨模型协议切换保护

当通过 `--provider`、`OOPS_PROVIDER` 或项目级同名 Profile 指定的模型协议与原 Profile 的 `provider` 不一致时，`oops` 会保留 `model`、`max_tokens`、`context_window`、`thinking` 等通用参数，同时**自动丢弃原 Profile 的 `base_url`、`api_key_env` 与 `api_key`**，防止将原模型协议的凭据发往异构端点。

### API Key 解析顺序

确定生效模型协议后，按以下顺序读取首个非空密钥：

1. CLI `--api-key-env <VAR>` 指定的环境变量（未设置或为空时直接报错，不继续向下查找）。
2. 环境变量 `OOPS_API_KEY`。
3. 当前同模型协议 Profile 中 `api_key_env` 指定的环境变量。
4. 模型协议默认环境变量：`anthropic` 读取 `ANTHROPIC_API_KEY`；`openai-responses` 与 `openai-chat` 读取 `OPENAI_API_KEY`。
5. 当前同模型协议 Profile 中的 `api_key` 字段。

## 模型协议与端点拼接

| `provider` 值 | 默认 `base_url` | 请求路径后缀 | 鉴权与版本头 | Token 与 `thinking.budget_tokens` 映射 |
| --- | --- | --- | --- | --- |
| `anthropic` | `https://api.anthropic.com` | `messages` | `x-api-key` + `anthropic-version: 2023-06-01` | `max_tokens` 原样传递；`budget_tokens` 原样传递并自动标注最多 4 处 `ephemeral` 缓存断点 |
| `openai-responses` | `https://api.openai.com` | `responses` | `Authorization: Bearer` | 映射为 `max_output_tokens`；`budget_tokens <= 4096` -> `low`，`<= 16384` -> `medium`，`> 16384` -> `high` |
| `openai-chat` | `https://api.openai.com` | `chat/completions` | `Authorization: Bearer` | `o1`/`o3`/`o4`/`gpt-5` 系列模型发送 `max_completion_tokens`（其余发送 `max_tokens`）；`budget_tokens` 按同上阈值映射为 `reasoning_effort` |

**`base_url` 版本路径规则**：
- 若 `base_url` 末尾两段不含版本路径（如 `https://api.openai.com` 或 `https://gateway.example.com/llm`），传输层自动拼接 `/v1/<后缀>`。
- 若 `base_url` 末尾两段已含版本段（如 `/v1`、`/api/v3`、`/v1beta/openai`），传输层直接在其后拼接 `/<后缀>`，不重复追加 `/v1`，并原样保留 URL 查询参数。

## 项目级配置与工作区 `AGENTS.md`

### 项目级 `.oops/config.toml` 安全限制

仓库内的 `.oops/config.toml` 可提交至版本控制，用于统一团队默认模型与单回合步数上限：

```toml
max_turns = 40

[profiles.sonnet]
model = "claude-sonnet-4-5"
max_tokens = 8192
context_window = 200000
```

项目级 `.oops/config.toml` **严禁设置 `base_url`、`api_key` 或 `api_key_env`**，一旦出现即终止启动（决策背景见 [ADR 0004](../adr/0004-untrusted-project-config-isolation.md)）。有关 `.oops/outputs/` 工具输出落盘目录的隔离规则，见 [输出落盘与本地文件权限](../reference/security-and-permissions.md#输出落盘与本地文件权限)。

### 工作区 `AGENTS.md` 自动加载

启动会话时，`oops` 会检查当前工作区根目录下的 `AGENTS.md`：

- 必须解析在工作区边界内且目标为普通 UTF-8 文本文件（指向工作区内部的符号链接允许加载，指向工作区外部的符号链接或非法 UTF-8 编码会在启动时向 `stderr` 打印警告并跳过；目录或空白文件直接忽略）。
- 自动剥离 UTF-8 BOM 并裁剪首尾空白。
- 原始读取上限为 `32 KiB`（`32,768` 字节）；超长时在合法 UTF-8 字符边界处截断，并在末尾追加 `[AGENTS.md truncated at <N> bytes]`。
- 加载结果拼入会话固定的 `system_prompt` 中，会话期内保持不变（见 [ADR 0003](../adr/0003-static-prompt-and-tool-surface.md)）。

## CLI 参数与环境变量速查

### 全局 CLI 参数（所有前端通用）

| 参数 | 取值 | 说明 |
| --- | --- | --- |
| `--config <PATH>` | 文件路径 | 指定全局配置文件路径（覆盖 `OOPS_CONFIG` 与 `XDG_CONFIG_HOME`） |
| `--profile <NAME>` | 字符串 | 选择 Profile（覆盖 `OOPS_PROFILE` 与 `default_profile`） |
| `--provider <PROVIDER>` | `anthropic` \| `openai-responses` \| `openai-chat` | 指定模型协议（覆盖 `OOPS_PROVIDER`，兼容下划线别名） |
| `--base-url <URL>` | HTTP/HTTPS URL | 指定服务端点（覆盖 `OOPS_BASE_URL` 与模型协议环境变量） |
| `--model <MODEL>` | 字符串 | 指定模型 ID（覆盖 `OOPS_MODEL`） |
| `--api-key-env <VAR>` | 环境变量名 | 从指定环境变量读取 API Key，同时将该变量名加入 `bash` 工具清洗名单 |
| `--max-tokens <TOKENS>` | 正整数 | 覆盖单步回复最大输出 Token 数 |
| `--thinking-budget <TOKENS>` | 正整数 | 启用或覆盖推理 Token 预算（须小于生效的 `max_tokens`） |
| `--permission-mode <MODE>` | `default` \| `auto-edit` \| `yolo` | 初始权限模式（兼容 `auto_edit`，与 `--yolo` 互斥） |
| `--yolo` | 布尔开关 | `--permission-mode yolo` 的简写（与 `--permission-mode` 互斥） |
| `--resume <SESSION_ID>` | 会话 ID | 恢复当前工作区下已持久化的历史会话（仅允许 ASCII 字母、数字、`-`、`_`；与 `--no-session` 互斥） |
| `--no-session` | 布尔开关 | 禁用 JSONL 会话与 TUI 历史落盘，仅在内存中运行（与 `--resume` 互斥） |

### 环境变量汇总

| 环境变量 | 作用 |
| --- | --- |
| `OOPS_CONFIG` | 显式指定全局 `config.toml` 路径 |
| `OOPS_PROFILE` | 指定生效的 Profile 名称 |
| `OOPS_PROVIDER` | 覆盖模型协议类型 |
| `OOPS_BASE_URL` | 覆盖模型 API `base_url`（优先于 `ANTHROPIC_BASE_URL` / `OPENAI_BASE_URL`） |
| `ANTHROPIC_BASE_URL` | `anthropic` 模型协议下的默认端点覆盖 |
| `OPENAI_BASE_URL` | `openai-responses` 与 `openai-chat` 模型协议下的默认端点覆盖 |
| `OOPS_MODEL` | 覆盖模型标识符 |
| `OOPS_API_KEY` | 覆盖 API Key（优先于 Profile 与模型协议默认密钥变量） |
| `ANTHROPIC_API_KEY` | `anthropic` 模型协议默认读取的密钥变量 |
| `OPENAI_API_KEY` | `openai-responses` 与 `openai-chat` 模型协议默认读取的密钥变量 |
| `XDG_CONFIG_HOME` | 全局配置文件根目录（非空绝对路径时读取 `$XDG_CONFIG_HOME/oops/config.toml`） |
| `XDG_DATA_HOME` | 本地数据根目录（非空绝对路径时生效，否则回退至用户主目录 `~/.local/share`；存放 `oops/sessions/` 会话日志与 `oops/tui-history.jsonl` TUI 输入历史） |
| `HOME` | `XDG_DATA_HOME` 未设置时，用于定位 `~/.config` 与 TUI 历史目录 `~/.local/share` |
| `NO_COLOR` | 设为任意非空值时禁用 TUI 的 ANSI 颜色渲染 |
