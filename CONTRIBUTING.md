# Contributing to jiraiya

Thank you for your interest in contributing to jiraiya.

## Getting started

1. **Install Rust** (1.92 or newer) with [rustup](https://rustup.rs/), plus
   the formatter and linter:

   ```bash
   curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
   rustup component add rustfmt clippy
   ```

2. **Clone the repository:**

   ```bash
   git clone https://github.com/rust-works/jiraiya.git
   cd jiraiya
   ```

3. **Build and test.** Pass `--all-features` so that the `mcp` feature, and with
   it the `jiraiya-mcp` binary and its tests, is included, and so is the
   `dev-tools` feature, which builds the ADF schema maintainer tools
   ([assets/adf-schema/README.md](assets/adf-schema/README.md)) and their tests:

   ```bash
   cargo build --all-features
   cargo test --all-features
   ```

## Development workflow

### Before you start

- Check the [existing issues](https://github.com/rust-works/jiraiya/issues)
  to see whether your idea is already being worked on.
- For a large change, open an issue first to discuss it.

### Making changes

1. Create a branch:

   ```bash
   git checkout -b feature/your-feature-name
   ```

2. Make your change, following the [style guide](docs/STYLE_GUIDE.md), and
   add tests for new behaviour.

3. Run the checks CI runs:

   ```bash
   cargo fmt
   cargo clippy --all-features --all-targets -- -D warnings
   cargo clippy --all-targets -- -D warnings
   cargo test --all-features
   cargo doc --no-deps --document-private-items --all-features
   ```

   Clippy runs twice because CI does: without `--all-features` it finds code,
   such as a field only the MCP server reads, that is dead when the `mcp`
   feature is off.

   `./scripts/build.sh` runs the build, format check, both clippy runs, tests
   and documentation build in one go.

   The tests that put a time limit on a spawned binary or a server use
   `common::deadline()` (`tests/common/mod.rs`), which gives up after 60
   seconds. On a machine slow enough to need longer, multiply that limit with
   `JIRAIYA_TEST_TIMEOUT_SCALE`, for example
   `JIRAIYA_TEST_TIMEOUT_SCALE=4 cargo test --all-features`.

   No test may read your own `~/.jiraiya/settings.json`. A test under
   `tests/` therefore runs a binary only through `common::binary` or
   `common::logged_binary`, and builds an MCP server in process only through
   `common::server` or `common::server_with`; `tests/hermetic_test.rs` fails
   one that goes around them. On Windows a debug build reads `HOME` as the
   home directory, as these tests need. A release build does not, so there
   `cargo test --release` leaves out the tests that plant settings, and fails
   the others rather than run them while you have a settings file.

   Nor may a test read your `ATLASSIAN_*` or `JIRAIYA_*` variables: the unit
   tests remove them from their own process, all but `JIRAIYA_TEST_*`. A unit
   test injects its client or environment (a `run_*` seam, `MapEnv`; see
   STYLE-0028 in `docs/STYLE_GUIDE.md`). Where it cannot, it holds
   `AUTH_ENV_MUTEX`. A test that reads an `ATLASSIAN_*` variable without it
   fails. When the read is in a spawned task, such as the one an MCP server
   handles a request in, the whole test run aborts instead, naming the thread:
   a panic there would leave the test waiting for a reply. On a Tokio worker
   thread the check asks only that some test holds the lock.

4. If you changed the CLI surface (a subcommand, flag or help text), review
   the golden snapshot of `jiraiya help-all` in
   `tests/snapshots/integration_test__help_all_output.snap`. A test fails when
   it drifts; after checking the diff is what you intended, accept it with
   `cargo insta accept` (from `cargo install cargo-insta`).

5. Add a changelog fragment (see [Changelog](#changelog)).

6. Commit using [Conventional Commits](https://www.conventionalcommits.org/):

   ```bash
   git commit -m "feat(jira): add your feature description"
   ```

   The project's types and scopes are listed in
   [.omni-dev/commit-guidelines.md](.omni-dev/commit-guidelines.md). The
   `commit-lint` workflow checks every commit on a pull request. If you have
   [omni-dev](https://github.com/rust-works/omni-dev) installed you can run the
   same check locally:

   ```bash
   omni-dev git commit message lint origin/main..HEAD
   ```

7. Push to your fork and open a pull request.

## Changelog

Do not edit `CHANGELOG.md` in a pull request. Add a fragment instead:
`changelog.d/<issue>.<type>.md`, where `<type>` is one of `added`, `changed`,
`deprecated`, `removed`, `fixed`, `security`, `ci` or `docs`, and the body is
the bullet exactly as it should read in the changelog. The release assembles
the fragments with `scripts/changelog.py collect`.

The `Changelog` workflow fails a pull request that adds no fragment. A change
with no user-visible effect carries a `Changelog: none <reason>` commit
trailer instead. Check locally with:

```bash
python3 scripts/changelog.py check-pr --base origin/main
```

See [changelog.d/README.md](changelog.d/README.md) for the details.

## Linux glibc floor

The Linux release binaries link dynamically against the glibc of the image that
builds them, so a host whose glibc is older than a binary needs cannot start it:
the dynamic loader fails before any jiraiya code runs. The oldest supported
version is **glibc 2.35**. A binary may need less than that; the floor is a
limit, not a measurement.

- The floor is set in two places in `.github/workflows/release.yml`:
  `GLIBC_FLOOR`, and the `ubuntu-22.04` and `ubuntu-22.04-arm` images of the two
  Linux legs. Never build them on a moving label such as `ubuntu-latest`.
- After the build, `scripts/check_glibc_floor.py` reads each binary's
  version-needs table (`readelf -V`) and fails the leg if the highest non-weak
  `GLIBC_x.y` is above the floor, so that binary is not uploaded.
- Raising the floor drops hosts. Change `GLIBC_FLOOR` and the runner images
  together, and update the version stated in `README.md` and here;
  `scripts/test_check_glibc_floor.py` fails if they differ. GitHub retires old
  images, so a retirement forces this choice.

To see what a Linux binary needs:

```bash
python3 scripts/check_glibc_floor.py --floor 2.35 jiraiya
```

## Coding standards

- Format with `cargo fmt` and keep clippy clean with `-D warnings`.
- Add doc comments (`///`) to public items.
- Use `anyhow::Context` to add context to errors.
- Read credentials only through `crate::utils::secret_env` so they get the
  `_FILE` and `_COMMAND` companions (see
  [docs/secret-commands.md](docs/secret-commands.md)).
- Keep each CLI subcommand and its MCP tool in step: the tool's description
  names the subcommand it mirrors and the subcommand's help names the tool
  ([STYLE-0029](docs/STYLE_GUIDE.md#style-0029-mcp-tool--parameter-description-checklist)).
- Update the README and the files under `docs/` when your change affects
  usage.

For adding a tool to the MCP server, see
[docs/contributing/adding-an-mcp-tool.md](docs/contributing/adding-an-mcp-tool.md),
for extending the ADF schema with a new node type,
[docs/contributing/extending-the-adf-schema.md](docs/contributing/extending-the-adf-schema.md),
and for re-checking what Confluence stores for a link against a live site,
[docs/contributing/confluence-link-probe.md](docs/contributing/confluence-link-probe.md).
Design decisions are recorded in [docs/adrs/](docs/adrs/README.md).

## Pull requests

1. Fill out the pull request template.
2. Make sure all CI checks pass.
3. Respond to review feedback.

## Bug reports and feature requests

Use the issue templates. For a bug, include the command you ran, what you
expected, what happened, your OS and jiraiya version (`jiraiya --version`),
and whether you use Atlassian Cloud or Server/Data Center. The
[request log](docs/log.md) (`jiraiya log --id <invocation_id> -o full`) is
often useful; it never contains credentials, but check it for content you do
not want to share before pasting it.

## Code of Conduct

This project follows a [Code of Conduct](CODE_OF_CONDUCT.md). By
participating you are expected to uphold it.

## License

By contributing to jiraiya, you agree that your contributions will be
licensed under the BSD 3-Clause License.
