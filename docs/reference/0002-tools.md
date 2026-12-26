# 内置工具参考

`oops` 默认在 `ToolRegistry` 中按固定顺序注册 **9 个内置工具**。会话生命周期内绝不动态增删、改名或重排工具定义，保证上游 Prompt / KV Cache 前缀稳定（见 [ADR 0003](../adr/0003-static-prompt-and-tool-surface.md)）。所有工具入参结构体均启用 `deny_unknown_fields` 并由 `schemars` 自动派生 JSON Schema；所有文件路径与工作目录参数均经 `WorkspaceRoot` 校验工作区边界（权限判定与安全机制见 [权限模型与安全边界](0003-security-and-permissions.md)）。

## 工具总览与调度属性

| 工具名 | 工具能力分级 | 只读批次并发 | 核心职责 |
| --- | --- | --- | --- |
| `read` | `ReadOnly` | 是 | 按 1-based 行号分段读取工作区内 UTF-8 文本文件 |
| `write` | `FileEdit` | 否 | 新建或原子覆写工作区文件（自动创建缺失父目录） |
| `edit` | `FileEdit` | 否 | 对已有 UTF-8 文本文件执行精确字符串替换并返回 Unified Diff |
| `bash` | `Restricted` | 否 | 在独立进程组中同步执行命令或启动后台常驻进程 |
| `glob` | `ReadOnly` | 是 | 按通配符检索工作区内普通文件的相对路径 |
| `grep` | `ReadOnly` | 是 | 使用正则表达式检索工作区 UTF-8 文本内容 |
| `read_background_process` | `ReadOnly` | 否（推进游标） | 列出当前会话保留的后台进程，或增量读取指定进程的未读输出 |
| `stop_background_process` | `Restricted` | 否 | 强杀指定后台进程组并读尽残留未读输出 |
| `update_todos` | `ReadOnly` | 否（变更清单） | 创建或更新当前会话的实时任务清单并广播给前端展示 |

## 逐工具参数与返回契约

### `read`

按 1-based 行号流式读取工作区内的普通 UTF-8 文本文件。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `path` | `string` | 是 | 无 | 工作区相对路径或落在工作区内的规范路径 |
| `offset` | `usize` | 否 | `1` | 起始行号（1-based，小于 `1` 时按 `1` 处理） |
| `limit` | `usize` | 否 | `2000` | 单次最大返回行数（钳制在 `1..=2000`） |

- **输出格式**：非空文件每行按 `<行号>| <内容>` 输出；空文件返回 `(empty file)`；当 `offset` 超出总行数时返回 `(offset M exceeds total lines N)`；被行数上限或字节上限截断时在末尾追加 `[truncated: showing lines A..=B of N]`。
- **硬性边界**：拒绝目录、FIFO/Socket 等非常规文件、超过 `16 MiB` 的文件，以及前 `8 KiB` 含 NUL 字节或非合法 UTF-8 的二进制文件；单次返回上限 `50 KiB`。

### `write`

在工作区内新建文件或完整覆写既有普通文件。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `path` | `string` | 是 | 无 | 目标文件相对路径（自动创建工作区内缺失的父目录） |
| `content` | `string` | 是 | 无 | 写入的完整 UTF-8 文本内容 |

- **输出格式**：成功时返回 `wrote <N> bytes to <相对路径>`。
- **审批预览与写入安全**：需审批时，若原文件与新 `content` 均 `<= 256 KiB`，在 `500ms` 预算内生成上限 `16 KiB` 的 `ApprovalPreview::Diff`；否则降级为 `1 KiB` 摘要预览（`ApprovalPreview::Generic`）。落盘使用同父目录独占临时文件、保留原权限、`sync_all` 刷盘后原子 `rename`，不穿透目标符号链接，并在创建父目录后二次校验规范路径防并发替换。

### `edit`

对工作区内已有 UTF-8 文本文件执行精确字符串匹配替换。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `path` | `string` | 是 | 无 | 待编辑文件的相对路径（文件必须已存在） |
| `old_string` | `string` | 是 | 无 | 待替换的精确原文片段（禁止为空，且必须与 `new_string` 不同） |
| `new_string` | `string` | 是 | 无 | 替换后的新文本片段 |
| `replace_all` | `bool` | 否 | `false` | 为 `true` 时替换文件中全部非重叠命中项；为 `false` 时要求唯一命中 |

- **输出格式**：落盘成功后返回上限 `32 KiB` 的 Unified Diff。
- **硬性边界**：原文件大小与替换后结果上限均为 `10 MiB`；`old_string` 未命中时返回错误并附带最近似行号与首个差异点诊断（如分歧行、CRLF/LF 换行符差异、缩进/尾随空白差异或最长前缀匹配行）；在 `replace_all: false` 下命中超过 1 处时返回错误并列出命中行号（最多 5 处）且不改动原文件。审批预览限额与 `write` 一致（`256 KiB` 文件/结果上限、`16 KiB` Diff 上限）。

### `bash`

通过 `bash -c` 在工作区内运行命令，支持同步等待或后台常驻。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `command` | `string` | 是 | 无 | 待执行的非空 Shell 命令串 |
| `workdir` | `string` | 否 | 工作区根目录 | 工作区内已存在的子目录路径 |
| `timeout_secs` | `u64` | 否 | `120` | 同步等待超时秒数（范围 `1..=600`；`background: true` 时忽略；超时时若命令仍在运行则自动转入后台托管） |
| `background` | `bool` | 否 | `false` | 为 `true` 时后台启动并立即返回 `process_id`（如 `bg-1`） |

- **输出格式**：
  - 同步执行：合并返回有界 `stdout` 与 `stderr`（总内联预算 `32 KiB`）；非零退出码或被信号终止时标记 `is_error: true` 并附带退出状态说明。若到达 `timeout_secs` 时命令仍在运行，不直接强杀，而是保留进程并自动转入后台管理器，返回 `is_error: false`、`bg-<N>` 进程 ID 与已捕获的部分输出（仅当活跃后台进程已达上限 `8` 个时回退为强杀并返回超时错误）。
  - 后台执行：立即返回进程标识（例如 `started background process bg-1 (pid 12345)`）。
- **硬性边界**：`stdin` 固定绑定 `/dev/null`，自动清洗敏感环境变量（规则见 [权限模型与安全边界](0003-security-and-permissions.md#bash-环境变量清洗与进程组回收)）。Unix 下置于独立进程组，用户取消、达到后台上限回退终止或会话退出时向整组发送 `SIGKILL` 并读尽管道。同步模式下 `stdout` 与 `stderr` 各自维护 `32 KiB` 头尾缓冲，任一单流超出 `32 KiB` 时自动触发 `.oops/outputs/` 输出落盘（单文件上限 `4 MiB`）；后台模式（含超时自动转入）最多同时运行 `8` 个活跃进程。

### `glob`

按通配符检索工作区内的文件路径。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `pattern` | `string` | 是 | 无 | 相对于搜索根目录的 Glob 模式（如 `**/*.rs`） |
| `path` | `string` | 否 | 工作区根目录 | 限定搜索范围的工作区内子目录 |

- **输出格式**：按字典序每行返回一条工作区相对路径；无匹配时返回 `(no matching files)`；超过上限时保留字典序前 `200` 条并在末尾追加 `[truncated at 200 files]`。
- **过滤边界**：遵循 `.gitignore`（非 Git 目录同样生效），包含隐藏点文件，自动跳过符号链接、`.git`、`.oops/outputs` 与非普通文件，全程响应取消信号。

### `grep`

使用正则表达式在工作区 UTF-8 文本文件中检索匹配行。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `pattern` | `string` | 是 | 无 | 非空正则表达式 |
| `path` | `string` | 否 | 工作区根目录 | 限定搜索范围的工作区内单个文件或子目录 |
| `glob` | `string` | 否 | 无 | 文件名或相对路径的 Glob 过滤条件（如 `*.rs`） |
| `case_insensitive` | `bool` | 否 | `false` | 为 `true` 时忽略大小写匹配 |

- **输出格式**：按 `<相对路径>:<行号>: <行内容>` 输出匹配行。
- **硬性边界**：目录遍历规则同 `glob`，额外跳过前 `4 KiB` 含 NUL 字节的二进制文件与 `> 2 MiB` 的大文件。内联预览上限为 `200` 条匹配行或 `32 KiB`；超出时截断内联输出并将有界完整结果（上限 `5000` 条匹配行 / `1 MiB`）落盘至 `.oops/outputs/`。

### `read_background_process`

查询由 `bash` 启动或超时转入的后台进程列表或读取增量输出。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `process_id` | `string` | 否 | 无 | 后台进程 ID（如 `bg-1`）；省略或为空白时列出全部保留进程 |

- **输出格式**：
  - 省略 `process_id`：每行输出 `<id> [<状态>] (pid <N>): <command>`（无进程时返回 `No background processes.`）。
  - 指定 `process_id`：返回当前状态（`running`、`exited (0)`、`stopped` 等）以及自上次读取以来的新增 `stdout` / `[stderr]` 内容（无新增输出时附 `(no new output)`）。
- **硬性边界**：每个后台进程的 `stdout` 与 `stderr` 各自采用 `64 KiB` UTF-8 安全环形缓冲；当前会话最多保留 `32` 条进程记录（超出时淘汰最早结束的条目并清理其进程组）。因调用会消费未读游标，`is_concurrent_safe()` 为 `false`，引擎将其按串行批次调度。

### `stop_background_process`

终止指定的后台进程组并回收残留输出。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `process_id` | `string` | 是 | 无 | 待停止的非空后台进程 ID |

- **输出格式**：返回停止后状态与管道中尚未读取的尾部 `stdout` / `[stderr]` 内容；对已退出的进程重复调用保持幂等（返回 `already finished` 状态与剩余未读缓冲，同时确保同进程组残留后台孙进程被一并清理）。

### `update_todos`

创建或更新当前会话的实时执行清单，并通过 `Event::TodosUpdated` 推送给 TUI、REPL、`oops run` 与 `oops serve` 前端。

| 参数 | 类型 | 必填 | 默认值 | 说明与约束 |
| --- | --- | --- | --- | --- |
| `merge` | `bool` | 否 | `true` | 为 `true` 时按 `id` 合并更新既有清单（翻转状态只需提供 `id` 与 `status`）；为 `false` 时全量替换清单（传空数组可清空） |
| `todos` | `array<object>` | 是 | 无 | 有序任务条目数组，每项含 `id`（1..=64 字节非空无控制符）、可选 `content`（1..=512 字节非空无控制符，新增条目或 `merge: false` 时必填）与可选 `status`（`pending` / `in_progress` / `completed` / `cancelled`，新增默认 `pending`） |

- **输出格式**：返回带状态标记（`[ ]`、`[>]`、`[x]`、`[-]`）与完成度统计的清单快照；清单为空时返回 `Todos: (empty)`。
- **硬性边界**：单次调用禁止重复 `id`，合并或替换后的清单总数上限为 `32` 条；任何校验失败均事务性拒绝且不破坏原有清单状态。归类为 `ReadOnly`（免人工审批），但因维护会话清单状态将 `is_concurrent_safe()` 设为 `false` 串行执行；执行 `/fork` 切换会话分支时自动清空旧分支清单。

## 常见多工具协作流

- **大输出分段检视**：当同步 `bash` 或 `grep` 返回 `.oops/outputs/<文件名>.log` 落盘提示时，模型可直接调用 `read`（配合 `offset` 与 `limit`）按需读取日志片段，无需重新执行原命令。
- **长时服务与测试监控**：通过 `bash` 传入 `background: true` 启动开发服务或长耗时任务获取 `bg-<N>`，在后续推理步用 `read_background_process` 增量拉取日志，验证完毕后调用 `stop_background_process` 立即释放端口与进程组（会话退出时引擎也会自动兜底回收全部后台进程组）。
