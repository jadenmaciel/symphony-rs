# Symphony Rust Implementation Spec

## Summary

Build a standalone Rust implementation of the OpenAI Symphony draft spec. The
binary is `symphony` and runs from a `WORKFLOW.md` file that describes Linear
tracking, workspace setup, Codex execution, retry policy, and optional HTTP and
SSH extensions.

The implementation targets the full draft scope:

- Core daemon behavior and Section 18.1 conformance.
- Optional HTTP status/control API.
- Optional `linear_graphql` Codex dynamic tool.
- Optional SSH worker extension.

## Interfaces

CLI:

```text
symphony [path-to-WORKFLOW.md] [--port <u16>] [--bind <ip>] [--log-format text|json]
```

Config is loaded from optional YAML front matter in `WORKFLOW.md`. Relative
paths are resolved from the workflow file directory, `~` is expanded to the
user home directory, and `$VAR` environment references are expanded where the
spec allows paths or tokens.

Major config groups:

- `tracker`: Linear tracker settings and GraphQL endpoint/token.
- `polling`: poll interval, max issue fetches, retry and stall thresholds.
- `workspace`: workspace root, per-issue keying, and cleanup behavior.
- `hooks`: shell commands for prepare, success, failure, and terminal cleanup.
- `agent` and `codex`: prompt, model, sandbox, approval policy, and app-server
  overrides.
- `server`: optional HTTP bind/port.
- `worker`: optional SSH host pool and per-host concurrency.

## Implementation

- Use a Tokio async runtime with one scheduler as the state authority.
- Keep scheduler state in memory and reconstruct from Linear plus workspace
  directories after restart.
- Use strongly typed Rust config and domain models; preserve unknown Codex
  config pass-through values as JSON.
- Use a Linear GraphQL client that supports project `slugId`, active and
  terminal state filtering, issue refresh by `[ID!]`, blocker normalization
  from inverse `blocks` relations, pagination, labels, and redacted auth logs.
- Use a workspace manager that sanitizes issue keys, enforces containment under
  the configured root, preserves per-issue workspaces by default, and runs hooks
  through `sh -lc` with timeout and captured truncated output.
- Use a Codex app-server JSON-RPC client over stdio by default. It performs
  `initialize`, sends `initialized`, starts threads and turns, handles server
  notifications and requests, auto-fails approval/user-input requests, handles
  dynamic tool calls, and extracts turn completion, token usage, and rate-limit
  signals.
- Implement scheduler reconciliation before dispatch. Eligibility requires an
  active issue, no active blockers, available concurrency for the issue state
  and global pool, and an available SSH host when configured.
- Implement deterministic dispatch order by priority, created time, then issue
  identifier. Implement continuation retry after normal completion, exponential
  retry after failure, stall interrupt/cancel, and cancellation for terminal or
  removed issues.
- Implement optional HTTP endpoints:
  - `GET /`
  - `GET /api/v1/state`
  - `GET /api/v1/{issue_identifier}`
  - `POST /api/v1/refresh`
  - Unsupported methods return `405`.
- Implement `linear_graphql` as a Codex dynamic tool when Linear is configured.
  Validate exactly one GraphQL operation before executing and return GraphQL
  errors as structured unsuccessful tool output.
- Implement SSH worker support with system `ssh -T`, remote workspace roots,
  remote hooks, remote Codex app-server stdio, per-host concurrency, and no local
  fallback when the host pool is saturated.

## Testing

- Unit tests for config parsing, path expansion, issue state normalization,
  workspace containment, hook command behavior, Codex JSON-RPC framing, Linear
  tool validation, scheduler eligibility, retry timing, HTTP routing, and SSH
  host allocation.
- Integration-style tests use fake Linear and Codex app-server processes.
- Real Linear/Codex smoke tests are opt-in via environment flags and skipped by
  default.

Verification commands:

```text
cargo fmt --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## Assumptions

- Underspecified future TODOs in the draft spec are documented as follow-ups
  rather than invented as behavior.
- Real credentials are never required for default tests.
- Logs redact bearer tokens, app-server tokens, and obvious secrets.
