//! Sending the queued comment changes of a page
//! ([ADR-0014](../../docs/adrs/adr-0014.md), "Sending").
//!
//! [`plan`] says what each queued change would do, reading Confluence and
//! writing nothing. [`send`] then carries out those the user agreed to. Each
//! is judged again against Confluence just before it is sent, and anything
//! unclear is held in the queue with a reason. A program that asks the user by
//! itself hands back the [`Approval`]s of a plan instead ([`approved`]).
//!
//! A new comment or reply can be made twice, so before its `POST` the change
//! records an [`Attempt`]. While it has one, what is on Confluence is searched
//! for the comment that attempt may have made before it is sent again. The
//! `POST` itself is never repeated by the HTTP retry, except after a 429,
//! which Atlassian answers to a request it did not carry out.

use std::collections::BTreeSet;

use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_compare::same_document;
use crate::atlassian::adf_schema::drift::hex_encode;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::AtlassianApi;
use crate::atlassian::attachment_refs::AttachmentRefs;
use crate::atlassian::comment_body::render_comment_body_jfm;
use crate::atlassian::confluence_api::{CommentNow, ConfluenceApi, OnReplies};
use crate::atlassian::confluence_placement::{place, State};
use crate::atlassian::confluence_queue::{is_queue_id, Action, Attempt, Member, Queued, Selection};
use std::sync::atomic::{AtomicBool, Ordering};

use crate::atlassian::confluence_store::{Anchor, CommentState, Fact, PageStore};
use crate::atlassian::confluence_types::{CommentKind, ConfluenceComment, InlineAnchor};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::inline_comment::{match_starts, page_reading, Selectable};
use crate::atlassian::unconfirmed_create::is_unconfirmed;

/// Who is sending.
#[derive(Debug, Clone)]
pub struct Sender {
    /// The login configured, as [`crate::atlassian::confluence_queue::Author`]
    /// names it.
    pub login: Option<String>,
    /// The account requests are made as.
    pub account_id: String,
}

impl Sender {
    /// The sender `api` makes requests as, with login `login`.
    ///
    /// From here on `api` sends requests only as that account, so tokens that
    /// another login writes to `settings.json` meanwhile are not used.
    pub async fn of(api: &ConfluenceApi, login: Option<String>) -> Result<Self> {
        let account_id = api.current_account_id().await?;
        api.require_account(&account_id);
        Ok(Self { login, account_id })
    }
}

/// What became, or would become, of one queued change.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// Would be sent.
    WouldSend,
    /// Would be removed from the queue with nothing sent: Confluence already
    /// has what it asks for.
    WouldComplete,
    /// Sent, and removed from the queue.
    Sent,
    /// Removed from the queue with nothing sent.
    Completed,
    /// Kept in the queue for the user to decide.
    Held,
    /// Marked never to be sent.
    LocalOnly,
    /// Confluence refused it; it is kept.
    Failed,
    /// No answer says whether it was carried out; it is kept, and checked
    /// before it is sent again.
    Unknown,
}

/// One queued change in a plan or a send.
#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    /// Its queue ID.
    pub id: String,
    /// What it does.
    pub action: String,
    /// What became of it.
    pub result: Verdict,
    /// Why, or a note on it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// The body it sends, as JFM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    /// The body on Confluence, when the two differ and it is held for that.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub body_on_confluence: Option<String>,
    /// The comment it made.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub comment_id: Option<String>,
    /// The comment a resolve, reopen or delete acts on, as JFM.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    /// In a plan, what approves just this: an [`Approval`] as text. Only a
    /// change that would be sent or removed has one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub approval: Option<String>,
    /// What the user was shown it would do, so that nothing else is done.
    #[serde(skip)]
    shown: Option<String>,
}

impl Outcome {
    fn new(item: &Queued, result: Verdict, reason: Option<String>) -> Self {
        Self {
            id: item.id.clone(),
            action: item.action.describe(),
            result,
            reason,
            body: render(item.action.body()),
            body_on_confluence: None,
            comment_id: None,
            target: target_text(&item.action),
            approval: None,
            shown: None,
        }
    }
}

/// Why a change that was agreed to and is not in the queue is not sent.
const NOT_QUEUED: &str = "it is no longer queued: another process took it";

/// The user's agreement to one change of a plan, as a program that asked them
/// hands it back: `<queue ID>:<SHA-256>` of all that the change would do. It
/// is not a secret, and proves nothing about who agreed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Approval {
    id: String,
    token: String,
}

impl std::str::FromStr for Approval {
    type Err = String;

    fn from_str(token: &str) -> std::result::Result<Self, Self::Err> {
        token
            .split_once(':')
            .filter(|(id, digest)| {
                is_queue_id(id)
                    && digest.len() == 64
                    && digest.bytes().all(|b| b.is_ascii_hexdigit())
            })
            .map(|(id, _)| Self {
                id: id.to_string(),
                token: token.to_string(),
            })
            .ok_or_else(|| {
                "not an approval: take it from `approval` in the output of `confluence sync \
                 --send --dry-run -o json`"
                    .to_string()
            })
    }
}

/// The text of [`Approval`] for what `step` would do with `item`. Unlike
/// [`fingerprint`] it covers the thread a change was written against, since
/// this run has not added to it yet, and whether a send was already tried, so
/// that one whose outcome is unknown is approved anew.
fn approval(item: &Queued, step: &Step, who: &Sender) -> Result<Option<String>> {
    let reason = match step {
        Step::Send { note, .. } => note.as_deref(),
        Step::Done { reason, .. } => Some(reason.as_str()),
        Step::LocalOnly | Step::Held { .. } => return Ok(None),
    };
    let covered = serde_json::to_vec(&(
        "jiraiya approval 1",
        (&item.instance, &item.page_id, &item.id, &who.account_id),
        &item.action,
        item.attempt.as_ref().map(|attempt| &attempt.at),
        fingerprint(item, step)?,
        reason,
    ))
    .context("failed to encode a queued change")?;
    let digest = hex_encode(&Sha256::digest(&covered));
    Ok(Some(format!("{}:{digest}", item.id)))
}

/// What of `planned` to carry out when `approvals` is all that was agreed to.
///
/// A change that would do just what was approved is kept as it is. One that
/// would not, or is no longer queued, is held. The rest is left out, and so
/// untouched.
#[must_use]
pub fn approved(planned: Vec<Outcome>, approvals: &[Approval]) -> Vec<Outcome> {
    let mut agreed = Vec::new();
    for outcome in &planned {
        let mut given = approvals.iter().filter(|a| a.id == outcome.id).peekable();
        if given.peek().is_none() {
            continue;
        }
        let as_approved = given.any(|a| Some(&a.token) == outcome.approval.as_ref());
        // One that is held anyway says why itself.
        if as_approved || outcome.approval.is_none() {
            agreed.push(outcome.clone());
        } else {
            let reason = "it, or Confluence, changed after it was approved: list it and approve \
                          it again";
            agreed.push(Outcome {
                result: Verdict::Held,
                reason: Some(reason.to_string()),
                approval: None,
                ..outcome.clone()
            });
        }
    }
    for Approval { id, .. } in approvals {
        if agreed.iter().any(|outcome| outcome.id == *id) {
            continue;
        }
        agreed.push(Outcome {
            id: id.clone(),
            action: "approved change".to_string(),
            result: Verdict::Held,
            reason: Some(NOT_QUEUED.to_string()),
            body: None,
            body_on_confluence: None,
            comment_id: None,
            target: None,
            approval: None,
            shown: None,
        });
    }
    agreed
}

/// The text of the comment `action` resolves, reopens or deletes.
fn target_text(action: &Action) -> Option<String> {
    let (Action::Resolve {
        comment_id, thread, ..
    }
    | Action::Delete {
        comment_id, thread, ..
    }) = action
    else {
        return None;
    };
    let member = thread.iter().find(|member| member.id == *comment_id)?;
    render(member.body_adf.as_ref())
}

/// What `step` would do with `item`, to hold against what was shown. The
/// thread a change was written against is left out, since this run's own
/// comments are added to it.
fn fingerprint(item: &Queued, step: &Step) -> Result<String> {
    let mut action = item.action.clone();
    if let Action::Resolve { thread, .. } | Action::Delete { thread, .. } = &mut action {
        thread.clear();
    }
    let does = match step {
        Step::Send { ready, .. } => match ready {
            Ready::Inline(_, anchor) => {
                format!("send {} of {}", anchor.match_index, anchor.match_count)
            }
            _ => "send".to_string(),
        },
        Step::Done { made, .. } => format!("done {made:?}"),
        Step::LocalOnly => "local".to_string(),
        Step::Held { .. } => "held".to_string(),
    };
    serde_json::to_string(&(action, does)).context("failed to encode a queued change")
}

/// `body` as JFM, for showing.
fn render(body: Option<&Value>) -> Option<String> {
    render_comment_body_jfm(body).ok().flatten()
}

/// A change that is clear to send.
enum Ready {
    Footer(ValidatedAdfDocument),
    Inline(ValidatedAdfDocument, InlineAnchor),
    Reply(ValidatedAdfDocument),
    Edit(ValidatedAdfDocument, u32),
    Resolve(bool),
    Delete(OnReplies),
}

/// What to do with a change.
enum Step {
    LocalOnly,
    Held {
        reason: String,
        on_confluence: Option<String>,
    },
    /// Nothing is to be sent. A creating change names the comment found to be
    /// the one it made.
    Done {
        reason: String,
        made: Option<String>,
    },
    Send {
        ready: Ready,
        /// What to tell the user.
        note: Option<String>,
        /// The comments that are not the one a create is about to make.
        known_ids: BTreeSet<String>,
    },
}

fn held(reason: impl Into<String>) -> Step {
    Step::Held {
        reason: reason.into(),
        on_confluence: None,
    }
}

fn done(reason: impl Into<String>) -> Step {
    Step::Done {
        reason: reason.into(),
        made: None,
    }
}

fn gone(comment_id: &str) -> Step {
    held(format!(
        "comment {comment_id} is no longer on Confluence (deleted, or hidden from you): post it \
         as a new comment with `confluence comment queue post-as-new`, or drop it"
    ))
}

/// `body` as the document a write sends. `stored` is the body it replaces,
/// whose `attachment:` references it may keep.
fn document(body: &Value, stored: Option<&Value>) -> Result<ValidatedAdfDocument> {
    let doc: AdfDocument =
        serde_json::from_value(body.clone()).context("the queued body could not be read")?;
    Ok(ValidatedAdfDocument::try_new_over(
        doc,
        None,
        &AttachmentRefs::of_stored(stored),
    )?)
}

/// Looks among `listed` for the comment an earlier send of `item` may have
/// made. `None` when it has no send to look for, or no sign of it is found.
fn find_sent(
    item: &Queued,
    listed: &[ConfluenceComment],
    selected: Option<&str>,
    who: &Sender,
    here: impl Fn(&ConfluenceComment) -> bool,
) -> Option<Step> {
    let attempt = item.attempt.as_ref()?;
    let body = item.action.body();
    let new: Vec<&ConfluenceComment> = listed
        .iter()
        .filter(|c| !attempt.known_ids.contains(&c.id) && c.author == who.account_id)
        .collect();
    let exact: Vec<&ConfluenceComment> = new
        .iter()
        .copied()
        .filter(|c| same_document(c.body_adf.as_ref(), body))
        .filter(|c| {
            let theirs = c.inline_original_selection.as_deref();
            selected.is_none_or(|quote| theirs.is_none_or(|theirs| theirs == quote))
        })
        // One that reads the same elsewhere is not the one sought.
        .filter(|c| here(c))
        .collect();
    let named = |found: &[&ConfluenceComment]| {
        found
            .iter()
            .map(|c| c.id.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    match (exact.as_slice(), new.is_empty()) {
        ([only], _) => Some(Step::Done {
            reason: format!("an earlier send had made it, as comment {}", only.id),
            made: Some(only.id.clone()),
        }),
        ([], true) => None,
        ([], false) => Some(held(format!(
            "an earlier send has an unknown outcome, and you have made comment(s) {} there since \
             that may be it: drop it if so, or send it anyway with `confluence comment queue \
             post-as-new`",
            named(&new)
        ))),
        (several, _) => Some(held(format!(
            "an earlier send has an unknown outcome, and comments {} all match it: drop it, or \
             send it anyway with `confluence comment queue post-as-new`",
            named(several)
        ))),
    }
}

/// The comments that cannot be what a create of `item` makes: those of its
/// first attempt, or those held when queued and those listed now.
fn known(item: &Queued, listed: &[ConfluenceComment]) -> BTreeSet<String> {
    item.attempt.as_ref().map_or_else(
        || {
            item.known_ids
                .iter()
                .cloned()
                .chain(listed.iter().map(|c| c.id.clone()))
                .collect()
        },
        |attempt| attempt.known_ids.clone(),
    )
}

/// The page body `adf`; empty when there is none.
fn page_doc(adf: Option<&Value>) -> Result<AdfDocument> {
    match adf {
        Some(adf) => serde_json::from_value(adf.clone()).context("failed to parse page ADF"),
        None => Ok(AdfDocument::new()),
    }
}

/// Whether the mark of `comment` stands on the page `doc` where `anchor` would
/// put it.
fn is_at(doc: &AdfDocument, comment: &ConfluenceComment, anchor: &InlineAnchor) -> bool {
    let reading = page_reading(doc);
    let selectable = Selectable::of(doc, &reading);
    let marked = comment
        .inline_marker_ref
        .as_deref()
        .and_then(|marker| reading.marked(marker))
        .filter(|range| reading.text.get(range.clone()) == Some(anchor.text.as_str()));
    marked.is_some_and(|range| {
        match_starts(&selectable.text, &anchor.text).nth(anchor.match_index)
            == selectable.offset_of(&range)
    })
}

/// Where `selection` is to be anchored on the page as it is now, or why it is
/// held. On text that reads as it did when selected, the occurrence chosen
/// then is the place; on any other it is found as a stored comment's is.
fn anchor_now(
    selection: &Selection,
    current: Option<&Value>,
) -> Result<std::result::Result<InlineAnchor, String>> {
    let old: AdfDocument = serde_json::from_value(selection.text_adf.clone())
        .context("the text the selection was made in could not be read")?;
    let new = page_doc(current)?;
    let old_reading = page_reading(&old);
    let reading = page_reading(&new);
    let selectable = Selectable::of(&new, &reading);
    let starts: Vec<usize> = match_starts(&selectable.text, &selection.quote).collect();
    let anchor = |index: usize| InlineAnchor {
        text: selection.quote.clone(),
        match_index: index,
        match_count: starts.len(),
    };
    if old_reading.text == reading.text
        && Selectable::of(&old, &old_reading).text == selectable.text
        && selection.occurrence < starts.len()
    {
        return Ok(Ok(anchor(selection.occurrence)));
    }
    // Placed as a stored comment would be, with a marker no page bears.
    let stored = Anchor {
        marker_ref: "jiraiya:queued".to_string(),
        quote: selection.quote.clone(),
        before: selection.before.clone(),
        after: selection.after.clone(),
        text_version: Some(1),
    };
    let placed = place(&stored, Some(1), std::slice::from_ref(&old), &new, &reading);
    let found = placed
        .range
        .filter(|_| placed.state == State::OnThisText)
        .filter(|range| reading.text.get(range.clone()) == Some(selection.quote.as_str()))
        .and_then(|range| {
            let offset = selectable.offset_of(&range)?;
            starts.iter().position(|start| *start == offset)
        });
    Ok(found.map(anchor).ok_or_else(|| {
        let why = match placed.state {
            State::TextChanged => "the text commented on has changed",
            State::NotInThisVersion => "the text commented on is not on the page",
            _ => "it is unclear where the comment belongs",
        };
        if selection.from_file {
            format!(
                "{why}: it was selected in a file, so if the page has not been pushed, push it \
                 and send again; else drop it and queue it again"
            )
        } else {
            format!("{why}: drop it and queue it again after `confluence sync`")
        }
    }))
}

/// What has been added to or edited in the thread of `id` since `base`.
fn thread_changes(
    id: &str,
    now: &CommentNow,
    replies: &[ConfluenceComment],
    base: &[Member],
) -> Option<String> {
    let edited = |member: &Member, version: Option<u32>, body: Option<&Value>| {
        if member.body_adf.is_some() {
            !same_document(member.body_adf.as_ref(), body)
        } else {
            member.version != version
        }
    };
    let mut changes = Vec::new();
    if base
        .iter()
        .find(|member| member.id == id)
        .is_some_and(|member| edited(member, Some(now.version), now.body_adf.as_ref()))
    {
        changes.push(format!("comment {id} was edited"));
    }
    for reply in replies {
        match base.iter().find(|member| member.id == reply.id) {
            None => changes.push(format!("reply {} is new", reply.id)),
            Some(member) if edited(member, reply.version, reply.body_adf.as_ref()) => {
                changes.push(format!("reply {} was edited", reply.id));
            }
            Some(_) => {}
        }
    }
    (!changes.is_empty()).then(|| changes.join(", "))
}

/// Why `who` may not send `item`; `None` when they are known to be who queued
/// it: the same account, or, with no account recorded, the same login of a
/// kind that names a person.
fn not_the_author(item: &Queued, who: &Sender) -> Option<String> {
    let author = &item.author;
    let theirs = match &author.account_id {
        Some(account) => *account == who.account_id,
        None => {
            author
                .login
                .as_deref()
                .is_some_and(|login| login.starts_with("basic:"))
                && author.login == who.login
        }
    };
    if theirs {
        return None;
    }
    Some(
        match author.login.as_deref().or(author.account_id.as_deref()) {
            Some(by) => format!(
                "it was queued by {by}, and only its author sends it: log in as them, or drop it"
            ),
            None => "who queued it cannot be verified, and only its author sends it: drop it \
                     and queue it again"
                .to_string(),
        },
    )
}

/// Judges `item` against Confluence as it is now.
async fn judge(api: &ConfluenceApi, item: &Queued, who: &Sender) -> Result<Step> {
    if item.local_only {
        return Ok(Step::LocalOnly);
    }
    if let Some(why) = not_the_author(item, who) {
        return Ok(held(why));
    }
    let content_type = item.content_type;
    let page_id = item.page_id.as_str();
    Ok(match &item.action {
        Action::Comment { body_adf } => {
            let listed = api
                .get_comments_of(content_type, page_id, CommentKind::Footer)
                .await?;
            match find_sent(item, &listed, None, who, |_| true) {
                Some(step) => step,
                None => Step::Send {
                    ready: Ready::Footer(document(body_adf, None)?),
                    note: None,
                    known_ids: known(item, &listed),
                },
            }
        }
        Action::InlineComment {
            body_adf,
            selection,
        } => {
            let listed = api
                .get_comments_of(content_type, page_id, CommentKind::Inline)
                .await?;
            let page = api.content(content_type).get_content(page_id).await?;
            let anchor = anchor_now(selection, page.body_adf.as_ref())?;
            let current = page_doc(page.body_adf.as_ref())?;
            let here = |comment: &ConfluenceComment| {
                anchor
                    .as_ref()
                    .is_ok_and(|anchor| is_at(&current, comment, anchor))
            };
            if let Some(step) = find_sent(item, &listed, Some(&selection.quote), who, here) {
                return Ok(step);
            }
            match anchor {
                Ok(anchor) => Step::Send {
                    ready: Ready::Inline(document(body_adf, None)?, anchor),
                    note: None,
                    known_ids: known(item, &listed),
                },
                Err(why) => held(why),
            }
        }
        Action::Reply {
            to,
            comment_kind,
            root,
            body_adf,
        } => {
            if api.comment_now(to, *comment_kind).await?.is_none() {
                if item.attempt.is_some() {
                    return Ok(held(format!(
                        "comment {to} is no longer on Confluence, and an earlier send of this \
                         reply has an unknown outcome: look for it there, then drop it, or post \
                         it as a new comment with `confluence comment queue post-as-new`"
                    )));
                }
                return Ok(gone(to));
            }
            // An inline reply joins the thread of the first comment.
            let parent = match comment_kind {
                CommentKind::Footer => to,
                CommentKind::Inline => root,
            };
            let listed = api.get_comment_replies(parent, *comment_kind).await?;
            if let Some(step) = find_sent(item, &listed, None, who, |_| true) {
                return Ok(step);
            }
            let resolved = *comment_kind == CommentKind::Inline
                && api
                    .comment_now(root, *comment_kind)
                    .await?
                    .is_some_and(|thread| thread.status.as_deref() == Some("resolved"));
            Step::Send {
                ready: Ready::Reply(document(body_adf, None)?),
                note: resolved.then(|| "the thread is resolved, and stays resolved".to_string()),
                known_ids: known(item, &listed),
            }
        }
        Action::Edit {
            comment_kind,
            body_adf,
            base,
        } => {
            let Some(now) = api.comment_now(&base.id, *comment_kind).await? else {
                return Ok(gone(&base.id));
            };
            if same_document(now.body_adf.as_ref(), Some(body_adf)) {
                done("the comment already has this text")
            } else if same_document(now.body_adf.as_ref(), base.body_adf.as_ref()) {
                Step::Send {
                    ready: Ready::Edit(document(body_adf, now.body_adf.as_ref())?, now.version),
                    note: None,
                    known_ids: BTreeSet::new(),
                }
            } else {
                Step::Held {
                    reason: format!(
                        "comment {} was edited on Confluence too: it is at version {}, and this \
                         edit was written from version {}. Drop it, or `confluence sync` and \
                         queue the edit again",
                        base.id,
                        now.version,
                        base.version.unwrap_or(1)
                    ),
                    on_confluence: render(now.body_adf.as_ref()),
                }
            }
        }
        Action::Resolve {
            comment_id,
            resolved,
            base_status,
            thread,
        } => {
            let kind = CommentKind::Inline;
            let Some(now) = api.comment_now(comment_id, kind).await? else {
                return Ok(held(format!(
                    "comment {comment_id} is no longer on Confluence (deleted, or hidden from \
                     you): drop it"
                )));
            };
            let status = now.status.as_deref();
            if (status == Some("resolved")) == *resolved {
                let is = if *resolved { "resolved" } else { "open" };
                return Ok(done(format!("comment {comment_id} is already {is}")));
            }
            if status != base_status.as_deref() {
                return Ok(held(format!(
                    "the status of comment {comment_id} changed from {} to {}: drop it, or \
                     `confluence sync` and queue it again",
                    base_status.as_deref().unwrap_or("none"),
                    status.unwrap_or("none")
                )));
            }
            let (replies, _) = api.get_comment_reply_tree(comment_id, kind, 0, 0).await?;
            match thread_changes(comment_id, &now, &replies, thread) {
                Some(changes) => held(format!(
                    "{changes} since this was queued: `confluence sync`, read them, then drop it \
                     and queue it again"
                )),
                None => Step::Send {
                    ready: Ready::Resolve(*resolved),
                    note: None,
                    known_ids: BTreeSet::new(),
                },
            }
        }
        Action::Delete {
            comment_id,
            comment_kind,
            orphan_replies,
            thread,
        } => {
            let Some(now) = api.comment_now(comment_id, *comment_kind).await? else {
                return Ok(done(format!(
                    "comment {comment_id} is no longer on Confluence, so there is nothing to \
                     delete"
                )));
            };
            let (replies, _) = api
                .get_comment_reply_tree(comment_id, *comment_kind, 0, 0)
                .await?;
            if let Some(changes) = thread_changes(comment_id, &now, &replies, thread) {
                held(format!(
                    "{changes} since this was queued: `confluence sync`, read them, then drop it \
                     and queue it again"
                ))
            } else if !orphan_replies && !replies.is_empty() {
                held(
                    "the comment now has replies, which Confluence does not delete with it: drop \
                     it, then `confluence sync` and queue it again with --orphan-replies",
                )
            } else {
                Step::Send {
                    ready: Ready::Delete(if *orphan_replies {
                        OnReplies::Orphan
                    } else {
                        OnReplies::Refuse(None)
                    }),
                    note: None,
                    known_ids: BTreeSet::new(),
                }
            }
        }
    })
}

/// The outcome of a step that sends nothing, or what a send would do.
fn preview(item: &Queued, step: &Step) -> Outcome {
    match step {
        Step::LocalOnly => Outcome::new(item, Verdict::LocalOnly, None),
        Step::Held {
            reason,
            on_confluence,
        } => Outcome {
            body_on_confluence: on_confluence.clone(),
            ..Outcome::new(item, Verdict::Held, Some(reason.clone()))
        },
        Step::Done { reason, made } => Outcome {
            comment_id: made.clone(),
            ..Outcome::new(item, Verdict::WouldComplete, Some(reason.clone()))
        },
        Step::Send { ready, note, .. } => {
            let mut outcome = Outcome::new(item, Verdict::WouldSend, note.clone());
            if let Ready::Inline(_, anchor) = ready {
                outcome.action.push_str(&format!(
                    " (occurrence {} of {})",
                    anchor.match_index + 1,
                    anchor.match_count
                ));
            }
            outcome
        }
    }
}

/// What a send of the page's queue would do, as far as can be told now.
/// Writes nothing and sends nothing.
pub async fn plan(api: &ConfluenceApi, store: &PageStore, who: &Sender) -> Result<Vec<Outcome>> {
    let mut outcomes = Vec::new();
    for item in store.queue()?.items {
        // One that cannot be checked is held, and does not keep the rest.
        let step = match judge(api, &item, who).await {
            Ok(step) => step,
            Err(err) => held(format!("it could not be checked: {err:#}")),
        };
        outcomes.push(Outcome {
            approval: approval(&item, &step, who)?,
            shown: Some(fingerprint(&item, &step)?),
            ..preview(&item, &step)
        });
    }
    Ok(outcomes)
}

/// What a comment made or changed by one change means for those still queued.
enum Effect {
    /// Comment `id` was made, replying to `parent` if it is a reply.
    Made {
        id: String,
        parents: Vec<String>,
        body: Option<Value>,
    },
    /// Comment `id` was given `body`.
    Edited { id: String, body: Value },
}

/// Tells the changes still queued what this run did, so that they neither
/// take its comments for theirs nor its changes for someone else's.
fn tell_others(store: &PageStore, effect: &Effect) -> Result<()> {
    for mut item in store.queue()?.items {
        let before = item.clone();
        if let Effect::Made { id, .. } = effect {
            item.known_ids.insert(id.clone());
            if let Some(attempt) = &mut item.attempt {
                attempt.known_ids.insert(id.clone());
            }
        }
        if let Action::Resolve {
            comment_id, thread, ..
        }
        | Action::Delete {
            comment_id, thread, ..
        } = &mut item.action
        {
            match effect {
                Effect::Made { id, parents, body } if parents.contains(comment_id) => {
                    thread.push(Member {
                        id: id.clone(),
                        version: Some(1),
                        body_adf: body.clone(),
                    });
                }
                Effect::Edited { id, body } => {
                    for member in thread.iter_mut().filter(|member| member.id == *id) {
                        member.body_adf = Some(body.clone());
                        member.version = None;
                    }
                }
                Effect::Made { .. } => {}
            }
        }
        if item != before {
            store.save_queued(&item)?;
        }
    }
    Ok(())
}

/// The effect of `item`, which made comment `made` if it makes one.
fn effect(item: &Queued, made: Option<&str>) -> Option<Effect> {
    match &item.action {
        Action::Edit { body_adf, base, .. } => Some(Effect::Edited {
            id: base.id.clone(),
            body: body_adf.clone(),
        }),
        Action::Reply { to, root, .. } => Some(Effect::Made {
            id: made?.to_string(),
            parents: vec![to.clone(), root.clone()],
            body: item.action.body().cloned(),
        }),
        Action::Comment { .. } | Action::InlineComment { .. } => Some(Effect::Made {
            id: made?.to_string(),
            parents: Vec::new(),
            body: item.action.body().cloned(),
        }),
        Action::Resolve { .. } | Action::Delete { .. } => None,
    }
}

/// Records that jiraiya deleted comment `id`, so that a sync does not report
/// it as deleted or hidden by someone else.
fn record_delete(store: &PageStore, id: &str, now: jiff::Timestamp) -> Result<()> {
    let follows = store
        .read()?
        .comments
        .get(id)
        .map(CommentState::listing_heads)
        .unwrap_or_default();
    store.put(&Fact::Listing {
        comment_id: id.to_string(),
        listed: false,
        observed_at: now.to_string(),
        follows,
        deleted: true,
    })?;
    Ok(())
}

/// Makes the request `ready` stands for; returns the comment made, if one was
/// and Confluence named it.
async fn carry_out(
    api: &ConfluenceApi,
    item: &Queued,
    ready: &Ready,
    submitting_delete: &(dyn Fn() -> Result<()> + Send + Sync),
) -> Result<Option<String>> {
    let content_type = item.content_type;
    let page_id = item.page_id.as_str();
    match (ready, &item.action) {
        (Ready::Footer(body), _) => api.add_comment_to(content_type, page_id, body).await,
        (Ready::Inline(body, anchor), _) => {
            api.add_inline_comment_to(content_type, page_id, body, anchor)
                .await
        }
        (
            Ready::Reply(body),
            Action::Reply {
                to, comment_kind, ..
            },
        ) => Ok(api.add_comment_reply(to, *comment_kind, body).await?.id),
        (
            Ready::Edit(body, version),
            Action::Edit {
                comment_kind, base, ..
            },
        ) => {
            api.update_page_comment(&base.id, *comment_kind, body, Some(*version))
                .await?;
            Ok(None)
        }
        (Ready::Resolve(resolved), Action::Resolve { comment_id, .. }) => {
            api.set_inline_comment_resolved(comment_id, *resolved)
                .await?;
            Ok(None)
        }
        (
            Ready::Delete(on_replies),
            Action::Delete {
                comment_id,
                comment_kind,
                ..
            },
        ) => {
            api.delete_page_comment_telling(
                comment_id,
                *comment_kind,
                *on_replies,
                None,
                submitting_delete,
            )
            .await?;
            Ok(None)
        }
        _ => anyhow::bail!("the queued change and what was checked do not agree"),
    }
}

/// What a failed request says of whether it was carried out.
enum Failure {
    /// Confluence refused it.
    Refused,
    /// Anything else: it may have been carried out.
    Unclear,
}

fn failure(error: &anyhow::Error) -> Failure {
    let refused = !is_unconfirmed(error)
        && matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(
                AtlassianError::ApiRequestFailed {
                    status: 400..=499,
                    ..
                } | AtlassianError::CredentialsRejected { .. }
                    | AtlassianError::OAuthAccountUnverified(_)
            )
        );
    if refused {
        Failure::Refused
    } else {
        Failure::Unclear
    }
}

/// Whether a request that was handed over and failed with `error` may have
/// been carried out: no answer to it arrived, or a server error did.
fn maybe_carried_out(error: &anyhow::Error) -> bool {
    error.downcast_ref::<reqwest::Error>().is_some()
        || matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::ApiRequestFailed {
                status: 500..=599,
                ..
            })
        )
}

/// Sends one change. Returns its outcome, and whether to go on to the next.
async fn send_one(
    api: &ConfluenceApi,
    store: &PageStore,
    mut item: Queued,
    who: &Sender,
    agreed: &Outcome,
    now: jiff::Timestamp,
) -> Result<(Outcome, bool)> {
    let step = match judge(api, &item, who).await {
        Ok(step) => step,
        Err(err) => {
            let outcome = Outcome::new(&item, Verdict::Failed, Some(format!("{err:#}")));
            return Ok((outcome, false));
        }
    };
    if matches!(step, Step::Send { .. } | Step::Done { .. })
        && agreed.shown != Some(fingerprint(&item, &step)?)
    {
        let reason = "it, or Confluence, changed after the list was shown: send again";
        let outcome = Outcome::new(&item, Verdict::Held, Some(reason.to_string()));
        return Ok((outcome, true));
    }
    match step {
        Step::Send {
            ready,
            note,
            known_ids,
        } => {
            let creates = matches!(
                ready,
                Ready::Footer(_) | Ready::Inline(..) | Ready::Reply(_)
            );
            let first_attempt = creates && item.attempt.is_none();
            if creates {
                // Written before the request, so that an answer that never
                // comes, or a crash, leaves the attempt on record.
                item.attempt.get_or_insert_with(|| Attempt {
                    at: now.to_string(),
                    known_ids,
                });
            }
            item.author.account_id = Some(who.account_id.clone());
            item.held = None;
            store.save_queued(&item)?;
            // A delete is recorded too, so that a comment found gone after a
            // lost answer is one jiraiya deleted: but only once the DELETE
            // itself goes out, and only kept when its own answer is what was
            // lost.
            let earlier = item.attempt.clone();
            let deleting = AtomicBool::new(false);
            let marked = matches!(ready, Ready::Delete(_)).then(|| {
                let mut marked = item.clone();
                marked.attempt.get_or_insert_with(|| Attempt {
                    at: now.to_string(),
                    known_ids: BTreeSet::new(),
                });
                marked
            });
            let submitting = || -> Result<()> {
                if let Some(marked) = &marked {
                    store.save_queued(marked)?;
                    deleting.store(true, Ordering::Relaxed);
                }
                Ok(())
            };
            match carry_out(api, &item, &ready, &submitting).await {
                Ok(made) => {
                    if let Action::Delete { comment_id, .. } = &item.action {
                        record_delete(store, comment_id, now)?;
                    }
                    store.remove_queued(&item.id)?;
                    if let Some(effect) = effect(&item, made.as_deref()) {
                        tell_others(store, &effect)?;
                    }
                    let outcome = Outcome {
                        comment_id: made,
                        ..Outcome::new(&item, Verdict::Sent, note)
                    };
                    Ok((outcome, true))
                }
                Err(err) => {
                    let (verdict, go_on) = match failure(&err) {
                        Failure::Refused => {
                            if first_attempt {
                                item.attempt = None;
                            }
                            let rejected = matches!(
                                err.downcast_ref::<AtlassianError>(),
                                Some(
                                    AtlassianError::CredentialsRejected { .. }
                                        | AtlassianError::OAuthAccountUnverified(_)
                                )
                            );
                            (Verdict::Failed, !rejected)
                        }
                        // A later create could be taken for this one, so
                        // nothing more is sent.
                        Failure::Unclear => (Verdict::Unknown, false),
                    };
                    if deleting.load(Ordering::Relaxed) && maybe_carried_out(&err) {
                        item.attempt = marked.and_then(|marked| marked.attempt);
                    } else if matches!(ready, Ready::Delete(_)) {
                        item.attempt = earlier;
                    }
                    let reason = format!("{err:#}");
                    item.held = Some(reason.clone());
                    store.save_queued(&item)?;
                    Ok((Outcome::new(&item, verdict, Some(reason)), go_on))
                }
            }
        }
        Step::Done { reason, made } => {
            if let (Action::Delete { comment_id, .. }, Some(_)) = (&item.action, &item.attempt) {
                record_delete(store, comment_id, now)?;
            }
            store.remove_queued(&item.id)?;
            if let Some(effect) = effect(&item, made.as_deref()) {
                tell_others(store, &effect)?;
            }
            let outcome = Outcome {
                comment_id: made,
                ..Outcome::new(&item, Verdict::Completed, Some(reason))
            };
            Ok((outcome, true))
        }
        Step::LocalOnly => Ok((Outcome::new(&item, Verdict::LocalOnly, None), true)),
        Step::Held {
            reason,
            on_confluence,
        } => {
            item.held = Some(reason.clone());
            store.save_queued(&item)?;
            let outcome = Outcome {
                body_on_confluence: on_confluence,
                ..Outcome::new(&item, Verdict::Held, Some(reason))
            };
            Ok((outcome, true))
        }
    }
}

/// Carries out `agreed`, the plan the user was shown: only those it said would
/// be sent or completed, each judged again first. The reasons of those it held
/// are kept on them.
///
/// The queue is locked throughout, so of two processes only one sends a
/// change; the other finds it gone.
pub async fn send(
    api: &ConfluenceApi,
    store: &PageStore,
    who: &Sender,
    agreed: &[Outcome],
    now: jiff::Timestamp,
) -> Result<Vec<Outcome>> {
    let locked = store.clone();
    let _lock = tokio::task::spawn_blocking(move || locked.lock_queue())
        .await
        .context("the lock task failed")??;
    // Also for a sender that was not made by `Sender::of`.
    api.require_account(&who.account_id);
    let mut outcomes = Vec::new();
    let mut stopped = false;
    for planned in agreed {
        let found = store
            .queue()?
            .items
            .into_iter()
            .find(|item| item.id == planned.id);
        let Some(mut item) = found else {
            outcomes.push(Outcome {
                result: Verdict::Held,
                reason: Some(NOT_QUEUED.to_string()),
                approval: None,
                ..planned.clone()
            });
            continue;
        };
        match planned.result {
            Verdict::WouldSend | Verdict::WouldComplete if !stopped => {
                let (outcome, go_on) = send_one(api, store, item, who, planned, now).await?;
                stopped = !go_on;
                outcomes.push(outcome);
            }
            Verdict::WouldSend | Verdict::WouldComplete => outcomes.push(Outcome {
                result: Verdict::Held,
                reason: Some("not sent, since the one before it failed".to_string()),
                approval: None,
                ..planned.clone()
            }),
            _ => {
                if planned.result == Verdict::Held && !item.local_only {
                    item.held.clone_from(&planned.reason);
                    store.save_queued(&item)?;
                }
                outcomes.push(planned.clone());
            }
        }
    }
    Ok(outcomes)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
#[path = "confluence_send_tests.rs"]
mod tests;
