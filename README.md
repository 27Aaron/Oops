# oops

Minimal terminal coding agent written in Rust (`edition = "2024"`, MSRV `1.100`). Currently under active development.

## Quick Start

```bash
export ANTHROPIC_API_KEY="sk-ant-..."
nix develop -c cargo run -- --model claude-sonnet-4-5
```

Surfaces: `oops` (TUI), `oops run "<prompt>" [--json]`, `oops repl`, and `oops serve` (stdio JSON-RPC 2.0).

## Documentation

- [`docs/README.md`](docs/README.md): user guides, configuration, JSON-RPC 2.0 & message contracts, security boundaries, architecture, ADRs, and troubleshooting.
- [`docs/glossary.md`](docs/glossary.md): canonical domain terminology.
- [`AGENTS.md`](AGENTS.md): repository engineering rules.

## License

[GPL-3.0-or-later](LICENSE)
