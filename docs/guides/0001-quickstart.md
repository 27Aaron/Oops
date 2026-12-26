# 快速上手

本文介绍如何从源码构建 `oops`、配置模型凭据，并验证四种前端。

## 环境准备与构建

### 使用 Nix（推荐）

仓库根目录的 [`flake.nix`](../../flake.nix) 锁定了完整开发工具链（`rustc`、`cargo`、`clippy`、`rustfmt`、`cargo-deny`、`cargo-nextest`）：

```bash
nix develop -c cargo build --release
```

编译产物位于 `target/release/oops`，可将其所在目录加入 `PATH` 或复制到 `~/.local/bin/`。

### 使用标准 Rust 工具链

需安装 Rust `1.100` 或更高版本：

```bash
cargo build --release
```

## 配置凭据与默认模型

`oops` 支持免配置文件启动，也支持通过全局 `config.toml` 管理多个 Profile。为防止密钥通过进程参数表泄露，CLI 不接受明文密钥参数，请通过环境变量或全局配置文件提供凭据。

### 方式一：仅用环境变量启动

导出对应模型协议的 API Key，并在启动时指定 `--model`（默认模型协议为 `anthropic`）：

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
oops --model claude-sonnet-4-5
```

使用 OpenAI 模型协议时显式指定 `--provider`：

```bash
export OPENAI_API_KEY="sk-..."
oops --provider openai-responses --model gpt-4.1
```

### 方式二：创建全局配置文件

创建 `~/.config/oops/config.toml`（若设置了绝对路径 `$XDG_CONFIG_HOME`，则为 `$XDG_CONFIG_HOME/oops/config.toml`）：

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
```

保存并导出 `ANTHROPIC_API_KEY` 后，在任意代码仓库目录下直接运行 `oops` 即可加载该 Profile。多 Profile 与兼容网关接入规则见 [配置与模型接入](0002-configuration.md)。

## 验证四种前端

### 1. 全屏 TUI（默认）

在项目根目录执行：

```bash
oops
```

- 输入问题后按 `Enter` 启动新回合。
- 当模型请求写入文件或执行 `bash` 命令时，界面弹出含 Unified Diff 或命令详情的审批窗口：按 `y` 单次放行，按大写 `A` 授予本会话同类文件编辑免批（会话免批），按 `n` 或 `Esc` 拒绝。
- 按 `Shift+Tab` 在 `default`、`auto-edit`、`yolo` 三种权限模式间循环切换。
- 输入 `/exit` 或在空闲态按 `Ctrl+C` 退出。

### 2. 单回合无头执行（`oops run`）

适合脚本管道、批处理或 CI 任务：

```bash
# 纯文本输出：模型正文写入 stdout，会话 ID、工具摘要与 Token 用量写入 stderr
oops run "概括当前项目的目录结构"

# NDJSON 事件流输出：全部 Event 按行写入 stdout
oops run "列出 crates 目录下的模块" --json
```

`oops run` 不读取终端输入，遇到需要人工审批的工具调用会自动拒绝并把原因返回给模型。若批处理任务需要修改工作区文件或执行命令，需显式传入 `--permission-mode auto-edit` 或 `--yolo`：

```bash
oops --permission-mode auto-edit run "为 src/lib.rs 补充缺失的单元测试"
```

### 3. 行式交互会话（`oops repl`）

适合不支持全屏 Alternate Screen 的终端环境或远程连接：

```bash
oops repl
```

提示符 `> ` 与审批提示均写入 `stderr`，模型正文流写入 `stdout`。输入 `/tree` 查看会话节点树，输入 `/exit` 或按 `Ctrl+D` 退出。

### 4. JSON-RPC 2.0 服务（`oops serve`）

通过标准输入输出按行收发 JSON-RPC 2.0 消息，可在终端用管道做最小验证：

```bash
printf '{"jsonrpc":"2.0","id":1,"method":"prompt","params":{"text":"只回复 OK"}}\n' \
  | oops --no-session serve
```

`stdout` 先输出 `{"jsonrpc":"2.0","id":1,"result":{"accepted":true}}`，随后按序输出 `turn_started`、`text_delta`、`turn_completed` 等事件通知帧，并在 `stdin` 结束后进入排空状态退出。完整传输规范见 [无头执行与 JSON-RPC 2.0 服务](../reference/0004-headless-and-rpc.md)，底层消息字段见 [消息与会话持久化契约](../reference/0005-wire-contracts.md)。
