# Changelog

All notable changes to Kestrel are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- ClickHouse support over the HTTP interface: connect with TLS modes (`Prefer`, `Require`, `VerifyFull`) and an optional empty password, browse databases, tables, views, and columns, run one-statement SQL queries with typed result decoding, row limits, cancellation, timeouts, and a read-only SQL guard backed by ClickHouse's `readonly=1` setting (falling back to `readonly=2` or reduced request settings for servers whose user profile is already read-only). Copilot SQL tools support ClickHouse schema search and activity, and demo mode includes an `analytics-dev` ClickHouse connection.
- Elasticsearch: browse indices, aliases, and data streams, and search them with a Query DSL filter, sort, and field selection. Connections sign in with a password, an API key, or nothing when security is disabled, and use HTTPS with a verified certificate unless the TLS mode says otherwise. Elasticsearch connections cannot change data, and paging ends at the server's default limit of 10,000 results.
- SSH tunnel support for PostgreSQL, MySQL / MariaDB, SQL Server, and Redis: configure a bastion per connection with password, private key (with optional stored passphrase), or SSH agent authentication. Unknown host keys are confirmed on first use with their algorithm and SHA-256 fingerprint before being saved to Kestrel's managed `known_hosts`, and changed or revoked keys are refused. The connection dialog validates tunnel settings and tests connections with unsaved tunnel credentials, and the explorer marks tunneled connections with an `SSH` badge.
- MySQL and MariaDB: the explorer shows primary keys, indexes, foreign keys, and triggers, object info (`Alt+F1`) works and also lists column defaults and referencing tables of the same database, and foreign keys can be followed from the results.
- Redis and MongoDB: connect without a password. Redis profiles can use no `AUTH` password, and MongoDB profiles connect unauthenticated when the username is empty. Editing a profile can clear a previously saved password from the keyring.

### Fixed

- macOS: tools installed with Homebrew, Docker Desktop, Rancher Desktop, MacPorts, krew, or the Google Cloud SDK are found when Kestrel is opened from the Dock. This covers `kubectl` in the embedded Kubernetes terminal and kubeconfig credential plugins such as `aws` and `kubelogin`.

## [0.2.1] - 2026-12-28

### Added

- MySQL and MariaDB: edit result cells inline and submit them in one transaction, with the same preview, conflict check, and production confirmation as PostgreSQL and SQL Server. Results are editable when they come from a single table with a primary key and a transactional engine such as InnoDB. As with PostgreSQL, the conflict check skips `FLOAT`, `DOUBLE`, and MySQL `JSON` columns.
- macOS: a standard menu bar (Kestrel, File, Edit, View, Window), `Cmd+Q`, `Cmd+H`, `Cmd+M`, `Cmd+W` to close the active tab, and an app icon in the packaged `.app`.
- Reopen the last closed tab with `Ctrl+Shift+T` (`Cmd+Shift+T` on macOS). SQL consoles come back with their text and do not run it. Terminal, log, resource and diagram tabs are not reopened.
- `Ctrl+1` to `Ctrl+8` (`Cmd` on macOS) select a tab by position, and `Ctrl+9` selects the last tab.

### Changed

- The theme shortcut moved from `Ctrl+Shift+T` to `Ctrl+Shift+L` (`Cmd+Shift+L` on macOS).
- macOS: shortcuts use `Cmd` instead of `Ctrl`, and on-screen hints show the Mac keys. New query console is `Cmd+T`; completions (`Ctrl+Space`) and row preview (`Ctrl+Q`) stay on `Ctrl`. Windows and Linux keep `Ctrl`.
- macOS: closing the window quits Kestrel, as on Windows and Linux, instead of leaving it running without a window.

### Fixed

- macOS: the packaged app is signed as a whole bundle. Before, macOS could report downloaded copies as damaged. The app is not notarized, so the first launch may still need **Open Anyway** in System Settings.
- macOS: `Cmd+C` and `Cmd+V` work in the embedded Kubernetes terminal.
- The gap between the tab bar and the panel no longer appears when a second tab opens.
- MongoDB views stay read-only after their tab is restored.
- macOS: the title bar no longer leaves an empty gap on the left in full screen.
- SQL Console: in split layouts, the result pane, the Copilot context, and the saved active tab now follow the tab group you last used instead of always the first one.

## [0.2.0] - 2026-12-27

### Added

- MySQL and MariaDB support: connect with TLS, browse databases, tables and views, run queries and scripts with per-tab sessions, cancel running queries, and enforce read-only connections. Copilot works with both within its existing read-only policy.
- In-app updater for official release builds: automatic GitHub release checks (configurable from the version menu with a Check Automatically opt-out), manual Check for Updates, Release Notes link, SHA-256 verified downloads, **Restart to Update** on Windows and Linux, and a verified DMG installer flow on macOS. Demo mode and self-built binaries never check for updates.

## [0.1.2] - 2026-12-26

### Changed

- SQL Console: isolate execution sessions per console tab for PostgreSQL and SQL Server while keeping catalog metadata shared, preventing `SET`, temporary tables, open transactions, and slow queries from bleeding across tabs.

### Fixed

- PostgreSQL: preserve open user transactions (`BEGIN` / `COMMIT AND CHAIN` / `BEGIN READ ONLY`) during writable `SELECT` execution using `NO SCROLL CURSOR` + `FETCH` instead of wrapping in an implicit `START TRANSACTION ... COMMIT`, and respect `default_transaction_read_only`.

## [0.1.1] - 2026-12-25

### Fixed

- PostgreSQL and MSSQL: fall back to the username database when the default `"postgres"` database is restricted (`SQLSTATE 42501`), add actionable default-database hints for PostgreSQL and MSSQL, and display full word-wrapped `Test Connection` errors in the connection dialog instead of truncating them.
- SQL Console: stop opening empty `Result` tabs for non-tabular statements (`BEGIN`, `COMMIT`, DDL, DML without `RETURNING`), automatically focus `Output` when a script produces no result sets, and report accurate affected row counts / `OK` in Console Output.
- Themes: use muted elevated `accent.background` surfaces in Tokyo Night, Catppuccin Mocha, and Kestrel Midnight so matched characters in the selected SQL autocomplete row remain legible.
- CI and Packaging: specify explicit `-fs HFS+ -size 256m` when packaging macOS `.dmg` archives.

## [0.1.0] - 2026-12-24

### Added

- Native GPU-accelerated desktop client built with Rust and GPUI.
- Built-in themes (Kestrel Dark, Kestrel Midnight, Kestrel Light, Tokyo Night, Catppuccin Mocha) plus custom user themes loaded from `themes/*.json` with import/export support.
- PostgreSQL support: SQL console, multi-result tabs, WHERE filter, foreign-key navigation, ER diagrams, row counts, roles/grants DDL, and tablespaces.
- SQL Server / MSSQL support: SQL console, Windows Auth and SQL Auth, ER diagrams, row counts, server/database principals, and linked servers.
- MongoDB support: find and aggregation pipelines, table and Extended JSON views, document CRUD, Atlas SRV, and replica sets.
- Redis support: key browser, scanner, inspector, and command runner.
- RabbitMQ support: queues, exchanges, bindings, and message peek/publish.
- Kubernetes support: resource browser, live pod logs, embedded ConPTY/PTY terminal with isolated `KUBECONFIG`, and external terminal launcher.
- MinIO / S3 support: bucket/prefix browser, instant filter, structured CSV/TSV table preview with Table/Raw toggle, PDF/image/text preview with zoom/pan, and upload/download.
- Jenkins support: jobs, build history, and live build console logs.
- Safety controls: OS keyring secret storage, hard Read-Only mode, and Production write confirmation guardrails.
- Local connection import from DataGrip (`dataSources.xml` / clipboard) and DBeaver (`.dbp` / local workspace).
- Optional Kestrel Copilot: read-only, metadata-only by default (`never_send_row_values: true`) cross-datasource AI assistant with automatic secret and PII redaction plus Production approval gates.
- Pure `rustls` + `ring` TLS stack with automated dependency guard (`scripts/check-tls-deps.sh`) and CI enforcement.
- Multi-OS release builds for Windows (x86_64), macOS (Apple Silicon and Intel), and Linux (x86_64 and ARM64) with `SHA256SUMS.txt`.
- Offline demo mode (`--demo` and `KESTREL_DEMO_VIEW`) with sample data for every supported service.

[Unreleased]: https://github.com/sequester0/kestrel/compare/v0.2.1...main
[0.2.1]: https://github.com/sequester0/kestrel/compare/v0.2.0...v0.2.1
[0.2.0]: https://github.com/sequester0/kestrel/compare/v0.1.2...v0.2.0
[0.1.2]: https://github.com/sequester0/kestrel/compare/v0.1.1...v0.1.2
[0.1.1]: https://github.com/sequester0/kestrel/compare/v0.1.0...v0.1.1
[0.1.0]: https://github.com/sequester0/kestrel/releases/tag/v0.1.0
