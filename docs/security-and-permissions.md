# 工具能力、权限与安全边界

`oops` 默认以最小权限运行。工作区路径封锁、原子文件写入、子进程组隔离、敏感环境变量清洗与全链路密钥脱敏均在引擎层强制执行，不依赖提示词约束。

## 内置工具规格与资源限额

8 个内置工具按固定顺序注册在 `ToolRegistry` 中（运行期绝不动态增删或重排，确保 Prompt Cache 前缀稳定），全部参数结构体均启用 `deny_unknown_fields` 并由 `schemars` 自动派生 JSON Schema：

| 工具名 | 能力分级 | 必填 / 可选参数 | 硬性安全与资源边界 |
| --- | --- | --- | --- |
| `read` | `ReadOnly` | `path`；可选 `offset`（1-based，默认 `1`）、`limit`（默认/上限 `2000`） | 仅允许工作区内普通 UTF-8 文件；拒绝目录、FIFO/Socket、二进制文件与 `> 16 MiB` 文件；单次返回上限 `50 KiB` |
| `write` | `FileEdit` | `path`、`content` | 自动创建工作区内父目录；通过同父目录独占临时文件 + 保留原权限 + `sync_all` + 原子 `rename` 落盘，绝不跟随目标符号链接；文件 `<= 256 KiB` 时生成上限 `16 KiB` 的审批 Diff |
| `edit` | `FileEdit` | `path`、`old_string`、`new_string`；可选 `replace_all`（默认 `false`） | 精确字符串替换（原文件与替换结果上限均为 `10 MiB`）；`old_string` 为空、与 `new_string` 相同、未命中或命中多处（且未设 `replace_all: true`）均直接报错；成功后返回上限 `32 KiB` 的 Unified Diff |
| `bash` | `Restricted` | `command`；可选 `workdir`、`timeout_secs`（`1..=600`，默认 `120`）、`background`（默认 `false`） | `stdin` 绑定 `/dev/null`；Unix 下置于独立进程组，超时、取消或会话退出时强杀整棵子进程树；同步模式 `stdout`/`stderr` 采用 `32 KiB` 头尾有界缓冲并在超限时惰性落盘 UTF-8 日志至 `.oops/outputs/`（自动生成 `.gitignore`、单文件上限 `4 MiB`、最多保留最近 `32` 个日志文件）；后台模式最多同时运行 `8` 个进程；自动清洗敏感环境变量 |
| `glob` | `ReadOnly` | `pattern`；可选 `path` | 遵循 `.gitignore`，跳过符号链接、`.oops/outputs` 与非普通文件，按字典序返回最多 `200` 条相对路径 |
| `grep` | `ReadOnly` | `pattern`（正则）；可选 `path`、`glob`、`case_insensitive` | 遵循 `.gitignore`，跳过符号链接、`.oops/outputs`、二进制文件与 `> 2 MiB` 文件；预览上限 `200` 处命中或 `32 KiB` 输出，超限时将完整结果（上限 `5000` 条 / `1 MiB`）落盘至 `.oops/outputs/` |
| `read_background_process` | `ReadOnly` | 可选 `process_id` | 省略 `process_id` 时列出当前会话全部后台进程；指定 `process_id` 时返回状态与增量未读输出（单流环形缓冲上限 `64 KiB`） |
| `stop_background_process` | `Restricted` | `process_id` | 强杀指定后台进程组并等待管道排空，返回残留未读输出；对已结束进程重复调用幂等 |

## 权限模式与五步决策链

每个工具通过 `Tool::capability()` 声明三级能力之一：`ReadOnly`（只读）、`FileEdit`（工作区文件写改）、`Restricted`（受限操作，也是自定义工具未显式覆盖时的默认级别）。

`PermissionPolicy` 对每次工具调用严格按以下顺序判定（涉及文件读取的预览构建在 `spawn_blocking` 线程池中执行）：

1. **只读直通**：`ToolCapability::ReadOnly` 直接返回 **Allow**（路径合法性在工具 `execute` 内经 `WorkspaceRoot` 强制校验）。
2. **工作区越界预检**：调用工具自身的 `Tool::inspect` 解析参数并检查路径；若返回 `WorkspaceEscape`，**无条件直接 Deny**（即便处于 `yolo` 模式也硬性拦截，不弹窗）。
3. **`yolo` 模式**：返回 **Allow**。
4. **文件编辑免批判定**：若工具属于 `ToolCapability::FileEdit`，且当前为 `auto-edit` 模式或该工具已在本会话通过 `AllowSession` 授权，返回 **Allow**。
5. **人工审批**：返回 **NeedApproval**，向前端发送携带结构化预览（`Diff` / `Command` / `Generic`）的 `ApprovalRequired` 事件。

### 权限模式对比矩阵

| 工具级别 | `default` 模式 | `auto-edit` 模式 | `yolo` 模式 | 支持 `AllowSession` 会话级免批 |
| --- | --- | --- | --- | --- |
| `ReadOnly`（`read` / `glob` / `grep` / `read_background_process`） | 自动放行 | 自动放行 | 自动放行 | 无需审批 |
| `FileEdit`（`write` / `edit`） | 每次弹窗（可按 `A` 升为本会话免批） | 自动放行 | 自动放行 | **是** |
| `Restricted`（`bash` / `stop_background_process` 及未知工具） | 每次弹窗审批 | 每次弹窗审批 | 自动放行 | **否**（即便发送 `allow_session` 也只放行当次） |
| 逃逸工作区的路径参数 | **硬拒绝** | **硬拒绝** | **硬拒绝** | **否** |

> **降级自动撤权**：当会话权限模式向更严格方向切换（例如从 `yolo` 切回 `auto-edit`，或从任意模式切回 `default`）时，引擎自动清空已记录的 `session_allowed` 集合。

## 工作区路径守卫（`WorkspaceRoot`）

启动时 `WorkspaceRoot::new` 对工作目录执行 `canonicalize` 记录真实物理根路径（若工作目录本身经由符号链接进入，同时记录逻辑前缀用于相对路径展示）：

- **读取与搜索路径（`resolve_existing`）**：解析目标路径并 `canonicalize` 后，真实路径必须位于规范化工作区根目录之内；任何通过 `..` 或指向外部目录/文件的符号链接都会返回 `OopsError::PermissionDenied`。
- **新建与写入路径（`resolve_for_write`）**：允许目标文件及若干级新父目录尚未存在，但会逐级向上回溯：
  - 对沿途每一级已存在路径使用 `symlink_metadata` 检查，拦截指向工作区外的**悬空符号链接（dangling symlink）**；
  - 找到最近已存在祖先目录并 `canonicalize`，确认其严格落在工作区根内。
- **原子覆写（`atomic_write_file`）**：`write` 与 `edit` 先用 `symlink_metadata` 拒绝目录和非常规文件（防止打开命名管道挂死），在目标文件同一父目录下以 `create_new(true)` 创建不可预测的 `.oops-tmp-<pid>-<nanos>-<seq>` 临时文件，写入并继承原文件权限、`sync_all` 刷盘后执行原子 `rename`；若目标本身是符号链接，`rename` 会直接替换链接自身而不会穿透改写外部宿主文件；中途出错自动清理临时文件。

## 凭据保护与子进程隔离

### 凭据输入与全链路脱敏

1. **拒绝命令行明文密钥**：CLI 不提供 `--api-key` 参数，防止多用户宿主上通过 `ps` / `/proc/<pid>/cmdline` 窥探密钥。
2. **项目配置防投毒**：项目级 `.oops/config.toml` 硬性拒绝 `base_url`、`api_key` 与 `api_key_env`，阻断恶意仓库将请求重定向至攻击者服务器或诱导读取宿主特定环境变量。
3. **`SecretString` 统一脱敏**：内存中 API Key 封装于 `SecretString`，其 `Debug` 与 `Serialize` 实现恒输出 `"[REDACTED]"`；HTTP 非 2xx 错误响应体（有界读取上限 `8 KiB`）与网络异常消息在转入 `OopsError` / `Event::Error` 前均会替换掉密钥原文；TOML 解析失败仅报告文件路径与行列号，绝不回显原始配置行。

### `bash` 环境变量清洗与进程组回收

`bash` 工具启动子进程前会扫描宿主环境变量，自动剔除两类敏感变量，防止模型或脚本通过 `env` / `printenv` 将密钥带入会话日志或上传网络：

1. **名称模式匹配（不区分大小写）**：
   - 精确同名：`API_KEY`、`SECRET`、`TOKEN`、`PASSWORD`、`PASSWD`
   - 后缀/包含匹配：`*_API_KEY`、`*_API_KEY_*`、`*_APIKEY`、`*SECRET*`、`*_TOKEN`、`*_TOKEN_*`、`*_PASSWORD`、`*_PASSWORD_*`、`*_PASSWD`、`*CREDENTIAL*`、`*PRIVATE_KEY*`、`*_AUTH_KEY`
2. **配置追踪匹配**：`--api-key-env` 与合并配置中所有 Profile 声明过的 `api_key_env` 变量名（即便其命名不含 `KEY` 或 `TOKEN`，也会一并从 `bash` 子进程环境中移除）。

当命令触发超时或用户按下取消（`Esc` / `Ctrl+C`）时，`oops` 会向整个独立进程组发送终止信号并等待管道排空至静默态，确保后台派生的孙进程不会残留占用文件锁或标准流句柄。
