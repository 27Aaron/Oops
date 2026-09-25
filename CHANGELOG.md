# Changelog

## [Unreleased]

### Added

- Project extension trust gate (`~/.oops/trust.toml` + `--trust-project`) fingerprinting `.oops/config.toml` hooks/MCP declarations with fail-closed stripping in untrusted headless runs.
- On-demand `SKILL.md` discovery across `.oops/skills/`, `.agents/skills/`, `~/.oops/skills/`, and `~/.agents/skills/` with deterministic `<skills_index>` dynamic-tail injection and `/skills` TUI support.
- Lifecycle hooks (`PreToolUse`, `PostToolUse`, `SessionStart`, `SessionEnd`, `Stop`) with glob/alternation matchers, JSON stdin/stdout + exit-code 0/2 protocol, and bounded timeouts with process-tree cleanup.
- MCP client (`stdio` and Streamable HTTP with SSE + `Mcp-Session-Id`) exposing `mcp__<server>__<tool>` deterministically at the tool-list tail behind unified permission rules and `/mcp [status|reload]`.
- Optional OS-level `bash` sandboxing (`[sandbox]`: Linux `bwrap` and macOS Seatbelt `sandbox-exec`) with workspace/`--add-dir` write isolation, `--unshare-net` / `(deny network*)`, missing-binary fail-closed/fallback control, and explicit-approval `unsandboxed` escape hatch.
- High-level workflows: read-only `/plan` approval modal, local file checkpoints & `/rewind` without touching git, `todo_write` checklist + TUI panel, background `bash` task manager (`/tasks`), multimodal image reading & provider encoding (`/paste-image`), SSRF-protected `web_fetch` and `web_search`, concurrent isolated `subagent` delegation with optional `git worktree` isolation, persistent `.oops/memory/` + `/memory`, and custom `.oops/commands/*.md` slash commands.
- Four-mode permission rule engine (`plan`, `default`, `accept-edits`, `bypass` + `allow`/`ask`/`deny`), `--add-dir`, `--max-turns`, `--effort` with 400 fallback, `-p`/`--output-format` (`text`, `json`, `stream-json`), `--resume` picker & `--fork`, `fast_model` compaction preference, nested subdirectory `AGENTS.md` discovery, model profiles & `/cost` breakdown, TUI tables/highlighting/mouse scroll, persisted prompt history, and M1 slash commands (`/mode`, `/permissions`, `/exit`).
- Layered `AGENTS.md` instruction discovery at session startup (`$XDG_CONFIG_HOME/oops/AGENTS.md`, `<workspace>/AGENTS.md`, and `<workspace>/.oops/AGENTS.md`, capped at 32 KiB per file) composed into an immutable session system prompt prefix.
- Auto-allowed read-only workspace tools (`ls`, `glob`, `grep`) respecting `.gitignore` and skipping binary/oversized files, expanding the deterministic static catalog to seven tools (`read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`) with a shared `.gitignore`-aware workspace file index.
- Cancellable pre-stream HTTP retry with jittered exponential backoff and `Retry-After` handling for transient errors (`408`, `429`, `500`, `502`, `503`, `504`, `529`, and connection resets), configurable via `max_retries` / `OOPS_MAX_RETRIES`, with `Event::RetryScheduled` surfaced in the TUI status bar and headless `stderr`.
- Corrective denial guidance on gated tool approvals (`Command::ResolveApproval.feedback`), accessible via `r` in the TUI approval modal (with horizontal scrolling for long input) and `n <reason>` / `d <reason>` in headless `oops run`.
- Live streaming `bash` output (`Event::ToolOutputDelta`) rendered as an ANSI-stripped rolling 8-line tail preview in the TUI that continues streaming past capture caps and auto-collapses on success.
- Normalized token and prompt-cache usage (`TokenUsage`, `Event::UsageUpdated`) parsed across `openai_chat`, `openai_responses`, and `anthropic` and displayed in the TUI status bar.
- Optional extended thinking / reasoning effort (`reasoning_effort`, `OOPS_REASONING_EFFORT`), streaming collapsible `[thinking]` blocks in the TUI (`Ctrl+T`), and backwards-compatible ordered `ThinkingBlock` persistence with signed Anthropic replay (including signed empty blocks).
- Persisted session metadata (`provider`, `workspace_root`, `created_at_epoch_secs`), `oops sessions` (`list [--all]`, `show`, `rm`), and global `--provider`, `--model`, and `-c`/`--continue` CLI flags.
- Multi-provider retained profiles in `Config`, TUI slash commands (`/help`, `/model`, `/provider`, `/sessions` / `/resume`, `/compact`, `/clear`), an interactive workspace session picker modal, and durable `ConfigChanged` journal records for in-place provider/model hot switching.
- Manual `/compact [focus]` and optional token-threshold auto-compaction (`auto_compact_tokens`, `OOPS_AUTO_COMPACT_TOKENS`) with explicit compaction lifecycle events (`ContextCompactionStarted`, `ContextCompacted`, `ContextCompactionFailed`), append-only `ContextCompacted` journal entries, preserved recent turns, unchanged system/tool cache prefix, and collapsible `[context compacted]` TUI dividers.
- Multi-line composer vertical cursor movement and draft-preserving prompt history recall on `Up`/`Down`, transcript scrolling on `Alt+Up`/`Alt+Down` and `PageUp`/`PageDown` (keeping native terminal mouse selection active), an asynchronous `@path` fuzzy completion popup, and 24 KiB per-turn bounded smart `@path` pre-injection with line-count and directory fallback headers.
- 6-target GitHub release workflow (`release-small` binaries for Linux, macOS, and Windows on x86_64/aarch64) and Dependabot configuration for Cargo and GitHub Actions.

### Changed

- Top-level `base_url`, `model`, and `api_key` fields apply only to each config layer's effective provider profile, and all `[providers.<kind>]` profiles are validated eagerly during `Config::resolve`.
- Explicit CLI `--provider` and `--model` overrides take precedence over journaled `ConfigChanged` entries when resuming a session.
- `ApprovalRequest` now carries the full `command` text for `bash` calls so both the TUI approval modal (wrapped and scrollable) and headless `oops run` display complete multi-line commands instead of an 80-character preview.
- Session listing (`oops sessions`) and `--continue` validate full journal hash-chain integrity and sort by sub-second modification timestamps.

### Fixed

- Hardened SSE framing and provider decoding: multi-line `data:` event buffering per the SSE spec (CR/CRLF endings, empty keepalives, UTF-8 BOMs), OpenAI Chat/Responses refusal and `finish_reason`/`response.incomplete` error reporting, Anthropic `model_context_window_exceeded` handling, emitting billed usage before incomplete errors, distinct slot allocation for unindexed tool-call deltas, preserving `delta.reasoning` when `reasoning_content` is empty, continuing retries when retryable error-body reads time out, clamping HTTP and `bash` timeout deadlines against overflow, and failing explicitly on closed event channels or malformed tool schemas.
- Stripped incompatible or prefix-invalidated provider thinking signatures and redacted thinking blocks on cross-provider switches/resumes, context compaction, and mention-expanded session resumes.
- Enforced `MAX_TOOL_STEPS_PER_TURN` before draining tool queues, restored pre-turn context token counts when turns fail or cancel, emitted command-specific busy rejection reasons, guarded JSONL appends against missing trailing newlines with rollback truncation on write failure, and ensured background tasks and sessions shut down cleanly on error paths.
- Added stale-target detection before `write` mutations (matching `edit`), persisted `edit` changes to the verified canonical path, rejected overlapping `edit` matches, applied `grep` glob filters to single-file targets, bounded file and mention reads with `take` stream caps, fixed `glob` truncation reporting, honored `max_entries == 0` in `list_workspace_files`, and parsed `@path` mentions with Unicode whitespace awareness.
- Improved CLI and TUI reliability: preserved live sessions when `/clear` or `/sessions` switching fails, reused a persistent `Ctrl+C` listener in `oops run`, restored terminal cursor visibility on panic, preserved multiline errors and tab expansion in the TUI, ignored modifier chords (`Ctrl`/`Alt`/`Super`) in approval modal actions and paste while `/sessions` is open, cleared stale context usage after compaction, scanned backward for active `@path` tokens, and added `/sessions` modal hints to the footer.

### Security

- Stripped `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, and `OOPS_API_KEY` from spawned `bash` subprocess environments so shell commands cannot expose provider credentials into tool outputs or session journals.
- Disabled automatic HTTP redirects in provider clients so custom authentication headers (`x-api-key`) cannot leak across redirect targets or scheme downgrades.
- Redacted API keys in in-band HTTP 200 SSE stream decoder errors, stripped raw TOML input from `ConfigParse` errors to prevent leaking `api_key` values on syntax errors, and scoped top-level config credentials per provider.
- Rejected lexical `..` traversal escapes before `canonicalize`/`stat` in read and search tools to avoid leaking host path existence or permissions, hardened repository `.oops/config.toml` loading with canonical workspace containment, regular-file checks, and a 64 KiB read cap, and escaped terminal control bytes when displaying `bash` commands for approval.

## [0.1.0] - 2026-12-20

### Added

- Three-crate Rust workspace (`oops-proto`, `oops-agent`, `oops`) with `unsafe_code = "deny"`, Nix dev shell, and GitHub Actions CI.
- Layered TOML and environment configuration with multi-provider `[providers.<kind>]` profiles, `OOPS_MODEL`/`MODEL` overrides, and strict unknown-field validation.
- Streaming providers for OpenAI Chat Completions (`openai_chat`), OpenAI Responses (`openai_responses`, `store = false`), and Anthropic Messages (`anthropic`, with prompt-cache breakpoints and tool error reporting) over a shared SSE transport with idle timeouts and response byte limits.
- Built-in `read`, `write`, `edit`, and `bash` tools in deterministic static order, with unified diff previews before file mutations, unique-match editing, bounded stdout/stderr draining, and Unix process-group cleanup on timeout or cancellation.
- Tiered runtime approval gate (`AllowOnce`, `AllowSession`, `Deny`, `--yolo`) with fail-closed behavior on non-interactive stdin.
- Append-only JSONL session journals under XDG data directories with durability-ordered writes, integrity validation on replay, `--session <id>` resume, and `Event::SessionHistory` transcript hydration.
- Headless CLI (`oops run`) with incremental stdout streaming and non-blocking `Ctrl+C` cancellation.
- Interactive single-column `ratatui` TUI (`oops`) with word-boundary wrapping, bracketed paste, collapsible tool blocks, colorized inline diffs, an approval modal, ANSI escape stripping, and RAII plus panic-hook terminal restoration.

### Security

- Redacted `SecretString` credentials across debug output, logs, transport errors, and HTTP error bodies.
- Blocked `..` traversal, symlink escapes (files, parent directories, dangling symlinks), non-regular files (such as FIFOs), and stale `edit` mutations when target files change during approval.
- Disallowed `base_url` and `api_key` in repository-local `.oops/config.toml` files to prevent untrusted repositories from redirecting credentials.

[Unreleased]: https://github.com/27Aaron/Oops/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/27Aaron/Oops/releases/tag/v0.1.0
