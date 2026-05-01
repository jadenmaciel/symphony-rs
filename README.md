# symphony-rs

Rust implementation of the OpenAI Symphony draft orchestration spec.

Symphony runs a local daemon from a `WORKFLOW.md` file, reads eligible Linear
issues, creates per-issue workspaces, and drives Codex through the app-server
protocol. This repository includes the core daemon pieces plus optional HTTP,
Linear GraphQL dynamic tool, and SSH worker surfaces.

## Status

Initial implementation. The default test suite uses fakeable/local surfaces and
does not require real Linear or Codex credentials.

## Build

```sh
cargo build --workspace
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
```

## Run

Create a `WORKFLOW.md` with YAML front matter:

```md
---
tracker:
  kind: linear
  token: $LINEAR_API_KEY
  project_slug_id: my-project
polling:
  interval_seconds: 30
workspace:
  root: .symphony/workspaces
server:
  port: 8787
codex:
  sandbox: workspace-write
  approval_policy: on-failure
  dynamic_linear_graphql: false
---

Work the assigned issue to completion.
```

Then run:

```sh
cargo run -p symphony-cli -- WORKFLOW.md
```

## Safety

Do not commit real `WORKFLOW.md` files that include tokens or local hostnames.
Use environment variables for secrets. `.env*`, local workflow files, logs, and
`.symphony/` runtime state are ignored by default.

## Spec

Implementation notes are in
`docs/specs/2026-05-01-symphony-rs-full-draft.md`.
