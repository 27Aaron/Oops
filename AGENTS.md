# AGENTS.md

Root working contract for **Oops**. Applies repository-wide.

## Scope & Authoritative Sources

- Keep this file limited to stable, repeatable repository rules (regular UTF-8 file, never a symlink). Put temporary drafts, scratch notes, and local plans in ignored directories (`docs/local/`, `.scratch/`).
- **Authoritative sources** (verify against these before acting):
  - `Cargo.toml` — workspace members, Rust edition (`2024`), resolver (`3`), shared dependencies, lints, and release profiles.
  - `GLOSSARY.md` — canonical domain vocabulary for Oops.
  - `docs/adr/` — accepted Architecture Decision Records (do not re-litigate settled decisions without writing a superseding ADR).
  - `.github/workflows/ci.yml` — required CI verification gates.
- **Workflow**: Check `git status --short --branch` first and preserve dirty changes. Inspect existing modules before adding helpers; implement minimal vertical slices; verify touched scope and full workspace gates before reporting; report changed files, verification results, and any unrun checks honestly.

## Architecture & Layer Boundaries

Oops is **engine-first** with a thin composition root so both the terminal frontend and future external frontends (such as a separate desktop ADE repository) share the same core contracts and runtime.

| Crate | Path | Owns | Must NOT Own / Depend On |
|---|---|---|---|
| **`oops-proto`** | `crates/proto` | Shared IDs, typed `Event`/`Command` contracts, configuration schema, public error categories | LLM HTTP clients, tool execution, filesystem side effects, `clap`, `ratatui`, `crossterm` |
| **`oops-agent`** | `crates/agent` | Core agent loop, LLM provider adapters, tool execution (`read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`), workspace boundary checks, permission admission, append-only JSONL session journal | `clap`, terminal UI rendering (`ratatui`, `crossterm`), or frontend-specific layout state |
| **`oops`** | `crates/oops` | Composition root: `clap` CLI (`oops run`), interactive `ratatui` TUI, configuration wiring, and future server/protocol subcommands | Second runtime state, duplicate permission/workspace policy, or raw provider wire types |

- **One-way dependency rule**: `oops` → `oops-agent` → `oops-proto`. Never introduce circular dependencies or bypass `oops-proto` contracts with raw JSON blobs.
- **Deep modules over shallow crates**: Add a new workspace crate only for a genuinely distinct ownership, dependency, or external consumer boundary (record the rationale in `docs/adr/`). Prefer cohesive internal modules inside `oops-agent` until a second real consumer or build boundary justifies extraction.
- **Additive Cargo features**: Keep optional Cargo features additive, never mutually exclusive.

## Runtime, Context & Prompt-Cache Contracts

- **Structured runtime state**: Runtime state and durable session journal entries are the source of truth—never external provider conversation state.
- **Prompt / KV cache reuse**: Any change to model-visible request composition (system prompt, message ordering, tool names/descriptions/input schemas/order) must preserve prefix cache stability:
  - Keep the request prefix and tool definitions/order deterministic throughout a session; place dynamic state after stable instructions and tool definitions.
  - **Never** dynamically add, remove, rename, rewrite, or reorder tools to represent permission, phase, or UI state—enforce those in runtime admission and validation.
  - If a cache-breaking change is genuinely required, document why and add deterministic request/schema/order tests.
- **Provider boundary**: `oops-agent` owns normalized provider traits and request/response types; wire structs stay private to each protocol adapter (`openai_chat`, `openai_responses`, `anthropic`). For the OpenAI Responses protocol, default `store = false` and never rely on `previous_response_id` as local session state.
- **Static built-in tool surface**: Keep the built-in toolset focused and deterministically ordered (`read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`), auto-allowing workspace-bounded read-only tools and returning structured diff previews for file mutations.
- **Durability ordering**: Append and flush durable session journal records (`JSONL`) **before** emitting observable `Event` items that claim a turn, tool result, or state transition occurred.

## Rust Engineering & Concurrency Guardrails

- **Dead code & lint hygiene**: Dead code is forbidden—delete unused code, imports, and obsolete helpers immediately. Never silence warnings with `#[allow(dead_code)]`, `#[allow(unused*)]`, or broad `#[allow(clippy::...)]`. Narrow item-scoped `#[allow(...)]` is permitted only with a brief comment explaining a compiler-invisible constraint (`#[cfg]`, feature gate, or reviewed FFI).
- **Types & boundaries**: Normalize external JSON, provider wire payloads, and config inputs at their boundary—never let `serde_json::Value`, `HashMap<String, Value>`, or `Box<dyn Any>` become core domain state. Use validated newtypes for IDs (`SessionId`, `TurnId`, `ToolCallId`, etc.). Keep visibility minimal (`pub(crate)` by default, exposing intentional public seams).
- **Errors**: Library crates (`oops-proto`, `oops-agent`) use typed `thiserror` errors preserving `#[source]` and clear failure categories (`anyhow` is allowed in the `oops` binary and tests). Never use `unwrap`, `expect`, or panics to hide missing validation on external input in library production paths.
- **Actor-owned state & Tokio concurrency**:
  - Isolate mutable state per domain (session, workspace, TUI) and communicate over bounded `tokio::sync::mpsc` channels instead of sharing a single global mutex.
  - No fire-and-forget `tokio::spawn`—every spawned task must have an owner, retained handle, cancellation path, and result inspection.
  - Never perform blocking IO or hold `std::sync` lock guards across `.await`. Use `tokio::task::spawn_blocking` only for bounded work. Add cancellation checks in long-running loops and keep shutdown idempotent.
- **Unsafe & file size**:
  - Workspace enforces `unsafe_code = "deny"`. Any future `unsafe` requires strong justification, strict isolation, a `SAFETY:` comment, a safe wrapper, and boundary tests.
  - Keep Rust source files under **1,000 lines**.
  - Add concise Rustdoc comments on public items and non-obvious invariants.

## Security & External Input

- Never expose secrets, API keys, tokens, credentials, or local machine paths in logs, error strings, tests, fixtures, configs, or commits.
- Never bypass workspace boundary checks, TLS, validation, or permission admission for convenience.
- Enforce workspace path boundary validation on all file operations (canonicalize and prevent `..` traversal or symlink escapes outside the workspace root).
- Enforce explicit timeouts, response/output byte limits, and cancellation across all network, filesystem, and subprocess operations, with both positive and negative tests.

## Testing & Verification

- **High-signal tests at public seams**: Every test must protect an observable behavior, invariant, boundary, or regression. Never write tautological tests (testing derived traits, trivial getters, or re-computing production formulas).
- **Deterministic async testing**: Cover normal, error, denial, cancellation, and timeout paths. Synchronize async tests via channels, futures, cancellation tokens, or paused Tokio time—never arbitrary sleeps (except explicit timeout contracts). Isolate provider tests behind deterministic mocks/fixtures.
- **No test weakening**: Never fix a failing test by deleting coverage, weakening assertions, or expanding lint suppressions.
- **Interactive UX verification**: Unit tests alone are insufficient for TUI changes—build and run `oops` in a real terminal to verify rendering, input, scrolling, and approval flows.
- **Verification commands** (run inside `nix develop` or an environment with the Rust toolchain):

```bash
git diff --check
cargo fmt --all --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --workspace
```

## Git & Change Safety

- Branch naming: `<type>/<short-description>` (e.g., `feat/openai-stream`, `fix/path-escape`). One logical change per branch; avoid committing unfinished work directly to `main`.
- Use Conventional Commits in `<type>(<scope>): <description>` form (scopes like `proto`, `agent`, `llm`, `tools`, `config`, `cli`, `tui`, `ci`, `deps`; omit scope only for repo-wide changes): keep the whole subject ≤ 50 characters when possible (never over 72), imperative, lowercase, with no trailing period; add a 72-char wrapped body only when *why* needs explanation.
- Prefer fast-forward integration (`git merge --ff-only`). Never run destructive git commands (`reset --hard`, `clean -fd`, force-push) without explicit approval.
- Review staged diffs before committing; never commit secrets, `.scratch/`, or `docs/local/`.
