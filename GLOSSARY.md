# Oops

Canonical domain vocabulary for **Oops**, an engine-first coding agent runtime shared across terminal and future external frontends. Use these terms consistently across code, specs, ADRs, issues, and tests.

## Core Execution

### Session

A persistent, resumable conversation and task execution history identified by a `SessionId` and backed by an append-only **Journal**. Forking a **Session** creates a new independent **Session** from a copy of the source history without mutating the original.

_Avoid_: Conversation, Chat, Thread

### Turn

One user prompt submission (`TurnId`) through all resulting **Step**s until the final assistant response, failure, or cancellation.

_Avoid_: Step, Message, Request

### Step

One model completion cycle and its resulting **Tool** executions within a **Turn**. Token usage and per-turn step limits are measured per **Step**.

_Avoid_: Turn, Iteration

### Local Shell

A user-initiated shell command executed directly in the **Workspace** without invoking a model, whose outcome is persisted in the **Journal** so subsequent **Turn**s can reference it.

_Avoid_: Bash tool, Subshell

## Persistence & Recovery

### Journal

The append-only record of durable **Session** nodes (`id` and optional `parent_id`) flushed before observable **Event**s are emitted, serving as the single source of truth for crash-safe resume, rewind, and fork.

_Avoid_: Log, Transcript, History

### Checkpoint

A per-**Turn** pre-mutation snapshot of files inside the primary **Workspace** root, stored alongside the **Journal** so rewind can restore edited files without touching Git state. It does not revert shell side effects.

_Avoid_: Git stash, Backup, Commit

### Compaction

Summarizing earlier **Turn**s in a **Session** into a handoff record while preserving recent **Turn**s verbatim, appended to the **Journal** without mutating prior history.

_Avoid_: Truncation, Pruning, Summarization

## Boundaries & Safety

### Workspace

The primary local project directory root—together with any explicitly allowlisted additional directories—that defines the filesystem boundary enforced for **Tool** operations.

_Avoid_: Repo, CWD, Project root

### Permission Gate

The runtime admission policy that evaluates whether a **Tool** call is allowed, denied, or requires interactive **Approval**, combining explicit deny/ask/allow rules, session grants, and the active permission mode. `bypass` short-circuits all checks, while `plan` blocks mutating, shell, and **MCP** calls before ask/allow rules.

_Avoid_: Auth, ACL, Approval

### Approval

An interactive user decision—allow once, allow for the session, persist a project allow rule, or deny with optional guidance—requested when the **Permission Gate** pauses a gated **Tool** call.

_Avoid_: Confirmation, Permission Gate

### Project Trust

An explicit, fingerprint-verified user opt-in required before repository-declared **Hook**s, **MCP** servers, or privilege-elevating permission settings take effect for a **Workspace**.

_Avoid_: Allowlist, Trust store

### Sandbox

Optional OS-level isolation for shell **Tool** subprocesses that restricts filesystem writes to allowed **Workspace** roots and temporary directories, with optional network blocking and an explicit-**Approval** escape hatch.

_Avoid_: Container, Jail

## Capabilities & Context

### Tool

A named capability exposed to the model with a deterministic JSON schema whose name, schema, and ordering remain fixed throughout a **Session** to preserve prompt-cache stability.

_Avoid_: Function, Plugin, Action

### Subagent

An isolated child **Session** delegated a self-contained task—either strictly read-only or general-purpose (optionally in a temporary Git worktree)—that inherits **Workspace** boundaries, permission constraints, and cancellation while returning only a concise summary to its parent.

_Avoid_: Worker, Child thread

### Instructions

Static user and project guidance documents loaded hierarchically into the session context (with subdirectory guidance discovered on demand) to govern agent behavior.

_Avoid_: System prompt, Memory, Rules

### Memory

Persistent user- or project-scoped notes carried across **Session**s, exposed via a compact index in the dynamic context tail so the stable prompt prefix remains cacheable.

_Avoid_: Instructions, Context, Journal

### Skill

A reusable, on-demand task instruction package whose metadata index is advertised in the dynamic context tail and whose full body is loaded only when needed.

_Avoid_: Prompt template, Command, Instructions

### Hook

A user- or project-configured lifecycle command invoked around **Session** and **Tool** boundaries under explicit timeouts and **Project Trust** gating.

_Avoid_: Callback, Middleware, Trigger

### MCP

Model Context Protocol client integration that mounts external server capabilities as session-scoped **Tool**s behind the **Permission Gate** and **Project Trust**.

_Avoid_: Plugin, Extension

## Runtime Interfaces

### Provider

A model protocol adapter translating normalized agent requests and streaming responses to and from an external LLM API while keeping provider wire formats private.

_Avoid_: Model, Backend, Client

### Surface

Any user-facing frontend or protocol adapter—such as the headless CLI, interactive TUI, or a future desktop or RPC frontend—that drives the runtime via **Command**s and consumes **Event**s.

_Avoid_: Frontend, Client, UI

### Command

A typed, versionable directive sent from a **Surface** to the agent runtime to steer execution or mutate session state, such as submitting a prompt, resolving an **Approval**, cancelling a **Turn**, compacting, or rewinding.

_Avoid_: Request, Action, RPC

### Event

A typed, versionable notification emitted from the agent runtime to a **Surface** describing streaming output, **Tool** activity, **Approval** requests, or durable state transitions.

_Avoid_: Message, Notification, Log
