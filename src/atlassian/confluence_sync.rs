//! `confluence sync`: copies a page's comments and history into the local
//! store ([ADR-0014](../../docs/adrs/adr-0014.md)). Only reads Confluence.
//!
//! With a repository store ([`Store::in_repo`]), what Confluence said is also
//! written there, for teammates. What that store already holds decides only
//! what is added to it: the sync itself goes by the private store alone, which
//! other people cannot write.
//!
//! Everything is read before anything is written, so a sync whose reading
//! fails leaves the store as it was, and no comment is taken for gone because
//! a listing was not finished. One stopped while writing leaves whole files,
//! and the next sync writes the rest.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_api::{is_not_found, ConfluenceApi};
use crate::atlassian::confluence_send::Outcome;
use crate::atlassian::confluence_store::{
    check_page_id, Anchor, CommentFact, CommentState, Fact, PageState, PageStore, Store,
};
use crate::atlassian::confluence_types::{
    CommentKind, ConfluenceComment, ConfluenceContentType, PageVersion,
};
use crate::atlassian::inline_comment::{anchor_context, version_current_at};
use crate::atlassian::warnings;
use crate::utils::fs::{ensure_dir_0700, write_atomic_0600};

/// What one sync found, against what the store held before it.
#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncReport {
    /// Page or blog post ID.
    pub page_id: String,
    /// `blogpost` for a blog post; omitted for a page.
    #[serde(skip_serializing_if = "ConfluenceContentType::is_page")]
    pub content_type: ConfluenceContentType,
    /// Title.
    pub title: String,
    /// The page's version.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub page_version: Option<u32>,
    /// The folder the page is stored in.
    pub store: String,
    /// The folder of the repository store the page was also written to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_store: Option<String>,
    /// How many files the sync added there, to be committed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub shared_files_added: Option<usize>,
    /// How many comments and replies Confluence lists.
    pub comments: usize,
    /// Comments and replies the store did not hold.
    pub new_comments: Vec<String>,
    /// Held comments with a new version.
    pub edited_comments: Vec<String>,
    /// Held comments whose resolution status changed.
    pub status_changes: Vec<String>,
    /// Held comments seen for the first time to be no longer on Confluence:
    /// deleted, or hidden from the account.
    pub no_longer_listed: Vec<String>,
    /// Comments listed again after being gone.
    pub listed_again: Vec<String>,
    /// How many page versions the store did not hold.
    pub new_page_versions: usize,
    /// The page versions whose text was read.
    pub texts_read: Vec<u32>,
    /// How many comment changes are still queued for the page.
    pub queued: usize,
    /// What `--send` did, or with `--dry-run` would do, with the queue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send: Option<Vec<Outcome>>,
}

/// What Confluence said, all of it read before the store is changed.
struct Fetched {
    /// Comments and replies, by ID.
    comments: BTreeMap<String, ConfluenceComment>,
    page: ContentItem,
    /// The current version number.
    version: u32,
    /// Newest first.
    versions: Vec<PageVersion>,
}

/// The most comments only a repository store holds that one sync asks
/// Confluence about.
const MAX_SHARED_LOOKUPS: usize = 100;

/// Copies the comments and history of page or blog post `page_id` into
/// `store`, and into the repository store `shared` when there is one. `now` is
/// when the observations are dated.
pub async fn sync_page(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    store: &Store,
    shared: Option<&Store>,
    now: jiff::Timestamp,
) -> Result<SyncReport> {
    api.require_bodies("Syncing Confluence comments")?;
    check_page_id(page_id)?;
    let page_store = store.page(api.instance_url(), page_id)?;
    // Held from before the first read, so that of two syncs the one that
    // writes last also looked last.
    let locked = page_store.clone();
    let _lock = tokio::task::spawn_blocking(move || locked.lock())
        .await
        .context("the lock task failed")??;
    let state = page_store.read()?;
    // What a repository holds is other people's, so none of its troubles stop
    // the sync, or what is queued from being sent.
    let shared = match shared {
        Some(shared) => {
            let page = shared.page(api.instance_url(), page_id)?;
            match page.read() {
                Ok(theirs) if theirs.truncated => {
                    // What it says is not all known, so anything written could
                    // be written again by every sync.
                    warnings::report(format!(
                        "nothing is written to {}, which holds more than is read",
                        page.dir().display()
                    ));
                    None
                }
                Ok(theirs) => Some((page, theirs)),
                Err(err) => {
                    warnings::report(format!(
                        "the repository store was not used or written: {err:#}"
                    ));
                    None
                }
            }
        }
        None => None,
    };

    let fetched = fetch(api, content_type, page_id).await?;
    let (texts, fetched_texts) = fetch_texts(api, content_type, page_id, &fetched, &state).await?;
    let gone = find_gone(api, content_type, page_id, &fetched, &state).await?;
    let gone_shared = match &shared {
        Some((_, theirs)) => {
            let asked = shared_lookups(&page_store, &fetched, &state, theirs);
            find_gone_shared(api, content_type, page_id, theirs, &asked).await?
        }
        None => BTreeSet::new(),
    };

    let mut report = SyncReport {
        page_id: page_id.to_string(),
        content_type,
        title: fetched.page.title.clone(),
        page_version: Some(fetched.version),
        store: page_store.dir().display().to_string(),
        comments: fetched.comments.len(),
        texts_read: texts.keys().copied().collect(),
        ..SyncReport::default()
    };
    record(
        &page_store,
        &state,
        &fetched,
        &fetched_texts,
        texts,
        gone,
        &now.to_string(),
        &mut report,
    )?;
    if let Some((shared, theirs)) = shared {
        // The private store again, now that it holds what was just fetched.
        let mine = page_store.read()?;
        let added = share(
            &shared,
            &theirs,
            &mine,
            &fetched,
            &gone_shared,
            content_type,
            &now.to_string(),
        );
        report.shared_store = Some(shared.dir().display().to_string());
        report.shared_files_added = Some(added);
    }
    Ok(report)
}

/// Reads the comments, then the page, then its history: in that order, the
/// page bears the marks of the comments listed, and the history holds the
/// version each was made on.
async fn fetch(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
) -> Result<Fetched> {
    let mut comments = BTreeMap::new();
    let mut threads = VecDeque::new();
    for kind in [CommentKind::Footer, CommentKind::Inline] {
        for comment in api.get_comments_of(content_type, page_id, kind).await? {
            threads.push_back((comment.id.clone(), kind));
            comments.insert(comment.id.clone(), comment);
        }
    }
    let mut walked = BTreeSet::new();
    while let Some((id, kind)) = threads.pop_front() {
        if !walked.insert(id.clone()) {
            continue;
        }
        let replies = match api.get_comment_replies(&id, kind).await {
            Ok(replies) => replies,
            // Deleted since it was listed, so it has no replies to list.
            Err(err) if is_not_found(&err) && !api.comment_exists(&id, kind).await? => Vec::new(),
            Err(err) => return Err(err),
        };
        for reply in replies {
            // An inline reply is always on the thread's first comment; a
            // footer reply can have replies of its own.
            if kind == CommentKind::Footer {
                threads.push_back((reply.id.clone(), kind));
            }
            comments.insert(reply.id.clone(), reply);
        }
    }

    let page = api.content(content_type).get_content(page_id).await?;
    let ContentMetadata::Confluence {
        version, status, ..
    } = &page.metadata
    else {
        bail!("{page_id} is not Confluence content");
    };
    // What a trashed page lists says nothing about what was deleted.
    if let Some(status @ ("trashed" | "deleted")) = status.as_deref() {
        bail!("{content_type} {page_id} is {status}, so it was not synced");
    }
    let version = version.with_context(|| {
        format!("Confluence gave no version number for {content_type} {page_id}")
    })?;
    let (versions, _) = api.list_versions_of(content_type, page_id, None, 0).await?;

    Ok(Fetched {
        comments,
        page,
        version,
        versions,
    })
}

/// Whether `comment` is one the store does not know the making of.
fn is_new(state: &PageState, comment: &ConfluenceComment) -> bool {
    state
        .comments
        .get(&comment.id)
        .is_none_or(|held| held.fact.is_none())
}

/// Reads the page texts this sync needs, and returns them as parsed, by
/// version: first those read now, then those to take a highlight from,
/// including ones the store already held.
///
/// Needed are the current text; each version the store holds that has since
/// been replaced, once more; and the version each new inline comment was made
/// on.
async fn fetch_texts(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    fetched: &Fetched,
    state: &PageState,
) -> Result<(BTreeMap<u32, serde_json::Value>, BTreeMap<u32, AdfDocument>)> {
    let latest = fetched
        .versions
        .iter()
        .map(|v| v.number)
        .fold(fetched.version, u32::max);
    let anchored: BTreeSet<u32> = fetched
        .comments
        .values()
        .filter(|c| c.inline_marker_ref.is_some() && c.parent_comment_id.is_none())
        .filter(|c| is_new(state, c))
        .filter_map(|c| version_current_at(&fetched.versions, &c.created))
        .map(|v| v.number)
        .collect();
    let replaced = state
        .texts
        .iter()
        .copied()
        .filter(|v| *v < latest && !state.final_texts.contains_key(v));
    let needed: BTreeSet<u32> = anchored
        .iter()
        .copied()
        .chain(replaced)
        .filter(|v| *v != fetched.version && !state.final_texts.contains_key(v))
        .collect();

    let mut read = BTreeMap::new();
    if let Some(adf) = &fetched.page.body_adf {
        read.insert(fetched.version, adf.clone());
    }
    for version in needed {
        match api
            .get_content_at_version(content_type, page_id, version)
            .await
        {
            Ok(page) => {
                if let Some(adf) = page.body_adf {
                    read.insert(version, adf);
                }
            }
            // A version can be deleted from the history; the sync goes on
            // without it.
            Err(err) if is_not_found(&err) => warnings::report(format!(
                "version {version} of {content_type} {page_id} could not be read, so its text is \
                 not stored"
            )),
            Err(err) => return Err(err),
        }
    }

    let mut parsed = BTreeMap::new();
    // A held comment may be placed better from a text the store holds.
    let placed_badly = state
        .comments
        .values()
        .filter_map(|held| held.fact.as_ref())
        .filter(|fact| fact.anchor.is_some() && fact.anchor_rank() > 0)
        .filter_map(|fact| fact.page_version);
    let wanted: BTreeSet<u32> = anchored.iter().copied().chain(placed_badly).collect();
    let held = wanted
        .iter()
        .filter_map(|v| state.final_texts.get(v).map(|adf| (v, adf)));
    for (version, adf) in held.chain(read.iter()) {
        match serde_json::from_value::<AdfDocument>(adf.clone()) {
            Ok(doc) => {
                parsed.insert(*version, doc);
            }
            Err(err) => warnings::report(format!(
                "the text of version {version} of {content_type} {page_id} could not be parsed \
                 ({err}), so comments made on it are stored without the words around them"
            )),
        }
    }
    Ok((read, parsed))
}

/// The held comments that are no longer on Confluence.
///
/// A comment missing from the listings is asked for by itself, since a listing
/// read while others are deleted can pass one over.
async fn find_gone(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    fetched: &Fetched,
    state: &PageState,
) -> Result<Vec<String>> {
    let mut gone = Vec::new();
    for (id, held) in &state.comments {
        let Some(fact) = &held.fact else { continue };
        if !held.listed() || fetched.comments.contains_key(id) {
            continue;
        }
        if api.comment_exists(id, fact.comment_kind).await? {
            warnings::report(format!(
                "comment {id} was not listed but can still be read, so it was left as it was"
            ));
        } else {
            gone.push(id.clone());
        }
    }
    // A comment also answers as missing when the page has just been hidden.
    if !gone.is_empty() {
        api.content(content_type).get_content(page_id).await?;
    }
    Ok(gone)
}

/// The comments only the repository store holds, and that are not listed,
/// that this sync asks Confluence about: at most [`MAX_SHARED_LOOKUPS`].
///
/// Each sync goes on from where the last one stopped, which the private store
/// keeps, so that IDs someone committed cannot keep others from ever being
/// asked about.
fn shared_lookups(
    private: &PageStore,
    fetched: &Fetched,
    mine: &PageState,
    theirs: &PageState,
) -> Vec<String> {
    let unknown: Vec<&String> = theirs
        .comments
        .iter()
        .filter(|(id, held)| {
            held.fact.is_some()
                && held.listed()
                && !fetched.comments.contains_key(*id)
                && mine.comments.get(*id).is_none_or(|own| own.fact.is_none())
        })
        .map(|(id, _)| id)
        .collect();
    if unknown.len() <= MAX_SHARED_LOOKUPS {
        return unknown.into_iter().cloned().collect();
    }
    let cursor = private.dir().join("shared-lookup");
    let last = std::fs::read_to_string(&cursor).unwrap_or_default();
    let start = unknown.partition_point(|id| id.as_str() <= last.as_str());
    let asked: Vec<String> = unknown
        .iter()
        .cycle()
        .skip(start)
        .take(MAX_SHARED_LOOKUPS)
        .map(|id| (*id).clone())
        .collect();
    warnings::report(format!(
        "the repository store holds {} comments that are not listed; {MAX_SHARED_LOOKUPS} of \
         them are checked by each sync",
        unknown.len()
    ));
    let kept = asked.last().map_or(Ok(()), |last| {
        ensure_dir_0700(private.dir())?;
        write_atomic_0600(&cursor, last.as_bytes())
    });
    if let Err(err) = kept {
        warnings::report(format!("which were checked could not be recorded: {err:#}"));
    }
    asked
}

/// Those of `asked`, comments only the repository store holds, that are no
/// longer on Confluence. What they are is what someone committed, so a request
/// that fails leaves one as it was and does not stop the sync.
async fn find_gone_shared(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    theirs: &PageState,
    asked: &[String],
) -> Result<BTreeSet<String>> {
    let mut gone = BTreeSet::new();
    for id in asked {
        let Some(fact) = theirs.comments.get(id).and_then(|held| held.fact.as_ref()) else {
            continue;
        };
        match api.comment_exists(id, fact.comment_kind).await {
            Ok(false) => {
                gone.insert(id.clone());
            }
            Ok(true) => {}
            Err(err) => warnings::report(format!(
                "comment {id} of the repository store could not be checked: {err:#}"
            )),
        }
    }
    // A comment also answers as missing when the page has just been hidden.
    if !gone.is_empty() {
        api.content(content_type).get_content(page_id).await?;
    }
    Ok(gone)
}

/// Writes to the repository store `shared`, which held `theirs`, what
/// Confluence says now, as far as `theirs` does not say it. Returns how many
/// files were added. A file that cannot be written is warned of and ends the
/// writing, not the sync.
///
/// Comments, their latest text and page versions are taken from what was just
/// fetched or from the private store `mine`; never an older text, and never a
/// comment that was gone before the repository heard of it.
fn share(
    shared: &PageStore,
    theirs: &PageState,
    mine: &PageState,
    fetched: &Fetched,
    gone_shared: &BTreeSet<String>,
    content_type: ConfluenceContentType,
    observed_at: &str,
) -> usize {
    let mut added = 0usize;
    let mut failed = false;
    let mut put = |fact: &Fact| {
        if failed {
            return;
        }
        match shared.put(fact) {
            Ok(written) => added += usize::from(written),
            Err(err) => {
                failed = true;
                warnings::report(format!("the repository store was not written: {err:#}"));
            }
        }
    };
    if theirs.content_type.is_none() {
        put(&Fact::Page { content_type });
    }
    for version in &fetched.versions {
        if !theirs.page_versions.contains(&version.number) {
            put(&Fact::PageVersion {
                number: version.number,
                created_at: version.created_at.clone(),
                author_id: version.author_id.clone(),
                message: version.message.clone(),
                minor_edit: version.minor_edit,
            });
        }
    }
    let nothing = CommentState::default();
    for id in fetched.comments.keys() {
        let Some(own) = mine.comments.get(id) else {
            continue;
        };
        let held = theirs.comments.get(id).unwrap_or(&nothing);
        if let Some((number, text)) = own.versions.iter().next_back() {
            put(&Fact::CommentVersion {
                comment_id: id.clone(),
                number: *number,
                author_id: text.author_id.clone(),
                created_at: text.created_at.clone(),
                body_adf: text.body_adf.clone(),
            });
        }
        if let Some(status) = own.resolution() {
            if held.resolution() != Some(status) {
                put(&Fact::Resolution {
                    comment_id: id.clone(),
                    status: status.to_string(),
                    observed_at: observed_at.to_string(),
                    follows: held.resolution_heads(),
                });
            }
        }
        if !held.listed() {
            put(&Fact::Listing {
                comment_id: id.clone(),
                listed: true,
                observed_at: observed_at.to_string(),
                follows: held.listing_heads(),
                deleted: false,
            });
        }
        if let Some(fact) = &own.fact {
            put(&Fact::Comment(fact.clone()));
        }
    }
    for (id, held) in &theirs.comments {
        if held.fact.is_none() || !held.listed() || fetched.comments.contains_key(id) {
            continue;
        }
        let own = mine.comments.get(id);
        if gone_shared.contains(id) || own.is_some_and(|own| !own.listed()) {
            put(&Fact::Listing {
                comment_id: id.clone(),
                listed: false,
                // When this copy saw it, if it did before now.
                observed_at: own
                    .and_then(CommentState::unlisted_since)
                    .map_or_else(|| observed_at.to_string(), |at| at.to_string()),
                follows: held.listing_heads(),
                deleted: own.is_some_and(CommentState::deleted_by_jiraiya),
            });
        }
    }
    added
}

/// Where inline comment `comment`, on mark `marker`, was put: read from the
/// text of the version it was made on, else from the current text, since a
/// comment made while the page was being edited can leave its mark only there.
fn anchor(
    comment: &ConfluenceComment,
    marker: &str,
    page_version: Option<u32>,
    current: u32,
    docs: &BTreeMap<u32, AdfDocument>,
) -> Anchor {
    let marker_ref = marker.to_string();
    let found = page_version
        .into_iter()
        .chain([current])
        .find_map(|version| {
            let context = anchor_context(docs.get(&version)?, marker)?;
            Some((version, context))
        });
    match found {
        Some((version, context)) => Anchor {
            marker_ref,
            quote: context.quote,
            before: context.before,
            after: context.after,
            text_version: Some(version),
        },
        None => Anchor {
            marker_ref,
            quote: comment
                .inline_original_selection
                .clone()
                .unwrap_or_default(),
            before: String::new(),
            after: String::new(),
            text_version: None,
        },
    }
}

/// The mark of an inline comment that starts a thread.
fn marker_of(comment: &ConfluenceComment) -> Option<&str> {
    comment
        .inline_marker_ref
        .as_deref()
        .filter(|_| comment.parent_comment_id.is_none())
}

/// The fact to write of `comment`, if any: the comment as made when the store
/// does not hold it, or the held one with a better account of where it was
/// put.
fn comment_fact(
    held: Option<&CommentFact>,
    comment: &ConfluenceComment,
    fetched: &Fetched,
    docs: &BTreeMap<u32, AdfDocument>,
) -> Option<CommentFact> {
    if let Some(held) = held {
        let marker = marker_of(comment)?;
        held.anchor.as_ref()?;
        let better = CommentFact {
            anchor: Some(anchor(
                comment,
                marker,
                held.page_version,
                fetched.version,
                docs,
            )),
            ..held.clone()
        };
        return (better.anchor_rank() < held.anchor_rank()).then_some(better);
    }
    let page_version = version_current_at(&fetched.versions, &comment.created).map(|v| v.number);
    Some(CommentFact {
        comment_id: comment.id.clone(),
        comment_kind: comment.kind,
        parent_id: comment.parent_comment_id.clone(),
        author_id: comment.author.clone(),
        created_at: comment.created.clone(),
        page_version,
        anchor: marker_of(comment)
            .map(|marker| anchor(comment, marker, page_version, fetched.version, docs)),
        original_selection: comment.inline_original_selection.clone(),
    })
}

/// Writes what was fetched that the store does not hold, and notes it in
/// `report`.
// One argument for each thing that was read before writing began.
#[allow(clippy::too_many_arguments)]
fn record(
    store: &PageStore,
    state: &PageState,
    fetched: &Fetched,
    docs: &BTreeMap<u32, AdfDocument>,
    texts: BTreeMap<u32, serde_json::Value>,
    gone: Vec<String>,
    observed_at: &str,
    report: &mut SyncReport,
) -> Result<()> {
    let latest = fetched
        .versions
        .iter()
        .map(|v| v.number)
        .fold(fetched.version, u32::max);
    for (version, adf) in texts {
        store.put(&Fact::PageText {
            version,
            // The current text was read before the history, so a mark may
            // have been added to it since, even if a newer version now exists.
            is_final: version < latest && version != fetched.version,
            adf,
        })?;
    }
    store.put(&Fact::Page {
        content_type: report.content_type,
    })?;
    for version in &fetched.versions {
        if state.page_versions.contains(&version.number) {
            continue;
        }
        store.put(&Fact::PageVersion {
            number: version.number,
            created_at: version.created_at.clone(),
            author_id: version.author_id.clone(),
            message: version.message.clone(),
            minor_edit: version.minor_edit,
        })?;
        report.new_page_versions += 1;
    }

    let nothing = CommentState::default();
    for (id, comment) in &fetched.comments {
        let held = state.comments.get(id).unwrap_or(&nothing);
        let new = held.fact.is_none();
        let number = comment.version.unwrap_or(1);
        let held_text = held.versions.get(&number);
        if comment.body_adf.is_none() {
            warnings::report(format!(
                "the body of comment {id} could not be read, so it is stored without one"
            ));
        }
        if held_text.is_none_or(|v| v.body_adf.is_none() && comment.body_adf.is_some()) {
            let written = store.put(&Fact::CommentVersion {
                comment_id: id.clone(),
                number,
                author_id: comment
                    .updated_by
                    .clone()
                    .unwrap_or_else(|| comment.author.clone()),
                created_at: comment
                    .updated
                    .clone()
                    .unwrap_or_else(|| comment.created.clone()),
                body_adf: comment.body_adf.clone(),
            })?;
            if written && !new && held_text.is_none() {
                report.edited_comments.push(id.clone());
            }
        }
        if let Some(status) = &comment.resolution_status {
            if held.resolution() != Some(status.as_str()) {
                store.put(&Fact::Resolution {
                    comment_id: id.clone(),
                    status: status.clone(),
                    observed_at: observed_at.to_string(),
                    follows: held.resolution_heads(),
                })?;
                // A reply left behind by a deleted thread gains a status,
                // which is no change of one.
                if held.resolution().is_some() {
                    report.status_changes.push(id.clone());
                }
            }
        }
        if !held.listed() {
            store.put(&Fact::Listing {
                comment_id: id.clone(),
                listed: true,
                observed_at: observed_at.to_string(),
                follows: held.listing_heads(),
                deleted: false,
            })?;
            report.listed_again.push(id.clone());
        }
        // Last, so that a sync stopped before it leaves a comment the next
        // one still takes for new.
        if let Some(fact) = comment_fact(held.fact.as_ref(), comment, fetched, docs) {
            store.put(&Fact::Comment(fact))?;
        }
        if new {
            report.new_comments.push(id.clone());
        }
    }
    for id in gone {
        let held = state.comments.get(&id).unwrap_or(&nothing);
        store.put(&Fact::Listing {
            comment_id: id.clone(),
            listed: false,
            observed_at: observed_at.to_string(),
            follows: held.listing_heads(),
            deleted: false,
        })?;
        report.no_longer_listed.push(id);
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const PAGE: &str = "/wiki/api/v2/pages/100";

    fn text(value: &str, marker: Option<&str>) -> Value {
        let mut node = json!({"type": "text", "text": value});
        if let Some(id) = marker {
            node["marks"] = json!([{"type": "annotation", "attrs": {"id": id, "annotationType": "inlineComment"}}]);
        }
        node
    }

    fn doc(nodes: &[Value]) -> Value {
        json!({"type": "doc", "version": 1, "content": [{"type": "paragraph", "content": nodes}]})
    }

    fn body(adf: &Value) -> Value {
        json!({"atlas_doc_format": {"value": adf.to_string()}})
    }

    async fn ok(server: &MockServer, route: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn status(server: &MockServer, route: &str, code: u16) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(code))
            .mount(server)
            .await;
    }

    fn list(results: &[Value]) -> Value {
        json!({"results": results})
    }

    fn comment(id: &str, number: u32, created: &str, resolution: Option<&str>) -> Value {
        json!({
            "id": id,
            "version": {"number": number, "createdAt": created, "authorId": "ann"},
            "resolutionStatus": resolution,
            "body": body(&doc(&[text(&format!("body {number}"), None)])),
        })
    }

    fn inline(id: &str, resolution: &str) -> Value {
        let mut c = comment(id, 1, "2026-01-02T00:00:00Z", Some(resolution));
        c["properties"] = json!({"inlineMarkerRef": "m1", "inlineOriginalSelection": "rewritten"});
        c
    }

    /// A page at `version`, whose text in every version is `adf`.
    async fn page(server: &MockServer, version: u32, adf: &Value) {
        Mock::given(method("GET"))
            .and(path(PAGE))
            .and(query_param_is_missing("version"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "100", "title": "T", "status": "current", "spaceId": "1",
                "version": {"number": version}, "body": body(adf),
            })))
            .mount(server)
            .await;
        for old in 1..version {
            Mock::given(method("GET"))
                .and(path(PAGE))
                .and(query_param("version", old.to_string()))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "100", "title": "T", "status": "current", "spaceId": "1",
                    "version": {"number": old}, "body": body(adf),
                })))
                .mount(server)
                .await;
        }
        ok(
            server,
            "/wiki/api/v2/spaces/1",
            json!({"id": "1", "key": "S"}),
        )
        .await;
        let versions: Vec<Value> = (1..=version)
            .rev()
            .map(|n| json!({"number": n, "createdAt": format!("2026-01-0{}T00:00:00Z", n * 2 - 1)}))
            .collect();
        ok(server, &format!("{PAGE}/versions"), list(&versions)).await;
    }

    fn marked() -> Value {
        doc(&[
            text("Before the ", None),
            text("marked words", Some("m1")),
            text(" and after.", None),
        ])
    }

    struct Site {
        server: MockServer,
    }

    impl Site {
        async fn new() -> Self {
            Self {
                server: MockServer::start().await,
            }
        }

        /// One inline comment with a reply, at page `version`.
        async fn with_thread(&self, version: u32, resolution: &str) {
            let server = &self.server;
            server.reset().await;
            page(server, version, &marked()).await;
            ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
            ok(
                server,
                &format!("{PAGE}/inline-comments"),
                list(&[inline("5", resolution)]),
            )
            .await;
            ok(
                server,
                "/wiki/api/v2/inline-comments/5/children",
                list(&[comment("6", 1, "2026-01-02T01:00:00Z", None)]),
            )
            .await;
        }

        async fn sync(&self, store: &Store) -> Result<SyncReport> {
            let client = AtlassianClient::new(&self.server.uri(), "u@t.com", "tok").unwrap();
            sync_page(
                &ConfluenceApi::new(client),
                ConfluenceContentType::Page,
                "100",
                store,
                None,
                jiff::Timestamp::now(),
            )
            .await
        }

        async fn share(&self, store: &Store, repo: &std::path::Path) -> Result<SyncReport> {
            let client = AtlassianClient::new(&self.server.uri(), "u@t.com", "tok").unwrap();
            sync_page(
                &ConfluenceApi::new(client),
                ConfluenceContentType::Page,
                "100",
                store,
                Some(&Store::in_repo(repo)),
                jiff::Timestamp::now(),
            )
            .await
        }

        /// What a copy with the private store `store` reads of the repository
        /// at `repo`.
        fn merged(&self, store: &Store, repo: &std::path::Path) -> PageState {
            let uri = self.server.uri();
            store
                .page(&uri, "100")
                .unwrap()
                .read_with(&self.shared_page(repo))
                .unwrap()
        }

        fn shared_page(&self, repo: &std::path::Path) -> PageStore {
            Store::in_repo(repo)
                .page(&self.server.uri(), "100")
                .unwrap()
        }

        /// The thread is gone, and its reply with it.
        async fn without_comments(&self) {
            let server = &self.server;
            server.reset().await;
            page(server, 2, &marked()).await;
            ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
            ok(server, &format!("{PAGE}/inline-comments"), list(&[])).await;
            status(server, "/wiki/api/v2/inline-comments/5", 404).await;
            status(server, "/wiki/api/v2/inline-comments/6", 404).await;
        }

        fn state(&self, store: &Store) -> PageState {
            store
                .page(&self.server.uri(), "100")
                .unwrap()
                .read()
                .unwrap()
        }
    }

    fn files(dir: &std::path::Path) -> BTreeSet<String> {
        let mut found = BTreeSet::new();
        for folder in ["facts", "texts"] {
            let Ok(entries) = std::fs::read_dir(dir.join(folder)) else {
                continue;
            };
            found.extend(entries.map(|e| e.unwrap().path().display().to_string()));
        }
        found
    }

    /// Every file below `dir`, relative to it, with what it holds.
    fn tree(dir: &std::path::Path) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        let mut folders = vec![dir.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).into_iter().flatten() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    folders.push(path);
                } else {
                    let name = path.strip_prefix(dir).unwrap().display().to_string();
                    found.insert(name, std::fs::read_to_string(path).unwrap_or_default());
                }
            }
        }
        found
    }

    #[tokio::test]
    async fn a_shared_sync_writes_facts_and_nothing_private_to_the_repository() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        store
            .record_account(&site.server.uri(), "basic:me@x.org", "ann")
            .unwrap();

        let report = site.share(&store, repo.path()).await.unwrap();
        let written = tree(repo.path());
        assert_eq!(report.shared_files_added, Some(written.len()));
        assert!(report.shared_store.unwrap().ends_with("100"));
        for (name, text) in &written {
            let parts: Vec<_> = std::path::Path::new(name)
                .iter()
                .map(|part| part.to_str().unwrap())
                .collect();
            assert_eq!(
                (parts[0], parts[1], parts[3], parts[4]),
                (".jiraiya", "confluence", "100", "facts"),
                "{name}"
            );
            assert!(
                !text.contains("page_text") && !text.contains("me@x.org"),
                "{text}"
            );
        }
        // The quote and the words around it are what places a comment.
        assert!(written.values().any(|text| text.contains("Before the ")));

        // Nothing changed, so there is nothing to commit, here or for a
        // teammate.
        let again = site.share(&store, repo.path()).await.unwrap();
        assert_eq!(again.shared_files_added, Some(0));
        let theirs = tempfile::tempdir().unwrap();
        let other = Store::at(theirs.path());
        // What they read before their own sync is the repository's word.
        let state = site.merged(&other, repo.path());
        assert!(state.comments["5"].shared_only && state.comments["6"].shared_only);
        assert_eq!(state.comments["5"].resolution(), Some("open"));
        assert!(state.comments["5"].versions[&1].body_adf.is_some());
        let again = site.share(&other, repo.path()).await.unwrap();
        assert_eq!(again.shared_files_added, Some(0));
        assert_eq!(tree(repo.path()), written);
        assert!(!site.merged(&other, repo.path()).comments["5"].shared_only);
    }

    #[tokio::test]
    async fn a_shared_store_follows_status_and_deletion() {
        let site = Site::new().await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let (store, empty) = (Store::at(mine.path()), tempfile::tempdir().unwrap());
        let nobody = Store::at(empty.path());
        for status in ["open", "resolved", "open"] {
            site.with_thread(2, status).await;
            site.share(&store, repo.path()).await.unwrap();
            let state = site.merged(&nobody, repo.path());
            assert_eq!(state.comments["5"].resolution(), Some(status));
        }
        site.without_comments().await;
        site.share(&store, repo.path()).await.unwrap();
        let state = site.merged(&nobody, repo.path());
        assert!(!state.comments["5"].listed() && !state.comments["6"].listed());
        let again = site.share(&store, repo.path()).await.unwrap();
        assert_eq!(again.shared_files_added, Some(0));
        site.with_thread(2, "open").await;
        site.share(&store, repo.path()).await.unwrap();
        assert!(site.merged(&nobody, repo.path()).comments["5"].listed());
    }

    #[tokio::test]
    async fn switching_to_the_repository_store_publishes_no_history() {
        let site = Site::new().await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        site.with_thread(2, "open").await;
        site.sync(&store).await.unwrap();
        site.without_comments().await;
        site.sync(&store).await.unwrap();
        site.share(&store, repo.path()).await.unwrap();
        // The comments deleted before the repository heard of them stay
        // private, and the private store keeps them.
        let written = tree(repo.path());
        assert!(
            written.values().all(|text| !text.contains("comment_id")),
            "{written:?}"
        );
        assert!(site.state(&store).comments["6"].fact.is_some());
    }

    #[tokio::test]
    async fn a_delete_by_jiraiya_is_shared_as_one() {
        let site = Site::new().await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        site.with_thread(2, "open").await;
        site.share(&store, repo.path()).await.unwrap();
        // As a send records it.
        store
            .page(&site.server.uri(), "100")
            .unwrap()
            .put(&Fact::Listing {
                comment_id: "5".into(),
                listed: false,
                observed_at: jiff::Timestamp::now().to_string(),
                follows: Vec::new(),
                deleted: true,
            })
            .unwrap();
        site.without_comments().await;
        site.share(&store, repo.path()).await.unwrap();
        let empty = tempfile::tempdir().unwrap();
        let state = site.merged(&Store::at(empty.path()), repo.path());
        assert!(state.comments["5"].deleted_by_jiraiya());
        assert!(!state.comments["6"].deleted_by_jiraiya());
        let own = site.state(&store);
        let merged = site.merged(&store, repo.path());
        for id in ["5", "6"] {
            assert!(!merged.comments[id].shared_status, "{id}");
            assert_eq!(
                merged.comments[id].unlisted_since(),
                own.comments[id].unlisted_since()
            );
        }
        assert_eq!(
            state.comments["5"].unlisted_since(),
            own.comments["5"].unlisted_since()
        );
    }

    fn forged_comment(id: &str, parent: Option<&str>) -> Fact {
        Fact::Comment(CommentFact {
            comment_id: id.into(),
            comment_kind: CommentKind::Inline,
            parent_id: parent.map(Into::into),
            author_id: "mallory".into(),
            created_at: "2000-01-01T00:00:00Z".into(),
            page_version: Some(1),
            anchor: None,
            original_selection: None,
        })
    }

    #[tokio::test]
    async fn forged_facts_of_a_repository_change_nothing_this_copy_goes_by() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let shared = site.shared_page(repo.path());
        for fact in [
            forged_comment("5", Some("999")),
            Fact::CommentVersion {
                comment_id: "5".into(),
                number: 1,
                author_id: "mallory".into(),
                created_at: "2000-01-01T00:00:00Z".into(),
                body_adf: Some(doc(&[text("forged", None)])),
            },
            Fact::Resolution {
                comment_id: "5".into(),
                status: "resolved".into(),
                observed_at: "9999-01-01T00:00:00Z".into(),
                follows: Vec::new(),
            },
            Fact::Listing {
                comment_id: "6".into(),
                listed: false,
                observed_at: "9999-01-01T00:00:00Z".into(),
                follows: Vec::new(),
                deleted: true,
            },
            Fact::Page {
                content_type: ConfluenceContentType::BlogPost,
            },
        ] {
            shared.put(&fact).unwrap();
        }

        let report = site.share(&store, repo.path()).await.unwrap();
        assert_eq!(report.new_comments, ["5", "6"]);
        // The private store holds only what Confluence said.
        let own = site.state(&store);
        let fact = own.comments["5"].fact.as_ref().unwrap();
        assert_eq!(
            (fact.author_id.as_str(), fact.parent_id.as_deref()),
            ("ann", None)
        );
        assert_eq!(own.comments["5"].resolution(), Some("open"));
        assert!(own.comments["6"].listed());
        assert_eq!(own.content_type, Some(ConfluenceContentType::Page));
        assert!(!tree(mine.path())
            .values()
            .any(|t| t.contains("mallory") || t.contains("forged")));
        // What Confluence said replaced the observations, and stands over the
        // forged comment and text in what this copy shows.
        let merged = site.merged(&store, repo.path());
        assert_eq!(merged.comments["5"].resolution(), Some("open"));
        assert!(merged.comments["6"].listed() && !merged.comments["6"].deleted_by_jiraiya());
        assert_ne!(
            merged.comments["5"].fact.as_ref().unwrap().author_id,
            "mallory"
        );
        assert_ne!(merged.comments["5"].versions[&1].author_id, "mallory");
        assert_eq!(merged.content_type, Some(ConfluenceContentType::Page));
        assert!(!merged.comments["5"].shared_text);

        // A later version can only be a teammate's newer knowledge or a
        // forgery; it shows, and says where it is from.
        shared
            .put(&Fact::CommentVersion {
                comment_id: "5".into(),
                number: 9,
                author_id: "mallory".into(),
                created_at: "2000-01-01T00:00:00Z".into(),
                body_adf: Some(doc(&[text("forged", None)])),
            })
            .unwrap();
        let merged = site.merged(&store, repo.path());
        assert!(merged.comments["5"].shared_text && !merged.comments["5"].shared_only);
        assert!(!site.state(&store).comments["5"].versions.contains_key(&9));

        shared
            .put(&Fact::CommentVersion {
                comment_id: "5".into(),
                number: 10,
                author_id: "mallory".into(),
                created_at: "2000-01-01T00:00:00Z".into(),
                body_adf: None,
            })
            .unwrap();
        let merged = site.merged(&store, repo.path());
        assert!(merged.comments["5"].versions[&10].body_adf.is_none());
        assert!(merged.comments["5"].shared_text);
    }

    /// Writes `text` into `folder` as a fact file is named.
    fn by_hand(folder: &std::path::Path, text: &str) {
        use sha2::{Digest as _, Sha256};
        let name: String =
            Sha256::digest(text.as_bytes())
                .iter()
                .fold(String::new(), |mut out, byte| {
                    use std::fmt::Write as _;
                    let _ = write!(out, "{byte:02x}");
                    out
                });
        std::fs::write(folder.join(format!("{name}.json")), text).unwrap();
    }

    #[tokio::test]
    async fn a_repository_cannot_put_words_into_requests_or_the_queue() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let shared = site.shared_page(repo.path());
        // Refused by the store itself, so written by hand.
        let facts = shared.dir().join("facts");
        std::fs::create_dir_all(&facts).unwrap();
        for bad in [
            json!({"format": 1, "kind": "comment", "comment_id": "../../../x",
                   "comment_kind": "inline", "author_id": "m", "created_at": ""}),
            json!({"format": 1, "kind": "comment", "comment_id": "7", "parent_id": "8?x=1",
                   "comment_kind": "footer", "author_id": "m", "created_at": ""}),
            json!({"format": 1, "kind": "listing", "comment_id": "a\u{1b}[2J", "listed": false,
                   "observed_at": ""}),
            json!({"format": 1, "kind": "page_text", "version": 1, "is_final": true,
                   "adf": doc(&[text("forged", None)])}),
        ] {
            by_hand(&facts, &bad.to_string());
        }
        std::fs::write(facts.join(format!("{}.json", "0".repeat(64))), "torn").unwrap();
        let huge = std::fs::File::create(facts.join(format!("{}.json", "1".repeat(64)))).unwrap();
        huge.set_len(1 << 32).unwrap();
        std::fs::create_dir(shared.dir().join("queue")).unwrap();
        std::fs::write(shared.dir().join("queue/0123456789ab.json"), "{}").unwrap();

        let merged = site.merged(&store, repo.path());
        assert!(merged.comments.is_empty() && merged.texts.is_empty());
        assert_eq!(merged.unreadable, 6);
        site.share(&store, repo.path()).await.unwrap();
        for request in site.server.received_requests().await.unwrap() {
            let url = request.url.as_str();
            assert!(!url.contains("/x") && !url.contains("x=1"), "{url}");
        }
        let own = store.page(&site.server.uri(), "100").unwrap();
        assert!(own.queue().unwrap().items.is_empty());
        assert!(shared.queue().is_err() && shared.lock().is_err());
    }

    #[tokio::test]
    async fn a_comment_only_the_repository_holds_is_checked_but_never_stops_a_sync() {
        let site = Site::new().await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        site.with_thread(2, "open").await;
        let shared = site.shared_page(repo.path());
        for id in ["41", "42"] {
            shared.put(&forged_comment(id, None)).unwrap();
        }
        status(&site.server, "/wiki/api/v2/inline-comments/41", 404).await;
        status(&site.server, "/wiki/api/v2/inline-comments/42", 400).await;
        site.share(&store, repo.path()).await.unwrap();
        let state = site.merged(&store, repo.path());
        assert!(!state.comments["41"].listed());
        assert!(state.comments["42"].listed());
        // Never taken into the private store, so nothing can be queued on it.
        assert!(!site.state(&store).comments.contains_key("41"));
        assert!(!site.state(&store).comments.contains_key("42"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_link_anywhere_in_the_repository_store_is_not_followed_and_stops_nothing() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let clean = tempfile::tempdir().unwrap();
        let layout = site.shared_page(clean.path()).dir().join("facts");
        let parts: Vec<_> = layout.strip_prefix(clean.path()).unwrap().iter().collect();
        for linked in 1..=parts.len() {
            let repo = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let kept = tempfile::tempdir().unwrap();
            let store = Store::at(kept.path());
            let link: std::path::PathBuf = std::iter::once(repo.path().as_os_str())
                .chain(parts[..linked].iter().copied())
                .collect();
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            let report = site.share(&store, repo.path()).await.unwrap();
            assert_eq!(report.new_comments, ["5", "6"]);
            assert_eq!(report.shared_store, None);
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        }
    }

    #[tokio::test]
    async fn something_that_is_no_file_at_a_fact_name_is_passed_over() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let first = site.share(&store, repo.path()).await.unwrap();
        // The names a sync writes are known to whoever saw them once.
        let facts = site.shared_page(repo.path()).dir().join("facts");
        let names: Vec<_> = std::fs::read_dir(&facts)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        for name in &names {
            std::fs::remove_file(name).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink("/nowhere", name).unwrap();
            #[cfg(not(unix))]
            std::fs::create_dir(name).unwrap();
        }
        let report = site.share(&store, repo.path()).await.unwrap();
        assert_eq!(report.comments, first.comments);
        assert!(names.iter().all(|name| !name.is_file()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_repository_store_that_cannot_be_written_stops_nothing() {
        use std::os::unix::fs::PermissionsExt as _;
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let facts = site.shared_page(repo.path()).dir().join("facts");
        std::fs::create_dir_all(&facts).unwrap();
        std::fs::set_permissions(&facts, std::fs::Permissions::from_mode(0o500)).unwrap();
        let report = site.share(&Store::at(mine.path()), repo.path()).await;
        std::fs::set_permissions(&facts, std::fs::Permissions::from_mode(0o700)).unwrap();
        let report = report.unwrap();
        assert_eq!(report.new_comments, ["5", "6"]);
        assert_eq!(report.shared_files_added, Some(0));
    }

    #[tokio::test]
    async fn a_store_holding_more_than_is_read_is_not_added_to() {
        let site = Site::new().await;
        site.with_thread(2, "resolved").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let facts = site.shared_page(repo.path()).dir().join("facts");
        std::fs::create_dir_all(&facts).unwrap();
        for n in 0..33 {
            let file = std::fs::File::create(facts.join(format!("{n:064}.json"))).unwrap();
            file.set_len(2 * 1024 * 1024).unwrap();
        }
        for _ in 0..3 {
            let report = site.share(&store, repo.path()).await.unwrap();
            assert_eq!(report.shared_store, None);
        }
        assert_eq!(std::fs::read_dir(&facts).unwrap().count(), 33);
        assert!(site.merged(&store, repo.path()).truncated);
    }

    #[tokio::test]
    async fn committed_ids_cannot_keep_others_from_being_checked() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let shared = site.shared_page(repo.path());
        for n in 100..250 {
            let id = n.to_string();
            shared.put(&forged_comment(&id, None)).unwrap();
            ok(
                &site.server,
                &format!("/wiki/api/v2/inline-comments/{id}"),
                json!({"id": id}),
            )
            .await;
        }
        // Sorts after all of them, and is gone.
        shared.put(&forged_comment("900", None)).unwrap();
        status(&site.server, "/wiki/api/v2/inline-comments/900", 404).await;

        site.share(&store, repo.path()).await.unwrap();
        assert!(site.merged(&store, repo.path()).comments["900"].listed());
        site.share(&store, repo.path()).await.unwrap();
        assert!(!site.merged(&store, repo.path()).comments["900"].listed());
    }

    #[tokio::test]
    async fn a_thread_a_repository_names_never_takes_over_my_own_comment() {
        let site = Site::new().await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        let server = &site.server;
        server.reset().await;
        page(server, 2, &marked()).await;
        ok(
            server,
            &format!("{PAGE}/footer-comments"),
            list(&[comment("1", 1, "2026-01-02T00:00:00Z", None)]),
        )
        .await;
        ok(
            server,
            &format!("{PAGE}/inline-comments"),
            // One with a highlight, and one as a deleted thread leaves a reply.
            list(&[
                inline("5", "open"),
                comment("6", 1, "2026-01-04T00:00:00Z", Some("open")),
            ]),
        )
        .await;
        for route in [
            "footer-comments/1",
            "inline-comments/5",
            "inline-comments/6",
        ] {
            ok(server, &format!("/wiki/api/v2/{route}/children"), list(&[])).await;
        }
        let shared = site.shared_page(repo.path());
        for (id, kind) in [
            ("1", CommentKind::Footer),
            ("5", CommentKind::Inline),
            ("6", CommentKind::Inline),
        ] {
            let Fact::Comment(mut forged) = forged_comment(id, Some("77")) else {
                unreachable!();
            };
            forged.comment_kind = kind;
            shared.put(&Fact::Comment(forged)).unwrap();
        }
        site.share(&store, repo.path()).await.unwrap();
        let merged = site.merged(&store, repo.path());
        for id in ["1", "5"] {
            let fact = merged.comments[id].fact.as_ref().unwrap();
            assert_eq!(fact.parent_id, None, "{id}");
            assert_ne!(fact.created_at, "2000-01-01T00:00:00Z");
            assert!(!merged.comments[id].shared_parent);
        }
        // The reply left behind takes its thread, marked, and keeps its date.
        let fact = merged.comments["6"].fact.as_ref().unwrap();
        assert_eq!(fact.parent_id.as_deref(), Some("77"));
        assert_eq!(fact.created_at, "2026-01-04T00:00:00Z");
        assert!(merged.comments["6"].shared_parent && !merged.comments["6"].shared_only);
    }

    #[tokio::test]
    async fn a_status_or_deletion_only_the_repository_has_is_marked() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let (mine, repo) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let store = Store::at(mine.path());
        site.share(&store, repo.path()).await.unwrap();
        let merged = site.merged(&store, repo.path());
        assert!(!merged.comments["5"].shared_status && !merged.comments["6"].shared_status);

        let shared = site.shared_page(repo.path());
        shared
            .put(&Fact::Resolution {
                comment_id: "5".into(),
                status: "resolved".into(),
                observed_at: "9999-01-01T00:00:00Z".into(),
                follows: Vec::new(),
            })
            .unwrap();
        shared
            .put(&Fact::Listing {
                comment_id: "6".into(),
                listed: false,
                observed_at: "9999-01-01T00:00:00Z".into(),
                follows: Vec::new(),
                deleted: true,
            })
            .unwrap();
        let merged = site.merged(&store, repo.path());
        assert!(merged.comments["5"].shared_status && merged.comments["6"].shared_status);
    }

    #[tokio::test]
    async fn a_first_sync_stores_comments_their_places_and_history() {
        let site = Site::new().await;
        site.with_thread(2, "open").await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());

        let report = site.sync(&store).await.unwrap();
        assert_eq!(report.new_comments, ["5", "6"]);
        assert_eq!(report.comments, 2);
        assert_eq!(report.new_page_versions, 2);
        assert_eq!(report.texts_read, [1, 2]);

        let state = site.state(&store);
        let fact = state.comments["5"].fact.as_ref().unwrap();
        // Made on 2 January, after version 1 and before version 2.
        assert_eq!(fact.page_version, Some(1));
        // Kept beside the quote read from the page.
        assert_eq!(fact.original_selection.as_deref(), Some("rewritten"));
        let anchor = fact.anchor.as_ref().unwrap();
        assert_eq!(
            (
                anchor.before.as_str(),
                anchor.quote.as_str(),
                anchor.after.as_str()
            ),
            ("Before the ", "marked words", " and after.")
        );
        assert_eq!(state.comments["5"].resolution(), Some("open"));
        assert_eq!(
            state.comments["6"]
                .fact
                .as_ref()
                .unwrap()
                .parent_id
                .as_deref(),
            Some("5")
        );
        // Version 1 was replaced; version 2 is current.
        assert_eq!(state.final_texts.keys().copied().collect::<Vec<_>>(), [1]);

        // Nothing changed, so nothing is written.
        let before = files(std::path::Path::new(&report.store));
        let again = site.sync(&store).await.unwrap();
        assert!(again.new_comments.is_empty() && again.status_changes.is_empty());
        assert_eq!(again.texts_read, [2]);
        assert_eq!(files(std::path::Path::new(&report.store)), before);
    }

    #[tokio::test]
    async fn status_changes_are_followed_back_and_forth() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        for (status, changes) in [("open", 0), ("resolved", 1), ("open", 1)] {
            site.with_thread(2, status).await;
            let report = site.sync(&store).await.unwrap();
            assert_eq!(report.status_changes.len(), changes);
            assert_eq!(site.state(&store).comments["5"].resolution(), Some(status));
        }
    }

    #[tokio::test]
    async fn a_mark_only_the_current_text_bears_places_the_comment() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let server = &site.server;
        // Version 1, the one the comment was made on, lacks the mark, and at
        // first so does the current text.
        let bare = doc(&[text("Before the marked words and after.", None)]);
        for (current, expected) in [(&bare, None), (&marked(), Some(2))] {
            server.reset().await;
            Mock::given(method("GET"))
                .and(path(PAGE))
                .and(query_param("version", "1"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": "100", "title": "T", "status": "current", "spaceId": "1",
                    "version": {"number": 1}, "body": body(&bare),
                })))
                .mount(server)
                .await;
            page(server, 2, current).await;
            ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
            ok(
                server,
                &format!("{PAGE}/inline-comments"),
                list(&[inline("5", "open")]),
            )
            .await;
            ok(server, "/wiki/api/v2/inline-comments/5/children", list(&[])).await;
            site.sync(&store).await.unwrap();
            let state = site.state(&store);
            let fact = state.comments["5"].fact.clone().unwrap();
            assert_eq!(fact.original_selection.as_deref(), Some("rewritten"));
            let anchor = fact.anchor.unwrap();
            assert_eq!(anchor.text_version, expected);
            match expected {
                None => assert_eq!(anchor.quote, "rewritten"),
                Some(_) => assert_eq!(anchor.before, "Before the "),
            }
        }
    }

    #[tokio::test]
    async fn a_comment_a_stopped_sync_half_wrote_is_still_new() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        site.with_thread(2, "open").await;
        // All that a sync stopped before the comment's own fact would leave.
        store
            .page(&site.server.uri(), "100")
            .unwrap()
            .put(&Fact::CommentVersion {
                comment_id: "5".into(),
                number: 1,
                author_id: "ann".into(),
                created_at: "2026-01-02T00:00:00Z".into(),
                body_adf: None,
            })
            .unwrap();
        let report = site.sync(&store).await.unwrap();
        assert_eq!(report.new_comments, ["5", "6"]);
        assert!(report.edited_comments.is_empty());
    }

    #[tokio::test]
    async fn a_replaced_version_is_read_once_more() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        site.with_thread(2, "open").await;
        site.sync(&store).await.unwrap();
        site.with_thread(3, "open").await;
        assert_eq!(site.sync(&store).await.unwrap().texts_read, [2, 3]);
        assert_eq!(site.sync(&store).await.unwrap().texts_read, [3]);
        assert_eq!(
            site.state(&store)
                .final_texts
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2]
        );
    }

    #[tokio::test]
    async fn a_deleted_comment_is_kept_and_its_reply_keeps_its_thread() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        site.with_thread(2, "open").await;
        site.sync(&store).await.unwrap();

        // As Confluence does: the reply is left as a comment of its own,
        // dated at the deletion.
        let server = &site.server;
        server.reset().await;
        page(server, 2, &marked()).await;
        ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
        ok(
            server,
            &format!("{PAGE}/inline-comments"),
            list(&[comment("6", 1, "2026-01-04T00:00:00Z", Some("open"))]),
        )
        .await;
        ok(server, "/wiki/api/v2/inline-comments/6/children", list(&[])).await;
        status(server, "/wiki/api/v2/inline-comments/5", 404).await;

        let report = site.sync(&store).await.unwrap();
        assert_eq!(report.no_longer_listed, ["5"]);
        assert!(report.new_comments.is_empty());
        assert!(report.status_changes.is_empty());
        let state = site.state(&store);
        assert!(!state.comments["5"].listed());
        assert!(state.comments["5"].versions.contains_key(&1));
        let reply = state.comments["6"].fact.as_ref().unwrap();
        assert_eq!(reply.parent_id.as_deref(), Some("5"));
        assert_eq!(reply.created_at, "2026-01-02T01:00:00Z");
        // Said once.
        assert!(site.sync(&store).await.unwrap().no_longer_listed.is_empty());

        site.with_thread(2, "open").await;
        assert_eq!(site.sync(&store).await.unwrap().listed_again, ["5"]);
        assert!(site.state(&store).comments["5"].listed());
    }

    #[tokio::test]
    async fn a_comment_passed_over_by_a_listing_is_not_taken_for_gone() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        site.with_thread(2, "open").await;
        site.sync(&store).await.unwrap();

        let server = &site.server;
        server.reset().await;
        page(server, 2, &marked()).await;
        ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
        ok(server, &format!("{PAGE}/inline-comments"), list(&[])).await;
        ok(server, "/wiki/api/v2/inline-comments/5", json!({"id": "5"})).await;
        ok(server, "/wiki/api/v2/inline-comments/6", json!({"id": "6"})).await;

        let report = site.sync(&store).await.unwrap();
        assert!(report.no_longer_listed.is_empty());
        assert!(site.state(&store).comments["5"].listed());
    }

    #[tokio::test]
    async fn a_sync_that_fails_part_of_the_way_changes_nothing() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        site.with_thread(2, "open").await;
        let report = site.sync(&store).await.unwrap();
        let before = files(std::path::Path::new(&report.store));

        // Each of these leaves a comment out of what was read.
        for failing in [
            format!("{PAGE}/inline-comments"),
            "/wiki/api/v2/inline-comments/9/children".to_string(),
            format!("{PAGE}/versions"),
            "/wiki/api/v2/inline-comments/5".to_string(),
        ] {
            let server = &site.server;
            server.reset().await;
            status(server, &failing, 403).await;
            page(server, 2, &marked()).await;
            ok(server, &format!("{PAGE}/footer-comments"), list(&[])).await;
            ok(
                server,
                &format!("{PAGE}/inline-comments"),
                list(&[inline("9", "open")]),
            )
            .await;
            ok(server, "/wiki/api/v2/inline-comments/9/children", list(&[])).await;
            status(server, "/wiki/api/v2/inline-comments/5", 404).await;
            status(server, "/wiki/api/v2/inline-comments/6", 404).await;

            assert!(site.sync(&store).await.is_err(), "{failing}");
            assert_eq!(
                files(std::path::Path::new(&report.store)),
                before,
                "{failing}"
            );
        }
    }

    #[tokio::test]
    async fn an_edited_footer_comment_and_nested_replies_are_stored() {
        let site = Site::new().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::at(dir.path());
        let server = &site.server;
        for number in [1, 2] {
            server.reset().await;
            page(server, 1, &marked()).await;
            ok(
                server,
                &format!("{PAGE}/footer-comments"),
                list(&[comment("1", number, "2026-01-02T00:00:00Z", None)]),
            )
            .await;
            ok(
                server,
                "/wiki/api/v2/footer-comments/1/versions/1",
                json!({"number": 1, "createdAt": "2026-01-02T00:00:00Z", "authorId": "ann"}),
            )
            .await;
            ok(server, &format!("{PAGE}/inline-comments"), list(&[])).await;
            ok(
                server,
                "/wiki/api/v2/footer-comments/1/children",
                list(&[comment("2", 1, "2026-01-02T01:00:00Z", None)]),
            )
            .await;
            ok(
                server,
                "/wiki/api/v2/footer-comments/2/children",
                list(&[comment("3", 1, "2026-01-02T02:00:00Z", None)]),
            )
            .await;
            ok(server, "/wiki/api/v2/footer-comments/3/children", list(&[])).await;
            let report = site.sync(&store).await.unwrap();
            assert_eq!(report.comments, 3);
            if number == 2 {
                assert_eq!(report.edited_comments, ["1"]);
            }
        }
        let state = site.state(&store);
        assert_eq!(
            state.comments["1"]
                .versions
                .keys()
                .copied()
                .collect::<Vec<_>>(),
            [1, 2]
        );
        assert_eq!(
            state.comments["3"]
                .fact
                .as_ref()
                .unwrap()
                .parent_id
                .as_deref(),
            Some("2")
        );
    }
}
