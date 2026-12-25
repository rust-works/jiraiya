//! CLI command for archiving Confluence pages.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::Parser;

use crate::atlassian::confluence_api::{ArchivePlan, ConfluenceApi, ARCHIVE_CLI};
use crate::cli::atlassian::confluence::copy::WaitPolicy;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Archives Confluence pages.
#[derive(Parser)]
pub struct ArchiveCommand {
    /// Page IDs to archive. Also takes their URLs.
    #[arg(required = true, value_name = "ID", value_parser = pasted_url::page_id)]
    pub ids: Vec<String>,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be archived without archiving it. Reads the pages to
    /// name them and check them.
    #[arg(long)]
    pub dry_run: bool,

    /// Prints the task ID instead of waiting for the archive to finish; check
    /// it with `jiraiya confluence long-task status`.
    #[arg(long)]
    pub no_wait: bool,
}

impl ArchiveCommand {
    /// Executes the archive command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.run_with_io(&api, WaitPolicy::default(), &mut reader, &mut writer)
            .await
    }

    /// Plans, asks about and sends the archive, and follows its task.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        wait: WaitPolicy,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut plan = api.plan_archive(&self.ids, ARCHIVE_CLI).await?;
        let (question, dry_run_message) = messages(&plan);
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &question,
                dry_run_message: &terminal::line(&dry_run_message),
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
            // Read again: a page may have changed, or been given pages
            // beneath it, while the question waited.
            let again = api.plan_archive(&self.ids, ARCHIVE_CLI).await?;
            if again != plan {
                bail!(
                    "Refusing to archive: a page or what is under it changed while the question \
                     waited. Nothing was archived"
                );
            }
            plan = again;
        }
        let task_id = api.send_archive(&plan).await?;
        let named = terminal::line(&plan.named());
        if self.no_wait {
            safe_writeln!(
                writer,
                "Started archiving {named} as Confluence task {task_id}. Check it with `jiraiya \
                 confluence long-task status {task_id}`."
            )?;
            return Ok(());
        }
        safe_writeln!(
            writer,
            "Started archiving {named} as Confluence task {task_id}."
        )?;
        let task = api
            .wait_for_long_task(&task_id, wait.interval, wait.timeout)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}. The archive may still be running: check it with `jiraiya confluence \
                     long-task status {task_id}`."
                )
            })?;
        let left = api.not_archived(&plan.ids()).await;
        if let Some(why) = plan.shortfall(&task, &left) {
            bail!(why);
        }
        safe_writeln!(writer, "Archived {named}.")?;
        Ok(())
    }
}

/// The confirmation question and the dry-run line for archiving `plan`: each
/// says what will be archived, what will not, and that jiraiya cannot undo it.
fn messages(plan: &ArchivePlan) -> (String, String) {
    let named = plan.named();
    let rest = plan.consequences();
    (
        format!("Archive {named}? {rest} [y/N] "),
        format!("Would archive {named}. {rest}"),
    )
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
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_api::ARCHIVE_PATH;
    use crate::test_support::{mount_children, mount_state_page, sent_requests};

    const FAST: WaitPolicy = WaitPolicy {
        interval: Duration::from_millis(1),
        timeout: Duration::from_secs(5),
    };

    /// A site where page 1 reads as current once for each of `reads` reads and
    /// as archived afterwards, whose archive task is `task`.
    async fn site(reads: u64, task: Value) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "title": "Plan", "status": "current", "version": {"number": 4}
            })))
            .up_to_n_times(reads)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_state_page(&server, "pages", "1", "archived").await;
        mount_children(&server, "1", &[]).await;
        Mock::given(method("POST"))
            .and(path(ARCHIVE_PATH))
            .respond_with(ResponseTemplate::new(202).set_body_json(json!({"id": "9"})))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/longtask/9"))
            .respond_with(ResponseTemplate::new(200).set_body_json(task))
            .mount(&server)
            .await;
        server
    }

    fn finished(successful: bool) -> Value {
        json!({"id": "9", "finished": true, "successful": successful, "percentageComplete": 100})
    }

    async fn run(
        server: &MockServer,
        args: &[&str],
        answer: &str,
        wait: WaitPolicy,
    ) -> (String, Result<()>) {
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap());
        let command =
            ArchiveCommand::try_parse_from(std::iter::once("archive").chain(args.iter().copied()))
                .unwrap();
        let mut input = Cursor::new(answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let result = command.run_with_io(&api, wait, &mut input, &mut out).await;
        (String::from_utf8(out).unwrap(), result)
    }

    async fn posts(server: &MockServer) -> usize {
        sent_requests(server)
            .await
            .iter()
            .filter(|r| r.starts_with("POST "))
            .count()
    }

    #[test]
    fn at_least_one_id_is_needed() {
        assert!(ArchiveCommand::try_parse_from(["archive"]).is_err());
        assert!(ArchiveCommand::try_parse_from(["archive", "1", "2"]).is_ok());
    }

    #[tokio::test]
    async fn a_dry_run_and_a_declined_question_send_nothing() {
        let server = site(10, finished(true)).await;
        let (out, result) = run(&server, &["1", "--dry-run", "--force"], "", FAST).await;
        result.unwrap();
        assert_eq!(
            out,
            "Would archive page 1 (Plan). jiraiya cannot unarchive a page, as Atlassian publishes \
             no API for it: it is restored in Confluence.\n"
        );
        let (out, result) = run(&server, &["1"], "n\n", FAST).await;
        result.unwrap();
        assert!(
            out.starts_with("Archive page 1 (Plan)? jiraiya cannot"),
            "{out}"
        );
        assert!(out.ends_with("[y/N] Cancelled.\n"), "{out}");
        assert_eq!(posts(&server).await, 0);
    }

    #[tokio::test]
    async fn a_dry_run_keeps_a_title_on_its_line() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "title": "Plan\nArchived page 9.", "status": "current"
            })))
            .mount(&server)
            .await;
        mount_children(&server, "1", &[]).await;
        let (out, result) = run(&server, &["1", "--dry-run"], "", FAST).await;
        result.unwrap();
        assert!(
            out.starts_with("Would archive page 1 (Plan Archived page 9.). "),
            "{out}"
        );
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[tokio::test]
    async fn a_confirmed_archive_is_waited_for_and_checked() {
        // Read as current for the question and again after it.
        let server = site(2, finished(true)).await;
        let (out, result) = run(&server, &["1"], "y\n", FAST).await;
        result.unwrap();
        assert!(
            out.ends_with(
                "Started archiving page 1 (Plan) as Confluence task 9.\nArchived page 1 (Plan).\n"
            ),
            "{out}"
        );
        assert_eq!(posts(&server).await, 1);
    }

    #[tokio::test]
    async fn a_page_changed_while_the_question_waited_is_not_archived() {
        let server = site(1, finished(true)).await;
        let (_, result) = run(&server, &["1"], "y\n", FAST).await;
        // The second read finds it archived.
        let error = result.unwrap_err().to_string();
        assert!(error.contains("is archived"), "{error}");
        assert_eq!(posts(&server).await, 0);

        let server = MockServer::start().await;
        for (title, times) in [("Before", 1), ("After", 1)] {
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "1", "title": title, "status": "current"
                })))
                .up_to_n_times(times)
                .mount(&server)
                .await;
        }
        mount_children(&server, "1", &[]).await;
        let (_, result) = run(&server, &["1"], "y\n", FAST).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Refusing to archive: a page or what is under it changed while the question waited. \
             Nothing was archived"
        );
        assert_eq!(posts(&server).await, 0);
    }

    #[tokio::test]
    async fn no_wait_prints_the_task() {
        let server = site(1, finished(true)).await;
        let (out, result) = run(&server, &["1", "--force", "--no-wait"], "", FAST).await;
        result.unwrap();
        assert_eq!(
            out,
            "Started archiving page 1 (Plan) as Confluence task 9. Check it with `jiraiya \
             confluence long-task status 9`.\n"
        );
        assert!(!sent_requests(&server)
            .await
            .iter()
            .any(|r| r.contains("longtask")));
    }

    #[tokio::test]
    async fn a_failed_task_and_a_page_left_current_fail_the_command() {
        let server = site(1, finished(false)).await;
        let (_, result) = run(&server, &["1", "--force"], "", FAST).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Confluence task 9 failed. Every page nevertheless reads as archived"
        );

        let server = site(100, finished(true)).await;
        let (_, result) = run(&server, &["1", "--force"], "", FAST).await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Confluence task 9 finished without an error. Not archived: page(s) 1 (current); 0 \
             of 1 read as archived"
        );
    }

    #[tokio::test]
    async fn a_blog_post_is_refused_with_one_cause() {
        let server = MockServer::start().await;
        mount_state_page(&server, "blogposts", "1", "current").await;
        let (_, result) = run(&server, &["1", "--force"], "", FAST).await;
        let error = result.unwrap_err();
        // The 404 of the page lookup is not a second cause (#876).
        let causes: Vec<_> = error.chain().map(ToString::to_string).collect();
        assert_eq!(
            causes,
            [
                "Nothing was archived",
                "1 is a blog post, not a page: only pages can be archived"
            ]
        );
        assert_eq!(posts(&server).await, 0);
    }

    #[tokio::test]
    async fn a_wait_that_runs_out_names_the_task() {
        let server = site(1, json!({"id": "9", "finished": false})).await;
        let wait = WaitPolicy {
            interval: Duration::from_millis(1),
            timeout: Duration::ZERO,
        };
        let (_, result) = run(&server, &["1", "--force"], "", wait).await;
        let error = result.unwrap_err().to_string();
        assert!(error.contains("has not finished"), "{error}");
        assert!(
            error.ends_with("check it with `jiraiya confluence long-task status 9`."),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_started_archive_that_cannot_be_said_fails() {
        use crate::test_support::failing_io::FailingWriter;

        for args in [
            &["archive", "1", "--force", "--no-wait"][..],
            &["archive", "1", "--force"],
        ] {
            let server = site(1, finished(true)).await;
            let api = ConfluenceApi::new(
                AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap(),
            );
            let command = ArchiveCommand::try_parse_from(args).unwrap();
            let mut input = Cursor::new(Vec::new());
            let error = command
                .run_with_io(&api, FAST, &mut input, &mut FailingWriter)
                .await
                .unwrap_err();
            assert!(
                error.to_string().contains("simulated write failure"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn the_command_runs_with_the_configured_credentials() {
        use crate::cli::atlassian::confluence::ConfluenceCommand;
        use crate::test_support::atlassian_env::AtlassianEnvGuard;

        let server = site(1, finished(true)).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        ConfluenceCommand::try_parse_from(["confluence", "archive", "1", "--dry-run"])
            .unwrap()
            .execute()
            .await
            .unwrap();
        assert_eq!(posts(&server).await, 0);
    }
}
