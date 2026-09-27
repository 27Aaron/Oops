# Changelog

## [Unreleased]

### ✨ Added

- Workspace search tools (`ls`, `glob`, `grep`), `todo_write`, `web_fetch`, `web_search`, background `bash` tasks (`/tasks`), and `subagent` delegation with optional `git worktree` isolation.
- Four-mode permission engine (`plan`, `default`, `accept-edits`, `bypass`) with `allow`/`ask`/`deny` rules, approval denial feedback, and `--add-dir` allowlisting.
- Project trust gate (`~/.oops/trust.toml`, `--trust-project`) and optional OS-level `bash` sandboxing (`[sandbox]`).
- Extensibility via MCP servers (`stdio` and Streamable HTTP, `/mcp`), lifecycle hooks, on-demand `SKILL.md` skills (`/skills`), and custom `.oops/commands/*.md` slash commands.
- Context and recovery workflows: layered and subdirectory `AGENTS.md` instructions, persistent `/memory`, manual and automatic `/compact`, and local file checkpoints with `/rewind`.
- Session management (`oops sessions`, `--continue`, `--resume`, `--fork`) and in-place `/model` and `/provider` switching.
- Extended thinking / reasoning effort (`--effort`, `Ctrl+T`), token/cache `/cost` tracking, multimodal image input (`/paste-image`), and cancellable HTTP retries.
- Headless execution flags (`-p`, `--output-format` for `text`/`json`/`stream-json`, and `--max-turns`).
- TUI improvements: live streaming `bash` previews, `@path` completion and pre-injection, persisted prompt history, and Markdown tables/highlighting.
- 6-target GitHub release workflow (Linux, macOS, Windows on x86_64/aarch64) and Dependabot configuration.

### 🔄 Changed

- Top-level `base_url`, `model`, and `api_key` fields apply only to each config layer's active provider profile, and all `[providers.<kind>]` profiles are validated eagerly.
- Explicit CLI `--provider` and `--model` overrides take precedence over saved session config on resume.
- `bash` approval prompts display the full multi-line command instead of a truncated preview.
- `oops sessions` and `--continue` validate journal integrity and sort by sub-second modification timestamps.

### 🐛 Fixed

- Hardened SSE stream decoding, provider error reporting, and retry/timeout handling across OpenAI and Anthropic adapters.
- Stripped incompatible thinking signatures on cross-provider switches, compaction, and session resumes.
- Hardened `write`, `edit`, and search tools against stale targets, overlapping edits, and unbounded reads.
- Improved session and TUI reliability across cancellation, compaction, switching failures, and panic recovery.

### 🛡️ Security

- Stripped provider API key environment variables from spawned `bash` subprocesses.
- Disabled automatic HTTP redirects in provider clients to prevent credential leaks across hosts or schemes.
- Redacted API keys from SSE stream errors and TOML config parse errors.
- Hardened path traversal checks, repository `.oops/config.toml` loading limits, and terminal escape sanitization in approval prompts.

## [0.1.0] - 2026-12-20

### ✨ Added

- Engine-first Rust workspace (`oops-proto`, `oops-agent`, `oops`) with `unsafe_code = "deny"`, Nix dev shell, and CI.
- Layered TOML and environment configuration with multi-provider profiles and strict schema validation.
- Streaming providers for OpenAI Chat Completions, OpenAI Responses (`store = false`), and Anthropic Messages (with prompt-cache breakpoints).
- Core built-in tools (`read`, `write`, `edit`, `bash`) with unified diff previews, workspace boundary checks, and process-group cleanup.
- Tiered runtime approval gate (`AllowOnce`, `AllowSession`, `Deny`, `--yolo`) with fail-closed non-interactive behavior.
- Append-only JSONL session journals with crash-safe durability ordering and `--session <id>` resume.
- Headless CLI (`oops run`) and interactive `ratatui` TUI (`oops`) with inline diffs, approval modal, and terminal restoration.

### 🛡️ Security

- Redacted `SecretString` credentials across debug output, logs, and HTTP error paths.
- Blocked `..` traversal, symlink escapes, non-regular files, and stale `edit` mutations.
- Disallowed `base_url` and `api_key` in repository-local `.oops/config.toml`.

[Unreleased]: https://github.com/27Aaron/Oops/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/27Aaron/Oops/releases/tag/v0.1.0
