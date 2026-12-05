# Claude AI Assistant Guide

jiraiya is a Rust CLI (`jiraiya`) and MCP server (`jiraiya-mcp`) for Jira and Confluence. It
reads and writes their content as JFM (JIRA-Flavoured Markdown) and converts it to and from
ADF (Atlassian Document Format), validated against Atlassian's published ADF schema.

It was extracted from [omni-dev](https://github.com/rust-works/omni-dev), so the code,
conventions and tooling deliberately mirror it. The history of the moved files was imported
with `git filter-repo`: every imported commit carries an `omni-dev-commit:` trailer naming
its original, and bare `#N` in those commit messages was rewritten to `rust-works/omni-dev#N`.
**Bare `#N` references in code comments and the imported ADRs still mean omni-dev issues**,
not jiraiya ones.

## Layout

- `src/atlassian/` — the engine: the HTTP client (`client.rs`), the Jira and Confluence APIs
  (`jira_api.rs`, `confluence_api.rs`, `api.rs`), credentials (`auth.rs`), JFM ↔ ADF
  conversion (`convert.rs`, `adf.rs`, `directive.rs`, `attrs.rs`, `document.rs`), the
  data-driven ADF schema and validator (`adf_schema/`, `adf_*_schema.rs`, `adf_validated.rs`),
  diffs, inline comments and custom/transition fields.
- `src/cli/atlassian/` — the command implementations, wired as top-level commands
  (`jira`, `confluence`, `convert`, `auth`) in `src/cli.rs`. Each leaf keeps its logic in a
  `run_*` seam that tests drive; `execute()` only resolves credentials and builds the client.
- `src/mcp/` — the MCP server: `server.rs` composes the `jira_*`, `confluence_*`,
  `atlassian_*` and `log_search` tool routers; `resources.rs` serves `jira://`,
  `confluence://` and `jiraiya://specs/jfm`.
- `src/request_log.rs` + `src/cli/log/` — the local `log.jsonl` of invocations and HTTP
  requests, and `jiraiya log` to search and prune it ([docs/log.md](docs/log.md)).
- `src/utils/` — environment injection (`env.rs`, STYLE-0028), secrets (`secret.rs`,
  `secret_env.rs`), settings and profiles (`settings.rs`), HTTP retry and timeouts
  (`http.rs`), owner-only file permissions (`fs.rs`).
- `src/bin/adf_schema_{codegen,drift}.rs` — regenerate the ADF schema tables and detect
  drift from Atlassian's published schema (`.github/workflows/jiraiya-adf-schema-drift.yml`).
- `docs/specs/jfm.md` is the JFM specification, embedded in the binary as a resource.

## Conventions

- [docs/STYLE_GUIDE.md](docs/STYLE_GUIDE.md) is **seeded verbatim from omni-dev** and still
  contains rules and examples about omni-dev subsystems (the daemon, Datadog, git). The rules
  themselves apply; prune the examples as they get in the way. Use the tag lookup at the top.
- Read every credential through `crate::utils::secret_env` (`secret_var`/`secret_var_any`),
  never `std::env::var`. That registers it in `SECRET_ENV_VARS` and gives it `<NAME>_FILE` and
  `<NAME>_COMMAND` companions; grep-guard tests in `secret_env.rs` enforce it (STYLE-0030,
  [docs/secret-commands.md](docs/secret-commands.md)).
- jiraiya's own environment variables are `JIRAIYA_*`. The credential variables keep
  Atlassian's names (`ATLASSIAN_EMAIL`, `ATLASSIAN_API_TOKEN`, `ATLASSIAN_INSTANCE_URL`,
  `ATLASSIAN_PAT`). Settings live in `~/.jiraiya/settings.json`.
- A subcommand variant's doc comment replaces the doc comment of the `*Command` struct it
  wraps, so write a command's long help (paragraphs after the first) on the variant, not on
  the struct. `src/cli/long_help_guard.rs` fails when a struct's long help would be hidden.
- Attach a flag to the narrowest command whose whole subtree reads it. Only `--profile` is
  global; `--instance` is subtree-global on `jira` and `confluence` and a plain flag on
  `search` and `auth status`. A structural test in `src/cli.rs` pins the placement.
- After any change to `src/cli/**`, `src/main.rs` or a clap derive, run the
  [`update-snapshots`](.claude/skills/update-snapshots/SKILL.md) skill and review
  `tests/snapshots/integration_test__help_all_output.snap`. Accept a snapshot only when the
  diff is exactly the intended change.
- Commits use conventional format (`.omni-dev/commit-guidelines.md`, scopes in
  `.omni-dev/scopes.yaml`). They are checked with the omni-dev tool, which stays a
  development dependency: `omni-dev git commit message lint origin/main..HEAD`.
- Never edit `CHANGELOG.md` in a PR. Add a fragment, `changelog.d/<issue>.<type>.md`
  ([changelog.d/README.md](changelog.d/README.md)); `scripts/changelog.py` validates and
  assembles them.
- Before a commit run `cargo fmt --all -- --check`,
  `cargo clippy --all-features --all-targets -- -D warnings`,
  `cargo clippy --all-targets -- -D warnings` (default features, without `mcp`),
  `cargo test --all-features` and
  `cargo doc --no-deps --document-private-items --all-features`. `./scripts/build.sh` runs
  them together.

## Keeping in step with omni-dev

The shared infrastructure (`src/utils/`, `src/request_log.rs`, `src/cli/log/`, the MCP
framework in `src/mcp/`, `src/test_support.rs`) was forked from omni-dev at
`1942d9ecfc5bb0cd9924a9aedff7b43f675348b0` and has diverged since. There is no shared crate.
Until omni-dev removes its own Atlassian code, a Jira or Confluence fix merged there must be
ported here by hand; check `git log 1942d9ec..origin/main -- src/atlassian src/cli/atlassian
src/mcp/{jira,jira_core,confluence,atlassian}_tools.rs` in an omni-dev checkout.
