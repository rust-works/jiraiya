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
use crate::atlassian::confluence_send::{approved, plan, send, Approval, Outcome, Sender, Verdict};
use crate::atlassian::confluence_store::{check_page_id, PageStore, Store};
use crate::atlassian::confluence_sync::{sync_page, SyncReport};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::{JfmDocument, JfmFrontmatter};
use crate::cli::atlassian::confluence::queue::{login_of, oauth_login_of};
use crate::cli::atlassian::format::{
    print_listing, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client_from;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{ask, stdin_reader};
use crate::utils::secret::Secret;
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

    /// Sends only the change this approves, without asking, and holds it if it
    /// would now do anything else. Repeat it for each change. Each `approval`
    /// is in the output of --send --dry-run -o json.
    #[arg(long, value_name = "APPROVAL", requires = "send",
          conflicts_with_all = ["dry_run", "force"])]
    pub approved: Vec<Approval>,

    /// Only syncs, when `comments.send` is `auto` and a sync would send.
    #[arg(long, conflicts_with_all = ["send", "dry_run", "force", "approved"])]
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
        // What was approved is all that is sent, whatever the setting.
        let auto = auto && !self.no_send && self.approved.is_empty();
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
        let mut recorded = None;
        remember_account(&api, &store, &login, &mut recorded).await;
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
            approved: self.approved,
        };
        let sent = run_send(&api, &page, &options, &mut stdin_reader(), writer.as_mut()).await;
        // Again, whatever became of it: sending may have refreshed the tokens.
        remember_account(&api, &store, &options.login, &mut recorded).await;
        let outcomes = sent?;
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

/// Records which account the login is, for changes queued offline later.
/// `login` names it where it is not an OAuth login, and `recorded` holds what
/// was last recorded, so that unchanged tokens are not asked about again. A
/// failure is only logged.
async fn remember_account(
    api: &ConfluenceApi,
    store: &Store,
    login: &str,
    recorded: &mut Option<String>,
) {
    if let Err(err) = try_remember_account(api, store, login, recorded).await {
        tracing::debug!(error = %err, "could not record which account synced");
    }
}

/// [`remember_account`]. An OAuth login is named by the tokens the client
/// holds, never by ones read from `settings.json` again, which another login
/// may have written meanwhile. They must be the same before and after the
/// account is asked for, so that it is the account of those tokens.
async fn try_remember_account(
    api: &ConfluenceApi,
    store: &Store,
    login: &str,
    recorded: &mut Option<String>,
) -> Result<()> {
    for _ in 0..3 {
        let before = api.oauth_tokens().await;
        let name = |tokens: &Option<(Option<Secret>, Option<Secret>)>| {
            tokens.as_ref().map_or_else(
                || login.to_string(),
                |(access, refresh)| oauth_login_of(access.as_ref(), refresh.as_ref()),
            )
        };
        if recorded.as_ref() == Some(&name(&before)) {
            return Ok(());
        }
        let account = api.current_account_id().await?;
        let after = api.oauth_tokens().await;
        // Else the request refreshed them: ask again.
        if before == after {
            let login = name(&after);
            store.record_account(api.instance_url(), &login, &account)?;
            *recorded = Some(login);
            return Ok(());
        }
    }
    anyhow::bail!("the tokens kept changing")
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
#[derive(Default)]
struct SendOptions {
    login: String,
    dry_run: bool,
    force: bool,
    /// When there are any, only these are sent, and nothing is asked.
    approved: Vec<Approval>,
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
/// Nothing is sent without a `y`, `--force` or an approval of that change.
async fn run_send(
    api: &ConfluenceApi,
    page: &PageStore,
    options: &SendOptions,
    reader: &mut (dyn BufRead + Send),
    writer: &mut (dyn Write + Send),
) -> Result<Vec<Outcome>> {
    let who = Sender::of(api, Some(options.login.clone())).await?;
    let mut planned = plan(api, page, &who).await?;
    for id in page.queue()?.unreadable {
        safe_writeln!(
            writer,
            "{id}  not sent: damaged, or written by a newer jiraiya"
        )?;
    }
    if !options.approved.is_empty() {
        let listed: Vec<String> = planned.iter().map(|o| o.id.clone()).collect();
        planned = approved(planned, &options.approved);
        let others = listed
            .iter()
            .filter(|id| !planned.iter().any(|o| o.id == **id))
            .count();
        if others > 0 {
            safe_writeln!(
                writer,
                "{others} other queued change(s) were not approved, and are left as they are."
            )?;
        }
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
        let agreed = options.force || !options.approved.is_empty();
        if !agreed && !ask(&question, reader, writer)? {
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
    use crate::atlassian::auth::{AtlassianAuth, AtlassianCredentials};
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
        // An approval is all that is sent, whatever the setting.
        let approval = format!("0123456789ab:{}", "a".repeat(64));
        let given = ["--send", "--approved", &approval, "--approved", &approval];
        assert_eq!(sending(&given, true, 2), Some((false, false, false)));
        for flags in [
            &["--approved", &approval][..],
            &["--send", "--force", "--approved", &approval],
            &["--send", "--dry-run", "--approved", &approval],
            &["--no-send", "--approved", &approval],
            &["--send", "--approved", "0123456789ab"],
        ] {
            let args = ["sync", "9"].iter().chain(flags);
            assert!(SyncCommand::try_parse_from(args).is_err(), "{flags:?}");
        }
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
            ..SendOptions::default()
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
    async fn an_approval_from_the_dry_run_sends_that_change_alone_unasked() {
        let (server, api, _dir, page) = queued_comment().await;
        let run = |dry_run: bool, approved: Vec<Approval>| {
            let options = SendOptions {
                login: "basic:u@t.com".into(),
                dry_run,
                approved,
                ..SendOptions::default()
            };
            let (api, page) = (&api, &page);
            async move {
                let mut out = Vec::new();
                // No answer to read: a question would be an error.
                let mut reader = std::io::Cursor::new(Vec::new());
                let outcomes = run_send(api, page, &options, &mut reader, &mut out)
                    .await
                    .unwrap();
                (outcomes, String::from_utf8(out).unwrap())
            }
        };
        let (planned, _) = run(true, Vec::new()).await;
        // As a program reads it.
        let json = serde_json::to_value(&planned).unwrap();
        let approval: Approval = json[0]["approval"].as_str().unwrap().parse().unwrap();
        let first = page.queue().unwrap().items.remove(0);
        page.save_queued(&Queued {
            id: "ffffffffffff".into(),
            ..first.clone()
        })
        .unwrap();

        let (outcomes, said) = run(false, vec![approval.clone()]).await;
        assert_eq!(outcomes.len(), 1, "{said}");
        assert_eq!(outcomes[0].result, Verdict::Sent, "{said}");
        assert!(said.contains("1 other queued change(s)"), "{said}");
        let left = page.queue().unwrap().items;
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "ffffffffffff");

        // With nothing queued, an approval is still answered.
        page.remove_queued("ffffffffffff").unwrap();
        let (outcomes, said) = run(false, vec![approval]).await;
        assert_eq!(outcomes[0].result, Verdict::Held, "{said}");
        assert!(said.contains("no longer queued"), "{said}");
        let posts = server.received_requests().await.unwrap();
        let posts = posts.iter().filter(|r| r.method.as_str() == "POST");
        assert_eq!(posts.count(), 1);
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
            ..SendOptions::default()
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
                ..SendOptions::default()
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

    #[tokio::test]
    async fn an_oauth_sync_records_the_tokens_the_account_was_asked_with() {
        use crate::atlassian::oauth::{
            now_unix, Endpoints, OAuthCredentials, OAuthRuntime, TokenHome,
        };
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let site = "https://org.atlassian.net";
        std::fs::write(
            &settings,
            serde_json::json!({"env": {
                "ATLASSIAN_INSTANCE_URL": site,
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a1",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r1",
                "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": "shh",
            }})
            .to_string(),
        )
        .unwrap();
        // The request for the account finds the token stale and refreshes it.
        let user = "/ex/confluence/cloud-1/wiki/rest/api/user/current";
        Mock::given(method("GET"))
            .and(path(user))
            .and(header("authorization", "Bearer a1"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(user))
            .and(header("authorization", "Bearer a2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"type": "known", "accountId": "me", "displayName": "Me"}),
            ))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2", "refresh_token": "r2", "expires_in": 3600,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let credentials = AtlassianCredentials {
            instance_url: site.to_string(),
            auth: AtlassianAuth::OAuth(Box::new(OAuthCredentials {
                access_token: Some(Secret::new("a1")),
                refresh_token: Some(Secret::new("r1")),
                expires_at: Some(now_unix() + 3600),
                cloud_id: "cloud-1".to_string(),
                scopes: Vec::new(),
                account_id: None,
                home: TokenHome {
                    settings_path: Some(settings),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: server.uri(),
                        api_base: server.uri(),
                    },
                    env: std::sync::Arc::new(crate::test_support::env::MapEnv::new()),
                },
            })),
        };
        let (client, _) = create_client_from(credentials).unwrap();
        let api = ConfluenceApi::new(client);
        let store = Store::at(dir.path().join("store"));
        let mut recorded = None;
        remember_account(&api, &store, "unused", &mut recorded).await;
        let new = oauth_login_of(Some(&Secret::new("a2")), Some(&Secret::new("r2")));
        assert_eq!(store.account(site, &new).as_deref(), Some("me"));
        let old = oauth_login_of(Some(&Secret::new("a1")), Some(&Secret::new("r1")));
        assert_eq!(store.account(site, &old), None);
        // Unchanged tokens are not asked about again.
        let requests = server.received_requests().await.unwrap().len();
        remember_account(&api, &store, "unused", &mut recorded).await;
        assert_eq!(server.received_requests().await.unwrap().len(), requests);
    }

    /// Standard input that takes `wait` to be answered, and replaces
    /// `settings.json` meanwhile when given a file.
    struct LoginWhileAsked {
        answer: std::io::Cursor<Vec<u8>>,
        login: Option<(std::path::PathBuf, String)>,
        wait: std::time::Duration,
    }

    impl std::io::Read for LoginWhileAsked {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            std::io::Read::read(&mut self.answer, buf)
        }
    }

    impl BufRead for LoginWhileAsked {
        fn fill_buf(&mut self) -> std::io::Result<&[u8]> {
            std::thread::sleep(std::mem::take(&mut self.wait));
            if let Some((path, text)) = self.login.take() {
                std::fs::write(path, text)?;
            }
            self.answer.fill_buf()
        }

        fn consume(&mut self, amount: usize) {
            self.answer.consume(amount);
        }
    }

    /// Sends what Alice queued, her access token expiring `expires_in`
    /// seconds from the start and no longer accepted for a `POST`, and the
    /// question answered after `wait`, with Bob logged in by then if `bob`.
    /// Returns the outcomes and the tokens each `POST` of a comment carried.
    async fn send_as_alice(expires_in: i64, wait: u64, bob: bool) -> (Vec<Outcome>, Vec<String>) {
        use crate::atlassian::oauth::{
            now_unix, Endpoints, OAuthCredentials, OAuthRuntime, TokenHome,
        };
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let site = "https://org.atlassian.net";
        let file = |access: &str, refresh: &str, expires_in: i64| {
            serde_json::json!({"env": {
                "ATLASSIAN_INSTANCE_URL": site,
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": access,
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": refresh,
                "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                "ATLASSIAN_OAUTH_EXPIRES_AT": (now_unix() + expires_in).to_string(),
                "JIRAIYA_OAUTH_CLIENT_ID": "c",
                "JIRAIYA_OAUTH_CLIENT_SECRET": "s",
            }})
            .to_string()
        };
        std::fs::write(&settings, file("a1", "r1", expires_in)).unwrap();
        let wiki = "/ex/confluence/cloud-1/wiki";
        let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
        for (token, who) in [("a1", "alice"), ("a2", "alice"), ("b1", "bob")] {
            Mock::given(method("GET"))
                .and(path(format!("{wiki}/rest/api/user/current")))
                .and(header("authorization", format!("Bearer {token}").as_str()))
                .respond_with(ok(serde_json::json!(
                    {"type": "known", "accountId": who, "displayName": who}
                )))
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path(format!("{wiki}/api/v2/pages/9/footer-comments")))
            .respond_with(ok(serde_json::json!({"results": []})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ok(serde_json::json!(
                {"access_token": "a2", "refresh_token": "r2", "expires_in": 3600}
            )))
            .mount(&server)
            .await;
        for (token, answer) in [
            ("a1", ResponseTemplate::new(401)),
            ("a2", ok(serde_json::json!({"id": "7"}))),
            ("b1", ok(serde_json::json!({"id": "7"}))),
        ] {
            Mock::given(method("POST"))
                .and(path(format!("{wiki}/api/v2/footer-comments")))
                .and(header("authorization", format!("Bearer {token}").as_str()))
                .respond_with(answer)
                .mount(&server)
                .await;
        }
        let credentials = AtlassianCredentials {
            instance_url: site.to_string(),
            auth: AtlassianAuth::OAuth(Box::new(OAuthCredentials {
                access_token: Some(Secret::new("a1")),
                refresh_token: Some(Secret::new("r1")),
                expires_at: Some(now_unix() + expires_in),
                cloud_id: "cloud-1".to_string(),
                scopes: Vec::new(),
                account_id: None,
                home: TokenHome {
                    settings_path: Some(settings.clone()),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: server.uri(),
                        api_base: server.uri(),
                    },
                    env: std::sync::Arc::new(crate::test_support::env::MapEnv::new()),
                },
            })),
        };
        let (client, _) = create_client_from(credentials).unwrap();
        let api = ConfluenceApi::new(client);
        let page = Store::at(dir.path().join("store")).page(site, "9").unwrap();
        let origin = Origin {
            instance: site.into(),
            page_id: "9".into(),
            content_type: None,
            author: Author {
                login: None,
                account_id: Some("alice".into()),
            },
        };
        let body_adf = serde_json::json!({"type": "doc", "version": 1, "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "alice's words"}]}]});
        enqueue(
            &page,
            &origin,
            Request::Comment { body_adf },
            jiff::Timestamp::now(),
        )
        .unwrap();
        let options = SendOptions {
            login: "oauth:x".into(),
            dry_run: false,
            force: false,
            ..SendOptions::default()
        };
        let mut reader = LoginWhileAsked {
            answer: std::io::Cursor::new(b"y\n".to_vec()),
            login: bob.then(|| (settings, file("b1", "rb", 3600))),
            wait: std::time::Duration::from_secs(wait),
        };
        let outcomes = run_send(&api, &page, &options, &mut reader, &mut Vec::new())
            .await
            .unwrap();
        for kept in page.queue().unwrap().items {
            assert!(kept.attempt.is_none(), "{kept:?}");
        }
        let posted = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() != "/oauth/token")
            .map(|r| r.headers["authorization"].to_str().unwrap().to_string())
            .collect();
        (outcomes, posted)
    }

    #[tokio::test]
    async fn a_post_refused_after_another_login_is_not_resent_as_them() {
        let (outcomes, posted) = send_as_alice(3600, 0, true).await;
        assert_eq!(outcomes[0].result, Verdict::Failed, "{outcomes:?}");
        assert_eq!(posted, ["Bearer a1"], "{outcomes:?}");
    }

    #[tokio::test]
    async fn a_token_expiring_at_the_question_is_not_replaced_by_anothers() {
        // Not yet within the margin when the sender is checked, and within it
        // once the question is answered, so the next request adopts what
        // `settings.json` holds by then.
        let (outcomes, posted) = send_as_alice(65, 6, true).await;
        assert_eq!(outcomes[0].result, Verdict::Failed, "{outcomes:?}");
        assert!(posted.is_empty(), "{posted:?}");
    }

    #[tokio::test]
    async fn a_token_refreshed_while_sending_is_used_once_seen_to_be_the_senders() {
        let (outcomes, posted) = send_as_alice(3600, 0, false).await;
        assert_eq!(outcomes[0].result, Verdict::Sent, "{outcomes:?}");
        assert_eq!(posted, ["Bearer a1", "Bearer a2"], "{outcomes:?}");
    }
}
