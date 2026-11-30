//! CLI command for viewing JIRA issue changelogs.

use anyhow::Result;
use clap::Parser;

use serde::Serialize;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_types::{JiraChangelogEntry, JiraChangelogItem};
use crate::cli::atlassian::format::{output_as, OutputFormat};
use crate::cli::atlassian::helpers::create_client;

/// Shows change history for one or more JIRA issues.
///
/// Change authors are returned as Atlassian account IDs — resolve them to
/// display names with `jiraiya jira user get`. The help shown for the command
/// is the `Changelog` variant's, in `jira.rs`.
#[derive(Parser)]
pub struct ChangelogCommand {
    /// Issue keys, comma-separated (e.g., PROJ-1 or PROJ-1,PROJ-2).
    pub keys: String,

    /// Maximum number of changelog entries per issue, 0 for unlimited
    /// (default: 50).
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
/// Every key is read even when an earlier one fails. The read issues are
/// output; if any key failed, the returned error names each failed key.
async fn run_changelog(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let all_changelogs = collect_changelogs(client, keys, limit).await;

    if !output_as(&all_changelogs, output)? {
        let mut first = true;
        for changelog in &all_changelogs {
            if let ChangelogOutcome::Read { entries } = &changelog.outcome {
                if !first {
                    println!();
                }
                first = false;
                print_changelog(&changelog.key, entries);
            }
        }
    }

    match failure_error(&all_changelogs) {
        Some(err) => Err(err),
        None => Ok(()),
    }
}

/// Reads the changelog of every key in order, keeping each key's outcome
/// rather than stopping at the first failure.
async fn collect_changelogs(
    client: &AtlassianClient,
    keys: &[String],
    limit: u32,
) -> Vec<IssueChangelog> {
    let mut all_changelogs = Vec::with_capacity(keys.len());
    for key in keys {
        let outcome = match client.get_changelog(key, limit).await {
            Ok(entries) => ChangelogOutcome::Read { entries },
            Err(err) => ChangelogOutcome::Failed {
                error: format!("{err:#}"),
            },
        };
        all_changelogs.push(IssueChangelog {
            key: key.clone(),
            outcome,
        });
    }
    all_changelogs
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
struct IssueChangelog {
    key: String,
    #[serde(flatten)]
    outcome: ChangelogOutcome,
}

/// Whether an issue's changelog was read.
#[derive(Serialize)]
#[serde(untagged)]
enum ChangelogOutcome {
    /// The changelog entries that were read.
    Read { entries: Vec<JiraChangelogEntry> },
    /// Why the changelog could not be read.
    Failed { error: String },
}

/// Parses a comma-separated list of issue keys.
fn parse_keys(input: &str) -> Vec<String> {
    input
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect()
}

/// Prints changelog entries for a single issue.
fn print_changelog(key: &str, entries: &[JiraChangelogEntry]) {
    if entries.is_empty() {
        println!("{key}: no changes.");
        return;
    }

    println!("{key}:");
    for entry in entries {
        let timestamp = format_timestamp(&entry.created);
        println!("  {timestamp} by {}", entry.author);
        for item in &entry.items {
            println!("    {} {}", item.field, format_change(item));
        }
    }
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
    fn print_changelog_empty() {
        print_changelog("PROJ-1", &[]);
    }

    #[test]
    fn print_changelog_with_entries() {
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
                vec![sample_item("priority", Some("Medium"), Some("High"))],
            ),
        ];
        print_changelog("PROJ-1", &entries);
    }

    #[test]
    fn print_changelog_no_items() {
        let entries = vec![sample_entry("100", "System", vec![])];
        print_changelog("PROJ-1", &entries);
    }

    // ── run_changelog (wiremock) ─────────────────────────────────────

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
    async fn run_changelog_multiple_keys() {
        let server = wiremock::MockServer::start().await;
        for key in &["PROJ-1", "PROJ-2"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/rest/api/3/issue/{key}/changelog"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "values": [],
                        "isLast": true
                    }),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let keys = vec!["PROJ-1".to_string(), "PROJ-2".to_string()];
        assert!(run_changelog(&client, &keys, 50, &OutputFormat::Table)
            .await
            .is_ok());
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

    /// Mounts a changelog endpoint for `key` answering `status`, expected to
    /// be requested exactly once.
    async fn mount_changelog(server: &wiremock::MockServer, key: &str, status: u16) {
        let response = if status == 200 {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [{
                    "id": "100",
                    "author": {"displayName": "Alice"},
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

            let err = run_changelog(&client, &keys, 50, &output)
                .await
                .unwrap_err();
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
        let changelogs = collect_changelogs(&client, &keys(&["PROJ-404", "PROJ-1"]), 50).await;

        let json = serde_json::to_value(&changelogs).unwrap();
        assert_eq!(json[0]["key"], "PROJ-404");
        assert!(json[0].get("entries").is_none(), "{json}");
        let error = json[0]["error"].as_str().unwrap();
        assert!(error.contains("HTTP 404"), "{error}");
        assert_eq!(json[1]["key"], "PROJ-1");
        assert!(json[1].get("error").is_none(), "{json}");
        assert_eq!(json[1]["entries"][0]["author"], "Alice");
        assert_eq!(json[1]["entries"][0]["items"][0]["to_string"], "Done");

        let yaml = serde_norway::to_string(&changelogs).unwrap();
        assert!(yaml.contains("key: PROJ-404\n  error: "), "{yaml}");
        assert!(yaml.contains("key: PROJ-1\n  entries:"), "{yaml}");
    }

    // ── failure_error ──────────────────────────────────────────────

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
}
