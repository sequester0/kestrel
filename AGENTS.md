# Kestrel Engineering Guide

This document describes the workspace layout, architectural invariants, build and verification commands, and contribution conventions for Kestrel. It applies to human contributors and AI coding agents alike.

## Project Overview

Kestrel is a native Rust + GPUI desktop client for databases, queues, caches, object storage, Kubernetes, and CI/CD.

| Crate | Path | Responsibility |
| --- | --- | --- |
| `kestrel-core` | `crates/core` | Domain models, profiles, secret store abstraction, provider and capability traits, SQL guard/editing, DataGrip/DBeaver importers, ER diagram and execution plan types |
| `kestrel-ui` | `crates/ui` | GPUI views, explorer, panels, dialogs, themes, and Copilot UI |
| `kestrel` | `crates/app` | Desktop binary entry point, provider registration, and demo mode |
| `kestrel-ai` | `crates/ai` | Kestrel Copilot: OpenAI-compatible client, agent loop, policy, redaction, and conversation history |
| `kestrel-terminal` | `crates/terminal` | Embedded PTY/ConPTY backend, isolated session directories and leases, external terminal launcher |
| `kestrel-provider-http` | `crates/providers/http` | Shared HTTP client pinned to `rustls` + `ring`; re-exported by provider crates |
| `kestrel-provider-postgres` | `crates/providers/postgres` | PostgreSQL SQL and server administration provider |
| `kestrel-provider-mssql` | `crates/providers/mssql` | SQL Server / MSSQL SQL and server administration provider |
| `kestrel-provider-mongodb` | `crates/providers/mongodb` | MongoDB document provider |
| `kestrel-provider-redis` | `crates/providers/redis` | Redis key/value provider |
| `kestrel-provider-rabbitmq` | `crates/providers/rabbitmq` | RabbitMQ queue provider |
| `kestrel-provider-minio` | `crates/providers/minio` | MinIO / S3 object storage provider |
| `kestrel-provider-kubernetes` | `crates/providers/kubernetes` | Kubernetes resources, logs, and kubeconfig handling |
| `kestrel-provider-jenkins` | `crates/providers/jenkins` | Jenkins jobs, builds, and console logs |

## Core Architectural Invariants

### TLS Policy

- Every provider uses `rustls` with the `ring` backend.
- Never add `openssl`, `openssl-sys`, `native-tls`, `aws-lc-rs`, or `aws-lc-sys` to any dependency graph.
- `./scripts/check-tls-deps.sh` enforces this policy; run it before submitting changes and in CI.
- `mongodb = "=3.10.2"` is pinned because MongoDB 3.11+ switched its `rustls-tls` feature to `aws-lc-rs`.
- Do not upgrade `reqwest` to 0.13 (it pulls `aws-lc-rs`). Provider crates must not declare `reqwest` directly; depend on `kestrel-provider-http` and use its re-export.

### Security and Safety

- Secrets live only in `SecretStore` (OS keyring). Never write secrets to `profiles.json`, logs, crash output, or `Debug` output; custom `Debug` implementations and serializations must redact secret material.
- `read_only` is a hard guarantee enforced in both the UI and every provider. Use `ensure_writable` and the SQL guard helpers before any write operation.
- Writes and privileged probes against `Environment::Prod` connections must pass through the confirmation and approval guardrails in the UI and Copilot policy.
- Kestrel Copilot is read-only by default. Preserve secret redaction, environment scoping, row-value policy, and Prod approval gates.
- Embedded terminal and Kubernetes sessions use isolated `KUBECONFIG` files in private per-session directories (mode `0700`; files `0600`/`0700` on Unix) with lease-based cleanup of stale sessions.

### Capability Traits

- Keep `ConnectionProvider` minimal: identity, kind, `read_only`, `test_connection`, and `disconnect`.
- Expose optional capabilities through the trait accessors: `as_sql()`, `as_sql_admin()`, `as_document()`, `as_kv()`, `as_queue()`, `as_object()` (object storage), `as_resources()`, `as_logs()`, and `as_cicd()`.
- `crates/ui` talks to providers exclusively through traits defined in `kestrel-core`. `kestrel-core` must not depend on providers, UI, or GPUI.

## Build and Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-tls-deps.sh
```

Run the demo workspace with `cargo run -p kestrel -- --demo`.

## Release Profiles

- `[profile.release]`: `lto = "off"`, `strip = true`. Used for fast manual and `workflow_dispatch` test builds (Windows `.exe` is roughly 95 MB).
- `[profile.dist]`: inherits `release`, with `lto = "thin"`, `codegen-units = 1`, `strip = true`. Used for tagged releases (`v*`) and produces a roughly 80 MB Windows `.exe`.
- `[profile.dev.package."*"]`: `opt-level = 3` for dependencies.

Release builds must use `rustls` + `ring` only; the TLS dependency check runs in CI and before releases.

## Gitflow and Commits

- `main` is the release branch. Every commit on `main` should be release-ready; release tags use the `v*` format.
- `develop` is the active integration branch for the next release.
- Work on topic branches created from `develop`: `feat/*`, `fix/*`, `docs/*`, `refactor/*`, `test/*`, `chore/*`. Open pull requests against `develop`.
- Prepare releases on `release/*` branches from `develop`, then merge to `main` and back into `develop`.
- Use Conventional Commits: `<type>(<scope>): <summary>`, with imperative, lowercase summaries and no trailing period. Examples: `feat(explorer): add table filter`, `fix(postgres): handle empty result sets`, `chore(ci): install Linux GUI dependencies`.

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md) for the full contributor and vulnerability reporting process.
