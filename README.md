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

Run interactively or headlessly:

```bash
# Interactive single-column TUI
oops

# Single-turn headless run (session ID on stderr, streamed reply on stdout)
oops run "Summarize the workspace layout"

# Resume a previous session in either mode
oops --session <session-id>
oops --session <session-id> run "Inspect Cargo.toml"
```

## Capabilities

- **Three native model protocols**: OpenAI Chat Completions (`openai_chat`), OpenAI Responses (`openai_responses`, `store = false`), and Anthropic Messages (`anthropic`, with ephemeral prompt-cache breakpoints).
- **Fixed four-tool catalog**: `read`, `write`, `edit`, and `bash`, sent in a constant order across turns to preserve prompt/KV cache reuse.
- **Workspace boundary and tiered approvals**: `read` runs automatically inside the canonicalized workspace root; `write`, `edit`, and `bash` prompt for approval (`Allow once`, `Allow session`, `Deny`) unless `--yolo` is passed, and fail closed when stdin is non-interactive. File tools reject `..` traversal, symlink escapes, non-regular files (such as FIFOs), and stale edits whose target changed during approval.
- **Bounded shell execution**: `bash` runs in the workspace root with closed stdin, configurable timeouts, capped stdout/stderr capture with truncation notices, and Unix process-group cleanup on timeout or cancellation.
- **Append-only JSONL sessions**: Session entries flush durably to `$XDG_DATA_HOME/oops/sessions/<id>.jsonl` before observable events are emitted, and hydrate the TUI transcript on `--session` resume.

<details>
<summary>Configuration reference and environment variables</summary>

Configuration merges in order: built-in defaults -> `$XDG_CONFIG_HOME/oops/config.toml` -> `<workspace>/.oops/config.toml` -> environment variables. Unknown keys are rejected (`deny_unknown_fields`). Repository-local `.oops/config.toml` rejects `base_url` and `api_key` so untrusted repositories cannot redirect credentials.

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

Switch providers per command with `OOPS_PROVIDER=anthropic oops`. Empty or whitespace-only environment variables are ignored.

| Variable | Description |
| --- | --- |
| `OOPS_PROVIDER` | Active protocol: `openai_chat`, `openai_responses`, or `anthropic` |
| `OOPS_MODEL` / `MODEL` | Model identifier (`OOPS_MODEL` overrides `MODEL`) |
| `OPENAI_API_KEY` | API key for `openai_chat` and `openai_responses` |
| `OPENAI_BASE_URL` | Base URL for `openai_chat` and `openai_responses` |
| `ANTHROPIC_API_KEY` | API key for `anthropic` |
| `ANTHROPIC_BASE_URL` | Base URL for `anthropic` (default: `https://api.anthropic.com/v1`) |
| `OOPS_TIMEOUT_SECS` | Per-phase/per-chunk HTTP idle timeout in seconds (default: `120`) |
| `OOPS_MAX_RESPONSE_BYTES` | Maximum streamed response payload in bytes (default: `8388608`) |
| `OOPS_BASH_TIMEOUT_SECS` | Default `bash` timeout in seconds (default: `30`) |
| `OOPS_BASH_MAX_OUTPUT_BYTES` | Maximum captured bytes per `bash` stream (default: `32768`) |

</details>

<details>
<summary>TUI keybindings and CLI flags</summary>

Global flags (work for both `oops` and `oops run`):

- `--workspace <PATH>`: workspace root directory (defaults to current working directory)
- `--session <ID>`: resume an existing session
- `--yolo`: skip interactive approval prompts for gated tools

TUI keys (bracketed paste is enabled; ANSI escape sequences in tool/model output are stripped):

| Key | Action |
| --- | --- |
| `Enter` | Send prompt |
| `Ctrl+J` / `Shift+Enter` / `Alt+Enter` | Insert newline in composer |
| `Ctrl+T` | Expand or collapse tool blocks |
| `Up` / `Down` / `PgUp` / `PgDn` | Scroll transcript or approval diff |
| `a` / `s` / `d` (or `Esc`) | In approval modal: allow once, allow session, or deny |
| `Ctrl+C` | Cancel active turn/modal; quit when idle |

</details>

<details>
<summary>Architecture, release profiles, and development checks</summary>

Three-crate workspace with one-way dependencies (`oops` -> `oops-agent` -> `oops-proto`) and workspace-wide `unsafe_code = "deny"`:

| Crate | Path | Owns |
| --- | --- | --- |
| `oops-proto` | `crates/proto` | Validated IDs, `Event`/`Command` contracts, config schema, journal entries, protocol errors |
| `oops-agent` | `crates/agent` | Session actor, LLM adapters, four tools, workspace safety, approvals, JSONL persistence |
| `oops` | `crates/oops` | `clap` CLI (`oops run`) and `ratatui` TUI |

See [AGENTS.md](AGENTS.md), [GLOSSARY.md](GLOSSARY.md), and [docs/adr/0001-architecture.md](docs/adr/0001-architecture.md) for repo rules and design records.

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
