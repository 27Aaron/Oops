# ADR-0001: Oops Core Architecture and v0.1 Scope

- **Status**: Accepted
- **Date**: 2026-12-20

## Context

Oops is a low-memory, fast-startup, high-performance coding agent starting as a terminal CLI and interactive TUI, with a planned standalone desktop ADE repository that will later consume the same core contracts and engine.

To keep memory usage minimal, startup near-instant, and future cross-repository integration clean without over-fragmenting the codebase at day one, we need clear decisions on language, workspace crate boundaries, provider protocols, tool surface, persistence, permissions, and configuration.

## Decisions

### 1. Rust 3-Crate Workspace (`oops-proto`, `oops-agent`, `oops`)

- **`crates/proto` (`oops-proto`)**: Pure, lightweight contracts—validated IDs, `Event` / `Command` types, configuration schema, and shared error categories. Zero UI or network dependencies.
- **`crates/agent` (`oops-agent`)**: Deep core engine containing internal modules for LLM providers, tools, workspace boundary enforcement, permission admission, session persistence, and the agent loop. Exposes a small, high-leverage public seam.
- **`crates/oops` (`oops`)**: Thin composition root producing the `oops` binary, containing the `clap` CLI (`oops run`) and `ratatui` interactive TUI (`mod tui`).

**Rationale**: Keeps initial complexity low (deep modules instead of dozens of shallow crates) while establishing the exact seam required for a separate desktop ADE repository to either embed `oops-agent` + `oops-proto` in-process or connect via a future server/ACP subcommand without rewriting engine logic.

### 2. Embedded-First Runtime with Event/Command Seam

- Phase 1 runs `oops-agent` in-process behind an explicit `Event` / `Command` channel protocol defined in `oops-proto`.
- Mutable state is actor-owned per domain (session, workspace, TUI) rather than held behind a shared global lock.
- A future `oops serve` / ACP subcommand can wrap the same seam without changing engine internals.

### 3. v0.1 Provider Protocols & Prompt-Cache Stability

- Support three widely used protocols behind a normalized internal `Provider` trait:
  1. OpenAI Chat Completions (covering OpenAI-compatible providers and local gateways)
  2. OpenAI Responses API (`store = false` by default; local runtime remains source of truth)
  3. Anthropic Messages API
- Keep system prompt prefix and tool list/ordering stable throughout a session to maximize prompt/KV cache reuse.

### 4. Minimal v0.1 Tool Surface (`read`, `write`, `edit`, `bash`)

- Restrict v0.1 built-in tools to `read`, `write`, `edit`, and `bash`.
- Defer higher-level workflows (task plans, structured artifacts, turn rewind/checkpoints, MCP client, subagents) to v0.2+ once the core loop is rock-solid.
- Centralize file path checks and mutations in the workspace domain so per-turn checkpoints and rewind fit cleanly later.

### 5. Tiered Permission Model & Safety Boundaries

- `read` is auto-allowed within the workspace boundary.
- `write`, `edit`, and `bash` require interactive approval by default, supporting one-time approval, session-scoped approval, denial, and an explicit `--yolo` bypass flag.
- Enforce workspace path canonicalization (blocking traversal and symlink escapes), command timeouts, and output size caps from v0.1. Defer OS-level process sandboxing to v0.2.

### 6. Append-Only JSONL Session Journal

- Persist each session as an append-only JSONL file with `id` and `parent_id` links, writing durably before emitting observable events.
- Avoids native C/database dependencies, keeps sessions inspectable and debuggable, and naturally supports future session branching and external desktop viewers.

### 7. Configuration & Data Layout

- Follow XDG conventions: `~/.config/oops/config.toml` for user config and `~/.local/share/oops/sessions/` for session journals.
- Support repository-local `.oops/config.toml` overrides and standard environment variables (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `OOPS_*`).

## Consequences

- **Positive**: Fast compile times, minimal runtime memory footprint, single native binary distribution, clean upgrade path for a standalone desktop ADE repository, and zero premature crate sprawl.
- **Trade-offs**: Higher initial Rust implementation discipline (`unsafe_code = "deny"`, strict error typing, explicit async task ownership), and TUI stays inside `crates/oops` unless a second TUI consumer emerges later.
