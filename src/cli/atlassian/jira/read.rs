//! CLI command for reading JIRA issues.

use anyhow::{Context, Result};
use clap::Parser;
use serde::Serialize;

use crate::atlassian::adf_patch::SectionSelector;
use crate::atlassian::api::AtlassianApi;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{ids_to_key_by, resolve_rich_text_read_field};
use crate::atlassian::document::issue_to_jfm_document_keyed;
use crate::atlassian::jira_api::{jira_content_item, JiraApi};
use crate::atlassian::jira_bulk_read::{BulkEntry, BulkOutcome};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{FieldSelection, JiraIssue};
use crate::atlassian::section_view::JiraSectionTarget;
use crate::cli::atlassian::format::{ContentFormat, JiraContentFormat};
use crate::cli::atlassian::helpers::{
    create_client, issue_fields_value, output_text, run_read, run_read_jira_with_fields,
};
use crate::cli::atlassian::jira::wiki;
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::section::{output_section, output_section_for, SectionArgs};
use crate::cli::atlassian::web::{self, WebArgs};
use crate::utils::terminal::{safe_eprintln, Document};

/// Fetches one or more JIRA issues and outputs them as JFM markdown or ADF
/// JSON.
#[derive(Parser)]
pub struct ReadCommand {
    /// JIRA issue keys (e.g., PROJ-123), one or more, separated by spaces or
    /// commas. Each also takes the issue's URL.
    // Split by [`listed_keys`], not by clap, so that the parser sees where a
    // comma stands in a URL.
    #[arg(required = true, num_args = 1.., value_parser = pasted_url::issue_keys)]
    pub keys: Vec<String>,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH", conflicts_with_all = ["web", "print"])]
    pub out_file: Option<String>,

    /// Deprecated: use `--out-file` instead.
    #[arg(long = "output", hide = true, conflicts_with_all = ["web", "print"])]
    pub output: Option<String>,

    /// Output format. `wiki` gives one issue's description alone, as Jira
    /// Server and Data Center hold it, and works only there.
    #[arg(long, value_enum, default_value_t = JiraContentFormat::Jfm, conflicts_with_all = ["web", "print"])]
    pub format: JiraContentFormat,

    /// Custom fields to include (comma-separated). Each entry may be a
    /// field ID (e.g. `customfield_10088`) or a human name (e.g.
    /// `"Acceptance Criteria"`).
    #[arg(long, value_delimiter = ',', conflicts_with_all = ["section", "web", "print"])]
    pub fields: Vec<String>,

    /// Include every custom field populated on the issue.
    #[arg(long, conflicts_with_all = ["fields", "section", "web", "print"])]
    pub all_fields: bool,

    /// Rich-text field whose section `--section` reads instead of the
    /// description, by field ID (e.g. `customfield_10088`) or display name
    /// (e.g. `"Acceptance Criteria"`, `"Environment"`).
    #[arg(
        long,
        value_name = "FIELD",
        requires = "section",
        conflicts_with_all = ["fields", "all_fields", "web", "print"]
    )]
    pub field: Option<String>,

    /// `--web` and `--print`. Several keys open as one issue search.
    #[command(flatten)]
    pub web: WebArgs,

    /// `--section`, `--level` and `--occurrence`: reads one section of the
    /// description (or of `--field`) of one issue.
    #[command(flatten)]
    pub section: SectionArgs,
}

impl ReadCommand {
    /// Fetches the issue and outputs it.
    pub async fn execute(mut self) -> Result<()> {
        if let Some(output) = self.output.take() {
            eprintln!("warning: --output is deprecated; use --out-file instead");
            self.out_file = Some(output);
        }

        let keys = listed_keys(&self.keys);
        if keys.is_empty() {
            anyhow::bail!("No issue keys provided. Pass one or more keys, e.g. PROJ-1 PROJ-2");
        }
        let Some(format) = self.format.converted() else {
            return self.execute_wiki(&keys, create_client).await;
        };
        let section = self.section.selector(&format)?;
        if section.is_some() && keys.len() > 1 {
            anyhow::bail!("--section reads one issue: give one key");
        }

        let (client, instance_url) = create_client()?;
        if self.web.web {
            return web::open_url(&web::issues_url(&instance_url, &keys)?, self.web.print);
        }
        if let Some(selector) = section {
            return run_read_section(
                client,
                &keys[0],
                &selector,
                self.field.as_deref(),
                self.out_file.as_deref(),
                &instance_url,
            )
            .await;
        }

        let selection = if self.all_fields {
            Some(FieldSelection::All)
        } else if !self.fields.is_empty() {
            Some(FieldSelection::Named(self.fields.clone()))
        } else {
            None
        };

        if keys.len() > 1 {
            return run_read_many(
                &client,
                &instance_url,
                &keys,
                &format,
                selection,
                self.out_file.as_deref(),
            )
            .await;
        }
        let key = &keys[0];
        if let Some(sel) = selection {
            run_read_jira_with_fields(
                key,
                self.out_file.as_deref(),
                &format,
                sel,
                &client,
                &instance_url,
            )
            .await
        } else {
            let api = JiraApi::new(client);
            run_read(key, self.out_file.as_deref(), &format, &api, &instance_url).await
        }
    }

    /// `--format wiki`: the description of one issue, and nothing else.
    pub(super) async fn execute_wiki<F>(&self, keys: &[String], make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<(AtlassianClient, String)>,
    {
        let [key] = keys else {
            anyhow::bail!("--format wiki reads the description of one issue: give one key");
        };
        if !self.fields.is_empty()
            || self.all_fields
            || self.field.is_some()
            || self.section.section.is_some()
        {
            anyhow::bail!(
                "--format wiki reads the description alone: leave out --fields, --all-fields, \
                 --field and --section"
            );
        }
        let (client, _instance_url) = make_client()?;
        wiki::run_read_description(&client, key, self.out_file.as_deref()).await
    }
}

/// Fetches issue `key` and outputs the section `selector` names of its
/// description (or of `field`), to `out_file` or standard output.
pub(crate) async fn run_read_section(
    client: AtlassianClient,
    key: &str,
    selector: &SectionSelector,
    field: Option<&str>,
    out_file: Option<&str>,
    instance_url: &str,
) -> Result<()> {
    if let Some(field_arg) = field {
        client.require_jira_cloud(
            "Reading one section of a Jira rich-text field",
            ServerDcGap::RichText,
        )?;
        let resolved = resolve_rich_text_read_field(&client, key, field_arg, "--field").await?;
        let item = jira_content_item(resolved.issue_key, resolved.value);
        let target = JiraSectionTarget::Field {
            id: resolved.field_id,
            name: Some(resolved.field_name),
        };
        return output_section_for(&item, selector, &target, out_file, instance_url);
    }
    client.require_jira_cloud(
        "Reading one section of a Jira issue's description",
        ServerDcGap::RichText,
    )?;
    let item = JiraApi::new(client).get_content(key).await?;
    output_section(&item, selector, out_file, instance_url)
}

/// The keys of the command line's arguments, each of which may list several
/// with commas, as [`dedupe_keys`] leaves them.
fn listed_keys(args: &[String]) -> Vec<String> {
    let listed: Vec<String> = args
        .iter()
        .flat_map(|arg| arg.split(','))
        .map(str::to_string)
        .collect();
    dedupe_keys(&listed)
}

/// The keys given, trimmed, without blanks or repeats (the first occurrence
/// keeps its place).
pub(crate) fn dedupe_keys(keys: &[String]) -> Vec<String> {
    let mut unique: Vec<String> = Vec::new();
    for key in keys.iter().map(|k| k.trim()).filter(|k| !k.is_empty()) {
        if !unique.iter().any(|k| k == key) {
            unique.push(key.to_string());
        }
    }
    unique
}

/// Reads several issues with [`AtlassianClient::bulk_fetch_issues`] and
/// outputs them, to `out_file` or standard output.
///
/// JFM output is each issue's document in turn, separated by a blank line;
/// each document's frontmatter gives its `key`. ADF output is a JSON array
/// of `{key, adf}`, `adf` being what a read of that one issue outputs, and
/// `{key, error}` for a key that could not be read.
///
/// A key that could not be read does not stop the others: they are output,
/// and then the returned error names each failed key.
pub(crate) async fn run_read_many(
    client: &AtlassianClient,
    instance_url: &str,
    keys: &[String],
    format: &ContentFormat,
    selection: Option<FieldSelection>,
    out_file: Option<&str>,
) -> Result<()> {
    let selected = selection.is_some();
    let all_fields = matches!(selection, Some(FieldSelection::All));
    let entries = client
        .bulk_fetch_issues(keys, selection.unwrap_or_default())
        .await?;

    let (text, document, failure) = match format {
        ContentFormat::Jfm => {
            let rendered = render_jfm(client, entries, instance_url, all_fields).await;
            let documents: Vec<&str> = rendered
                .iter()
                .filter_map(|entry| match &entry.outcome {
                    BulkOutcome::Read(document) => Some(document.as_str()),
                    BulkOutcome::Failed(_) => None,
                })
                .collect();
            let failure = bulk_failure_error(&rendered);
            (documents.join("\n"), Document::Text, failure)
        }
        ContentFormat::Adf => {
            let items: Vec<AdfItem> = entries
                .iter()
                .map(|entry| AdfItem {
                    key: &entry.key,
                    adf: match &entry.outcome {
                        BulkOutcome::Read(issue) => Some(issue_adf_value(issue, selected)),
                        BulkOutcome::Failed(_) => None,
                    },
                    error: match &entry.outcome {
                        BulkOutcome::Read(_) => None,
                        BulkOutcome::Failed(error) => Some(error),
                    },
                })
                .collect();
            let text =
                serde_json::to_string_pretty(&items).context("Failed to serialize ADF JSON")?;
            (text, Document::Json, bulk_failure_error(&entries))
        }
    };
    output_text(&text, document, out_file)?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }

    match failure {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Renders each issue of a bulk read as a JFM document, keyed as a read of
/// that one issue keys it ([`ids_to_key_by`]). An issue that cannot be
/// rendered fails alone, so it does not stop the others.
pub(crate) async fn render_jfm(
    client: &AtlassianClient,
    entries: Vec<BulkEntry<JiraIssue>>,
    instance_url: &str,
    all_fields: bool,
) -> Vec<BulkEntry<String>> {
    let read = entries.iter().filter_map(|entry| match &entry.outcome {
        BulkOutcome::Read(issue) => Some(issue),
        BulkOutcome::Failed(_) => None,
    });
    let by_id = ids_to_key_by(client, read).await;
    entries
        .into_iter()
        .map(|entry| BulkEntry {
            outcome: match entry.outcome {
                BulkOutcome::Read(issue) => {
                    match issue_to_jfm_document_keyed(&issue, instance_url, &by_id, all_fields)
                        .and_then(|doc| doc.render())
                    {
                        Ok(document) => BulkOutcome::Read(document),
                        Err(err) => BulkOutcome::Failed(format!(
                            "the issue was read but could not be rendered as JFM: {err:#}"
                        )),
                    }
                }
                BulkOutcome::Failed(error) => BulkOutcome::Failed(error),
            },
            key: entry.key,
        })
        .collect()
}

/// One issue of a several-key ADF read.
#[derive(Serialize)]
struct AdfItem<'a> {
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    adf: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<&'a String>,
}

/// An issue in ADF form, as `jira read --format adf` outputs it: the
/// description, or, when fields were `selected`, a JSON object of the
/// description and each field, keyed by field ID.
pub(crate) fn issue_adf_value(issue: &JiraIssue, selected: bool) -> serde_json::Value {
    if selected {
        issue_fields_value(issue)
    } else {
        issue
            .description_adf
            .clone()
            .unwrap_or(serde_json::Value::Null)
    }
}

/// The error naming every key of a bulk read that could not be read, or
/// `None` when all were.
pub(crate) fn bulk_failure_error<T>(entries: &[BulkEntry<T>]) -> Option<anyhow::Error> {
    let failures: Vec<(&str, &str)> = entries
        .iter()
        .filter_map(|entry| match &entry.outcome {
            BulkOutcome::Failed(error) => Some((entry.key.as_str(), error.as_str())),
            BulkOutcome::Read(_) => None,
        })
        .collect();
    if failures.is_empty() {
        return None;
    }
    let mut message = format!(
        "Could not read {} of {} issues:",
        failures.len(),
        entries.len()
    );
    for (key, error) in failures {
        // Keep a multi-line reason under its key.
        let error = error.replace('\n', "\n    ");
        message.push_str(&format!("\n  {key}: {error}"));
    }
    Some(anyhow::anyhow!(message))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn read_command_struct_fields() {
        let cmd = ReadCommand {
            keys: vec!["PROJ-42".to_string()],
            out_file: Some("out.md".to_string()),
            output: None,
            format: JiraContentFormat::Adf,
            fields: vec![],
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert_eq!(cmd.keys, ["PROJ-42"]);
        assert_eq!(cmd.out_file.as_deref(), Some("out.md"));
        assert!(matches!(cmd.format, JiraContentFormat::Adf));
    }

    #[test]
    fn read_command_default_format() {
        let cmd = ReadCommand {
            keys: vec!["PROJ-1".to_string()],
            out_file: None,
            output: None,
            format: JiraContentFormat::default(),
            fields: vec![],
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert!(matches!(cmd.format, JiraContentFormat::Jfm));
        assert!(cmd.out_file.is_none());
        assert!(cmd.fields.is_empty());
        assert!(!cmd.all_fields);
    }

    #[test]
    fn read_command_with_field_selection() {
        let cmd = ReadCommand {
            keys: vec!["PROJ-9".to_string()],
            out_file: None,
            output: None,
            format: JiraContentFormat::Jfm,
            fields: vec!["customfield_10088".to_string(), "Sprint".to_string()],
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert_eq!(cmd.fields.len(), 2);
    }

    #[test]
    fn read_command_all_fields() {
        let cmd = ReadCommand {
            keys: vec!["PROJ-9".to_string()],
            out_file: None,
            output: None,
            format: JiraContentFormat::Jfm,
            fields: vec![],
            all_fields: true,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert!(cmd.all_fields);
    }

    #[tokio::test]
    async fn read_command_execute_folds_deprecated_output_flag() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        // The deprecated `--output` (file destination) is folded into
        // `out_file` with a warning before the credential-less client is built.
        let cmd = ReadCommand {
            keys: vec!["PROJ-1".to_string()],
            out_file: None,
            output: Some("issue.md".to_string()),
            format: JiraContentFormat::Jfm,
            fields: vec![],
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert!(cmd.execute().await.is_err());
    }

    // ── several keys ───────────────────────────────────────────────

    fn bulk_issue(id: &str, key: &str, text: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "key": key,
            "fields": {
                "summary": format!("Summary of {key}"),
                "description": {
                    "version": 1,
                    "type": "doc",
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": text}]}]
                },
                "customfield_10001": 8
            }
        })
    }

    async fn mount_bulk(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [
                        bulk_issue("10001", "PROJ-1", "First body"),
                        bulk_issue("10002", "PROJ-2", "Second body")
                    ],
                    "issueErrors": [],
                    "names": {"customfield_10001": "Story Points"}
                })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    fn client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_string()).collect()
    }

    #[test]
    fn dedupe_keys_trims_and_drops_blanks_and_repeats() {
        assert_eq!(
            dedupe_keys(&strings(&[" PROJ-2", "PROJ-1", "", "PROJ-2 "])),
            ["PROJ-2", "PROJ-1"]
        );
        // Only the command line lists keys with commas: an element of an MCP
        // call's `keys` is one key.
        assert_eq!(dedupe_keys(&strings(&["PROJ-1,10005"])), ["PROJ-1,10005"]);
        assert_eq!(
            listed_keys(&strings(&["PROJ-1, PROJ-2,", "PROJ-1"])),
            ["PROJ-1", "PROJ-2"]
        );
    }

    #[tokio::test]
    async fn run_read_many_writes_each_document_in_the_order_asked() {
        let server = wiremock::MockServer::start().await;
        mount_bulk(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issues.md");

        run_read_many(
            &client(&server),
            "https://example.atlassian.net",
            &strings(&["PROJ-2", "PROJ-1"]),
            &ContentFormat::Jfm,
            None,
            Some(out.to_str().unwrap()),
        )
        .await
        .unwrap();

        let text = std::fs::read_to_string(&out).unwrap();
        let second = text.find("key: PROJ-2").unwrap();
        let first = text.find("key: PROJ-1").unwrap();
        assert!(second < first, "{text}");
        assert!(text.contains("Second body\n\n---\n"), "{text}");
        assert!(text.contains("First body"), "{text}");
        assert_eq!(
            text.matches("instance: https://example.atlassian.net")
                .count(),
            2
        );
    }

    #[tokio::test]
    async fn run_read_many_outputs_what_was_read_and_names_each_failed_key() {
        let server = wiremock::MockServer::start().await;
        mount_bulk(&server).await;
        // The missing key, asked for again.
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "issueIdsOrKeys": ["PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"issues": []})),
            )
            .with_priority(1)
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issues.json");

        let err = run_read_many(
            &client(&server),
            "https://example.atlassian.net",
            &strings(&["PROJ-1", "PROJ-404", "PROJ-2"]),
            &ContentFormat::Adf,
            None,
            Some(out.to_str().unwrap()),
        )
        .await
        .unwrap_err();

        assert_eq!(
            err.to_string(),
            format!(
                "Could not read 1 of 3 issues:\n  PROJ-404: {}",
                crate::atlassian::jira_bulk_read::NOT_RETURNED
            )
        );
        let items: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(items[0]["key"], "PROJ-1");
        assert_eq!(items[0]["adf"]["type"], "doc");
        assert_eq!(
            items[0]["adf"]["content"][0]["content"][0]["text"],
            "First body"
        );
        assert_eq!(items[1]["key"], "PROJ-404");
        assert!(items[1].get("adf").is_none());
        assert_eq!(
            items[1]["error"],
            crate::atlassian::jira_bulk_read::NOT_RETURNED
        );
        assert_eq!(items[2]["key"], "PROJ-2");
    }

    #[tokio::test]
    async fn run_read_many_with_fields_gives_each_field_in_adf() {
        let server = wiremock::MockServer::start().await;
        mount_bulk(&server).await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issues.json");

        run_read_many(
            &client(&server),
            "https://example.atlassian.net",
            &strings(&["PROJ-1", "PROJ-2"]),
            &ContentFormat::Adf,
            Some(FieldSelection::Named(strings(&["customfield_10001"]))),
            Some(out.to_str().unwrap()),
        )
        .await
        .unwrap();

        let items: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&out).unwrap()).unwrap();
        assert_eq!(items[1]["adf"]["customfield_10001"], 8);
        assert_eq!(items[1]["adf"]["description"]["type"], "doc");
        let sent: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(sent["fields"][9], "customfield_10001");
    }

    #[tokio::test]
    async fn run_read_many_fails_an_issue_it_cannot_render_alone() {
        let server = wiremock::MockServer::start().await;
        let mut broken = bulk_issue("10002", "PROJ-2", "unused");
        broken["fields"]["description"] = serde_json::json!({"type": "doc", "content": "x"});
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"issues": [bulk_issue("10001", "PROJ-1", "First body"), broken]}),
            ))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issues.md");

        let err = run_read_many(
            &client(&server),
            "https://example.atlassian.net",
            &strings(&["PROJ-1", "PROJ-2"]),
            &ContentFormat::Jfm,
            None,
            Some(out.to_str().unwrap()),
        )
        .await
        .unwrap_err();

        let message = err.to_string();
        assert!(
            message.starts_with(
                "Could not read 1 of 2 issues:\n  PROJ-2: the issue was read but could not be \
                 rendered as JFM: "
            ),
            "{message}"
        );
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("First body"), "{text}");
        assert!(!text.contains("PROJ-2"), "{text}");
    }

    #[test]
    fn bulk_failure_error_keeps_a_multi_line_reason_under_its_key() {
        let entries: Vec<BulkEntry<()>> = vec![BulkEntry {
            key: "PROJ-1".to_string(),
            outcome: BulkOutcome::Failed("first line\nsecond line".to_string()),
        }];
        assert_eq!(
            bulk_failure_error(&entries).unwrap().to_string(),
            "Could not read 1 of 1 issues:\n  PROJ-1: first line\n    second line"
        );
    }

    #[test]
    fn bulk_failure_error_is_none_when_all_were_read() {
        let entries: Vec<BulkEntry<()>> = vec![];
        assert!(bulk_failure_error(&entries).is_none());
    }

    #[tokio::test]
    async fn read_command_execute_refuses_blank_keys() {
        let cmd = ReadCommand {
            keys: strings(&[" ", ""]),
            out_file: None,
            output: None,
            format: JiraContentFormat::Jfm,
            fields: vec![],
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(
            err.to_string().starts_with("No issue keys provided"),
            "{err}"
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_command_execute_reads_several_keys_in_bulk() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        mount_bulk(&server).await;
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issues.md");

        let cmd = ReadCommand {
            keys: strings(&["PROJ-1", "PROJ-2", "PROJ-1"]),
            out_file: Some(out.to_str().unwrap().to_string()),
            output: None,
            format: JiraContentFormat::Jfm,
            fields: vec![],
            all_fields: true,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        cmd.execute().await.unwrap();

        let sent: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(
            sent,
            serde_json::json!({
                "issueIdsOrKeys": ["PROJ-1", "PROJ-2"],
                "fields": ["*all"],
                "expand": ["names"]
            })
        );
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("Story Points: 8"), "{text}");
    }

    #[tokio::test]
    async fn run_read_many_writes_to_standard_output_without_an_out_file() {
        let server = wiremock::MockServer::start().await;
        mount_bulk(&server).await;
        run_read_many(
            &client(&server),
            "https://example.atlassian.net",
            &strings(&["PROJ-1", "PROJ-2"]),
            &ContentFormat::Adf,
            None,
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_command_execute_reads_one_key_with_fields_as_before() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(bulk_issue(
                    "10001",
                    "PROJ-1",
                    "Only body",
                )),
            )
            .expect(1)
            .mount(&server)
            .await;
        let _home = guard.set_credentials(&server.uri());
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("issue.md");

        let cmd = ReadCommand {
            keys: strings(&["PROJ-1"]),
            out_file: Some(out.to_str().unwrap().to_string()),
            output: None,
            format: JiraContentFormat::Jfm,
            fields: strings(&["customfield_10001"]),
            all_fields: false,
            field: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        cmd.execute().await.unwrap();
        let text = std::fs::read_to_string(&out).unwrap();
        assert!(text.contains("Only body"), "{text}");
    }

    #[test]
    fn several_keys_parse_from_spaces_and_commas() {
        use clap::Parser as _;
        #[derive(clap::Parser)]
        struct Cli {
            #[command(flatten)]
            read: ReadCommand,
        }
        let cli = Cli::try_parse_from(["read", "PROJ-1,PROJ-2", "PROJ-3"]).unwrap();
        assert_eq!(listed_keys(&cli.read.keys), ["PROJ-1", "PROJ-2", "PROJ-3"]);
        assert!(Cli::try_parse_from(["read"]).is_err());
    }
}
