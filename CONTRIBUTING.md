# Contributing to Kestrel

Thanks for your interest in contributing to Kestrel. This document covers the branching model, commit conventions, local development setup, and the checks required before opening a pull request.

## Getting Started

1. Install the Rust stable toolchain listed in `rust-toolchain.toml`.
2. On Linux, install the GPUI build dependencies: `pkg-config`, `libdbus-1-dev`, `libxkbcommon-dev`, `libxkbcommon-x11-dev`, and the X11/Wayland/fontconfig development packages.
3. Fork the repository and clone your fork.
4. Run the demo workspace to confirm the app starts:

```sh
cargo run -p kestrel -- --demo
```

## Branching Model (Gitflow)

- `main` holds release-ready code. Releases are tagged `v*` from `main`.
- `develop` is the integration branch for the next release.
- Create topic branches from `develop`:
  - `feat/*` for new features
  - `fix/*` for bug fixes
  - `docs/*` for documentation
  - `refactor/*` for behavior-preserving changes
  - `test/*` and `chore/*` for tests and maintenance
- Open pull requests for `feat/*`, `fix/*`, `docs/*`, and `refactor/*` against `develop`.
- Release preparation happens on `release/*` branches cut from `develop`, which are then merged into `main` and back into `develop`.
- Keep pull requests focused. Split large changes into independently reviewable PRs.

## Commit Conventions

Use [Conventional Commits](https://www.conventionalcommits.org/) for every commit:

```text
<type>(<scope>): <summary>
```

- `type`: `feat`, `fix`, `docs`, `refactor`, `perf`, `test`, `build`, `ci`, or `chore`.
- `scope`: the affected area, such as `explorer`, `postgres`, `mongodb`, `kubernetes`, `copilot`, or `ci`.
- `summary`: imperative mood, lowercase, no trailing period.

Examples:

```text
feat(explorer): add table filter
fix(postgres): handle empty result sets
chore(ci): install Linux GUI dependencies
```

## Local Development and Pull Request Checklist

Before opening or updating a pull request, run:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
./scripts/check-tls-deps.sh
```

Confirm that:

- [ ] Formatting, Clippy, tests, and the TLS dependency guard pass.
- [ ] New behavior has tests, and existing tests were not weakened.
- [ ] No secrets, credentials, private hostnames, or internal identifiers appear in code, tests, fixtures, logs, or docs.
- [ ] No banned TLS crates (`openssl`, `openssl-sys`, `native-tls`, `aws-lc-rs`, `aws-lc-sys`) were added.
- [ ] Read-only and Production confirmation guardrails are preserved or extended for any new write path.
- [ ] Documentation is updated when user-facing behavior changes.

## Reporting Security Issues

Do not open public issues for security vulnerabilities. Follow the process in [SECURITY.md](SECURITY.md).

## License

By contributing to Kestrel, you agree that your contributions are dual-licensed under the [MIT License](LICENSE-MIT) and the [Apache License, Version 2.0](LICENSE-APACHE), at the project's option.
