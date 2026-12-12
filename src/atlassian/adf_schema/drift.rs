//! Drift detection between the local `CONTENT_ENTRIES` snapshot and
//! upstream `@atlaskit/adf-schema`.
//!
//! Issue [#731]: a scheduled CI job downloads the latest upstream tarball,
//! parses `dist/json-schema/v1/full.json` into a per-parent allowed-children
//! map, and diffs it against the locally-encoded snapshot. The output is
//! consumed by `bin/jiraiya-adf-schema-drift` and the `.github/workflows/
//! jiraiya-adf-schema-drift.yml` workflow.
//!
//! jiraiya #427: the report also hashes the upstream `full.json` and
//! compares it with the vendored `assets/adf-schema/full.json` (whose SHA-256
//! `provenance.json` records), so a version-only bump is told apart from a
//! schema-content change. When the content changed, the two JSON schemas are
//! diffed per definition for attribute and allowed-mark constraints.
//!
//! The parser is intentionally narrow: it understands only the subset of
//! JSON-schema patterns the upstream artefact actually uses (`anyOf` of
//! `$ref` items, with optional alias definitions whose own subtree contains
//! more refs). Any layout change upstream surfaces as a structured error or
//! visible drift, not as a silent empty diff.
//!
//! [#731]: https://github.com/rust-works/omni-dev/issues/731

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::io::Read;

use anyhow::{anyhow, Context, Result};
use serde::Serialize;
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};

use super::generated::UPSTREAM_FULL_JSON_SHA256;
use super::{local_schema_map, SCHEMA_VERSION, UPSTREAM_TARBALL_SHA256};

/// npm registry endpoint that resolves the `latest` dist-tag for the package.
const NPM_LATEST_URL: &str = "https://registry.npmjs.org/@atlaskit/adf-schema/latest";

/// Optional env-var override for `NPM_LATEST_URL`.
///
/// Honoured by [`fetch_latest_drift_report`]. Used by integration tests to
/// point the binary at a `wiremock` server, and available as an operational
/// knob for teams running an npm mirror.
pub const NPM_LATEST_URL_ENV: &str = "JIRAIYA_ADF_SCHEMA_LATEST_URL";

/// Per-parent drift: children that upstream now lists but the local snapshot
/// does not (`added_children`), and children the local snapshot lists but
/// upstream no longer does (`removed_children`).
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ParentDrift {
    /// Children listed by upstream that the local snapshot does not list.
    pub added_children: BTreeSet<String>,
    /// Children listed by the local snapshot that upstream no longer lists.
    pub removed_children: BTreeSet<String>,
}

/// One attribute's constraint before and after: `None` on a side means the
/// attribute is absent there.
///
/// A constraint is `{"required": <bool>, "schema": <JSON schema>}`, or an
/// array of those when the attribute appears with different constraints in
/// several `anyOf` variants of the definition's `attrs`.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ValueChange {
    /// The constraint in the vendored `full.json`.
    pub before: Option<Value>,
    /// The constraint in the upstream `full.json`.
    pub after: Option<Value>,
}

/// Allowed-mark drift for one definition: mark definitions (`link_mark`, …)
/// referenced from its `marks` property.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct MarkDrift {
    /// Marks upstream allows that the vendored schema does not.
    pub added_marks: BTreeSet<String>,
    /// Marks the vendored schema allows that upstream no longer does.
    pub removed_marks: BTreeSet<String>,
}

/// Per-definition differences between the vendored and the upstream
/// `full.json`, keyed by definition name (`heading_node`, `link_mark`, …).
///
/// Every definition whose JSON differs shows up at least once: under
/// `attrs` or `marks` for those constraints, and under
/// `other_changed_definitions` for anything else (content, `required`,
/// `additionalProperties`, …) or for a change neither view captures.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct ConstraintDrift {
    /// Definitions upstream has that the vendored schema does not.
    pub added_definitions: BTreeSet<String>,
    /// Definitions the vendored schema has that upstream no longer does.
    pub removed_definitions: BTreeSet<String>,
    /// Attribute changes, by definition and then by attribute name.
    pub attrs: BTreeMap<String, BTreeMap<String, ValueChange>>,
    /// Allowed-mark changes, by definition.
    pub marks: BTreeMap<String, MarkDrift>,
    /// Definitions that changed outside attribute schemas and allowed marks.
    pub other_changed_definitions: BTreeSet<String>,
}

impl ConstraintDrift {
    /// True iff no definition-level difference was found.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added_definitions.is_empty()
            && self.removed_definitions.is_empty()
            && self.attrs.is_empty()
            && self.marks.is_empty()
            && self.other_changed_definitions.is_empty()
    }
}

/// Result of a drift comparison between upstream and the locally-encoded
/// schema.
///
/// `version_changed` is true if the upstream npm version differs from the
/// version embedded in [`SCHEMA_VERSION`] (after stripping the
/// `-YYYY-MM-DD` transcription-date suffix). `schema_content_changed` is true
/// if the upstream `full.json` bytes differ from the vendored copy's.
/// `per_parent` lists only parents that have content-model drift; parents in
/// sync are omitted to keep the rendered report tight.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DriftReport {
    /// `version` field from the latest upstream `package.json` (npm).
    pub upstream_version: String,
    /// SHA-256 of the upstream tarball bytes we downloaded.
    pub upstream_tarball_sha256: String,
    /// SHA-256 of the upstream `full.json` bytes.
    pub upstream_full_json_sha256: String,
    /// Local `SCHEMA_VERSION` (npm version + transcription date).
    pub local_version: String,
    /// Local `UPSTREAM_TARBALL_SHA256`.
    pub local_tarball_sha256: String,
    /// SHA-256 of the vendored `full.json` bytes (`provenance.json`'s
    /// `full_json_sha256`).
    pub local_full_json_sha256: String,
    /// True iff `upstream_version` differs from the npm-version prefix of
    /// `local_version`.
    pub version_changed: bool,
    /// True iff `upstream_full_json_sha256` differs from
    /// `local_full_json_sha256`.
    pub schema_content_changed: bool,
    /// Attribute, mark and other definition changes between the vendored and
    /// the upstream `full.json`. Empty when the content is unchanged.
    pub constraints: ConstraintDrift,
    /// Parents present on both sides whose allowed-children sets differ.
    /// Parents fully in sync are omitted.
    pub per_parent: BTreeMap<String, ParentDrift>,
    /// Parents listed by upstream that the local snapshot does not have.
    pub added_parents: BTreeSet<String>,
    /// Parents listed by the local snapshot that upstream no longer has.
    pub removed_parents: BTreeSet<String>,
}

impl DriftReport {
    /// True iff any per-parent diff or any added/removed parent was found.
    #[must_use]
    pub fn has_content_drift(&self) -> bool {
        !self.per_parent.is_empty()
            || !self.added_parents.is_empty()
            || !self.removed_parents.is_empty()
    }

    /// True iff any attribute, mark or other definition change was found
    /// between the vendored and the upstream `full.json`.
    #[must_use]
    pub fn has_constraint_drift(&self) -> bool {
        !self.constraints.is_empty()
    }

    /// True iff the upstream schema content changed OR any content-model
    /// drift was found. The CI workflow uses this to decide whether to open
    /// or update a tracking issue.
    ///
    /// A version-only bump (byte-identical `full.json`) is not drift: no
    /// schema rule changed, so only the provenance is out of date.
    #[must_use]
    pub fn has_any_drift(&self) -> bool {
        self.schema_content_changed || self.has_content_drift()
    }

    /// Render a markdown body suitable for `gh issue create --body-file`.
    ///
    /// Capped at [`MAX_MARKDOWN_CHARS`], under GitHub's limit for an issue or
    /// comment body; [`Self::render_json`] is never truncated.
    #[must_use]
    pub fn render_markdown(&self) -> String {
        cap_markdown(self.render_full_markdown(), MAX_MARKDOWN_CHARS)
    }

    /// The markdown report before [`cap_markdown`].
    fn render_full_markdown(&self) -> String {
        let mut out = String::new();
        out.push_str("# ADF schema drift report\n\n");

        out.push_str("## Summary\n\n");
        if self.schema_content_changed {
            out.push_str(
                "**Schema content changed.** The upstream `full.json` differs from the \
                 vendored copy; the differences found are listed below.\n\n",
            );
        } else if self.version_changed {
            out.push_str(&format!(
                "**Version-only change: schema content unchanged.** Upstream `{}` ships a \
                 `full.json` byte-identical to the vendored copy, so no schema rule changed. \
                 Only the provenance (`provenance.json`, the generated constants, \
                 `SCHEMA_VERSION` and `UPSTREAM_TARBALL_SHA256`) is out of date.\n\n",
                self.upstream_version
            ));
        } else {
            out.push_str(
                "**No change.** The upstream version and `full.json` match the vendored \
                 snapshot.\n\n",
            );
        }

        out.push_str("## Version\n\n");
        out.push_str(&format!(
            "- Upstream `@atlaskit/adf-schema`: `{}`\n",
            self.upstream_version
        ));
        out.push_str(&format!(
            "- Upstream tarball SHA-256: `{}`\n",
            self.upstream_tarball_sha256
        ));
        out.push_str(&format!(
            "- Local `SCHEMA_VERSION`: `{}`\n",
            self.local_version
        ));
        out.push_str(&format!(
            "- Local `UPSTREAM_TARBALL_SHA256`: `{}`\n",
            self.local_tarball_sha256
        ));
        out.push_str(&format!(
            "- Upstream `full.json` SHA-256: `{}`\n",
            self.upstream_full_json_sha256
        ));
        out.push_str(&format!(
            "- Vendored `full.json` SHA-256 (`provenance.json`): `{}`\n",
            self.local_full_json_sha256
        ));
        out.push_str(&format!(
            "- Version changed: **{}**\n",
            self.version_changed
        ));
        out.push_str(&format!(
            "- Schema content changed: **{}**\n\n",
            self.schema_content_changed
        ));

        out.push_str("## Content-model drift\n\n");
        if !self.has_content_drift() {
            out.push_str(
                "No content-model changes detected (parent/child atoms against \
                 `CONTENT_ENTRIES`).\n\n",
            );
        } else {
            if !self.added_parents.is_empty() {
                out.push_str("### New parents (upstream only)\n\n");
                for p in &self.added_parents {
                    out.push_str(&format!("- `{p}`\n"));
                }
                out.push('\n');
            }
            if !self.removed_parents.is_empty() {
                out.push_str("### Removed parents (local only)\n\n");
                for p in &self.removed_parents {
                    out.push_str(&format!("- `{p}`\n"));
                }
                out.push('\n');
            }
            if !self.per_parent.is_empty() {
                out.push_str("### Per-parent diffs\n\n");
                for (parent, drift) in &self.per_parent {
                    out.push_str(&format!("#### `{parent}`\n\n"));
                    if !drift.added_children.is_empty() {
                        out.push_str("Added children (upstream only):\n");
                        for c in &drift.added_children {
                            out.push_str(&format!("- `{c}`\n"));
                        }
                        out.push('\n');
                    }
                    if !drift.removed_children.is_empty() {
                        out.push_str("Removed children (local only):\n");
                        for c in &drift.removed_children {
                            out.push_str(&format!("- `{c}`\n"));
                        }
                        out.push('\n');
                    }
                }
            }
        }

        out.push_str("## Attribute and mark constraints\n\n");
        if !self.schema_content_changed {
            out.push_str(
                "Not compared: the upstream `full.json` is identical to the vendored copy.\n\n",
            );
        } else if !self.has_constraint_drift() {
            out.push_str(
                "No definition-level differences found: the change is outside \
                 `definitions` or only in formatting. Diff the JSON to confirm.\n\n",
            );
        } else {
            render_constraint_drift(&self.constraints, &mut out);
        }

        out.push_str("---\n");
        out.push_str(
            "_Generated by the `jiraiya-adf-schema-drift` job. To refresh the snapshot, \
             follow `assets/adf-schema/README.md`: refresh the vendored JSON and provenance, \
             regenerate `src/atlassian/adf_schema/generated.rs` with `jiraiya-adf-schema-codegen`, \
             and update `SCHEMA_VERSION` and `UPSTREAM_TARBALL_SHA256` in \
             `src/atlassian/adf_schema.rs` together. Review `CONTENT_ENTRIES` if content \
             models changed, and `src/atlassian/adf_attr_schema.rs` and \
             `src/atlassian/adf_mark_schema.rs` if attribute or mark constraints changed._\n",
        );
        out
    }

    /// Render the same report as a JSON object, for machine-readable CI use.
    #[must_use]
    pub fn render_json(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Longest markdown report [`DriftReport::render_markdown`] returns, in
/// characters. GitHub rejects issue and comment bodies over 65,536.
pub const MAX_MARKDOWN_CHARS: usize = 60_000;

/// Appended to a report [`cap_markdown`] shortened.
const TRUNCATION_NOTE: &str = "\n---\n_Report truncated to fit a GitHub issue body. Run \
     `cargo run --features dev-tools --bin jiraiya-adf-schema-drift -- --format both` \
     for the full report; \
     `drift-report.json` is never truncated._\n";

/// Cut `md` at a line boundary so that, with [`TRUNCATION_NOTE`] appended,
/// it is at most `max_chars` characters. Shorter input is returned as is.
fn cap_markdown(md: String, max_chars: usize) -> String {
    if md.chars().count() <= max_chars {
        return md;
    }
    let budget = max_chars.saturating_sub(TRUNCATION_NOTE.chars().count());
    let mut out = String::new();
    let mut used = 0;
    for line in md.split_inclusive('\n') {
        let len = line.chars().count();
        if used + len > budget {
            break;
        }
        out.push_str(line);
        used += len;
    }
    out.push_str(TRUNCATION_NOTE);
    out
}

/// Fetch the latest upstream tarball and compute its drift report.
///
/// The report compares the upstream `full.json` with the locally-encoded
/// schema and with `vendored_full_json`, the bytes of
/// `assets/adf-schema/full.json`.
///
/// Fails before fetching if `vendored_full_json` does not hash to the SHA-256
/// `provenance.json` records (see [`verify_vendored_full_json`]).
///
/// Honours the [`NPM_LATEST_URL_ENV`] environment variable as an override
/// for the registry URL — useful for integration tests and for teams behind
/// an npm mirror.
pub async fn fetch_latest_drift_report(vendored_full_json: &[u8]) -> Result<DriftReport> {
    verify_vendored_full_json(vendored_full_json)?;
    let url = std::env::var(NPM_LATEST_URL_ENV).unwrap_or_else(|_| NPM_LATEST_URL.to_string());
    fetch_drift_report_from_url(&url, vendored_full_json).await
}

/// Check that `vendored_full_json` is the `full.json` `provenance.json` describes.
///
/// The SHA-256 is compared with the generated `UPSTREAM_FULL_JSON_SHA256`, so
/// the attribute and mark comparison runs against the snapshot jiraiya was
/// actually refreshed from.
pub fn verify_vendored_full_json(vendored_full_json: &[u8]) -> Result<()> {
    let sha = hex_encode(&Sha256::digest(vendored_full_json));
    if sha != UPSTREAM_FULL_JSON_SHA256 {
        return Err(anyhow!(
            "vendored assets/adf-schema/full.json has SHA-256 {sha}, but provenance.json \
             records {UPSTREAM_FULL_JSON_SHA256}; refresh them together \
             (assets/adf-schema/README.md)"
        ));
    }
    Ok(())
}

/// Variant of [`fetch_latest_drift_report`] that takes a configurable
/// `latest`-dist-tag URL and skips the provenance check. Tests use this with
/// a `wiremock` server; production always uses [`NPM_LATEST_URL`].
async fn fetch_drift_report_from_url(
    latest_url: &str,
    vendored_full_json: &[u8],
) -> Result<DriftReport> {
    let client = reqwest::Client::builder()
        .user_agent(concat!(
            "jiraiya-adf-schema-drift/",
            env!("CARGO_PKG_VERSION")
        ))
        .build()
        .context("building HTTP client")?;

    let meta: Value = client
        .get(latest_url)
        .send()
        .await
        .context("fetching npm registry latest dist-tag")?
        .error_for_status()
        .context("npm registry returned a non-2xx status for latest dist-tag")?
        .json()
        .await
        .context("parsing npm latest dist-tag JSON")?;

    let upstream_version = meta
        .get("version")
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("npm latest dist-tag JSON has no `version` field"))?
        .to_string();
    let tarball_url = meta
        .get("dist")
        .and_then(|d| d.get("tarball"))
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("npm latest dist-tag JSON has no `dist.tarball` field"))?
        .to_string();

    let tarball_bytes = client
        .get(&tarball_url)
        .send()
        .await
        .with_context(|| format!("fetching tarball {tarball_url}"))?
        .error_for_status()
        .with_context(|| format!("npm tarball {tarball_url} returned a non-2xx status"))?
        .bytes()
        .await
        .context("reading tarball bytes")?;

    let upstream_sha = hex_encode(&Sha256::digest(&tarball_bytes));
    let full_json = extract_full_json_from_tarball(&tarball_bytes)
        .context("extracting dist/json-schema/v1/full.json from tarball")?;

    diff_against_upstream_json_schema(
        &full_json,
        vendored_full_json,
        &upstream_version,
        &upstream_sha,
    )
}

/// Parse the upstream `full.json` bytes and diff them against the local snapshot.
///
/// Content models are compared with `CONTENT_ENTRIES`; the content hash and
/// the attribute and mark constraints with `vendored_full_json`.
pub fn diff_against_upstream_json_schema(
    upstream_full_json: &[u8],
    vendored_full_json: &[u8],
    upstream_version: &str,
    upstream_sha256: &str,
) -> Result<DriftReport> {
    let full: Value =
        serde_json::from_slice(upstream_full_json).context("parsing upstream full.json")?;
    let vendored: Value =
        serde_json::from_slice(vendored_full_json).context("parsing vendored full.json")?;
    let upstream = parse_upstream_full_json(&full)?;
    let constraints = diff_constraints(&vendored, &full)?;
    let upstream_full_json_sha256 = hex_encode(&Sha256::digest(upstream_full_json));
    let local_full_json_sha256 = hex_encode(&Sha256::digest(vendored_full_json));
    let schema_content_changed = upstream_full_json_sha256 != local_full_json_sha256;
    let local = local_schema_map();

    let local_version_npm = strip_transcription_date(SCHEMA_VERSION);
    let version_changed = upstream_version != local_version_npm;

    let upstream_parents: BTreeSet<&str> = upstream.keys().map(String::as_str).collect();
    let local_parents: BTreeSet<&str> = local.keys().copied().collect();

    let added_parents: BTreeSet<String> = upstream_parents
        .difference(&local_parents)
        .map(|s| (*s).to_string())
        .collect();
    let removed_parents: BTreeSet<String> = local_parents
        .difference(&upstream_parents)
        .map(|s| (*s).to_string())
        .collect();

    let mut per_parent: BTreeMap<String, ParentDrift> = BTreeMap::new();
    for parent in upstream_parents.intersection(&local_parents).copied() {
        let upstream_children: &BTreeSet<String> = upstream
            .get(parent)
            .ok_or_else(|| anyhow!("internal: parent `{parent}` missing from upstream map"))?;
        let local_children: &BTreeSet<&'static str> = local
            .get(parent)
            .ok_or_else(|| anyhow!("internal: parent `{parent}` missing from local map"))?;
        let added_children: BTreeSet<String> = upstream_children
            .iter()
            .filter(|c| !local_children.contains(c.as_str()))
            .cloned()
            .collect();
        let removed_children: BTreeSet<String> = local_children
            .iter()
            .filter(|c| !upstream_children.contains(**c))
            .map(|s| (*s).to_string())
            .collect();
        if !added_children.is_empty() || !removed_children.is_empty() {
            per_parent.insert(
                parent.to_string(),
                ParentDrift {
                    added_children,
                    removed_children,
                },
            );
        }
    }

    Ok(DriftReport {
        upstream_version: upstream_version.to_string(),
        upstream_tarball_sha256: upstream_sha256.to_string(),
        upstream_full_json_sha256,
        local_version: SCHEMA_VERSION.to_string(),
        local_tarball_sha256: UPSTREAM_TARBALL_SHA256.to_string(),
        local_full_json_sha256,
        version_changed,
        schema_content_changed,
        constraints,
        per_parent,
        added_parents,
        removed_parents,
    })
}

// -----------------------------------------------------------------------------
// Attribute and mark constraint diff
// -----------------------------------------------------------------------------

/// Diff two `full.json` schemas definition by definition: attribute
/// constraints, allowed marks, added/removed definitions, and any other
/// change.
pub fn diff_constraints(vendored: &Value, upstream: &Value) -> Result<ConstraintDrift> {
    let before = definitions_of(vendored)?;
    let after = definitions_of(upstream)?;
    let mut drift = ConstraintDrift {
        added_definitions: after
            .keys()
            .filter(|k| !before.contains_key(*k))
            .cloned()
            .collect(),
        removed_definitions: before
            .keys()
            .filter(|k| !after.contains_key(*k))
            .cloned()
            .collect(),
        ..ConstraintDrift::default()
    };

    for (name, new_def) in after {
        let Some(old_def) = before.get(name) else {
            continue;
        };
        if old_def == new_def {
            continue;
        }

        let old_attrs = attr_constraints(old_def);
        let new_attrs = attr_constraints(new_def);
        let mut attr_changes = BTreeMap::new();
        for attr in old_attrs.keys().chain(new_attrs.keys()) {
            let change = ValueChange {
                before: old_attrs.get(attr).cloned(),
                after: new_attrs.get(attr).cloned(),
            };
            if change.before != change.after {
                attr_changes.insert(attr.clone(), change);
            }
        }
        if !attr_changes.is_empty() {
            drift.attrs.insert(name.clone(), attr_changes);
        }

        let old_marks = allowed_marks(old_def);
        let new_marks = allowed_marks(new_def);
        let marks = MarkDrift {
            added_marks: new_marks.difference(&old_marks).cloned().collect(),
            removed_marks: old_marks.difference(&new_marks).cloned().collect(),
        };
        if marks != MarkDrift::default() {
            drift.marks.insert(name.clone(), marks);
        }

        // A definition whose JSON differs but whose attribute and mark
        // views do not (a duplicated mark ref, an attribute dropped from one
        // of two identical variants, ...) is still reported.
        let explained = drift.attrs.contains_key(name) || drift.marks.contains_key(name);
        if !explained || residual(old_def) != residual(new_def) {
            drift.other_changed_definitions.insert(name.clone());
        }
    }
    Ok(drift)
}

/// The `definitions` object of a `full.json` schema.
fn definitions_of(full: &Value) -> Result<&Map<String, Value>> {
    full.get("definitions")
        .and_then(Value::as_object)
        .ok_or_else(|| anyhow!("upstream JSON has no `definitions` object"))
}

/// Per-attribute constraints of a definition, from every `properties.attrs`
/// on it (see [`ValueChange`] for the shape).
fn attr_constraints(def: &Value) -> BTreeMap<String, Value> {
    let mut subtrees = Vec::new();
    find_property_subtrees(def, "attrs", &mut subtrees);
    let mut variants: BTreeMap<String, Vec<Value>> = BTreeMap::new();
    for subtree in subtrees {
        collect_attr_variants(subtree, &mut variants);
    }
    variants
        .into_iter()
        .map(|(name, mut constraints)| {
            let constraint = if constraints.len() == 1 {
                constraints.remove(0)
            } else {
                // Variant order carries no meaning; sort so a reordered
                // `anyOf` is not reported as a change.
                constraints.sort_by_cached_key(Value::to_string);
                Value::Array(constraints)
            };
            (name, constraint)
        })
        .collect()
}

/// Record each attribute of every object variant under an `attrs` schema
/// (the object itself, or the members of its `allOf`/`anyOf`/`oneOf`),
/// keeping each distinct constraint once.
fn collect_attr_variants(attrs: &Value, out: &mut BTreeMap<String, Vec<Value>>) {
    let Value::Object(obj) = attrs else { return };
    if let Some(Value::Object(props)) = obj.get("properties") {
        let required: BTreeSet<&str> = obj
            .get("required")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .collect();
        for (name, schema) in props {
            let constraint = serde_json::json!({
                "required": required.contains(name.as_str()),
                "schema": schema,
            });
            let seen = out.entry(name.clone()).or_default();
            if !seen.contains(&constraint) {
                seen.push(constraint);
            }
        }
    }
    for key in ["allOf", "anyOf", "oneOf"] {
        if let Some(Value::Array(arr)) = obj.get(key) {
            for item in arr {
                collect_attr_variants(item, out);
            }
        }
    }
}

/// The mark definitions a definition's `marks` property references: every
/// string `$ref` under it, named without the `#/definitions/` prefix. These
/// are exactly the refs [`residual`] strips.
fn allowed_marks(def: &Value) -> BTreeSet<String> {
    fn collect(v: &Value, out: &mut BTreeSet<String>) {
        match v {
            Value::Object(obj) => {
                if let Some(Value::String(r)) = obj.get("$ref") {
                    out.insert(r.strip_prefix("#/definitions/").unwrap_or(r).to_string());
                }
                obj.values().for_each(|x| collect(x, out));
            }
            Value::Array(arr) => arr.iter().for_each(|x| collect(x, out)),
            _ => {}
        }
    }
    let mut subtrees = Vec::new();
    find_property_subtrees(def, "marks", &mut subtrees);
    let mut marks = BTreeSet::new();
    for subtree in subtrees {
        collect(subtree, &mut marks);
    }
    marks
}

/// A definition with what [`attr_constraints`] and [`allowed_marks`] compare
/// taken out: attribute schemas and `required` lists, and mark `$ref`s.
/// Anything still different between two definitions is an "other" change.
fn residual(def: &Value) -> Value {
    fn strip_definition(v: &mut Value) {
        let Value::Object(obj) = v else { return };
        if let Some(Value::Object(props)) = obj.get_mut("properties") {
            if let Some(attrs) = props.get_mut("attrs") {
                strip_attr_variants(attrs);
            }
            if let Some(marks) = props.get_mut("marks") {
                strip_refs(marks);
            }
        }
        for key in ["allOf", "anyOf", "oneOf"] {
            if let Some(Value::Array(arr)) = obj.get_mut(key) {
                arr.iter_mut().for_each(strip_definition);
            }
        }
    }
    fn strip_attr_variants(v: &mut Value) {
        let Value::Object(obj) = v else { return };
        if obj.remove("properties").is_some() {
            obj.remove("required");
        }
        for key in ["allOf", "anyOf", "oneOf"] {
            if let Some(Value::Array(arr)) = obj.get_mut(key) {
                arr.iter_mut().for_each(strip_attr_variants);
            }
        }
    }
    fn is_string_ref(v: Option<&Value>) -> bool {
        matches!(v, Some(Value::String(_)))
    }
    fn strip_refs(v: &mut Value) {
        match v {
            Value::Object(obj) => {
                if is_string_ref(obj.get("$ref")) {
                    obj.remove("$ref");
                }
                obj.values_mut().for_each(strip_refs);
            }
            Value::Array(arr) => {
                arr.retain(
                    |item| !matches!(item, Value::Object(o) if o.len() == 1 && is_string_ref(o.get("$ref"))),
                );
                arr.iter_mut().for_each(strip_refs);
            }
            _ => {}
        }
    }
    let mut out = def.clone();
    strip_definition(&mut out);
    out
}

/// Append the markdown for a non-empty [`ConstraintDrift`].
fn render_constraint_drift(drift: &ConstraintDrift, out: &mut String) {
    if !drift.added_definitions.is_empty() {
        out.push_str("### New definitions (upstream only)\n\n");
        for d in &drift.added_definitions {
            out.push_str(&format!("- `{d}`\n"));
        }
        out.push('\n');
    }
    if !drift.removed_definitions.is_empty() {
        out.push_str("### Removed definitions (vendored only)\n\n");
        for d in &drift.removed_definitions {
            out.push_str(&format!("- `{d}`\n"));
        }
        out.push('\n');
    }
    if !drift.attrs.is_empty() {
        out.push_str("### Attribute changes\n\n");
        for (def, changes) in &drift.attrs {
            out.push_str(&format!("#### `{def}`\n\n"));
            for (attr, change) in changes {
                let line = match (&change.before, &change.after) {
                    (Some(before), Some(after)) => format!(
                        "- Changed `{attr}`: {} → {}\n",
                        describe_attr(before),
                        describe_attr(after)
                    ),
                    (Some(before), None) => {
                        format!("- Removed `{attr}`: {}\n", describe_attr(before))
                    }
                    (None, after) => format!(
                        "- Added `{attr}`: {}\n",
                        describe_attr(after.as_ref().unwrap_or(&Value::Null))
                    ),
                };
                out.push_str(&line);
            }
            out.push('\n');
        }
    }
    if !drift.marks.is_empty() {
        out.push_str("### Allowed-mark changes\n\n");
        for (def, marks) in &drift.marks {
            out.push_str(&format!("#### `{def}`\n\n"));
            for m in &marks.added_marks {
                out.push_str(&format!("- Added `{m}`\n"));
            }
            for m in &marks.removed_marks {
                out.push_str(&format!("- Removed `{m}`\n"));
            }
            out.push('\n');
        }
    }
    if !drift.other_changed_definitions.is_empty() {
        out.push_str(
            "### Other changes\n\nThese definitions also changed outside attribute schemas \
             and allowed marks (content, `required`, `additionalProperties`, …). Review \
             their JSON:\n\n",
        );
        for d in &drift.other_changed_definitions {
            out.push_str(&format!("- `{d}`\n"));
        }
        out.push('\n');
    }
}

/// `required `{schema}`` / `optional `{schema}``, or the variants array.
fn describe_attr(constraint: &Value) -> String {
    if constraint.is_array() {
        return format!("variants `{constraint}`");
    }
    let presence = if constraint["required"] == true {
        "required"
    } else {
        "optional"
    };
    format!("{presence} `{}`", constraint["schema"])
}

// -----------------------------------------------------------------------------
// JSON-schema parsing
// -----------------------------------------------------------------------------

/// Parse `full.json`'s `definitions` into a per-parent allowed-children map.
///
/// The shape we accept:
///
/// - A "bare-type" definition has `properties.type.const` (or `enum`)
///   directly readable, e.g. `paragraph_node` → bare type `paragraph`.
/// - A "marks-overlay" definition uses `allOf [base_ref, marks_extension]`
///   to add a marks shape to an existing node (e.g.
///   `formatted_text_inline_node` overlays marks on `text_node`). It
///   inherits its base's bare type via a fixed-point pass.
/// - Allowed children are the bare types reachable from any
///   `properties.content` subtree (including ones nested under `allOf` to
///   handle defs like `mediaSingle_caption_node`), with alias definitions
///   flattened transitively.
///
/// Exposed `pub` so the `jiraiya-adf-schema-codegen` binary (issue #732) can parse
/// the vendored `assets/adf-schema/full.json` without copy-pasting this
/// logic.
pub fn parse_upstream_full_json(full: &Value) -> Result<BTreeMap<String, BTreeSet<String>>> {
    let definitions = definitions_of(full)?;

    // Pass 1: direct bare types (anything with `properties.type.const|enum`
    // readable without crossing a `$ref`).
    let mut def_to_bare: BTreeMap<String, Option<String>> = BTreeMap::new();
    for (name, def) in definitions {
        def_to_bare.insert(name.clone(), find_bare_type(def));
    }

    // Pass 2: fixed-point inheritance. `allOf [{$ref: X}, ...]` inherits
    // X's bare type, when X has one. Repeat until no change so chains of
    // length >1 (`A inherits from B inherits from C`) converge.
    loop {
        let mut changed = false;
        for (name, def) in definitions {
            if def_to_bare
                .get(name)
                .is_some_and(std::option::Option::is_some)
            {
                continue;
            }
            if let Some(inherited) = inherited_bare_type_via_allof(def, &def_to_bare) {
                def_to_bare.insert(name.clone(), Some(inherited));
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }

    let mut result: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (name, def) in definitions {
        let Some(Some(bare)) = def_to_bare.get(name) else {
            continue;
        };
        let children = definition_content_children(name, def, definitions, &def_to_bare);
        if !children.is_empty() {
            result.entry(bare.clone()).or_default().extend(children);
        }
    }

    Ok(result)
}

/// Look for an inherited bare type via an `allOf` whose items include a
/// `$ref` to a definition whose own bare type is known.
///
/// Only `allOf` is followed: it represents "I am all of these"
/// (`base + extension`), so the base's identity is the natural inheritance
/// path. `anyOf` / `oneOf` are unions of options, NOT inheritance — collapsing
/// them to a single bare type would silently drop the other options' types.
fn inherited_bare_type_via_allof(
    def: &Value,
    def_to_bare: &BTreeMap<String, Option<String>>,
) -> Option<String> {
    let Value::Object(obj) = def else { return None };
    let Some(Value::Array(arr)) = obj.get("allOf") else {
        return None;
    };
    for item in arr {
        let Some(s) = item.get("$ref").and_then(Value::as_str) else {
            continue;
        };
        let Some(target) = s.strip_prefix("#/definitions/") else {
            continue;
        };
        if let Some(Some(bare)) = def_to_bare.get(target) {
            return Some(bare.clone());
        }
    }
    None
}

/// Find the bare node type for a definition, if it has one.
///
/// Looks at `properties.type.const` and `properties.type.enum[0]`, recursing
/// through `allOf` / `anyOf` / `oneOf` arrays.
fn find_bare_type(def: &Value) -> Option<String> {
    fn walk(v: &Value) -> Option<String> {
        let Value::Object(obj) = v else { return None };
        if let Some(Value::Object(props)) = obj.get("properties") {
            if let Some(Value::Object(t)) = props.get("type") {
                if let Some(Value::String(s)) = t.get("const") {
                    return Some(s.clone());
                }
                if let Some(Value::Array(arr)) = t.get("enum") {
                    if let Some(Value::String(s)) = arr.first() {
                        return Some(s.clone());
                    }
                }
            }
        }
        for key in ["allOf", "anyOf", "oneOf"] {
            if let Some(Value::Array(arr)) = obj.get(key) {
                for x in arr {
                    if let Some(s) = walk(x) {
                        return Some(s);
                    }
                }
            }
        }
        None
    }
    walk(def)
}

/// Collect bare-type children reachable from any `properties.content`
/// subtree of `def`, including ones nested under `allOf` / `oneOf` / `anyOf`.
fn definition_content_children(
    def_name: &str,
    def: &Value,
    definitions: &Map<String, Value>,
    def_to_bare: &BTreeMap<String, Option<String>>,
) -> BTreeSet<String> {
    let mut subtrees: Vec<&Value> = Vec::new();
    find_property_subtrees(def, "content", &mut subtrees);

    let mut refs = Vec::new();
    for subtree in subtrees {
        collect_refs(subtree, &mut refs);
    }

    let mut out = BTreeSet::new();
    for r in refs {
        let mut visited = HashSet::new();
        visited.insert(def_name.to_string());
        resolve_ref_to_bare_types(&r, definitions, def_to_bare, &mut visited, &mut out);
    }
    out
}

/// Walk a definition tree gathering every `properties.<property>` subtree
/// (`content`, `attrs` or `marks`).
///
/// Descends through `allOf` / `oneOf` / `anyOf` siblings (so a marks-overlay
/// def whose content lives inside an `allOf` extension is still picked up)
/// but does NOT descend into the values of `properties.*` itself, which
/// keeps, for example, marks/attrs subtrees out of the content-ref search.
fn find_property_subtrees<'a>(value: &'a Value, property: &str, out: &mut Vec<&'a Value>) {
    let Value::Object(obj) = value else { return };
    if let Some(Value::Object(props)) = obj.get("properties") {
        if let Some(subtree) = props.get(property) {
            out.push(subtree);
        }
    }
    for key in ["allOf", "oneOf", "anyOf"] {
        if let Some(Value::Array(arr)) = obj.get(key) {
            for item in arr {
                find_property_subtrees(item, property, out);
            }
        }
    }
}

/// Resolve a `$ref` target to its bare type(s), flattening alias chains.
///
/// Bare-type targets always emit their bare type, including for legitimate
/// self-references (e.g. `taskList` listing `taskList` as an allowed child) —
/// reaching the same bare-type def twice is not recursion, just convergence.
/// Only alias-only chains need the `visited` set to prevent infinite loops.
fn resolve_ref_to_bare_types(
    target_def_name: &str,
    definitions: &Map<String, Value>,
    def_to_bare: &BTreeMap<String, Option<String>>,
    visited: &mut HashSet<String>,
    out: &mut BTreeSet<String>,
) {
    if let Some(Some(bare)) = def_to_bare.get(target_def_name) {
        out.insert(bare.clone());
        return;
    }
    if !visited.insert(target_def_name.to_string()) {
        return;
    }
    let Some(target_def) = definitions.get(target_def_name) else {
        return;
    };
    let mut refs = Vec::new();
    collect_refs(target_def, &mut refs);
    for r in refs {
        resolve_ref_to_bare_types(&r, definitions, def_to_bare, visited, out);
    }
}

/// Recursively collect every `#/definitions/<name>` reference under `node`.
///
/// Skips subtrees keyed `marks` or `attrs`: those describe mark/attribute
/// schemas, not content, and their refs (e.g. to `link_mark` whose bare type
/// would resolve to `"link"`) would otherwise leak in as false-positive
/// content children when walking an alias definition.
fn collect_refs(node: &Value, out: &mut Vec<String>) {
    match node {
        Value::Object(obj) => {
            if let Some(Value::String(r)) = obj.get("$ref") {
                if let Some(name) = r.strip_prefix("#/definitions/") {
                    out.push(name.to_string());
                }
            }
            for (key, v) in obj {
                if key == "marks" || key == "attrs" {
                    continue;
                }
                collect_refs(v, out);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_refs(v, out);
            }
        }
        _ => {}
    }
}

// -----------------------------------------------------------------------------
// Tarball extraction
// -----------------------------------------------------------------------------

/// The raw bytes of `package/dist/json-schema/v1/full.json` in an npm
/// tarball. Kept as bytes so the report can hash them.
fn extract_full_json_from_tarball(bytes: &[u8]) -> Result<Vec<u8>> {
    let gz = flate2::read::GzDecoder::new(bytes);
    let mut archive = tar::Archive::new(gz);
    for entry in archive.entries().context("opening tarball entries")? {
        let mut entry = entry.context("reading tarball entry header")?;
        let path_buf = entry
            .path()
            .context("decoding tarball entry path")?
            .into_owned();
        if path_buf == std::path::Path::new("package/dist/json-schema/v1/full.json") {
            let mut buf = Vec::new();
            entry.read_to_end(&mut buf).context("reading full.json")?;
            return Ok(buf);
        }
    }
    Err(anyhow!(
        "tarball does not contain package/dist/json-schema/v1/full.json"
    ))
}

// -----------------------------------------------------------------------------
// Version-string handling
// -----------------------------------------------------------------------------

/// Strip the trailing `-YYYY-MM-DD` transcription-date suffix from a
/// `SCHEMA_VERSION`-style string, leaving the npm version.
fn strip_transcription_date(s: &str) -> &str {
    if s.len() < 11 {
        return s;
    }
    let (head, tail) = s.split_at(s.len() - 11);
    let Some(rest) = tail.strip_prefix('-') else {
        return s;
    };
    let parts: Vec<&str> = rest.split('-').collect();
    let looks_like_date = parts.len() == 3
        && parts[0].len() == 4
        && parts[1].len() == 2
        && parts[2].len() == 2
        && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_digit()));
    if looks_like_date {
        head
    } else {
        s
    }
}

/// Lower-case hex encoding of a byte slice.
///
/// Replaces the `format!("{:x}", Sha256::digest(...))` idiom, which broke when
/// `sha2` 0.11 changed the digest output type to `hybrid_array::Array`, which
/// does not implement `LowerHex`.
#[must_use]
pub fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A minimal vendored `full.json` for tests that never reach the diff.
    const FIXTURE_VENDORED: &[u8] = br#"{"definitions": {}}"#;

    /// The real vendored `full.json`.
    const VENDORED: &[u8] = include_bytes!("../../../assets/adf-schema/full.json");

    /// Diff `full` against itself as the vendored copy: content unchanged,
    /// so only the version and the content model can drift.
    fn diff(full: &Value, upstream_version: &str) -> DriftReport {
        let bytes = serde_json::to_vec(full).unwrap();
        diff_against_upstream_json_schema(&bytes, &bytes, upstream_version, "fixture").unwrap()
    }

    fn synthesise_full_json_from_local() -> Value {
        let local = local_schema_map();
        let parents: BTreeSet<&str> = local.keys().copied().collect();
        let mut all_types: BTreeSet<&str> = parents.clone();
        for children in local.values() {
            for c in children {
                all_types.insert(*c);
            }
        }
        let leaves: BTreeSet<&str> = all_types.difference(&parents).copied().collect();

        let mut definitions = serde_json::Map::new();
        for (parent, children) in &local {
            let any_of: Vec<Value> = children
                .iter()
                .map(|c| json!({"$ref": format!("#/definitions/{c}_node")}))
                .collect();
            definitions.insert(
                format!("{parent}_node"),
                json!({
                    "properties": {
                        "type": {"const": parent},
                        "content": {
                            "type": "array",
                            "items": {"anyOf": any_of}
                        }
                    }
                }),
            );
        }
        for leaf in &leaves {
            definitions.insert(
                format!("{leaf}_node"),
                json!({
                    "properties": {
                        "type": {"const": leaf}
                    }
                }),
            );
        }
        json!({"definitions": Value::Object(definitions)})
    }

    #[test]
    fn parses_anyof_refs_into_allowed_children_set() {
        let full = json!({
            "definitions": {
                "blockquote_node": {
                    "properties": {
                        "type": {"const": "blockquote"},
                        "content": {
                            "type": "array",
                            "items": {
                                "anyOf": [
                                    {"$ref": "#/definitions/paragraph_node"},
                                    {"$ref": "#/definitions/codeBlock_node"}
                                ]
                            }
                        }
                    }
                },
                "paragraph_node": {"properties": {"type": {"const": "paragraph"}}},
                "codeBlock_node": {"properties": {"type": {"const": "codeBlock"}}}
            }
        });
        let parsed = parse_upstream_full_json(&full).unwrap();
        let bq = parsed.get("blockquote").expect("blockquote parsed");
        let expected: BTreeSet<String> = ["codeBlock", "paragraph"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(*bq, expected);
    }

    #[test]
    fn alias_definition_is_flattened_transitively() {
        // tableCell-style: bare def points at an alias; alias resolves to bare types.
        let full = json!({
            "definitions": {
                "tableCell_node": {
                    "properties": {
                        "type": {"const": "tableCell"},
                        "content": {
                            "type": "array",
                            "items": {"$ref": "#/definitions/table_cell_content"}
                        }
                    }
                },
                "table_cell_content": {
                    "anyOf": [
                        {"$ref": "#/definitions/paragraph_node"},
                        {"$ref": "#/definitions/heading_node"}
                    ]
                },
                "paragraph_node": {"properties": {"type": {"const": "paragraph"}}},
                "heading_node": {"properties": {"type": {"const": "heading"}}}
            }
        });
        let parsed = parse_upstream_full_json(&full).unwrap();
        let cell = parsed.get("tableCell").expect("tableCell parsed");
        let expected: BTreeSet<String> = ["heading", "paragraph"]
            .into_iter()
            .map(String::from)
            .collect();
        assert_eq!(*cell, expected);
    }

    #[test]
    fn report_is_empty_when_input_matches_local_entries() {
        // Round-trip: synthesise a JSON-schema fixture from the local table,
        // feed it through the parser, and assert no drift. This is a stronger
        // version of the existing `blockquote_allowed_children_match_upstream_
        // json_schema` test: it covers every parent in the table at once.
        let full = synthesise_full_json_from_local();
        let report = diff(&full, strip_transcription_date(SCHEMA_VERSION));
        assert!(
            !report.has_content_drift(),
            "synthesised-from-local fixture should produce no content drift, got: {report:#?}"
        );
        assert!(report.added_parents.is_empty());
        assert!(report.removed_parents.is_empty());
        assert!(report.per_parent.is_empty());
        assert!(!report.version_changed);
    }

    #[test]
    fn report_flags_added_and_removed_children() {
        let mut full = synthesise_full_json_from_local();
        // Add a child to blockquote that the local table doesn't list.
        let bq_items = full
            .pointer_mut("/definitions/blockquote_node/properties/content/items/anyOf")
            .unwrap()
            .as_array_mut()
            .unwrap();
        bq_items.push(json!({"$ref": "#/definitions/madeUpBlock_node"}));
        full.pointer_mut("/definitions")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
                "madeUpBlock_node".to_string(),
                json!({"properties": {"type": {"const": "madeUpBlock"}}}),
            );
        // Remove a child from panel.
        let panel_items = full
            .pointer_mut("/definitions/panel_node/properties/content/items/anyOf")
            .unwrap()
            .as_array_mut()
            .unwrap();
        panel_items.retain(|v| {
            v.get("$ref").and_then(Value::as_str) != Some("#/definitions/paragraph_node")
        });

        let report = diff(&full, "fixture-version");
        assert!(report.has_content_drift());

        let bq = report
            .per_parent
            .get("blockquote")
            .expect("blockquote drift present");
        assert_eq!(
            bq.added_children,
            std::iter::once("madeUpBlock").map(String::from).collect()
        );
        assert!(bq.removed_children.is_empty());

        let panel = report.per_parent.get("panel").expect("panel drift present");
        assert!(panel.added_children.is_empty());
        assert_eq!(
            panel.removed_children,
            std::iter::once("paragraph").map(String::from).collect()
        );
    }

    #[test]
    fn report_flags_added_and_removed_parents() {
        let mut full = synthesise_full_json_from_local();
        // Remove a parent definition (`expand`) from upstream entirely.
        full.pointer_mut("/definitions")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .remove("expand_node");
        // Add a parent definition that the local table doesn't have.
        full.pointer_mut("/definitions")
            .unwrap()
            .as_object_mut()
            .unwrap()
            .insert(
                "futureBlock_node".to_string(),
                json!({
                    "properties": {
                        "type": {"const": "futureBlock"},
                        "content": {
                            "type": "array",
                            "items": {
                                "anyOf": [
                                    {"$ref": "#/definitions/paragraph_node"}
                                ]
                            }
                        }
                    }
                }),
            );

        let report = diff(&full, "fixture");
        assert!(report.added_parents.contains("futureBlock"));
        assert!(report.removed_parents.contains("expand"));
    }

    #[test]
    fn version_changed_distinguishes_npm_version_from_transcription_date() {
        let full = synthesise_full_json_from_local();
        // Same as local: not changed.
        let r = diff(&full, strip_transcription_date(SCHEMA_VERSION));
        assert!(!r.version_changed);

        // Different: changed.
        let r = diff(&full, "999.0.0");
        assert!(r.version_changed);
    }

    #[test]
    fn strip_transcription_date_handles_yyyy_mm_dd_suffix() {
        assert_eq!(strip_transcription_date("52.9.5-2026-05-10"), "52.9.5");
        assert_eq!(strip_transcription_date("52.9.5"), "52.9.5");
        assert_eq!(strip_transcription_date("52.9.5-rc1"), "52.9.5-rc1");
        assert_eq!(
            strip_transcription_date("52.9.5-rc1-2026-05-10"),
            "52.9.5-rc1"
        );
        assert_eq!(strip_transcription_date(""), "");
    }

    #[test]
    fn strip_transcription_date_returns_input_when_suffix_lacks_leading_dash() {
        // 12+ chars but no `-` at the suffix-start position: returns input.
        assert_eq!(strip_transcription_date("abcdefghijkl"), "abcdefghijkl");
    }

    #[test]
    fn strip_transcription_date_returns_input_when_suffix_is_not_a_date() {
        // 14 chars; tail = "-1234-XX-YY", parts non-numeric → returns input.
        assert_eq!(strip_transcription_date("abc-1234-XX-YY"), "abc-1234-XX-YY");
    }

    #[test]
    fn render_markdown_is_terse_when_no_drift() {
        let full = synthesise_full_json_from_local();
        let report = diff(&full, strip_transcription_date(SCHEMA_VERSION));
        let md = report.render_markdown();
        assert!(md.contains("No content-model changes"));
        assert!(!md.contains("Per-parent diffs"));
        assert!(!md.contains("version bump only"));
        assert!(md.contains("**No change.**"));
        assert!(md.contains("Not compared: the upstream `full.json` is identical"));
        assert!(!md.contains("Attribute and mark constraints are not compared"));
        assert!(md.contains("assets/adf-schema/README.md"));
        assert!(md.contains("vendored JSON and provenance"));
        assert!(md.contains("jiraiya-adf-schema-codegen"));
        assert!(md.contains("`src/atlassian/adf_schema.rs` together"));
        assert!(!md.contains("adf_schema/mod.rs"));
    }

    #[test]
    fn render_markdown_includes_per_parent_diffs() {
        let mut full = synthesise_full_json_from_local();
        let bq_items = full
            .pointer_mut("/definitions/blockquote_node/properties/content/items/anyOf")
            .unwrap()
            .as_array_mut()
            .unwrap();
        bq_items.push(json!({"$ref": "#/definitions/text_node"}));
        let report = diff(&full, "fixture");
        let md = report.render_markdown();
        assert!(md.contains("Per-parent diffs"));
        assert!(md.contains("`blockquote`"));
        assert!(md.contains("text"));
    }

    #[test]
    fn render_json_is_serializable() {
        let full = synthesise_full_json_from_local();
        let report = diff(&full, "fixture");
        let v = report.render_json();
        assert!(v.is_object());
        assert!(v.get("upstream_version").is_some());
        assert!(v.get("per_parent").is_some());
        assert_eq!(v["schema_content_changed"], false);
        assert!(v["constraints"].is_object());
        assert!(v.get("upstream_full_json_sha256").is_some());
    }

    // ---- schema content and constraint drift (jiraiya #427) ---------------

    /// The vendored side of a constraint-drift fixture pair.
    fn constraint_fixture_vendored() -> Value {
        json!({
            "definitions": {
                "heading_node": {
                    "type": "object",
                    "properties": {
                        "type": {"enum": ["heading"]},
                        "marks": {"type": "array"},
                        "attrs": {
                            "type": "object",
                            "properties": {
                                "level": {"type": "number", "minimum": 1, "maximum": 6},
                                "localId": {"type": "string"},
                                "oldAttr": {"type": "string"}
                            },
                            "required": ["level"],
                            "additionalProperties": false
                        },
                        "content": {
                            "type": "array",
                            "items": {"$ref": "#/definitions/text_node"}
                        }
                    },
                    "additionalProperties": false,
                    "required": ["type", "attrs"]
                },
                "paragraph_with_marks_node": {
                    "allOf": [
                        {"$ref": "#/definitions/text_node"},
                        {
                            "type": "object",
                            "properties": {
                                "marks": {
                                    "type": "array",
                                    "items": {"anyOf": [
                                        {"$ref": "#/definitions/fontSize_mark"},
                                        {"$ref": "#/definitions/alignment_mark"}
                                    ]}
                                }
                            }
                        }
                    ]
                },
                "media_node": {
                    "type": "object",
                    "properties": {
                        "type": {"enum": ["media"]},
                        "attrs": {"anyOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "type": {"enum": ["link", "file"]},
                                    "id": {"type": "string"}
                                },
                                "required": ["type", "id"]
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "type": {"enum": ["external"]},
                                    "url": {"type": "string"}
                                },
                                "required": ["type", "url"]
                            }
                        ]}
                    }
                },
                "panel_node": {
                    "type": "object",
                    "properties": {
                        "type": {"enum": ["panel"]},
                        "content": {
                            "type": "array",
                            "items": {"$ref": "#/definitions/text_node"}
                        }
                    },
                    "required": ["type"]
                },
                "link_mark": {
                    "type": "object",
                    "properties": {
                        "type": {"enum": ["link"]},
                        "attrs": {
                            "type": "object",
                            "properties": {"href": {"type": "string"}},
                            "required": ["href"]
                        }
                    }
                },
                "old_mark": {"type": "object", "properties": {"type": {"enum": ["old"]}}},
                "text_node": {"type": "object", "properties": {"type": {"enum": ["text"]}}}
            }
        })
    }

    /// The upstream side: one change of every kind the report lists.
    fn constraint_fixture_upstream() -> Value {
        let mut full = constraint_fixture_vendored();
        let defs = full["definitions"].as_object_mut().unwrap();

        // heading_node: `level` changed, `oldAttr` removed, `newAttr` added.
        let heading = &mut defs["heading_node"]["properties"]["attrs"]["properties"];
        heading["level"]["maximum"] = json!(7);
        heading.as_object_mut().unwrap().remove("oldAttr");
        heading["newAttr"] = json!({"type": "boolean"});

        // paragraph_with_marks_node: fontSize swapped for indentation.
        defs["paragraph_with_marks_node"]["allOf"][1]["properties"]["marks"]["items"]["anyOf"][0] =
            json!({"$ref": "#/definitions/indentation_mark"});

        // media_node: `id` now also appears, optional and numeric, in the
        // second variant, so it becomes a variants array.
        defs["media_node"]["properties"]["attrs"]["anyOf"][1]["properties"]["id"] =
            json!({"type": "number"});

        // panel_node: a content change only.
        defs["panel_node"]["properties"]["content"]["minItems"] = json!(1);

        // link_mark: `href` no longer required, and attrs closed.
        let link_attrs = &mut defs["link_mark"]["properties"]["attrs"];
        link_attrs.as_object_mut().unwrap().remove("required");
        link_attrs["additionalProperties"] = json!(false);

        defs.remove("old_mark");
        defs.insert(
            "new_mark".to_string(),
            json!({"type": "object", "properties": {"type": {"enum": ["new"]}}}),
        );
        full
    }

    #[test]
    fn diff_constraints_lists_attribute_mark_and_definition_changes() {
        let drift = diff_constraints(
            &constraint_fixture_vendored(),
            &constraint_fixture_upstream(),
        )
        .unwrap();

        assert_eq!(
            drift.added_definitions,
            std::iter::once("new_mark".to_string()).collect()
        );
        assert_eq!(
            drift.removed_definitions,
            std::iter::once("old_mark".to_string()).collect()
        );

        let heading = &drift.attrs["heading_node"];
        assert_eq!(
            heading.keys().map(String::as_str).collect::<Vec<_>>(),
            ["level", "newAttr", "oldAttr"]
        );
        assert_eq!(
            heading["level"],
            ValueChange {
                before: Some(json!({
                    "required": true,
                    "schema": {"type": "number", "minimum": 1, "maximum": 6}
                })),
                after: Some(json!({
                    "required": true,
                    "schema": {"type": "number", "minimum": 1, "maximum": 7}
                })),
            }
        );
        assert_eq!(heading["oldAttr"].after, None);
        assert_eq!(heading["newAttr"].before, None);

        // Only `id` changed in media_node; `type` (two variants) did not.
        let media = &drift.attrs["media_node"];
        assert_eq!(media.keys().map(String::as_str).collect::<Vec<_>>(), ["id"]);
        assert_eq!(
            media["id"].after,
            Some(json!([
                {"required": false, "schema": {"type": "number"}},
                {"required": true, "schema": {"type": "string"}}
            ]))
        );

        let link = &drift.attrs["link_mark"]["href"];
        assert_eq!(link.before.as_ref().unwrap()["required"], true);
        assert_eq!(link.after.as_ref().unwrap()["required"], false);

        assert_eq!(
            drift.marks["paragraph_with_marks_node"],
            MarkDrift {
                added_marks: std::iter::once("indentation_mark".to_string()).collect(),
                removed_marks: std::iter::once("fontSize_mark".to_string()).collect(),
            }
        );
        assert_eq!(drift.marks.len(), 1);

        // panel_node changed content only; link_mark also closed its attrs.
        // The mark swap and attribute changes alone are not "other".
        assert_eq!(
            drift
                .other_changed_definitions
                .iter()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["link_mark", "panel_node"]
        );
        assert!(!drift.attrs.contains_key("text_node"));
        assert!(!drift.is_empty());
    }

    #[test]
    fn diff_constraints_reports_changes_neither_view_captures_as_other() {
        // Two identical variants both carry `id`; upstream drops it from the
        // second, and duplicates a mark ref. The per-attribute and mark views
        // are unchanged, but the definition is still listed.
        let variant = json!({
            "type": "object",
            "properties": {"id": {"type": "string"}},
            "required": ["id"]
        });
        let vendored = json!({"definitions": {"media_node": {"properties": {
            "attrs": {"anyOf": [variant.clone(), variant]},
            "marks": {"items": {"anyOf": [{"$ref": "#/definitions/link_mark"}]}}
        }}}});
        let mut upstream = vendored.clone();
        upstream["definitions"]["media_node"]["properties"]["attrs"]["anyOf"][1] =
            json!({"type": "object", "properties": {}, "required": []});
        upstream["definitions"]["media_node"]["properties"]["marks"]["items"]["anyOf"] = json!([
            {"$ref": "#/definitions/link_mark"},
            {"$ref": "#/definitions/link_mark"}
        ]);
        let drift = diff_constraints(&vendored, &upstream).unwrap();
        assert!(drift.attrs.is_empty(), "{drift:#?}");
        assert!(drift.marks.is_empty(), "{drift:#?}");
        assert_eq!(
            drift.other_changed_definitions,
            std::iter::once("media_node".to_string()).collect()
        );
    }

    #[test]
    fn diff_constraints_ignores_attribute_variant_order() {
        let mut upstream = constraint_fixture_vendored();
        upstream["definitions"]["media_node"]["properties"]["attrs"]["anyOf"]
            .as_array_mut()
            .unwrap()
            .reverse();
        let drift = diff_constraints(&constraint_fixture_vendored(), &upstream).unwrap();
        // `type` has a different constraint per variant; reordering them is
        // not an attribute change. The JSON did change, so it is "other".
        assert!(drift.attrs.is_empty(), "{drift:#?}");
        assert_eq!(
            drift.other_changed_definitions,
            std::iter::once("media_node".to_string()).collect()
        );
    }

    #[test]
    fn allowed_marks_and_residual_agree_on_which_refs_are_marks() {
        // An external ref counts as a mark (and is stripped from the
        // residual); a non-string `$ref` is neither, so it stays in the
        // residual and a change to it is "other".
        let def = json!({"properties": {"marks": {"items": [
            {"$ref": "https://example.com/mark.json"},
            {"$ref": 7}
        ]}}});
        assert_eq!(
            allowed_marks(&def).into_iter().collect::<Vec<_>>(),
            ["https://example.com/mark.json"]
        );
        assert_eq!(
            residual(&def),
            json!({"properties": {"marks": {"items": [{"$ref": 7}]}}})
        );

        // A single mark ref (`items: {$ref}`, as on `layoutSection_node`) is
        // stripped in place rather than dropped from an array.
        let single = json!({"properties": {"marks": {
            "type": "array",
            "items": {"$ref": "#/definitions/breakout_mark"}
        }}});
        assert_eq!(
            allowed_marks(&single).into_iter().collect::<Vec<_>>(),
            ["breakout_mark"]
        );
        assert_eq!(
            residual(&single),
            json!({"properties": {"marks": {"type": "array", "items": {}}}})
        );
    }

    #[test]
    fn cap_markdown_cuts_at_a_line_boundary_and_says_so() {
        let short = "a\nb\n".to_string();
        assert_eq!(cap_markdown(short.clone(), 100), short);

        let note = TRUNCATION_NOTE.chars().count();
        let long = "0123456789\n".repeat(50);
        let capped = cap_markdown(long, note + 25);
        // Two whole 11-character lines fit in the 25-character budget.
        assert_eq!(capped, format!("0123456789\n0123456789\n{TRUNCATION_NOTE}"));
        assert!(capped.chars().count() <= note + 25);
    }

    #[test]
    fn render_markdown_stays_under_the_issue_body_limit() {
        let mut report = report_with(BTreeSet::new(), BTreeSet::new(), BTreeMap::new(), true);
        report.schema_content_changed = true;
        report.constraints.added_definitions = (0..10_000)
            .map(|i| format!("generated_definition_{i}_node"))
            .collect();
        let md = report.render_markdown();
        assert!(md.chars().count() <= MAX_MARKDOWN_CHARS);
        assert!(md.ends_with(TRUNCATION_NOTE));
        assert!(md.starts_with("# ADF schema drift report"));
        // The JSON report keeps everything.
        assert_eq!(
            report.render_json()["constraints"]["added_definitions"]
                .as_array()
                .unwrap()
                .len(),
            10_000
        );
    }

    #[test]
    fn diff_constraints_is_empty_for_identical_schemas() {
        let full = constraint_fixture_vendored();
        let drift = diff_constraints(&full, &full).unwrap();
        assert!(drift.is_empty());
        assert_eq!(drift, ConstraintDrift::default());
    }

    #[test]
    fn report_flags_schema_content_change_and_renders_constraints() {
        let vendored = serde_json::to_vec(&constraint_fixture_vendored()).unwrap();
        let upstream = serde_json::to_vec(&constraint_fixture_upstream()).unwrap();
        let report = diff_against_upstream_json_schema(
            &upstream,
            &vendored,
            strip_transcription_date(SCHEMA_VERSION),
            "fixture",
        )
        .unwrap();
        assert!(report.schema_content_changed);
        assert!(!report.version_changed);
        assert!(report.has_constraint_drift());
        assert!(report.has_any_drift());
        assert_eq!(
            report.local_full_json_sha256,
            hex_encode(&Sha256::digest(&vendored))
        );
        assert_eq!(
            report.upstream_full_json_sha256,
            hex_encode(&Sha256::digest(&upstream))
        );

        let md = report.render_markdown();
        assert!(md.contains("**Schema content changed.**"), "{md}");
        assert!(md.contains("- Schema content changed: **true**"));
        assert!(md.contains("### New definitions (upstream only)\n\n- `new_mark`"));
        assert!(md.contains("### Removed definitions (vendored only)\n\n- `old_mark`"));
        assert!(md.contains("### Attribute changes"));
        assert!(md.contains("#### `heading_node`"));
        assert!(md.contains(
            "- Changed `level`: required `{\"maximum\":6,\"minimum\":1,\"type\":\"number\"}` \
             → required `{\"maximum\":7,\"minimum\":1,\"type\":\"number\"}`"
        ));
        assert!(md.contains("- Added `newAttr`: optional `{\"type\":\"boolean\"}`"));
        assert!(md.contains("- Removed `oldAttr`: optional `{\"type\":\"string\"}`"));
        assert!(md.contains("- Changed `id`: required `{\"type\":\"string\"}` → variants `["));
        assert!(md.contains(
            "### Allowed-mark changes\n\n#### `paragraph_with_marks_node`\n\n\
             - Added `indentation_mark`\n- Removed `fontSize_mark`\n"
        ));
        assert!(md.contains("### Other changes"));
        assert!(md.contains("- `panel_node`"));
        assert!(!md.contains("Not compared"));
    }

    #[test]
    fn report_says_schema_content_unchanged_for_a_version_only_bump() {
        let full = synthesise_full_json_from_local();
        let report = diff(&full, "999.0.0");
        assert!(report.version_changed);
        assert!(!report.schema_content_changed);
        assert_eq!(
            report.upstream_full_json_sha256,
            report.local_full_json_sha256
        );
        assert!(!report.has_constraint_drift());
        // No schema rule changed, so no tracking issue.
        assert!(!report.has_any_drift());

        let md = report.render_markdown();
        assert!(md.contains("**Version-only change: schema content unchanged.**"));
        assert!(md.contains("Upstream `999.0.0` ships a `full.json` byte-identical"));
        assert!(md.contains("- Version changed: **true**"));
        assert!(md.contains("- Schema content changed: **false**"));
        assert!(md.contains("Not compared: the upstream `full.json` is identical"));
        assert!(!md.contains("### Attribute changes"));
    }

    #[test]
    fn report_says_so_when_changed_bytes_hold_no_definition_changes() {
        let full = synthesise_full_json_from_local();
        let vendored = serde_json::to_vec(&full).unwrap();
        let upstream = serde_json::to_vec_pretty(&full).unwrap();
        let report = diff_against_upstream_json_schema(
            &upstream,
            &vendored,
            strip_transcription_date(SCHEMA_VERSION),
            "fixture",
        )
        .unwrap();
        assert!(report.schema_content_changed);
        assert!(!report.has_constraint_drift());
        assert!(report.has_any_drift());
        let md = report.render_markdown();
        assert!(md.contains("No definition-level differences found"));
    }

    #[test]
    fn verify_vendored_full_json_accepts_the_vendored_file_only() {
        verify_vendored_full_json(VENDORED).unwrap();
        let err = verify_vendored_full_json(b"{}").unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("provenance.json records"), "{msg}");
        assert!(msg.contains(UPSTREAM_FULL_JSON_SHA256), "{msg}");
    }

    #[test]
    fn vendored_full_json_diffs_clean_against_itself() {
        let report = diff_against_upstream_json_schema(
            VENDORED,
            VENDORED,
            strip_transcription_date(SCHEMA_VERSION),
            "fixture",
        )
        .unwrap();
        assert!(!report.schema_content_changed);
        assert!(!report.has_constraint_drift());
        assert!(!report.has_any_drift(), "{report:#?}");
    }

    #[test]
    fn constraint_helpers_tolerate_non_object_nodes() {
        // A definition, an `attrs` variant and a `marks` item that are not
        // objects are skipped rather than crashing the walk.
        let def = json!({
            "properties": {
                "attrs": {"anyOf": [true, {"properties": {"a": {}}}]},
                "marks": {"items": [true, {"$ref": "#/definitions/x_mark"}]}
            }
        });
        assert_eq!(
            attr_constraints(&def)
                .keys()
                .map(String::as_str)
                .collect::<Vec<_>>(),
            ["a"]
        );
        assert_eq!(
            allowed_marks(&def).into_iter().collect::<Vec<_>>(),
            ["x_mark"]
        );
        assert_eq!(
            residual(&def),
            json!({"properties": {"attrs": {"anyOf": [true, {}]}, "marks": {"items": [true]}}})
        );
        assert_eq!(residual(&json!(null)), json!(null));
    }

    #[test]
    fn render_markdown_describes_added_attribute_without_after_as_null() {
        // A `ValueChange` with neither side never comes out of
        // `diff_constraints`; it still renders rather than panicking.
        let mut drift = ConstraintDrift::default();
        drift.attrs.insert(
            "x_node".to_string(),
            std::iter::once(("a".to_string(), ValueChange::default())).collect(),
        );
        let mut out = String::new();
        render_constraint_drift(&drift, &mut out);
        assert!(out.contains("- Added `a`: optional `null`"), "{out}");
    }

    // ---- find_bare_type variants -----------------------------------------

    #[test]
    fn find_bare_type_recognises_enum_array() {
        // Some upstream defs use `"enum": ["nodeName"]` instead of
        // `"const": "nodeName"` — both must resolve to the bare type.
        let def = json!({"properties": {"type": {"enum": ["paragraph"]}}});
        assert_eq!(find_bare_type(&def).as_deref(), Some("paragraph"));
    }

    #[test]
    fn find_bare_type_walks_into_oneof_for_nested_const() {
        let def = json!({
            "oneOf": [
                {"properties": {"type": {"const": "nestedExpand"}}},
                {"properties": {"type": {"const": "ignoredVariant"}}}
            ]
        });
        // First match wins.
        assert_eq!(find_bare_type(&def).as_deref(), Some("nestedExpand"));
    }

    #[test]
    fn find_bare_type_returns_none_for_nodes_with_no_type_const() {
        let def = json!({"anyOf": [{"$ref": "#/definitions/x"}]});
        assert_eq!(find_bare_type(&def), None);
    }

    #[test]
    fn find_bare_type_returns_none_when_enum_is_empty_or_non_string() {
        // Empty enum array: the `first()` Option is None.
        let empty = json!({"properties": {"type": {"enum": []}}});
        assert_eq!(find_bare_type(&empty), None);
        // Enum with a non-string head element: the Value::String pattern fails.
        let non_string = json!({"properties": {"type": {"enum": [42]}}});
        assert_eq!(find_bare_type(&non_string), None);
    }

    #[test]
    fn find_bare_type_returns_none_on_non_object() {
        assert_eq!(find_bare_type(&json!(null)), None);
        assert_eq!(find_bare_type(&json!([])), None);
        assert_eq!(find_bare_type(&json!("string")), None);
    }

    // ---- inherited_bare_type_via_allof -----------------------------------

    #[test]
    fn inheritance_via_allof_finds_known_base() {
        let def = json!({
            "allOf": [
                {"$ref": "#/definitions/paragraph_node"},
                {"properties": {"marks": {}}}
            ]
        });
        let mut def_to_bare = BTreeMap::new();
        def_to_bare.insert("paragraph_node".to_string(), Some("paragraph".to_string()));
        assert_eq!(
            inherited_bare_type_via_allof(&def, &def_to_bare).as_deref(),
            Some("paragraph")
        );
    }

    #[test]
    fn inheritance_via_allof_returns_none_when_no_allof() {
        let def = json!({"anyOf": [{"$ref": "#/definitions/x_node"}]});
        let mut def_to_bare = BTreeMap::new();
        def_to_bare.insert("x_node".to_string(), Some("x".to_string()));
        // anyOf is intentionally NOT followed for inheritance.
        assert_eq!(inherited_bare_type_via_allof(&def, &def_to_bare), None);
    }

    #[test]
    fn inheritance_via_allof_returns_none_when_target_unknown() {
        let def = json!({"allOf": [{"$ref": "#/definitions/unknown_node"}]});
        let def_to_bare: BTreeMap<String, Option<String>> = BTreeMap::new();
        assert_eq!(inherited_bare_type_via_allof(&def, &def_to_bare), None);
    }

    #[test]
    fn inheritance_via_allof_skips_items_without_ref_or_with_external_ref() {
        // Items inside `allOf` may be plain objects (no `$ref`) — skip.
        // Items with `$ref` not pointing into `#/definitions/` — also skip.
        let def = json!({
            "allOf": [
                {"properties": {"marks": {}}},                  // no $ref
                {"$ref": "https://example.com/external.json"},   // external ref
                {"$ref": "#/definitions/paragraph_node"}         // valid; should be picked
            ]
        });
        let mut def_to_bare = BTreeMap::new();
        def_to_bare.insert("paragraph_node".to_string(), Some("paragraph".to_string()));
        assert_eq!(
            inherited_bare_type_via_allof(&def, &def_to_bare).as_deref(),
            Some("paragraph")
        );
    }

    #[test]
    fn inheritance_via_allof_returns_none_when_only_non_ref_items() {
        // No item carries a usable `$ref` — function returns None.
        let def = json!({
            "allOf": [
                {"properties": {"marks": {}}},
                {"$ref": "https://example.com/external.json"}
            ]
        });
        let def_to_bare: BTreeMap<String, Option<String>> = BTreeMap::new();
        assert_eq!(inherited_bare_type_via_allof(&def, &def_to_bare), None);
    }

    #[test]
    fn inheritance_via_allof_returns_none_for_non_object_input() {
        // Defensive `let Value::Object(obj) = def else { return None }`.
        let def_to_bare: BTreeMap<String, Option<String>> = BTreeMap::new();
        assert_eq!(
            inherited_bare_type_via_allof(&json!(null), &def_to_bare),
            None
        );
        assert_eq!(
            inherited_bare_type_via_allof(&json!([]), &def_to_bare),
            None
        );
        assert_eq!(
            inherited_bare_type_via_allof(&json!("string"), &def_to_bare),
            None
        );
    }

    #[test]
    fn inheritance_via_allof_handles_marks_overlay_pattern() {
        // Real-world pattern: formatted_text_inline_node.
        let full = json!({
            "definitions": {
                "paragraph_node": {
                    "properties": {
                        "type": {"const": "paragraph"},
                        "content": {
                            "type": "array",
                            "items": {"$ref": "#/definitions/formatted_text_inline_node"}
                        }
                    }
                },
                "text_node": {"properties": {"type": {"const": "text"}}},
                "formatted_text_inline_node": {
                    "allOf": [
                        {"$ref": "#/definitions/text_node"},
                        {
                            "properties": {
                                "marks": {
                                    "type": "array",
                                    "items": {
                                        "anyOf": [
                                            {"$ref": "#/definitions/link_mark"}
                                        ]
                                    }
                                }
                            }
                        }
                    ]
                },
                "link_mark": {"properties": {"type": {"const": "link"}}}
            }
        });
        let parsed = parse_upstream_full_json(&full).unwrap();
        // paragraph's children must be exactly {text}; the link mark must
        // NOT leak in via the marks subtree.
        let p = parsed.get("paragraph").expect("paragraph present");
        let expected: BTreeSet<String> = std::iter::once("text").map(String::from).collect();
        assert_eq!(*p, expected);
    }

    // ---- parse error paths -----------------------------------------------

    #[test]
    fn parse_returns_error_when_definitions_missing() {
        let full = json!({"foo": "bar"});
        let err = parse_upstream_full_json(&full).unwrap_err();
        assert!(err.to_string().contains("definitions"));
    }

    #[test]
    fn diff_propagates_parse_error_when_definitions_missing() {
        let err = diff_against_upstream_json_schema(b"{}", b"{}", "1.0.0", "sha").unwrap_err();
        assert!(err.to_string().contains("definitions"));
    }

    #[test]
    fn diff_errors_when_upstream_or_vendored_is_not_json() {
        let ok = serde_json::to_vec(&json!({"definitions": {}})).unwrap();
        let err = diff_against_upstream_json_schema(b"not json{", &ok, "1.0.0", "sha").unwrap_err();
        assert!(err.to_string().contains("parsing upstream full.json"));
        let err = diff_against_upstream_json_schema(&ok, b"not json{", "1.0.0", "sha").unwrap_err();
        assert!(err.to_string().contains("parsing vendored full.json"));
    }

    #[test]
    fn diff_errors_when_vendored_has_no_definitions() {
        let ok = serde_json::to_vec(&json!({"definitions": {}})).unwrap();
        let err = diff_against_upstream_json_schema(&ok, b"{}", "1.0.0", "sha").unwrap_err();
        assert!(err.to_string().contains("definitions"));
    }

    // ---- collect_refs / find_property_subtrees corner cases ---------------

    #[test]
    fn collect_refs_skips_marks_and_attrs_subtrees() {
        let v = json!({
            "properties": {
                "content": {"$ref": "#/definitions/keep_me"},
                "marks": {"$ref": "#/definitions/skip_me_mark"},
                "attrs": {"$ref": "#/definitions/skip_me_attrs"}
            }
        });
        let mut refs = Vec::new();
        collect_refs(&v, &mut refs);
        assert!(refs.contains(&"keep_me".to_string()));
        assert!(!refs.contains(&"skip_me_mark".to_string()));
        assert!(!refs.contains(&"skip_me_attrs".to_string()));
    }

    #[test]
    fn collect_refs_handles_arrays_of_refs() {
        let v = json!([
            {"$ref": "#/definitions/a"},
            {"$ref": "#/definitions/b"},
            {"$ref": "https://example.com/schema"}, // non-#/definitions, ignored
        ]);
        let mut refs = Vec::new();
        collect_refs(&v, &mut refs);
        assert_eq!(refs, vec!["a".to_string(), "b".to_string()]);
    }

    #[test]
    fn find_property_subtrees_returns_nothing_for_non_object_input() {
        // Defensive `let Value::Object(obj) = value else { return }`.
        let null = json!(null);
        let array = json!([]);
        let string = json!("string");
        let mut subtrees = Vec::new();
        find_property_subtrees(&null, "content", &mut subtrees);
        find_property_subtrees(&array, "content", &mut subtrees);
        find_property_subtrees(&string, "content", &mut subtrees);
        assert!(subtrees.is_empty());
    }

    #[test]
    fn find_property_subtrees_picks_up_content_nested_in_allof() {
        // mediaSingle_caption_node-style: bare type comes via $ref, content
        // sits inside an `allOf` extension.
        let def = json!({
            "allOf": [
                {"$ref": "#/definitions/mediaSingle_node"},
                {
                    "properties": {
                        "content": {
                            "type": "array",
                            "items": [
                                {"$ref": "#/definitions/media_node"},
                                {"$ref": "#/definitions/caption_node"}
                            ]
                        }
                    }
                }
            ]
        });
        let mut subtrees = Vec::new();
        find_property_subtrees(&def, "content", &mut subtrees);
        assert_eq!(subtrees.len(), 1);
    }

    // ---- resolve cycle protection ----------------------------------------

    #[test]
    fn resolve_handles_alias_cycles_without_infinite_loop() {
        let mut definitions = serde_json::Map::new();
        definitions.insert(
            "alias_a".to_string(),
            json!({"anyOf": [{"$ref": "#/definitions/alias_b"}]}),
        );
        definitions.insert(
            "alias_b".to_string(),
            json!({"anyOf": [{"$ref": "#/definitions/alias_a"}]}),
        );
        let mut def_to_bare = BTreeMap::new();
        def_to_bare.insert("alias_a".to_string(), None);
        def_to_bare.insert("alias_b".to_string(), None);

        let mut visited = HashSet::new();
        let mut out = BTreeSet::new();
        // Should terminate (no infinite recursion).
        resolve_ref_to_bare_types(
            "alias_a",
            &definitions,
            &def_to_bare,
            &mut visited,
            &mut out,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn resolve_returns_silently_when_target_not_in_definitions() {
        let definitions = serde_json::Map::new();
        let mut def_to_bare = BTreeMap::new();
        def_to_bare.insert("ghost".to_string(), None);
        let mut visited = HashSet::new();
        let mut out = BTreeSet::new();
        resolve_ref_to_bare_types("ghost", &definitions, &def_to_bare, &mut visited, &mut out);
        assert!(out.is_empty());
    }

    // ---- markdown rendering branches -------------------------------------

    fn report_with(
        added_parents: BTreeSet<String>,
        removed_parents: BTreeSet<String>,
        per_parent: BTreeMap<String, ParentDrift>,
        version_changed: bool,
    ) -> DriftReport {
        DriftReport {
            upstream_version: "9.9.9".to_string(),
            upstream_tarball_sha256: "up-sha".to_string(),
            upstream_full_json_sha256: "up-json-sha".to_string(),
            local_version: "1.0.0-2026-01-01".to_string(),
            local_tarball_sha256: "local-sha".to_string(),
            local_full_json_sha256: "up-json-sha".to_string(),
            version_changed,
            schema_content_changed: false,
            constraints: ConstraintDrift::default(),
            per_parent,
            added_parents,
            removed_parents,
        }
    }

    #[test]
    fn render_markdown_renders_added_parents_section() {
        let added: BTreeSet<String> = std::iter::once("futureNode").map(String::from).collect();
        let report = report_with(added, BTreeSet::new(), BTreeMap::new(), true);
        let md = report.render_markdown();
        assert!(md.contains("New parents (upstream only)"));
        assert!(md.contains("`futureNode`"));
        assert!(!md.contains("Removed parents"));
    }

    #[test]
    fn render_markdown_renders_removed_parents_section() {
        let removed: BTreeSet<String> = std::iter::once("oldNode").map(String::from).collect();
        let report = report_with(BTreeSet::new(), removed, BTreeMap::new(), false);
        let md = report.render_markdown();
        assert!(md.contains("Removed parents (local only)"));
        assert!(md.contains("`oldNode`"));
        assert!(!md.contains("New parents"));
    }

    #[test]
    fn render_markdown_renders_only_added_children_when_no_removed() {
        let mut per = BTreeMap::new();
        per.insert(
            "blockquote".to_string(),
            ParentDrift {
                added_children: std::iter::once("newChild").map(String::from).collect(),
                removed_children: BTreeSet::new(),
            },
        );
        let report = report_with(BTreeSet::new(), BTreeSet::new(), per, false);
        let md = report.render_markdown();
        assert!(md.contains("Added children"));
        assert!(!md.contains("Removed children"));
        assert!(md.contains("`newChild`"));
    }

    #[test]
    fn render_markdown_renders_only_removed_children_when_no_added() {
        let mut per = BTreeMap::new();
        per.insert(
            "panel".to_string(),
            ParentDrift {
                added_children: BTreeSet::new(),
                removed_children: std::iter::once("goneChild").map(String::from).collect(),
            },
        );
        let report = report_with(BTreeSet::new(), BTreeSet::new(), per, false);
        let md = report.render_markdown();
        assert!(!md.contains("Added children"));
        assert!(md.contains("Removed children"));
        assert!(md.contains("`goneChild`"));
    }

    // ---- has_any_drift / has_content_drift -------------------------------

    #[test]
    fn has_any_drift_false_when_only_version_changed() {
        // A version-only bump changes no schema rule (jiraiya #427).
        let report = report_with(BTreeSet::new(), BTreeSet::new(), BTreeMap::new(), true);
        assert!(!report.has_content_drift());
        assert!(!report.has_any_drift());
    }

    #[test]
    fn has_any_drift_true_when_only_schema_content_changed() {
        let mut report = report_with(BTreeSet::new(), BTreeSet::new(), BTreeMap::new(), false);
        report.schema_content_changed = true;
        assert!(!report.has_content_drift());
        assert!(!report.has_constraint_drift());
        assert!(report.has_any_drift());
    }

    #[test]
    fn has_any_drift_true_when_only_added_parents() {
        let added: BTreeSet<String> = std::iter::once("x").map(String::from).collect();
        let report = report_with(added, BTreeSet::new(), BTreeMap::new(), false);
        assert!(report.has_content_drift());
        assert!(report.has_any_drift());
    }

    #[test]
    fn has_any_drift_true_when_only_removed_parents() {
        let removed: BTreeSet<String> = std::iter::once("x").map(String::from).collect();
        let report = report_with(BTreeSet::new(), removed, BTreeMap::new(), false);
        assert!(report.has_content_drift());
        assert!(report.has_any_drift());
    }

    // ---- tarball extraction ----------------------------------------------

    fn build_synthetic_tarball(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        {
            let mut builder = tar::Builder::new(&mut gz);
            for (path, body) in entries {
                let mut header = tar::Header::new_gnu();
                header.set_path(path).unwrap();
                header.set_size(body.len() as u64);
                header.set_mode(0o644);
                header.set_cksum();
                builder.append(&header, *body).unwrap();
            }
            builder.finish().unwrap();
        }
        gz.finish().unwrap()
    }

    #[test]
    fn extract_full_json_succeeds_when_path_present() {
        let body = serde_json::to_vec(&json!({"definitions": {}})).unwrap();
        let bytes =
            build_synthetic_tarball(&[("package/dist/json-schema/v1/full.json", body.as_slice())]);
        let extracted = extract_full_json_from_tarball(&bytes).unwrap();
        assert_eq!(extracted, body);
    }

    #[test]
    fn extract_full_json_errors_when_path_missing() {
        let bytes = build_synthetic_tarball(&[("package/README.md", b"hello")]);
        let err = extract_full_json_from_tarball(&bytes).unwrap_err();
        assert!(err.to_string().contains("does not contain"));
    }

    #[test]
    fn extract_full_json_errors_on_invalid_gzip() {
        let bytes = b"not a gzip stream";
        let err = extract_full_json_from_tarball(bytes).unwrap_err();
        // Some error from flate2/tar surfaces as the cause; we only assert
        // an error is returned.
        let _ = err;
    }

    // ---- end-to-end fetch via wiremock -----------------------------------

    #[tokio::test]
    async fn fetch_drift_report_from_url_handles_clean_upstream() {
        let server = wiremock::MockServer::start().await;
        let full = synthesise_full_json_from_local();
        let tarball = build_synthetic_tarball(&[(
            "package/dist/json-schema/v1/full.json",
            serde_json::to_vec(&full).unwrap().as_slice(),
        )]);
        let tarball_url = format!("{}/-/adf-schema-fixture.tgz", server.uri());

        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "version": strip_transcription_date(SCHEMA_VERSION),
                "dist": {"tarball": tarball_url}
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/-/adf-schema-fixture.tgz"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_bytes(tarball))
            .mount(&server)
            .await;

        let vendored = serde_json::to_vec(&full).unwrap();
        let report = fetch_drift_report_from_url(&format!("{}/latest", server.uri()), &vendored)
            .await
            .unwrap();
        assert!(!report.version_changed);
        assert!(!report.schema_content_changed);
        assert!(!report.has_content_drift());
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_when_metadata_lacks_version() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(json!({"dist": {"tarball": "x"}})),
            )
            .mount(&server)
            .await;
        let err =
            fetch_drift_report_from_url(&format!("{}/latest", server.uri()), FIXTURE_VENDORED)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("`version` field"));
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_when_metadata_lacks_tarball() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({"version": "1.0.0"})),
            )
            .mount(&server)
            .await;
        let err =
            fetch_drift_report_from_url(&format!("{}/latest", server.uri()), FIXTURE_VENDORED)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("`dist.tarball` field"));
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_when_metadata_is_not_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .insert_header("content-type", "application/json")
                    .set_body_string("not json{"),
            )
            .mount(&server)
            .await;
        let err =
            fetch_drift_report_from_url(&format!("{}/latest", server.uri()), FIXTURE_VENDORED)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("parsing npm latest dist-tag JSON"));
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_on_connection_refused() {
        // Hold the listener until the fetch connects so a parallel
        // wiremock server can't reclaim the port between bind and connect
        // (the bind-then-drop race in issue #861). The accept task closes
        // the connection immediately, so reqwest's `send().await` fails
        // before any HTTP response can arrive — exercising the
        // `fetching npm registry` context wrapper.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept_task = tokio::spawn(async move { listener.accept().await.is_ok() });
        let url = format!("http://127.0.0.1:{port}/latest");
        let err = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            fetch_drift_report_from_url(&url, FIXTURE_VENDORED),
        )
        .await
        .expect("the fetch timed out")
        .unwrap_err();
        // The connection closes only when the accept task ends, so a fetch
        // that saw it close has let the task finish. A fetch that never
        // reached the listener (as when the machine runs out of local ports)
        // fails with the same context, but would leave the task waiting
        // forever for an accept that never comes (rust-works/jiraiya#435), so
        // the task is awaited only once it has finished.
        assert!(
            accept_task.is_finished(),
            "the fetch never reached the server: {err:#}"
        );
        assert!(accept_task.await.unwrap(), "the accept failed");
        assert!(
            err.to_string().contains("fetching npm registry"),
            "unexpected error: {err}"
        );
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_on_npm_5xx() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let err =
            fetch_drift_report_from_url(&format!("{}/latest", server.uri()), FIXTURE_VENDORED)
                .await
                .unwrap_err();
        assert!(err
            .to_string()
            .contains("non-2xx status for latest dist-tag"));
    }

    #[tokio::test]
    async fn fetch_drift_report_from_url_errors_on_tarball_5xx() {
        let server = wiremock::MockServer::start().await;
        let tarball_url = format!("{}/-/x.tgz", server.uri());
        wiremock::Mock::given(wiremock::matchers::path("/latest"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "version": "1.0.0",
                "dist": {"tarball": tarball_url}
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path("/-/x.tgz"))
            .respond_with(wiremock::ResponseTemplate::new(503))
            .mount(&server)
            .await;
        let err =
            fetch_drift_report_from_url(&format!("{}/latest", server.uri()), FIXTURE_VENDORED)
                .await
                .unwrap_err();
        assert!(err.to_string().contains("non-2xx status"));
    }
}
