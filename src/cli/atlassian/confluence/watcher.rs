//! CLI commands for managing watchers on Confluence pages, spaces and labels.
//!
//! `list` reads who watches a page or a space (Confluence lists no watchers of
//! a label); `status`, `add` and `remove` act on one user's watch of any of
//! the three.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{ArgGroup, Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{ConfluenceWatcherList, WatchTarget, WatcherListOptions};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_println, safe_writeln};

/// Manages watchers on a Confluence page, space or label.
#[derive(Parser)]
pub struct WatcherCommand {
    /// The watcher subcommand to execute.
    #[command(subcommand)]
    pub command: WatcherSubcommands,
}

/// Watcher subcommands.
#[derive(Subcommand)]
pub enum WatcherSubcommands {
    /// Lists who watches a page or a space (mirrors the `confluence_watcher_list` MCP tool).
    ///
    /// Takes a page or blog post ID, or `--space KEY`. A page's listing holds the watches of the page itself; `--include-space` adds the watchers of its space, whom Confluence also notifies, and a user who watches both is listed once for each. Email addresses are left out unless `--include-email`.
    ///
    /// Confluence lists no watchers of a label. Not supported on Server and Data Center.
    List(ListCommand),
    /// Reports whether a user watches a page, space or label (mirrors the
    /// `confluence_watcher_status` MCP tool).
    Status(WatchArgs),
    /// Adds a watcher to a page, space or label (mirrors the
    /// `confluence_watcher_add` MCP tool).
    Add(WatchArgs),
    /// Removes a watcher from a page, space or label (mirrors the
    /// `confluence_watcher_remove` MCP tool).
    ///
    /// Prompts for confirmation unless `--force`.
    Remove(RemoveWatcherCommand),
}

impl WatcherCommand {
    /// Executes the watcher command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            WatcherSubcommands::List(cmd) => cmd.execute().await,
            WatcherSubcommands::Status(args) => args.run_status().await,
            WatcherSubcommands::Add(args) => args.run_add().await,
            WatcherSubcommands::Remove(cmd) => cmd.execute().await,
        }
    }
}

/// Lists who watches a page or a space.
#[derive(Parser)]
#[command(group(ArgGroup::new("listed").required(true).args(["id", "space"])))]
pub struct ListCommand {
    /// Confluence page or blog post ID. Give this or `--space`. Also takes the
    /// page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: Option<String>,

    /// Key of a space (e.g. `ENG`), instead of a page. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Also lists the watchers of the page's space.
    #[arg(long, conflicts_with = "space")]
    pub include_space: bool,

    /// Includes each watcher's email address, where Confluence gives it.
    #[arg(long)]
    pub include_email: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run(&api, &mut io::stdout()).await
    }

    /// Reads the watchers with the given API and writes them to `out`.
    async fn run(&self, api: &ConfluenceApi, out: &mut (dyn Write + Send)) -> Result<()> {
        let target = WatchTarget::listed(self.id.as_deref(), self.space.as_deref())?;
        let options = WatcherListOptions {
            include_space: self.include_space,
            include_email: self.include_email,
        };
        let result = api.list_watchers(target, options).await?;
        write_listing(&result, &self.output, out, || {
            watchers_listing(&result, target, self.include_space)
        })
    }
}

/// The watchers of `target` as a listing of one watch per row.
fn watchers_listing(
    result: &ConfluenceWatcherList,
    target: WatchTarget<'_>,
    include_space: bool,
) -> Listing {
    let mut table = Table::new([
        Column::new("NAME"),
        Column::new("ID"),
        Column::new("TYPE"),
        Column::new("WATCHES"),
        Column::new("EMAIL").when_filled(),
    ]);
    for watcher in &result.watchers {
        table.push(vec![
            Cell::optional(watcher.display_name.as_ref()),
            Cell::optional(watcher.account_id.as_ref()),
            Cell::optional(watcher.account_type.as_ref()),
            Cell::new(watcher.watches.as_str()),
            Cell::optional(watcher.email.as_ref()),
        ]);
    }
    let named = terminal::line(&target.to_string());
    // Only a page's own listing leaves watchers out that could be asked for.
    let hint = (matches!(target, WatchTarget::Content(_)) && !include_space)
        .then_some("Watchers of its space are not shown: add --include-space.");
    if result.watchers.is_empty() {
        let empty = match hint {
            Some(hint) => format!("No watchers of {named} itself. {hint}"),
            None if include_space => format!("No watchers of {named} or its space."),
            None => format!("No watchers of {named}."),
        };
        return Listing::new(table).empty_text(empty);
    }
    // The hint is for a reader of the table, so `csv` and `plain` do not
    // repeat it on stderr.
    match hint {
        Some(hint) => {
            let text = format!("{}\n{hint}\n", table.text());
            Listing::new(table).text(text)
        }
        None => Listing::new(table),
    }
}

/// The user a sentence is about, to start it with: `You`, or the account ID
/// exactly as it was given.
fn sentence_subject(account_id: Option<&str>) -> &str {
    account_id.unwrap_or("You")
}

/// What `watcher status` prints.
fn status_line(account_id: Option<&str>, watching: bool, target: WatchTarget<'_>) -> String {
    format!(
        "{} {} {}watching {target}.",
        sentence_subject(account_id),
        if account_id.is_some() { "is" } else { "are" },
        if watching { "" } else { "not " }
    )
}

/// Shared arguments for the watcher subcommands: what is watched, and by whom.
#[derive(Parser)]
#[command(group(ArgGroup::new("target").required(true).args(["id", "space", "label"])))]
pub struct WatchArgs {
    /// Confluence page (content) ID. Give this, `--space` or `--label`.
    /// Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: Option<String>,

    /// Key of a space (e.g. `ENG`), instead of a page. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Name of a label, instead of a page.
    #[arg(long)]
    pub label: Option<String>,

    /// Atlassian `accountId` of the user. On Server/Data Center, give a user
    /// name, or `key:` and a user key. Defaults to the authenticated user.
    #[arg(long)]
    pub account_id: Option<String>,
}

impl WatchArgs {
    /// The page, space or label these arguments name.
    fn target(&self) -> Result<WatchTarget<'_>> {
        WatchTarget::from_parts(
            self.id.as_deref(),
            self.space.as_deref(),
            self.label.as_deref(),
        )
    }

    async fn run_status(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let target = self.target()?;
        let status = api.watch_status(target, self.account_id.as_deref()).await?;
        safe_println!(
            "{}",
            status_line(self.account_id.as_deref(), status.watching, target)
        );
        Ok(())
    }

    async fn run_add(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let target = self.target()?;
        api.add_watcher(target, self.account_id.as_deref()).await?;
        let who = self.account_id.as_deref().unwrap_or("you");
        safe_println!("Added watcher {who} to {target}.");
        Ok(())
    }
}

/// Removes a watcher from a Confluence page, space or label.
#[derive(Parser)]
pub struct RemoveWatcherCommand {
    /// The page, space or label, and the user to stop watching it.
    #[command(flatten)]
    pub watch: WatchArgs,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads whether the
    /// user is watching.
    #[arg(long)]
    pub dry_run: bool,
}

impl RemoveWatcherCommand {
    /// Removes the watcher.
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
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
        let target = self.watch.target()?;
        let account_id = self.watch.account_id.as_deref();
        // Checks the target, and refuses what Server/Data Center cannot do,
        // before asking.
        api.watch_url(target, account_id)?;
        let who = account_id.unwrap_or("you");
        let verb = if account_id.is_some() { "is" } else { "are" };
        if !self.force || self.dry_run {
            // Read the watch first, so a missing page or space fails here and
            // a watcher who is not there is not asked about
            // (rust-works/jiraiya#490). `--force` alone skips it, as it skips
            // the prompt.
            if !api.watch_removal_target(target, account_id).await? {
                safe_writeln!(
                    writer,
                    "{} {verb} not watching {target}; nothing {}.",
                    sentence_subject(account_id),
                    if self.dry_run {
                        "would be removed"
                    } else {
                        "was removed"
                    }
                )?;
                return Ok(());
            }
        }
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Remove watcher {who} from {target}? [y/N] "),
                dry_run_message: &format!("Would remove watcher {who} from {target}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.remove_watcher(target, account_id).await?;
            safe_writeln!(writer, "Removed watcher {who} from {target}.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Arguments naming page 12345, watched by `account_id` (or you).
    fn page_args(account_id: Option<&str>) -> WatchArgs {
        WatchArgs {
            id: Some("12345".to_string()),
            space: None,
            label: None,
            account_id: account_id.map(str::to_string),
        }
    }

    /// Arguments naming a space or a label instead of a page.
    fn other_args(space: Option<&str>, label: Option<&str>) -> WatchArgs {
        WatchArgs {
            id: None,
            space: space.map(str::to_string),
            label: label.map(str::to_string),
            account_id: None,
        }
    }

    #[test]
    fn watcher_command_status_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Status(page_args(None)),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Status(_)));
    }

    #[test]
    fn watcher_command_add_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Add(page_args(Some("acc-1"))),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Add(_)));
    }

    fn remove_command(force: bool, dry_run: bool) -> RemoveWatcherCommand {
        RemoveWatcherCommand {
            watch: page_args(None),
            force,
            dry_run,
        }
    }

    #[test]
    fn watcher_command_remove_variant() {
        let cmd = WatcherCommand {
            command: WatcherSubcommands::Remove(remove_command(false, false)),
        };
        assert!(matches!(cmd.command, WatcherSubcommands::Remove(_)));
    }

    /// Runs `command` against a site where the watcher is watching and that
    /// accepts the removal, with `input` on standard input; returns its
    /// result, its output and the writes sent.
    async fn run_remove(
        command: RemoveWatcherCommand,
        input: &[u8],
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        run_remove_watching(command, input, true).await
    }

    /// [`run_remove`] where the watcher is `watching` or not: the read a
    /// removal's prompt and dry run make (rust-works/jiraiya#490).
    async fn run_remove_watching(
        command: RemoveWatcherCommand,
        input: &[u8],
        watching: bool,
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": watching})),
            )
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let requests = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.method.as_str() != "GET")
            .collect();
        (result, String::from_utf8(writer).unwrap(), requests)
    }

    /// rust-works/jiraiya#490: a user who is not watching is reported, and
    /// nothing is asked or removed; `--force` alone does not read.
    #[tokio::test]
    async fn remove_of_a_watcher_who_is_not_watching_removes_nothing() {
        let (result, out, requests) =
            run_remove_watching(remove_command(false, true), b"", false).await;
        result.unwrap();
        assert_eq!(
            out,
            "You are not watching page 12345; nothing would be removed.\n"
        );
        assert!(requests.is_empty());
        let mut command = remove_command(false, false);
        command.watch.account_id = Some("0123456789abcdef01234567".to_string());
        let (result, out, requests) = run_remove_watching(command, b"y\n", false).await;
        result.unwrap();
        assert_eq!(
            out,
            "0123456789abcdef01234567 is not watching page 12345; nothing was removed.\n"
        );
        assert!(requests.is_empty());
        let (result, out, requests) =
            run_remove_watching(remove_command(true, false), b"", false).await;
        result.unwrap();
        assert_eq!(out, "Removed watcher you from page 12345.\n");
        assert_eq!(requests.len(), 1);
    }

    /// A write failure on the "not watching" line is reported.
    #[tokio::test]
    async fn remove_propagates_a_failed_not_watching_line() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": false})),
            )
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let err = remove_command(false, true)
            .execute_with_io(
                &api,
                &mut io::Cursor::new(Vec::new()),
                &mut crate::test_support::failing_io::FailingWriter,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn remove_from_a_missing_page_fails_before_asking() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_json(
                serde_json::json!({"message": "Requested content (id: 12345) doesn't exist"}),
            ))
            .mount(&server)
            .await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let mut reader = io::Cursor::new(b"y\n".to_vec());
        let mut writer = Vec::<u8>::new();
        let err = remove_command(false, false)
            .execute_with_io(&api, &mut reader, &mut writer)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Could not read whether you are watching page 12345, so nothing was removed"
        );
        assert!(format!("{err:#}").contains("doesn't exist"), "{err:#}");
        assert!(writer.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn remove_asks_before_removing() {
        let (result, out, requests) = run_remove(remove_command(false, false), b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Remove watcher you from page 12345? [y/N] Cancelled.\n"
        );
        assert!(requests.is_empty());

        let (result, out, requests) = run_remove(remove_command(false, false), b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with("Removed watcher you from page 12345.\n"),
            "{out}"
        );
        assert_eq!(requests.len(), 1);
    }

    #[tokio::test]
    async fn remove_without_an_answer_fails_and_removes_nothing() {
        let (result, _, requests) = run_remove(remove_command(false, false), b"").await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("Pass --force"), "{err}");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn remove_dry_run_only_describes_the_removal() {
        for force in [false, true] {
            let (result, out, requests) = run_remove(remove_command(force, true), b"").await;
            result.unwrap();
            assert_eq!(out, "Would remove watcher you from page 12345.\n");
            assert!(requests.is_empty());
        }
    }

    #[tokio::test]
    async fn remove_rejects_an_invalid_page_id_before_asking() {
        let mut command = remove_command(false, true);
        command.watch.id = Some("1/2".to_string());
        let (result, out, requests) = run_remove(command, b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid content ID"));
        assert_eq!(out, "");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn remove_with_a_pat_refuses_a_label_or_blank_user_before_asking() {
        use crate::atlassian::confluence_deployment::{
            ConfluenceServerDcGap, ConfluenceServerDcUnsupported,
        };
        let server = wiremock::MockServer::start().await;
        let client = crate::atlassian::client::AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);
        for (watch, gap, message) in [
            (
                other_args(None, Some("release")),
                Some(ConfluenceServerDcGap::CloudOnly),
                "Watching a Confluence label",
            ),
            (page_args(Some(" ")), None, "must not be blank"),
        ] {
            let command = RemoveWatcherCommand {
                watch,
                force: false,
                dry_run: true,
            };
            let mut reader = io::Cursor::new(b"y\n".to_vec());
            let mut out = Vec::new();
            let err = command
                .execute_with_io(&api, &mut reader, &mut out)
                .await
                .unwrap_err();
            assert_eq!(
                err.downcast_ref::<ConfluenceServerDcUnsupported>()
                    .map(|r| r.gap),
                gap
            );
            assert!(format!("{err:#}").contains(message), "{err:#}");
            assert!(out.is_empty(), "{}", String::from_utf8_lossy(&out));
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── execute() end-to-end (drives create_client + the API call) ──

    fn watch_mock(method: &str) -> wiremock::Mock {
        wiremock::Mock::given(wiremock::matchers::method(method))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
    }

    /// rust-works/jiraiya#508: the line names one subject and its verb, and
    /// an account ID keeps the case it was given in.
    #[test]
    fn a_status_line_agrees_with_its_subject() {
        let page = || WatchTarget::from_parts(Some("12345"), None, None).unwrap();
        for (account_id, watching, line) in [
            (None, true, "You are watching page 12345."),
            (None, false, "You are not watching page 12345."),
            (Some("abc123"), true, "abc123 is watching page 12345."),
            (Some("abc123"), false, "abc123 is not watching page 12345."),
        ] {
            assert_eq!(status_line(account_id, watching, page()), line);
        }
    }

    #[tokio::test]
    async fn status_execute_reports_watching() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        page_args(None).run_status().await.unwrap();
    }

    #[tokio::test]
    async fn status_execute_reports_not_watching_for_account() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/content/12345",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": false})),
            )
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        page_args(Some("0000000000000000000acc01"))
            .run_status()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn add_execute_posts_watcher() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        watch_mock("POST").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Add` dispatch arm is covered too.
        WatcherCommand {
            command: WatcherSubcommands::Add(page_args(Some("0000000000000000000acc01"))),
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn remove_execute_deletes_watcher() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        watch_mock("DELETE").mount(&server).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Remove` dispatch arm is covered too.
        WatcherCommand {
            command: WatcherSubcommands::Remove(remove_command(true, false)),
        }
        .execute()
        .await
        .unwrap();
    }

    // ── Spaces and labels ───────────────────────────────────────────

    #[test]
    fn watch_args_take_exactly_one_target() {
        use clap::Parser;
        let args = WatchArgs::try_parse_from(["status", "--space", "ENG"]).unwrap();
        assert_eq!(args.target().unwrap(), WatchTarget::Space("ENG"));
        let args = WatchArgs::try_parse_from(["status", "--label", "release-notes"]).unwrap();
        assert_eq!(args.target().unwrap(), WatchTarget::Label("release-notes"));
        let args = WatchArgs::try_parse_from(["status", "12345"]).unwrap();
        assert_eq!(args.target().unwrap(), WatchTarget::Content("12345"));
        for argv in [
            &["status"][..],
            &["status", "12345", "--space", "ENG"],
            &["status", "--space", "ENG", "--label", "release-notes"],
        ] {
            assert!(WatchArgs::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }

    #[test]
    fn watch_args_without_a_target_are_refused() {
        let err = other_args(None, None).target().unwrap_err().to_string();
        assert!(err.contains("exactly one"), "{err}");
    }

    #[tokio::test]
    async fn remove_names_the_space_or_label_it_removes_from() {
        let command = RemoveWatcherCommand {
            watch: other_args(Some("ENG"), None),
            force: false,
            dry_run: false,
        };
        let (result, out, requests) = run_remove(command, b"y\n").await;
        result.unwrap();
        assert_eq!(
            out,
            "Remove watcher you from space ENG? [y/N] Removed watcher you from space ENG.\n"
        );
        assert_eq!(requests.len(), 1);
        assert_eq!(
            requests[0].url.path(),
            "/wiki/rest/api/user/watch/space/ENG"
        );

        let command = RemoveWatcherCommand {
            watch: other_args(None, Some("release-notes")),
            force: false,
            dry_run: true,
        };
        let (result, out, requests) = run_remove(command, b"").await;
        result.unwrap();
        assert_eq!(out, "Would remove watcher you from label release-notes.\n");
        assert!(requests.is_empty());
    }

    // ── Listing watchers ────────────────────────────────────────────

    fn list_command(argv: &[&str]) -> ListCommand {
        ListCommand::try_parse_from(std::iter::once("list").chain(argv.iter().copied())).unwrap()
    }

    /// A server whose page 12345 and space ENG are watched by `ids`, and
    /// whose page's space is watched by nobody.
    async fn watched_by(ids: &[&str]) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let results: Vec<_> = ids
            .iter()
            .map(|id| {
                serde_json::json!({"watcher": {
                    "accountId": id,
                    "accountType": "atlassian",
                    "displayName": "Ada",
                    "email": "ada@example.com"
                }})
            })
            .collect();
        for (path, results) in [
            (
                "/wiki/rest/api/content/12345/notification/child-created",
                results.clone(),
            ),
            (
                "/wiki/rest/api/content/12345/notification/created",
                Vec::new(),
            ),
            ("/wiki/rest/api/space/ENG/watch", results),
        ] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": results})),
                )
                .mount(&server)
                .await;
        }
        server
    }

    /// What `watcher list` with `argv` prints against `server`.
    async fn listed(server: &wiremock::MockServer, argv: &[&str]) -> String {
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let mut out = Vec::new();
        list_command(argv).run(&api, &mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn list_takes_a_page_or_a_space_and_no_label() {
        assert_eq!(list_command(&["12345"]).id.as_deref(), Some("12345"));
        assert_eq!(
            list_command(&["--space", "ENG"]).space.as_deref(),
            Some("ENG")
        );
        for argv in [
            &["list"][..],
            &["list", "12345", "--space", "ENG"],
            &["list", "--space", "ENG", "--include-space"],
            &["list", "--label", "release"],
        ] {
            assert!(ListCommand::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }

    #[tokio::test]
    async fn list_shows_each_watcher_and_says_what_it_left_out() {
        let server = watched_by(&["acc-1"]).await;
        let own = listed(&server, &["12345"]).await;
        assert!(own.starts_with("NAME"), "{own}");
        assert!(own.contains("acc-1"), "{own}");
        assert!(own.contains("page"), "{own}");
        assert!(!own.contains("EMAIL"), "{own}");
        assert!(!own.contains("ada@example.com"), "{own}");
        assert!(
            own.ends_with("Watchers of its space are not shown: add --include-space.\n"),
            "{own}"
        );

        let all = listed(&server, &["12345", "--include-space", "--include-email"]).await;
        assert!(all.contains("EMAIL"), "{all}");
        assert!(all.contains("ada@example.com"), "{all}");
        assert!(!all.contains("not shown"), "{all}");

        let space = listed(&server, &["--space", "ENG"]).await;
        assert!(space.contains("space"), "{space}");
        assert!(!space.contains("not shown"), "{space}");

        // The data formats carry the same columns whatever was asked, and no
        // hint.
        let csv = listed(&server, &["12345", "-o", "csv"]).await;
        assert_eq!(
            csv,
            "NAME,ID,TYPE,WATCHES,EMAIL\r\nAda,acc-1,atlassian,page,\r\n"
        );
        let jsonl = listed(&server, &["12345", "-o", "jsonl"]).await;
        assert_eq!(jsonl.lines().count(), 1, "{jsonl}");
        assert!(jsonl.contains("\"watches\":\"page\""), "{jsonl}");
    }

    #[tokio::test]
    async fn list_says_when_nobody_is_listed() {
        let server = watched_by(&[]).await;
        for (argv, line) in [
            (
                &["12345"][..],
                "No watchers of page 12345 itself. Watchers of its space are not shown: add \
                 --include-space.\n",
            ),
            (
                &["12345", "--include-space"],
                "No watchers of page 12345 or its space.\n",
            ),
            (&["--space", "ENG"], "No watchers of space ENG.\n"),
        ] {
            assert_eq!(listed(&server, argv).await, line, "{argv:?}");
        }
    }

    #[tokio::test]
    async fn list_execute_reads_the_watchers() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = watched_by(&["acc-1"]).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `List` dispatch arm is covered too.
        WatcherCommand {
            command: WatcherSubcommands::List(list_command(&["12345"])),
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn list_without_a_target_or_a_readable_page_fails() {
        let server = wiremock::MockServer::start().await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        let mut command = list_command(&["12345"]);
        let mut out = Vec::new();
        assert!(command.run(&api, &mut out).await.is_err());
        command.id = None;
        let err = command.run(&api, &mut out).await.unwrap_err();
        assert_eq!(
            err.to_string(),
            "Give exactly one of a page ID or a space key"
        );
        assert!(out.is_empty());
    }

    #[tokio::test]
    async fn remove_without_a_target_fails_before_asking() {
        let command = RemoveWatcherCommand {
            watch: other_args(None, None),
            force: true,
            dry_run: false,
        };
        let (result, out, requests) = run_remove(command, b"y\n").await;
        assert!(result.unwrap_err().to_string().contains("exactly one"));
        assert_eq!(out, "");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn remove_rejects_an_invalid_space_key_before_asking() {
        let command = RemoveWatcherCommand {
            watch: other_args(Some("A/B"), None),
            force: false,
            dry_run: false,
        };
        let (result, out, requests) = run_remove(command, b"y\n").await;
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("Invalid space key"));
        assert_eq!(out, "");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn status_and_add_execute_for_a_space_and_a_label() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/space/ENG",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": false})),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/user/watch/label/release-notes",
            ))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        other_args(Some("ENG"), None).run_status().await.unwrap();
        other_args(None, Some("release-notes"))
            .run_add()
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn status_and_add_without_a_target_fail() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        assert!(other_args(None, None).run_status().await.is_err());
        assert!(other_args(None, None).run_add().await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Under a PAT, another user is named by user name: the dry run reads
    /// their watch at the v1 path and removes nothing.
    #[tokio::test]
    async fn remove_dry_run_names_a_server_dc_user_by_user_name() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/rest/api/user/watch/content/12345",
            ))
            .and(wiremock::matchers::query_param("username", "jblogs"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"watching": true})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = crate::atlassian::client::AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let command = RemoveWatcherCommand {
            watch: page_args(Some("jblogs")),
            force: false,
            dry_run: true,
        };
        let mut out = Vec::new();
        command
            .execute_with_io(&ConfluenceApi::new(client), &mut io::empty(), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("Would remove watcher jblogs"), "{out}");
    }
}
