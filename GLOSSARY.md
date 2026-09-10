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
| **Tool** | A capability exposed to the model with a stable name and JSON schema. The deterministic built-in toolset consists of `read`, `ls`, `glob`, `grep`, `write`, `edit`, and `bash`. |
| **Approval** | The runtime permission gate deciding whether a `Tool` invocation proceeds automatically (`read`, `ls`, `glob`, `grep` inside `Workspace`), requires interactive confirmation (`AllowOnce`, `AllowSession`, `Deny`), or is auto-approved under `--yolo`. |
| **Provider** | A model protocol adapter inside `oops-agent` translating normalized requests/responses to an external LLM HTTP API (`openai_chat`, `openai_responses`, `anthropic`). |
| **Surface** | Any user-facing frontend or protocol adapter consuming `oops-proto` and driving `oops-agent`—including the headless CLI (`oops run`), interactive TUI (`oops`), a future standalone desktop ADE, or a future RPC/ACP server. |
| **Seam** | The public interface boundary at which a module is driven and tested without reaching into its internal implementation details. |
