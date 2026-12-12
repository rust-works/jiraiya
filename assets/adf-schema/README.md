# Vendored `@atlaskit/adf-schema` artefacts

Source artefacts for the code-generated ADF schema table (issue #732).

## Files

- `full.json` — the upstream `dist/json-schema/v1/full.json` extracted from the
  pinned tarball. The only file the generator reads.
- `provenance.json` — the npm package version, tarball URL, tarball SHA-256,
  and a SHA-256 of `full.json` itself. The generator bakes these into the
  emitted source's `pub const`s so the binary carries the provenance.

## Refresh workflow

1. Download a new upstream tarball:
   ```
   curl -sL https://registry.npmjs.org/@atlaskit/adf-schema/-/adf-schema-<ver>.tgz -o /tmp/adf-schema.tgz
   shasum -a 256 /tmp/adf-schema.tgz
   ```
2. Extract `package/dist/json-schema/v1/full.json` into this directory.
3. Update `provenance.json` with the new version, tarball SHA, and the new
   `full.json` SHA (`shasum -a 256 assets/adf-schema/full.json`).
4. Run the generator (like the drift check, a maintainer tool built only with
   the `dev-tools` feature):
   ```
   cargo run --features dev-tools --bin jiraiya-adf-schema-codegen
   ```
   This rewrites `src/atlassian/adf_schema/generated.rs`.
5. Update `SCHEMA_VERSION` (`<npm-version>-<refresh-date>`) and
   `UPSTREAM_TARBALL_SHA256` in `src/atlassian/adf_schema.rs` to match the
   new provenance. The `jiraiya-adf-schema-drift` report lists the attribute and
   allowed-mark differences between the vendored and the new `full.json`
   (attribute and mark constraints can change without content-model drift);
   carry them into `src/atlassian/adf_attr_schema.rs` and
   `src/atlassian/adf_mark_schema.rs`, and review the JSON of any definition
   it lists under "Other changes". Update `CONTENT_ENTRIES` only if the
   content rules have changed.

   When the report says the schema content is unchanged (a version-only
   bump), only the provenance is stale: `full.json` and `generated.rs`'s
   allowed-children table stay as they are. The drift job does not open an
   issue for that case; the next schema change refreshes the provenance.
6. Run the consistency test:
   ```
   cargo test --lib atlassian::adf_schema
   cargo test --test adf_schema_test
   ```
   Drift between the upstream snapshot and the hand-maintained
   `CONTENT_ENTRIES` is reported, modulo the documented leniency allowlist in
   the test.
7. Commit `full.json`, `provenance.json`, `generated.rs`, and the runtime
   provenance constants together.

`cargo test --features dev-tools` (or `--all-features`, as CI runs) checks the
result: the test
`committed_generated_rs_matches_committed_schema_and_provenance` in
`src/bin/adf_schema_codegen.rs` renders `generated.rs` from the committed
`full.json` and `provenance.json` and fails, naming
`cargo run --features dev-tools --bin jiraiya-adf-schema-codegen`, if the committed
file differs. The same check runs standalone with
`cargo run --features dev-tools --bin jiraiya-adf-schema-codegen -- --check`,
which exits non-zero when `generated.rs` is out of date. The comparison is
byte for byte, so `full.json` (`assets/adf-schema/.gitattributes`) and
`generated.rs` (`src/atlassian/adf_schema/.gitattributes`) never have their
line endings converted. Git applies those attributes when it next writes a
file, so a Windows working copy that already holds a CRLF `generated.rs` keeps
it: delete the file and `git checkout -- src/atlassian/adf_schema/generated.rs`
to get the LF copy.
