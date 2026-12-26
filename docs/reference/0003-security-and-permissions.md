# 权限模型与安全边界

`oops` 默认以最小权限运行。工作区路径封锁、原子文件覆写、子进程组隔离、输出落盘隔离、敏感环境变量清洗与全链路密钥脱敏均在引擎层强制执行，不依赖提示词约束。9 个内置工具的逐项参数、返回格式与资源配额见 [内置工具参考](0002-tools.md)。

## 权限模式与五步决策链

每个工具通过 `Tool::capability()` 声明三级**工具能力分级**之一：`ReadOnly`（只读）、`FileEdit`（工作区文件写改）、`Restricted`（受限操作，也是自定义工具未覆盖时的默认分级）。

`PermissionPolicy` 对每次工具调用按以下顺序判定（涉及文件读取的预览构建在 `spawn_blocking` 线程池中执行）：

1. **只读直通**：`ToolCapability::ReadOnly` 直接返回 **Allow**（路径合法性在工具 `execute` 内经 `WorkspaceRoot` 强制校验）。
2. **工作区越界预检**：调用 `Tool::inspect` 解析参数并检查路径；若返回 `WorkspaceEscape`，**无条件直接 Deny**（即便处于 `yolo` 模式也硬性拦截，不弹审批窗）。
3. **`yolo` 模式**：返回 **Allow**。
4. **文件编辑免批判定**：若工具属于 `ToolCapability::FileEdit`，且当前为 `auto-edit` 模式或该工具已在本会话获得会话免批（`AllowSession`），返回 **Allow**。
5. **人工审批**：返回 **NeedApproval**，向前端发送携带结构化预览（`Diff` / `Command` / `Generic`）的 `ApprovalRequired` 事件。

### 权限模式对比矩阵

| 工具能力分级 | `default` 模式 | `auto-edit` 模式 | `yolo` 模式 | 支持会话免批（`AllowSession`） |
| --- | --- | --- | --- | --- |
| `ReadOnly`（`read` / `glob` / `grep` / `read_background_process` / `update_todos`） | 自动放行 | 自动放行 | 自动放行 | 无需审批 |
| `FileEdit`（`write` / `edit`） | 每次审批（可按 `A` 授予会话免批） | 自动放行 | 自动放行 | **是** |
| `Restricted`（`bash` / `stop_background_process` 及未知工具） | 每次审批 | 每次审批 | 自动放行 | **否**（发送 `allow_session` 也仅放行当次） |
| 逃逸工作区的路径参数 | **硬拒绝** | **硬拒绝** | **硬拒绝** | **否** |

> **降级自动撤权**：当会话权限模式向更严格档位切换（例如从 `yolo` 切回 `auto-edit`，或从任意模式切回 `default`）时，引擎自动清空已记录的会话免批工具集合。

## 工作区路径守卫与本地数据隔离

### 工作区路径守卫（`WorkspaceRoot`）

启动时 `WorkspaceRoot::new` 对工作目录执行 `canonicalize` 记录物理根路径（若工作目录经由符号链接进入，同时记录逻辑前缀用于相对路径展示）：

- **读取与搜索路径（`resolve_existing`）**：解析目标路径并 `canonicalize` 后，真实物理路径必须位于规范化工作区根目录之内；任何通过 `..` 或指向工作区外部的符号链接都会返回 `OopsError::PermissionDenied`（目标不存在时返回 `OopsError::Tool`）。
- **新建与写入路径（`resolve_for_write`）**：允许目标文件及多级新父目录尚未存在，同时逐级向上检查祖先路径：
  - 对沿途每一级路径调用 `symlink_metadata`，拦截指向工作区外的**悬空符号链接（dangling symlink）**；
  - 找到最近已存在祖先目录并 `canonicalize`，确认其严格落在工作区根内。
- **原子覆写（`atomic_write_file`）**：`write` 与 `edit` 先通过 `symlink_metadata` 拒绝目录和非常规文件（防止打开命名管道挂死），在目标文件同一父目录下以 `create_new(true)` 创建不可预测的 `.oops-tmp-<pid>-<nanos>-<seq>` 临时文件，写入并继承原文件权限、`sync_all` 刷盘后执行原子 `rename`；若目标本身是符号链接，`rename` 直接替换链接自身而不穿透改写外部宿主文件；中途出错自动清理临时文件。

### 输出落盘与本地文件权限

- **工作区内输出落盘（`.oops/outputs/`）**：当同步 `bash` 单流输出超过 `32 KiB` 或 `grep` 命中超过预览上限时，引擎在工作区内惰性创建权限为 `0700`（Unix）的 `.oops/outputs/` 目录，写入权限为 `0600` 的 UTF-8 日志文件，自动生成内容为 `*` 的 `.oops/outputs/.gitignore` 防止误提交，并自动淘汰旧文件使目录内最多保留最近 `32` 个日志文件。`glob` 与 `grep` 遍历时会自动跳过 `.oops/outputs/`。
- **工作区外会话与历史文件（`$XDG_DATA_HOME/oops/`）**：Unix 下会话存储目录设为 `0700`，`<session_id>.jsonl` 会话日志与 `tui-history.jsonl` 输入历史文件均设为 `0600`，避免同机其他用户读取对话上下文。

## 凭据保护与子进程隔离

### 凭据输入与全链路脱敏

1. **拒绝命令行明文密钥**：CLI 不提供 `--api-key` 参数，防止多用户宿主上通过 `ps` / `/proc/<pid>/cmdline` 窥探密钥。
2. **项目配置隔离**：项目级 `.oops/config.toml` 硬性拒绝 `base_url`、`api_key` 与 `api_key_env`（见 [ADR 0004](../adr/0004-untrusted-project-config-isolation.md)）。
3. **`SecretString` 统一脱敏**：内存中 API Key 封装于 `SecretString`，其 `Debug` 与 `Serialize` 实现恒输出 `"[REDACTED]"`；HTTP 非 2xx 或非 SSE 错误响应体（读取含密钥长度余量的有界字节后脱敏并截断至 `8 KiB`）与网络异常消息在转入 `OopsError` / `Event::Error` 前均会抹除密钥原文与 URL 内嵌凭据；TOML 解析失败仅报告文件路径与行列号，不回显原始配置行。

### `bash` 环境变量清洗与进程组回收

`bash` 工具启动子进程前会扫描宿主环境变量，自动剔除两类敏感变量：

1. **名称模式匹配（不区分大小写）**：
   - 精确同名：`API_KEY`、`SECRET`、`TOKEN`、`PASSWORD`、`PASSWD`
   - 后缀或包含匹配：`*_API_KEY`、`*_API_KEY_*`、`*_APIKEY`、`*SECRET*`、`*_TOKEN`、`*_TOKEN_*`、`*_PASSWORD`、`*_PASSWORD_*`、`*_PASSWD`、`*CREDENTIAL*`、`*PRIVATE_KEY*`、`*_AUTH_KEY`
2. **配置追踪匹配**：`--api-key-env` 与合并配置中所有 Profile 声明过的 `api_key_env` 变量名（即便变量名不含 `KEY` 或 `TOKEN`，也会一并从子进程环境中移除）。

当命令触发用户取消（`Esc` / `Ctrl+C`）、超时转后台受限回退、显式调用 `stop_background_process` 或会话退出时，`oops` 向独立进程组发送 `SIGKILL` 并在有界宽限期内读尽子进程标准输出/错误管道以达成关机静默，防止后台孙进程残留占用文件锁或句柄。
