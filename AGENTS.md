# AGENTS.md

Root engineering contract for `oops`, a Rust terminal coding agent (CLI / REPL / TUI / stdio JSON-RPC).

## Scope, Authority & Workflow

- Keep this file limited to stable, repeatable repository rules as a regular UTF-8 file (never a symlink).
- **Authoritative sources** (verify against these before acting; report stale rules instead of guessing):
  - `Cargo.toml`, `rustfmt.toml`, `clippy.toml` — workspace members, Rust `edition = "2024"`, resolver `3`, MSRV `1.100`, shared dependencies, formatting rules, and workspace lints (`unsafe_code = "forbid"`, production `unwrap_used`/`expect_used` denied via `-D warnings`).
  - `flake.nix` & `.github/workflows/ci.yml` — local Nix devShell toolchain (`rustc 1.100.1`) and GitHub Actions CI gates (Linux).
  - Current source and tests under `crates/`.
- **Workflow & change discipline**:
  1. Check `git status --short --branch` first and preserve dirty worktree changes.
  2. Before non-trivial edits, state the target gap and its falsifiable verification signal; inspect sibling modules before adding helpers. For non-obvious bugs, flakes, or regressions, build a fast deterministic red reproduction first and confirm the causal chain (`trigger -> violated invariant -> symptom`) before patching—never ship speculative symptom-masking fixes (arbitrary retries, sleeps, or swallowed errors).
  3. Keep the change surface equal to the review surface: work in small vertical slices, separate structural refactors from behavior changes, and fix unrelated bugs in separate commits. Keep throwaway harnesses and captured traces in `$TMPDIR` (never in the repo), tag temporary stderr debug probes with `[DEBUG-<id>]`, and grep-verify none remain before finishing.
  4. Verify touched tests while iterating, then run all local gates *after* the final edit (any edit invalidates earlier runs). Compare test fixtures against production defaults, and report changed files, exact commands run (`unrun = unverified`), and any unverified axis.

## Architecture, Seams & State Ownership

Crate dependencies must remain strictly one-way: `oops` -> `oops-agent` -> `oops-proto`. Add a new crate only for a genuinely distinct ownership, dependency, or compatibility seam (state the rationale first); never place benchmark or eval harnesses inside workspace crates.

| Layer | Crate | Owns | Must NOT Own / Depend On |
|---|---|---|---|
| **Contract** | `oops-proto` | Validated newtype IDs (`SessionId`, `EntryId`, `TurnId`, `ToolCallId`), block messages, `ToolSpec`, `Command`, `Event`, `PermissionMode`, `ApprovalPreview`, JSONL session records, `ProviderKind` / `ThinkingConfig`, `SecretString`, typed `OopsError` | Tokio runtime, HTTP/IO, provider wire structs, TOML/resolved engine config, `serde_json::Value` domain fields, or policy logic |
| **Engine** | `oops-agent` | `SessionActor` runtime (`runtime/`), `SseTransport` & private provider adapters (`llm/`), `Tool` / `ToolCapability` / `Tool::inspect` & builtin tools (`tools/`), `WorkspaceRoot`, `PermissionPolicy`, `SessionTimeline` tree JSONL (`session.rs`), `compact.rs`, layered `ResolvedProviderConfig` (`config.rs`) & `AGENTS.md` loader | CLI flags (`clap`), terminal rendering (`ratatui`/`crossterm`), JSON-RPC framing, or UI state |
| **Surfaces** | `oops` | Thin frontends: CLI bootstrap (`main.rs`), headless `run` (`run.rs`), line `repl` (`repl.rs`), event renderer (`render.rs`), shared slash commands (`interactive.rs`), `ratatui` TUI (`tui/`), and stdio JSON-RPC 2.0 (`serve.rs`) | Direct engine state (`Arc<Mutex<...>>`), provider wire types, tool execution, or duplicate permission/session/queue policy |

- **Actor isolation & single owner**: Session state (`SessionTimeline`, `PermissionPolicy`, turn queues) has one owner—the Tokio `SessionActor` task—accessed solely via bounded `Command` / `Event` `mpsc` channels. Never introduce `Arc<Mutex<SessionState>>` or module-level mutable singletons.
- **Deep modules & real-variation seams (`one adapter = hypothetical, two = real`)**: Absorb substantial capability behind small interfaces (apply the deletion test against pass-through wrappers and interacting flag bags) without merging across trust or crate divisions into god modules. Introduce a trait/port seam only where two or more real adapters exist (`Tool` across tools, `LlmProvider` / `SseFrameHandler` across external HTTP/SSE providers)—never wrap pure in-process logic or local-substitutable filesystem modules (`WorkspaceRoot`, `SessionStore`) in mock-only traits.
- **Extend through registered seams, not center-layer branches**: Generic orchestrators (`SessionActor`, `PermissionPolicy`, `SseTransport`) carry generic lifecycle and policy—never hardcode per-tool or per-provider string branches inside them. Put tool-specific schema, workspace pre-checks, approval previews, and execution behind `Tool` (`ToolCapability` + `Tool::inspect`), and keep provider wire translation behind `SseTransport` / `SseFrameHandler` in private `llm/<provider>.rs` modules.
- **Store canonical state; compute derived values**: Store each fact once on its owning struct and derive views via methods rather than synchronizing shadow fields by hand.
- **Make invalid states unrepresentable**: Use explicit enums and discriminated unions instead of overloading `Option`/`bool` with multiple meanings. Report orthogonal outcomes (e.g., timeout, signal/cancellation, exit code) independently rather than nesting one inside another.
- **Event-driven, never timing-dependent**: Drive transitions from explicit `Command` / `Event` / `CancellationToken` state machines—never poll runtime state in `sleep` loops or rely on task scheduling order for correctness.

## Runtime, Prompt, Session & Cross-Surface Contracts

- **Model-visible <=> logged**: Everything sent in a model request must be reconstructable from the fixed system prompt plus the active branch of `SessionTimeline` JSONL. Never silently inject hidden prompts, and never rely on remote provider conversation state (e.g., server-side `store` / `previous_response_id`) as session truth.
- **Tool docs live in `ToolSpec`**: Put single-tool usage, 1-based line conventions, and limits in `ToolSpec::description` / `input_schema_json`; keep the system prompt limited to cross-tool behavior and workspace `AGENTS.md`.
- **Prompt / KV cache stability**: Keep the system prompt, tool list, tool order, and tool schemas fixed throughout a session. Never dynamically add, remove, rename, rewrite, or reorder tools to reflect permission modes or UI state—enforce those in `PermissionPolicy` and runtime admission. If a change must alter the provider-visible request prefix or tool order, state why and add deterministic request/order tests.
- **Durability ordering**: Every persisted `Message` and `Compaction` entry must be written, `flush`ed, and `sync_data`ed to JSONL before emitting its completion event (`TurnCompleted`, `Compacted`).
- **Valid alternation & tool pairing**: Every turn exit path (normal completion, `Cancel`, `Steer`, error, `max_turns`, persistence failure, compaction, `/fork`) must leave both memory and disk with strict `User`/`Assistant` alternation and paired `ToolUse` <-> `ToolResult` blocks.
- **Tool scheduling**: Only multi-tool batches where every tool has `ToolCapability::ReadOnly` and is directly allowed by `PermissionPolicy` run concurrently; all other batches run sequentially with `Cancel`/`Steer` checkpoints between tools.
- **Cross-surface sync (update in the same change)**:
  - Adding or changing a `Command` or `Event` variant in `oops-proto` -> update `Command::tag` / `Command::is_known_tag`, `SessionActor` (both idle and active-turn handling), all frontends (`run.rs`, `repl.rs`, `render.rs`, `tui/`, `serve.rs`), and `oops-proto` roundtrip wire tests together.
  - Changing serialized `oops-proto` session/event/config types -> treat field renames/removals as wire-breaking; preserve `SESSION_SCHEMA_VERSION` reader safety (truncate a single crash-truncated trailing line on open, fail loud with `OopsError::Protocol` on mid-file corruption).

## Rust Engineering, Concurrency & Shutdown Quiescence

- **Lean pre-stable changes & dead-code ban**: Crate APIs (`0.1.0`) are pre-stable—update signatures and all in-workspace callers directly instead of leaving transitional wrappers or shims. Delete unused code and imports immediately. Never silence warnings with `#[allow(dead_code)]`, `#[allow(unused*)]`, or broad `#[allow(clippy::...)]`; narrow item-scoped `#[allow(...)]` is allowed only with a brief rationale for compiler-invisible constraints.
- **Cohesive file structure & `#[cfg]`**: Keep modules focused (split submodules/tests before files grow unwieldy) and isolate platform-specific code (`#[cfg(unix)]`) cleanly rather than scattering predicates.
- **Boundary translation & loud config failure**: Trust static Rust types across internal calls; validate and translate into domain types at external integration points (TOML config, CLI/env, model/tool JSON, JSONL files, JSON-RPC stdin, HTTP/SSE wire, paths, subprocesses). Keep `serde_json::Value` and wire structs out of domain models. Put `#[serde(deny_unknown_fields)]` on strict external inputs (config tables, tool argument structs). Resolve layered config (`CLI > Env > .oops/config.toml > global config via --config / OOPS_CONFIG / XDG_CONFIG_HOME / ~/.config/oops/config.toml`) explicitly into `ResolvedProviderConfig` and fail loud at load time—never silently fall back on invalid values, missing explicit config files, or missing profiles.
- **Typed errors & contract normalization**: Library crates use typed `OopsError` (`thiserror`) preserving failure categories and retryability; normalize raw provider/HTTP errors at the adapter seam so callers never guess failure origin. Never `unwrap`, `expect`, or `panic!` on external input in production paths.
- **Async discipline & shutdown quiescence**:
  - Never run blocking filesystem/CPU work or hold `std::sync` lock guards across `.await`; use `tokio::task::spawn_blocking` for bounded blocking work (file reads, unified diffs, directory walks).
  - Honor `CancellationToken` at every await point (HTTP send, retry backoff, SSE chunk read, error-body read, tool execution, compaction).
  - No fire-and-forget `tokio::spawn`: every task requires an owner, cancellation path, and awaited teardown.
  - Teardown must reach **quiescence**, not merely request it: killing `bash` awaits process-group termination and pipe drain; shutdown paths (`SessionHandle::shutdown*`, `tui/mod.rs`, `serve.rs`) concurrently drain `events`/stdout while sending `Command::Shutdown` within bounded timeouts to prevent bidirectional channel deadlocks.
- **Zero `unsafe`, language split & pruned comments**: Workspace enforces `unsafe_code = "forbid"`. Keep all production code, identifiers, error/wire strings, and CLI `--help` text (`#[arg(help = "...")]` / `#[command(about = "...")]`—never `///` on `clap` structs, which compiles into runtime help) in English; CJK literals are allowed only in `#[cfg(test)]` UTF-8 boundary fixtures. Write surviving code comments (`//`, non-CLI `///`) in concise Simplified Chinese only for non-obvious traps, invariants, ordering/ownership constraints, security rules, or public caller contracts—delete step narration, module essays (`//!`), edit history, and comments restating names or types, and flag comment-vs-code contradictions rather than hiding them. Every file must end with a single trailing newline.

## Security & Untrusted Input

- **Secret redaction & credential intake**: Wrap credentials in `SecretString` and redact them as `[REDACTED]` across `Debug`, `Serialize`, `Event`s, logs, captured traces, and bounded HTTP/stream error bodies. Never accept raw API keys on CLI `argv` (use env vars, `--api-key-env`, or global `config.toml`), never echo raw TOML text in config parse errors, and never commit credentials or `.env` files.
- **Structural closure over blocklists**: Prefer structural guarantees (`WorkspaceRoot` canonical path containment, validated ID character allowlists, `#[serde(deny_unknown_fields)]`, tracking configured `api_key_env` names) over open-ended string blocklists alone.
- **Project config isolation**: Repo-local `.oops/config.toml` must never set `base_url`, `api_key`, or `api_key_env` (`reject_sensitive_project_fields`) so untrusted repositories cannot hijack endpoints or exfiltrate host environment secrets.
- **Workspace, symlink & atomic-write safety**: Resolve all paths through `WorkspaceRoot`, rejecting `..`, symlinks, and dangling symlinks escaping the workspace—even in `yolo` mode. `write` must use exclusive (`create_new`) unpredictable temp files in the target's parent directory, preserve permissions, `sync_all`, atomic `rename`, and unlink temp files on failure without following symlinks; `edit` performs exact string matching only.
- **Subprocess isolation**: Pass explicit argument vectors (only `bash` intentionally runs `bash -c`). `bash` must scrub sensitive environment variables (`*_API_KEY`, `*SECRET*`, `*_TOKEN`, `*PASSWORD*`, plus any configured `api_key_env`), run in an isolated process group, enforce timeouts and output byte caps, and kill the entire process group on timeout or cancel. Never grant `AllowSession` to `Restricted` tools.

## Testing & Verification

- **Interface-first behavioral tests (`red before fix`, `replace, don't layer`)**: Test observable behavior through public module interfaces across normal, error, cancel, timeout, redaction, workspace-escape, backpressure, and shutdown paths—never mock internal collaborators or assert private call wiring. Lock down bug fixes and behavior changes with a failing test first (confirming it fails for the exact intended reason), prove every changed validation path rejects invalid input, and assert against independent literals/wire outputs rather than recomputing the implementation's formula. Pass new interface tests before deleting obsolete shallow wiring tests, delete tautological tests, and never fix a failing test by weakening assertions or deleting coverage.
- **Honest stand-ins & offline determinism**: `cargo test --workspace` must stay 100% offline. Test filesystem modules (`WorkspaceRoot`, `SessionStore`, `config`) against real temp directories (`TestDir`), and anchor external `LlmProvider` / loopback HTTP-SSE mocks to real provider wire shapes and constraints—exercising cancellation (`CancellationToken`), refusal/permission denial, malformed chunks, and error redaction alongside success paths (never always-succeeding stubs). Synchronize async tests with channels, events, or tokens rather than arbitrary sleeps (except explicit timeout contracts); extract repeated >15-line test setup into local helpers. For TUI layout/interaction changes, pair `TestBackend` assertions with interactive terminal checks (or state headless environment limits).
- **Verification gates** (run Cargo commands through the Nix devShell locally; mirrors `.github/workflows/ci.yml`):

```bash
git diff --check
nix develop -c cargo fmt --all --check
nix develop -c cargo deny check
nix develop -c cargo clippy --locked --workspace --all-targets -- -D warnings
nix develop -c cargo nextest run --locked --no-fail-fast --workspace
nix develop -c cargo test --locked --workspace --doc
RUSTDOCFLAGS="-D warnings" nix develop -c cargo doc --locked --no-deps --workspace
```

## Git & Change Safety

- **50/72 Conventional Commits & `0.y.z` SemVer**: Write English Conventional Commit subjects (`feat(runtime): ...`, `fix(session): ...`, `refactor(llm): ...`) in imperative mood, lowercase description, no trailing period, **<= 50 chars** (hard cap 72), choosing the type by observable effect (`feat` includes its tests/docs). Add a 72-col wrapped body only when *why* is non-obvious (never a file list). Name branches `<type>/<kebab-description>`. During `0.y.z` pre-stable development, breaking changes ship directly without legacy shims.
- **Explicit authorization & safe history**: Commit, amend, push, open/merge PRs, or delete branches **only when explicitly asked**. Never run destructive history or worktree commands (`reset --hard`, `clean -fd`, `checkout --`, `push --force`, amending published commits) without explicit user approval. Review staged diffs (`git diff --staged --check`) before committing; never commit secrets, `.env` files, build artifacts, or gitignored local files.
