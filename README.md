# oops

Minimal terminal coding agent written in Rust (`edition = "2024"`, MSRV `1.100`). Currently under active development.

## Quick Start

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
nix develop -c cargo run -- --model claude-sonnet-4-5
```

Modes: `oops` (TUI), `oops run "<prompt>" [--json]`, `oops repl`, and `oops serve` (stdio JSON-RPC 2.0).

## Documentation

See [`docs/README.md`](docs/README.md) for configuration, interactive usage, JSON-RPC protocol, security boundaries, architecture, and troubleshooting, and [`AGENTS.md`](AGENTS.md) for engineering rules.

## License

[GPL-3.0-or-later](LICENSE)
