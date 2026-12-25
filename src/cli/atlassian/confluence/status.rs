//! CLI commands for page statuses, which Confluence's API calls content
//! states: the coloured label beside the title of a page or blog post.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::{
    AvailableState, ConfluenceApi, PageState, StateRequest, STATE_CLI, STATUS_CLI,
};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::editor_draft::OnEditorDraft;
use crate::atlassian::warnings;
use crate::cli::atlassian::format::{
    write_listing, write_scalar_jsonl, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Reads and changes the status of Confluence pages and blog posts.
#[derive(Parser)]
pub struct StatusCommand {
    /// The status subcommand to execute.
    #[command(subcommand)]
    pub command: StatusSubcommands,
}

/// Status subcommands.
#[derive(Subcommand)]
pub enum StatusSubcommands {
    /// Shows the status of a Confluence page or blog post (mirrors the `confluence_status_get` MCP tool).
    ///
    /// The output also says whether the content is current, a draft or
    /// archived.
    Get(GetCommand),
    /// Lists the statuses that can be set on a Confluence page or blog post (mirrors the `confluence_status_list` MCP tool).
    ///
    /// Those its space suggests, then your own custom ones, of which
    /// Confluence gives only the three published last. Needs permission to
    /// edit the content.
    List(ListCommand),
    /// Sets or changes the status of a Confluence page or blog post (mirrors the `confluence_status_set` MCP tool).
    ///
    /// Name a status `status list` shows, by NAME (ignoring case) or by
    /// `--state-id`. NAME with `--color` sets the status of that name and
    /// colour, which Confluence makes as a custom status of yours when there
    /// is none and the space allows custom statuses.
    ///
    /// Confluence publishes a new version of the content, with the same body,
    /// to change a status, so a `write` of a document read before the change
    /// is refused as out of date. Content that has the status already is left
    /// as it is.
    ///
    /// A change to a published page whose draft in the Confluence editor
    /// differs from it, and may hold unpublished changes, is refused (dry run
    /// included) unless `--overwrite-editor-draft` is given.
    Set(SetCommand),
    /// Removes the status of a Confluence page or blog post (mirrors the `confluence_status_clear` MCP tool).
    ///
    /// Prompts for confirmation unless `--force`. Confluence publishes a new
    /// version of the content, with the same body, to remove a status.
    /// Content without a status is left as it is.
    ///
    /// A change to a published page whose draft in the Confluence editor
    /// differs from it, and may hold unpublished changes, is refused (dry run
    /// included) unless `--overwrite-editor-draft` is given; `--force` does
    /// not skip this check.
    Clear(ClearCommand),
}

impl StatusCommand {
    /// Executes the status command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut writer = io::stdout();
        match self.command {
            StatusSubcommands::Get(cmd) => cmd.run_with_io(&api, &mut writer).await,
            StatusSubcommands::List(cmd) => cmd.run_with_io(&api, &mut writer).await,
            StatusSubcommands::Set(cmd) => cmd.run_with_io(&api, &mut writer).await,
            StatusSubcommands::Clear(cmd) => {
                let mut reader = crate::cli::confirm::stdin_reader();
                cmd.run_with_io(&api, &mut reader, &mut writer).await
            }
        }
    }
}

/// The content a status command names.
#[derive(Parser)]
pub struct StatusTarget {
    /// Confluence page or blog post ID (e.g., 12345678). Also takes the page's
    /// or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's: a page's is then refused.
    #[arg(long)]
    pub blog: bool,
}

impl StatusTarget {
    fn content_type(&self) -> ConfluenceContentType {
        ConfluenceContentType::from_blog_flag(self.blog)
    }
}

/// Shows the status of a page or blog post.
#[derive(Parser)]
pub struct GetCommand {
    /// The page or blog post.
    #[command(flatten)]
    pub target: StatusTarget,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let state = api
            .read_state(self.target.content_type(), &self.target.id, STATUS_CLI)
            .await?;
        write_listing(&state, &self.output, writer, || state_listing(&state))
    }
}

impl JsonlSerialize for PageState {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// A status as text, naming the content it is of.
fn state_text(state: &PageState) -> String {
    let content = format!(
        "{} {} ({})",
        state.content_type.capitalized(),
        state.id,
        terminal::line(&state.title)
    );
    let content = match state.content_status.as_str() {
        "current" => content,
        other => format!("{content}, which is {},", terminal::line(other)),
    };
    match &state.status {
        None => format!("{content} has no status.\n"),
        Some(status) => {
            let id = status
                .id
                .map(|id| format!(", status ID {id}"))
                .unwrap_or_default();
            format!(
                "{content} has the status {}{id}.\n",
                terminal::line(&status.described())
            )
        }
    }
}

/// A status: [`state_text`] in `table`, and a row per field in `csv` and
/// `plain`.
fn state_listing(state: &PageState) -> Listing {
    let status = state.status.as_ref();
    let table = Table::fields([
        ("ID", state.id.clone()),
        ("Type", state.content_type.as_str().to_string()),
        ("Title", state.title.clone()),
        ("Content status", state.content_status.clone()),
        ("Status", status.map(|s| s.name.clone()).unwrap_or_default()),
        ("Color", status.map(|s| s.color.clone()).unwrap_or_default()),
        (
            "Status ID",
            status
                .and_then(|s| s.id)
                .map(|id| id.to_string())
                .unwrap_or_default(),
        ),
        (
            "Last updated",
            state.last_updated.clone().unwrap_or_default(),
        ),
    ]);
    Listing::new(table).text(state_text(state))
}

/// Lists the statuses that can be set on a page or blog post.
#[derive(Parser)]
pub struct ListCommand {
    /// The page or blog post.
    #[command(flatten)]
    pub target: StatusTarget,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let states = api
            .list_available_states(self.target.content_type(), &self.target.id, STATUS_CLI)
            .await?;
        write_listing(&states, &self.output, writer, || available_listing(&states))
    }
}

/// Available statuses as a listing.
fn available_listing(states: &[AvailableState]) -> Listing {
    let rows = states.iter().map(|available| {
        let state = &available.state;
        vec![
            Cell::new(state.id.map(|id| id.to_string()).unwrap_or_default()),
            Cell::new(&state.name),
            Cell::new(&state.color),
            Cell::new(available.source.as_str()),
        ]
    });
    Listing::new(
        Table::new(["ID", "NAME", "COLOR", "SOURCE"])
            .full_rule()
            .rows(rows),
    )
    .empty_text("No statuses are available.")
}

/// Sets the status of a page or blog post.
#[derive(Parser)]
pub struct SetCommand {
    /// The page or blog post.
    #[command(flatten)]
    pub target: StatusTarget,

    /// Name of the status, such as `In progress`. Give this or `--state-id`.
    #[arg(required_unless_present = "state_id", conflicts_with = "state_id")]
    pub name: Option<String>,

    /// Colour of the status, as `#rrggbb`, with NAME: sets the status of that
    /// name and colour, making a custom one when there is none.
    #[arg(
        long,
        value_name = "#RRGGBB",
        requires = "name",
        conflicts_with = "state_id"
    )]
    pub color: Option<String>,

    /// ID of the status, as `status list` shows it.
    #[arg(long, value_name = "ID")]
    pub state_id: Option<i64>,

    /// Prints what would change without changing it. Reads the content to
    /// check it.
    #[arg(long)]
    pub dry_run: bool,

    /// Changes the status although the page's draft in the Confluence editor
    /// differs from the page, which may discard unpublished changes it holds.
    #[arg(long)]
    pub overwrite_editor_draft: bool,
}

/// What a change does when the editor's draft differs from the content.
fn on_draft(overwrite: bool) -> OnEditorDraft {
    if overwrite {
        OnEditorDraft::Overwrite
    } else {
        OnEditorDraft::Refuse(Some("pass --overwrite-editor-draft"))
    }
}

impl SetCommand {
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let request = StateRequest::from_parts(
            self.name.as_deref(),
            self.color.as_deref(),
            self.state_id,
            STATE_CLI,
        )?;
        let change = api
            .plan_state_change(
                self.target.content_type(),
                &self.target.id,
                Some(&request),
                STATE_CLI,
                STATUS_CLI,
                on_draft(self.overwrite_editor_draft),
            )
            .await?;
        if change.unchanged {
            safe_writeln!(writer, "{}", terminal::line(&change.nothing_to_do()))?;
            return Ok(());
        }
        change.warnings.iter().for_each(warnings::report);
        if self.dry_run {
            safe_writeln!(writer, "{}", terminal::line(&change.would()))?;
            return Ok(());
        }
        let now = api.send_state_change(&change).await?;
        safe_writeln!(writer, "{}", terminal::line(&change.done(now.as_ref())))?;
        Ok(())
    }
}

/// Removes the status of a page or blog post.
#[derive(Parser)]
pub struct ClearCommand {
    /// The page or blog post.
    #[command(flatten)]
    pub target: StatusTarget,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads the content to
    /// check it.
    #[arg(long)]
    pub dry_run: bool,

    /// Removes the status although the page's draft in the Confluence editor
    /// differs from the page, which may discard unpublished changes it holds.
    #[arg(long)]
    pub overwrite_editor_draft: bool,
}

impl ClearCommand {
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = || {
            api.plan_state_change(
                self.target.content_type(),
                &self.target.id,
                None,
                STATE_CLI,
                STATUS_CLI,
                on_draft(self.overwrite_editor_draft),
            )
        };
        let mut change = plan().await?;
        if change.unchanged {
            safe_writeln!(writer, "{}", terminal::line(&change.nothing_to_do()))?;
            return Ok(());
        }
        change.warnings.iter().for_each(warnings::report);
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("{} [y/N] ", change.question()),
                dry_run_message: &terminal::line(&change.would()),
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
            // Read and checked again: the status or the editor's draft may
            // have changed while the question waited.
            let again = plan().await?;
            if again.current != change.current {
                bail!(
                    "Refusing to remove the status of {} {}: it changed while the question \
                     waited. Nothing was changed",
                    again.content_type.noun(),
                    again.id
                );
            }
            again
                .warnings
                .iter()
                .filter(|warning| !change.warnings.contains(warning))
                .for_each(warnings::report);
            change = again;
        }
        let now = api.send_state_change(&change).await?;
        safe_writeln!(writer, "{}", terminal::line(&change.done(now.as_ref())))?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::test_support::{
        in_progress_state, mount_available_states, mount_content_state, mount_editor_draft,
        mount_state_page, paragraph_body, sent_requests,
    };

    const STATE_PATH: &str = "/wiki/rest/api/content/123/state";

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "token").unwrap())
    }

    async fn site(state: Value) -> MockServer {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", state).await;
        mount_available_states(&server, "123").await;
        server
    }

    /// Parses `args` as `confluence status` arguments.
    fn parse(args: &[&str]) -> Result<StatusSubcommands, clap::Error> {
        StatusCommand::try_parse_from(std::iter::once("status").chain(args.iter().copied()))
            .map(|command| command.command)
    }

    /// Runs `args` against `server`, answering any question with `answer`,
    /// and returns the output and the result.
    async fn run(server: &MockServer, args: &[&str], answer: &str) -> (String, Result<()>) {
        let api = api(server);
        let mut input = Cursor::new(answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let result = match parse(args).unwrap() {
            StatusSubcommands::Get(cmd) => cmd.run_with_io(&api, &mut out).await,
            StatusSubcommands::List(cmd) => cmd.run_with_io(&api, &mut out).await,
            StatusSubcommands::Set(cmd) => cmd.run_with_io(&api, &mut out).await,
            StatusSubcommands::Clear(cmd) => cmd.run_with_io(&api, &mut input, &mut out).await,
        };
        (String::from_utf8(out).unwrap(), result)
    }

    async fn output(server: &MockServer, args: &[&str]) -> String {
        let (out, result) = run(server, args, "").await;
        result.unwrap();
        out
    }

    async fn mount_removal(server: &MockServer, times: u64) {
        Mock::given(method("DELETE"))
            .and(path(STATE_PATH))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(times)
            .mount(server)
            .await;
    }

    #[test]
    fn set_takes_a_name_or_an_id() {
        assert!(parse(&["set", "1", "Done"]).is_ok());
        assert!(parse(&["set", "1", "--state-id", "0"]).is_ok());
        assert!(parse(&["set", "1", "Done", "--color", "#000000"]).is_ok());
        for args in [
            &["set", "1"][..],
            &["set", "1", "Done", "--state-id", "2"],
            &["set", "1", "--color", "#000000"],
            &["set", "1", "--state-id", "2", "--color", "#000000"],
            &["set", "1", "--state-id", "x"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn get_writes_the_status_and_where_the_content_stands() {
        let server = site(in_progress_state()).await;
        assert_eq!(
            output(&server, &["get", "123"]).await,
            "Page 123 (Plan) has the status \"In progress\" (#2684ff), status ID 11.\n"
        );
        assert_eq!(
            output(&server, &["get", "123", "-o", "csv"]).await,
            "FIELD,VALUE\r\nID,123\r\nType,page\r\nTitle,Plan\r\nContent status,current\r\n\
             Status,In progress\r\nColor,#2684ff\r\nStatus ID,11\r\n\
             Last updated,2026-01-02T03:04:05.000Z\r\n"
        );
        let jsonl = output(&server, &["get", "123", "-o", "jsonl"]).await;
        let value: Value = serde_json::from_str(jsonl.trim()).unwrap();
        assert_eq!(value["status"]["name"], "In progress");
        assert_eq!(value["type"], "page");

        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "archived").await;
        mount_content_state(&server, "123", Value::Null).await;
        assert_eq!(
            output(&server, &["get", "123"]).await,
            "Page 123 (Plan), which is archived, has no status.\n"
        );
    }

    #[tokio::test]
    async fn list_writes_the_available_statuses() {
        let server = site(Value::Null).await;
        let out = output(&server, &["list", "123", "-o", "csv"]).await;
        assert_eq!(
            out,
            "\"ID\",NAME,COLOR,SOURCE\r\n11,In progress,#2684ff,space\r\n12,Verified,#1d7afc,space\r\n\
             21,Verified,#57d9a3,custom\r\n22,Parked,#ffc400,custom\r\n"
        );
    }

    #[tokio::test]
    async fn set_sends_the_status_and_says_so() {
        let server = site(Value::Null).await;
        Mock::given(method("PUT"))
            .and(path(STATE_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"contentState": in_progress_state()})),
            )
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            output(&server, &["set", "123", "in progress", "--dry-run"]).await,
            "Would set the status of page 123 (Plan) to \"In progress\" (#2684ff).\n"
        );
        assert_eq!(
            output(&server, &["set", "123", "in progress"]).await,
            "Set the status of page 123 (Plan) to \"In progress\" (#2684ff).\n"
        );
    }

    #[tokio::test]
    async fn set_leaves_content_that_has_the_status_alone() {
        let server = site(in_progress_state()).await;
        assert_eq!(
            output(&server, &["set", "123", "In progress"]).await,
            "Page 123 (Plan) already has the status \"In progress\" (#2684ff); nothing was \
             changed.\n"
        );
    }

    #[tokio::test]
    async fn set_overwrites_a_differing_draft_only_when_asked() {
        let server = MockServer::start().await;
        mount_editor_draft(&server, "pages", "123", "Plan", &paragraph_body("Pending.")).await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", Value::Null).await;
        mount_available_states(&server, "123").await;
        let (_, result) = run(&server, &["set", "123", "Parked", "--dry-run"], "").await;
        let error = result.unwrap_err().to_string();
        assert!(error.ends_with("pass --overwrite-editor-draft"), "{error}");
        let out = output(
            &server,
            &[
                "set",
                "123",
                "Parked",
                "--dry-run",
                "--overwrite-editor-draft",
            ],
        )
        .await;
        assert!(out.starts_with("Would set the status"), "{out}");
    }

    #[tokio::test]
    async fn clear_asks_and_reads_again_before_removing() {
        let server = site(in_progress_state()).await;
        mount_removal(&server, 1).await;
        let (out, result) = run(&server, &["clear", "123"], "n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Remove the status \"In progress\" (#2684ff) from page 123 (Plan)? [y/N] Cancelled.\n"
        );
        let (out, result) = run(&server, &["clear", "123"], "y\n").await;
        result.unwrap();
        assert!(
            out.ends_with("Removed the status \"In progress\" (#2684ff) from page 123 (Plan).\n"),
            "{out}"
        );
    }

    #[tokio::test]
    async fn clear_with_force_or_dry_run_does_not_ask() {
        let server = site(in_progress_state()).await;
        mount_removal(&server, 1).await;
        assert_eq!(
            output(&server, &["clear", "123", "--dry-run", "--force"]).await,
            "Would remove the status \"In progress\" (#2684ff) from page 123 (Plan).\n"
        );
        assert_eq!(
            output(&server, &["clear", "123", "--force"]).await,
            "Removed the status \"In progress\" (#2684ff) from page 123 (Plan).\n"
        );
        let reads = sent_requests(&server)
            .await
            .iter()
            .filter(|r| *r == &format!("GET {STATE_PATH}?status=current"))
            .count();
        assert_eq!(reads, 2, "--force reads the status once");
    }

    #[tokio::test]
    async fn a_dry_run_keeps_a_title_on_its_line() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/123"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "123", "title": "Plan\nRemoved.", "status": "current", "spaceId": "1",
                "body": {"atlas_doc_format": {"value": paragraph_body("Published.").to_string()}}
            })))
            .mount(&server)
            .await;
        mount_content_state(&server, "123", in_progress_state()).await;
        let out = output(&server, &["clear", "123", "--dry-run"]).await;
        assert!(out.ends_with("from page 123 (Plan Removed.).\n"), "{out}");
        assert_eq!(out.lines().count(), 1, "{out}");
    }

    #[tokio::test]
    async fn clear_of_content_without_a_status_asks_nothing() {
        let server = site(Value::Null).await;
        assert_eq!(
            output(&server, &["clear", "123"]).await,
            "Page 123 (Plan) has no status; nothing was removed.\n"
        );
    }

    #[tokio::test]
    async fn clear_refuses_a_status_or_draft_changed_while_it_asked() {
        let server = MockServer::start().await;
        mount_state_page(&server, "pages", "123", "current").await;
        // The first read finds one status and every later one another.
        Mock::given(method("GET"))
            .and(path(STATE_PATH))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"contentState": in_progress_state()})),
            )
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_content_state(
            &server,
            "123",
            json!({"id": 12, "name": "Verified", "color": "#1d7afc"}),
        )
        .await;
        mount_removal(&server, 0).await;
        let (_, result) = run(&server, &["clear", "123"], "y\n").await;
        assert_eq!(
            result.unwrap_err().to_string(),
            "Refusing to remove the status of page 123: it changed while the question waited. \
             Nothing was changed"
        );
    }

    #[tokio::test]
    async fn clear_with_the_override_shows_a_draft_saved_while_it_asked() {
        let server = MockServer::start().await;
        // The draft says the same at the first read, and something else after.
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/123"))
            .and(wiremock::matchers::query_param("get-draft", "true"))
            .respond_with(ResponseTemplate::new(404))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_editor_draft(&server, "pages", "123", "Plan", &paragraph_body("Pending.")).await;
        mount_state_page(&server, "pages", "123", "current").await;
        mount_content_state(&server, "123", in_progress_state()).await;
        mount_removal(&server, 1).await;
        let ((out, result), reported) = crate::atlassian::warnings::collect(run(
            &server,
            &["clear", "123", "--overwrite-editor-draft"],
            "y\n",
        ))
        .await;
        result.unwrap();
        assert!(out.contains("Removed the status"), "{out}");
        assert_eq!(reported.len(), 1, "{reported:?}");
    }

    #[tokio::test]
    async fn each_subcommand_runs_with_the_configured_credentials() {
        use crate::cli::atlassian::confluence::ConfluenceCommand;
        use crate::test_support::atlassian_env::AtlassianEnvGuard;

        let server = site(in_progress_state()).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        for args in [
            &["get", "123"][..],
            &["list", "123"],
            &[
                "set",
                "123",
                "Parked",
                "--dry-run",
                "--overwrite-editor-draft",
            ],
            &["clear", "123", "--dry-run", "--overwrite-editor-draft"],
        ] {
            ConfluenceCommand::try_parse_from(["confluence", "status"].iter().chain(args).copied())
                .unwrap()
                .execute()
                .await
                .unwrap();
        }
        let sent = sent_requests(&server).await;
        assert!(sent.iter().all(|r| r.starts_with("GET ")), "{sent:?}");
    }
}
