# GLOSSARY.md

Canonical domain vocabulary for **Oops**. Use these terms consistently across code, specs, ADRs, issues, and tests.

| Term | Definition |
|---|---|
| **Session** | A persistent, resumable conversation and task execution history identified by a `SessionId` and stored as an append-only JSONL journal. |
| **Turn** | One user prompt submission (`TurnId`) through all resulting model completions, tool executions, and the final assistant response or failure/cancellation. |
| **Event** | A structured, versionable notification emitted from `oops-agent` to a `Surface` (defined in `oops-proto::Event`), such as streaming text deltas, tool calls, diff previews, approval requests, or completion summaries. |
| **Command** | A structured directive sent from a `Surface` to `oops-agent` (defined in `oops-proto::Command`), such as submitting a prompt, approving/denying a tool call, or cancelling an active turn. |
| **Journal** | The append-only JSONL file recording durable session nodes (`id` + optional `parent_id`), enabling crash-safe resume and tree-structured branching. |
| **Workspace** | The bounded local project directory root that Oops operates within. All filesystem mutations and reads validate paths against the workspace boundary (and future turn checkpoints/rewind live here). |
| **Tool** | A capability exposed to the model with a stable name and JSON schema. The deterministic built-in toolset consists of `read`, `ls`, `glob`, `grep`, `write`, `edit`, `bash`, `todo_write`, `web_fetch`, `web_search`, and `subagent`, with session-mounted `mcp__<server>__<tool>` definitions appended deterministically at the tail. |
| **Approval** | The runtime permission gate evaluating `deny > ask > allow > session > mode` across `plan`, `default`, `accept-edits`, and `bypass` modes (`AllowOnce`, `AllowSession`, `AllowProject`, `Deny`). |
| **Checkpoint** | A local per-turn file snapshot captured before `write`/`edit` mutations so `/rewind` can restore files and/or conversation history without touching git state. |
| **Subagent** | An isolated child session (`explore` or `general`, optionally in a temporary `git worktree`) that returns only a concise summary to its parent session while inheriting workspace boundaries, permissions, and cancellation. |
| **Skill** | A reusable `SKILL.md` instruction document discovered from `.oops/skills/`, `.agents/skills/`, `~/.oops/skills/`, and `~/.agents/skills/` whose metadata index is injected in the dynamic tail and whose body loads on demand. |
| **Hook** | A user- or project-configured lifecycle command (`PreToolUse`, `PostToolUse`, `SessionStart`, `SessionEnd`, `Stop`) communicating over JSON stdin/stdout and exit codes under explicit timeouts and trust gating. |
| **MCP** | Model Context Protocol client integration (`stdio` and Streamable HTTP) exposing external tools as `mcp__<server>__<tool>` behind unified permission rules and project trust gating. |
| **Sandbox** | Optional OS-level isolation for `bash` subprocesses (Linux `bwrap` / macOS Seatbelt `sandbox-exec`) restricting writes to the workspace, `--add-dir` roots, and temp directories, with optional network blocking and explicit-approval `unsandboxed` escape hatch. |
| **Provider** | A model protocol adapter inside `oops-agent` translating normalized requests/responses to an external LLM HTTP API (`openai_chat`, `openai_responses`, `anthropic`). |
| **Surface** | Any user-facing frontend or protocol adapter consuming `oops-proto` and driving `oops-agent`—including the headless CLI (`oops run`), interactive TUI (`oops`), a future standalone desktop ADE, or a future RPC/ACP server. |
| **Seam** | The public interface boundary at which a module is driven and tested without reaching into its internal implementation details. |
