//! CLI command for copying a Confluence page, alone or with its descendants.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};

use crate::atlassian::confluence_api::{
    ConfluenceApi, LONG_TASK_WAIT_INTERVAL, LONG_TASK_WAIT_TIMEOUT,
};
use crate::atlassian::confluence_types::{
    ConfluenceLongTask, CopiedPage, CopyDestination, CopyItem, CopyOptions, TitleOptions,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::safe_writeln;

/// Copies a Confluence page under a parent page or folder, or to the top of a
/// space, or with `--recursive` together with all its descendants.
///
/// The copy carries the source page's attachments, labels and properties, but
/// not its restrictions, unless `--include` says otherwise. A page hierarchy
/// copy runs as a Confluence long-running task, which the command waits for
/// unless `--no-wait` is given. Titles must be unique within a space, so a
/// hierarchy copy into the source's own space needs `--title-prefix` or
/// `--title-replace`.
#[derive(Parser)]
pub struct CopyCommand {
    /// Source Confluence page ID to copy. Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Destination parent page or folder ID the copy is placed under. Also takes its URL.
    #[arg(long, required_unless_present = "space", conflicts_with = "space", value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Copies the page to the top level of this space (a key) instead of under
    /// a parent. Not with `--recursive`, which needs a parent page or folder.
    /// Also takes a URL in the space.
    #[arg(long, value_name = "KEY", conflicts_with = "recursive", value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Title for the new copied page. Required without `--recursive`; a
    /// hierarchy copy keeps the pages' titles, changed only by
    /// `--title-prefix` and `--title-replace`.
    #[arg(
        long,
        required_unless_present = "recursive",
        conflicts_with = "recursive"
    )]
    pub title: Option<String>,

    /// Copies the page with all its descendants, as a Confluence long-running
    /// task.
    #[arg(long)]
    pub recursive: bool,

    /// Puts this text before the title of every page a hierarchy copy creates.
    #[arg(long, value_name = "PREFIX")]
    pub title_prefix: Option<String>,

    /// Replaces FROM with TO in the title of every page a hierarchy copy
    /// creates (TO may be empty). Splits at the first `=`, so FROM cannot
    /// contain one.
    #[arg(
        long,
        value_name = "FROM=TO",
        value_parser = parse_title_replace
    )]
    pub title_replace: Option<TitleReplace>,

    /// What the copy carries over, comma-separated, or `none`.
    #[arg(
        long,
        value_enum,
        value_name = "ITEMS",
        value_delimiter = ',',
        default_value = "attachments,labels,properties"
    )]
    pub include: Vec<IncludeItem>,

    /// Prints the task ID of a hierarchy copy instead of waiting for it; check
    /// it with `jiraiya confluence long-task status`.
    #[arg(long)]
    pub no_wait: bool,
}

/// One value of `--include`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum IncludeItem {
    /// The attachments.
    Attachments,
    /// The labels.
    Labels,
    /// The view and edit restrictions.
    Permissions,
    /// The content properties.
    Properties,
    /// Nothing; not with any other item.
    None,
}

/// The text a hierarchy copy replaces in titles, and its replacement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TitleReplace {
    /// The text to find.
    pub from: String,
    /// What replaces it.
    pub to: String,
}

/// Parses `--title-replace FROM=TO`, splitting at the first `=`.
fn parse_title_replace(value: &str) -> Result<TitleReplace, String> {
    match value.split_once('=') {
        Some((from, to)) if !from.is_empty() => Ok(TitleReplace {
            from: from.to_string(),
            to: to.to_string(),
        }),
        _ => Err("expected FROM=TO with a non-empty FROM".to_string()),
    }
}

/// How long a hierarchy copy is waited for; tests shorten it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaitPolicy {
    /// Time between polls.
    pub interval: Duration,
    /// How long to wait in total.
    pub timeout: Duration,
}

impl Default for WaitPolicy {
    fn default() -> Self {
        Self {
            interval: LONG_TASK_WAIT_INTERVAL,
            timeout: LONG_TASK_WAIT_TIMEOUT,
        }
    }
}

/// The copy options `--include` asks for.
fn copy_options(include: &[IncludeItem]) -> Result<CopyOptions> {
    let items: Vec<CopyItem> = include
        .iter()
        .filter_map(|item| match item {
            IncludeItem::Attachments => Some(CopyItem::Attachments),
            IncludeItem::Labels => Some(CopyItem::Labels),
            IncludeItem::Permissions => Some(CopyItem::Permissions),
            IncludeItem::Properties => Some(CopyItem::Properties),
            IncludeItem::None => None,
        })
        .collect();
    if include.contains(&IncludeItem::None) && include.len() > 1 {
        bail!("`--include none` cannot be combined with other items. Nothing was copied.");
    }
    Ok(CopyOptions::from_items(&items))
}

impl CopyCommand {
    /// Executes the copy command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run_with_io(&api, WaitPolicy::default(), &mut io::stdout())
            .await
    }

    /// Copies the page, or starts and follows a hierarchy copy, writing the
    /// result to `writer`.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        wait: WaitPolicy,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let options = copy_options(&self.include)?;
        if !self.recursive {
            // Checked here, not with clap's `requires`: clap drops a
            // requirement on `--recursive` once `--title` or `--space`, which
            // conflict with it, is given.
            if self.title_prefix.is_some() || self.title_replace.is_some() || self.no_wait {
                bail!(
                    "`--title-prefix`, `--title-replace` and `--no-wait` apply only with \
                     `--recursive`. Nothing was copied."
                );
            }
            let destination = match (&self.space, &self.parent) {
                (Some(space), _) => CopyDestination::Space(space.clone()),
                (None, Some(parent)) => CopyDestination::ParentPage(parent.clone()),
                (None, None) => bail!("Pass `--parent` or `--space`"),
            };
            let Some(title) = self.title.as_deref() else {
                bail!("Pass `--title` for the new page");
            };
            let copy = api
                .copy_page(&self.id, &destination, title, options)
                .await?;
            safe_writeln!(writer, "{}", describe_copy(&self.id, title, &copy))?;
            return Ok(());
        }

        let Some(parent) = self.parent.as_deref() else {
            bail!("Pass `--parent`: a hierarchy copy goes under a parent page or folder");
        };
        let titles = TitleOptions {
            prefix: self.title_prefix.clone(),
            replace: self
                .title_replace
                .as_ref()
                .map(|r| (r.from.clone(), r.to.clone())),
        };
        let task_id = api
            .copy_page_hierarchy(&self.id, parent, options, &titles)
            .await?;
        if self.no_wait {
            safe_writeln!(
                writer,
                "Started copying page {} and its descendants under parent {parent} as \
                 Confluence task {task_id}. Check it with `jiraiya confluence long-task status \
                 {task_id}`.",
                self.id
            )?;
            return Ok(());
        }
        safe_writeln!(
            writer,
            "Started copying page {} and its descendants under parent {parent} as Confluence task \
             {task_id}.",
            self.id
        )?;
        let task = api
            .wait_for_long_task(&task_id, wait.interval, wait.timeout)
            .await
            .map_err(|e| {
                anyhow::anyhow!(
                    "{e:#}. The copy may still be running: check it with `jiraiya confluence \
                     long-task status {task_id}`."
                )
            })?;
        if let Some(failure) = task.failure() {
            bail!(failure);
        }
        safe_writeln!(writer, "{}", describe_hierarchy_copy(&self.id, &task))?;
        Ok(())
    }
}

/// The confirmation of a copy, under the title the new page actually has.
fn describe_copy(source: &str, requested: &str, copy: &CopiedPage) -> String {
    let title = copy.title.as_deref().unwrap_or(requested);
    let mut message = format!("Copied page {source} to new page {} ({title:?}).", copy.id);
    if title != requested {
        message.push_str(&format!(
            " Confluence changed the requested title {requested:?}."
        ));
    }
    message
}

/// The confirmation of a finished, successful hierarchy copy.
fn describe_hierarchy_copy(source: &str, task: &ConfluenceLongTask) -> String {
    let pages = match task.pages_to_copy {
        Some(1) => "1 page".to_string(),
        Some(n) => format!("{n} pages"),
        None => "the pages".to_string(),
    };
    match &task.destination_id {
        Some(root) => format!("Copied {pages} from page {source}: the new root page is {root}."),
        None => format!(
            "Copied {pages} from page {source} (Confluence task {}).",
            task.id
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use crate::atlassian::client::AtlassianClient;

    /// Parses `args` as `confluence copy` arguments.
    fn parse(args: &[&str]) -> Result<CopyCommand, clap::Error> {
        CopyCommand::try_parse_from(std::iter::once("copy").chain(args.iter().copied()))
    }

    /// A Confluence API backed by a fresh mock server.
    async fn mock_api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        (server, ConfluenceApi::new(client))
    }

    /// A wait that polls at once and gives up quickly.
    const FAST: WaitPolicy = WaitPolicy {
        interval: Duration::from_millis(1),
        timeout: Duration::from_secs(5),
    };

    /// Runs `args` against `api`, returning the output and the result.
    async fn run(api: &ConfluenceApi, args: &[&str]) -> (String, Result<()>) {
        let mut out = Vec::new();
        let result = parse(args).unwrap().run_with_io(api, FAST, &mut out).await;
        (String::from_utf8(out).unwrap(), result)
    }

    #[test]
    fn describe_copy_uses_the_stored_title() {
        let copy = |title: Option<&str>| CopiedPage {
            id: "2".to_string(),
            title: title.map(str::to_string),
        };
        for title in [Some("Report"), None] {
            assert_eq!(
                describe_copy("1", "Report", &copy(title)),
                "Copied page 1 to new page 2 (\"Report\")."
            );
        }
        assert_eq!(
            describe_copy("1", "Report", &copy(Some("Report (2)"))),
            "Copied page 1 to new page 2 (\"Report (2)\"). Confluence changed the requested \
             title \"Report\"."
        );
    }

    #[test]
    fn describe_hierarchy_copy_names_the_new_root_and_count() {
        let task = |root: Option<&str>, pages: Option<u64>| ConfluenceLongTask {
            id: "7".to_string(),
            name: None,
            status: None,
            finished: true,
            successful: true,
            percentage_complete: 100,
            elapsed_ms: None,
            destination_id: root.map(str::to_string),
            pages_to_copy: pages,
            messages: vec![],
            errors: vec![],
        };
        assert_eq!(
            describe_hierarchy_copy("1", &task(Some("9"), Some(3))),
            "Copied 3 pages from page 1: the new root page is 9."
        );
        assert_eq!(
            describe_hierarchy_copy("1", &task(Some("9"), Some(1))),
            "Copied 1 page from page 1: the new root page is 9."
        );
        assert_eq!(
            describe_hierarchy_copy("1", &task(None, None)),
            "Copied the pages from page 1 (Confluence task 7)."
        );
    }

    #[test]
    fn parse_title_replace_splits_at_the_first_equals() {
        assert_eq!(
            parse_title_replace("a=b=c").unwrap(),
            TitleReplace {
                from: "a".to_string(),
                to: "b=c".to_string()
            }
        );
        assert_eq!(parse_title_replace("Draft=").unwrap().to, "");
        assert!(parse_title_replace("=x").is_err());
        assert!(parse_title_replace("nothing").is_err());
    }

    #[test]
    fn copy_options_follow_include() {
        assert_eq!(
            copy_options(
                &parse(&["1", "--parent", "2", "--title", "T"])
                    .unwrap()
                    .include
            )
            .unwrap(),
            CopyOptions::default()
        );
        assert_eq!(
            copy_options(&[IncludeItem::Permissions, IncludeItem::Labels]).unwrap(),
            CopyOptions::from_items(&[CopyItem::Permissions, CopyItem::Labels])
        );
        assert_eq!(
            copy_options(&[IncludeItem::None]).unwrap(),
            CopyOptions::from_items(&[])
        );
        let error = copy_options(&[IncludeItem::None, IncludeItem::Labels]).unwrap_err();
        assert!(error.to_string().contains("cannot be combined"), "{error}");
    }

    #[test]
    fn flags_are_checked_per_mode() {
        for args in [
            // A single-page copy needs a destination and a title.
            &["1", "--title", "T"][..],
            &["1", "--parent", "2"],
            // Not both destinations.
            &["1", "--parent", "2", "--space", "ENG", "--title", "T"],
            // A hierarchy copy takes no root title and no space.
            &["1", "--recursive", "--parent", "2", "--title", "T"],
            &["1", "--recursive", "--space", "ENG"],
            // A malformed replacement.
            &["1", "--recursive", "--parent", "2", "--title-replace", "x"],
        ] {
            assert!(parse(args).is_err(), "{args:?} should be refused");
        }
        for args in [
            &["1", "--parent", "2", "--title", "T"][..],
            &["1", "--space", "ENG", "--title", "T", "--include", "none"],
            &[
                "1",
                "--recursive",
                "--parent",
                "2",
                "--title-prefix",
                "X ",
                "--title-replace",
                "a=b",
                "--include",
                "attachments,permissions",
                "--no-wait",
            ],
        ] {
            assert!(parse(args).is_ok(), "{args:?} should parse");
        }
    }

    #[tokio::test]
    async fn single_copy_to_a_space_sends_the_destination_and_items() {
        let (server, api) = mock_api().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "destination": {"type": "space", "value": "ENG"},
                "pageTitle": "Top",
                "copyAttachments": false,
                "copyPermissions": false,
                "copyProperties": false,
                "copyLabels": false,
                "copyCustomContents": false
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99", "title": "Top"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let (out, result) = run(
            &api,
            &[
                "12345",
                "--space",
                "ENG",
                "--title",
                "Top",
                "--include",
                "none",
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(out, "Copied page 12345 to new page 99 (\"Top\").\n");
    }

    #[tokio::test]
    async fn include_none_with_another_item_sends_nothing() {
        let (server, api) = mock_api().await;
        let (_, result) = run(
            &api,
            &[
                "12345",
                "--parent",
                "2",
                "--title",
                "T",
                "--include",
                "none,labels",
            ],
        )
        .await;
        assert!(result.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Mounts a hierarchy copy of page 12345 under page 456 that expects
    /// `title_options` and starts task 777.
    async fn mount_hierarchy_copy(server: &wiremock::MockServer, title_options: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/pagehierarchy/copy",
            ))
            .and(wiremock::matchers::body_json(serde_json::json!({
                "destinationPageId": "456",
                "copyAttachments": true,
                "copyPermissions": true,
                "copyProperties": false,
                "copyLabels": false,
                "copyCustomContents": false,
                "titleOptions": title_options
            })))
            .respond_with(
                wiremock::ResponseTemplate::new(202)
                    .set_body_json(serde_json::json!({"id": "777"})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts task 777 answering `body`.
    async fn mount_task(server: &wiremock::MockServer, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/longtask/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Hierarchy copy arguments for page 12345 under page 456.
    const HIERARCHY: [&str; 10] = [
        "12345",
        "--recursive",
        "--parent",
        "456",
        "--title-prefix",
        "Copy ",
        "--title-replace",
        "Draft=Final",
        "--include",
        "attachments,permissions",
    ];

    #[tokio::test]
    async fn hierarchy_copy_waits_and_reports_the_new_root() {
        let (server, api) = mock_api().await;
        mount_hierarchy_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": "Final"}),
        )
        .await;
        mount_task(
            &server,
            serde_json::json!({
                "id": "777", "finished": true, "successful": true, "percentageComplete": 100,
                "status": "STATUS_COPIED_PAGES",
                "additionalDetails": {"destinationId": "900", "totalPageNeedToCopy": 3}
            }),
        )
        .await;

        let (out, result) = run(&api, &HIERARCHY).await;
        result.unwrap();
        assert_eq!(
            out,
            "Started copying page 12345 and its descendants under parent 456 as Confluence task \
             777.\nCopied 3 pages from page 12345: the new root page is 900.\n"
        );
    }

    #[tokio::test]
    async fn hierarchy_copy_without_wait_prints_the_task() {
        let (server, api) = mock_api().await;
        mount_hierarchy_copy(&server, serde_json::json!({"prefix": "Copy "})).await;

        let (out, result) = run(
            &api,
            &[
                "12345",
                "--recursive",
                "--parent",
                "456",
                "--title-prefix",
                "Copy ",
                "--include",
                "permissions,attachments",
                "--no-wait",
            ],
        )
        .await;
        result.unwrap();
        assert_eq!(
            out,
            "Started copying page 12345 and its descendants under parent 456 as Confluence task \
             777. Check it with `jiraiya confluence long-task status 777`.\n"
        );
        // Only the copy request: no poll.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn hierarchy_copy_reports_a_failed_write() {
        let (server, api) = mock_api().await;
        let args = [
            "12345",
            "--recursive",
            "--parent",
            "456",
            "--title-prefix",
            "Copy ",
            "--include",
            "permissions,attachments",
        ];
        for no_wait in [true, false] {
            server.reset().await;
            mount_hierarchy_copy(&server, serde_json::json!({"prefix": "Copy "})).await;
            let mut command = parse(&args).unwrap();
            command.no_wait = no_wait;
            let error = command
                .run_with_io(
                    &api,
                    FAST,
                    &mut crate::test_support::failing_io::FailingWriter,
                )
                .await
                .unwrap_err();
            assert!(error.to_string().contains("simulated"), "{error}");
        }
    }

    #[tokio::test]
    async fn hierarchy_copy_fails_when_the_task_fails() {
        let (server, api) = mock_api().await;
        mount_hierarchy_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": "Final"}),
        )
        .await;
        mount_task(
            &server,
            serde_json::json!({
                "id": "777", "finished": true, "successful": false, "percentageComplete": 50,
                "status": "STATUS_FAILED",
                "errors": [{"message": {"translation": "Permission denied", "args": []}}]
            }),
        )
        .await;

        let (out, result) = run(&api, &HIERARCHY).await;
        let error = result.unwrap_err().to_string();
        assert_eq!(
            error,
            "Confluence task 777 failed (status STATUS_FAILED): Permission denied"
        );
        assert!(out.contains("as Confluence task 777."), "{out}");
    }

    #[tokio::test]
    async fn hierarchy_copy_names_the_task_when_waiting_times_out() {
        let (server, api) = mock_api().await;
        mount_hierarchy_copy(
            &server,
            serde_json::json!({"prefix": "Copy ", "search": "Draft", "replace": "Final"}),
        )
        .await;
        mount_task(
            &server,
            serde_json::json!({"id": "777", "finished": false, "percentageComplete": 10}),
        )
        .await;

        let mut out = Vec::new();
        let wait = WaitPolicy {
            interval: Duration::from_millis(1),
            timeout: Duration::ZERO,
        };
        let error = parse(&HIERARCHY)
            .unwrap()
            .run_with_io(&api, wait, &mut out)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("jiraiya confluence long-task status 777"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn tree_options_without_recursive_send_nothing() {
        let (server, api) = mock_api().await;
        for extra in [
            &["--title-prefix", "X"][..],
            &["--title-replace", "a=b"],
            &["--no-wait"],
        ] {
            for destination in [["--parent", "2"], ["--space", "ENG"]] {
                let args: Vec<&str> = ["1", "--title", "T"]
                    .iter()
                    .chain(&destination)
                    .chain(extra)
                    .copied()
                    .collect();
                let (_, result) = run(&api, &args).await;
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("only with `--recursive`"),
                    "{args:?}: {error}"
                );
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn run_refuses_a_command_built_without_its_destination_or_title() {
        let (server, api) = mock_api().await;
        let mut commands = [
            parse(&["1", "--parent", "2", "--title", "T"]).unwrap(),
            parse(&["1", "--parent", "2", "--title", "T"]).unwrap(),
            parse(&["1", "--recursive", "--parent", "2"]).unwrap(),
        ];
        commands[0].parent = None;
        commands[1].title = None;
        commands[2].parent = None;
        for (command, expected) in commands.iter().zip(["--parent", "--title", "--parent"]) {
            let error = command
                .run_with_io(&api, FAST, &mut Vec::new())
                .await
                .unwrap_err();
            assert!(error.to_string().contains(expected), "{error}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Drives `CopyCommand::execute` past `create_client()` with injected
    /// fake credentials so the dispatch line runs against a mock server.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn copy_command_execute_dispatch() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/copy",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "99999"})),
            )
            .mount(&server)
            .await;

        std::env::set_var("ATLASSIAN_INSTANCE_URL", server.uri());
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        // Ensure no global --instance override leaks in from another test.
        std::env::remove_var("JIRAIYA_INSTANCE");

        let cmd = parse(&["12345", "--parent", "456", "--title", "Copy"]).unwrap();
        let result = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");

        assert!(result.is_ok(), "got: {result:?}");
    }
}
