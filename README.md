<div align="center">

<h3>Oops</h3>

<p><img src="https://raw.githubusercontent.com/27Aaron/27Aaron/main/assets/dividers/laser.svg" width="520" alt="" /></p>

**Single-binary terminal coding agent in Rust**

Interactive TUI · Headless CLI · OpenAI & Anthropic · Permission Gate · JSONL Sessions

<p>
  <a href="https://github.com/27Aaron/Oops/actions/workflows/ci.yml"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=8BC799&label=ci&labelColor=1B1B1D&color=F29A94" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=3D8051&label=ci&labelColor=F7F2EE&color=CE514F" /><img alt="CI" src="https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=8BC799&label=ci&labelColor=1B1B1D&color=F29A94" /></picture></a>
  <a href="https://www.rust-lang.org/"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/Rust-edition%202024-F29A94?style=for-the-badge&logo=rust&logoColor=EE9A74&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/Rust-edition%202024-CE514F?style=for-the-badge&logo=rust&logoColor=BF5E3E&labelColor=F7F2EE" /><img alt="Rust edition 2024" src="https://img.shields.io/badge/Rust-edition%202024-F29A94?style=for-the-badge&logo=rust&logoColor=EE9A74&labelColor=1B1B1D" /></picture></a>
  <a href="https://github.com/27Aaron/Oops/releases"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-F29A94?style=for-the-badge&logo=gnubash&logoColor=7FB8DF&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-CE514F?style=for-the-badge&logo=gnubash&logoColor=3D7AA3&labelColor=F7F2EE" /><img alt="Platforms" src="https://img.shields.io/badge/platforms-Linux%20%7C%20macOS%20%7C%20Windows-F29A94?style=for-the-badge&logo=gnubash&logoColor=7FB8DF&labelColor=1B1B1D" /></picture></a>
  <a href="LICENSE"><picture><source media="(prefers-color-scheme: dark)" srcset="https://img.shields.io/badge/license-GPL--3.0-F29A94?style=for-the-badge&logo=opensourceinitiative&logoColor=C2A2E8&labelColor=1B1B1D" /><source media="(prefers-color-scheme: light)" srcset="https://img.shields.io/badge/license-GPL--3.0-CE514F?style=for-the-badge&logo=opensourceinitiative&logoColor=7D5EA0&labelColor=F7F2EE" /><img alt="GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0-F29A94?style=for-the-badge&logo=opensourceinitiative&logoColor=C2A2E8&labelColor=1B1B1D" /></picture></a>
</p>

[Quick Start](#quick-start) &nbsp;·&nbsp; [Features](#features) &nbsp;·&nbsp; [Controls](#controls) &nbsp;·&nbsp; [Configuration](#configuration) &nbsp;·&nbsp; [Architecture](#architecture) &nbsp;·&nbsp; [Changelog](CHANGELOG.md)

</div>

## Quick Start

Download a prebuilt archive for Linux, macOS, or Windows (`x86_64` / `aarch64`, with `SHA256SUMS.txt`) from [GitHub Releases](https://github.com/27Aaron/Oops/releases/latest), or build from source (`nix develop` optional):

```bash
cargo build --release
```

Create `~/.config/oops/config.toml` (or export `OPENAI_API_KEY` / `ANTHROPIC_API_KEY`):

```toml
provider = "openai_chat"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key = "sk-..."
```

```bash
# Interactive TUI (with optional initial prompt)
oops
oops "Inspect Cargo.toml"

# Headless run or piped stdin (`text`, `json`, `stream-json`)
oops -p "Summarize the workspace layout"
git diff | oops -p "Review this diff" --output-format json

# Resume, fork, or manage saved sessions
oops -c
oops --resume
oops --fork <session-id>
oops sessions
```

## Features

- **Native model protocols**: OpenAI Chat Completions, OpenAI Responses (`store = false`), and Anthropic Messages (with prompt-cache breakpoints), plus retries and configurable reasoning effort.
- **Deterministic toolset & MCP**: 11 built-in tools in fixed prompt-cache order (`read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`, `todo_write`, `web_fetch`, `web_search`, `subagent`) plus session-mounted `stdio` and Streamable HTTP MCP tools.
- **Permissions, trust & sandboxing**: Four permission modes (`plan`, `default`, `accept-edits`, `bypass`) with `allow`/`ask`/`deny` rules, project trust gating (`~/.oops/trust.toml`), workspace path containment, and optional OS-level `bash` sandboxing (`bwrap` / Seatbelt).
- **Context & extensibility**: Layered and subdirectory `AGENTS.md` instructions, `@path` and image attachments, persistent `/memory`, on-demand `SKILL.md` skills, lifecycle hooks, custom slash commands, and manual/auto `/compact`.
- **Workflows & recovery**: Read-only `/plan` mode, local file checkpoints with `/rewind` (without touching Git), background `bash` tasks (`/tasks`), and isolated `subagent` delegation (with optional `git worktree`).
- **Append-only JSONL sessions**: Durable local session logs supporting integrity verification, resume, fork, transcript replay, and in-place provider/model hot switching.

<details>
<summary>Built-in tools (11)</summary>

| Order | Tool | Scope | Default Policy |
| :---: | --- | --- | --- |
| 1 | `read` | Workspace UTF-8 files (offset/limit) | Auto-allowed |
| 2 | `ls` | Workspace directory listing | Auto-allowed |
| 3 | `glob` | `.gitignore`-aware file matching | Auto-allowed |
| 4 | `grep` | `.gitignore`-aware regex/literal search | Auto-allowed |
| 5 | `write` | Create/overwrite file with diff preview | Approval required |
| 6 | `edit` | Exact text replacement with diff preview | Approval required |
| 7 | `bash` | Bounded foreground/background shell command | Approval required |
| 8 | `todo_write` | Structured session task checklist | Auto-allowed |
| 9 | `web_fetch` | SSRF-protected URL fetch as Markdown/text | Auto-allowed |
| 10 | `web_search` | Web search (Brave / Tavily / SearXNG) | Auto-allowed |
| 11 | `subagent` | Isolated `explore` or `general` child session | Auto-allowed |

</details>

## Controls

Press `?` or run `/help` in the TUI for live shortcuts and commands, or run `oops --help` for all CLI flags. Use `/copy` to copy replies via OSC 52, or hold your terminal's mouse-bypass modifier (<kbd>Shift</kbd> / <kbd>Option</kbd>) to select text natively.

<details>
<summary>TUI keybindings</summary>

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Send prompt, accept `@path` / `/cmd`, or select session |
| <kbd>Ctrl</kbd>+<kbd>J</kbd> / <kbd>Shift</kbd>+<kbd>Enter</kbd> / <kbd>Alt</kbd>+<kbd>Enter</kbd> | Insert newline in composer |
| <kbd>↑</kbd> / <kbd>↓</kbd> | Move across composer lines, prompt history, or open popups |
| <kbd>Tab</kbd> / <kbd>Esc</kbd> | Complete or dismiss popup; <kbd>Esc</kbd> pops last queued prompt on empty input |
| <kbd>Ctrl</kbd>+<kbd>S</kbd> / <kbd>Ctrl</kbd>+<kbd>G</kbd> | Stash/restore draft; open draft in `$VISUAL` / `$EDITOR` |
| `!command` | Run local shell command on empty input (<kbd>Tab</kbd> for history) |
| <kbd>Alt</kbd>+<kbd>↑</kbd> / <kbd>Alt</kbd>+<kbd>↓</kbd> / <kbd>PgUp</kbd> / <kbd>PgDn</kbd> / wheel | Scroll transcript |
| <kbd>Ctrl</kbd>+<kbd>T</kbd> | Expand or collapse tool, thinking, and compaction blocks |
| <kbd>a</kbd> / <kbd>s</kbd> / <kbd>d</kbd> (<kbd>Esc</kbd>) / <kbd>r</kbd> | Approval modal: allow once, allow session, deny, or deny with feedback |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> / <kbd>Ctrl</kbd>+<kbd>D</kbd> | Cancel active turn/modal; quit when idle |

</details>

<details>
<summary>Slash commands</summary>

| Command | Action |
| --- | --- |
| `/help` | Show slash commands and keybindings |
| `/model <name>` | Switch active model in place |
| `/provider <kind> [model]` | Switch provider (`openai_chat`, `openai_responses`, `anthropic`) |
| `/effort <off\|low\|medium\|high>` | Switch reasoning effort in place |
| `/plan [task]` | Enter read-only Plan Mode |
| `/mode [mode]` | Show or switch permission mode (`plan`, `default`, `accept-edits`, `bypass`) |
| `/permissions [rule]` | Inspect rules or add project `allow`/`ask`/`deny` rules |
| `/rewind` | Restore conversation and/or files to a prior local checkpoint |
| `/tasks [action]` | Manage session-owned background `bash` tasks |
| `/memory [action]` | Inspect, save, read, delete, or clear persistent memories |
| `/skills [name]` | List discovered `SKILL.md` skills or load one on demand |
| `/mcp [status\|reload]` | Inspect or reload connected MCP servers |
| `/sessions` (`/resume`) | Open workspace session picker |
| `/status` / `/cost` | Show active settings, token/cache usage, and cost breakdown |
| `/copy` / `/paste-image` | Copy reply/code block (OSC 52) or attach clipboard image |
| `/compact [focus]` | Summarize earlier turns while preserving recent turns |
| `/clear` / `/exit` | Start a new session or exit |

</details>

<details>
<summary>Global CLI flags</summary>

Apply to `oops` and `oops run` (`--workspace` also applies to `oops sessions`):

- `--workspace <PATH>`: workspace root (defaults to current directory)
- `--add-dir <PATH>`: allowlist an additional directory outside the workspace (repeatable)
- `--provider <KIND>`: override protocol (`openai_chat`, `openai_responses`, `anthropic`)
- `--model <MODEL>`: override model identifier
- `--effort <LEVEL>`: override reasoning effort (`off`, `low`, `medium`, `high`)
- `--max-turns <N>`: maximum model/tool steps per turn (`1..=256`)
- `--session <ID>` / `--resume [ID]` / `--fork <ID>` / `-c`, `--continue`: resume or fork a saved session
- `-p`, `--print`: run a single non-interactive turn (reads piped stdin when present)
- `--output-format <FORMAT>`: `text`, `json`, or `stream-json` (exit codes: `0` ok, `1` error, `2` max turns, `130` cancelled)
- `--permission-mode <MODE>`: `plan`, `default`, `accept-edits`, or `bypass`
- `--trust-project`: trust repository hooks/MCP declarations in `.oops/config.toml`
- `--yolo`: alias for `--permission-mode bypass`

In headless `oops run`, interactive approvals accept `a`/`y`/`once`, `s`/`session`, `d`/`n`/`deny`, or `n <reason>` / `d <reason>`, and deny on EOF unless `--yolo` is set.

</details>

## Configuration

Precedence: defaults → `$XDG_CONFIG_HOME/oops/config.toml` → `~/.oops/config.toml` → `<workspace>/.oops/config.toml` → environment variables → CLI flags. Unknown fields are rejected, and repository `.oops/config.toml` files cannot set `base_url` or `api_key`.

See [examples/config.toml](examples/config.toml) for a full annotated configuration covering providers, permissions, sandboxing, hooks, MCP servers, and web search.

<details>
<summary>Environment variables</summary>

| Variable | Description |
| --- | --- |
| `OOPS_PROVIDER` | Protocol: `openai_chat`, `openai_responses`, or `anthropic` |
| `OOPS_MODEL` / `MODEL` | Model identifier (`OOPS_MODEL` overrides `MODEL`) |
| `OPENAI_API_KEY` / `OPENAI_BASE_URL` | Credentials and endpoint for OpenAI protocols |
| `ANTHROPIC_API_KEY` / `ANTHROPIC_BASE_URL` | Credentials and endpoint for Anthropic |
| `OOPS_TIMEOUT_SECS` | HTTP idle timeout in seconds (default: `120`) |
| `OOPS_MAX_RETRIES` | Pre-stream retries on transient errors (`0` disables, default: `3`, max: `20`) |
| `OOPS_MAX_RESPONSE_BYTES` | Maximum streamed response bytes (default: `8388608`) |
| `OOPS_BASH_TIMEOUT_SECS` | Default `bash` timeout in seconds (default: `30`) |
| `OOPS_BASH_MAX_OUTPUT_BYTES` | Captured bytes cap per `bash` stream (default: `32768`) |
| `OOPS_REASONING_EFFORT` | Optional reasoning effort: `low`, `medium`, or `high` |
| `OOPS_AUTO_COMPACT_TOKENS` | Optional context token threshold for auto-compaction |

</details>

## Architecture

Three-crate Rust workspace (`oops` → `oops-agent` → `oops-proto`) with one-way dependencies and workspace-wide `unsafe_code = "deny"`:

| Crate | Path | Owns |
| --- | --- | --- |
| `oops-proto` | `crates/proto` | IDs, `Event`/`Command` contracts, config schema, journal types, errors |
| `oops-agent` | `crates/agent` | Session actor, providers, tools, workspace safety, permissions, persistence |
| `oops` | `crates/oops` | `clap` CLI (`oops run`, `oops sessions`) and `ratatui` TUI |

See [AGENTS.md](AGENTS.md) and [GLOSSARY.md](GLOSSARY.md) for engineering rules and terminology.

<details>
<summary>Release build and verification gates</summary>

```bash
# Size-optimized release binary
cargo build --profile release-small

# Verification gates
git diff --check
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --workspace
```

</details>

## License

Licensed under [GPL-3.0-only](LICENSE). See [CHANGELOG.md](CHANGELOG.md) for release history.
