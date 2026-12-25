//! Shared helper for the `dry_run` parameter on mutating Atlassian MCP tools.
//!
//! When a mutating create/write/link tool such as `jira_create`, `jira_write`,
//! `jira_edit`, the `jira_link_{create,parent,remove}` tools, `confluence_create`,
//! or `confluence_write` is called with `dry_run: true`, it resolves and
//! validates as the call itself would and returns the **would-be HTTP request**
//! (method, path, body) as YAML instead of sending the mutation. This lets an AI
//! agent check required fields and JFM→ADF formatting before committing an
//! irreversible mutation — the MCP-side mirror of the CLI's `--dry-run` flag
//! (see issue #1048).
//!
//! A dry run sends no write, but it is not always offline: where there is
//! something to check, such as custom field names and option values or the target
//! page, it first makes the same read-only requests as the call itself.
//!
//! Other tools expose dry-run previews without this HTTP-request helper. For
//! example, `confluence_comment_reanchor` computes a comment move preview.
//!
//! The preview is rendered as YAML (the AI-friendly default per ADR-0001 /
//! ADR-0002) rather than printed, since the MCP server speaks JSON-RPC over
//! stdout and must never write to it directly.

use anyhow::{Context, Result};
use serde::Serialize;

use crate::atlassian::delete_target::capitalised;

/// A preview of the HTTP request a mutating tool would send, returned in place
/// of performing it when `dry_run: true`.
#[derive(Debug, Serialize)]
struct DryRunRequest {
    /// Always `true` — marks the output as a dry-run preview.
    dry_run: bool,
    /// What the call would do, naming its target, where the dry run read it
    /// (a delete's, rust-works/jiraiya#490).
    #[serde(skip_serializing_if = "Option::is_none")]
    outcome: Option<String>,
    /// HTTP method that would be used (e.g. `POST`, `PUT`, `DELETE`).
    method: &'static str,
    /// API path that would be hit, relative to the instance URL.
    path: String,
    /// Request body that would be sent. `None` for bodyless requests
    /// (e.g. link removal).
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<serde_json::Value>,
    /// Warnings about the request that would not stop it.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    warnings: Vec<String>,
    /// What the call may still be refused for, not checked by the dry run.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    not_checked: Vec<String>,
}

/// Renders a would-be request as YAML. `serde_json::Value` serializes cleanly
/// as nested YAML, so an ADF body renders inline and readably.
pub fn dry_run_request_yaml(
    method: &'static str,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<String> {
    render(DryRunRequest {
        dry_run: true,
        outcome: None,
        method,
        path,
        body,
        warnings: Vec::new(),
        not_checked: Vec::new(),
    })
}

/// [`dry_run_request_yaml`] with an `outcome` line saying what the request
/// would do, for a dry run that read its target to name it.
pub fn dry_run_outcome_yaml(
    outcome: String,
    method: &'static str,
    path: String,
    body: Option<serde_json::Value>,
) -> Result<String> {
    render(DryRunRequest {
        dry_run: true,
        outcome: Some(outcome),
        method,
        path,
        body,
        warnings: Vec::new(),
        not_checked: Vec::new(),
    })
}

/// [`dry_run_outcome_yaml`] for a dry run that checked what the call would be
/// refused for: `warnings` that would not stop it, and what was `not_checked`.
pub fn dry_run_checked_yaml(
    outcome: String,
    method: &'static str,
    path: String,
    body: Option<serde_json::Value>,
    warnings: Vec<String>,
    not_checked: Vec<String>,
) -> Result<String> {
    render(DryRunRequest {
        dry_run: true,
        outcome: Some(outcome),
        method,
        path,
        body,
        warnings,
        not_checked,
    })
}

/// The dry run of a delete of `target`, as read: an `outcome` naming it, and
/// the `DELETE` of `path` the call would send.
pub fn dry_run_delete_yaml(target: &str, path: String) -> Result<String> {
    dry_run_outcome_yaml(
        format!("{} would be deleted.", capitalised(target)),
        "DELETE",
        path,
        None,
    )
}

/// [`dry_run_requests_yaml`] of a `DELETE` of each of `paths`.
pub fn dry_run_deletes_yaml(outcome: String, paths: Vec<String>) -> Result<String> {
    dry_run_requests_yaml(outcome, "DELETE", paths)
}

/// A dry run of a call that can send several requests, in order: `dry_run:
/// true`, the `outcome`, and the `requests`, `method` on each of `paths`.
/// Their bodies are not shown.
pub fn dry_run_requests_yaml(
    outcome: String,
    method: &'static str,
    paths: Vec<String>,
) -> Result<String> {
    #[derive(Serialize)]
    struct Requests {
        dry_run: bool,
        outcome: String,
        requests: Vec<Request>,
    }
    #[derive(Serialize)]
    struct Request {
        method: &'static str,
        path: String,
    }
    serde_norway::to_string(&Requests {
        dry_run: true,
        outcome,
        requests: paths
            .into_iter()
            .map(|path| Request { method, path })
            .collect(),
    })
    .context("Failed to serialize dry-run preview as YAML")
}

/// A dry run of a call whose several requests differ, in order: `dry_run:
/// true`, the `outcome`, the `requests` with their bodies, and what was
/// `not_checked`.
pub fn dry_run_sequence_yaml(
    outcome: String,
    requests: Vec<impl Serialize>,
    not_checked: Vec<String>,
) -> Result<String> {
    #[derive(Serialize)]
    struct Sequence<T> {
        dry_run: bool,
        outcome: String,
        requests: Vec<T>,
        not_checked: Vec<String>,
    }
    serde_norway::to_string(&Sequence {
        dry_run: true,
        outcome,
        requests,
        not_checked,
    })
    .context("Failed to serialize dry-run preview as YAML")
}

/// [`dry_run_no_change_yaml`] with the outcome as a short verdict and a
/// `detail` saying more.
pub fn dry_run_skipped_yaml(outcome: &str, detail: String) -> Result<String> {
    #[derive(Serialize)]
    struct Skipped<'a> {
        dry_run: bool,
        outcome: &'a str,
        changed: bool,
        detail: String,
    }
    serde_norway::to_string(&Skipped {
        dry_run: true,
        outcome,
        changed: false,
        detail,
    })
    .context("Failed to serialize dry-run preview as YAML")
}

/// A dry run that read its target and found nothing to change, so it would
/// send no request: `dry_run: true`, an `outcome` saying why, and
/// `changed: false`.
pub fn dry_run_no_change_yaml(outcome: String) -> Result<String> {
    #[derive(Serialize)]
    struct NoChange {
        dry_run: bool,
        outcome: String,
        changed: bool,
    }
    serde_norway::to_string(&NoChange {
        dry_run: true,
        outcome,
        changed: false,
    })
    .context("Failed to serialize dry-run preview as YAML")
}

fn render(req: DryRunRequest) -> Result<String> {
    serde_norway::to_string(&req).context("Failed to serialize dry-run preview as YAML")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn renders_method_path_and_body() {
        let yaml = dry_run_request_yaml(
            "POST",
            "/rest/api/3/issue".to_string(),
            Some(serde_json::json!({ "fields": { "summary": "Hi" } })),
        )
        .unwrap();
        assert!(yaml.contains("dry_run: true"));
        assert!(yaml.contains("method: POST"));
        assert!(yaml.contains("path: /rest/api/3/issue"));
        assert!(yaml.contains("summary: Hi"));
    }

    #[test]
    fn puts_the_outcome_after_the_marker() {
        let yaml = dry_run_outcome_yaml(
            "Link 42 would be removed.".to_string(),
            "DELETE",
            "/rest/api/3/issueLink/42".to_string(),
            None,
        )
        .unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Link 42 would be removed.\nmethod: DELETE\n\
             path: /rest/api/3/issueLink/42\n"
        );
    }

    #[test]
    fn a_dry_run_with_nothing_to_change_sends_no_request() {
        let yaml = dry_run_no_change_yaml("Nothing would be removed.".to_string()).unwrap();
        assert_eq!(
            yaml,
            "dry_run: true\noutcome: Nothing would be removed.\nchanged: false\n"
        );
    }

    #[test]
    fn omits_body_when_none() {
        let yaml =
            dry_run_request_yaml("DELETE", "/rest/api/3/issueLink/42".to_string(), None).unwrap();
        assert!(yaml.contains("method: DELETE"));
        assert!(yaml.contains("path: /rest/api/3/issueLink/42"));
        assert!(!yaml.contains("body"));
    }
}
