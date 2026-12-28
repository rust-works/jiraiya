//! `confluence comment queue`: comment changes made offline, sent later by
//! `confluence sync --send`. Nothing here sends a request.

use std::io::Write;
use std::path::Path;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64;
use base64::Engine as _;
use clap::{Parser, Subcommand};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::auth::{self, AtlassianAuth, AtlassianCredentials};
use crate::atlassian::comment_body::render_comment_body_jfm;
use crate::atlassian::confluence_media::CommentWrite;
use crate::atlassian::confluence_queue::{
    all_queued, drop_queued, enqueue, post_as_new, set_local_only, Author, Origin, Queue, Queued,
    Request,
};
use crate::atlassian::confluence_store::{check_page_id, PageStore, Store};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::convert::markdown_to_adf;
use crate::atlassian::document::{markdown_body, JfmDocument, JfmFrontmatter};
use crate::atlassian::media_embed::has_embeddable_images;
use crate::atlassian::oauth::store::tokens_digest;
use crate::cli::atlassian::confluence::comment::{parse_comment_over, CommentInput};
use crate::cli::atlassian::confluence::stored::resolve_instance;
use crate::cli::atlassian::format::{
    write_listing, Cell, ContentFormat, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{input_name, read_input};
use crate::cli::atlassian::pasted_url;
use crate::utils::secret::Secret;
use crate::utils::terminal::safe_writeln;

/// How the credentials in use are named where the account they last synced as
/// is kept. A token alone names nobody: an OAuth login or a personal access
/// token is named by a digest of it, so that no other login of the site can be
/// taken for it.
pub(crate) fn login_of(credentials: &AtlassianCredentials) -> String {
    match &credentials.auth {
        AtlassianAuth::Basic { email, .. } => format!("basic:{}", email.trim().to_lowercase()),
        AtlassianAuth::OAuth(oauth) => {
            oauth_login_of(oauth.access_token.as_ref(), oauth.refresh_token.as_ref())
        }
        AtlassianAuth::Bearer { token } => format!(
            "pat:{}",
            BASE64.encode(&Sha256::digest(token.expose_secret().as_bytes())[..12])
        ),
    }
}

/// [`login_of`] for an OAuth login holding these tokens. Both count: the two
/// can be supplied from different places, and requests are made with the
/// access token.
pub(crate) fn oauth_login_of(access: Option<&Secret>, refresh: Option<&Secret>) -> String {
    format!("oauth:{}", tokens_digest(access, refresh))
}

/// Queues comment changes offline, to send later.
#[derive(Parser)]
pub struct QueueCommand {
    /// The queue subcommand to execute.
    #[command(subcommand)]
    pub command: QueueSubcommands,
}

/// Queue subcommands.
#[derive(Subcommand)]
pub enum QueueSubcommands {
    /// Queues a new footer comment.
    Add(AddCommand),
    /// Queues a new inline comment.
    ///
    /// The selection is checked now, against the file when PAGE is one, else
    /// against the page text the last sync stored: it must be text of one
    /// block that is not code. When sending, it is found again on the page as
    /// it is then, and held if its place is unclear, or if it is not on the
    /// page yet.
    AddInline(AddInlineCommand),
    /// Queues a reply to a stored comment.
    Reply(ReplyCommand),
    /// Queues a new body for a stored comment.
    ///
    /// The body is written against the version the store holds. If the comment
    /// is edited on Confluence before this is sent, it is held.
    Edit(EditCommand),
    /// Queues resolving a stored inline comment.
    Resolve(TargetCommand),
    /// Queues reopening a stored inline comment.
    Reopen(TargetCommand),
    /// Queues deleting a stored comment.
    Delete(DeleteCommand),
    /// Lists what is queued.
    List(ListCommand),
    /// Removes a queued change, which is then never sent.
    Drop(ItemCommand),
    /// Marks a queued change as never to be sent, keeping it.
    KeepLocal(KeepLocalCommand),
    /// Makes a held change into a new comment to send.
    ///
    /// For a reply or edit whose comment is no longer on Confluence, it
    /// becomes a new footer comment, or an inline one with --anchor-text. For
    /// a new comment or reply held because an earlier send may have made it,
    /// it is sent again; check Confluence first, as that can make it twice.
    PostAsNew(PostAsNewCommand),
}

/// The page a queue command is for.
#[derive(Parser)]
pub struct PageArg {
    /// A JFM file of the page, a page ID or a page's URL. A file named only
    /// with digits is taken for an ID: write `./123`.
    #[arg(value_name = "PAGE", value_parser = pasted_url::content_id)]
    pub page: String,
}

/// A comment body read from a file.
#[derive(Parser)]
pub struct BodyArgs {
    /// Input file (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format.
    #[arg(long, value_enum, default_value_t = ContentFormat::Jfm)]
    pub format: ContentFormat,

    /// Queues a body holding media whose attachment Confluence cannot find
    /// (`id=UNKNOWN_MEDIA_ID`), which is refused without it.
    #[arg(long)]
    pub unlink_media: bool,
}

/// Arguments of `queue add`.
#[derive(Parser)]
pub struct AddCommand {
    #[command(flatten)]
    page: PageArg,
    /// The ID is a blog post's. A file or a synced page says for itself.
    #[arg(long)]
    pub blog: bool,
    #[command(flatten)]
    body: BodyArgs,
}

/// Arguments of `queue add-inline`.
#[derive(Parser)]
pub struct AddInlineCommand {
    #[command(flatten)]
    page: PageArg,
    /// The ID is a blog post's. A file or a synced page says for itself.
    #[arg(long)]
    pub blog: bool,
    #[command(flatten)]
    body: BodyArgs,
    /// Exact text on one line that the comment should anchor to.
    #[arg(long)]
    pub anchor_text: String,
    /// 1-based occurrence to anchor to when `--anchor-text` appears more than
    /// once, not counting code blocks.
    #[arg(long)]
    pub match_index: Option<usize>,
}

/// Arguments of `queue reply`.
#[derive(Parser)]
pub struct ReplyCommand {
    #[command(flatten)]
    page: PageArg,
    /// ID of the comment to reply to.
    pub comment_id: String,
    #[command(flatten)]
    body: BodyArgs,
}

/// Arguments of `queue edit`.
#[derive(Parser)]
pub struct EditCommand {
    #[command(flatten)]
    page: PageArg,
    /// ID of the comment to edit.
    pub comment_id: String,
    #[command(flatten)]
    body: BodyArgs,
}

/// Arguments of `queue resolve` and `queue reopen`.
#[derive(Parser)]
pub struct TargetCommand {
    #[command(flatten)]
    page: PageArg,
    /// ID of the inline comment that starts the thread.
    pub comment_id: String,
}

/// Arguments of `queue delete`.
#[derive(Parser)]
pub struct DeleteCommand {
    #[command(flatten)]
    page: PageArg,
    /// ID of the comment to delete.
    pub comment_id: String,
    /// Deletes it even though it has replies, which Confluence keeps, outside
    /// the thread.
    #[arg(long)]
    pub orphan_replies: bool,
}

/// Arguments of `queue list`.
#[derive(Parser)]
pub struct ListCommand {
    /// The page to list; every page's queue when omitted.
    #[arg(value_name = "PAGE", value_parser = pasted_url::content_id)]
    pub page: Option<String>,
    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

/// Arguments of `queue drop`.
#[derive(Parser)]
pub struct ItemCommand {
    #[command(flatten)]
    page: PageArg,
    /// The queue ID, from `queue list`.
    pub queue_id: String,
}

/// Arguments of `queue keep-local`.
#[derive(Parser)]
pub struct KeepLocalCommand {
    #[command(flatten)]
    item: ItemCommand,
    /// Clears the mark, so the change is sent again.
    #[arg(long)]
    pub undo: bool,
}

/// Arguments of `queue post-as-new`.
#[derive(Parser)]
pub struct PostAsNewCommand {
    #[command(flatten)]
    item: ItemCommand,
    /// Makes it an inline comment on this text of the page as last synced.
    #[arg(long)]
    pub anchor_text: Option<String>,
    /// 1-based occurrence of `--anchor-text`.
    #[arg(long, requires = "anchor_text")]
    pub match_index: Option<usize>,
}

/// What queuing takes from the configuration, none of it from the site.
struct Config {
    /// `--instance`.
    selected: Option<String>,
    /// The instance requests would go to.
    configured: Option<String>,
    /// The login in use, or why it cannot be told. Called only to queue, so
    /// that nothing else loads credentials.
    login: Box<dyn Fn() -> std::result::Result<Login, String>>,
}

/// The login in use, as queuing sees it offline.
#[derive(Debug, Clone, Default)]
struct Login {
    /// As [`login_of`] names it.
    name: String,
    /// The account ID saved with an OAuth login's tokens, if it has one.
    account_id: Option<String>,
}

impl Login {
    fn of(credentials: &AtlassianCredentials) -> Self {
        Self {
            name: login_of(credentials),
            account_id: match &credentials.auth {
                AtlassianAuth::OAuth(oauth) => oauth.account_id.clone(),
                _ => None,
            },
        }
    }
}

impl Config {
    fn load() -> Self {
        Self {
            selected: std::env::var(auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV).ok(),
            configured: auth::status()
                .scopes
                .into_iter()
                .next()
                .and_then(|scope| scope.instance_url),
            login: Box::new(|| {
                auth::load_credentials()
                    .map(|credentials| Login::of(&credentials))
                    .map_err(|err| format!("{err:#}"))
            }),
        }
    }
}

/// The page a PAGE argument names.
struct Page {
    instance: String,
    page_id: String,
    content_type: Option<ConfluenceContentType>,
    /// The document, when PAGE is a file.
    document: Option<Box<AdfDocument>>,
}

impl Page {
    /// Reads `target`. A file says which site it is of; an ID is of the
    /// configured one.
    fn resolve(
        target: &str,
        selected: Option<&str>,
        configured: impl FnOnce() -> Option<String>,
    ) -> Result<Self> {
        if check_page_id(target).is_ok() {
            return Ok(Self {
                instance: resolve_instance(None, selected, configured)?,
                page_id: target.to_string(),
                content_type: None,
                document: None,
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
        let file = Some(frontmatter.instance.clone()).filter(|i| !i.is_empty());
        let doc = markdown_to_adf(&markdown_body(&text)?)
            .with_context(|| format!("Failed to read {target} as JFM"))?;
        Ok(Self {
            instance: resolve_instance(file, selected, configured)?,
            page_id: frontmatter.page_id,
            content_type: Some(frontmatter.content_type),
            document: Some(Box::new(doc)),
        })
    }

    /// [`Self::resolve`] with what `config` says is configured.
    fn of(target: &str, config: &Config) -> Result<Self> {
        let page = Self::resolve(target, config.selected.as_deref(), || {
            config.configured.clone()
        })?;
        crate::atlassian::pasted_url::check_pasted_urls(&page.instance)?;
        Ok(page)
    }

    fn store(&self, store: &Store) -> Result<PageStore> {
        store.page(&self.instance, &self.page_id)
    }
}

/// Reads and checks a comment body as `comment add` does, without any
/// request. `stored` is the body being replaced.
fn read_body(body: &BodyArgs, write: CommentWrite<'_>, stored: Option<&Value>) -> Result<Value> {
    let text = read_input(body.file.as_deref())?;
    if matches!(body.format, ContentFormat::Jfm) && has_embeddable_images(&text, false) {
        bail!(
            "a queued comment cannot embed images, which would have to be uploaded: post it with \
             `confluence comment` while online"
        );
    }
    let input = CommentInput {
        file: body.file.as_deref(),
        format: body.format.clone(),
        write,
        unlink_media: body.unlink_media,
    };
    let adf: ValidatedAdfDocument =
        parse_comment_over(&text, input, &AttachmentRefs::of_stored(stored))
            .with_context(|| format!("in {}", input_name(body.file.as_deref())))?;
    serde_json::to_value(&adf).context("failed to encode the comment body")
}

/// The kind and latest body the store holds of comment `id`.
fn stored_comment(store: &PageStore, id: &str) -> Result<(CommentKind, Option<Value>)> {
    let state = store.read()?;
    let held = state.comments.get(id);
    let kind = held
        .and_then(|held| held.fact.as_ref())
        .map(|fact| fact.comment_kind)
        .with_context(|| {
            format!("the store holds no comment {id} on this page: run `confluence sync` first")
        })?;
    let body = held
        .and_then(|held| held.versions.values().next_back())
        .and_then(|text| text.body_adf.clone());
    Ok((kind, body))
}

/// Queues `request` for `page` and says so.
fn queue(
    store: &Store,
    page: &Page,
    blog: bool,
    author: Author,
    request: Request,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let origin = Origin {
        instance: page.instance.clone(),
        page_id: page.page_id.clone(),
        content_type: page
            .content_type
            .or_else(|| blog.then_some(ConfluenceContentType::BlogPost)),
        author,
    };
    let item = enqueue(
        &page.store(store)?,
        &origin,
        request,
        jiff::Timestamp::now(),
    )?;
    safe_writeln!(
        writer,
        "Queued {} as {}. Nothing was sent; send it with `jiraiya confluence sync {} --send`.",
        item.action.describe(),
        item.id,
        page.page_id
    )?;
    Ok(())
}

/// Who is queuing for the site at `instance`: the configured login, and the
/// account saved with it, else the one it last synced as.
fn author(store: &Store, instance: &str, config: &Config) -> Result<Author> {
    let unknown = |why: String| {
        anyhow::anyhow!(
            "cannot tell who is queuing this, and only its author may send it, so nothing was \
             queued: {why}"
        )
    };
    let login = (config.login)().map_err(unknown)?;
    let Login {
        name: login,
        account_id: saved,
    } = login;
    let account_id = saved.or_else(|| store.account(instance, &login));
    // An email names a person by itself; anything else needs the account.
    if login.starts_with("basic:") {
        return Ok(Author {
            login: Some(login),
            account_id,
        });
    }
    if account_id.is_none() {
        return Err(unknown(
            "no account is saved for this login, and it has not synced the site with these \
             tokens: run `jiraiya confluence sync` while online, then queue again (a new \
             `jiraiya login` saves the account)"
                .to_string(),
        ));
    }
    Ok(Author {
        login: None,
        account_id,
    })
}

impl QueueCommand {
    /// Executes the queue command.
    pub fn execute(self) -> Result<()> {
        run(
            self.command,
            &Store::private()?,
            &Config::load(),
            &mut std::io::stdout(),
        )
    }
}

/// Carries out `command` on `store`.
fn run(
    command: QueueSubcommands,
    store: &Store,
    config: &Config,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    match command {
        QueueSubcommands::Add(cmd) => {
            let page = Page::of(&cmd.page.page, config)?;
            let content_type = ConfluenceContentType::from_blog_flag(cmd.blog);
            let write = CommentWrite::Add(content_type, &page.page_id);
            let body_adf = read_body(&cmd.body, write, None)?;
            let author = author(store, &page.instance, config)?;
            let request = Request::Comment { body_adf };
            queue(store, &page, cmd.blog, author, request, writer)
        }
        QueueSubcommands::AddInline(cmd) => {
            let mut page = Page::of(&cmd.page.page, config)?;
            let content_type = ConfluenceContentType::from_blog_flag(cmd.blog);
            let write = CommentWrite::Add(content_type, &page.page_id);
            let body_adf = read_body(&cmd.body, write, None)?;
            let author = author(store, &page.instance, config)?;
            let request = Request::InlineComment {
                body_adf,
                selection: cmd.anchor_text,
                match_index: cmd.match_index,
                file: page.document.take(),
            };
            queue(store, &page, cmd.blog, author, request, writer)
        }
        QueueSubcommands::Reply(cmd) => {
            let page = Page::of(&cmd.page.page, config)?;
            let (kind, _) = stored_comment(&page.store(store)?, &cmd.comment_id)?;
            let write = CommentWrite::Reply(kind, &cmd.comment_id);
            let body_adf = read_body(&cmd.body, write, None)?;
            let author = author(store, &page.instance, config)?;
            let request = Request::Reply {
                to: cmd.comment_id,
                body_adf,
            };
            queue(store, &page, false, author, request, writer)
        }
        QueueSubcommands::Edit(cmd) => {
            let page = Page::of(&cmd.page.page, config)?;
            let (kind, stored) = stored_comment(&page.store(store)?, &cmd.comment_id)?;
            let write = CommentWrite::Edit(kind, &cmd.comment_id);
            let body_adf = read_body(&cmd.body, write, stored.as_ref())?;
            let author = author(store, &page.instance, config)?;
            let request = Request::Edit {
                comment_id: cmd.comment_id,
                body_adf,
            };
            queue(store, &page, false, author, request, writer)
        }
        QueueSubcommands::Resolve(cmd) => status(store, config, cmd, true, writer),
        QueueSubcommands::Reopen(cmd) => status(store, config, cmd, false, writer),
        QueueSubcommands::Delete(cmd) => {
            let page = Page::of(&cmd.page.page, config)?;
            let author = author(store, &page.instance, config)?;
            let request = Request::Delete {
                comment_id: cmd.comment_id,
                orphan_replies: cmd.orphan_replies,
            };
            queue(store, &page, false, author, request, writer)
        }
        QueueSubcommands::List(cmd) => {
            let queued = match &cmd.page {
                Some(target) => Page::of(target, config)?.store(store)?.queue()?,
                None => all_queued(store.root())?,
            };
            list(&queued, &cmd.output, writer)
        }
        QueueSubcommands::Drop(cmd) => {
            let page = Page::of(&cmd.page.page, config)?;
            drop_queued(&page.store(store)?, &cmd.queue_id)?;
            safe_writeln!(writer, "Dropped {}.", cmd.queue_id)?;
            Ok(())
        }
        QueueSubcommands::KeepLocal(cmd) => {
            let page = Page::of(&cmd.item.page.page, config)?;
            let item = set_local_only(&page.store(store)?, &cmd.item.queue_id, !cmd.undo)?;
            let now = if item.local_only {
                "is kept local, and is never sent"
            } else {
                "will be sent by the next send"
            };
            safe_writeln!(writer, "{} {now}.", item.id)?;
            Ok(())
        }
        QueueSubcommands::PostAsNew(cmd) => {
            let page = Page::of(&cmd.item.page.page, config)?;
            let selection = cmd
                .anchor_text
                .as_deref()
                .map(|text| (text, cmd.match_index));
            let item = post_as_new(&page.store(store)?, &cmd.item.queue_id, selection)?;
            safe_writeln!(
                writer,
                "{} is now a {}; send it with `jiraiya confluence sync {} --send`.",
                item.id,
                item.action.describe(),
                page.page_id
            )?;
            Ok(())
        }
    }
}

/// Queues resolving or reopening.
fn status(
    store: &Store,
    config: &Config,
    cmd: TargetCommand,
    resolved: bool,
    writer: &mut (dyn Write + Send),
) -> Result<()> {
    let page = Page::of(&cmd.page.page, config)?;
    let author = author(store, &page.instance, config)?;
    let request = Request::Resolve {
        comment_id: cmd.comment_id,
        resolved,
    };
    queue(store, &page, false, author, request, writer)
}

/// One queued change as `queue list` shows it.
#[derive(Debug, Serialize)]
struct Entry {
    id: String,
    instance: String,
    page_id: String,
    queued_at: String,
    action: String,
    /// `waiting`, `local_only`, `held`, `unconfirmed` or `unreadable`.
    state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    body: Option<String>,
}

impl Entry {
    fn of(item: &Queued) -> Self {
        let state = if item.local_only {
            "local_only"
        } else if item.attempt.is_some() {
            "unconfirmed"
        } else if item.held.is_some() {
            "held"
        } else {
            "waiting"
        };
        Self {
            id: item.id.clone(),
            instance: item.instance.clone(),
            page_id: item.page_id.clone(),
            queued_at: item.queued_at.clone(),
            action: item.action.describe(),
            state,
            reason: item.held.clone(),
            body: render_comment_body_jfm(item.action.body()).ok().flatten(),
        }
    }
}

/// Prints `queued`.
fn list(queued: &Queue, output: &OutputFormat, writer: &mut (dyn Write + Send)) -> Result<()> {
    let mut entries: Vec<Entry> = queued.items.iter().map(Entry::of).collect();
    entries.extend(queued.unreadable.iter().map(|id| Entry {
        id: id.clone(),
        instance: String::new(),
        page_id: String::new(),
        queued_at: String::new(),
        action: String::new(),
        state: "unreadable",
        reason: Some("damaged, or written by a newer jiraiya; it is not sent".to_string()),
        body: None,
    }));
    write_listing(&entries, output, writer, || {
        let columns = ["ID", "PAGE", "STATE", "ACTION", "BODY", "REASON"];
        let rows = entries.iter().map(|entry| {
            vec![
                Cell::new(&entry.id),
                Cell::new(&entry.page_id),
                Cell::new(entry.state),
                Cell::new(&entry.action),
                Cell::new(entry.body.clone().unwrap_or_default()),
                Cell::new(entry.reason.clone().unwrap_or_default()),
            ]
        });
        Listing::new(Table::new(columns).rows(rows))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://a.atlassian.net";

    fn command(args: &[&str]) -> QueueSubcommands {
        QueueCommand::parse_from(std::iter::once("queue").chain(args.iter().copied())).command
    }

    fn run_in(store: &Store, args: &[&str]) -> Result<String> {
        let mut out = Vec::new();
        let config = Config {
            selected: None,
            configured: Some(SITE.to_string()),
            login: Box::new(|| {
                Ok(Login {
                    name: "basic:me@x.org".to_string(),
                    account_id: None,
                })
            }),
        };
        run(command(args), store, &config, &mut out)?;
        Ok(String::from_utf8(out).unwrap())
    }

    #[test]
    fn a_comment_is_queued_listed_kept_and_dropped_offline() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path().join("store"));
        let page = dir.path().join("page.md");
        std::fs::write(
            &page,
            format!("---\ntype: confluence\ninstance: {SITE}\npage_id: '9'\ntitle: T\nspace_key: S\n---\n\nSome words here\n"),
        )
        .unwrap();
        let body = dir.path().join("body.md");
        std::fs::write(&body, "Hello **there**\n").unwrap();
        let (page, body) = (page.to_str().unwrap(), body.to_str().unwrap());

        let said = run_in(&store, &["add", page, body]).unwrap();
        assert!(said.contains("Nothing was sent"), "{said}");
        run_in(
            &store,
            &["add-inline", page, body, "--anchor-text", "words"],
        )
        .unwrap();

        let listed = run_in(&store, &["list", "-o", "json"]).unwrap();
        let listed: Vec<Value> = serde_json::from_str(&listed).unwrap();
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0]["state"], "waiting");
        assert_eq!(listed[0]["body"], "Hello **there**");
        let id = listed[0]["id"].as_str().unwrap();

        run_in(&store, &["keep-local", page, id]).unwrap();
        let table = run_in(&store, &["list", page]).unwrap();
        assert!(table.contains("local_only"), "{table}");
        run_in(&store, &["keep-local", page, id, "--undo"]).unwrap();
        run_in(&store, &["drop", page, id]).unwrap();
        assert!(run_in(&store, &["drop", page, id]).is_err());
    }

    #[test]
    fn nothing_is_queued_without_knowing_who_queues_it() {
        let dir = tempfile::tempdir().unwrap();
        let config = Config {
            selected: None,
            configured: None,
            login: Box::new(|| Err("no credentials".into())),
        };
        let error = author(&Store::at(dir.path()), SITE, &config).unwrap_err();
        assert!(error.to_string().contains("no credentials"), "{error}");
    }

    #[test]
    fn an_oauth_login_queues_only_once_its_account_is_known() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let config = Config {
            selected: None,
            configured: None,
            login: Box::new(|| {
                Ok(Login {
                    name: "oauth:abc".to_string(),
                    account_id: None,
                })
            }),
        };
        let error = author(&store, SITE, &config).unwrap_err().to_string();
        assert!(error.contains("confluence sync"), "{error}");

        store.record_account(SITE, "oauth:abc", "me").unwrap();
        let known = author(&store, SITE, &config).unwrap();
        assert_eq!((known.login, known.account_id), (None, Some("me".into())));
    }

    #[test]
    fn an_account_saved_with_the_login_is_used_with_nothing_synced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        // One a sync recorded under this name does not override it.
        store.record_account(SITE, "oauth:abc", "stale").unwrap();
        let config = Config {
            selected: None,
            configured: None,
            login: Box::new(|| {
                Ok(Login {
                    name: "oauth:abc".to_string(),
                    account_id: Some("me".to_string()),
                })
            }),
        };
        let known = author(&store, SITE, &config).unwrap();
        assert_eq!((known.login, known.account_id), (None, Some("me".into())));
    }

    #[test]
    fn an_oauth_login_is_named_by_both_of_its_tokens() {
        let (a, b, r) = (Secret::new("a"), Secret::new("b"), Secret::new("r"));
        assert_ne!(
            oauth_login_of(Some(&a), Some(&r)),
            oauth_login_of(Some(&b), Some(&r))
        );
    }

    #[test]
    fn listing_and_dropping_load_no_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let page = store.page(SITE, "9").unwrap();
        let origin = Origin {
            instance: SITE.into(),
            page_id: "9".into(),
            content_type: None,
            author: Author::default(),
        };
        let body_adf = serde_json::json!({"type": "doc", "version": 1, "content": []});
        let id = enqueue(
            &page,
            &origin,
            Request::Comment { body_adf },
            jiff::Timestamp::now(),
        )
        .unwrap()
        .id;
        let config = Config {
            selected: None,
            configured: Some(SITE.to_string()),
            login: Box::new(|| panic!("credentials were loaded")),
        };
        for args in [
            vec!["list", "9"],
            vec!["keep-local", "9", &id],
            vec!["drop", "9", &id],
        ] {
            run(command(&args), &store, &config, &mut Vec::new()).unwrap();
        }
        assert!(page.queue().unwrap().items.is_empty());
    }

    #[test]
    fn a_change_to_a_comment_not_stored_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let page = Page {
            instance: SITE.into(),
            page_id: "9".into(),
            content_type: None,
            document: None,
        };
        let error = stored_comment(&page.store(&store).unwrap(), "1").unwrap_err();
        assert!(error.to_string().contains("sync"), "{error}");
    }

    #[test]
    fn an_id_is_of_the_configured_site_and_a_file_of_its_own() {
        let configured = || Some(SITE.to_string());
        assert_eq!(Page::resolve("9", None, configured).unwrap().instance, SITE);
        assert!(Page::resolve("9", None, || None).is_err());
        assert!(Page::resolve("nothing", None, configured).is_err());
    }
}
