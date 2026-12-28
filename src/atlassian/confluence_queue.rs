//! The queue of comment changes made offline and not yet sent
//! ([ADR-0014](../../docs/adrs/adr-0014.md)).
//!
//! ```text
//! <root>/<site>/<page ID>/queue/<queue ID>.json   one queued change
//! <root>/<site>/<page ID>.queue.lock              held while the queue changes or is sent
//! <root>/<site>/accounts.json                     the account each login last synced as
//! ```
//!
//! Unlike a fact, a queued change is mutable and is removed once it is done,
//! and it is only ever kept in the private store. Queuing reads nothing but the
//! store: what a change was written against is kept with it, so that sending
//! can tell what has happened since (`confluence_send`).

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::confluence_store::{CommentState, PageState, PageStore};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::inline_comment::{
    code_block_contains, context_at, count_occurrences, match_starts, page_reading, Selectable,
};
use crate::utils::fs::{ensure_dir_0700, write_atomic_0600, FileLock};

/// The format every queued change names. One of another format is neither sent
/// nor removed, except by its ID.
pub const QUEUE_FORMAT: u32 = 1;

/// The largest file read as a queued change.
const MAX_ITEM_BYTES: u64 = 32 * 1024 * 1024;

/// Who queued a change: only the same account sends it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Author {
    /// The login configured when it was queued, when the login itself names a
    /// person: `basic:me@x.org`. An OAuth login does not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub login: Option<String>,
    /// The Atlassian account ID, once known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
}

/// A send that was started and whose outcome is not known.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Attempt {
    /// When the first one was started.
    pub at: String,
    /// The comments that cannot be the one it made: those held when it was
    /// queued, those listed before it was first sent, and those other queued
    /// changes made since.
    pub known_ids: BTreeSet<String>,
}

/// A comment as a queued change was written against it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Member {
    /// Comment ID.
    pub id: String,
    /// Its version then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<u32>,
    /// Its body then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body_adf: Option<Value>,
}

/// Where a queued inline comment is to go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Selection {
    /// The words selected.
    pub quote: String,
    /// The text before them.
    #[serde(default)]
    pub before: String,
    /// The text after them.
    #[serde(default)]
    pub after: String,
    /// Whether they were selected in a file, which may hold text not yet on
    /// Confluence.
    pub from_file: bool,
    /// The text they were selected in, as ADF.
    pub text_adf: Value,
    /// Which occurrence of them in it, from 0, as Confluence counts.
    pub occurrence: usize,
}

/// What a queued change does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Action {
    /// A new footer comment.
    Comment {
        /// The body as ADF.
        body_adf: Value,
    },
    /// A new inline comment.
    InlineComment {
        /// The body as ADF.
        body_adf: Value,
        /// Where it goes.
        selection: Selection,
    },
    /// A reply.
    Reply {
        /// The comment replied to.
        to: String,
        /// Its kind.
        comment_kind: CommentKind,
        /// The first comment of its thread.
        root: String,
        /// The body as ADF.
        body_adf: Value,
    },
    /// A new body for a comment.
    Edit {
        /// Its kind.
        comment_kind: CommentKind,
        /// The body as ADF.
        body_adf: Value,
        /// The comment as the new body was written from.
        base: Member,
    },
    /// Resolving or reopening an inline comment.
    Resolve {
        /// The comment.
        comment_id: String,
        /// `true` to resolve it, `false` to reopen it.
        resolved: bool,
        /// Its status when this was queued.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_status: Option<String>,
        /// The comment and its replies then.
        thread: Vec<Member>,
    },
    /// Deleting a comment.
    Delete {
        /// The comment.
        comment_id: String,
        /// Its kind.
        comment_kind: CommentKind,
        /// Whether it may be deleted although it has replies.
        orphan_replies: bool,
        /// The comment and its replies when this was queued.
        thread: Vec<Member>,
    },
}

impl Action {
    /// What it does, such as `reply to comment 12`.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Comment { .. } => "new comment".to_string(),
            Self::InlineComment { selection, .. } => {
                format!("new inline comment on {:?}", selection.quote)
            }
            Self::Reply { to, .. } => format!("reply to comment {to}"),
            Self::Edit { base, .. } => format!("edit of comment {}", base.id),
            Self::Resolve {
                comment_id,
                resolved,
                ..
            } => {
                let verb = if *resolved { "resolve" } else { "reopen" };
                format!("{verb} comment {comment_id}")
            }
            Self::Delete { comment_id, .. } => format!("delete comment {comment_id}"),
        }
    }

    /// The body it sends, if it sends one.
    #[must_use]
    pub fn body(&self) -> Option<&Value> {
        match self {
            Self::Comment { body_adf }
            | Self::InlineComment { body_adf, .. }
            | Self::Reply { body_adf, .. }
            | Self::Edit { body_adf, .. } => Some(body_adf),
            Self::Resolve { .. } | Self::Delete { .. } => None,
        }
    }
}

/// One queued change.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Queued {
    /// [`QUEUE_FORMAT`].
    pub format: u32,
    /// Its ID, which `queue drop` and the like take.
    pub id: String,
    /// When it was queued.
    pub queued_at: String,
    /// The site.
    pub instance: String,
    /// Page or blog post ID.
    pub page_id: String,
    /// Which of the two.
    pub content_type: ConfluenceContentType,
    /// Who queued it.
    #[serde(default)]
    pub author: Author,
    /// Kept in the store only, and never sent.
    #[serde(default)]
    pub local_only: bool,
    /// The comments held when it was queued.
    #[serde(default)]
    pub known_ids: BTreeSet<String>,
    /// A send whose outcome is unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attempt: Option<Attempt>,
    /// Why the last send held it back.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
    /// What it does.
    pub action: Action,
}

/// The queued changes of one page.
#[derive(Debug, Default)]
pub struct Queue {
    /// Those that can be read, oldest first.
    pub items: Vec<Queued>,
    /// The IDs of files that cannot: damaged, or written by a newer jiraiya.
    pub unreadable: Vec<String>,
}

/// Whether `id` has the shape of a queue ID, and so can name a file.
pub(crate) fn is_queue_id(id: &str) -> bool {
    id.len() == 12 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

impl PageStore {
    fn queue_dir(&self) -> Result<PathBuf> {
        if self.is_shared() {
            bail!("a repository store holds no queue");
        }
        self.folder("queue")
    }

    fn queue_file(&self, id: &str) -> Result<PathBuf> {
        if !is_queue_id(id) {
            bail!("{id:?} is not a queue ID, which is 12 hex digits");
        }
        let path = self.queue_dir()?.join(format!("{id}.json"));
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            bail!("{} is not a regular file", path.display());
        }
        Ok(path)
    }

    /// Holds off every other change to, or send of, the page's queue until the
    /// lock is dropped. Blocks the thread.
    pub fn lock_queue(&self) -> Result<FileLock> {
        self.lock_named("queue.lock")
    }

    /// Everything queued for the page.
    pub fn queue(&self) -> Result<Queue> {
        let dir = self.queue_dir()?;
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Queue::default()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", dir.display()))
            }
        };
        let mut queue = Queue::default();
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to read {}", dir.display()))?;
            let name = entry.file_name();
            let Some(id) = name
                .to_str()
                .and_then(|name| name.strip_suffix(".json"))
                .filter(|id| is_queue_id(id))
            else {
                continue;
            };
            let sound = entry
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_ITEM_BYTES);
            let item = sound
                .then(|| std::fs::read(entry.path()).ok())
                .flatten()
                .and_then(|bytes| serde_json::from_slice::<Queued>(&bytes).ok())
                .filter(|item| item.format == QUEUE_FORMAT && item.id == id);
            match item {
                Some(item) => queue.items.push(item),
                None => queue.unreadable.push(id.to_string()),
            }
        }
        queue
            .items
            .sort_by(|a, b| (&a.queued_at, &a.id).cmp(&(&b.queued_at, &b.id)));
        queue.unreadable.sort();
        Ok(queue)
    }

    /// Writes `item`, replacing what was held under its ID. The caller holds
    /// the queue's lock.
    pub fn save_queued(&self, item: &Queued) -> Result<()> {
        let path = self.queue_file(&item.id)?;
        let bytes = serde_json::to_vec(item).context("failed to encode a queued change")?;
        ensure_dir_0700(self.dir())?;
        ensure_dir_0700(&self.queue_dir()?)?;
        write_atomic_0600(&path, &bytes)
    }

    /// Removes queued change `id`. Returns whether it was there. The caller
    /// holds the queue's lock.
    pub fn remove_queued(&self, id: &str) -> Result<bool> {
        let path = self.queue_file(id)?;
        match std::fs::remove_file(&path) {
            Ok(()) => Ok(true),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err).with_context(|| format!("failed to remove {}", path.display())),
        }
    }
}

/// An ID no other queued change of the page has.
fn new_id(item: &Queued, taken: &BTreeSet<String>, now: jiff::Timestamp) -> Result<String> {
    use std::fmt::Write as _;
    let action = serde_json::to_vec(&item.action).context("failed to encode a queued change")?;
    for salt in 0u32.. {
        let mut hash = Sha256::new();
        hash.update(now.as_nanosecond().to_le_bytes());
        hash.update(std::process::id().to_le_bytes());
        hash.update(salt.to_le_bytes());
        hash.update(&action);
        let id = hash
            .finalize()
            .iter()
            .take(6)
            .fold(String::new(), |mut out, byte| {
                // Writing to a `String` cannot fail.
                let _ = write!(out, "{byte:02x}");
                out
            });
        if !taken.contains(&id) {
            return Ok(id);
        }
    }
    bail!("no queue ID is free")
}

/// Where a change is queued from.
#[derive(Debug, Clone)]
pub struct Origin {
    /// The site.
    pub instance: String,
    /// Page or blog post ID.
    pub page_id: String,
    /// Which of the two, when the caller says; else what the store says.
    pub content_type: Option<ConfluenceContentType>,
    /// Who is queuing.
    pub author: Author,
}

/// What the user asks to queue.
#[derive(Debug)]
pub enum Request {
    /// A new footer comment.
    Comment {
        /// The body as ADF.
        body_adf: Value,
    },
    /// A new inline comment on `selection`.
    InlineComment {
        /// The body as ADF.
        body_adf: Value,
        /// The words to comment on.
        selection: String,
        /// Which occurrence, from 1.
        match_index: Option<usize>,
        /// The document of a file given for the page; else the stored text of
        /// its latest version is used.
        file: Option<Box<AdfDocument>>,
    },
    /// A reply to comment `to`.
    Reply {
        /// The comment replied to.
        to: String,
        /// The body as ADF.
        body_adf: Value,
    },
    /// A new body for a comment.
    Edit {
        /// The comment.
        comment_id: String,
        /// The body as ADF.
        body_adf: Value,
    },
    /// Resolving or reopening.
    Resolve {
        /// The comment.
        comment_id: String,
        /// `true` to resolve it.
        resolved: bool,
    },
    /// Deleting a comment.
    Delete {
        /// The comment.
        comment_id: String,
        /// Whether to delete it although it has replies.
        orphan_replies: bool,
    },
}

/// The stored comment `id`, which a change is to act on.
fn held<'a>(state: &'a PageState, id: &str) -> Result<(&'a CommentState, CommentKind)> {
    let found = state
        .comments
        .get(id)
        .and_then(|held| Some((held, held.fact.as_ref()?.comment_kind)));
    let Some((held, kind)) = found else {
        bail!("the store holds no comment {id} on this page: run `confluence sync` first");
    };
    if !held.listed() {
        bail!("comment {id} was no longer on Confluence at the last sync");
    }
    Ok((held, kind))
}

/// The first comment of the thread of `id`.
fn root_of(state: &PageState, id: &str) -> String {
    let mut at = id.to_string();
    let mut seen = BTreeSet::new();
    while let Some(parent) = state
        .comments
        .get(&at)
        .and_then(|held| held.fact.as_ref()?.parent_id.clone())
        .filter(|parent| state.comments.contains_key(parent))
    {
        if !seen.insert(at.clone()) {
            break;
        }
        at = parent;
    }
    at
}

fn member(id: &str, held: &CommentState) -> Member {
    let latest = held.versions.iter().next_back();
    Member {
        id: id.to_string(),
        version: latest.map(|(number, _)| *number),
        body_adf: latest.and_then(|(_, text)| text.body_adf.clone()),
    }
}

/// Comment `id` and every reply under it that was still listed.
fn thread_of(state: &PageState, id: &str) -> Vec<Member> {
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for (child, held) in &state.comments {
        if let Some(parent) = held.fact.as_ref().and_then(|f| f.parent_id.as_deref()) {
            children.entry(parent).or_default().push(child);
        }
    }
    let mut thread = Vec::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![id];
    while let Some(at) = pending.pop() {
        if !seen.insert(at) {
            continue;
        }
        if let Some(held) = state.comments.get(at).filter(|held| held.listed()) {
            thread.push(member(at, held));
        }
        pending.extend(children.get(at).into_iter().flatten());
    }
    thread
}

/// The copy of the newest page text the store holds.
fn latest_text(state: &PageState) -> Option<&Value> {
    let version = *state.texts.iter().next_back()?;
    state.texts_of(version).next()
}

/// The selection of a new inline comment, checked against the text it was
/// made in: one that Confluence can anchor, within one block.
fn selection(
    state: &PageState,
    file: Option<&AdfDocument>,
    quote: &str,
    match_index: Option<usize>,
) -> Result<Selection> {
    let (doc, from_file) = if let Some(doc) = file {
        (doc.clone(), true)
    } else {
        let adf = latest_text(state).context(
            "the store holds no text of the page: run `confluence sync` first, or give a file of \
             the page",
        )?;
        let doc: AdfDocument = serde_json::from_value(adf.clone())
            .context("the stored text of the page could not be read")?;
        (doc, false)
    };
    if quote.trim().is_empty() || quote.contains('\n') {
        bail!("--anchor-text must be words on one line");
    }
    let reading = page_reading(&doc);
    let selectable = Selectable::of(&doc, &reading);
    let count = count_occurrences(&selectable.text, quote);
    if count == 0 {
        if code_block_contains(&doc, quote) {
            bail!(
                "anchor text {quote:?} appears only in a code block; Confluence cannot attach an \
                 inline comment to code"
            );
        }
        bail!("anchor text {quote:?} not found in the page's text");
    }
    let index = match match_index {
        Some(index) if index == 0 || index > count => bail!(
            "--match-index {index} out of range; anchor text {quote:?} appears {count} time(s)"
        ),
        Some(index) => index - 1,
        None if count > 1 => bail!(
            "anchor text {quote:?} appears {count} times; specify --match-index <1..={count}>"
        ),
        None => 0,
    };
    let range = match_starts(&selectable.text, quote)
        .nth(index)
        .and_then(|start| selectable.to_reading(start..start + quote.len()))
        .filter(|range| reading.text.get(range.clone()) == Some(quote))
        .with_context(|| {
            format!(
                "anchor text {quote:?} runs across blocks or other content, which a comment \
                 cannot; select words within one paragraph"
            )
        })?;
    let context = context_at(&reading.text, range);
    Ok(Selection {
        quote: context.quote,
        before: context.before,
        after: context.after,
        from_file,
        text_adf: serde_json::to_value(&doc).context("failed to encode the page text")?,
        occurrence: index,
    })
}

/// Refuses a second change of the same kind to a comment, and any change to
/// one that is to be deleted.
fn refuse_clash(queue: &Queue, action: &Action) -> Result<()> {
    fn target(action: &Action) -> Option<(&str, &'static str)> {
        match action {
            Action::Edit { base, .. } => Some((&base.id, "edit")),
            Action::Resolve { comment_id, .. } => Some((comment_id, "resolve or reopen")),
            Action::Delete { comment_id, .. } => Some((comment_id, "delete")),
            Action::Reply { to, .. } => Some((to, "reply")),
            Action::Comment { .. } | Action::InlineComment { .. } => None,
        }
    }
    let Some((id, what)) = target(action) else {
        return Ok(());
    };
    for item in &queue.items {
        let Some((other_id, other)) = target(&item.action) else {
            continue;
        };
        if other_id != id {
            continue;
        }
        let clash = other == "delete" || (what == other && what != "reply");
        if clash {
            bail!(
                "a {other} of comment {id} is already queued ({}): drop it first with `confluence \
                 comment queue drop`",
                item.id
            );
        }
    }
    Ok(())
}

/// Turns `request` into the change to queue, checked against what the store
/// holds.
fn action(state: &PageState, request: Request) -> Result<Action> {
    Ok(match request {
        Request::Comment { body_adf } => Action::Comment { body_adf },
        Request::InlineComment {
            body_adf,
            selection: quote,
            match_index,
            file,
        } => Action::InlineComment {
            body_adf,
            selection: selection(state, file.as_deref(), &quote, match_index)?,
        },
        Request::Reply { to, body_adf } => {
            let (_, comment_kind) = held(state, &to)?;
            Action::Reply {
                root: root_of(state, &to),
                to,
                comment_kind,
                body_adf,
            }
        }
        Request::Edit {
            comment_id,
            body_adf,
        } => {
            let (found, comment_kind) = held(state, &comment_id)?;
            let base = member(&comment_id, found);
            if base.body_adf.is_none() {
                bail!(
                    "the store holds no body of comment {comment_id}, so an edit could not be \
                     checked against it: run `confluence sync` again"
                );
            }
            Action::Edit {
                comment_kind,
                body_adf,
                base,
            }
        }
        Request::Resolve {
            comment_id,
            resolved,
        } => {
            let (found, kind) = held(state, &comment_id)?;
            if kind != CommentKind::Inline {
                bail!("comment {comment_id} is a footer comment, which cannot be resolved");
            }
            let root = root_of(state, &comment_id);
            if root != comment_id {
                bail!(
                    "comment {comment_id} is a reply; only the comment that starts a thread can be \
                     resolved. Use comment {root}"
                );
            }
            let status = found.resolution().map(str::to_string);
            if (status.as_deref() == Some("resolved")) == resolved {
                let is = if resolved { "resolved" } else { "open" };
                bail!("comment {comment_id} was already {is} at the last sync");
            }
            Action::Resolve {
                thread: thread_of(state, &comment_id),
                comment_id,
                resolved,
                base_status: status,
            }
        }
        Request::Delete {
            comment_id,
            orphan_replies,
        } => {
            let (_, comment_kind) = held(state, &comment_id)?;
            let thread = thread_of(state, &comment_id);
            if thread.len() > 1 && !orphan_replies {
                bail!(
                    "comment {comment_id} has {} reply(s), which Confluence does not delete with \
                     it; pass --orphan-replies to delete it anyway",
                    thread.len() - 1
                );
            }
            Action::Delete {
                comment_id,
                comment_kind,
                orphan_replies,
                thread,
            }
        }
    })
}

/// Queues `request` for the page `store` holds. Sends nothing.
pub fn enqueue(
    store: &PageStore,
    origin: &Origin,
    request: Request,
    now: jiff::Timestamp,
) -> Result<Queued> {
    let _lock = store.lock_queue()?;
    let state = store.read()?;
    let queue = store.queue()?;
    let action = action(&state, request)?;
    refuse_clash(&queue, &action)?;
    let mut item = Queued {
        format: QUEUE_FORMAT,
        id: String::new(),
        queued_at: now.to_string(),
        instance: origin.instance.clone(),
        page_id: origin.page_id.clone(),
        content_type: origin
            .content_type
            .or(state.content_type)
            .unwrap_or_default(),
        author: origin.author.clone(),
        local_only: false,
        known_ids: state.comments.keys().cloned().collect(),
        attempt: None,
        held: None,
        action,
    };
    let taken = queue
        .items
        .iter()
        .map(|item| item.id.clone())
        .chain(queue.unreadable.iter().cloned())
        .collect();
    item.id = new_id(&item, &taken, now)?;
    store.save_queued(&item)?;
    Ok(item)
}

/// Removes queued change `id`, also one that cannot be read.
pub fn drop_queued(store: &PageStore, id: &str) -> Result<()> {
    let _lock = store.lock_queue()?;
    if !store.remove_queued(id)? {
        bail!("nothing is queued as {id} for this page");
    }
    Ok(())
}

/// The queued change `id`; the caller holds the lock.
fn find(store: &PageStore, id: &str) -> Result<Queued> {
    store
        .queue()?
        .items
        .into_iter()
        .find(|item| item.id == id)
        .with_context(|| format!("nothing readable is queued as {id} for this page"))
}

/// Marks queued change `id` as never to be sent, or clears the mark.
pub fn set_local_only(store: &PageStore, id: &str, local_only: bool) -> Result<Queued> {
    let _lock = store.lock_queue()?;
    let mut item = find(store, id)?;
    item.local_only = local_only;
    store.save_queued(&item)?;
    Ok(item)
}

/// Makes a held change into a new comment to send.
///
/// A reply or edit whose comment is no longer on Confluence becomes a new
/// footer comment, or an inline one on `selection`. A new comment or reply
/// whose first send has an unknown outcome is to be sent again, whatever is
/// on Confluence now.
pub fn post_as_new(
    store: &PageStore,
    id: &str,
    selection_given: Option<(&str, Option<usize>)>,
) -> Result<Queued> {
    let _lock = store.lock_queue()?;
    let state = store.read()?;
    let mut item = find(store, id)?;
    let gone = |comment: &str| {
        state
            .comments
            .get(comment)
            .is_none_or(|held| !held.listed())
    };
    let target = match &item.action {
        Action::Reply { to, .. } => Some(to.clone()),
        Action::Edit { base, .. } => Some(base.id.clone()),
        _ => None,
    };
    let replaced = match (&item.action, target) {
        (Action::Reply { body_adf, .. } | Action::Edit { body_adf, .. }, Some(target))
            if gone(&target) =>
        {
            Some(match selection_given {
                Some((quote, index)) => Action::InlineComment {
                    body_adf: body_adf.clone(),
                    selection: selection(&state, None, quote, index)?,
                },
                None => Action::Comment {
                    body_adf: body_adf.clone(),
                },
            })
        }
        _ => None,
    };
    if replaced.is_none() {
        let creates = matches!(
            item.action,
            Action::Comment { .. } | Action::InlineComment { .. } | Action::Reply { .. }
        );
        if !creates || item.attempt.is_none() {
            bail!(
                "{id} has nothing to post as new: it is neither a change to a comment that was \
                 gone at the last sync (run `confluence sync` to check) nor a comment whose send \
                 has an unknown outcome"
            );
        }
        if selection_given.is_some() {
            bail!("--anchor-text does not apply: {id} keeps where it was going");
        }
    }
    if let Some(action) = replaced {
        item.action = action;
    }
    item.attempt = None;
    item.held = None;
    item.known_ids = state.comments.keys().cloned().collect();
    store.save_queued(&item)?;
    Ok(item)
}

/// Every queued change of every page in the store at `root`, with the IDs of
/// files that cannot be read.
pub fn all_queued(root: &Path) -> Result<Queue> {
    fn folders(dir: &Path) -> Result<Vec<PathBuf>> {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(err) => {
                return Err(err).with_context(|| format!("failed to read {}", dir.display()))
            }
        };
        let mut found = Vec::new();
        for entry in entries {
            let entry = entry.with_context(|| format!("failed to read {}", dir.display()))?;
            // Of the entry itself, so a link is not followed.
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                found.push(entry.path());
            }
        }
        found.sort();
        Ok(found)
    }
    let mut all = Queue::default();
    for site in folders(root)? {
        for page in folders(&site)? {
            let queue = PageStore::at_dir(&site, &page).queue()?;
            all.items.extend(queue.items);
            all.unreadable.extend(queue.unreadable);
        }
    }
    all.items.sort_by(|a, b| {
        (&a.instance, &a.page_id, &a.queued_at, &a.id).cmp(&(
            &b.instance,
            &b.page_id,
            &b.queued_at,
            &b.id,
        ))
    });
    Ok(all)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::atlassian::confluence_store::{CommentFact, Fact, Store};
    use serde_json::json;

    pub(crate) const SITE: &str = "https://org.atlassian.net";

    pub(crate) fn doc(paragraphs: &[&str]) -> Value {
        let content: Vec<Value> = paragraphs
            .iter()
            .map(|text| json!({"type": "paragraph", "content": [{"type": "text", "text": text}]}))
            .collect();
        json!({"type": "doc", "version": 1, "content": content})
    }

    pub(crate) fn page() -> (tempfile::TempDir, PageStore) {
        let dir = tempfile::tempdir().unwrap();
        let page = Store::at(dir.path()).page(SITE, "100").unwrap();
        (dir, page)
    }

    pub(crate) fn context() -> Origin {
        Origin {
            instance: SITE.to_string(),
            page_id: "100".to_string(),
            content_type: None,
            author: Author {
                login: Some("basic:me@x.org".into()),
                account_id: None,
            },
        }
    }

    /// Stores comment `id` with body `body`, and with a status if inline.
    pub(crate) fn hold(
        page: &PageStore,
        id: &str,
        kind: CommentKind,
        parent: Option<&str>,
        body: &str,
    ) {
        page.put(&Fact::Comment(CommentFact {
            comment_id: id.into(),
            comment_kind: kind,
            parent_id: parent.map(Into::into),
            author_id: "me".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            page_version: Some(1),
            anchor: None,
            original_selection: None,
        }))
        .unwrap();
        page.put(&Fact::CommentVersion {
            comment_id: id.into(),
            number: 1,
            author_id: "me".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            body_adf: Some(doc(&[body])),
        })
        .unwrap();
        if kind == CommentKind::Inline && parent.is_none() {
            page.put(&Fact::Resolution {
                comment_id: id.into(),
                status: "open".into(),
                observed_at: "2026-01-01T00:00:00Z".into(),
                follows: Vec::new(),
            })
            .unwrap();
        }
    }

    pub(crate) fn text_fact(page: &PageStore, version: u32, adf: Value) {
        page.put(&Fact::PageText {
            version,
            is_final: false,
            adf,
        })
        .unwrap();
    }

    fn queue(page: &PageStore, request: Request) -> Result<Queued> {
        enqueue(page, &context(), request, jiff::Timestamp::now())
    }

    fn inline(selection: &str, match_index: Option<usize>) -> Request {
        Request::InlineComment {
            body_adf: doc(&["b"]),
            selection: selection.into(),
            match_index,
            file: None,
        }
    }

    #[test]
    fn a_selection_is_checked_when_it_is_queued() {
        let (_dir, page) = page();
        let error = queue(&page, inline("x", None)).unwrap_err().to_string();
        assert!(error.contains("sync"), "{error}");
        text_fact(
            &page,
            1,
            json!({"type": "doc", "version": 1, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "one two one"}]},
                {"type": "codeBlock", "content": [{"type": "text", "text": "secret code"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "end of"}]},
                {"type": "paragraph", "content": [{"type": "text", "text": "start"}]},
            ]}),
        );
        for (request, why) in [
            (inline("missing", None), "not found"),
            (inline("secret", None), "code block"),
            (inline("ofstart", None), "across blocks"),
            (inline("one", None), "2 times"),
            (inline("one", Some(3)), "out of range"),
            (inline("a\nb", None), "one line"),
        ] {
            let error = queue(&page, request).unwrap_err().to_string();
            assert!(error.contains(why), "{why}: {error}");
        }
        let item = queue(&page, inline("one", Some(2))).unwrap();
        let Action::InlineComment { selection, .. } = item.action else {
            panic!("not inline");
        };
        assert_eq!(
            (selection.quote.as_str(), selection.from_file),
            ("one", false)
        );
        assert_eq!(selection.before, "one two ");
    }

    #[test]
    fn a_change_to_a_comment_keeps_what_it_was_written_against() {
        let (_dir, page) = page();
        hold(&page, "1", CommentKind::Inline, None, "root");
        hold(&page, "2", CommentKind::Inline, Some("1"), "answer");
        hold(&page, "3", CommentKind::Footer, None, "foot");

        let error = queue(
            &page,
            Request::Delete {
                comment_id: "1".into(),
                orphan_replies: false,
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("--orphan-replies"), "{error}");
        let resolve = queue(
            &page,
            Request::Resolve {
                comment_id: "1".into(),
                resolved: true,
            },
        )
        .unwrap();
        let Action::Resolve {
            thread,
            base_status,
            ..
        } = &resolve.action
        else {
            panic!("not a resolve");
        };
        assert_eq!(base_status.as_deref(), Some("open"));
        assert_eq!(thread.len(), 2);
        assert!(resolve.known_ids.contains("3"));

        for (request, why) in [
            (
                Request::Resolve {
                    comment_id: "1".into(),
                    resolved: true,
                },
                "already queued",
            ),
            (
                Request::Resolve {
                    comment_id: "2".into(),
                    resolved: true,
                },
                "is a reply",
            ),
            (
                Request::Resolve {
                    comment_id: "3".into(),
                    resolved: true,
                },
                "footer",
            ),
            (
                Request::Resolve {
                    comment_id: "1".into(),
                    resolved: false,
                },
                "already open",
            ),
            (
                Request::Reply {
                    to: "9".into(),
                    body_adf: doc(&["x"]),
                },
                "no comment 9",
            ),
        ] {
            let error = queue(&page, request).unwrap_err().to_string();
            assert!(error.contains(why), "{why}: {error}");
        }
        let reply = queue(
            &page,
            Request::Reply {
                to: "2".into(),
                body_adf: doc(&["x"]),
            },
        )
        .unwrap();
        assert!(matches!(reply.action, Action::Reply { ref root, .. } if root == "1"));
    }

    #[test]
    fn items_are_listed_marked_and_dropped() {
        let (dir, page) = page();
        let first = queue(
            &page,
            Request::Comment {
                body_adf: doc(&["a"]),
            },
        )
        .unwrap();
        let second = queue(
            &page,
            Request::Comment {
                body_adf: doc(&["a"]),
            },
        )
        .unwrap();
        assert_ne!(first.id, second.id);
        std::fs::write(
            page.dir().join("queue/0123456789ab.json"),
            br#"{"format":2,"id":"0123456789ab"}"#,
        )
        .unwrap();
        let queue = page.queue().unwrap();
        assert_eq!(queue.items.len(), 2);
        assert_eq!(queue.unreadable, ["0123456789ab"]);
        assert!(set_local_only(&page, &first.id, true).unwrap().local_only);
        assert_eq!(all_queued(dir.path()).unwrap().items.len(), 2);
        drop_queued(&page, &first.id).unwrap();
        drop_queued(&page, "0123456789ab").unwrap();
        assert!(drop_queued(&page, &first.id).is_err());
        assert!(drop_queued(&page, "../x").is_err());
        assert_eq!(page.queue().unwrap().items.len(), 1);
        // The queue is no part of what is read as the page.
        assert!(page.read().unwrap().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_queue_is_owner_only_and_follows_no_link() {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, page) = page();
        let item = queue(
            &page,
            Request::Comment {
                body_adf: doc(&["a"]),
            },
        )
        .unwrap();
        let path = page.dir().join(format!("queue/{}.json", item.id));
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        std::fs::remove_dir_all(page.dir().join("queue")).unwrap();
        std::os::unix::fs::symlink(dir.path(), page.dir().join("queue")).unwrap();
        assert!(page.queue().is_err());
    }

    #[test]
    fn a_reply_to_a_comment_that_is_gone_can_be_posted_as_new() {
        let (_dir, page) = page();
        hold(&page, "1", CommentKind::Footer, None, "root");
        let reply = queue(
            &page,
            Request::Reply {
                to: "1".into(),
                body_adf: doc(&["x"]),
            },
        )
        .unwrap();
        assert!(post_as_new(&page, &reply.id, None).is_err());
        page.put(&Fact::Listing {
            comment_id: "1".into(),
            listed: false,
            observed_at: "2026-02-01T00:00:00Z".into(),
            follows: Vec::new(),
            deleted: false,
        })
        .unwrap();
        let item = post_as_new(&page, &reply.id, None).unwrap();
        assert!(matches!(item.action, Action::Comment { .. }));
    }
}
