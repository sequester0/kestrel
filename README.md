<div align="center">
  <img src="crates/ui/assets/kestrel-logo.svg" alt="Kestrel logo" width="68" height="68" />
  <h1>Kestrel</h1>
  <p>
    <strong>Databases, queues, and clusters in one native Rust + GPUI desktop app.</strong>
  </p>
  <p>
    <a href="https://usekestrel.dev"><img src="https://img.shields.io/badge/website-usekestrel.dev-38BDF8?style=flat" alt="Website" /></a>
    <a href="https://github.com/sequester0/kestrel/releases/latest"><img src="https://img.shields.io/github/v/release/sequester0/kestrel?include_prereleases&label=download&color=0284C7" alt="Latest Release" /></a>
    <a href="https://github.com/sequester0/kestrel/actions/workflows/ci.yml"><img src="https://github.com/sequester0/kestrel/actions/workflows/ci.yml/badge.svg" alt="CI" /></a>
    <a href="rust-toolchain.toml"><img src="https://img.shields.io/badge/rust-stable-orange?logo=rust" alt="Rust" /></a>
    <a href="LICENSE-MIT"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue.svg" alt="License" /></a>
  </p>
  <p>
    <a href="https://usekestrel.dev">Live Browser Demo</a> ·
    <a href="https://github.com/sequester0/kestrel/releases/latest">Download (Windows · macOS · Linux)</a> ·
    <a href="#building-from-source">Build from Source</a>
  </p>
</div>

<br />

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/screenshots/kestrel-dark.png" />
    <source media="(prefers-color-scheme: light)" srcset="docs/screenshots/kestrel-light.png" />
    <img src="docs/screenshots/kestrel-dark.png" alt="Kestrel desktop workbench showing Explorer, SQL console, results grid, and read-only Copilot" width="100%" />
  </picture>
</p>

## Supported Services

| Service | Capabilities |
| --- | --- |
| **PostgreSQL** | SQL console, multi-result tabs, WHERE filter, FK navigation, ER diagrams, row counts, roles/grants DDL, tablespaces |
| **SQL Server / MSSQL** | SQL console, Windows Auth & SQL Auth, ER diagrams, row counts, server/database principals, linked servers |
| **MySQL / MariaDB** | SQL console, database and table browser, inline cell editing, read-only mode, query cancellation |
| **MongoDB** | Find & aggregation pipelines, table & Extended JSON views, document CRUD, Atlas SRV & replica sets |
| **Elasticsearch** | Browse indices, aliases & data streams, Query DSL search with sort, field selection & paging (read-only), password or API key sign-in |
| **Redis** | Key browser, scanner, inspector, command runner |
| **RabbitMQ** | Queues, exchanges, bindings, message peek/publish |
| **Kafka** | Read-only topic and partition browser, latest records, offset and timestamp seeks, keys, headers and JSON or binary values |
| **Kubernetes** | Resources, live pod logs, embedded ConPTY/PTY terminal with isolated `KUBECONFIG`, external terminal launcher |
| **MinIO / S3** | Bucket/prefix browser, instant filter, structured CSV/TSV table preview, PDF/image/text preview with zoom/pan, upload/download |
| **Jenkins** | Jobs, build history, live build console logs |

Kafka connections accept comma-separated bootstrap brokers. Verified TLS is the default. Choose SASL PLAIN, SCRAM-SHA-256, SCRAM-SHA-512, OAuth bearer or client credentials. For long bearer tokens, choose OAuth token file and supply a path to a file containing only the token. Mutual TLS uses paths to the PEM certificate and private key.

## Native Performance

Kestrel compiles to a single native binary with GPU-accelerated rendering (`gpui`), with no Electron, Chromium, or JVM runtime.

| Scenario (Windows 11 Task Manager) | Kestrel | DataGrip | Difference |
| --- | ---: | ---: | ---: |
| **Idle** (no open connections) | **63.3 MB** | 1,240.5 MB | **19.6x less RAM** |
| **Active** (connections & tabs open) | **103.0 MB** | 1,395.8 MB | **13.5x less RAM** |

## Highlights

- **GPU-accelerated Islands UI (`gpui`)** with 5 built-in themes (Kestrel Dark, Kestrel Midnight, Kestrel Light, Tokyo Night, Catppuccin Mocha) and custom user themes (`themes/*.json`).
- **Safety by default:** OS keyring secret storage, hard Read-Only mode, and Production write confirmation guardrails.
- **In-app updates:** Official release builds check GitHub for new releases automatically and can download, verify with SHA-256, and install updates from the version menu (with an opt-out toggle).
- **Local migration:** import connections from DataGrip (`dataSources.xml` / clipboard) and DBeaver (`.dbp` / local workspace) without sending credentials over the network.
- **Optional Kestrel Copilot:** read-only, metadata-only by default (`never_send_row_values: true`) cross-datasource AI assistant with automatic secret and PII redaction plus Production approval gates.
- **Pure `rustls` + `ring` TLS stack:** zero OpenSSL or `aws-lc-rs` dependencies, verified in CI by `scripts/check-tls-deps.sh`.

## SSH Tunnels

Connect to PostgreSQL, MySQL / MariaDB, SQL Server, and Redis through an SSH bastion configured per connection:

- Authenticate to the bastion with a password stored in the OS keyring, an OpenSSH private key (with an optional stored passphrase), or a running SSH agent.
- Host keys are verified on first use (TOFU). Unknown keys show their algorithm and SHA-256 fingerprint for confirmation, and trusted keys are written to Kestrel's managed `known_hosts` file. Changed or revoked keys are refused without an override.
- The forwarded connection listens only on loopback (`127.0.0.1`), but local processes on the same machine can reach that loopback port while the tunnel is open. Keep this in mind with passwordless Redis, where any local process could connect through the forward.

## Download & Demo Mode

Pre-built binaries for **Windows (x86_64)**, **macOS (Apple Silicon & Intel)**, and **Linux (x86_64 & ARM64)** are published on [GitHub Releases](https://github.com/sequester0/kestrel/releases/latest).

Official release builds check GitHub for new releases automatically (this can be turned off in the version menu). When an update is available and you choose to install it, Kestrel downloads the release asset, verifies its SHA-256 checksum, and then offers **Restart to Update** on Windows and Linux or opens the verified DMG installer on macOS.

On macOS, drag Kestrel to **Applications** before opening it. The app is not notarized by Apple yet, so macOS may block the first launch. If the warning says Apple could not verify Kestrel and you downloaded it from the release page above, close the warning, open **System Settings > Privacy & Security**, and choose **Open Anyway** next to Kestrel. After an update, macOS may ask for your login password again before Kestrel can read saved connection passwords from the keychain.

You can also try Kestrel with in-process demo providers and sample data, without any live services:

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

## Acknowledgments

Special thanks to [@alp1x](https://github.com/alp1x) for designing [usekestrel.dev](https://usekestrel.dev).

## Contributing & License

See [CONTRIBUTING.md](CONTRIBUTING.md) for the GitHub Flow branching model, commit conventions, and verification checklist. Security reports should follow [SECURITY.md](SECURITY.md).

Kestrel is dual-licensed under either of:

- [MIT License](LICENSE-MIT)
- [Apache License, Version 2.0](LICENSE-APACHE)

at your option. Unless you explicitly state otherwise, any contribution intentionally submitted for inclusion in this project shall be dual-licensed as above, without any additional terms or conditions.
