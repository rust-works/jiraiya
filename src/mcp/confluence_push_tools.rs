//! MCP tool handler for publishing a local Markdown folder as a Confluence page
//! tree (`confluence_push`, mirroring `jiraiya confluence push`).

use anyhow::{Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::cancel::{tool_error_or_cancelled, TaskCall};
use super::local_path::resolve_local_path;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result};
use super::warnings_yaml::{prepend_warnings_key, warnings_key_len};
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_push::{
    apply_push, plan_push, PlannedPage, PushCounts, PushOptions, PushPlan, PushReport, PUSH_MCP,
};
use crate::atlassian::pasted_url::offline_reason;
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `confluence_push` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct ConfluencePushParams {
    /// Local directory containing Markdown (`.md`) files to publish as a
    /// Confluence page tree. A leading `~` names the home directory and a
    /// relative path resolves against the server's working directory.
    pub input_dir: String,
    /// Target Confluence space key (e.g. `"ENG"`). Overrides frontmatter and
    /// `manifest.json`; required when neither gives a space key.
    #[serde(default)]
    pub space_key: Option<String>,
    /// ID of the Confluence page or folder to place top-level pages of
    /// `input_dir` under. Omit to create new top-level pages at the space top.
    #[serde(default)]
    pub parent_id: Option<String>,
    /// Optional prefix prepended to every resolved page title.
    #[serde(default)]
    pub title_prefix: Option<String>,
    /// Optional version message stored on pages updated during this push
    /// (unchanged pages are skipped). Cannot be blank.
    #[serde(default)]
    pub version_message: Option<String>,
    /// Overwrites existing pages even when their Confluence version moved past
    /// the version recorded in `manifest.json` or frontmatter. Defaults to `false`.
    #[serde(default)]
    pub ignore_version: bool,
    /// Allows updates that drop open inline-comment highlights, detaching them
    /// from the text. Defaults to `false`.
    #[serde(default)]
    pub detach_comments: bool,
    /// Allows updates to published pages whose draft in the Confluence editor
    /// differs from the published page, discarding unpublished changes.
    /// Defaults to `false`.
    #[serde(default)]
    pub overwrite_editor_draft: bool,
    /// Allows bodies holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`) or cross-page stored file media on new pages.
    /// Defaults to `false`.
    #[serde(default)]
    pub unlink_media: bool,
    /// Validates the folder, checks Confluence (or validates locally when no
    /// credentials are configured), and returns planned creates, updates (with
    /// attachment actions and unified JFM diffs) and unchanged pages without
    /// writing anything or modifying `manifest.json`. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Debug, Serialize)]
struct DryRunYaml<'a> {
    dry_run: bool,
    space_key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    space_id: Option<&'a str>,
    input_dir: String,
    manifest_path: String,
    counts: &'a PushCounts,
    pages: &'a [PlannedPage],
}

fn render_dry_run_yaml(plan: &PushPlan, extra_warnings: &[String]) -> Result<String> {
    let payload = DryRunYaml {
        dry_run: true,
        space_key: &plan.space_key,
        space_id: plan.space_id.as_deref(),
        input_dir: plan.input_dir.display().to_string(),
        manifest_path: plan.manifest_path.display().to_string(),
        counts: &plan.counts,
        pages: &plan.pages,
    };
    let yaml = serde_norway::to_string(&payload)
        .context("Failed to serialize dry-run push plan as YAML")?;
    let mut all_warnings = extra_warnings.to_vec();
    all_warnings.extend(plan.warnings.iter().cloned());
    Ok(prepend_warnings_key(&all_warnings, yaml))
}

fn render_applied_yaml(report: &PushReport) -> Result<String> {
    let mut stripped = report.clone();
    let warnings = std::mem::take(&mut stripped.warnings);
    let yaml =
        serde_norway::to_string(&stripped).context("Failed to serialize push report as YAML")?;
    Ok(prepend_warnings_key(&warnings, yaml))
}

/// Byte range of `yaml` protected from response-size truncation: everything
/// after any leading `warnings:` list down to `pages:`, so `space_key`,
/// `manifest_path`, `counts`, `created_ids` and `updated_ids` stay whole.
fn push_record_range(yaml: &str) -> std::ops::Range<usize> {
    let start = warnings_key_len(yaml);
    let end = yaml[start..]
        .find("\npages:")
        .map_or(yaml.len(), |offset| start + offset + 1);
    start..end
}

fn progress_note(report: &PushReport) -> String {
    let list = |ids: &[String]| {
        if ids.is_empty() {
            "none".to_string()
        } else {
            ids.join(", ")
        }
    };
    format!(
        "Pushed {} to space {}. Created: {}. Updated: {}. Unchanged: {}",
        report.input_dir,
        report.space_key,
        list(&report.created_ids),
        list(&report.updated_ids),
        report.counts.unchanged
    )
}

async fn run_confluence_push(params: ConfluencePushParams) -> Result<String> {
    let input_dir = resolve_local_path(&params.input_dir, "input_dir")?;
    let options = PushOptions {
        input_dir,
        space_key: params.space_key,
        parent_id: params.parent_id,
        title_prefix: params.title_prefix,
        version_message: params.version_message,
        ignore_version: params.ignore_version,
        detach_comments: params.detach_comments,
        overwrite_editor_draft: params.overwrite_editor_draft,
        unlink_media: params.unlink_media,
        hints: PUSH_MCP,
    };

    if params.dry_run {
        let mut offline_warnings = Vec::new();
        let api = match create_client() {
            Ok((client, _)) => Some(ConfluenceApi::new(client)),
            Err(err) => {
                let err = offline_reason(err)?;
                offline_warnings.push(format!(
                    "the site was not read ({err:#}); checking the local folder alone"
                ));
                None
            }
        };
        let plan = Box::pin(plan_push(api.as_ref(), options)).await?;
        return render_dry_run_yaml(&plan, &offline_warnings);
    }

    let task = TaskCall::current();
    let (client, _) = create_client()?;
    let api = ConfluenceApi::new(client);
    let plan = task
        .read_before_submitting(Box::pin(plan_push(Some(&api), options)))
        .await?;
    task.check_not_cancelled()?;
    let report = Box::pin(apply_push(&api, plan, |_| {})).await?;
    task.record(progress_note(&report));
    render_applied_yaml(&report)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `confluence_push_tool_router` fn.
#[tool_router(router = confluence_push_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: publish a local Markdown folder as a Confluence page tree.
    #[tool(
        description = "Publish a local directory of JFM/Markdown (`.md`) files to Confluence Cloud \
                       as a page tree (the publishing counterpart to `confluence_download`). Walks \
                       `input_dir` in parent-before-child order (`index.md`, sibling `.md` files, \
                       and nested `<sub/>/index.md` or `<sub/>.md` pairs; `confluence_download` \
                       directories work directly), creating new pages and updating pages tracked \
                       in `manifest.json`. \
                       Titles resolve from frontmatter `title`, then a leading `# Heading` \
                       (stripped from the body when used as the title), then the filename or \
                       directory stem, with optional `title_prefix`. \
                       Local images (`![alt](relative/path.png)`) inside `input_dir`, on a line of \
                       their own or among text, are uploaded (or updated when their SHA-256 \
                       changes) as attachments on their page and rewritten to Confluence `file` \
                       media nodes (inline media among text); relative `.md` \
                       links between pages in `input_dir` are rewritten to their Confluence page \
                       URLs. An image is uploaded only if given by a relative path with an \
                       image extension, naming a regular file (not a symbolic link) inside \
                       `input_dir` of at most 25 MiB; any other fails the call, dry runs \
                       included, before anything is uploaded or written. Re-pushing an unchanged folder skips unchanged attachments and pages \
                       without creating new versions. \
                       Updates check version conflicts against `manifest.json`/frontmatter \
                       (`ignore_version: true` overrides), open inline-comment anchors \
                       (`detach_comments: true` overrides), and unpublished editor drafts \
                       (`overwrite_editor_draft: true` overrides). \
                       Set `dry_run: true` first to validate all local files, check Confluence \
                       titles/parents/anchors/drafts, and return planned creates, attachment \
                       actions and unified JFM diffs without writing anything. \
                       Confluence Cloud only. Mirrors `jiraiya confluence push --force`.",
        annotations(
            title = "Push Confluence page tree",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn confluence_push(
        &self,
        Parameters(params): Parameters<ConfluencePushParams>,
    ) -> Result<CallToolResult, McpError> {
        let dry_run = params.dry_run;
        let yaml = run_confluence_push(params)
            .await
            .map_err(tool_error_or_cancelled)?;
        Ok(if dry_run {
            build_truncated_result(yaml)
        } else {
            let record = push_record_range(&yaml);
            build_record_result(yaml, record)
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;

    use serde_json::{json, Value};
    use tempfile::TempDir;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::interrupt::test_support::cancelled;
    use crate::mcp::cancel::with_task_call;
    use crate::mcp::truncate::capping;

    fn text(result: &CallToolResult) -> String {
        result.content[0].as_text().unwrap().text.clone()
    }

    #[tokio::test]
    async fn offline_and_connected_dry_run_and_apply_work_over_mcp() {
        let dir = TempDir::new().unwrap();
        fs::write(
            dir.path().join("index.md"),
            "---\nspace_key: OTHER\n---\n# Root Page\n\nBody text.\n",
        )
        .unwrap();

        let server = JiraiyaServer::new();

        // 1. Offline dry-run without credentials emits warning + plan YAML:
        {
            let guard = EnvGuard::take();
            let _home = guard.clear_credentials();
            let res = server
                .confluence_push(Parameters(ConfluencePushParams {
                    input_dir: dir.path().display().to_string(),
                    space_key: Some("ENG".to_string()),
                    dry_run: true,
                    ..Default::default()
                }))
                .await
                .unwrap();
            let yaml_str = text(&res);
            let parsed: Value = serde_norway::from_str(&yaml_str).unwrap();
            assert_eq!(parsed["dry_run"], true);
            assert_eq!(parsed["space_key"], "ENG");
            assert_eq!(parsed["counts"]["created"], 1);
            assert!(parsed["warnings"][0]
                .as_str()
                .unwrap()
                .contains("the site was not read"));
        }

        // 2. Connected dry-run + full push + response-cap truncation + cancellation:
        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [{"id": "100", "key": "ENG", "name": "Eng"}]
            })))
            .mount(&site)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/100/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .mount(&site)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "2001",
                "title": "Root Page",
                "status": "current",
                "spaceId": "100",
                "version": {"number": 1}
            })))
            .mount(&site)
            .await;

        let guard = EnvGuard::take();
        let _home = guard.set_credentials(&site.uri());

        // Pre-cancelled TaskCall changes nothing:
        let cancelled_err = with_task_call(
            TaskCall::with_token(cancelled()),
            server.confluence_push(Parameters(ConfluencePushParams {
                input_dir: dir.path().display().to_string(),
                space_key: Some("ENG".to_string()),
                ..Default::default()
            })),
        )
        .await
        .unwrap_err();
        assert!(
            cancelled_err.message.contains("cancelled"),
            "{cancelled_err:?}"
        );

        // Connected dry-run:
        let dry_res = server
            .confluence_push(Parameters(ConfluencePushParams {
                input_dir: dir.path().display().to_string(),
                space_key: Some("ENG".to_string()),
                dry_run: true,
                ..Default::default()
            }))
            .await
            .unwrap();
        let dry_val: Value = serde_norway::from_str(&text(&dry_res)).unwrap();
        assert_eq!(dry_val["space_id"], "100");
        assert_eq!(dry_val["counts"]["created"], 1);

        // Connected apply under a tiny response cap: `space_key`..`created_ids` stay whole while `warnings:` and `pages:` cut!
        let _cap = capping::cap_responses_at(10);
        let apply_res = server
            .confluence_push(Parameters(ConfluencePushParams {
                input_dir: dir.path().display().to_string(),
                space_key: Some("ENG".to_string()),
                ..Default::default()
            }))
            .await
            .unwrap();
        let cut = text(&apply_res);
        assert!(cut.contains("space_key: ENG"), "{cut}");
        assert!(
            cut.contains("created_ids:\n- '2001'") || cut.contains("created_ids:\n  - '2001'"),
            "{cut}"
        );
        assert!(!cut.contains("pages:\n"), "{cut}");
    }

    #[test]
    fn progress_note_and_record_range_handle_all_shapes() {
        let report_created = PushReport {
            space_key: "ENG".to_string(),
            space_id: "100".to_string(),
            input_dir: "/tmp/docs".to_string(),
            manifest_path: "/tmp/docs/manifest.json".to_string(),
            counts: PushCounts {
                total: 2,
                created: 1,
                updated: 0,
                unchanged: 1,
                attachments_uploaded: 0,
                attachments_updated: 0,
            },
            created_ids: vec!["101".to_string()],
            updated_ids: Vec::new(),
            pages: Vec::new(),
            warnings: Vec::new(),
        };
        assert_eq!(
            progress_note(&report_created),
            "Pushed /tmp/docs to space ENG. Created: 101. Updated: none. Unchanged: 1"
        );

        let report_updated = PushReport {
            created_ids: Vec::new(),
            updated_ids: vec!["201".to_string(), "202".to_string()],
            ..report_created
        };
        assert_eq!(
            progress_note(&report_updated),
            "Pushed /tmp/docs to space ENG. Created: none. Updated: 201, 202. Unchanged: 1"
        );

        let without_pages = "warnings:\n- w1\nspace_key: ENG\ncounts:\n  total: 0\n";
        let range = push_record_range(without_pages);
        assert_eq!(
            &without_pages[range],
            "space_key: ENG\ncounts:\n  total: 0\n"
        );
    }

    #[tokio::test]
    async fn router_dispatches_confluence_push_and_surfaces_validation_errors() {
        use rmcp::{model::CallToolRequestParams, service::ServiceExt};

        let dir = TempDir::new().unwrap();
        fs::write(dir.path().join("index.md"), "# Router Page\n\nBody.\n").unwrap();

        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();

        let (server_io, client_io) = tokio::io::duplex(64 * 1024);
        let (mcp, client) =
            tokio::join!(JiraiyaServer::new().serve(server_io), ().serve(client_io));
        let (_mcp, client) = (mcp.unwrap(), client.unwrap());

        let ok_res = client
            .call_tool(
                CallToolRequestParams::new("confluence_push").with_arguments(
                    json!({
                        "input_dir": dir.path().display().to_string(),
                        "space_key": "ENG",
                        "dry_run": true,
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await
            .unwrap();
        assert_ne!(ok_res.is_error, Some(true));
        assert!(text(&ok_res).contains("Router Page"));

        let missing_dir = dir.path().join("does-not-exist");
        let err_res = client
            .call_tool(
                CallToolRequestParams::new("confluence_push").with_arguments(
                    json!({
                        "input_dir": missing_dir.display().to_string(),
                        "space_key": "ENG",
                        "dry_run": true,
                    })
                    .as_object()
                    .unwrap()
                    .clone(),
                ),
            )
            .await;
        match err_res {
            Err(_) => {}
            Ok(res) => assert_eq!(res.is_error, Some(true)),
        }
    }
}
