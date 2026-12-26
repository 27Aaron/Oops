# oops

`oops` is a terminal coding agent written in Rust (`edition = "2024"`, MSRV `1.100`). It runs an actor-isolated agent engine over Anthropic Messages, OpenAI Responses, and OpenAI Chat Completions streaming APIs, exposing four thin frontends over the same `Command` / `Event` channel contract.

## Modes

- `oops` — full-screen `ratatui` TUI with live streaming, diff/command approval modal, and mid-turn steering (`Enter` to steer, `Alt+Enter` to queue follow-up, `Shift+Tab` to cycle permission mode).
- `oops run "<prompt>" [--json]` — single-turn headless execution (plain text on `stdout`, or `Event` NDJSON with `--json`).
- `oops repl` — line-oriented interactive session supporting `/mode`, `/compact`, `/tree`, `/fork <entry_id>`, and `/exit`.
- `oops serve` — headless `stdio` JSON-RPC 2.0 server streaming `Event` notifications for external drivers.

Common flags (`--config <path>`, `--profile`, `--provider`, `--base-url`, `--model`, `--api-key-env <var>`, `--max-tokens`, `--thinking-budget`, `--permission-mode`, `--yolo`, `--resume <session_id>`, `--no-session`) apply across all subcommands. Setting `NO_COLOR` (non-empty) disables ANSI colors in the TUI.

## Configuration

Configuration resolves in priority order:

```text
CLI flags > Environment variables > .oops/config.toml > ~/.config/oops/config.toml
```

Global profile example (`~/.config/oops/config.toml`, `$XDG_CONFIG_HOME/oops/config.toml`, or explicit `--config` / `$OOPS_CONFIG`):

```toml
default_profile = "sonnet"
max_turns = 50
max_retries = 3

[profiles.sonnet]
provider = "anthropic" # anthropic | openai-responses | openai-chat
model = "claude-sonnet-4-5"
max_tokens = 8192
context_window = 200000
api_key_env = "ANTHROPIC_API_KEY"
```

Repository-local `.oops/config.toml` may override non-sensitive defaults (`model`, `max_tokens`, `context_window`, `thinking`, `max_turns`), but rejects `base_url`, `api_key`, and `api_key_env` so untrusted repositories cannot redirect requests or read host environment variables.

## Workspace Layout

```text
crates/
  oops-proto/  # Pure wire & journal types: validated IDs, Message, Command, Event, OopsError
  oops-agent/  # Tokio SessionActor, SSE transport & provider adapters, tools, permissions, JSONL store
  oops/        # CLI bootstrap, headless run, line REPL, ratatui TUI, and stdio JSON-RPC server
```

Built-in tools (`read`, `write`, `edit`, `bash`, `glob`, `grep`) resolve all paths through `WorkspaceRoot`, blocking `..` traversal and symlink escapes across all permission modes (`default`, `auto-edit`, `yolo`). Append-only tree sessions are stored outside the repository under `$XDG_DATA_HOME/oops/sessions/` (default `~/.local/share/oops/sessions/`).

## Development & Verification

With Nix (`flake.nix` provides `rustc`, `cargo`, `clippy`, `rustfmt`, `cargo-deny`, and `cargo-nextest`):

```bash
git diff --check
nix develop -c cargo fmt --all --check
nix develop -c cargo deny check
nix develop -c cargo clippy --locked --workspace --all-targets -- -D warnings
nix develop -c cargo nextest run --locked --no-fail-fast --workspace
nix develop -c cargo test --locked --workspace --doc
RUSTDOCFLAGS="-D warnings" nix develop -c cargo doc --locked --no-deps --workspace
```

## License

[GPL-3.0-or-later](LICENSE)
