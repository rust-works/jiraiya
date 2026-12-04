# Repository Guidelines

## Project Structure & Module Organization

`src/lib.rs` exposes the Rust library; `src/main.rs` runs the `jiraiya` CLI. The Jira and
Confluence engine lives in `src/atlassian/`, the commands in `src/cli/atlassian/`, and the MCP
server in `src/mcp/` (binary `src/mcp_server.rs`, which requires the `mcp` feature). Integration
tests are in `tests/`; unit tests usually sit beside their implementation. Snapshots live in
`tests/snapshots/` and module-local `snapshots/` directories. The ADF schema snapshot is in
`assets/adf-schema/`, and design notes, the JFM specification and decision records are in
`docs/`. See `CLAUDE.md` for a fuller map.

## Build, Test, and Development Commands

Use Rust 1.92 or newer. From the repository root:

- `cargo build --all-features` builds the CLI, the MCP server and the library.
- `cargo run -- --help` runs the CLI locally.
- `cargo test --all-features` runs the unit and integration tests, including the MCP ones.
- `cargo fmt --all -- --check` checks formatting;
  `cargo clippy --all-features --all-targets -- -D warnings` and, for default features,
  `cargo clippy --all-targets -- -D warnings` check lint warnings.
- `./scripts/build.sh` runs the build, formatting, Clippy and test checks together.

## Coding Style & Naming Conventions

Follow `rustfmt.toml` (Rust 2021, 100-column width). Use `snake_case` for Rust modules,
functions and variables, and `PascalCase` for types. Document public APIs with `///`. The
crate denies `unsafe` code. Read credentials only through `crate::utils::secret_env`.

## Testing Guidelines

Add focused `#[test]` or `#[tokio::test]` cases near changed code, and integration tests in
`tests/` for CLI behaviour. Name tests for the behaviour or regression they cover. HTTP is
tested against `wiremock`; review `insta` snapshot changes before accepting them.

## Commit & Pull Request Guidelines

Use scoped conventional commits, such as `feat(jira): add sprint listing` or
`fix(cli): reject invalid input`. Valid types and scopes are listed in
`.omni-dev/commit-guidelines.md` and `.omni-dev/scopes.yaml`; CI checks commit messages. In
PRs, use `.github/pull_request_template.md`: explain the change and why, link the issue and
report the tests. Update user-facing docs, and add a changelog fragment
(`changelog.d/<issue>.<type>.md`, see `changelog.d/README.md`) rather than editing
`CHANGELOG.md`.
