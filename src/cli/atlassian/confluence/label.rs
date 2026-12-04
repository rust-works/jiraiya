//! CLI commands for managing labels on Confluence pages and blog posts.

use anyhow::Result;
use clap::{Parser, Subcommand};

use std::io::{self, BufRead, Write};

use crate::atlassian::confluence_api::{
    label_names, partition_labels, ConfluenceApi, ContentLabelsAdded, LABELS_CLI,
};
use crate::atlassian::confluence_types::{ConfluenceContentType, ConfluenceLabel};
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{safe_println, safe_writeln};

/// Manages labels on Confluence pages and blog posts.
#[derive(Parser)]
pub struct LabelCommand {
    /// The label subcommand to execute.
    #[command(subcommand)]
    pub command: LabelSubcommands,
}

/// Label subcommands.
#[derive(Subcommand)]
pub enum LabelSubcommands {
    /// Lists labels on a Confluence page or blog post (mirrors the `confluence_label_list` MCP tool).
    List(ListCommand),
    /// Adds labels to a Confluence page or blog post (mirrors the `confluence_label_add` MCP tool).
    Add(AddCommand),
    /// Removes labels from a Confluence page or blog post (mirrors the `confluence_label_remove` MCP tool).
    Remove(RemoveCommand),
}

impl LabelCommand {
    /// Executes the label command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            LabelSubcommands::List(cmd) => cmd.execute().await,
            LabelSubcommands::Add(cmd) => cmd.execute().await,
            LabelSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Lists labels on a Confluence page or blog post.
#[derive(Parser)]
pub struct ListCommand {
    /// Confluence page or blog post ID (e.g., 12345678). Also takes the page's
    /// or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's: a page's is then refused.
    #[arg(long)]
    pub blog: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Executes the list labels command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_list(
            &api,
            ConfluenceContentType::from_blog_flag(self.blog),
            &self.id,
            &self.output,
        )
        .await
    }
}

/// Fetches and displays labels for a page or blog post.
async fn run_list(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    output: &OutputFormat,
) -> Result<()> {
    let (_, labels) = api.find_labels(content_type, id, LABELS_CLI, None).await?;
    display_labels(&labels, output)
}

/// Formats and displays labels in the requested output format.
fn display_labels(labels: &Vec<ConfluenceLabel>, output: &OutputFormat) -> Result<()> {
    print_listing(labels, output, || labels_listing(labels))
}

/// Adds labels to a Confluence page or blog post.
#[derive(Parser)]
pub struct AddCommand {
    /// Confluence page or blog post ID (e.g., 12345678). Also takes the page's
    /// or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's: a page's is then refused.
    #[arg(long)]
    pub blog: bool,

    /// Comma-separated list of labels to add.
    #[arg(long, value_delimiter = ',', required = true)]
    pub labels: Vec<String>,
}

impl AddCommand {
    /// Executes the add labels command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        run_add(
            &api,
            ConfluenceContentType::from_blog_flag(self.blog),
            &self.id,
            &self.labels,
        )
        .await
    }
}

/// Adds labels to a page or blog post and prints a confirmation naming what
/// the ID is (see [`ConfluenceApi::find_labels`]).
async fn run_add(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    labels: &[String],
) -> Result<()> {
    let (content_type, labels) = api
        .add_labels_to(content_type, id, labels, LABELS_CLI)
        .await?;
    safe_println!("{}", add_confirmation(&labels, content_type, id));
    Ok(())
}

/// The confirmation printed after adding labels: those added, then on a line
/// of their own those the content already had.
fn add_confirmation(
    labels: &ContentLabelsAdded,
    content_type: ConfluenceContentType,
    id: &str,
) -> String {
    let added = &labels.added;
    let mut text = if added.is_empty() {
        format!("Added no labels to {content_type} {id}.")
    } else {
        format!(
            "Added {} label(s) to {content_type} {id}: {}.",
            added.len(),
            added.join(", ")
        )
    };
    if !labels.already_present.is_empty() {
        text.push_str(&format!(
            "\nAlready on {content_type} {id}: {}.",
            labels.already_present.join(", ")
        ));
    }
    text
}

/// Removes labels from a Confluence page or blog post.
#[derive(Parser)]
pub struct RemoveCommand {
    /// Confluence page or blog post ID (e.g., 12345678). Also takes the page's
    /// or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's: a page's is then refused.
    #[arg(long)]
    pub blog: bool,

    /// Comma-separated list of labels to remove.
    #[arg(long, value_delimiter = ',', required = true)]
    pub labels: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads the labels
    /// to say which of them are there.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveCommand {
    /// Executes the remove labels command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = io::BufReader::new(io::stdin());
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        path_segment("content ID", &self.id)?;
        let asked = ConfluenceContentType::from_blog_flag(self.blog);
        let mut names = label_names(&self.labels)?;
        // Read the labels first, which says what the ID is, so that the output
        // names it and other content is refused, `--force` or not.
        let (content_type, on) = api
            .label_removal_target(asked, &self.id, LABELS_CLI)
            .await?;
        if !self.force || self.dry_run {
            // The prompt and the dry run name only the labels that are there
            // (rust-works/jiraiya#490). `--force` alone sends every name, as
            // it skips the prompt.
            let (present, absent) = partition_labels(names, &on);
            if !absent.is_empty() {
                safe_writeln!(
                    writer,
                    "Not on {content_type} {}: {}.",
                    self.id,
                    absent.join(", ")
                )?;
            }
            if present.is_empty() {
                let none = if self.dry_run {
                    "Would remove"
                } else {
                    "Removed"
                };
                safe_writeln!(writer, "{none} no labels from {content_type} {}.", self.id)?;
                return Ok(());
            }
            names = present;
        }
        let joined = names.join(", ");
        let count = names.len();
        let prompt = format!(
            "Remove {count} label(s) [{joined}] from {content_type} {}? [y/N] ",
            self.id
        );
        let dry_run_message = format!(
            "Would remove {count} label(s) from {content_type} {}: {joined}.",
            self.id
        );

        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;

        match outcome {
            GuardOutcome::Proceed => {
                let removed = api
                    .remove_labels_from(content_type, &self.id, &names)
                    .await?;
                safe_writeln!(
                    writer,
                    "Removed {} label(s) from {content_type} {}: {}.",
                    removed.len(),
                    self.id,
                    removed.join(", ")
                )?;
                Ok(())
            }
            GuardOutcome::Cancelled | GuardOutcome::DryRun => Ok(()),
        }
    }
}

/// Labels as a listing.
fn labels_listing(labels: &[crate::atlassian::confluence_types::ConfluenceLabel]) -> Listing {
    let rows = labels
        .iter()
        .map(|label| vec![Cell::new(&label.name), Cell::new(&label.prefix)]);
    // The rule spans the prefixes, the last column.
    Listing::new(Table::new(["NAME", "PREFIX"]).full_rule().rows(rows))
        .empty_text("No labels found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn sample_label(id: &str, name: &str, prefix: &str) -> ConfluenceLabel {
        ConfluenceLabel {
            id: id.to_string(),
            name: name.to_string(),
            prefix: prefix.to_string(),
        }
    }

    // ── LabelCommand struct ───────────────────────────────────────

    #[test]
    fn label_subcommands_list_variant() {
        let cmd = LabelCommand {
            command: LabelSubcommands::List(ListCommand {
                id: "12345".to_string(),
                blog: false,
                output: OutputFormat::Table,
            }),
        };
        assert!(matches!(cmd.command, LabelSubcommands::List(_)));
    }

    #[test]
    fn label_subcommands_add_variant() {
        let cmd = LabelCommand {
            command: LabelSubcommands::Add(AddCommand {
                id: "12345".to_string(),
                blog: false,
                labels: vec!["architecture".to_string(), "draft".to_string()],
            }),
        };
        assert!(matches!(cmd.command, LabelSubcommands::Add(_)));
    }

    #[test]
    fn label_subcommands_remove_variant() {
        let cmd = LabelCommand {
            command: LabelSubcommands::Remove(RemoveCommand {
                id: "12345".to_string(),
                blog: false,
                labels: vec!["draft".to_string()],
                force: true,
                dry_run: false,
            }),
        };
        assert!(matches!(cmd.command, LabelSubcommands::Remove(_)));
    }

    // ── display_labels ────────────────────────────────────────────

    #[test]
    fn display_labels_table() {
        let labels = vec![
            sample_label("1", "architecture", "global"),
            sample_label("2", "draft", "global"),
        ];
        assert!(display_labels(&labels, &OutputFormat::Table).is_ok());
    }

    #[test]
    fn display_labels_json() {
        let labels = vec![sample_label("1", "architecture", "global")];
        assert!(display_labels(&labels, &OutputFormat::Json).is_ok());
    }

    #[test]
    fn display_labels_yaml() {
        let labels = vec![sample_label("1", "architecture", "global")];
        assert!(display_labels(&labels, &OutputFormat::Yaml).is_ok());
    }

    #[test]
    fn display_labels_empty_table() {
        assert!(display_labels(&vec![], &OutputFormat::Table).is_ok());
    }

    // ── print_labels ──────────────────────────────────────────────

    #[test]
    fn labels_listing_without_labels() {
        assert_eq!(labels_listing(&[]).table_view(), "No labels found.\n");
    }

    #[test]
    fn labels_listing_orders_its_columns() {
        let labels = vec![
            sample_label("1", "architecture", "global"),
            sample_label("2", "draft", "global"),
        ];
        let listing = labels_listing(&labels);
        assert_eq!(
            listing.csv_view(),
            "NAME,PREFIX\r\narchitecture,global\r\ndraft,global\r\n"
        );
        assert_eq!(
            listing.table_view(),
            "NAME          PREFIX\n------------  ------\narchitecture  global\n\
             draft         global\n"
        );
    }

    // ── print confirmations ───────────────────────────────────────

    /// What an add of `added` did, to content that already had `present`.
    fn labels_added(added: &[&str], present: &[&str]) -> ContentLabelsAdded {
        let names = |names: &[&str]| names.iter().map(ToString::to_string).collect();
        ContentLabelsAdded {
            added: names(added),
            already_present: names(present),
        }
    }

    #[test]
    fn print_add_confirmation_single() {
        assert_eq!(
            add_confirmation(
                &labels_added(&["draft"], &[]),
                ConfluenceContentType::Page,
                "12345"
            ),
            "Added 1 label(s) to page 12345: draft."
        );
    }

    /// rust-works/jiraiya#508: a label already there is not counted as added.
    #[test]
    fn print_add_confirmation_names_what_was_already_there() {
        let page = ConfluenceContentType::Page;
        assert_eq!(
            add_confirmation(&labels_added(&["b"], &["a"]), page, "12345"),
            "Added 1 label(s) to page 12345: b.\nAlready on page 12345: a."
        );
        assert_eq!(
            add_confirmation(&labels_added(&[], &["a", "c"]), page, "12345"),
            "Added no labels to page 12345.\nAlready on page 12345: a, c."
        );
    }

    #[test]
    fn print_add_confirmation_multiple() {
        assert_eq!(
            add_confirmation(
                &labels_added(&["a", "b"], &[]),
                ConfluenceContentType::BlogPost,
                "12345"
            ),
            "Added 2 label(s) to blog post 12345: a, b."
        );
    }

    // ── run_list (wiremock) ──────────────────────────────────

    #[tokio::test]
    async fn run_list_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "name": "architecture", "prefix": "global"},
                        {"id": "2", "name": "draft", "prefix": "global"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_list(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &OutputFormat::Table
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_list_json_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345/labels"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {"id": "1", "name": "architecture", "prefix": "global"}
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_list(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &OutputFormat::Json
        )
        .await
        .is_ok());
    }

    // ── run_add (wiremock) ────────────────────────────────────

    #[tokio::test]
    async fn run_add_success() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &[]).await;

        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"prefix": "global", "name": "arch", "id": "1"}]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_add(
            &api,
            ConfluenceContentType::Page,
            "12345",
            &["arch".to_string()]
        )
        .await
        .is_ok());
    }

    #[tokio::test]
    async fn run_add_refuses_forbidden_characters_before_sending() {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let labels = ["good", "inv:colon", "a&b"].map(String::from);

        let error = run_add(&api, ConfluenceContentType::Page, "12345", &labels)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            error.starts_with(
                "Invalid label names \"inv:colon\" (has ':'), \"a&b\" (has '&'): Confluence \
                 does not allow"
            ),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_add_refuses_a_long_or_nul_label_before_sending() {
        let server = wiremock::MockServer::start().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let long = "日".repeat(256);
        let labels = ["good", long.as_str(), "a\0b"].map(String::from);

        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let error = run_add(&api, content_type, "12345", &labels)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                error.starts_with("Invalid label name \"a\\0b\" (has '\\0'): "),
                "{error}"
            );
            assert!(
                error.contains(&format!(
                    "Invalid label name \"{}…\" (256 long): Confluence allows at most 255",
                    long.chars().take(40).collect::<String>()
                )),
                "{error}"
            );
            assert!(error.ends_with("Nothing was added."), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── run_remove (wiremock) ─────────────────────────────────

    fn label_api(server: &wiremock::MockServer) -> ConfluenceApi {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        ConfluenceApi::new(client)
    }

    #[tokio::test]
    async fn remove_execute_force_calls_api() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Removed 1 label(s) from page 12345: draft."));
    }

    #[tokio::test]
    async fn remove_execute_force_calls_api_for_each_label() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft", "old"]).await;
        for label in &["draft", "old"] {
            wiremock::Mock::given(wiremock::matchers::method("DELETE"))
                .and(wiremock::matchers::path(
                    "/wiki/rest/api/content/12345/label",
                ))
                .and(wiremock::matchers::query_param("name", *label))
                .respond_with(wiremock::ResponseTemplate::new(204))
                .expect(1)
                .mount(&server)
                .await;
        }

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string(), "old".to_string()],
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Removed 2 label(s) from page 12345: draft, old."));
    }

    /// Answers the read of page 12345's labels, `names`, that a removal's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn mount_page_labels(server: &wiremock::MockServer, names: &[&str]) {
        let results: Vec<serde_json::Value> = names
            .iter()
            .map(|name| serde_json::json!({"id": "1", "name": name, "prefix": "global"}))
            .collect();
        crate::test_support::mount_delete_target(
            server,
            "/wiki/api/v2/pages/12345/labels",
            serde_json::json!({"results": results}),
        )
        .await;
    }

    /// rust-works/jiraiya#490: labels that are not on the page are named and
    /// left out, and with none on it nothing is asked or removed.
    #[tokio::test]
    async fn remove_names_the_labels_that_are_not_there() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["Draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let api = label_api(&server);
        let remove = |labels: &[&str], dry_run: bool| RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
            force: false,
            dry_run,
        };
        for (labels, dry_run, input, expected) in [
            (
                &["draft", "old"][..],
                true,
                &b""[..],
                "Not on page 12345: old.\nWould remove 1 label(s) from page 12345: draft.\n",
            ),
            (
                &["old"][..],
                true,
                &b""[..],
                "Not on page 12345: old.\nWould remove no labels from page 12345.\n",
            ),
            (
                &["old"][..],
                false,
                &b"y\n"[..],
                "Not on page 12345: old.\nRemoved no labels from page 12345.\n",
            ),
            (
                &["draft", "old"][..],
                false,
                &b"y\n"[..],
                "Not on page 12345: old.\nRemove 1 label(s) [draft] from page 12345? [y/N] \
                 Removed 1 label(s) from page 12345: draft.\n",
            ),
        ] {
            let mut input = std::io::Cursor::new(input.to_vec());
            let mut output = Vec::<u8>::new();
            remove(labels, dry_run)
                .execute_with_io(&api, &mut input, &mut output)
                .await
                .unwrap();
            assert_eq!(String::from_utf8(output).unwrap(), expected);
        }
    }

    /// Confluence lower-cases a label beyond ASCII, so one given with an
    /// upper-case `Ä` is found.
    #[tokio::test]
    async fn remove_finds_a_label_given_in_another_case() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["ärger"]).await;
        let api = label_api(&server);
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["Ärger".to_string()],
            force: false,
            dry_run: true,
        }
        .execute_with_io(&api, &mut input, &mut output)
        .await
        .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(!out.contains("Not on"), "{out}");
        assert!(out.starts_with("Would remove 1 label(s)"), "{out}");
    }

    /// A blog post's ID given without `--blog` is read as a blog post, as
    /// the removal, which takes any content ID, would remove its labels.
    #[tokio::test]
    async fn remove_reads_a_blog_posts_labels_given_without_blog() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/blogposts/12345/labels",
            serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
        )
        .await;
        let api = label_api(&server);
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["news".to_string()],
            force: false,
            dry_run: true,
        }
        .execute_with_io(&api, &mut input, &mut output)
        .await
        .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Would remove 1 label(s) from blog post 12345: news.\n"
        );
    }

    /// A write failure on the "Not on" line is reported.
    #[tokio::test]
    async fn remove_propagates_a_failed_not_on_line() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &[]).await;
        let api = label_api(&server);
        let err = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["old".to_string()],
            force: false,
            dry_run: true,
        }
        .execute_with_io(
            &api,
            &mut std::io::Cursor::new(Vec::new()),
            &mut FailingWriter,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn remove_from_a_missing_page_fails_before_asking() {
        let server = wiremock::MockServer::start().await;
        let api = label_api(&server);
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: false,
            dry_run: false,
        }
        .execute_with_io(&api, &mut input, &mut output)
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Page 12345 does not exist, or you cannot see it, so nothing was removed"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_execute_dry_run_skips_api_and_lists_labels() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft", "old"]).await;

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string(), "old".to_string()],
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(
            out,
            "Would remove 2 label(s) from page 12345: draft, old.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn labels_of_a_blog_post_are_listed_added_and_removed() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/labels",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": "1", "name": "news", "prefix": "global"}]
                })),
            )
            // Listed, then read again before each change: to say what the ID is.
            .expect(3)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"name": "news", "prefix": "global"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .and(wiremock::matchers::query_param("name", "news"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = label_api(&server);
        let blog = ConfluenceContentType::BlogPost;
        run_list(&api, blog, "777", &OutputFormat::Table)
            .await
            .unwrap();
        run_add(&api, blog, "777", &["news".to_string()])
            .await
            .unwrap();
        let cmd = RemoveCommand {
            id: "777".to_string(),
            blog: true,
            labels: vec!["news".to_string()],
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.contains("Remove 1 label(s) [news] from blog post 777?"),
            "{out}"
        );
        assert!(
            out.contains("Removed 1 label(s) from blog post 777: news."),
            "{out}"
        );
    }

    #[tokio::test]
    async fn remove_execute_prompt_yes_calls_api() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Remove 1 label(s) [draft] from page 12345?"));
        assert!(out.contains("Removed 1 label(s) from page 12345: draft."));
    }

    #[tokio::test]
    async fn remove_execute_prompt_no_skips_api() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        cmd.execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Removed"));
    }

    // ── AddCommand struct ─────────────────────────────────────────

    #[test]
    fn add_command_fields() {
        let cmd = AddCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["test".to_string()],
        };
        assert_eq!(cmd.id, "12345");
        assert_eq!(cmd.labels, vec!["test"]);
    }

    // ── RemoveCommand struct ──────────────────────────────────────

    #[test]
    fn remove_command_fields() {
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["test".to_string()],
            force: false,
            dry_run: false,
        };
        assert_eq!(cmd.id, "12345");
        assert_eq!(cmd.labels, vec!["test"]);
        assert!(!cmd.force);
        assert!(!cmd.dry_run);
    }

    #[test]
    fn remove_command_dry_run_field() {
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["test".to_string()],
            force: false,
            dry_run: true,
        };
        assert!(cmd.dry_run);
    }

    #[tokio::test]
    async fn remove_execute_force_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&api, &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("403"));
    }

    /// Force-mode + failing writer covers `?` on the post-API writeln.
    #[tokio::test]
    async fn remove_execute_force_propagates_writeln_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: true,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&api, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// Dry-run with a failing writer covers `?` on guard_destructive_with_io.
    #[tokio::test]
    async fn remove_execute_dry_run_propagates_guard_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        let api = label_api(&server);
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: false,
            dry_run: true,
        };
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut writer = FailingWriter;
        let err = cmd
            .execute_with_io(&api, &mut input, &mut writer)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    /// End-to-end exercise of the public `RemoveCommand::execute()`
    /// wrapper.
    #[tokio::test]
    async fn remove_execute_drives_create_client_and_calls_api() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_page_labels(&server, &["draft"]).await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/label",
            ))
            .and(wiremock::matchers::query_param("name", "draft"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let cmd = RemoveCommand {
            id: "12345".to_string(),
            blog: false,
            labels: vec!["draft".to_string()],
            force: true,
            dry_run: false,
        };
        cmd.execute().await.unwrap();
    }

    /// The public `ListCommand::execute()` and `AddCommand::execute()`
    /// wrappers, for a blog post.
    #[tokio::test]
    async fn list_and_add_execute_address_a_blog_post() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/labels",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            // Listed, then read again to say what the ID is.
            .expect(2)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;

        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        ListCommand {
            id: "777".to_string(),
            blog: true,
            output: OutputFormat::Json,
        }
        .execute()
        .await
        .unwrap();
        AddCommand {
            id: "777".to_string(),
            blog: true,
            labels: vec!["news".to_string()],
        }
        .execute()
        .await
        .unwrap();
    }

    /// A page's ID given with `--blog` is refused, saying to drop it; every
    /// label command says so, and none changes anything.
    #[tokio::test]
    async fn a_pages_id_given_with_blog_says_to_drop_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        let asked = ConfluenceContentType::BlogPost;
        for command in ["list", "add", "remove"] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let api = label_api(&server);
            let labels = vec!["news".to_string()];
            let err = match command {
                "list" => run_list(&api, asked, "777", &OutputFormat::Table).await,
                "add" => run_add(&api, asked, "777", &labels).await,
                _ => {
                    RemoveCommand {
                        id: "777".to_string(),
                        blog: true,
                        labels,
                        force: true,
                        dry_run: false,
                    }
                    .execute_with_io(&api, &mut std::io::Cursor::new(Vec::new()), &mut Vec::new())
                    .await
                }
            }
            .unwrap_err();
            assert_eq!(
                err.to_string(),
                other_type_hint("777", asked, LABELS_CLI),
                "{command}"
            );
            assert_other_type_probed(&server, "777", asked).await;
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    /// A blog post's ID given without `--blog` is listed, added to and
    /// removed from as a blog post's, and the output says so.
    #[tokio::test]
    async fn a_blog_posts_id_given_without_blog_is_named_as_a_blog_posts() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/blogposts/777/labels",
            serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"name": "fresh", "prefix": "global"}]}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/777/label"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            // Once forced and once asked.
            .expect(2)
            .mount(&server)
            .await;
        let api = label_api(&server);
        let page = ConfluenceContentType::Page;
        run_list(&api, page, "777", &OutputFormat::Table)
            .await
            .unwrap();
        let (found, added) = api
            .add_labels_to(page, "777", &["fresh".to_string()], LABELS_CLI)
            .await
            .unwrap();
        assert_eq!(found, ConfluenceContentType::BlogPost);
        assert_eq!(
            add_confirmation(&added, found, "777"),
            "Added 1 label(s) to blog post 777: fresh."
        );
        for force in [true, false] {
            let mut output = Vec::<u8>::new();
            RemoveCommand {
                id: "777".to_string(),
                blog: false,
                labels: vec!["news".to_string()],
                force,
                dry_run: false,
            }
            .execute_with_io(
                &api,
                &mut std::io::Cursor::new(b"y\n".to_vec()),
                &mut output,
            )
            .await
            .unwrap();
            let out = String::from_utf8(output).unwrap();
            assert!(
                out.ends_with("Removed 1 label(s) from blog post 777: news.\n"),
                "{out}"
            );
        }
    }

    /// A page's labels read answered with a 400, as Confluence does the
    /// comment listings of the other type's ID, still finds the blog post.
    #[tokio::test]
    async fn a_400_for_a_pages_labels_still_finds_the_blog_post() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/777/labels"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Invalid input"))
            .mount(&server)
            .await;
        crate::test_support::mount_delete_target(
            &server,
            "/wiki/api/v2/blogposts/777/labels",
            serde_json::json!({"results": [{"id": "1", "name": "news", "prefix": "global"}]}),
        )
        .await;
        let (found, labels) = label_api(&server)
            .find_labels(ConfluenceContentType::Page, "777", LABELS_CLI, None)
            .await
            .unwrap();
        assert_eq!((found, labels.len()), (ConfluenceContentType::BlogPost, 1));
    }

    /// A folder or other content is refused by every label command, naming it
    /// and what to use instead, with nothing changed.
    #[tokio::test]
    async fn a_folders_id_is_refused_by_every_label_command() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_read_as_other_content(&server, "777", "folder").await;
        let api = label_api(&server);
        let expected = "777 is a folder, not a page or blog post: jiraiya labels only pages and \
                        blog posts (`confluence folder get` shows a folder)";
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            let noun = asked.noun();
            let expected = if blog {
                expected.replace("page or blog post", noun)
            } else {
                expected.to_string()
            };
            let labels = vec!["news".to_string()];
            let list = run_list(&api, asked, "777", &OutputFormat::Table).await;
            let add = run_add(&api, asked, "777", &labels).await;
            let remove = RemoveCommand {
                id: "777".to_string(),
                blog,
                labels,
                force: true,
                dry_run: false,
            }
            .execute_with_io(&api, &mut std::io::Cursor::new(Vec::new()), &mut Vec::new())
            .await;
            for (command, result) in [("list", list), ("add", add), ("remove", remove)] {
                let err = result.unwrap_err();
                assert_eq!(err.to_string(), expected, "{command} blog={blog}");
            }
        }
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }
}
