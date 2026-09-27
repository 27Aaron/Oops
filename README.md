<div align="center">

<h3>Oops</h3>

<p><img src="https://raw.githubusercontent.com/27Aaron/27Aaron/main/assets/dividers/laser.svg" width="520" alt="" /></p>

**Single-binary terminal coding agent in Rust**

Interactive TUI · Headless CLI · OpenAI & Anthropic · Hardened Approvals · JSONL Sessions

<p>
  <a href="https://github.com/27Aaron/Oops/actions/workflows/ci.yml"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=8BC799&label=ci&labelColor=1B1B1D&color=F29A94" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=3D8051&label=ci&labelColor=F7F2EE&color=CE514F" /><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=8BC799&label=ci&labelColor=1B1B1D&color=F29A94" /></picture></a>
  <a href="https://www.rust-lang.org/"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/Rust-edition%202024-F29A94?style=for-the-badge&logo=rust&logoColor=EE9A74&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/Rust-edition%202024-CE514F?style=for-the-badge&logo=rust&logoColor=BF5E3E&labelColor=F7F2EE" /><img alt="Rust edition 2024" src="https://img.shields.io/badge/Rust-edition%202024-F29A94?style=for-the-badge&logo=rust&logoColor=EE9A74&labelColor=1B1B1D" /></picture></a>
  <a href="https://github.com/27Aaron/Oops/releases"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-F29A94?style=for-the-badge&logo=gnubash&logoColor=7FB8DF&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-CE514F?style=for-the-badge&logo=gnubash&logoColor=3D7AA3&labelColor=F7F2EE" /><img alt="Platforms" src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-F29A94?style=for-the-badge&logo=gnubash&logoColor=7FB8DF&labelColor=1B1B1D" /></picture></a>
  <a href="LICENSE"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/license-GPL--3.0-F29A94?style=for-the-badge&logo=opensourceinitiative&logoColor=C2A2E8&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/license-GPL--3.0-CE514F?style=for-the-badge&logo=opensourceinitiative&logoColor=7D5EA0&labelColor=F7F2EE" /><img alt="GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0-F29A94?style=for-the-badge&logo=opensourceinitiative&logoColor=C2A2E8&labelColor=1B1B1D" /></picture></a>
</p>

[Quick Start](#quick-start) &nbsp;·&nbsp; [Capabilities](#capabilities) &nbsp;·&nbsp; [Controls](#controls) &nbsp;·&nbsp; [Configuration](#configuration) &nbsp;·&nbsp; [Architecture](#architecture) &nbsp;·&nbsp; [Changelog](CHANGELOG.md)

</div>

## Quick Start

### Install

Download a prebuilt `release-small` archive (with `SHA256SUMS.txt`) from [GitHub Releases](https://github.com/27Aaron/Oops/releases/latest):

| OS | Targets | Archive |
| --- | --- | --- |
| Linux | `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` | `.tar.gz` |
| macOS | `aarch64-apple-darwin`, `x86_64-apple-darwin` | `.tar.gz` |
| Windows | `x86_64-pc-windows-msvc`, `aarch64-pc-windows-msvc` | `.zip` |

Or build from source (enter the Nix dev shell with `nix develop` if needed):

```bash
cargo build --release
```

### Configure & Run

Create `~/.config/oops/config.toml` (or export `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`):

```toml
provider = "openai_chat"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key = "sk-..."
```

```bash
# Interactive TUI (optionally with an initial prompt)
oops
oops "Inspect Cargo.toml"

# Single-turn headless run or piped stdin (session ID on stderr, reply on stdout)
oops -p "Summarize the workspace layout"
git diff | oops -p "Review this diff" --output-format json
oops run "Summarize the workspace layout" --output-format stream-json

# Resume the latest workspace session, pick interactively, resume by ID, or fork
oops -c
oops --resume
oops --resume <session-id>
oops --fork <session-id>
oops --session <session-id> run "Inspect Cargo.toml"

# List, inspect, or delete saved sessions (`oops sessions` defaults to `list`)
oops sessions [list [--all]]
oops sessions show <session-id>
oops sessions rm <session-id>
```

## Capabilities

- **Three native model protocols**: OpenAI Chat Completions (`openai_chat`), OpenAI Responses (`openai_responses`, `store = false`), and Anthropic Messages (`anthropic`, with ephemeral prompt-cache breakpoints), with automatic HTTP redirects disabled, pre-stream retries, and optional reasoning effort with ordered signed replay.
- **Prompt-cache stable 11-tool catalog + MCP**: Sent in a fixed deterministic order across turns (`read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`, `todo_write`, `web_fetch`, `web_search`, `subagent`), with workspace-bounded read-only tools auto-allowed, mutating/shell/MCP tools gated by runtime admission (`plan`, `default`, `accept-edits`, `bypass` + `allow`/`ask`/`deny` rules), and MCP tools mounted deterministically at the tail only at startup or `/mcp reload`.
- **Context, skills & persistent memory**: Loads immutable `AGENTS.md` layers at session start plus on-demand nested subdirectory `AGENTS.md`, expands `@path` mentions (including PNG/JPEG/WebP/GIF images) within a bounded per-turn budget, injects lightweight dynamic-tail indexes for `.oops/memory/` and `SKILL.md` skills (`.oops/skills/`, `.agents/skills/`, `~/.oops/skills/`, `~/.agents/skills/`), and supports manual (`/compact`) and token-threshold auto-compaction (preferring `fast_model`).
- **Workflows, isolation & extensions**: Supports read-only `/plan` approval workflow, local `/rewind` checkpoints without touching git state, background `bash` task management, concurrent isolated subagents (with optional `git worktree` isolation), project extension trust gating (`~/.oops/trust.toml` / `--trust-project`), lifecycle hooks (`PreToolUse`, `PostToolUse`, `SessionStart`, `SessionEnd`, `Stop`), `stdio` + Streamable HTTP MCP servers, and optional OS-level `bash` sandboxing (Linux `bwrap` / macOS Seatbelt).
- **Hardened workspace & shell execution**: File operations reject lexical and canonical `..` traversal, symlink escapes, special files (such as FIFOs), and `write`/`edit` mutations whose target changed during approval. `bash` runs in the workspace root with closed stdin, provider API keys stripped from the environment (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OOPS_API_KEY`), full-command approval previews, live output streaming, timeouts, per-stream byte caps, and Unix process-group cleanup.
- **Append-only JSONL sessions**: Records carry schema version metadata and flush durably to `~/.oops/sessions/<id>.jsonl` (or `$XDG_DATA_HOME/oops/sessions/<id>.jsonl`) before observable events are emitted, supporting hash-chain validation, resume, in-place provider/model hot switching, and full transcript replay.

| Order | Tool | Scope | Approval Policy |
| :---: | --- | --- | --- |
| 1 | `read` | Workspace regular UTF-8 files (offset/limit) | Auto-allowed |
| 2 | `ls` | Workspace directory listing | Auto-allowed |
| 3 | `glob` | `.gitignore`-aware file pattern matching | Auto-allowed |
| 4 | `grep` | `.gitignore`-aware regex/literal content search | Auto-allowed |
| 5 | `write` | Create/overwrite file with diff preview & stale check | Approval required |
| 6 | `edit` | Unique-match edit with diff preview & stale check | Approval required |
| 7 | `bash` | Bounded shell command (foreground/background, optional OS sandbox) | Approval required |
| 8 | `todo_write` | Structured session task checklist persisted to JSONL | Auto-allowed |
| 9 | `web_fetch` | SSRF-protected HTTP fetch cleaned to Markdown/text | Auto-allowed |
| 10 | `web_search` | Configured web search backend (Brave / Tavily / SearXNG) | Auto-allowed |
| 11 | `subagent` | Isolated `explore` / `general` child session (optional `git worktree`) | Auto-allowed |

## Controls

### TUI Keybindings

Bracketed paste and terminal mouse wheel scrolling are enabled, and ANSI escapes are stripped from tool/model output. Use `/copy` to copy replies or code blocks via OSC 52, or hold your terminal's mouse-bypass modifier (typically <kbd>Shift</kbd> or <kbd>Option</kbd>) while dragging for native text selection.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Send prompt, insert selected `@path` / `/cmd`, or switch session in `/sessions` |
| <kbd>Ctrl</kbd>+<kbd>J</kbd> / <kbd>Shift</kbd>+<kbd>Enter</kbd> / <kbd>Alt</kbd>+<kbd>Enter</kbd> | Insert newline in composer |
| <kbd>↑</kbd> / <kbd>↓</kbd> | Move across composer lines & prompt history, or navigate open popups/modals (<kbd>j</kbd>/<kbd>k</kbd> in `/sessions`) |
| <kbd>Tab</kbd> / <kbd>Esc</kbd> | Complete or dismiss popups; on empty input, <kbd>Esc</kbd> pops the last queued prompt back to edit |
| <kbd>Ctrl</kbd>+<kbd>S</kbd> / <kbd>Ctrl</kbd>+<kbd>G</kbd> | Stash or restore composer draft; open draft in external `$VISUAL` / `$EDITOR` |
| `!command` | Enter local shell mode on empty input (<kbd>Tab</kbd> for shell history) |
| <kbd>?</kbd> | Open or close the help overlay on empty input |
| <kbd>Alt</kbd>+<kbd>↑</kbd> / <kbd>Alt</kbd>+<kbd>↓</kbd> / <kbd>PgUp</kbd> / <kbd>PgDn</kbd> / mouse wheel | Scroll transcript |
| <kbd>Ctrl</kbd>+<kbd>T</kbd> | Expand or collapse tool, thinking, and compaction blocks |
| <kbd>a</kbd> / <kbd>s</kbd> / <kbd>d</kbd> (<kbd>Esc</kbd>) / <kbd>r</kbd> | In approval modal: allow once, allow session, deny, or deny with reason (<kbd>↑</kbd>/<kbd>↓</kbd>/<kbd>PgUp</kbd>/<kbd>PgDn</kbd> scrolls diff/command) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> / <kbd>Ctrl</kbd>+<kbd>D</kbd> | Cancel active turn, compaction, or modal; quit when idle |

### Slash Commands

| Command | Action |
| --- | --- |
| `/help` | Show slash commands and keybindings |
| `/model <name>` | Switch active model in place |
| `/provider <kind> [model]` | Switch provider (`openai_chat`, `openai_responses`, or `anthropic`) in place |
| `/effort <off\|low\|medium\|high>` | Switch reasoning effort in place |
| `/plan [task]` | Enter read-only Plan Mode and optionally plan a task |
| `/mode [mode]` | Show or switch permission mode (`plan`, `default`, `accept-edits`, `bypass`) |
| `/permissions [rule]` | Inspect active rules or persist `allow`/`ask`/`deny` project rules |
| `/rewind` | Rewind conversation and/or files to a prior local checkpoint |
| `/tasks [action]` | List, inspect, or kill session-owned background `bash` tasks |
| `/memory [action]` | Inspect, save, show, delete, or clear persistent memories |
| `/skills [name]` | List discovered `SKILL.md` skills or load one on demand |
| `/mcp [status\|reload]` | Inspect connected MCP servers/tools or reconnect and reload |
| `/sessions` (`/resume`) | Open the workspace session picker modal |
| `/status` / `/cost` | Show active runtime settings, token/cache usage, and per-model cost breakdown |
| `/copy` / `/paste-image` | Copy reply/code block (OSC 52) or attach a clipboard image |
| `/compact [focus]` | Compact older turns into a summary while preserving recent turns |
| `/clear` / `/exit` | Start a fresh session or exit the TUI cleanly |

> [!TIP]
> In headless `oops run`, interactive approvals accept `a`/`y`/`once`, `s`/`session`, `d`/`n`/`deny`, or `n <reason>` / `d <reason>`, and fail closed (deny) on empty input or non-interactive EOF unless `--yolo` is passed.

<details>
<summary>Global CLI flags</summary>

Apply to `oops` and `oops run` (`--workspace` also applies to `oops sessions`):

- `--workspace <PATH>`: workspace root directory (defaults to current working directory)
- `--add-dir <PATH>`: allow file/search access to an additional directory outside the workspace root (repeatable)
- `--provider <KIND>`: override provider protocol (`openai_chat`, `openai_responses`, or `anthropic`)
- `--model <MODEL>`: override model identifier
- `--effort <LEVEL>`: override reasoning/thinking effort (`off`, `low`, `medium`, or `high`)
- `--max-turns <N>`: override maximum model/tool steps per turn (1..=256)
- `--session <ID>`: resume an existing session (conflicts with `-c`/`--continue`, `--resume`, `--fork`)
- `--resume [ID]`: resume an existing session by ID, or open the interactive session picker when omitted
- `--fork <ID>`: fork an existing session into a new session ID without modifying the source journal
- `-c`, `--continue`: resume the most recently updated session for the current workspace
- `-p`, `--print`: run a single non-interactive turn and print the result (reads piped stdin when present)
- `--output-format <FORMAT>`: headless output format (`text`, `json`, or `stream-json`; exit codes: `0` success, `1` failure, `2` max turns, `130` cancelled)
- `--permission-mode <MODE>`: permission admission mode (`plan`, `default`, `accept-edits`, or `bypass`; conflicts with `--yolo`)
- `--trust-project`: explicitly trust executable project-level hooks/MCP declarations in `.oops/config.toml` (required for headless mode when untrusted)
- `--yolo`: skip interactive approval prompts for gated tools (alias for `--permission-mode bypass`)

</details>

## Configuration

Precedence: built-in defaults → `$XDG_CONFIG_HOME/oops/config.toml` → `~/.oops/config.toml` → `<workspace>/.oops/config.toml` → environment variables → CLI `--provider` / `--model` (explicit CLI flags also beat saved session switches on resume). Unknown keys are rejected (`deny_unknown_fields`), all `[providers.<kind>]` profiles are validated eagerly, and top-level `base_url`/`model`/`api_key` apply only to each layer's effective provider. Repository-local `.oops/config.toml` is constrained to regular files inside the workspace (max 64 KiB) and rejects `base_url` and `api_key`.

<details>
<summary>Multi-provider config.toml example and environment variables</summary>

```toml
provider = "openai_chat"

[providers.openai_chat]
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key = "sk-..."

[providers.openai_responses]
base_url = "https://api.openai.com/v1"
model = "gpt-4.1"
api_key = "sk-..."

[providers.anthropic]
base_url = "https://api.anthropic.com/v1"
model = "claude-sonnet-4-20250514"
api_key = "sk-ant-..."
```

Switch providers per command with `--provider anthropic` or `OOPS_PROVIDER=anthropic`. Empty or whitespace-only environment variables are ignored.

| Variable | Description |
| --- | --- |
| `OOPS_PROVIDER` | Active protocol: `openai_chat`, `openai_responses`, or `anthropic` |
| `OOPS_MODEL` / `MODEL` | Model identifier (`OOPS_MODEL` overrides `MODEL`) |
| `OPENAI_API_KEY` | API key for `openai_chat` and `openai_responses` |
| `OPENAI_BASE_URL` | Base URL for `openai_chat` and `openai_responses` |
| `ANTHROPIC_API_KEY` | API key for `anthropic` |
| `ANTHROPIC_BASE_URL` | Base URL for `anthropic` (default: `https://api.anthropic.com/v1`) |
| `OOPS_TIMEOUT_SECS` | Per-phase/per-chunk HTTP idle timeout in seconds (default: `120`) |
| `OOPS_MAX_RETRIES` | Pre-stream retry attempts on transient HTTP/network failures (`0` disables, default: `3`, max: `20`) |
| `OOPS_MAX_RESPONSE_BYTES` | Maximum streamed response payload in bytes (default: `8388608`) |
| `OOPS_BASH_TIMEOUT_SECS` | Default `bash` timeout in seconds (default: `30`) |
| `OOPS_BASH_MAX_OUTPUT_BYTES` | Maximum captured bytes per `bash` stream (default: `32768`) |
| `OOPS_REASONING_EFFORT` | Optional reasoning/thinking tier: `low`, `medium`, or `high` |
| `OOPS_AUTO_COMPACT_TOKENS` | Optional context token threshold for automatic compaction |

</details>

## Architecture

Engine-first three-crate Rust workspace (`oops` → `oops-agent` → `oops-proto`) with strict one-way dependencies and workspace-wide `unsafe_code = "deny"`:

| Crate | Path | Owns |
| --- | --- | --- |
| `oops-proto` | `crates/proto` | Validated IDs, `Event`/`Command` contracts, config schema, journal entries, protocol errors |
| `oops-agent` | `crates/agent` | Session actor, LLM adapters, built-in tools, workspace safety, approvals, instructions, JSONL persistence |
| `oops` | `crates/oops` | `clap` CLI (`oops run`, `oops sessions`) and `ratatui` TUI |

See [AGENTS.md](AGENTS.md) and [GLOSSARY.md](GLOSSARY.md) for engineering rules and terminology.

<details>
<summary>Size-optimized release build and verification gates</summary>

```bash
# Size-optimized release binary
cargo build --profile release-small

# Required verification gates
git diff --check
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --workspace
```

</details>

## License

Licensed under the [GNU General Public License v3.0](LICENSE) (`GPL-3.0-only`). See [CHANGELOG.md](CHANGELOG.md) for release history.
