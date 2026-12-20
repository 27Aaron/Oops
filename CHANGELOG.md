# Changelog

## [Unreleased]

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
