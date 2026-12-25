//! CLI commands that archive and unarchive JIRA issues, follow the tasks Jira
//! runs for that, and export the archived issues.

use std::collections::BTreeSet;
use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::Parser;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_archive::{
    ArchiveAction, ArchiveTask, ArchivedIssueFilters, JqlArchivePlan, EXPORT_DELIVERY,
    MAX_ARCHIVE_ISSUES,
};
use crate::atlassian::jira_bulk::describe_keys;
use crate::cli::atlassian::format::{
    write_listing, write_scalar_jsonl, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::jira::bulk::WaitPolicy;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_write, safe_writeln};

/// Archives issues.
#[derive(Parser)]
pub struct ArchiveCommand {
    /// Issue keys or IDs, at most 1,000. Each also takes the issue's URL.
    #[arg(
        value_name = "KEY",
        required_unless_present = "jql",
        conflicts_with = "jql",
        value_parser = pasted_url::issue_key
    )]
    pub keys: Vec<String>,

    /// Archives the issues a JQL query matches, at most 100,000.
    #[arg(long)]
    pub jql: Option<String>,

    /// With --jql, waits for Jira's task and prints its result.
    #[arg(long, requires = "jql", conflicts_with = "keys")]
    pub wait: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be sent without archiving anything. It still runs
    /// --jql.
    #[arg(long)]
    pub dry_run: bool,
}

impl ArchiveCommand {
    /// Archives the issues.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(
            &client,
            WaitPolicy::default(),
            &mut reader,
            &mut io::stdout(),
        )
        .await
    }

    /// Archives by key or by query, after asking.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let Some(jql) = self.jql.as_deref() else {
            let flags = Flags {
                force: self.force,
                dry_run: self.dry_run,
            };
            return by_key(
                client,
                ArchiveAction::Archive,
                &self.keys,
                flags,
                reader,
                writer,
            )
            .await;
        };
        let asks = !self.force && !self.dry_run;
        let plan = client.plan_jql_archive(jql, asks).await?;
        let reach = plan.reach();
        if !self.dry_run {
            safe_writeln!(writer, "{reach}")?;
        }
        if asks && plan.matched.is_none() {
            safe_writeln!(
                writer,
                "More than {MAX_ARCHIVE_ISSUES} issues match, so after your answer only the \
                 count is compared again, not which issues match."
            )?;
        }
        let dry_run_message = format!(
            "Would archive the issues matching this query. {reach}\n\nPOST {}\n{}",
            plan.path,
            terminal::json(&serde_json::to_string_pretty(&plan.body)?)
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: "Archive every issue the query matches? Archived issues are hidden \
                         from search and boards. [y/N] ",
                dry_run_message: &dry_run_message,
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            // Jira runs the query again when it archives, so see first whether
            // what it matches changed while the question waited.
            let again = client.plan_jql_archive(jql, plan.matched.is_some()).await?;
            unchanged(&plan, &again)?;
        }
        let submitted = client.send_jql_archive(&plan).await?;
        let id = terminal::line(&submitted.task_id);
        if !self.wait {
            safe_writeln!(
                writer,
                "Jira started task {id} to archive them. Nothing is reported as archived yet; \
                 see how it went with `jira archive-status {id}`."
            )?;
            return Ok(());
        }
        safe_writeln!(writer, "Jira started task {id}; waiting for it.")?;
        let task = client
            .wait_for_archive_task(&submitted.task_id, wait.interval, wait.timeout)
            .await?;
        safe_write!(writer, "{}", task.text())?;
        if let Some(problem) = task.problem() {
            bail!("{problem}");
        }
        Ok(())
    }
}

/// Refuses when `again` shows that the query no longer matches what `asked`
/// did: by issue when both read every match, and by count in every case.
fn unchanged(asked: &JqlArchivePlan, again: &JqlArchivePlan) -> Result<()> {
    if let (Some(before), Some(after)) = (&asked.matched, &again.matched) {
        if before != after {
            let only_in = |a: &BTreeSet<String>, b: &BTreeSet<String>| {
                let keys: Vec<String> = a.difference(b).cloned().collect();
                if keys.is_empty() {
                    "none".to_string()
                } else {
                    terminal::line(&describe_keys(&keys))
                }
            };
            bail!(
                "Nothing was archived: the query no longer matches the same issues as when you \
                 were asked (newly matched: {}; no longer matched: {}). Look at it, then run \
                 the command again",
                only_in(after, before),
                only_in(before, after)
            );
        }
    }
    if asked.count != again.count {
        bail!(
            "Nothing was archived: the query matched about {} when you were asked and about {} \
             now. Look at it, then run the command again",
            asked.count,
            again.count
        );
    }
    if asked.matched.is_some() && again.matched.is_none() {
        bail!(
            "Nothing was archived: more than {MAX_ARCHIVE_ISSUES} issues match now, so they \
             cannot be compared with those matched when you were asked. Look at it, then run \
             the command again"
        );
    }
    Ok(())
}

/// The confirmation flags of a write.
#[derive(Clone, Copy)]
struct Flags {
    force: bool,
    dry_run: bool,
}

/// Archives or unarchives the issues `keys` name, after asking, and fails when
/// Jira did not change them all.
async fn by_key(
    client: &AtlassianClient,
    action: ArchiveAction,
    keys: &[String],
    flags: Flags,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let plan = client.plan_issue_archive(action, keys)?;
    let summary = plan.summary();
    let effect = match action {
        ArchiveAction::Archive => "Archived issues are hidden from search and boards.",
        ArchiveAction::Unarchive => "They come back into search and boards.",
    };
    let prompt = format!("{}? {effect} [y/N] ", capitalised(&summary));
    let dry_run_message = format!(
        "Would {summary}.\n\nPUT {}\n{}",
        plan.path,
        terminal::json(&serde_json::to_string_pretty(&plan.body)?)
    );
    let outcome = guard_destructive_with_io(
        &GuardOptions {
            prompt: &prompt,
            dry_run_message: &dry_run_message,
            force: flags.force,
            dry_run: flags.dry_run,
        },
        reader,
        writer,
    )?;
    if outcome != GuardOutcome::Proceed {
        return Ok(());
    }
    let report = client.send_issue_archive(&plan).await?;
    safe_write!(writer, "{}", report.text(action))?;
    if let Some(problem) = report.problem(action, Some(plan.keys.len())) {
        bail!("{problem}");
    }
    Ok(())
}

/// Unarchives issues.
#[derive(Parser)]
pub struct UnarchiveCommand {
    /// Issue keys or IDs, at most 1,000. Each also takes the issue's URL.
    #[arg(value_name = "KEY", required = true, value_parser = pasted_url::issue_key)]
    pub keys: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be sent without unarchiving anything.
    #[arg(long)]
    pub dry_run: bool,
}

impl UnarchiveCommand {
    /// Unarchives the issues.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Unarchives the issues, after asking.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let flags = Flags {
            force: self.force,
            dry_run: self.dry_run,
        };
        by_key(
            client,
            ArchiveAction::Unarchive,
            &self.keys,
            flags,
            reader,
            writer,
        )
        .await
    }
}

/// Shows a task.
#[derive(Parser)]
pub struct ArchiveStatusCommand {
    /// The task ID that `jira archive --jql` or `jira export-archived` printed.
    pub task_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl JsonlSerialize for ArchiveTask {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl ArchiveStatusCommand {
    /// Shows the task.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.run(&client, &mut io::stdout()).await
    }

    /// Writes the task, and fails for one that did not fully succeed.
    async fn run(&self, client: &AtlassianClient, writer: &mut (dyn Write + Send)) -> Result<()> {
        let task = client.archive_task(&self.task_id).await?;
        write_listing(&task, &self.output, writer, || {
            Listing::new(Table::fields([
                ("Task", task.task_id.clone()),
                ("Status", task.status.clone()),
                ("Progress percent", task.progress_percent.to_string()),
                ("Message", task.message.clone().unwrap_or_default()),
                (
                    "Result",
                    task.result
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_default(),
                ),
            ]))
            .text(task.text())
            .maybe_note(task.note.map(str::to_string))
        })?;
        if let Some(problem) = task.problem() {
            bail!("{problem}");
        }
        Ok(())
    }
}

/// Exports archived issues.
#[derive(Parser)]
pub struct ExportArchivedCommand {
    /// Only issues of these projects, by key. Also takes a project's URL.
    #[arg(
        long = "project",
        value_name = "KEY",
        value_delimiter = ',',
        value_parser = pasted_url::project_key
    )]
    pub projects: Vec<String>,

    /// Only issues archived by these users, by account ID.
    #[arg(long, value_name = "ACCOUNT_ID", value_delimiter = ',')]
    pub archived_by: Vec<String>,

    /// Only issues reported by these users, by account ID.
    #[arg(long = "reporter", value_name = "ACCOUNT_ID", value_delimiter = ',')]
    pub reporters: Vec<String>,

    /// Only issues of these types, by issue type ID.
    #[arg(long = "issue-type", value_name = "ID", value_delimiter = ',')]
    pub issue_types: Vec<String>,

    /// Only issues archived after this date (YYYY-MM-DD).
    #[arg(long, value_name = "DATE", requires = "archived_before")]
    pub archived_after: Option<String>,

    /// Only issues archived before this date (YYYY-MM-DD).
    #[arg(long, value_name = "DATE", requires = "archived_after")]
    pub archived_before: Option<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl ExportArchivedCommand {
    /// Asks Jira for the export.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// The filters the flags ask for.
    fn filters(&self) -> ArchivedIssueFilters {
        let given = |values: &[String]| (!values.is_empty()).then(|| values.to_vec());
        ArchivedIssueFilters {
            projects: given(&self.projects),
            archived_by: given(&self.archived_by),
            reporters: given(&self.reporters),
            issue_types: given(&self.issue_types),
            archived_after: self.archived_after.clone(),
            archived_before: self.archived_before.clone(),
        }
    }

    /// Asks for the export, after asking the user.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client.plan_archived_export(&self.filters())?;
        let summary = plan.summary();
        let prompt = format!(
            "{}? Jira emails the file to you. [y/N] ",
            capitalised(&summary)
        );
        let dry_run_message = format!(
            "Would {summary}. Jira would email the file to you.\n\nPUT {}\n{}",
            plan.path,
            terminal::json(&serde_json::to_string_pretty(&plan.body)?)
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
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        let submitted = client.send_archived_export(&plan).await?;
        let id = terminal::line(&submitted.task_id);
        safe_writeln!(
            writer,
            "Jira accepted the export as task {id}{}.\n{EXPORT_DELIVERY}\nFollow it with `jira \
             archive-status {id}`.",
            submitted
                .status
                .as_deref()
                .map(|status| format!(" ({})", terminal::line(status)))
                .unwrap_or_default()
        )?;
        if let Some(filters) = &submitted.filters_read {
            safe_writeln!(writer, "Filters Jira read: {}", terminal::line(filters))?;
        }
        if let Some(url) = &submitted.file_url {
            safe_writeln!(
                writer,
                "Jira also gave a link to the file: {}",
                terminal::line(url)
            )?;
        }
        for warning in &submitted.warnings {
            safe_writeln!(writer, "Warning: {warning}")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;
    use std::time::Duration;

    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::writes_sent;

    const WAIT: WaitPolicy = WaitPolicy {
        interval: Duration::from_millis(1),
        timeout: Duration::from_secs(5),
    };

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn parse<C: Parser>(args: &[&str]) -> C {
        C::try_parse_from(std::iter::once("cmd").chain(args.iter().copied())).unwrap()
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// A server that archives by key, answering with `report`.
    async fn server_with_report(report: Value) -> MockServer {
        let server = MockServer::start().await;
        for at in ["/rest/api/3/issue/archive", "/rest/api/3/issue/unarchive"] {
            mount(&server, "PUT", at, 200, report.clone()).await;
        }
        server
    }

    /// A server whose queries match the counts of `counts`, one after another.
    async fn server_for_query(counts: &[u64]) -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "POST",
            "/rest/api/3/jql/parse",
            200,
            json!({"queries": [{"errors": []}]}),
        )
        .await;
        for count in counts {
            Mock::given(method("POST"))
                .and(path("/rest/api/3/search/approximate-count"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"count": count})))
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        mount(
            &server,
            "POST",
            "/rest/api/3/search/jql",
            200,
            json!({"issues": [{"id": "1", "key": "A-1", "fields": {"summary": "One"}}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/issue/archive",
            202,
            json!("https://example.atlassian.net/rest/api/3/task/1010"),
        )
        .await;
        server
    }

    /// How many archive requests `server` got.
    async fn archives_sent(server: &MockServer) -> usize {
        writes_sent(server)
            .await
            .iter()
            .filter(|sent| sent.contains("/issue/") || sent.contains("/issues/"))
            .count()
    }

    async fn archive(server: &MockServer, args: &[&str], input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::<u8>::new();
        let result = parse::<ArchiveCommand>(args)
            .run_with_io(&client(server), WAIT, &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn archive_asks_and_reports_what_jira_did() {
        let server = server_with_report(json!({"numberOfIssuesUpdated": 3})).await;
        let (result, out) = archive(&server, &["A-1", "A-2"], b"y\n").await;
        result.unwrap();
        assert!(
            out.starts_with("Archive 2 issues (A-1, A-2), each with its sub-tasks? Archived"),
            "{out}"
        );
        assert!(
            out.ends_with("Jira archived 3 issues, sub-tasks included.\n"),
            "{out}"
        );
        assert_eq!(archives_sent(&server).await, 1);
    }

    #[tokio::test]
    async fn archive_and_unarchive_declined_or_dry_run_send_nothing() {
        let server = server_with_report(json!({"numberOfIssuesUpdated": 1})).await;
        let (result, out) = archive(&server, &["A-1"], b"n\n").await;
        result.unwrap();
        assert!(out.ends_with("Cancelled.\n"), "{out}");
        let (result, _) = archive(&server, &["A-1"], b"").await;
        assert!(result.unwrap_err().to_string().starts_with("Not confirmed"));
        let (result, out) = archive(&server, &["A-1", "--force", "--dry-run"], b"").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Would archive 1 issue (A-1), each with its sub-tasks.\n\nPUT \
                 /rest/api/3/issue/archive\n"
            ),
            "{out}"
        );
        let mut reader = Cursor::new(b"n\n".to_vec());
        let mut out = Vec::<u8>::new();
        parse::<UnarchiveCommand>(&["A-1"])
            .run_with_io(&client(&server), &mut reader, &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8(out).unwrap().starts_with("Unarchive 1"));
        assert_eq!(archives_sent(&server).await, 0);
    }

    #[tokio::test]
    async fn a_partial_archive_is_printed_and_fails() {
        let server = server_with_report(json!({
            "numberOfIssuesUpdated": 1,
            "errors": {"issuesNotFound": {"count": 1, "issueIdsOrKeys": ["A-2"],
                                          "message": "Issue not found."}},
        }))
        .await;
        let mut out = Vec::<u8>::new();
        let err = parse::<UnarchiveCommand>(&["A-1", "A-2", "--force"])
            .run_with_io(&client(&server), &mut Cursor::new(Vec::new()), &mut out)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Jira did not unarchive every"),
            "{err}"
        );
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Jira unarchived 1 issue, sub-tasks included.\n  Not unarchived (1): Issue not \
             found. A-2\n"
        );
    }

    #[tokio::test]
    async fn blank_keys_and_queries_are_refused_without_a_request() {
        let server = MockServer::start().await;
        for args in [
            &["", "--force"][..],
            &["A-1", " ", "--force"],
            &["--jql", "", "--force"],
            &["--jql", "  "],
        ] {
            let (result, _) = archive(&server, args, b"y\n").await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("blank"), "{args:?}: {err}");
        }
        let err = parse::<UnarchiveCommand>(&["", "--force"])
            .run_with_io(
                &client(&server),
                &mut Cursor::new(Vec::new()),
                &mut Vec::new(),
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("blank"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_arguments_that_name_the_issues() {
        for bad in [
            &["cmd"][..],
            &["cmd", "A-1", "--jql", "x"],
            &["cmd", "A-1", "--wait"],
        ] {
            assert!(ArchiveCommand::try_parse_from(bad).is_err(), "{bad:?}");
        }
        assert!(UnarchiveCommand::try_parse_from(["cmd"]).is_err());
        let command = parse::<ArchiveCommand>(&["https://example.atlassian.net/browse/A-1"]);
        assert_eq!(command.keys, ["A-1"]);
        assert!(
            ExportArchivedCommand::try_parse_from(["cmd", "--archived-after", "2023-01-01"])
                .is_err()
        );
        pasted_url::take_parsed_urls();
    }

    #[tokio::test]
    async fn a_query_says_what_it_reaches_then_starts_a_task() {
        let server = server_for_query(&[4, 4]).await;
        let (result, out) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        result.unwrap();
        assert!(out.starts_with("The query matches about 4 issues"), "{out}");
        assert!(
            out.contains("\n  A-1 One\n  ... and about 3 more\n"),
            "{out}"
        );
        assert!(
            out.ends_with(
                "Jira started task 1010 to archive them. Nothing is reported as archived yet; \
                 see how it went with `jira archive-status 1010`.\n"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn a_forced_query_still_says_what_it_reaches() {
        let server = server_for_query(&[1]).await;
        let (result, out) = archive(&server, &["--jql", "project = A", "--force"], b"").await;
        result.unwrap();
        assert!(out.starts_with("The query matches about 1 issue "), "{out}");
        assert_eq!(archives_sent(&server).await, 1);
    }

    #[tokio::test]
    async fn a_query_dry_run_and_a_refusal_send_no_archive() {
        let server = server_for_query(&[4, 4]).await;
        let (result, out) = archive(&server, &["--jql", "project = A", "--dry-run"], b"").await;
        result.unwrap();
        assert!(
            out.starts_with("Would archive the issues matching this query. The query"),
            "{out}"
        );
        assert!(out.contains("POST /rest/api/3/issue/archive\n"), "{out}");
        let (result, _) = archive(&server, &["--jql", "project = A"], b"n\n").await;
        result.unwrap();
        assert_eq!(archives_sent(&server).await, 0);
    }

    #[tokio::test]
    async fn a_query_that_grew_while_asked_is_refused() {
        let server = server_for_query(&[4, 5]).await;
        let (result, _) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(err.starts_with("Nothing was archived"), "{err}");
        assert_eq!(archives_sent(&server).await, 0);
    }

    /// A server whose query is estimated at `count` issues and matches the
    /// keys of each of `searches`, one search after another.
    async fn server_for_matches(count: u64, searches: &[Vec<String>]) -> MockServer {
        let server = MockServer::start().await;
        for keys in searches {
            let issues: Vec<Value> = keys
                .iter()
                .map(|key| json!({"id": "1", "key": key, "fields": {"summary": "S"}}))
                .collect();
            Mock::given(method("POST"))
                .and(path("/rest/api/3/search/jql"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": issues})))
                .up_to_n_times(1)
                .mount(&server)
                .await;
        }
        for (verb, at, status, body) in [
            (
                "POST",
                "/rest/api/3/jql/parse",
                200,
                json!({"queries": [{"errors": []}]}),
            ),
            (
                "POST",
                "/rest/api/3/search/approximate-count",
                200,
                json!({"count": count}),
            ),
            (
                "POST",
                "/rest/api/3/issue/archive",
                202,
                json!("https://example.atlassian.net/rest/api/3/task/1010"),
            ),
        ] {
            mount(&server, verb, at, status, body).await;
        }
        server
    }

    fn keys(prefix: &str, numbers: std::ops::RangeInclusive<u32>) -> Vec<String> {
        numbers.map(|n| format!("{prefix}-{n}")).collect()
    }

    #[tokio::test]
    async fn another_set_of_the_same_size_is_refused() {
        let server = server_for_matches(2, &[keys("A", 1..=2), keys("B", 7..=8)]).await;
        let (result, _) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Nothing was archived: the query no longer matches the same issues as when you were \
             asked (newly matched: B-7, B-8; no longer matched: A-1, A-2). Look at it, then run \
             the command again"
        );
        assert_eq!(archives_sent(&server).await, 0);
    }

    #[tokio::test]
    async fn a_change_past_the_shown_issues_is_refused_and_a_new_order_is_not() {
        let mut swapped = keys("A", 1..=30);
        swapped[29] = "B-1".to_string();
        let server = server_for_matches(30, &[keys("A", 1..=30), swapped]).await;
        let (result, _) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("(newly matched: B-1; no longer matched: A-30)"),
            "{err}"
        );
        assert_eq!(archives_sent(&server).await, 0);

        let mut reordered = keys("A", 1..=30);
        reordered.reverse();
        let server = server_for_matches(30, &[keys("A", 1..=30), reordered]).await;
        let (result, out) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        result.unwrap();
        assert!(!out.contains("only the count"), "{out}");
        assert_eq!(archives_sent(&server).await, 1);
    }

    #[tokio::test]
    async fn past_the_compared_number_only_the_count_is_and_that_is_said() {
        let many = keys("A", 1..=1001);
        // Another set of the same size goes unseen, as the note says.
        let server = server_for_matches(1001, &[many, keys("A", 1..=10)]).await;
        let (result, out) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        result.unwrap();
        assert!(
            out.contains(
                "More than 1000 issues match, so after your answer only the count is compared \
                 again, not which issues match.\n"
            ),
            "{out}"
        );
        assert_eq!(archives_sent(&server).await, 1);
    }

    #[tokio::test]
    async fn a_set_that_grew_past_the_compared_number_is_refused() {
        let server = server_for_matches(1001, &[keys("A", 1..=1000), keys("A", 1..=1001)]).await;
        let (result, _) = archive(&server, &["--jql", "project = A"], b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("more than 1000 issues match now"), "{err}");
        assert_eq!(archives_sent(&server).await, 0);
    }

    #[tokio::test]
    async fn status_says_in_every_format_that_no_count_was_found() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/1010",
            200,
            json!({"id": "1010", "status": "COMPLETE", "progress": 100}),
        )
        .await;
        for output in ["table", "yaml", "yamls", "json", "jsonl", "csv", "plain"] {
            let mut out = Vec::<u8>::new();
            parse::<ArchiveStatusCommand>(&["1010", "-o", output])
                .run(&client(&server), &mut out)
                .await
                .unwrap();
            let out = String::from_utf8(out).unwrap();
            // `csv` and `plain` write their notes to stderr, apart from the
            // data.
            if !matches!(output, "csv" | "plain") {
                assert!(out.contains("no count of issues"), "{output}: {out}");
            }
        }
    }

    #[tokio::test]
    async fn waiting_reports_the_task_and_fails_for_a_partial_one() {
        let server = server_for_query(&[2]).await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/1010",
            200,
            json!({"id": "1010", "status": "COMPLETE", "progress": 100, "result": {
                "numberOfIssuesUpdated": 1,
                "errors": {"issuesNotFound": {"count": 1, "issueIdsOrKeys": ["A-2"]}},
            }}),
        )
        .await;
        let (result, out) =
            archive(&server, &["--jql", "project = A", "--force", "--wait"], b"").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("did not archive every issue"));
        assert!(out.contains("Task 1010: COMPLETE, 100%.\n"), "{out}");
        assert!(out.contains("issuesNotFound A-2"), "{out}");
    }

    #[tokio::test]
    async fn status_writes_the_task_in_each_format() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/task/1010",
            200,
            json!({"id": "1010", "status": "FAILED", "progress": 10, "message": "No"}),
        )
        .await;
        for output in ["table", "yaml", "json", "jsonl", "csv"] {
            let mut out = Vec::<u8>::new();
            let err = parse::<ArchiveStatusCommand>(&["1010", "-o", output])
                .run(&client(&server), &mut out)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("FAILED"), "{err}");
            let out = String::from_utf8(out).unwrap();
            assert!(out.contains("FAILED"), "{output}: {out}");
        }
    }

    /// Runs an export of `args` against `server`.
    async fn export(server: &MockServer, args: &[&str], input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::<u8>::new();
        let result = parse::<ExportArchivedCommand>(args)
            .run_with_io(&client(server), &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn export_says_that_jira_emails_the_file() {
        let server = MockServer::start().await;
        mount(
            &server,
            "PUT",
            "/rest/api/3/issues/archive/export",
            202,
            json!({"taskId": "10990", "status": "ENQUEUED", "payload": "{projects=[A, B]}",
                   "fileUrl": "https://example.com/f.csv"}),
        )
        .await;
        let (result, out) = export(
            &server,
            &[
                "--project",
                "A,B",
                "--archived-after",
                "2023-01-01",
                "--archived-before",
                "2023-02-01",
            ],
            b"y\n",
        )
        .await;
        result.unwrap();
        assert!(
            out.contains("Jira accepted the export as task 10990 (ENQUEUED).\n"),
            "{out}"
        );
        assert!(out.contains("No file has been written."), "{out}");
        assert!(out.contains("emails a link"), "{out}");
        assert!(
            out.contains("Filters Jira read: {projects=[A, B]}\n"),
            "{out}"
        );
        assert!(out.contains("https://example.com/f.csv"), "{out}");
        assert!(out.contains("Warning: Jira's echo"), "{out}");
    }

    #[tokio::test]
    async fn export_asks_first_and_refuses_blank_filters() {
        let server = MockServer::start().await;
        let (result, out) = export(&server, &[], b"n\n").await;
        result.unwrap();
        assert!(
            out.starts_with("Export every archived issue on the site"),
            "{out}"
        );
        let (result, out) = export(&server, &["--dry-run"], b"").await;
        result.unwrap();
        assert!(
            out.contains("PUT /rest/api/3/issues/archive/export\n{}"),
            "{out}"
        );
        for args in [
            &["--project", ""][..],
            &["--project", "A,,B"],
            &["--reporter", ""],
            &["--archived-by", " "],
            &["--issue-type", ""],
        ] {
            let mut args = args.to_vec();
            args.push("--force");
            let (result, _) = export(&server, &args, b"").await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("blank"), "{args:?}: {err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// The public `execute()` wrappers resolve the credentials and reach the
    /// API; dry runs read no standard input.
    #[tokio::test]
    async fn execute_drives_create_client() {
        let server = MockServer::start().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        parse::<ArchiveCommand>(&["A-1", "--dry-run"])
            .execute()
            .await
            .unwrap();
        parse::<UnarchiveCommand>(&["A-1", "--dry-run"])
            .execute()
            .await
            .unwrap();
        parse::<ExportArchivedCommand>(&["--dry-run"])
            .execute()
            .await
            .unwrap();
        // Nothing serves the task.
        parse::<ArchiveStatusCommand>(&["1"])
            .execute()
            .await
            .unwrap_err();
    }
}
