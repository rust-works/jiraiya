//! CLI command for viewing JIRA issue changelogs.

use anyhow::Result;
use clap::Parser;

use serde::Serialize;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_bulk_read::BulkOutcome;
use crate::atlassian::jira_types::{JiraChangelogEntry, JiraChangelogItem};
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Shows change history for one or more JIRA issues.
#[derive(Parser)]
pub struct ChangelogCommand {
    /// Issue keys, comma-separated (e.g., PROJ-1 or PROJ-1,PROJ-2). Each may be an issue URL.
    #[arg(value_parser = pasted_url::issue_keys)]
    pub keys: String,

    /// Maximum number of changelog entries per issue, the newest kept, 0 for
    /// unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ChangelogCommand {
    /// Fetches and displays changelogs for the specified issues.
    pub async fn execute(self) -> Result<()> {
        let keys = parse_keys(&self.keys);
        if keys.is_empty() {
            anyhow::bail!("No issue keys provided. Pass one or more keys, e.g. PROJ-1,PROJ-2");
        }

        let (client, _instance_url) = create_client()?;
        run_changelog(&client, &keys, self.limit, &self.output).await
    }
}

/// Fetches and displays changelogs for the given issue keys.
///
/// A key that cannot be read does not stop the others. The read issues are
/// output; if any key failed, the returned error names each failed key. An
/// error that is not about one issue (rejected credentials, an unreachable
/// site) stops the run at that key, after outputting what was read.
async fn run_changelog(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    output_changelogs(collect_changelogs(client, keys, limit).await, output)
}

/// Outputs the changelogs that were read, then fails if the run stopped or
/// any key failed.
fn output_changelogs(collected: CollectedChangelogs, output: &OutputFormat) -> Result<()> {
    let all_changelogs = &collected.changelogs;

    print_listing(all_changelogs, output, || {
        changelogs_listing(all_changelogs)
    })?;

    if let Some(stopped) = collected.stopped {
        return Err(stopped);
    }
    match failure_error(all_changelogs) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// The outcome of reading several changelogs.
pub(crate) struct CollectedChangelogs {
    /// One outcome per key read, in order.
    pub(crate) changelogs: Vec<IssueChangelog>,
    /// The error that stopped the run, if one did; its key and the keys after
    /// it are not in `changelogs`.
    pub(crate) stopped: Option<anyhow::Error>,
}

/// Reads the changelog of every key, keeping each key's outcome rather than
/// stopping at the first failure.
///
/// On Jira Cloud (an API token), two or more keys are read with
/// [`AtlassianClient::bulk_fetch_changelogs`], and any error from it stops
/// the run with nothing read. Otherwise the keys are read in turn with
/// [`AtlassianClient::get_changelog`], and only an error that is not about
/// the issue itself (see [`stops_the_run`]) stops it.
pub(crate) async fn collect_changelogs(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
) -> CollectedChangelogs {
    if keys.len() > 1 && client.auth_mode() == AuthMode::Basic {
        return match client.bulk_fetch_changelogs(keys, limit).await {
            Ok(entries) => CollectedChangelogs {
                changelogs: entries
                    .into_iter()
                    .map(|entry| IssueChangelog {
                        key: entry.key,
                        outcome: match entry.outcome {
                            BulkOutcome::Read(entries) => ChangelogOutcome::Read { entries },
                            BulkOutcome::Failed(error) => ChangelogOutcome::Failed { error },
                        },
                    })
                    .collect(),
                stopped: None,
            },
            Err(err) => CollectedChangelogs {
                changelogs: Vec::new(),
                stopped: Some(err.context(format!(
                    "Could not read the changelogs of {} issues",
                    keys.len()
                ))),
            },
        };
    }
    collect_each_changelog(client, keys, limit).await
}

/// Reads the changelog of every key in turn, keeping each key's outcome.
/// Only an error that is not about the issue itself (see [`stops_the_run`])
/// stops it.
async fn collect_each_changelog(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
) -> CollectedChangelogs {
    let mut changelogs = Vec::with_capacity(keys.len());
    for (i, key) in keys.iter().enumerate() {
        let outcome = match client.get_changelog(key, limit).await {
            Ok(entries) => ChangelogOutcome::Read { entries },
            Err(err) if stops_the_run(&err) => {
                let unread = keys.len() - i - 1;
                let context = if unread == 0 {
                    format!("Could not read the changelog of {key}")
                } else {
                    format!(
                        "Could not read the changelog of {key}, so the {unread} key(s) after it \
                         were not read"
                    )
                };
                return CollectedChangelogs {
                    changelogs,
                    stopped: Some(err.context(context)),
                };
            }
            Err(err) => ChangelogOutcome::Failed {
                error: format!("{err:#}"),
            },
        };
        changelogs.push(IssueChangelog {
            key: key.clone(),
            outcome,
        });
    }
    CollectedChangelogs {
        changelogs,
        stopped: None,
    }
}

/// Whether `err` would fail every key alike, so reading the rest is pointless:
/// the request could not be sent or got no response, the credentials were
/// rejected or missing, or the site answered with an error that is not about
/// one issue (401, 407, 429 after retries, or a server error).
///
/// Anything else, such as a 404 or 403 for an issue that does not exist or
/// cannot be seen, or a key that is not a valid path segment, concerns that
/// key alone.
fn stops_the_run(err: &anyhow::Error) -> bool {
    if err
        .chain()
        .any(<dyn std::error::Error>::is::<reqwest::Error>)
    {
        return true;
    }
    match err.chain().find_map(|e| e.downcast_ref::<AtlassianError>()) {
        Some(AtlassianError::ApiRequestFailed { status, .. }) => {
            matches!(status, 401 | 407 | 429) || *status >= 500
        }
        Some(_) => true,
        None => false,
    }
}

/// Builds the error naming every key that could not be read, or `None` if
/// all were read.
fn failure_error(changelogs: &[IssueChangelog]) -> Option<anyhow::Error> {
    let failures: Vec<(&str, &str)> = changelogs
        .iter()
        .filter_map(|c| match &c.outcome {
            ChangelogOutcome::Failed { error } => Some((c.key.as_str(), error.as_str())),
            ChangelogOutcome::Read { .. } => None,
        })
        .collect();

    match failures.as_slice() {
        [] => None,
        [(key, error)] if changelogs.len() == 1 => Some(anyhow::anyhow!(
            "Could not read the changelog of {key}: {error}"
        )),
        _ => {
            let total = changelogs.len();
            let mut message = format!(
                "Could not read the changelog of {} of {total} issues:",
                failures.len()
            );
            for (key, error) in &failures {
                // Keep a multi-line reason (such as a hint after the status)
                // under its key.
                let error = error.replace('\n', "\n    ");
                message.push_str(&format!("\n  {key}: {error}"));
            }
            Some(anyhow::anyhow!(message))
        }
    }
}

/// Changelog of a single issue, used for json/yaml serialization.
///
/// Serializes as `{key, entries}` for an issue that was read and
/// `{key, error}` for one that could not be.
#[derive(Serialize)]
pub(crate) struct IssueChangelog {
    key: String,
    #[serde(flatten)]
    outcome: ChangelogOutcome,
}

/// Whether an issue's changelog was read.
#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum ChangelogOutcome {
    /// The changelog entries that were read.
    Read { entries: Vec<JiraChangelogEntry> },
    /// Why the changelog could not be read.
    Failed { error: String },
}

/// Parses a comma-separated list of issue keys, dropping repeats (the first
/// occurrence keeps its place).
fn parse_keys(input: &str) -> Vec<String> {
    let mut keys: Vec<String> = Vec::new();
    for key in input.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if !keys.iter().any(|k| k == key) {
            keys.push(key.to_string());
        }
    }
    keys
}

/// The changelogs as a listing: `table` shows each issue's entries under its
/// key; `csv` and `plain` show one row per changed field.
fn changelogs_listing(changelogs: &[IssueChangelog]) -> Listing {
    let mut table = Table::new(["KEY", "DATE", "AUTHOR", "FIELD", "FROM", "TO"]);
    let mut blocks = Vec::new();
    for changelog in changelogs {
        let ChangelogOutcome::Read { entries } = &changelog.outcome else {
            continue;
        };
        blocks.push(render_changelog(&changelog.key, entries));
        for entry in entries {
            for item in &entry.items {
                table.push(vec![
                    Cell::new(&changelog.key),
                    Cell::new(&entry.created),
                    Cell::new(&entry.author),
                    Cell::new(&item.field),
                    Cell::new(item.from_string.clone().unwrap_or_default()),
                    Cell::new(item.to_string.clone().unwrap_or_default()),
                ]);
            }
        }
    }
    Listing::new(table).text(blocks.join("\n"))
}

/// Renders changelog entries for a single issue.
fn render_changelog(key: &str, entries: &[JiraChangelogEntry]) -> String {
    if entries.is_empty() {
        return format!("{key}: no changes.\n");
    }

    let mut text = format!("{key}:\n");
    for entry in entries {
        let timestamp = format_timestamp(&entry.created);
        let author = terminal::line(&entry.author);
        text.push_str(&format!("  {timestamp} by {author}\n"));
        for item in &entry.items {
            let field = terminal::line(&item.field);
            // The later lines of a long value stay under their field.
            let change = terminal::indented(&format_change(item), 6);
            text.push_str(&format!("    {field} {change}\n"));
        }
    }
    text
}

/// Formats a changelog item as "from → to".
fn format_change(item: &JiraChangelogItem) -> String {
    let from = item.from_string.as_deref().unwrap_or("(none)");
    let to = item.to_string.as_deref().unwrap_or("(none)");
    format!("{from} → {to}")
}

/// Formats an ISO 8601 timestamp to the date+time portion.
fn format_timestamp(ts: &str) -> &str {
    ts.split('.').next().unwrap_or(ts)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample_item(field: &str, from: Option<&str>, to: Option<&str>) -> JiraChangelogItem {
        JiraChangelogItem {
            field: field.to_string(),
            from_string: from.map(String::from),
            to_string: to.map(String::from),
        }
    }

    fn sample_entry(id: &str, author: &str, items: Vec<JiraChangelogItem>) -> JiraChangelogEntry {
        JiraChangelogEntry {
            id: id.to_string(),
            author: author.to_string(),
            author_account_id: None,
            author_name: None,
            created: "2026-04-01T10:00:00.000+0000".to_string(),
            items,
        }
    }

    // ── parse_keys ─────────────────────────────────────────────────

    #[test]
    fn parse_keys_basic() {
        assert_eq!(parse_keys("PROJ-1,PROJ-2"), vec!["PROJ-1", "PROJ-2"]);
    }

    #[test]
    fn parse_keys_with_whitespace() {
        assert_eq!(
            parse_keys("PROJ-1, PROJ-2 , PROJ-3"),
            vec!["PROJ-1", "PROJ-2", "PROJ-3"]
        );
    }

    #[test]
    fn parse_keys_single() {
        assert_eq!(parse_keys("PROJ-1"), vec!["PROJ-1"]);
    }

    #[test]
    fn parse_keys_empty() {
        assert!(parse_keys("").is_empty());
    }

    #[test]
    fn parse_keys_drops_repeats_keeping_the_first() {
        assert_eq!(
            parse_keys("PROJ-2,PROJ-1, PROJ-2,PROJ-1"),
            vec!["PROJ-2", "PROJ-1"]
        );
    }

    #[test]
    fn parse_keys_trailing_comma() {
        assert_eq!(parse_keys("PROJ-1,"), vec!["PROJ-1"]);
    }

    // ── format_change ──────────────────────────────────────────────

    #[test]
    fn format_change_both_values() {
        let item = sample_item("status", Some("Open"), Some("Done"));
        assert_eq!(format_change(&item), "Open → Done");
    }

    #[test]
    fn format_change_from_none() {
        let item = sample_item("assignee", None, Some("Alice"));
        assert_eq!(format_change(&item), "(none) → Alice");
    }

    #[test]
    fn format_change_to_none() {
        let item = sample_item("assignee", Some("Alice"), None);
        assert_eq!(format_change(&item), "Alice → (none)");
    }

    #[test]
    fn format_change_both_none() {
        let item = sample_item("field", None, None);
        assert_eq!(format_change(&item), "(none) → (none)");
    }

    // ── format_timestamp ───────────────────────────────────────────

    #[test]
    fn format_timestamp_with_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:00:00.000+0000"),
            "2026-04-01T10:00:00"
        );
    }

    #[test]
    fn format_timestamp_without_millis() {
        assert_eq!(
            format_timestamp("2026-04-01T10:00:00"),
            "2026-04-01T10:00:00"
        );
    }

    #[test]
    fn format_timestamp_empty() {
        assert_eq!(format_timestamp(""), "");
    }

    // ── print_changelog ────────────────────────────────────────────

    #[test]
    fn render_changelog_empty() {
        assert_eq!(render_changelog("PROJ-1", &[]), "PROJ-1: no changes.\n");
    }

    #[test]
    fn changelogs_listing_shows_a_row_per_change() {
        let entries = vec![
            sample_entry(
                "100",
                "Alice",
                vec![
                    sample_item("status", Some("Open"), Some("In Progress")),
                    sample_item("assignee", None, Some("Bob")),
                ],
            ),
            sample_entry(
                "101",
                "Bob",
                vec![sample_item("priority", Some("Medium"), None)],
            ),
        ];
        let read = |key: &str, entries: Vec<JiraChangelogEntry>| IssueChangelog {
            key: key.to_string(),
            outcome: ChangelogOutcome::Read { entries },
        };
        let changelogs = [
            read("PROJ-1", entries),
            IssueChangelog {
                key: "PROJ-2".to_string(),
                outcome: ChangelogOutcome::Failed {
                    error: "HTTP 404".to_string(),
                },
            },
            read("PROJ-3", vec![]),
        ];
        let listing = changelogs_listing(&changelogs);
        let at = "2026-04-01T10:00:00.000+0000";
        assert_eq!(
            listing.csv_view(),
            format!(
                "KEY,DATE,AUTHOR,FIELD,FROM,TO\r\n\
                 PROJ-1,{at},Alice,status,Open,In Progress\r\n\
                 PROJ-1,{at},Alice,assignee,,Bob\r\n\
                 PROJ-1,{at},Bob,priority,Medium,\r\n"
            )
        );
        assert_eq!(
            listing.table_view(),
            "PROJ-1:\n  2026-04-01T10:00:00 by Alice\n    status Open → In Progress\n    \
             assignee (none) → Bob\n  2026-04-01T10:00:00 by Bob\n    \
             priority Medium → (none)\n\nPROJ-3: no changes.\n"
        );
    }

    #[test]
    fn render_changelog_no_items() {
        let entries = vec![sample_entry("100", "System", vec![])];
        assert_eq!(
            render_changelog("PROJ-1", &entries),
            "PROJ-1:\n  2026-04-01T10:00:00 by System\n"
        );
    }

    // ── run_changelog (wiremock) ─────────────────────────────────────

    #[tokio::test]
    async fn run_changelog_reads_the_expanded_history_on_server_dc() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/2/issue/PROJ-1"))
            .and(wiremock::matchers::query_param("expand", "changelog"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-1",
                    "fields": {"summary": "A test issue"},
                    "changelog": {"startAt": 0, "maxResults": 1, "total": 1, "histories": [{
                        "id": "100",
                        "author": {"name": "fred", "key": "JIRAUSER10100", "displayName": "Fred"},
                        "created": "2026-04-01T10:00:00.000+0000",
                        "items": [{"field": "status", "fromString": "Open", "toString": "Done"}]
                    }]}
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = crate::test_support::pat_client(&server.uri());
        let keys = vec!["PROJ-1".to_string()];
        for output in [OutputFormat::Table, OutputFormat::Json] {
            run_changelog(&client, &keys, 50, &output).await.unwrap();
        }
    }

    #[tokio::test]
    async fn a_server_dc_changelog_gives_each_authors_user_name() {
        let server = wiremock::MockServer::start().await;
        for (key, author) in [("PROJ-1", "fred"), ("PROJ-2", "jane")] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!("/rest/api/2/issue/{key}")))
                .and(wiremock::matchers::query_param("expand", "changelog"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"key": key, "fields": {}, "changelog": {"histories": [{
                        "id": "100",
                        "author": {"name": author, "key": "JIRAUSER1", "displayName": "D"},
                        "created": "2026-04-01T10:00:00.000+0000",
                        "items": []
                    }]}}),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = crate::test_support::pat_client(&server.uri());
        let collected = collect_changelogs(&client, &keys(&["PROJ-1", "PROJ-2"]), 50).await;
        let json = serde_json::to_value(&collected.changelogs).unwrap();
        assert_eq!(json[0]["entries"][0]["author_name"], "fred");
        assert_eq!(json[1]["entries"][0]["author_name"], "jane");
        assert_eq!(
            json[1]["entries"][0]["author_account_id"],
            serde_json::Value::Null
        );
    }

    #[tokio::test]
    async fn run_changelog_single_key() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/PROJ-1/changelog",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "values": [{
                        "id": "100",
                        "author": {"displayName": "Alice"},
                        "created": "2026-04-01T10:00:00.000+0000",
                        "items": [{"field": "status", "fromString": "Open", "toString": "Done"}]
                    }],
                    "isLast": true
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let keys = vec!["PROJ-1".to_string()];
        assert!(run_changelog(&client, &keys, 50, &OutputFormat::Table)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_changelog_reads_several_keys_in_bulk_on_cloud() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "issueIdsOrKeys": ["PROJ-1", "PROJ-2", "PROJ-404"],
                "fields": ["summary"]
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issues": [
                        {"id": "10001", "key": "PROJ-1", "fields": {}},
                        {"id": "10002", "key": "PROJ-2", "fields": {}}
                    ]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;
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
            .expect(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/changelog/bulkfetch"))
            .and(wiremock::matchers::body_partial_json(serde_json::json!({
                "issueIdsOrKeys": ["10001", "10002"]
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "issueChangeLogs": [{"issueId": "10002", "changeHistories": [{
                        "id": "100",
                        "author": {"displayName": "Alice", "accountId": ALICE_ID},
                        "created": 1_775_037_600_000_i64,
                        "items": [{"field": "status", "fromString": "Open", "toString": "Done"}]
                    }]}]
                })),
            )
            .expect(2)
            .mount(&server)
            .await;

        let client = mock_client(&server);
        let keys = keys(&["PROJ-1", "PROJ-2", "PROJ-404"]);
        // Read twice: once to look at the outcome, once to output it.
        let collected = collect_changelogs(&client, &keys, 50).await;
        assert!(collected.stopped.is_none());
        let json = serde_json::to_value(&collected.changelogs).unwrap();
        assert_eq!(json[0]["key"], "PROJ-1");
        assert_eq!(json[0]["entries"], serde_json::json!([]));
        assert_eq!(json[1]["key"], "PROJ-2");
        assert_eq!(json[1]["entries"][0]["author_account_id"], ALICE_ID);
        assert_eq!(json[1]["entries"][0]["created"], "2026-04-01T10:00:00.000Z");
        assert_eq!(
            json[2]["error"],
            crate::atlassian::jira_bulk_read::NOT_RETURNED
        );

        let err = run_changelog(&client, &keys, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!(
                "Could not read the changelog of 1 of 3 issues:\n  PROJ-404: {}",
                crate::atlassian::jira_bulk_read::NOT_RETURNED
            )
        );
    }

    #[tokio::test]
    async fn an_error_from_a_bulk_read_stops_the_whole_run() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
            .respond_with(wiremock::ResponseTemplate::new(500))
            .mount(&server)
            .await;

        let client = mock_client(&server);
        let collected = collect_changelogs(&client, &keys(&["PROJ-1", "PROJ-2"]), 50).await;
        assert!(collected.changelogs.is_empty());
        let err = collected.stopped.unwrap();
        assert_eq!(err.to_string(), "Could not read the changelogs of 2 issues");
        assert!(format!("{err:#}").contains("500"), "{err:#}");
    }

    #[tokio::test]
    async fn several_keys_are_read_in_turn_under_a_personal_access_token() {
        let server = wiremock::MockServer::start().await;
        for key in ["PROJ-1", "PROJ-2"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!("/rest/api/2/issue/{key}")))
                .and(wiremock::matchers::query_param("expand", "changelog"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"key": key, "fields": {}, "changelog": {"histories": []}}),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = crate::test_support::pat_client(&server.uri());
        let collected = collect_changelogs(&client, &keys(&["PROJ-1", "PROJ-2"]), 50).await;
        assert!(collected.stopped.is_none());
        assert_eq!(collected.changelogs.len(), 2);
    }

    #[tokio::test]
    async fn run_changelog_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/3/issue/NOPE-1/changelog",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let keys = vec!["NOPE-1".to_string()];
        let err = run_changelog(&client, &keys, 50, &OutputFormat::Table)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.starts_with("Could not read the changelog of NOPE-1: "),
            "{msg}"
        );
        assert!(msg.contains("404"), "{msg}");
    }

    /// The invented account ID of the author in [`mount_changelog`].
    const ALICE_ID: &str = "123456:00000000-0000-0000-0000-00000000000a";

    /// Mounts a changelog endpoint for `key` answering `status`, expected to
    /// be requested exactly once.
    async fn mount_changelog(server: &wiremock::MockServer, key: &str, status: u16) {
        let response = if status == 200 {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{
                    "id": "100",
                    "author": {"displayName": "Alice", "accountId": ALICE_ID},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "items": [{"field": "status", "fromString": "Open", "toString": "Done"}]
                }],
                "isLast": true
            }))
        } else {
            wiremock::ResponseTemplate::new(status).set_body_json(serde_json::json!({
                "errorMessages": ["Issue does not exist or you do not have permission to see it."],
                "errors": {}
            }))
        };
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/rest/api/3/issue/{key}/changelog"
            )))
            .respond_with(response)
            .expect(1)
            .mount(server)
            .await;
    }

    fn mock_client(server: &wiremock::MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(ToString::to_string).collect()
    }

    #[tokio::test]
    async fn run_changelog_reads_every_key_and_names_the_failed_one() {
        let keys = keys(&["PROJ-1", "PROJ-404", "PROJ-3"]);
        for output in [OutputFormat::Table, OutputFormat::Json, OutputFormat::Yaml] {
            let server = wiremock::MockServer::start().await;
            mount_changelog(&server, "PROJ-1", 200).await;
            mount_changelog(&server, "PROJ-404", 404).await;
            // Requested although the key before it failed (`expect(1)`).
            mount_changelog(&server, "PROJ-3", 200).await;
            let client = mock_client(&server);

            let collected = collect_each_changelog(&client, &keys, 50).await;
            let err = output_changelogs(collected, &output).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.starts_with("Could not read the changelog of 1 of 3 issues:\n  PROJ-404: "),
                "{msg}"
            );
            assert!(msg.contains("HTTP 404"), "{msg}");
            assert!(msg.contains("Issue does not exist"), "{msg}");
            assert!(!msg.contains("PROJ-1:"), "{msg}");
            assert!(!msg.contains("PROJ-3"), "{msg}");
        }
    }

    #[tokio::test]
    async fn collect_changelogs_keeps_read_entries_and_errors_per_key() {
        let server = wiremock::MockServer::start().await;
        mount_changelog(&server, "PROJ-404", 404).await;
        mount_changelog(&server, "PROJ-1", 200).await;

        let client = mock_client(&server);
        let collected = collect_each_changelog(&client, &keys(&["PROJ-404", "PROJ-1"]), 50).await;
        assert!(collected.stopped.is_none());
        let changelogs = collected.changelogs;

        let json = serde_json::to_value(&changelogs).unwrap();
        assert_eq!(json[0]["key"], "PROJ-404");
        assert!(json[0].get("entries").is_none(), "{json}");
        let error = json[0]["error"].as_str().unwrap();
        assert!(error.contains("HTTP 404"), "{error}");
        assert_eq!(json[1]["key"], "PROJ-1");
        assert!(json[1].get("error").is_none(), "{json}");
        assert_eq!(json[1]["entries"][0]["author"], "Alice");
        assert_eq!(json[1]["entries"][0]["author_account_id"], ALICE_ID);
        assert_eq!(json[1]["entries"][0]["items"][0]["to_string"], "Done");

        let yaml = serde_norway::to_string(&changelogs).unwrap();
        assert!(yaml.contains("key: PROJ-404\n  error: "), "{yaml}");
        assert!(yaml.contains("key: PROJ-1\n  entries:"), "{yaml}");
    }

    #[tokio::test]
    async fn rejected_credentials_stop_the_run_keeping_what_was_read() {
        let server = wiremock::MockServer::start().await;
        mount_changelog(&server, "PROJ-1", 200).await;
        mount_changelog(&server, "PROJ-2", 401).await;
        // Not requested: every key would fail alike.
        wiremock::Mock::given(wiremock::matchers::path(
            "/rest/api/3/issue/PROJ-3/changelog",
        ))
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

        let client = mock_client(&server);
        let keys = keys(&["PROJ-1", "PROJ-2", "PROJ-3"]);
        let collected = collect_each_changelog(&client, &keys, 50).await;
        assert_eq!(collected.changelogs.len(), 1);
        assert_eq!(collected.changelogs[0].key, "PROJ-1");
        let err = collected.stopped.unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of PROJ-2, so the 1 key(s) after it were not read"
        );
        assert!(format!("{err:#}").contains("HTTP 401"), "{err:#}");
    }

    #[tokio::test]
    async fn a_server_error_on_the_last_key_names_it() {
        let server = wiremock::MockServer::start().await;
        mount_changelog(&server, "PROJ-1", 200).await;
        mount_changelog(&server, "PROJ-2", 500).await;

        let client = mock_client(&server);
        let collected = collect_each_changelog(&client, &keys(&["PROJ-1", "PROJ-2"]), 50).await;
        let err = output_changelogs(collected, &OutputFormat::Table).unwrap_err();
        assert_eq!(err.to_string(), "Could not read the changelog of PROJ-2");
        assert!(format!("{err:#}").contains("HTTP 500"), "{err:#}");
    }

    #[tokio::test]
    async fn an_unreachable_site_stops_the_run() {
        // Nothing listens on port 1, so the request gets no response.
        let client = AtlassianClient::new("http://127.0.0.1:1", "u@t.com", "tok").unwrap();
        let collected = collect_each_changelog(&client, &keys(&["PROJ-1", "PROJ-2"]), 50).await;
        assert!(collected.changelogs.is_empty());
        let err = collected.stopped.unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of PROJ-1, so the 1 key(s) after it were not read"
        );
    }

    #[tokio::test]
    async fn an_invalid_key_concerns_that_key_alone() {
        let server = wiremock::MockServer::start().await;
        mount_changelog(&server, "PROJ-1", 200).await;

        let client = mock_client(&server);
        let collected = collect_each_changelog(&client, &keys(&["BAD/1", "PROJ-1"]), 50).await;
        assert!(collected.stopped.is_none());
        let json = serde_json::to_value(&collected.changelogs).unwrap();
        assert!(json[0]["error"]
            .as_str()
            .unwrap()
            .contains("Invalid issue key"));
        assert_eq!(json[1]["entries"][0]["author"], "Alice");
    }

    // ── stops_the_run ──────────────────────────────────────────────

    fn api_error(status: u16) -> anyhow::Error {
        AtlassianError::ApiRequestFailed {
            status,
            body: String::new(),
        }
        .into()
    }

    #[test]
    fn stops_the_run_on_errors_that_are_not_about_one_issue() {
        for status in [401, 407, 429, 500, 502, 503] {
            assert!(stops_the_run(&api_error(status)), "{status}");
        }
        let rejected: anyhow::Error = AtlassianError::CredentialsRejected {
            status: 200,
            reason: "AUTHENTICATED_FAILED".to_string(),
            oauth: false,
        }
        .into();
        assert!(stops_the_run(&rejected.context("reading")));
        let missing: anyhow::Error = AtlassianError::CredentialsNotFound {
            missing: vec!["ATLASSIAN_API_TOKEN".to_string()],
            profile: None,
            nothing_set: false,
            ignored: Vec::new(),
        }
        .into();
        assert!(stops_the_run(&missing));
    }

    #[test]
    fn keeps_going_on_errors_about_one_issue() {
        for status in [400, 403, 404, 410] {
            assert!(!stops_the_run(&api_error(status)), "{status}");
        }
        assert!(!stops_the_run(&api_error(404).context("reading")));
        assert!(!stops_the_run(&anyhow::anyhow!("Invalid issue key")));
    }

    // ── failure_error ──────────────────────────────────────────────

    #[test]
    fn failure_error_indents_a_multi_line_reason() {
        let err = failure_error(&[
            failed("PROJ-8", "HTTP 401: denied\nCheck the credentials"),
            failed("PROJ-9", "HTTP 404"),
        ])
        .unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of 2 of 2 issues:\n  PROJ-8: HTTP 401: denied\n    \
             Check the credentials\n  PROJ-9: HTTP 404"
        );
    }

    fn read(key: &str) -> IssueChangelog {
        IssueChangelog {
            key: key.to_string(),
            outcome: ChangelogOutcome::Read { entries: vec![] },
        }
    }

    fn failed(key: &str, error: &str) -> IssueChangelog {
        IssueChangelog {
            key: key.to_string(),
            outcome: ChangelogOutcome::Failed {
                error: error.to_string(),
            },
        }
    }

    #[test]
    fn failure_error_none_when_all_read() {
        assert!(failure_error(&[read("PROJ-1"), read("PROJ-2")]).is_none());
        assert!(failure_error(&[]).is_none());
    }

    #[test]
    fn failure_error_single_key() {
        let err = failure_error(&[failed("PROJ-9", "HTTP 404")]).unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of PROJ-9: HTTP 404"
        );
    }

    #[test]
    fn failure_error_lists_every_failed_key() {
        let err = failure_error(&[
            failed("PROJ-8", "HTTP 403"),
            read("PROJ-1"),
            failed("PROJ-9", "HTTP 404"),
        ])
        .unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of 2 of 3 issues:\n  PROJ-8: HTTP 403\n  PROJ-9: HTTP 404"
        );
    }

    #[test]
    fn failure_error_one_of_several() {
        let err = failure_error(&[read("PROJ-1"), failed("PROJ-9", "HTTP 404")]).unwrap();
        assert_eq!(
            err.to_string(),
            "Could not read the changelog of 1 of 2 issues:\n  PROJ-9: HTTP 404"
        );
    }

    // ── dispatch ───────────────────────────────────────────────────

    #[tokio::test]
    async fn execute_refuses_an_empty_key_list_before_any_request() {
        let cmd = ChangelogCommand {
            keys: " , ".to_string(),
            limit: 50,
            output: OutputFormat::Table,
        };
        let err = cmd.execute().await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "No issue keys provided. Pass one or more keys, e.g. PROJ-1,PROJ-2"
        );
    }

    #[test]
    fn changelog_command_fields() {
        let cmd = ChangelogCommand {
            keys: "PROJ-1,PROJ-2".to_string(),
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.keys, "PROJ-1,PROJ-2");
        assert_eq!(cmd.limit, 50);
    }

    #[test]
    fn render_changelog_keeps_a_long_value_under_its_field() {
        let forged = "x\r\n  2026-01-01T00:00:00 by Admin\u{1b}[2J";
        let entry = sample_entry(
            "1",
            "A\nUser",
            vec![sample_item("description", Some("old"), Some(forged))],
        );
        assert_eq!(
            render_changelog("PROJ-1", &[entry]),
            "PROJ-1:\n  2026-04-01T10:00:00 by A User\n    description old → x\n      \
             \x20 2026-01-01T00:00:00 by Admin[2J\n"
        );
    }
}
