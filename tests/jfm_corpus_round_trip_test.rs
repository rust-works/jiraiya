//! ADF → JFM → ADF round trips over a directory of real ADF bodies.
//!
//! `jfm_schema_round_trip_test.rs` builds documents from the schema. This runs
//! the same check on ADF that Atlassian's servers stored and returned, which
//! holds shapes nobody wrote a generator for. It reads every `*.json` file
//! under the directory named by `JIRAIYA_ROUND_TRIP_CORPUS`, each one an ADF
//! document (a Confluence `adf/<id>.json`, or a Jira description).
//!
//! The corpus is not kept in the repository: bodies from a live site can hold
//! account IDs and URLs. The test is `#[ignore]`d and does nothing without the
//! variable, so it never fails a run that has no corpus.
//!
//! ```text
//! JIRAIYA_ROUND_TRIP_CORPUS=~/fixtures/adf \
//!     cargo test --test jfm_corpus_round_trip_test -- --ignored --nocapture
//! ```
//!
//! A document must come back with the same content as
//! `adf_compare::same_document` sees it, as in the schema-driven test. The
//! run also reports how much of the corpus JFM holds only as raw JSON, as
//! `adf-unsupported`: a document that survives that way is intact but cannot
//! be edited as Markdown.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jiraiya::atlassian::adf::AdfDocument;
use jiraiya::atlassian::adf_compare::same_document;
use jiraiya::atlassian::convert::{adf_to_markdown, markdown_to_adf};
use jiraiya::atlassian::warnings;
use serde_json::Value;

fn json_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = entries.flatten().map(|e| e.path()).collect();
    entries.sort();
    for path in entries {
        if path.is_dir() {
            json_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "json") {
            out.push(path);
        }
    }
}

/// The first place two values differ, as a path.
fn first_difference(left: &Value, right: &Value, path: &str) -> Option<String> {
    match (left, right) {
        (Value::Object(lo), Value::Object(ro)) => {
            let ty = lo.get("type").and_then(Value::as_str).unwrap_or("");
            let here = if ty.is_empty() {
                path.to_string()
            } else {
                format!("{path}/{ty}")
            };
            for key in lo.keys().chain(ro.keys()) {
                match (lo.get(key), ro.get(key)) {
                    (Some(lv), Some(rv)) => {
                        if let Some(d) = first_difference(lv, rv, &format!("{here}.{key}")) {
                            return Some(d);
                        }
                    }
                    (Some(_), None) => return Some(format!("{here}: lost `{key}`")),
                    (None, Some(_)) => return Some(format!("{here}: gained `{key}`")),
                    (None, None) => {}
                }
            }
            None
        }
        (Value::Array(la), Value::Array(ra)) if la.len() == ra.len() => la
            .iter()
            .zip(ra)
            .find_map(|(lv, rv)| first_difference(lv, rv, path)),
        (Value::Array(x), Value::Array(y)) => {
            Some(format!("{path}: {} children became {}", x.len(), y.len()))
        }
        _ if left == right => None,
        _ => Some(format!("{path}: value changed")),
    }
}

#[test]
#[ignore = "needs a directory of ADF bodies: set JIRAIYA_ROUND_TRIP_CORPUS"]
fn a_corpus_of_real_bodies_round_trips() {
    let Ok(dir) = std::env::var("JIRAIYA_ROUND_TRIP_CORPUS") else {
        eprintln!("JIRAIYA_ROUND_TRIP_CORPUS is not set: nothing to check");
        return;
    };
    let mut files = Vec::new();
    json_files(Path::new(&dir), &mut files);
    // inventory.json and the like are not documents.
    let mut docs: Vec<(PathBuf, AdfDocument)> = Vec::new();
    for file in files {
        let text = std::fs::read_to_string(&file).unwrap();
        if let Ok(doc) = AdfDocument::from_json_str(&text) {
            if doc.doc_type == "doc" && !doc.content.is_empty() {
                docs.push((file, doc));
            }
        }
    }
    assert!(!docs.is_empty(), "no ADF documents under {dir}");

    let (mut identical, mut normalised, mut unsupported_docs) = (0, 0, 0);
    let mut unsupported_nodes = 0;
    let mut changed: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let mut set_aside: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (file, doc) in &docs {
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        let ((jfm, parsed), warned) = warnings::collect_sync(|| {
            let jfm = adf_to_markdown(doc).unwrap();
            let parsed = markdown_to_adf(&jfm);
            (jfm, parsed)
        });
        let held = jfm.matches("adf-unsupported").count();
        if held > 0 {
            unsupported_docs += 1;
            unsupported_nodes += held;
        }
        let parsed = match parsed {
            Ok(parsed) => parsed,
            Err(err) => {
                changed
                    .entry(format!("does not parse back: {err}"))
                    .or_default()
                    .push(name);
                continue;
            }
        };
        let expected = serde_json::to_value(doc).unwrap();
        let got = serde_json::to_value(&parsed).unwrap();
        if parsed == *doc {
            identical += 1;
        } else if same_document(Some(&expected), Some(&got)) {
            normalised += 1;
            let why = first_difference(&expected, &got, "").unwrap_or_default();
            set_aside.entry(why).or_default().push(name);
        } else {
            let why =
                first_difference(&expected, &got, "").unwrap_or_else(|| "differs".to_string());
            let note = if warned.is_empty() {
                why
            } else {
                format!("{why} (with {} warnings)", warned.len())
            };
            changed.entry(note).or_default().push(name);
        }
    }

    println!(
        "\n{} documents: {identical} identical, {normalised} normalised, {} changed",
        docs.len(),
        changed.values().map(Vec::len).sum::<usize>()
    );
    println!(
        "{unsupported_docs} documents hold {unsupported_nodes} nodes only as adf-unsupported JSON"
    );
    for (why, names) in &set_aside {
        println!("  set aside {:>3}  {why}  e.g. {}", names.len(), names[0]);
    }
    for (why, names) in &changed {
        println!("  {:>3}  {why}\n         e.g. {}", names.len(), names[0]);
    }
    assert!(
        changed.is_empty(),
        "{} documents changed in content",
        changed.values().map(Vec::len).sum::<usize>()
    );
}
