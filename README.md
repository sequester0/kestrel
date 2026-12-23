# Kestrel

[![Rust](https://img.shields.io/badge/rust-stable-orange?logo=rust)](rust-toolchain.toml)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg)](LICENSE-MIT)
[![Windows CI](https://github.com/sequester0/kestrel/actions/workflows/build-windows.yml/badge.svg)](https://github.com/sequester0/kestrel/actions/workflows/build-windows.yml)

Kestrel is a native Rust + GPUI desktop client for databases, queues, caches, object storage, Kubernetes, and CI/CD.

## Supported Services

| Service | Capabilities |
| --- | --- |
| PostgreSQL | SQL console, multi-result tabs, WHERE filter, FK navigation, ER diagrams, row counts, roles/grants DDL, tablespaces |
| SQL Server / MSSQL | SQL console, Windows Auth & SQL Auth, ER diagrams, row counts, server/database principals, linked servers |
| MongoDB | Find & aggregation pipelines, table & Extended JSON views, document CRUD, Atlas SRV & replica sets |
| Redis | Key browser, scanner, inspector, command runner |
| RabbitMQ | Queues, exchanges, bindings, message peek/publish |
| Kubernetes | Resources, live pod logs, embedded ConPTY/PTY terminal with isolated `KUBECONFIG`, external terminal launcher |
| MinIO / S3 | Bucket/prefix browser, instant filter, preview/zoom/pan, upload/download |
| Jenkins | Jobs, build history, live build console logs |

## Highlights

- Native GPU-accelerated UI (`gpui`) with Dark and Light Islands themes.
- Built-in safety: OS keyring secret storage, Read-Only mode, and Production write confirmation guardrails.
- One-click import from DataGrip (`dataSources.xml` / clipboard) and DBeaver (`.dbp` / local workspace).
- Optional Kestrel Copilot: read-only cross-datasource AI assistant with secret redaction and Prod approval gates.
- Zero OpenSSL / `aws-lc-rs`: pure `rustls` + `ring` TLS stack.

## Demo Mode

Run Kestrel with in-process demo providers and sample data, without any live services:

```sh
cargo run -p kestrel -- --demo
```

Open a specific demo view with `KESTREL_DEMO_VIEW`:

```sh
KESTREL_DEMO_VIEW=mongodb cargo run -p kestrel -- --demo
```

Supported views: `mongodb`, `terminal`, `logs`, `redis`, `rabbitmq`, `minio`, `jenkins`.

## Building from Source

Requirements:

- Rust stable toolchain (see `rust-toolchain.toml`).
- Linux: `pkg-config`, `libdbus-1-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, and the X11/Wayland/fontconfig development packages required by GPUI.

```sh
cargo run -p kestrel
cargo build --release -p kestrel
cargo test --workspace
./scripts/check-tls-deps.sh
```

Tagged releases use the `dist` Cargo profile (`cargo build --profile dist -p kestrel`).

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) for the Gitflow branching model, commit conventions, and verification checklist. Security reports should follow [SECURITY.md](SECURITY.md).

Kestrel is dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project shall be dual-licensed as above, without any additional terms or conditions.
