//! `confluence sync`: copies a page's comments and history into the local
//! store ([ADR-0014](../../docs/adrs/adr-0014.md)). Only reads Confluence.
//!
//! Everything is read before anything is written, so a sync that fails part of
//! the way leaves the store as it was, and no comment is taken for gone
//! because a listing was not finished.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use anyhow::{bail, Context, Result};
use serde::Serialize;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::api::{AtlassianApi, ContentItem, ContentMetadata};
use crate::atlassian::confluence_api::{is_not_found, ConfluenceApi};
use crate::atlassian::confluence_store::{
    check_page_id, Anchor, CommentFact, CommentState, Fact, PageState, PageStore, Store,
};
use crate::atlassian::confluence_types::{
    CommentKind, ConfluenceComment, ConfluenceContentType, PageVersion,
};
use crate::atlassian::inline_comment::{anchor_context, version_current_at};
use crate::atlassian::warnings;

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

/// Copies the comments and history of page or blog post `page_id` into
/// `store`. `now` is when the observations are dated.
pub async fn sync_page(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    page_id: &str,
    store: &Store,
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

    let fetched = fetch(api, content_type, page_id).await?;
    let (texts, fetched_texts) = fetch_texts(api, content_type, page_id, &fetched, &state).await?;
    let gone = find_gone(api, content_type, page_id, &fetched, &state).await?;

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
    let held = anchored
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

/// The comment as made, from the first listing of it.
fn comment_fact(
    comment: &ConfluenceComment,
    versions: &[PageVersion],
    docs: &BTreeMap<u32, AdfDocument>,
) -> CommentFact {
    let page_version = version_current_at(versions, &comment.created).map(|v| v.number);
    let anchor = comment
        .inline_marker_ref
        .as_deref()
        .filter(|_| comment.parent_comment_id.is_none())
        .map(|marker| {
            let context = page_version
                .and_then(|v| docs.get(&v))
                .and_then(|doc| anchor_context(doc, marker));
            let marker_ref = marker.to_string();
            match context {
                Some(context) => Anchor {
                    marker_ref,
                    quote: context.quote,
                    before: context.before,
                    after: context.after,
                },
                None => Anchor {
                    marker_ref,
                    quote: comment
                        .inline_original_selection
                        .clone()
                        .unwrap_or_default(),
                    before: String::new(),
                    after: String::new(),
                },
            }
        });
    CommentFact {
        comment_id: comment.id.clone(),
        comment_kind: comment.kind,
        parent_id: comment.parent_comment_id.clone(),
        author_id: comment.author.clone(),
        created_at: comment.created.clone(),
        page_version,
        anchor,
    }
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

    let seq = state.next_seq();
    let nothing = CommentState::default();
    for (id, comment) in &fetched.comments {
        let held = state.comments.get(id).unwrap_or(&nothing);
        let new = held.fact.is_none();
        if new {
            store.put(&Fact::Comment(comment_fact(
                comment,
                &fetched.versions,
                docs,
            )))?;
            report.new_comments.push(id.clone());
        }
        let number = comment.version.unwrap_or(1);
        let held_text = held.versions.get(&number);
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
                    seq,
                    observed_at: observed_at.to_string(),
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
                seq,
                observed_at: observed_at.to_string(),
            })?;
            report.listed_again.push(id.clone());
        }
    }
    for id in gone {
        store.put(&Fact::Listing {
            comment_id: id.clone(),
            listed: false,
            seq,
            observed_at: observed_at.to_string(),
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
                jiff::Timestamp::now(),
            )
            .await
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
