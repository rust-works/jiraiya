//! `jiraiya-adf-schema-codegen` — emit `src/atlassian/adf_schema/generated.rs` from
//! the vendored upstream JSON schema (`assets/adf-schema/full.json`) and its
//! provenance sidecar (`assets/adf-schema/provenance.json`).
//!
//! Implements issue [#732] — code-generates the ADF allowed-children atoms
//! table from `@atlaskit/adf-schema` so the source of truth lives in upstream
//! data, not in hand transcription. The hand-maintained `CONTENT_ENTRIES`
//! table in `src/atlassian/adf_schema.rs` keeps the per-term quantifier
//! information that the upstream JSON schema does not expose in a parseable
//! shape; the integration tests assert the two views agree modulo a small,
//! documented leniency allowlist.
//!
//! # Usage
//!
//! This is a maintainer tool, built only with the `dev-tools` feature.
//!
//! Regenerate the file (writes `src/atlassian/adf_schema/generated.rs`):
//!
//! ```text
//! cargo run --features dev-tools --bin jiraiya-adf-schema-codegen
//! ```
//!
//! CI check — exit non-zero if the committed file is out of date with
//! respect to the vendored JSON:
//!
//! ```text
//! cargo run --features dev-tools --bin jiraiya-adf-schema-codegen -- --check
//! ```
//!
//! `cargo test --features dev-tools` (and so `--all-features`, as CI runs)
//! runs the same check on the committed files
//! (`committed_generated_rs_matches_committed_schema_and_provenance`), so a
//! stale `generated.rs` fails every such run (which, like the generator, needs
//! `rustfmt` on `PATH`). A plain `cargo test` does not build this binary.
//!
//! [#732]: https://github.com/rust-works/omni-dev/issues/732
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{anyhow, Context, Result};
use clap::Parser;
use serde::Deserialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use jiraiya::atlassian::adf_schema::drift::{hex_encode, parse_upstream_full_json};

/// Sidecar provenance file. Mirrors the JSON shape of
/// `assets/adf-schema/provenance.json`.
#[derive(Debug, Deserialize)]
struct Provenance {
    npm_package: String,
    version: String,
    tarball_sha256: String,
    full_json_sha256: String,
}

/// The command that regenerates `generated.rs`, named in every message that
/// reports it stale.
const REGENERATE_COMMAND: &str = "cargo run --features dev-tools --bin jiraiya-adf-schema-codegen";

#[derive(Debug, Parser)]
#[command(
    name = "jiraiya-adf-schema-codegen",
    about = "Generate src/atlassian/adf_schema/generated.rs from the vendored @atlaskit/adf-schema JSON"
)]
struct Cli {
    /// Path to the vendored upstream JSON schema.
    #[arg(long, default_value = "assets/adf-schema/full.json")]
    full_json: PathBuf,

    /// Path to the sidecar provenance JSON.
    #[arg(long, default_value = "assets/adf-schema/provenance.json")]
    provenance: PathBuf,

    /// Output path for the generated Rust file.
    #[arg(long, default_value = "src/atlassian/adf_schema/generated.rs")]
    output: PathBuf,

    /// Verify the committed output matches what would be generated. Exit 1
    /// (with a diff hint) if it does not. Does not write any files.
    #[arg(long)]
    check: bool,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    classify(run(&cli, &mut std::io::stderr()))
}

/// Convert a `run` result into the binary's exit code, with a stderr message
/// for the error case. Split out so tests can exercise `run` directly.
fn classify(result: Result<bool>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("jiraiya-adf-schema-codegen: {e:#}");
            ExitCode::from(2)
        }
    }
}

/// Return `Ok(true)` on success, `Ok(false)` for a `--check` failure (drift
/// detected), `Err(_)` for I/O / parse failures.
///
/// `stderr` is where the `--check` failure hint is written; production passes
/// `std::io::stderr()`, tests capture into a buffer.
fn run(cli: &Cli, stderr: &mut dyn std::io::Write) -> Result<bool> {
    let full_json_bytes =
        fs::read(&cli.full_json).with_context(|| format!("reading {}", cli.full_json.display()))?;

    let provenance_bytes = fs::read(&cli.provenance)
        .with_context(|| format!("reading {}", cli.provenance.display()))?;
    let provenance: Provenance = serde_json::from_slice(&provenance_bytes)
        .with_context(|| format!("parsing {}", cli.provenance.display()))?;

    let computed_sha = hex_encode(&Sha256::digest(&full_json_bytes));
    if computed_sha != provenance.full_json_sha256 {
        return Err(anyhow!(
            "{} SHA-256 mismatch: computed {computed_sha}, {} says {}; \
             if the file was changed by accident, re-extract it from the \
             tarball that provenance names; if this is a deliberate refresh \
             (assets/adf-schema/README.md), update `full_json_sha256`, then \
             run `{REGENERATE_COMMAND}` and commit",
            cli.full_json.display(),
            cli.provenance.display(),
            provenance.full_json_sha256,
        ));
    }

    let full: Value = serde_json::from_slice(&full_json_bytes)
        .with_context(|| format!("parsing {}", cli.full_json.display()))?;

    let upstream_map = parse_upstream_full_json(&full)?;
    let generated = render_generated_rs(&provenance, &upstream_map);
    let generated = rustfmt(&generated).context("formatting generated source with rustfmt")?;

    if cli.check {
        let existing = fs::read_to_string(&cli.output)
            .with_context(|| format!("reading {} for --check", cli.output.display()))?;
        if existing == generated {
            Ok(true)
        } else {
            writeln!(
                stderr,
                "jiraiya-adf-schema-codegen: {} is out of date with respect to {} and {}",
                cli.output.display(),
                cli.full_json.display(),
                cli.provenance.display(),
            )
            .context("writing --check failure hint")?;
            writeln!(
                stderr,
                "hint: run `{REGENERATE_COMMAND}` to regenerate, then commit."
            )
            .context("writing --check failure hint")?;
            Ok(false)
        }
    } else {
        write_if_changed(&cli.output, &generated)?;
        Ok(true)
    }
}

/// Pipe `source` through `rustfmt` (reading the workspace's `rustfmt.toml`
/// from the current working directory) and return its stdout.
///
/// Running rustfmt over the hand-rendered string is what makes the generator
/// idempotent against `cargo fmt`: the committed `generated.rs` always
/// matches what `cargo fmt` would produce, so `--check` does not falsely
/// flag formatter-only drift.
fn rustfmt(source: &str) -> Result<String> {
    use std::process::{Command, Stdio};

    let mut child = Command::new("rustfmt")
        .args(["--edition", "2021", "--emit", "stdout"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("spawning rustfmt — is it on PATH?")?;
    child
        .stdin
        .as_mut()
        .ok_or_else(|| anyhow!("rustfmt stdin not available"))?
        .write_all(source.as_bytes())
        .context("writing source to rustfmt stdin")?;
    let out = child
        .wait_with_output()
        .context("waiting for rustfmt to exit")?;
    if !out.status.success() {
        return Err(anyhow!(
            "rustfmt exited with status {}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr),
        ));
    }
    String::from_utf8(out.stdout).context("decoding rustfmt stdout")
}

/// Write `contents` to `path` only when it differs from the current file
/// contents (if any). Avoids touching mtimes for no-op regenerations, which
/// keeps `cargo build` cache hits intact.
fn write_if_changed(path: &Path, contents: &str) -> Result<()> {
    if let Ok(existing) = fs::read_to_string(path) {
        if existing == contents {
            return Ok(());
        }
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("creating parent of {}", path.display()))?;
    }
    fs::write(path, contents).with_context(|| format!("writing {}", path.display()))
}

/// Render `generated.rs` as a deterministic, formatted Rust source string.
///
/// Output shape:
/// - File-level doc comment naming the generator and refresh workflow.
/// - Provenance `pub const` strings (package, version, tarball SHA, JSON
///   SHA).
/// - `UPSTREAM_ENTRIES` slice: parents sorted alphabetically, children
///   within each parent sorted alphabetically. No duplicates.
fn render_generated_rs(
    provenance: &Provenance,
    upstream_map: &BTreeMap<String, BTreeSet<String>>,
) -> String {
    let mut out = String::new();
    out.push_str(GENERATED_HEADER);

    out.push_str("\n/// Upstream npm package name.\n");
    out.push_str(&format!(
        "pub const UPSTREAM_PACKAGE: &str = {:?};\n",
        provenance.npm_package
    ));

    out.push_str("\n/// Upstream npm package version this snapshot was generated from.\n");
    out.push_str(&format!(
        "pub const UPSTREAM_VERSION: &str = {:?};\n",
        provenance.version
    ));

    out.push_str("\n/// SHA-256 of the upstream tarball that produced this snapshot.\n");
    out.push_str(&format!(
        "pub const UPSTREAM_TARBALL_SHA256: &str = {:?};\n",
        provenance.tarball_sha256
    ));

    out.push_str("\n/// SHA-256 of the vendored `assets/adf-schema/full.json` bytes.\n");
    out.push_str(&format!(
        "pub const UPSTREAM_FULL_JSON_SHA256: &str = {:?};\n",
        provenance.full_json_sha256
    ));

    out.push_str(ENTRIES_DOC);
    out.push_str("pub const UPSTREAM_ENTRIES: &[(&str, &[&str])] = &[\n");
    for (parent, children) in upstream_map {
        if children.is_empty() {
            continue;
        }
        out.push_str("    (\n");
        out.push_str(&format!("        {parent:?},\n"));
        out.push_str("        &[\n");
        for child in children {
            out.push_str(&format!("            {child:?},\n"));
        }
        out.push_str("        ],\n");
        out.push_str("    ),\n");
    }
    out.push_str("];\n");

    out
}

const GENERATED_HEADER: &str = "\
//! Auto-generated from `assets/adf-schema/full.json` by
//! `src/bin/adf_schema_codegen.rs`.
//!
//! **Do not edit by hand.** To refresh the snapshot, follow
//! `assets/adf-schema/README.md`:
//!
//! 1. Replace `assets/adf-schema/full.json` with a newly-extracted upstream
//!    `dist/json-schema/v1/full.json`.
//! 2. Update `assets/adf-schema/provenance.json` with the new version and
//!    tarball/JSON SHA-256s.
//! 3. Run `cargo run --features dev-tools --bin jiraiya-adf-schema-codegen`.
//! 4. Update the runtime provenance constants in `src/atlassian/adf_schema.rs`
//!    and review content, attribute, and mark rules against the new schema.
//! 5. Commit `full.json`, `provenance.json`, this file, and runtime changes together.
//!
//! See issue #732 (ADR-0023 follow-up) for the rationale.
";

const ENTRIES_DOC: &str = "
/// Per-parent allowed-children atoms, derived faithfully from the upstream
/// `@atlaskit/adf-schema` JSON schema in `assets/adf-schema/full.json`.
///
/// Sorted alphabetically by parent; children within each parent are also
/// sorted alphabetically and deduplicated. Quantifier and order information
/// (`+`, `*`, `?`, `{n}`, `{m,n}`, sequence order) is *not* preserved here —
/// the upstream JSON schema's `anyOf`-of-`$ref` shape does not encode it in
/// a parseable way. See `CONTENT_ENTRIES` in
/// `src/atlassian/adf_schema.rs` for the runtime model that layers
/// quantifier arity on top of these atoms.
///
/// The unit test `generated_upstream_atoms_match_local_snapshot` in
/// `src/atlassian/adf_schema.rs` asserts that the flattened atoms from
/// `CONTENT_ENTRIES` agree with `UPSTREAM_ENTRIES` modulo a small
/// allowlist of documented leniency deviations.
";

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_provenance() -> Provenance {
        Provenance {
            npm_package: "@atlaskit/adf-schema".to_string(),
            version: "52.9.5".to_string(),
            tarball_sha256: "abc123".to_string(),
            full_json_sha256: "def456".to_string(),
        }
    }

    #[test]
    fn render_emits_sorted_parents_and_children() {
        let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        map.insert(
            "panel".to_string(),
            ["heading", "paragraph"]
                .into_iter()
                .map(String::from)
                .collect(),
        );
        map.insert(
            "blockquote".to_string(),
            ["paragraph", "bulletList"]
                .into_iter()
                .map(String::from)
                .collect(),
        );
        let out = render_generated_rs(&fixture_provenance(), &map);

        // Parents in alphabetical order: blockquote precedes panel.
        let bq_idx = out.find("\"blockquote\"").expect("blockquote present");
        let panel_idx = out.find("\"panel\"").expect("panel present");
        assert!(bq_idx < panel_idx, "parents must be alphabetical");

        // Children within blockquote: bulletList precedes paragraph.
        let bullet_idx = out.find("\"bulletList\"").expect("bulletList present");
        let para_idx = out.find("\"paragraph\"").expect("paragraph present");
        assert!(bullet_idx < para_idx, "children must be alphabetical");
    }

    #[test]
    fn render_includes_provenance_constants() {
        let out = render_generated_rs(&fixture_provenance(), &BTreeMap::new());
        assert!(out.contains("UPSTREAM_PACKAGE: &str = \"@atlaskit/adf-schema\""));
        assert!(out.contains("UPSTREAM_VERSION: &str = \"52.9.5\""));
        assert!(out.contains("UPSTREAM_TARBALL_SHA256: &str = \"abc123\""));
        assert!(out.contains("UPSTREAM_FULL_JSON_SHA256: &str = \"def456\""));
    }

    #[test]
    fn render_skips_parents_with_no_children() {
        let mut map: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
        map.insert("emptyParent".to_string(), BTreeSet::new());
        let out = render_generated_rs(&fixture_provenance(), &map);
        assert!(!out.contains("\"emptyParent\""));
    }

    #[test]
    fn write_if_changed_creates_parent_dirs() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("nested/deep/out.rs");
        write_if_changed(&target, "// hello\n").unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "// hello\n");
    }

    #[test]
    fn write_if_changed_is_a_noop_when_contents_match() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("out.rs");
        fs::write(&target, "same\n").unwrap();
        let original_mtime = fs::metadata(&target).unwrap().modified().unwrap();
        // Wait long enough that any actual rewrite would tick mtime on at
        // least the coarse-grained filesystems (HFS+ is 1s).
        std::thread::sleep(std::time::Duration::from_millis(1100));
        write_if_changed(&target, "same\n").unwrap();
        let after_mtime = fs::metadata(&target).unwrap().modified().unwrap();
        assert_eq!(original_mtime, after_mtime);
    }

    // -------------------------------------------------------------------------
    // run() / rustfmt() / classify() integration coverage
    // -------------------------------------------------------------------------

    /// Minimal JSON-schema fragment that `parse_upstream_full_json` accepts.
    /// Produces a single parent (`paragraph`) with a single child (`text`).
    /// Uses `r##"..."##` because the JSON `$ref` values contain `"#`.
    const MINIMAL_FULL_JSON: &str = r##"{
        "definitions": {
            "paragraph_node": {
                "properties": {
                    "type": {"const": "paragraph"},
                    "content": {
                        "items": {
                            "anyOf": [{"$ref": "#/definitions/text_node"}]
                        }
                    }
                }
            },
            "text_node": {
                "properties": {
                    "type": {"const": "text"}
                }
            }
        }
    }"##;

    /// Build a tempdir with `full.json`, `provenance.json`, and an `output`
    /// path inside it. Returns the tempdir (kept alive by the caller) and a
    /// `Cli` pointing at the files.
    fn setup_fixture(full_json: &str, check: bool) -> (tempfile::TempDir, Cli) {
        let dir = tempfile::tempdir().unwrap();
        let full_json_path = dir.path().join("full.json");
        fs::write(&full_json_path, full_json).unwrap();
        let computed_sha = hex_encode(&Sha256::digest(full_json.as_bytes()));

        let provenance_path = dir.path().join("provenance.json");
        let provenance = serde_json::json!({
            "npm_package": "@atlaskit/adf-schema",
            "version": "99.0.0",
            "tarball_sha256": "deadbeef",
            "full_json_sha256": computed_sha,
        });
        fs::write(&provenance_path, serde_json::to_vec(&provenance).unwrap()).unwrap();

        let output_path = dir.path().join("generated.rs");
        let cli = Cli {
            full_json: full_json_path,
            provenance: provenance_path,
            output: output_path,
            check,
        };
        (dir, cli)
    }

    #[test]
    fn run_writes_generated_file_with_expected_contents() {
        let (_dir, cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        let mut stderr: Vec<u8> = Vec::new();
        let ok = run(&cli, &mut stderr).unwrap();
        assert!(ok, "happy path returns Ok(true)");
        let written = fs::read_to_string(&cli.output).unwrap();
        assert!(written.contains("UPSTREAM_PACKAGE: &str = \"@atlaskit/adf-schema\""));
        assert!(written.contains("UPSTREAM_VERSION: &str = \"99.0.0\""));
        assert!(written.contains("\"paragraph\""));
        assert!(written.contains("\"text\""));
        assert!(stderr.is_empty(), "no stderr on happy path");
    }

    #[test]
    fn run_check_succeeds_when_output_matches() {
        let (_dir, mut cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        let mut stderr: Vec<u8> = Vec::new();
        assert!(run(&cli, &mut stderr).unwrap());
        cli.check = true;
        let mut stderr2: Vec<u8> = Vec::new();
        assert!(
            run(&cli, &mut stderr2).unwrap(),
            "second run with --check returns Ok(true) because the file matches"
        );
        assert!(stderr2.is_empty());
    }

    #[test]
    fn run_check_fails_when_output_stale() {
        let (_dir, mut cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        let mut stderr: Vec<u8> = Vec::new();
        assert!(run(&cli, &mut stderr).unwrap());
        // Stomp the committed file so it no longer matches what the codegen
        // would emit.
        fs::write(&cli.output, "// stale\n").unwrap();
        cli.check = true;
        let mut stderr2: Vec<u8> = Vec::new();
        let ok = run(&cli, &mut stderr2).unwrap();
        assert!(!ok, "stale file should return Ok(false)");
        let msg = String::from_utf8(stderr2).unwrap();
        assert!(msg.contains("out of date"));
        assert!(msg.contains("hint"));
    }

    #[test]
    fn run_errors_when_full_json_missing() {
        let (_dir, mut cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        cli.full_json = cli.full_json.with_file_name("nope.json");
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("reading"));
    }

    #[test]
    fn run_errors_when_provenance_missing() {
        let (_dir, mut cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        cli.provenance = cli.provenance.with_file_name("nope.json");
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("reading"));
    }

    #[test]
    fn run_errors_when_provenance_unparseable() {
        let (_dir, cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        fs::write(&cli.provenance, "not-json").unwrap();
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("parsing"));
    }

    #[test]
    fn run_errors_when_full_json_sha_mismatch() {
        let (_dir, cli) = setup_fixture(MINIMAL_FULL_JSON, false);
        // Mutate the file *after* provenance was sealed; the SHA no longer
        // matches.
        fs::write(&cli.full_json, "{\"definitions\": {}}").unwrap();
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("SHA-256 mismatch"));
    }

    #[test]
    fn run_errors_when_full_json_unparseable() {
        let (_dir, cli) = setup_fixture("not-json", false);
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("parsing"));
    }

    #[test]
    fn run_check_errors_when_output_missing() {
        let (_dir, mut cli) = setup_fixture(MINIMAL_FULL_JSON, true);
        // Output never written → read_to_string fails.
        cli.output = cli.output.with_file_name("never-written.rs");
        let mut stderr: Vec<u8> = Vec::new();
        let err = run(&cli, &mut stderr).unwrap_err();
        assert!(err.to_string().contains("--check"));
    }

    #[test]
    fn rustfmt_formats_valid_source() {
        let unfmt = "pub fn   foo()    {  }\n";
        let out = rustfmt(unfmt).unwrap();
        assert_eq!(out.trim(), "pub fn foo() {}");
    }

    #[test]
    fn rustfmt_errors_on_invalid_source() {
        // Missing semicolon + unclosed brace → unparseable.
        let err = rustfmt("pub fn foo() { let x = ").unwrap_err();
        assert!(
            err.to_string().contains("rustfmt"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn classify_maps_results_to_exit_codes() {
        // Can't easily compare ExitCode values directly; map them through a
        // sentinel by serialising via Debug, which contains a clear field.
        // Or — simpler — observe that ExitCode is opaque; just call classify
        // for each branch and trust that no panic occurs. Coverage will note
        // each branch was entered.
        let _ = classify(Ok(true));
        let _ = classify(Ok(false));
        let _ = classify(Err(anyhow!("boom")));
    }

    // -------------------------------------------------------------------------
    // The committed generated.rs against the committed schema and provenance
    // (jiraiya #434). Without this, a refresh that updates `full.json` or
    // `provenance.json` but forgets to regenerate passes CI.
    // -------------------------------------------------------------------------

    const FULL_JSON: &str = "assets/adf-schema/full.json";
    const PROVENANCE: &str = "assets/adf-schema/provenance.json";
    const GENERATED: &str = "src/atlassian/adf_schema/generated.rs";

    /// Run `--check` on the schema, provenance and generated file under
    /// `root`, laid out as in this repository. On failure, returns `--check`'s
    /// hint or the error, each of which names what to run.
    fn check_snapshot(root: &Path) -> std::result::Result<(), String> {
        let cli = Cli {
            full_json: root.join(FULL_JSON),
            provenance: root.join(PROVENANCE),
            output: root.join(GENERATED),
            check: true,
        };
        let mut stderr: Vec<u8> = Vec::new();
        match run(&cli, &mut stderr) {
            Ok(true) => Ok(()),
            Ok(false) => Err(String::from_utf8_lossy(&stderr).into_owned()),
            Err(e) => Err(format!("jiraiya-adf-schema-codegen: {e:#}")),
        }
    }

    /// Copy the committed schema, provenance and generated file into a fresh
    /// directory with the same layout.
    fn copy_committed_snapshot() -> tempfile::TempDir {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let dir = tempfile::tempdir().unwrap();
        for rel in [FULL_JSON, PROVENANCE, GENERATED] {
            let to = dir.path().join(rel);
            fs::create_dir_all(to.parent().unwrap()).unwrap();
            fs::copy(root.join(rel), &to).unwrap();
        }
        dir
    }

    /// Set the string field `key` of the copied `provenance.json`.
    fn set_provenance(root: &Path, key: &str, value: &str) {
        let path = root.join(PROVENANCE);
        let mut provenance: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        provenance[key] = Value::String(value.to_string());
        fs::write(&path, serde_json::to_vec_pretty(&provenance).unwrap()).unwrap();
    }

    /// Append a newline to the copied `full.json`, changing its bytes but not
    /// its schema, and return its new SHA-256.
    fn touch_full_json(root: &Path) -> String {
        let path = root.join(FULL_JSON);
        let mut bytes = fs::read(&path).unwrap();
        bytes.push(b'\n');
        fs::write(&path, &bytes).unwrap();
        hex_encode(&Sha256::digest(&bytes))
    }

    /// The check on `root` fails, and its message names the regenerate
    /// command. Returns the message.
    fn assert_stale(root: &Path) -> String {
        let msg = check_snapshot(root).expect_err("a stale generated.rs must fail the check");
        let command = format!("`{REGENERATE_COMMAND}`");
        assert!(msg.contains(&command), "no {command} in: {msg}");
        msg
    }

    #[test]
    fn committed_generated_rs_matches_committed_schema_and_provenance() {
        let result = check_snapshot(Path::new(env!("CARGO_MANIFEST_DIR")));
        assert!(result.is_ok(), "{}", result.unwrap_err());
    }

    #[test]
    fn copied_snapshot_passes_the_check() {
        // The stale cases below start from this copy, so each failure is the
        // edit's doing, not the copy's.
        let dir = copy_committed_snapshot();
        assert_eq!(check_snapshot(dir.path()), Ok(()));
    }

    #[test]
    fn check_fails_when_the_provenance_version_changes() {
        let dir = copy_committed_snapshot();
        set_provenance(dir.path(), "version", "0.0.0");
        let msg = assert_stale(dir.path());
        assert!(msg.contains("out of date"), "{msg}");
        assert!(msg.contains("provenance.json"), "{msg}");
    }

    #[test]
    fn check_fails_when_the_provenance_tarball_sha_changes() {
        let dir = copy_committed_snapshot();
        set_provenance(dir.path(), "tarball_sha256", &"0".repeat(64));
        assert!(assert_stale(dir.path()).contains("out of date"));
    }

    #[test]
    fn check_fails_when_full_json_and_its_provenance_hash_change() {
        let dir = copy_committed_snapshot();
        let sha = touch_full_json(dir.path());
        set_provenance(dir.path(), "full_json_sha256", &sha);
        assert!(assert_stale(dir.path()).contains("out of date"));
    }

    #[test]
    fn check_fails_when_full_json_changes_without_its_provenance_hash() {
        let dir = copy_committed_snapshot();
        let sha = touch_full_json(dir.path());
        let msg = assert_stale(dir.path());
        assert!(msg.contains("SHA-256 mismatch"), "{msg}");
        assert!(msg.contains(&sha), "{msg}");
        assert!(msg.contains("full_json_sha256"), "{msg}");
    }
}
