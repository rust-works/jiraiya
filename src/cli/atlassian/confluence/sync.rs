//! CLI command that copies a page's comments and history into the local store,
//! and into the repository's when `comments.store` says so, and with `--send`
//! (or `comments.send: auto` in the user's settings) sends the comment changes
//! queued for it.

use std::io::{BufRead, Write};
use std::path::Path;

use anyhow::{bail, Context, Result};
use clap::Parser;

use crate::atlassian::auth;
use crate::atlassian::confluence_api::{ConfluenceApi, BLOG_FLAG_CLI};
use crate::atlassian::confluence_comment_settings::{CommentSettings, StoreChoice};
use crate::atlassian::confluence_send::{plan, send, Outcome, Sender, Verdict};
use crate::atlassian::confluence_store::{check_page_id, PageStore, Store};
use crate::atlassian::confluence_sync::{sync_page, SyncReport};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::{JfmDocument, JfmFrontmatter};
use crate::cli::atlassian::confluence::queue::login_of;
use crate::cli::atlassian::format::{
    print_listing, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client_from;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{ask, stdin_reader};
use crate::utils::terminal::{safe_eprintln, safe_writeln};

/// Copies the comments and version history of a page into the local store.
#[derive(Parser)]
pub struct SyncCommand {
    /// Confluence page ID, the page's URL, or a JFM file of the page. A file
    /// named only with digits is taken for an ID: write `./123`.
    #[arg(value_name = "PAGE", value_parser = pasted_url::content_id)]
    pub target: String,

    /// The ID is a blog post's. A file says for itself.
    #[arg(long)]
    pub blog: bool,

    /// After syncing, sends the comment changes queued for the page
    /// (`confluence comment queue`), once you have seen the list and agreed.
    #[arg(long)]
    pub send: bool,

    /// Shows what --send would send, without sending it or changing the queue.
    #[arg(long, requires = "send")]
    pub dry_run: bool,

    /// Sends without asking.
    #[arg(long, requires = "send")]
    pub force: bool,

    /// Only syncs, when `comments.send` is `auto` and a sync would send.
    #[arg(long, conflicts_with_all = ["send", "dry_run", "force"])]
    pub no_send: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// The page a [`SyncCommand`] names.
#[derive(Debug, Clone)]
struct Target {
    page_id: String,
    content_type: ConfluenceContentType,
    /// The site a file says it is from.
    instance: Option<String>,
}

/// Reads the page `target` names: an ID as it is, or the frontmatter of a JFM
/// file, which is only read.
fn resolve_target(target: &str, blog: bool) -> Result<Target> {
    if check_page_id(target).is_ok() {
        return Ok(Target {
            page_id: target.to_string(),
            content_type: ConfluenceContentType::from_blog_flag(blog),
            instance: None,
        });
    }
    if !Path::new(target).is_file() {
        bail!("{target:?} is not a page ID, a page URL or a file");
    }
    let text =
        std::fs::read_to_string(target).with_context(|| format!("Failed to read {target}"))?;
    let document = JfmDocument::parse(&text)
        .with_context(|| format!("{target} is not a Confluence page document"))?;
    let JfmFrontmatter::Confluence(frontmatter) = document.frontmatter else {
        bail!("{target} is a Jira document, not a Confluence page");
    };
    if frontmatter.page_id.is_empty() {
        bail!("{target} has no `page_id`: it has not been created on Confluence yet");
    }
    check_page_id(&frontmatter.page_id).with_context(|| format!("in {target}"))?;
    if blog && frontmatter.content_type.is_page() {
        bail!("{target} is a page's document, so --blog does not apply");
    }
    Ok(Target {
        page_id: frontmatter.page_id,
        content_type: frontmatter.content_type,
        instance: Some(frontmatter.instance).filter(|i| !i.is_empty()),
    })
}

impl SyncCommand {
    /// How to send, if at all: `auto` is the user's `comments.send`, and
    /// `queued` how many changes wait.
    fn sending(&self, auto: bool, queued: usize) -> Option<Sending> {
        let auto = auto && !self.no_send;
        (self.send || (auto && queued > 0)).then_some(Sending {
            dry_run: self.dry_run,
            unasked: self.force || auto,
            by_setting: auto && !self.force && !self.dry_run,
        })
    }

    /// Executes the command.
    pub async fn execute(self) -> Result<()> {
        // Before credentials are loaded, so a bad file is reported first.
        let target = resolve_target(&self.target, self.blog)?;
        let credentials = auth::load_credentials()?;
        let login = login_of(&credentials);
        let (client, _instance_url) = create_client_from(credentials)?;
        let api = ConfluenceApi::new(client);
        let store = Store::private()?;
        let settings = CommentSettings::load();
        let shared = settings.repo_store();
        if settings.store == StoreChoice::Repo && shared.is_none() {
            safe_eprintln!(
                "note: comments.store is repo, but this is not in a git repository, so the \
                 comments are kept in the private store only"
            );
        }
        let mut report = run_sync(&api, target.clone(), &store, shared.as_ref()).await?;
        // Loaded again: the requests may have refreshed an OAuth login's tokens.
        let current = auth::load_credentials().map_or_else(|_| login.clone(), |c| login_of(&c));
        remember_account(&api, &store, &current).await;
        // At once, so that nothing that fails later leaves it unsaid.
        note_shared(&settings, &report, report.shared_files_added.unwrap_or(0));
        let page = store.page(api.instance_url(), &report.page_id)?;
        report.queued = queued_count(&page)?;
        let table = matches!(self.output, OutputFormat::Table);
        let Some(sending) = self.sending(settings.send_auto, report.queued) else {
            print_listing(&report, &self.output, || sync_listing(&report))?;
            if report.queued > 0 {
                safe_eprintln!(
                    "{} queued comment change(s) were not sent; see `jiraiya confluence comment \
                     queue list {}`, and send them with --send.",
                    report.queued,
                    report.page_id
                );
            }
            return Ok(());
        };
        // In another format than a table, stdout holds one document: the
        // report, last. The list and the question then go to stderr.
        if table {
            print_listing(&report, &self.output, || sync_listing(&report))?;
        }
        let mut writer: Box<dyn Write + Send> = if table {
            Box::new(std::io::stdout())
        } else {
            Box::new(std::io::stderr())
        };
        if sending.by_setting {
            safe_eprintln!(
                "comments.send is auto in ~/.jiraiya/settings.json, so what is queued is sent \
                 without asking; --no-send only syncs."
            );
        }
        let options = SendOptions {
            login,
            dry_run: sending.dry_run,
            force: sending.unasked,
        };
        let outcomes =
            run_send(&api, &page, &options, &mut stdin_reader(), writer.as_mut()).await?;
        let changed = outcomes
            .iter()
            .any(|o| matches!(o.result, Verdict::Sent | Verdict::Completed));
        if changed {
            // So that the store, and what `comment stored` shows, has them.
            match run_sync(&api, target, &store, shared.as_ref()).await {
                Ok(after) => {
                    let added = after.shared_files_added.unwrap_or(0);
                    note_shared(&settings, &after, added);
                    if let Some(total) = &mut report.shared_files_added {
                        *total += added;
                    }
                }
                Err(err) => safe_eprintln!("warning: could not sync after sending: {err:#}"),
            }
        }
        report.queued = queued_count(&page)?;
        let unsent = outcomes
            .iter()
            .filter(|o| matches!(o.result, Verdict::Failed | Verdict::Unknown))
            .count();
        if !table {
            report.send = Some(outcomes);
            print_listing(&report, &self.output, || sync_listing(&report))?;
        }
        if unsent > 0 {
            bail!("{unsent} queued change(s) failed or have an unknown outcome; they are kept");
        }
        Ok(())
    }
}

/// Records which account `login` is, for changes queued offline later. A
/// failure only leaves them to be bound to an account when first sent.
async fn remember_account(api: &ConfluenceApi, store: &Store, login: &str) {
    let recorded = match api.current_account_id().await {
        Ok(account) => store.record_account(api.instance_url(), login, &account),
        Err(err) => Err(err),
    };
    if let Err(err) = recorded {
        tracing::debug!(error = %err, "could not record which account synced");
    }
}

/// How many changes are queued for `page`, ones that cannot be read included.
fn queued_count(page: &PageStore) -> Result<usize> {
    let queue = page.queue()?;
    Ok(queue.items.len() + queue.unreadable.len())
}

/// Whether and how a [`SyncCommand`] sends.
#[derive(Debug, PartialEq, Eq)]
struct Sending {
    dry_run: bool,
    unasked: bool,
    /// Unasked because the setting says so, and no flag.
    by_setting: bool,
}

/// Says that `added` files now wait to be committed.
fn note_shared(settings: &CommentSettings, report: &SyncReport, added: usize) {
    let Some(folder) = report.shared_store.as_deref().filter(|_| added > 0) else {
        return;
    };
    let why = if settings.store_from_repo {
        " (the repository's .jiraiya/settings.json asks for this; `\"comments\": {\"store\": \
         \"private\"}` in ~/.jiraiya/settings.json keeps your comments out of it)"
    } else {
        ""
    };
    safe_eprintln!(
        "{added} new file(s) in {}, to be committed for others to read{why}.",
        crate::utils::terminal::line(folder)
    );
}

/// How [`run_send`] is to send.
struct SendOptions {
    login: String,
    dry_run: bool,
    force: bool,
}

/// `outcomes` as the user reads them.
fn describe(outcomes: &[Outcome]) -> String {
    let mut out = String::new();
    for outcome in outcomes {
        let verdict = match outcome.result {
            Verdict::WouldSend => "send",
            Verdict::WouldComplete => "remove, nothing to send",
            Verdict::Sent => "sent",
            Verdict::Completed => "removed, nothing sent",
            Verdict::Held => "held",
            Verdict::LocalOnly => "local only",
            Verdict::Failed => "failed",
            Verdict::Unknown => "outcome unknown",
        };
        out.push_str(&format!("{}  {verdict}: {}", outcome.id, outcome.action));
        if let Some(id) = &outcome.comment_id {
            out.push_str(&format!(" (comment {id})"));
        }
        out.push('\n');
        if let Some(reason) = &outcome.reason {
            out.push_str(&format!("    {reason}\n"));
        }
        let quoted = |out: &mut String, label: &str, body: &str| {
            out.push_str(&format!("    {label}:\n"));
            for line in body.lines() {
                out.push_str(&format!("    | {line}\n"));
            }
        };
        let done = matches!(outcome.result, Verdict::Sent | Verdict::Completed);
        if let Some(body) = outcome.target.as_deref().filter(|_| !done) {
            quoted(&mut out, "comment", body);
        }
        if let Some(body) = outcome.body.as_deref().filter(|_| !done) {
            quoted(&mut out, "queued", body);
        }
        if let Some(body) = &outcome.body_on_confluence {
            quoted(&mut out, "on Confluence", body);
        }
    }
    out
}

/// Shows what is queued for `page`, asks, and sends what was agreed to.
/// Nothing is sent without a `y` or `--force`.
async fn run_send(
    api: &ConfluenceApi,
    page: &PageStore,
    options: &SendOptions,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<Vec<Outcome>> {
    let who = Sender::of(api, Some(options.login.clone())).await?;
    let planned = plan(api, page, &who).await?;
    for id in page.queue()?.unreadable {
        safe_writeln!(
            writer,
            "{id}  not sent: damaged, or written by a newer jiraiya"
        )?;
    }
    if planned.is_empty() {
        safe_writeln!(writer, "Nothing is queued to send.")?;
        return Ok(planned);
    }
    safe_writeln!(writer, "\n{}", describe(&planned).trim_end())?;
    if options.dry_run {
        safe_writeln!(writer, "Dry run: nothing was sent.")?;
        return Ok(planned);
    }
    let count = |verdict| planned.iter().filter(|o| o.result == verdict).count();
    // A removal is asked about too: the change is gone from the queue after it.
    let question = match (count(Verdict::WouldSend), count(Verdict::WouldComplete)) {
        (0, 0) => None,
        (sends, 0) => Some(format!("Send {sends} change(s)? [y/N] ")),
        (0, removals) => Some(format!(
            "Remove {removals} change(s) with nothing to send from the queue? [y/N] "
        )),
        (sends, removals) => Some(format!(
            "Send {sends} change(s), and remove {removals} with nothing to send? [y/N] "
        )),
    };
    if let Some(question) = question {
        if !options.force && !ask(&question, reader, writer)? {
            return Ok(planned);
        }
    }
    let outcomes = send(api, page, &who, &planned, jiff::Timestamp::now()).await?;
    safe_writeln!(writer, "\n{}", describe(&outcomes).trim_end())?;
    Ok(outcomes)
}

/// Syncs `target` into `store`, and into the repository store `shared`.
async fn run_sync(
    api: &ConfluenceApi,
    target: Target,
    store: &Store,
    shared: Option<&Store>,
) -> Result<SyncReport> {
    if let Some(instance) = &target.instance {
        if !same_site(instance, api.instance_url()) {
            bail!(
                "the document is of a page on {instance}, not {}: pass --instance, or select the \
                 profile for that site",
                api.instance_url()
            );
        }
    }
    let result = sync_page(
        api,
        target.content_type,
        &target.page_id,
        store,
        shared,
        jiff::Timestamp::now(),
    )
    .await;
    api.hint_content_type(result, target.content_type, &target.page_id, BLOG_FLAG_CLI)
        .await
}

impl JsonlSerialize for SyncReport {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        crate::cli::atlassian::format::write_scalar_jsonl(self, out)
    }
}

/// The report as a table of its fields. A list of comments is shown by ID.
fn sync_listing(report: &SyncReport) -> Listing {
    let texts: Vec<String> = report.texts_read.iter().map(u32::to_string).collect();
    let version = report
        .page_version
        .map_or_else(String::new, |v| v.to_string());
    let mut rows = vec![
        ("PAGE", format!("{} ({})", report.title, report.page_id)),
        ("VERSION", version),
        ("COMMENTS", report.comments.to_string()),
        ("NEW", report.new_comments.join(", ")),
        ("EDITED", report.edited_comments.join(", ")),
        ("STATUS CHANGED", report.status_changes.join(", ")),
        ("NO LONGER LISTED", report.no_longer_listed.join(", ")),
        ("LISTED AGAIN", report.listed_again.join(", ")),
        ("NEW PAGE VERSIONS", report.new_page_versions.to_string()),
        ("TEXTS READ", texts.join(", ")),
        ("QUEUED", report.queued.to_string()),
        ("STORE", report.store.clone()),
    ];
    if let Some(shared) = &report.shared_store {
        let added = report.shared_files_added.unwrap_or(0);
        rows.push(("REPOSITORY STORE", shared.clone()));
        rows.push(("FILES ADDED THERE", added.to_string()));
    }
    Listing::new(Table::fields(
        rows.into_iter()
            .map(|(name, value)| (Cell::new(name), Cell::new(value))),
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_queue::{enqueue, Author, Origin, Request};
    use crate::atlassian::confluence_queue::{Action, Attempt, Member, Queued};
    use crate::atlassian::confluence_types::CommentKind;

    fn file(dir: &Path, text: &str) -> String {
        let path = dir.join("page.md");
        std::fs::write(&path, text).unwrap();
        path.display().to_string()
    }

    #[test]
    fn what_is_sent_unasked_takes_the_setting_or_force() {
        let sending = |flags: &[&str], auto: bool, queued: usize| {
            let args = ["sync", "9"].iter().chain(flags);
            SyncCommand::try_parse_from(args)
                .unwrap()
                .sending(auto, queued)
                .map(|s| (s.dry_run, s.unasked, s.by_setting))
        };
        assert_eq!(sending(&[], false, 2), None);
        assert_eq!(sending(&["--send"], false, 2), Some((false, false, false)));
        assert_eq!(
            sending(&["--send", "--force"], false, 2),
            Some((false, true, false))
        );
        assert_eq!(sending(&[], true, 2), Some((false, true, true)));
        assert_eq!(sending(&[], true, 0), None);
        assert_eq!(sending(&["--no-send"], true, 2), None);
        assert_eq!(
            sending(&["--send", "--dry-run"], true, 2),
            Some((true, true, false))
        );
        for flag in ["--send", "--force"] {
            assert!(SyncCommand::try_parse_from(["sync", "9", "--no-send", flag]).is_err());
        }
    }

    #[test]
    fn an_id_is_taken_as_it_is() {
        let target = resolve_target("123", true).unwrap();
        assert_eq!(target.page_id, "123");
        assert_eq!(target.content_type, ConfluenceContentType::BlogPost);
        assert!(target.instance.is_none());
    }

    #[test]
    fn a_file_names_its_page_and_site() {
        let dir = tempfile::tempdir().unwrap();
        let path = file(
            dir.path(),
            "---\ntype: confluence\ninstance: https://a.atlassian.net\npage_id: '9'\n---\n\nText\n",
        );
        let target = resolve_target(&path, false).unwrap();
        assert_eq!(target.page_id, "9");
        assert_eq!(target.content_type, ConfluenceContentType::Page);
        assert_eq!(target.instance.as_deref(), Some("https://a.atlassian.net"));
        let refused = resolve_target(&path, true).unwrap_err().to_string();
        assert!(refused.contains("--blog"), "{refused}");
    }

    #[test]
    fn a_target_that_names_no_page_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        for (text, why) in [
            ("---\ntype: confluence\n---\n", "no `page_id`"),
            (
                "---\ntype: confluence\npage_id: ../x\n---\n",
                "invalid page ID",
            ),
            (
                "---\ntype: jira\ninstance: i\nkey: A-1\nsummary: s\n---\n",
                "Jira",
            ),
            ("no frontmatter", "not a Confluence page document"),
        ] {
            let error = resolve_target(&file(dir.path(), text), false).unwrap_err();
            assert!(format!("{error:#}").contains(why), "{error:#}");
        }
        assert!(resolve_target("nothing-here", false).is_err());
    }

    #[tokio::test]
    async fn a_document_of_another_site_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let target = Target {
            page_id: "9".into(),
            content_type: ConfluenceContentType::Page,
            instance: Some("https://other.atlassian.net".into()),
        };
        let dir = tempfile::tempdir().unwrap();
        let error = run_sync(&api, target, &Store::at(dir.path()), None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("--instance"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn the_table_shows_what_was_found() {
        let report = SyncReport {
            page_id: "9".into(),
            title: "T".into(),
            new_comments: vec!["1".into(), "2".into()],
            ..SyncReport::default()
        };
        let text = sync_listing(&report).table_view();
        assert!(text.contains("T (9)") && text.contains("1, 2"), "{text}");
    }

    /// A site that takes one new comment, and a store with one queued.
    async fn queued_comment() -> (
        wiremock::MockServer,
        ConfluenceApi,
        tempfile::TempDir,
        PageStore,
    ) {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, ResponseTemplate};

        let server = wiremock::MockServer::start().await;
        let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/user/current"))
            .respond_with(ok(serde_json::json!(
                {"accountId": "me", "displayName": "Me", "type": "known"}
            )))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/9/footer-comments"))
            .respond_with(ok(serde_json::json!({"results": []})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/footer-comments"))
            .respond_with(ok(serde_json::json!({"id": "7"})))
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let dir = tempfile::tempdir().unwrap();
        let page = Store::at(dir.path()).page(&server.uri(), "9").unwrap();
        let origin = Origin {
            instance: server.uri(),
            page_id: "9".into(),
            content_type: None,
            author: Author {
                login: Some("basic:u@t.com".into()),
                account_id: None,
            },
        };
        let body_adf = serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "queued words"}]}
        ]});
        enqueue(
            &page,
            &origin,
            Request::Comment { body_adf },
            jiff::Timestamp::now(),
        )
        .unwrap();
        (server, api, dir, page)
    }

    /// Runs a send answered with `answer`; returns what was said and how many
    /// comments were posted.
    async fn sending(answer: &str, dry_run: bool, force: bool) -> (Result<String>, usize, usize) {
        let (server, api, _dir, page) = queued_comment().await;
        let options = SendOptions {
            login: "basic:u@t.com".into(),
            dry_run,
            force,
        };
        let mut reader = std::io::Cursor::new(answer.as_bytes().to_vec());
        let mut out = Vec::new();
        let ran = run_send(&api, &page, &options, &mut reader, &mut out).await;
        let posted = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method.as_str() != "GET")
            .count();
        let said = ran.map(|_| String::from_utf8(out).unwrap());
        (said, posted, page.queue().unwrap().items.len())
    }

    #[tokio::test]
    async fn nothing_is_sent_without_a_yes_or_force() {
        for (answer, dry_run, force, sent) in [
            ("n\n", false, false, 0),
            ("\n", false, false, 0),
            ("y\n", false, false, 1),
            ("", false, true, 1),
            ("y\n", true, false, 0),
            ("", true, true, 0),
        ] {
            let (said, posted, queued) = sending(answer, dry_run, force).await;
            let said = said.unwrap();
            assert_eq!((posted, queued), (sent, 1 - sent), "{answer:?}: {said}");
            assert!(said.contains("queued words"), "{said}");
        }
        // Input that ends without an answer is an error, not a yes.
        let (said, posted, queued) = sending("", false, false).await;
        assert!(said.unwrap_err().to_string().contains("--force"));
        assert_eq!((posted, queued), (0, 1));
    }

    #[tokio::test]
    async fn the_comment_a_change_acts_on_is_shown() {
        let (server, api, _dir, page) = queued_comment().await;
        wiremock::Mock::given(wiremock::matchers::path("/wiki/api/v2/footer-comments/4"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "4", "pageId": "9", "version": {"number": 1, "authorId": "me"},
                "body": {"atlas_doc_format": {"value": r#"{"type":"doc","version":1,"content":
                    [{"type":"paragraph","content":[{"type":"text","text":"the words to go"}]}]}"#}},
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::path(
            "/wiki/api/v2/footer-comments/4/children",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
        )
        .mount(&server)
        .await;
        let item = page.queue().unwrap().items.remove(0);
        page.save_queued(&Queued {
            action: Action::Delete {
                comment_id: "4".into(),
                comment_kind: CommentKind::Footer,
                orphan_replies: false,
                thread: vec![Member {
                    id: "4".into(),
                    version: Some(1),
                    body_adf: Some(serde_json::json!({"type": "doc", "version": 1, "content": [
                        {"type": "paragraph", "content": [
                            {"type": "text", "text": "the words to go"}]}]})),
                }],
            },
            ..item
        })
        .unwrap();
        let options = SendOptions {
            login: "basic:u@t.com".into(),
            dry_run: true,
            force: false,
        };
        let mut out = Vec::new();
        run_send(
            &api,
            &page,
            &options,
            &mut std::io::Cursor::new(Vec::new()),
            &mut out,
        )
        .await
        .unwrap();
        let said = String::from_utf8(out).unwrap();
        assert!(said.contains("the words to go"), "{said}");
    }

    #[tokio::test]
    async fn removing_a_change_with_nothing_to_send_is_asked_about() {
        for (answer, removed) in [("n\n", false), ("y\n", true)] {
            let (server, api, _dir, page) = queued_comment().await;
            let item = page.queue().unwrap().items.remove(0);
            // An earlier send made it, and its answer was lost.
            let comment = serde_json::json!({"results": [{
                "id": "7", "pageId": "9",
                "version": {"number": 1, "authorId": "me"},
                "body": {"atlas_doc_format": {"value":
                    serde_json::to_string(item.action.body().unwrap()).unwrap()}},
            }]});
            server.reset().await;
            for (at, body) in [
                (
                    "/wiki/rest/api/user/current",
                    serde_json::json!({"accountId": "me", "displayName": "Me", "type": "known"}),
                ),
                ("/wiki/api/v2/pages/9/footer-comments", comment),
            ] {
                wiremock::Mock::given(wiremock::matchers::path(at))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                    .mount(&server)
                    .await;
            }
            page.save_queued(&Queued {
                attempt: Some(Attempt {
                    at: "2026-01-01T00:00:00Z".into(),
                    known_ids: std::collections::BTreeSet::new(),
                }),
                ..item
            })
            .unwrap();
            let options = SendOptions {
                login: "basic:u@t.com".into(),
                dry_run: false,
                force: false,
            };
            let mut reader = std::io::Cursor::new(answer.as_bytes().to_vec());
            let mut out = Vec::new();
            run_send(&api, &page, &options, &mut reader, &mut out)
                .await
                .unwrap();
            let said = String::from_utf8(out).unwrap();
            assert!(
                said.contains("Remove 1 change(s) with nothing to send"),
                "{said}"
            );
            assert_eq!(page.queue().unwrap().items.is_empty(), removed, "{said}");
        }
    }
}
