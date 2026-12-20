<div align="center">

<p><img src="docs/assets/oops-logo.svg" width="240" alt="Oops" /></p>

**Single-binary terminal coding agent written in Rust**

[![CI][badge-ci]][link-ci]&nbsp;
[![Platforms][badge-platforms]][link-downloads]&nbsp;
[![License][badge-license]][link-license]

[Preview](#preview) &nbsp;·&nbsp; [Quick Start](#quick-start) &nbsp;·&nbsp; [Capabilities](#capabilities) &nbsp;·&nbsp; [Controls](#controls) &nbsp;·&nbsp; [Configuration](#configuration) &nbsp;·&nbsp; [Architecture](#architecture) &nbsp;·&nbsp; [Changelog](CHANGELOG.md)

</div>

## Preview

<p align="center">
  <img src="docs/assets/oops-tui.svg" width="820" alt="Oops TUI showing live context usage and cache hit rate, collapsible thinking block, inline edit diff, and @path completion popup" />
</p>

<p align="center">
  <sub>Status bar tracks context fill and prompt-cache hit rate; read/search tools run automatically inside the workspace, edits expand inline diffs, and <code>@path</code> completes <code>.gitignore</code>-aware files.</sub>
</p>

## Quick Start

### Install

Download a prebuilt `release-small` archive (with `SHA256SUMS.txt`) from [GitHub Releases][link-release]:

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
# Interactive TUI
oops

# Single-turn headless run (session ID on stderr, streamed reply on stdout)
oops run "Summarize the workspace layout"

# Resume the latest workspace session or a specific session ID
oops -c
oops --session <session-id>
oops --session <session-id> run "Inspect Cargo.toml"

# List, inspect, or delete saved sessions (`oops sessions` defaults to `list`)
oops sessions [list [--all]]
oops sessions show <session-id>
oops sessions rm <session-id>
```

## Capabilities

- **Three native model protocols**: OpenAI Chat Completions (`openai_chat`), OpenAI Responses (`openai_responses`, `store = false`), and Anthropic Messages (`anthropic`, with ephemeral prompt-cache breakpoints), with automatic HTTP redirects disabled, pre-stream retries, and optional reasoning effort with ordered signed replay.
- **Prompt-cache stable 7-tool catalog**: Sent in a fixed deterministic order across turns, with workspace-bounded read-only tools auto-allowed and mutating/shell tools gated by runtime admission rather than dynamic tool mutation.
- **Context & instructions**: Loads immutable `AGENTS.md` layers at session start (`$XDG_CONFIG_HOME/oops/AGENTS.md`, `<workspace>/AGENTS.md`, `<workspace>/.oops/AGENTS.md`), expands `@path` workspace file mentions within a 24 KiB per-turn byte budget, and supports manual (`/compact`) and token-threshold auto-compaction.
- **Hardened workspace & shell execution**: File operations reject lexical and canonical `..` traversal, symlink escapes, special files (such as FIFOs), and `write`/`edit` mutations whose target changed during approval. `bash` runs in the workspace root with closed stdin, provider API keys stripped from the environment (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OOPS_API_KEY`), full-command approval previews, live output streaming, timeouts, per-stream byte caps, and Unix process-group cleanup.
- **Append-only JSONL sessions**: Records flush durably to `$XDG_DATA_HOME/oops/sessions/<id>.jsonl` before observable events are emitted, supporting hash-chain validation, resume, in-place provider/model hot switching, and full transcript replay.

| Order | Tool | Scope | Approval Policy |
| :---: | --- | --- | --- |
| 1 | `read` | Workspace regular UTF-8 files (offset/limit) | Auto-allowed |
| 2 | `ls` | Workspace directory listing | Auto-allowed |
| 3 | `glob` | `.gitignore`-aware file pattern matching | Auto-allowed |
| 4 | `grep` | `.gitignore`-aware regex/literal content search | Auto-allowed |
| 5 | `write` | Create/overwrite file with diff preview & stale check | Approval required |
| 6 | `edit` | Unique-match edit with diff preview & stale check | Approval required |
| 7 | `bash` | Bounded shell command with live tail & process-group cleanup | Approval required |

## Controls

### TUI Keybindings

Bracketed paste is enabled, ANSI escapes are stripped from tool/model output, and terminal mouse capture stays disabled so native drag-to-copy works unmodified.

| Key | Action |
| --- | --- |
| <kbd>Enter</kbd> | Send prompt, insert selected `@path`, or switch session in `/sessions` |
| <kbd>Ctrl</kbd>+<kbd>J</kbd> / <kbd>Shift</kbd>+<kbd>Enter</kbd> / <kbd>Alt</kbd>+<kbd>Enter</kbd> | Insert newline in composer |
| <kbd>↑</kbd> / <kbd>↓</kbd> | Move across composer lines & prompt history, or navigate open popups/modals (<kbd>j</kbd>/<kbd>k</kbd> in `/sessions`) |
| <kbd>Tab</kbd> / <kbd>Esc</kbd> | Complete or dismiss `@path` popup (<kbd>Esc</kbd>/<kbd>q</kbd> closes `/sessions`) |
| <kbd>Alt</kbd>+<kbd>↑</kbd> / <kbd>Alt</kbd>+<kbd>↓</kbd> / <kbd>PgUp</kbd> / <kbd>PgDn</kbd> | Scroll transcript |
| <kbd>Ctrl</kbd>+<kbd>T</kbd> | Expand or collapse tool, thinking, and compaction blocks |
| <kbd>a</kbd> / <kbd>s</kbd> / <kbd>d</kbd> (<kbd>Esc</kbd>) / <kbd>r</kbd> | In approval modal: allow once, allow session, deny, or deny with reason (<kbd>↑</kbd>/<kbd>↓</kbd>/<kbd>PgUp</kbd>/<kbd>PgDn</kbd> scrolls diff/command) |
| <kbd>Ctrl</kbd>+<kbd>C</kbd> | Cancel active turn, compaction, or modal; quit when idle |

### Slash Commands

| Command | Action |
| --- | --- |
| `/help` | Show slash commands and keybindings |
| `/model <name>` | Switch active model in place |
| `/provider <kind> [model]` | Switch provider (`openai_chat`, `openai_responses`, or `anthropic`) in place |
| `/sessions` (`/resume`) | Open the workspace session picker modal |
| `/compact [focus]` | Compact older turns into a summary while preserving recent turns |
| `/clear` | Start a fresh session while keeping the prior journal on disk |

> [!TIP]
> In headless `oops run`, interactive approvals accept `a`/`y`/`once`, `s`/`session`, `d`/`n`/`deny`, or `n <reason>` / `d <reason>`, and fail closed (deny) on empty input or non-interactive EOF unless `--yolo` is passed.

<details>
<summary>Global CLI flags</summary>

Apply to `oops` and `oops run` (`--workspace` also applies to `oops sessions`):

- `--workspace <PATH>`: workspace root directory (defaults to current working directory)
- `--provider <KIND>`: override provider protocol (`openai_chat`, `openai_responses`, or `anthropic`)
- `--model <MODEL>`: override model identifier
- `--session <ID>`: resume an existing session (conflicts with `-c`/`--continue`)
- `-c`, `--continue`: resume the most recently updated session for the current workspace
- `--yolo`: skip interactive approval prompts for gated tools

</details>

## Configuration

Precedence: built-in defaults → `$XDG_CONFIG_HOME/oops/config.toml` → `<workspace>/.oops/config.toml` → environment variables → CLI `--provider` / `--model` (explicit CLI flags also beat saved session switches on resume). Unknown keys are rejected (`deny_unknown_fields`), all `[providers.<kind>]` profiles are validated eagerly, and top-level `base_url`/`model`/`api_key` apply only to each layer's effective provider. Repository-local `.oops/config.toml` is constrained to regular files inside the workspace (max 64 KiB) and rejects `base_url` and `api_key`.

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

Engine-first three-crate Rust workspace with strict one-way dependencies and workspace-wide `unsafe_code = "deny"`:

```mermaid
flowchart LR
    oops["oops (CLI & TUI)"]
    agent["oops-agent (Actor · 3 Protocols · 7 Tools · JSONL)"]
    proto["oops-proto (IDs · Events · Commands · Config)"]

    oops -->|Command / Event| agent
    agent --> proto

    style oops fill:#0F172A,stroke:#22D3EE,color:#F8FAFC
    style agent fill:#0F172A,stroke:#34D399,color:#F8FAFC
    style proto fill:#0F172A,stroke:#60A5FA,color:#F8FAFC
```

| Crate | Path | Owns |
| --- | --- | --- |
| `oops-proto` | `crates/proto` | Validated IDs, `Event`/`Command` contracts, config schema, journal entries, protocol errors |
| `oops-agent` | `crates/agent` | Session actor, LLM adapters, built-in tools, workspace safety, approvals, instructions, JSONL persistence |
| `oops` | `crates/oops` | `clap` CLI (`oops run`, `oops sessions`) and `ratatui` TUI |

See [AGENTS.md](AGENTS.md), [GLOSSARY.md](GLOSSARY.md), [ADR-0001](docs/adr/0001-architecture.md), and [ADR-0002](docs/adr/0002-v0.2-runtime-and-tool-contracts.md) for engineering rules and design records.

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

[badge-ci]:        https://img.shields.io/github/actions/workflow/status/27Aaron/Oops/ci.yml?branch=main&style=for-the-badge&logo=githubactions&logoColor=fff&label=ci&labelColor=000000
[badge-platforms]: https://img.shields.io/badge/Linux%20%7C%20macOS%20%7C%20Windows-fff?style=for-the-badge&logo=gnubash&logoColor=378ADD&label=platforms&labelColor=000000&color=378ADD
[badge-license]:   https://img.shields.io/badge/GPL--3.0-fff?style=for-the-badge&logo=opensourceinitiative&logoColor=fff&label=license&labelColor=000000&color=1D9E75

[link-ci]:         https://github.com/27Aaron/Oops/actions/workflows/ci.yml
[link-release]:    https://github.com/27Aaron/Oops/releases/latest
[link-downloads]:  https://github.com/27Aaron/Oops/releases
[link-license]:    LICENSE
