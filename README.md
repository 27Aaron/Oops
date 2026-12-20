# Oops

Single-binary terminal coding agent written in Rust, with an interactive TUI and a headless CLI.

## Quick Start

Build from source (or enter the Nix dev shell with `nix develop`):

```bash
cargo build --release
```

Add a minimal config at `~/.config/oops/config.toml` (or export `OPENAI_API_KEY`):

```toml
provider = "openai_chat"
base_url = "https://api.openai.com/v1"
model = "gpt-4o-mini"
api_key = "sk-..."
```

Run interactively, headlessly, or manage sessions:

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
- **Fixed seven-tool catalog**: `read`, `ls`, `glob`, `grep`, `write`, `edit`, and `bash`, sent in a constant order across turns to preserve prompt/KV cache reuse.
- **Workspace boundary and tiered approvals**: Workspace-bounded read-only tools (`read`, `ls`, `glob`, `grep`) run automatically; `write`, `edit`, and `bash` require approval (`Allow once`, `Allow session`, `Deny` with optional guidance) unless `--yolo` is set, failing closed on non-interactive stdin. File operations reject lexical and canonical `..` traversal, symlink escapes, special files (such as FIFOs), and `write`/`edit` mutations whose target changed during approval.
- **Context & instructions**: Loads immutable `AGENTS.md` instruction layers at session start (`$XDG_CONFIG_HOME/oops/AGENTS.md`, `<workspace>/AGENTS.md`, `<workspace>/.oops/AGENTS.md`), expands `@path` workspace file mentions within a 24 KiB per-turn byte budget, and supports manual (`/compact`) and token-threshold auto-compaction.
- **Bounded shell execution**: `bash` runs in the workspace root with closed stdin, provider API keys stripped from the subprocess environment (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OOPS_API_KEY`), full-command approval previews, live output streaming, timeouts, per-stream byte caps, and Unix process-group cleanup on timeout or cancellation.
- **Append-only JSONL sessions**: Records flush durably to `$XDG_DATA_HOME/oops/sessions/<id>.jsonl` before observable events are emitted, supporting hash-chain validation, resume, in-place provider/model hot switching, and full transcript replay.

<details>
<summary>Configuration reference and environment variables</summary>

Precedence: built-in defaults -> `$XDG_CONFIG_HOME/oops/config.toml` -> `<workspace>/.oops/config.toml` -> environment variables -> CLI `--provider` / `--model` (explicit CLI flags also beat saved session switches on resume). Unknown keys are rejected (`deny_unknown_fields`), all `[providers.<kind>]` profiles are validated eagerly, and top-level `base_url`/`model`/`api_key` apply only to each layer's effective provider. Repository-local `.oops/config.toml` is constrained to regular files inside the workspace (max 64 KiB) and rejects `base_url` and `api_key`.

Multi-provider `~/.config/oops/config.toml` example:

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

<details>
<summary>CLI flags, TUI keybindings, and slash commands</summary>

Global flags (apply to `oops` and `oops run`):

- `--workspace <PATH>`: workspace root directory (defaults to current working directory)
- `--provider <KIND>`: override provider protocol (`openai_chat`, `openai_responses`, or `anthropic`)
- `--model <MODEL>`: override model identifier
- `--session <ID>`: resume an existing session
- `-c`, `--continue`: resume the most recently updated session for the current workspace
- `--yolo`: skip interactive approval prompts for gated tools

TUI keys (bracketed paste enabled; ANSI escapes stripped from tool/model output):

| Key | Action |
| --- | --- |
| `Enter` | Send prompt (or insert selected `@path` / switch selected session when popup/modal is open) |
| `Ctrl+J` / `Shift+Enter` / `Alt+Enter` | Insert newline in composer |
| `Up` / `Down` | Move across composer lines and prompt history (or navigate open modals/popups; `j`/`k` also work in `/sessions`) |
| `Tab` / `Esc` | Complete or dismiss `@path` popup (`Esc`/`q` closes `/sessions`) |
| `Alt+Up` / `Alt+Down` / `PgUp` / `PgDn` | Scroll transcript |
| `Ctrl+T` | Expand or collapse tool, thinking, and compaction blocks |
| `a` / `s` / `d` (or `Esc`) / `r` | In approval modal: allow once, allow session, deny, or deny with reason (`Up`/`Down`/`PgUp`/`PgDn` scrolls diff/command) |
| `Ctrl+C` | Cancel active turn/compaction/modal; quit when idle |

In headless `oops run`, interactive approvals accept `a`/`y`/`once`, `s`/`session`, `d`/`n`/`deny`, or `n <reason>` / `d <reason>` (defaulting to deny on empty input or EOF).

TUI slash commands: `/help`, `/model <name>`, `/provider <kind> [model]`, `/sessions` (or `/resume`), `/compact [focus]`, `/clear`.

</details>

<details>
<summary>Architecture, release profiles, and development checks</summary>

Three-crate workspace with one-way dependencies (`oops` -> `oops-agent` -> `oops-proto`) and workspace-wide `unsafe_code = "deny"`:

| Crate | Path | Owns |
| --- | --- | --- |
| `oops-proto` | `crates/proto` | Validated IDs, `Event`/`Command` contracts, config schema, journal entries, protocol errors |
| `oops-agent` | `crates/agent` | Session actor, LLM adapters, built-in tools, workspace safety, approvals, instructions, JSONL persistence |
| `oops` | `crates/oops` | `clap` CLI (`oops run`, `oops sessions`) and `ratatui` TUI |

See [AGENTS.md](AGENTS.md), [GLOSSARY.md](GLOSSARY.md), [docs/adr/0001-architecture.md](docs/adr/0001-architecture.md), and [docs/adr/0002-v0.2-runtime-and-tool-contracts.md](docs/adr/0002-v0.2-runtime-and-tool-contracts.md) for repo rules and design records.

Size-optimized release build:

```bash
cargo build --profile release-small
```

Verification gates:

```bash
git diff --check
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --workspace
```

</details>

## License

[GNU General Public License v3.0](LICENSE) (`GPL-3.0-only`).
