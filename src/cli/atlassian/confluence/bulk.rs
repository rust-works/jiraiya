//! CLI commands that change every page or blog post a CQL query matches
//! (rust-works/jiraiya#469). The engine is
//! [`crate::atlassian::confluence_api`]'s bulk module, which the
//! `confluence_bulk_*` MCP tools share.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::{ArgGroup, Args, Parser, Subcommand};

use crate::atlassian::confluence_api::{
    BulkChange, BulkOutcome, BulkReport, ConfluenceApi, BULK_CLI,
};
use crate::cli::atlassian::confluence::restriction::RestrictionOperation;
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::ask;
use crate::utils::terminal;

/// Changes every page a CQL query matches.
#[derive(Parser)]
pub struct BulkCommand {
    /// The bulk subcommand to execute.
    #[command(subcommand)]
    pub command: BulkSubcommands,
}

/// Bulk subcommands.
#[derive(Subcommand)]
pub enum BulkSubcommands {
    /// Adds or removes labels on every page and blog post a query matches.
    Label(BulkLabelCommand),
    /// Moves every page a query matches under one page or folder (mirrors the `confluence_bulk_move` MCP tool).
    ///
    /// Pages are appended under `--target` in the order the query gives them
    /// (`ORDER BY title`, say), each with everything under it. A matched page
    /// that is under another matched page is not moved by itself, since it goes
    /// with that one, and a page already directly under the target stays.
    ///
    /// The whole run is refused, before anything moves, when the query matches
    /// anything but pages, matches the target or a page above it, or matches a
    /// page in another space than the target's without `--allow-cross-space`.
    Move(BulkMoveCommand),
    /// Moves every page and blog post a query matches to the trash (mirrors the `confluence_bulk_delete` MCP tool).
    ///
    /// Nothing is purged: restore from the trash with `confluence restore` or
    /// `confluence blog restore`. Pages and folders under a deleted page that
    /// the query does not match are not deleted: they move up to its parent,
    /// and restoring the page does not move them back.
    Delete(BulkRunCommand),
    /// Restricts viewing or editing of every page and blog post a query matches (mirrors the `confluence_bulk_restrict` MCP tool).
    ///
    /// Grants one user or group the restriction, as `confluence restriction
    /// grant` does. Content that already names the user or group is left as it
    /// is.
    ///
    /// Where the operation has no user or group yet, and the one named is not
    /// you, your own account is granted first, so that the restriction cannot
    /// shut you out. Someone a view restriction names can edit only if an edit
    /// restriction names them too, so the first `read` restriction on content
    /// that is not restricted for editing grants you `update` as well. The dry
    /// run says where either happens. A user other than you is looked up first,
    /// and a grant that fails after one to you stops the run.
    Restrict(BulkRestrictCommand),
    /// Watches every page and blog post a query matches (mirrors the `confluence_bulk_watch` MCP tool).
    Watch(BulkRunCommand),
    /// Stops watching every page and blog post a query matches (mirrors the `confluence_bulk_unwatch` MCP tool).
    Unwatch(BulkRunCommand),
}

impl BulkCommand {
    /// Executes the bulk command.
    pub async fn execute(self) -> Result<()> {
        let (change, run) = self.command.into_parts();
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        run.run_with_io(&api, change, &mut reader, &mut io::stdout())
            .await
    }
}

impl BulkSubcommands {
    /// What the subcommand changes, and how it runs.
    fn into_parts(self) -> (BulkChange, BulkRunCommand) {
        match self {
            Self::Label(cmd) => match cmd.command {
                BulkLabelSubcommands::Add(cmd) => (BulkChange::AddLabels(cmd.labels), cmd.run),
                BulkLabelSubcommands::Remove(cmd) => {
                    (BulkChange::RemoveLabels(cmd.labels), cmd.run)
                }
            },
            Self::Move(cmd) => (
                BulkChange::Move {
                    target: cmd.target,
                    allow_cross_space: cmd.allow_cross_space,
                },
                cmd.run,
            ),
            Self::Delete(run) => (BulkChange::Delete, run),
            Self::Restrict(cmd) => (
                BulkChange::Restrict {
                    operation: cmd.operation.as_str().to_string(),
                    account_id: cmd.account_id,
                    group: cmd.group,
                },
                cmd.run,
            ),
            Self::Watch(run) => (BulkChange::Watch, run),
            Self::Unwatch(run) => (BulkChange::Unwatch, run),
        }
    }
}

/// Adds or removes labels in bulk.
#[derive(Parser)]
pub struct BulkLabelCommand {
    /// The label subcommand to execute.
    #[command(subcommand)]
    pub command: BulkLabelSubcommands,
}

/// Bulk label subcommands.
#[derive(Subcommand)]
pub enum BulkLabelSubcommands {
    /// Adds labels to every page and blog post a query matches (mirrors the `confluence_bulk_label_add` MCP tool).
    Add(BulkLabelsCommand),
    /// Removes labels from every page and blog post a query matches (mirrors the `confluence_bulk_label_remove` MCP tool).
    ///
    /// Only the labels each one has are removed; one with none of them is
    /// left as it is.
    Remove(BulkLabelsCommand),
}

/// The labels of a bulk label change.
#[derive(Parser)]
pub struct BulkLabelsCommand {
    /// Comma-separated list of labels.
    #[arg(long, value_delimiter = ',', required = true)]
    pub labels: Vec<String>,

    /// The query and how to run.
    #[command(flatten)]
    pub run: BulkRunCommand,
}

/// Moves what a query matches.
#[derive(Parser)]
pub struct BulkMoveCommand {
    /// The new parent: a page or folder ID. Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub target: String,

    /// Allow matches in another space than the target's, which move there,
    /// with everything under them, and change their permissions, URLs and
    /// search scope.
    #[arg(long)]
    pub allow_cross_space: bool,

    /// The query and how to run.
    #[command(flatten)]
    pub run: BulkRunCommand,
}

/// Restricts what a query matches.
#[derive(Parser)]
#[command(group(ArgGroup::new("subject").required(true).args(["account_id", "group"])))]
pub struct BulkRestrictCommand {
    /// Operation the restriction applies to.
    #[arg(long, value_enum)]
    pub operation: RestrictionOperation,

    /// Atlassian `accountId` of the user. Mutually exclusive with `--group`.
    #[arg(long)]
    pub account_id: Option<String>,

    /// Group ID or name; a name is looked up to find its ID (see
    /// `confluence group search`). Mutually exclusive with `--account-id`.
    #[arg(long)]
    pub group: Option<String>,

    /// The query and how to run.
    #[command(flatten)]
    pub run: BulkRunCommand,
}

/// The query of a bulk change and the flags every one takes.
#[derive(Args, Debug)]
pub struct BulkRunCommand {
    /// CQL query choosing what to change (e.g. `type = page AND label =
    /// "stale"`). It may match at most 500 results, and only content the
    /// command takes.
    #[arg(long)]
    pub cql: String,

    /// How many results the query is expected to match, as `--dry-run` counts
    /// them. Required to change anything: when the query matches another
    /// number, nothing is changed.
    #[arg(long, value_name = "N", required_unless_present = "dry_run")]
    pub expect_count: Option<usize>,

    /// Lists every match and what would be done to it, changing nothing.
    #[arg(long)]
    pub dry_run: bool,

    /// Skips the confirmation prompt. `--expect-count` is still required.
    #[arg(long)]
    pub force: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl BulkRunCommand {
    /// Plans `change`, holds it to the expected count, asks unless `--force`,
    /// and carries it out, writing the report.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        change: BulkChange,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        // Before any request: without it nothing may be changed.
        if self.expect_count.is_none() && !self.dry_run {
            bail!("Pass --expect-count with the number --dry-run counts, or --dry-run");
        }
        let plan = api.plan_bulk(&self.cql, change, BULK_CLI).await?;
        if let Some(expected) = self.expect_count {
            plan.expect_count(expected)?;
        }
        let expected = match self.expect_count {
            Some(expected) if !self.dry_run => expected,
            _ => {
                let report = plan.preview();
                let footnote = Footnote::HowToRun;
                return write_report(&report, &plan.summary(), footnote, &self.output, writer);
            }
        };
        if !self.force && plan.changes_anything() {
            let summary = plan.summary();
            let (preview, table) = (plan.preview(), OutputFormat::Table);
            write_report(&preview, &summary, Footnote::BeforeAsking, &table, writer)?;
            let prompt = format!("{}? [y/N] ", capitalise(&terminal::line(&summary)));
            if !ask(&format!("\n{prompt}"), reader, writer)? {
                return Ok(());
            }
        }
        let report = api.apply_bulk(&plan, expected, BULK_CLI).await?;
        let footnote = Footnote::Done;
        write_report(&report, &plan.summary(), footnote, &self.output, writer)?;
        if let Some(failure) = report.failure {
            bail!(failure);
        }
        Ok(())
    }
}

/// Upper-cases the first character of `s`.
fn capitalise(s: &str) -> String {
    let mut chars = s.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().collect::<String>() + chars.as_str()
    })
}

impl JsonlSerialize for BulkReport {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.results.iter(), out)
    }
}

/// What the line under a report's table says.
#[derive(Clone, Copy)]
enum Footnote {
    /// A dry run: what the run would do, and how to ask for it.
    HowToRun,
    /// The preview a question follows: how many the query matches.
    BeforeAsking,
    /// What was done.
    Done,
}

/// Writes a report in `output`.
fn write_report(
    report: &BulkReport,
    summary: &str,
    footnote: Footnote,
    output: &OutputFormat,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    write_listing(report, output, writer, || {
        report_listing(report, summary, footnote)
    })
}

/// A row for each match, with what was done and what else the change does.
fn report_listing(report: &BulkReport, summary: &str, footnote: Footnote) -> Listing {
    let rows = report.results.iter().map(|result| {
        vec![
            Cell::new(&result.id),
            Cell::new(result.content_type.as_str()),
            Cell::new(&result.space_key),
            Cell::new(result.outcome.label()),
            Cell::new(&result.title),
            Cell::new(result.detail.clone().unwrap_or_default()),
        ]
    });
    let table = Table::new(["ID", "TYPE", "SPACE", "OUTCOME", "TITLE", "DETAIL"]).rows(rows);
    let counted = match footnote {
        Footnote::HowToRun => format!(
            "Would {summary}. The query matches {}: pass --expect-count {} to do it.",
            report.matched, report.matched
        ),
        Footnote::BeforeAsking => format!("The query matches {}.", report.matched),
        Footnote::Done => {
            let ids = &report.ids;
            let counts = [
                (ids.changed.len(), BulkOutcome::Changed),
                (ids.unchanged.len(), BulkOutcome::Unchanged),
                (ids.failed.len(), BulkOutcome::Failed),
                (ids.not_tried.len(), BulkOutcome::NotTried),
            ]
            .into_iter()
            .filter(|(count, _)| *count > 0)
            .map(|(count, outcome)| format!("{count} {}", outcome.label()))
            .collect::<Vec<_>>()
            .join(", ");
            format!("Of {} matched: {counts}.", report.matched)
        }
    };
    report
        .notes
        .iter()
        .fold(Listing::new(table).note(counted), |listing, note| {
            listing.note(note.clone())
        })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use wiremock::MockServer;

    use super::*;
    use crate::atlassian::confluence_api::bulk_test_site::*;

    fn parse(args: &[&str]) -> Result<BulkCommand, clap::Error> {
        BulkCommand::try_parse_from(std::iter::once("bulk").chain(args.iter().copied()))
    }

    fn parts(args: &[&str]) -> (BulkChange, BulkRunCommand) {
        parse(args).unwrap().command.into_parts()
    }

    /// Runs `args` against `server` with `input` on standard input; returns
    /// the result and what was written.
    async fn run(server: &MockServer, args: &[&str], input: &str) -> (Result<()>, String) {
        let (change, command) = parts(args);
        let mut reader = Cursor::new(input.to_string().into_bytes());
        let mut out = Vec::new();
        let result = command
            .run_with_io(&api(server), change, &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    async fn mount_watches(server: &MockServer, statuses: &[(&str, u16)]) {
        for (id, status) in statuses {
            let at = format!("/wiki/rest/api/user/watch/content/{id}");
            mount(server, "POST", &at, *status).await;
        }
    }

    #[test]
    fn only_a_dry_run_goes_without_the_expected_count() {
        for command in [
            vec!["delete"],
            vec!["watch"],
            vec!["unwatch"],
            vec!["label", "add", "--labels", "a"],
            vec!["label", "remove", "--labels", "a"],
            vec!["move", "--target", "9"],
            vec!["restrict", "--operation", "read", "--group", "devs"],
        ] {
            let with = |tail: &[&str]| {
                let mut args = command.clone();
                args.extend(["--cql", "type = page"]);
                args.extend(tail);
                parse(&args)
            };
            for tail in [vec![], vec!["--force"]] {
                let error = with(&tail).err().unwrap().to_string();
                assert!(error.contains("--expect-count"), "{command:?}: {error}");
            }
            assert!(with(&["--dry-run"]).is_ok(), "{command:?}");
            assert!(with(&["--expect-count", "2"]).is_ok(), "{command:?}");
        }
    }

    #[test]
    fn the_subcommands_name_their_change() {
        let (change, run) = parts(&["label", "add", "--labels", "a,b", "--cql", "x", "--dry-run"]);
        assert_eq!(
            change,
            BulkChange::AddLabels(vec!["a".to_string(), "b".to_string()])
        );
        assert_eq!(run.cql, "x");
        let (change, _) = parts(&[
            "label",
            "remove",
            "--labels",
            "a",
            "--cql",
            "x",
            "--dry-run",
        ]);
        assert_eq!(change, BulkChange::RemoveLabels(vec!["a".to_string()]));
        let (change, _) = parts(&[
            "move",
            "--target",
            "9",
            "--allow-cross-space",
            "--cql",
            "x",
            "--dry-run",
        ]);
        assert_eq!(
            change,
            BulkChange::Move {
                target: "9".to_string(),
                allow_cross_space: true
            }
        );
        let (change, _) = parts(&[
            "restrict",
            "--operation",
            "update",
            "--account-id",
            "abc",
            "--cql",
            "x",
            "--dry-run",
        ]);
        assert_eq!(
            change,
            BulkChange::Restrict {
                operation: "update".to_string(),
                account_id: Some("abc".to_string()),
                group: None
            }
        );
        for (name, expected) in [
            ("delete", BulkChange::Delete),
            ("watch", BulkChange::Watch),
            ("unwatch", BulkChange::Unwatch),
        ] {
            assert_eq!(parts(&[name, "--cql", "x", "--dry-run"]).0, expected);
        }
        // A restriction names exactly one of a user and a group.
        for subject in [vec![], vec!["--account-id", "a", "--group", "g"]] {
            let mut args = vec!["restrict", "--operation", "read", "--cql", "x", "--dry-run"];
            args.extend(subject);
            assert!(parse(&args).is_err(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn a_run_without_the_count_sends_no_request() {
        let server = MockServer::start().await;
        let (change, mut command) = parts(&["delete", "--cql", "x", "--dry-run"]);
        command.dry_run = false;
        command.force = true;
        let error = command
            .run_with_io(&api(&server), change, &mut Cursor::new(""), &mut Vec::new())
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Pass --expect-count"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_lists_every_match_and_the_count() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        let (result, out) = run(&server, &["watch", "--cql", "x", "--dry-run"], "").await;
        result.unwrap();
        assert_eq!(
            out,
            "ID  TYPE  SPACE  OUTCOME       TITLE  DETAIL\n\
             --  ----  -----  ------------  -----  ------\n\
             1   page  ENG    would change  T1\n\
             2   page  ENG    would change  T2\n\
             \nWould watch 2 pages. The query matches 2: pass --expect-count 2 to do it.\n"
        );
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn another_count_than_expected_changes_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        for tail in [vec!["--force"], vec!["--dry-run"], vec![]] {
            let mut args = vec!["watch", "--cql", "x", "--expect-count", "1"];
            args.extend(tail);
            let (result, out) = run(&server, &args, "y\n").await;
            let error = result.unwrap_err().to_string();
            assert!(error.contains("not the 1 expected"), "{error}");
            assert_eq!(out, "");
        }
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn it_lists_the_matches_and_asks_before_changing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount_watches(&server, &[("1", 204), ("2", 204)]).await;
        let args = ["watch", "--cql", "x", "--expect-count", "2"];

        let (result, out) = run(&server, &args, "n\n").await;
        result.unwrap();
        assert!(out.contains("would change  T2"), "{out}");
        // The count was given, so the question does not ask for it.
        assert!(
            out.contains("\nThe query matches 2.\n\nWatch 2 pages?"),
            "{out}"
        );
        assert!(!out.contains("--expect-count"), "{out}");
        assert!(
            out.ends_with("\nWatch 2 pages? [y/N] Cancelled.\n"),
            "{out}"
        );
        let (result, _) = run(&server, &args, "").await;
        assert!(result.is_err());
        assert!(writes(&server).await.is_empty());

        let (result, out) = run(&server, &args, "y\n").await;
        result.unwrap();
        assert!(out.ends_with("\nOf 2 matched: 2 changed.\n"), "{out}");
        assert_eq!(writes(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn force_writes_the_report_and_a_failure_fails_the_command() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount_watches(&server, &[("1", 204), ("2", 403)]).await;
        let (result, out) = run(
            &server,
            &[
                "watch",
                "--cql",
                "x",
                "--expect-count",
                "2",
                "--force",
                "-o",
                "jsonl",
            ],
            "",
        )
        .await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Bulk watch did not complete: of 2 matched, 1 failed"
        );
        let lines: Vec<serde_json::Value> = out
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0]["outcome"], "changed");
        assert_eq!(lines[1]["outcome"], "failed");
    }

    #[tokio::test]
    async fn with_nothing_to_change_nothing_is_asked() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", (&[ME], &[]), (&[], &[])).await;
        let (result, out) = run(
            &server,
            &[
                "restrict",
                "--operation",
                "read",
                "--account-id",
                ME,
                "--cql",
                "x",
                "--expect-count",
                "1",
            ],
            "",
        )
        .await;
        result.unwrap();
        assert!(!out.contains("[y/N]"), "{out}");
        assert!(out.contains("Of 1 matched: 1 unchanged."), "{out}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn execute_runs_with_the_environment_s_credentials() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        parse(&["delete", "--cql", "x", "--dry-run"])
            .unwrap()
            .execute()
            .await
            .unwrap();
        assert!(writes(&server).await.is_empty());
    }
}
