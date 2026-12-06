//! Recursive deletion of a Confluence Cloud page together with its descendants.
//!
//! Confluence Cloud's single-page `DELETE /wiki/api/v2/pages/{id}` moves only
//! the named page to the trash, reparenting its child pages and folders up to
//! its parent. To move a whole subtree to the trash without reparenting any
//! child, jiraiya walks the subtree via v2 `direct-children` across pages and
//! folders, then sends per-item `DELETE` requests in post-order (deepest
//! leaves first, root page last).
//!
//! Because every descendant precedes its ancestors in post-order, stopping on
//! the first failed `DELETE` or cancellation leaves every surviving item under
//! its existing parent rather than reparented upward.

use std::collections::HashSet;

use anyhow::{bail, Context, Result};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Serialize;

use super::{
    is_current, is_scope_mismatch, ConfluenceApi, ContentRemoval, ContentTypeHint, Gap, DELETE_CLI,
    DELETE_MCP, FOLDER_CONTENT_TYPE,
};
use crate::atlassian::confluence_types::{
    ConfluenceChildEntry, ConfluenceContentType, ContentParent, PAGE_CONTENT_TYPE,
};
use crate::atlassian::error::AtlassianError;
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED, NOT_SENT};
use crate::atlassian::request_url::path_segment;
use crate::utils::terminal;

/// The most items (root page included) one recursive subtree delete takes.
pub const MAX_SUBTREE_ITEMS: usize = 500;

/// How many sibling `direct-children` listings run at once while planning.
const CONCURRENT_READS: usize = 4;

/// How many offending items a refusal names before counting the rest.
const NAMED_IN_REFUSAL: usize = 10;

/// Caller-specific flag and parameter spellings used in subtree-delete
/// refusal messages.
#[derive(Debug, Clone, Copy)]
pub struct SubtreeWording {
    /// Content-type hint for a root ID that is not a page.
    pub hint: ContentTypeHint,
    /// How to ask for a single-page delete instead.
    pub without_flag: &'static str,
    /// How to ask for a dry-run preview.
    pub dry_run_flag: &'static str,
}

/// Wording for `jiraiya confluence delete --recursive`.
pub const SUBTREE_CLI: SubtreeWording = SubtreeWording {
    hint: DELETE_CLI,
    without_flag: "omit `--recursive`",
    dry_run_flag: "`--dry-run`",
};

/// Wording for `confluence_delete` with `recursive: true`.
pub const SUBTREE_MCP: SubtreeWording = SubtreeWording {
    hint: DELETE_MCP,
    without_flag: "omit `recursive: true`",
    dry_run_flag: "`dry_run: true`",
};

/// A content type that a subtree delete can move to the trash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SubtreeKind {
    /// A Confluence page (`DELETE /wiki/api/v2/pages/{id}`).
    Page,
    /// A Confluence folder (`DELETE /wiki/api/v2/folders/{id}`).
    Folder,
}

impl SubtreeKind {
    /// Lower-case singular noun (`"page"` or `"folder"`).
    #[must_use]
    pub const fn noun(self) -> &'static str {
        match self {
            Self::Page => "page",
            Self::Folder => "folder",
        }
    }

    /// Sentence-initial noun (`"Page"` or `"Folder"`).
    #[must_use]
    pub const fn capitalized(self) -> &'static str {
        match self {
            Self::Page => "Page",
            Self::Folder => "Folder",
        }
    }

    /// REST API v2 collection segment (`"pages"` or `"folders"`).
    #[must_use]
    pub const fn collection(self) -> &'static str {
        match self {
            Self::Page => "pages",
            Self::Folder => "folders",
        }
    }

    /// Label for [`path_segment`] validation.
    const fn id_label(self) -> &'static str {
        match self {
            Self::Page => "page ID",
            Self::Folder => "folder ID",
        }
    }

    /// The relative v2 `DELETE` path for `id` (`"/wiki/api/v2/{collection}/{id}"`).
    pub fn delete_path(self, id: &str) -> Result<String> {
        Ok(format!(
            "/wiki/api/v2/{}/{}",
            self.collection(),
            path_segment(self.id_label(), id)?
        ))
    }
}

/// One node in a planned subtree delete, with its direct children in listing
/// order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtreeNode {
    /// Content ID.
    pub id: String,
    /// Whether this item is a page or a folder.
    pub kind: SubtreeKind,
    /// Content title.
    pub title: String,
    /// Parent content ID, if any.
    pub parent_id: Option<String>,
    /// Direct children under this node.
    pub children: Vec<Self>,
}

/// One flattened item in a planned subtree delete.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubtreeItem {
    /// Content ID.
    pub id: String,
    /// `page` or `folder`.
    #[serde(rename = "type")]
    pub kind: SubtreeKind,
    /// Title.
    pub title: String,
    /// Parent ID, when the item has a parent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
}

/// A checked plan to move a page and every page and folder under it to the
/// space's trash.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtreeDeletePlan {
    /// Root page node and its recursive descendants.
    pub root: SubtreeNode,
    /// Lifecycle status of the root page (`current`, `archived`, ...).
    pub root_status: String,
    /// The page or folder the root page sits under, if any.
    pub parent: Option<ContentParent>,
    /// Key of the space the root page belongs to, when read.
    pub space_key: Option<String>,
}

/// What happened to one item when applying a [`SubtreeDeletePlan`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SubtreeOutcome {
    /// Moved to the space's trash.
    Trashed,
    /// Its `DELETE` failed; `detail` gives the error.
    Failed,
    /// Not sent because an earlier item failed or the call was cancelled.
    NotTried,
}

impl SubtreeOutcome {
    /// Short label for CLI output.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Trashed => "trashed",
            Self::Failed => "failed",
            Self::NotTried => "not tried",
        }
    }
}

/// Per-item outcome entry in a [`SubtreeDeleteReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubtreeResult {
    /// Content ID.
    pub id: String,
    /// `page` or `folder`.
    #[serde(rename = "type")]
    pub kind: SubtreeKind,
    /// Title.
    pub title: String,
    /// Parent ID, when the item had one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Outcome of this item's `DELETE`.
    pub outcome: SubtreeOutcome,
    /// Failure or skip reason, when applicable.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// Item IDs grouped by outcome in a [`SubtreeDeleteReport`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SubtreeIds {
    /// Items moved to the space's trash, in deletion order.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub trashed: Vec<String>,
    /// Items whose `DELETE` failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// Items left untouched after a failure or cancellation.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_tried: Vec<String>,
}

impl SubtreeIds {
    /// Summary of why the subtree delete did not finish, or `None` when every
    /// item was moved to the trash.
    fn failure(&self, root_id: &str, count: usize) -> Option<String> {
        if self.failed.is_empty() && self.not_tried.is_empty() {
            return None;
        }
        let mut parts = Vec::new();
        if !self.trashed.is_empty() {
            parts.push(format!("{} trashed", self.trashed.len()));
        }
        if !self.failed.is_empty() {
            parts.push(format!("{} failed", self.failed.len()));
        }
        if !self.not_tried.is_empty() {
            parts.push(format!("{} not tried", self.not_tried.len()));
        }
        let item_noun = if count == 1 { "item" } else { "items" };
        Some(format!(
            "Subtree delete of page {root_id} did not complete: of {count} {item_noun}, {}",
            join_with_and(&parts)
        ))
    }
}

/// Joins `parts` with commas and `"and"` before the last element.
fn join_with_and(parts: &[String]) -> String {
    match parts {
        [init @ .., last] if !init.is_empty() => format!("{} and {last}", init.join(", ")),
        _ => parts.concat(),
    }
}

/// Report of executing a [`SubtreeDeletePlan`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SubtreeDeleteReport {
    /// ID of the root page.
    pub root_id: String,
    /// Space key, when known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub space_key: Option<String>,
    /// Total items in the planned subtree (root included).
    pub count: usize,
    /// Former parent of the root page, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub former_parent: Option<ContentParent>,
    /// Summary error when not every item was moved to the trash.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// Item IDs grouped by outcome.
    pub ids: SubtreeIds,
    /// Notes about trash restoration and former placement.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Per-item outcomes in bottom-up deletion order (leaves first, root last).
    pub results: Vec<SubtreeResult>,
}

/// Up to [`NAMED_IN_REFUSAL`] items, with a count of the rest.
fn some_of(items: &[String]) -> String {
    let shown = items
        .iter()
        .take(NAMED_IN_REFUSAL)
        .map(String::as_str)
        .collect::<Vec<_>>()
        .join(", ");
    match items.len().checked_sub(NAMED_IN_REFUSAL) {
        Some(rest) if rest > 0 => format!("{shown} and {rest} more"),
        _ => shown,
    }
}

impl SubtreeDeletePlan {
    /// Total number of items in the subtree (root page included).
    #[must_use]
    pub fn count(&self) -> usize {
        let (pages, folders) = self.counts();
        pages + folders
    }

    /// Number of `(pages, folders)` in the subtree (root page included).
    #[must_use]
    pub fn counts(&self) -> (usize, usize) {
        fn tally(node: &SubtreeNode) -> (usize, usize) {
            let (mut pages, mut folders) = match node.kind {
                SubtreeKind::Page => (1, 0),
                SubtreeKind::Folder => (0, 1),
            };
            for child in &node.children {
                let (cp, cf) = tally(child);
                pages += cp;
                folders += cf;
            }
            (pages, folders)
        }
        tally(&self.root)
    }

    /// Items in bottom-up deletion order (deepest leaves first, siblings in
    /// order, root page last).
    #[must_use]
    pub fn delete_order(&self) -> Vec<SubtreeItem> {
        fn push_post_order(node: &SubtreeNode, out: &mut Vec<SubtreeItem>) {
            for child in &node.children {
                push_post_order(child, out);
            }
            out.push(SubtreeItem {
                id: node.id.clone(),
                kind: node.kind,
                title: node.title.clone(),
                parent_id: node.parent_id.clone(),
            });
        }
        let mut out = Vec::with_capacity(self.count());
        push_post_order(&self.root, &mut out);
        out
    }

    /// Relative v2 `DELETE` paths in [`Self::delete_order`].
    pub fn removal_paths(&self) -> Result<Vec<String>> {
        self.delete_order()
            .into_iter()
            .map(|item| item.kind.delete_path(&item.id))
            .collect()
    }

    /// Renders the subtree as an indented single-line-safe tree (matching
    /// `confluence children --recursive`).
    #[must_use]
    pub fn format_tree(&self) -> String {
        fn push_node(text: &mut String, node: &SubtreeNode, prefix: &str, is_last: bool) {
            let connector = if is_last { "└── " } else { "├── " };
            let tag = match node.kind {
                SubtreeKind::Page => "",
                SubtreeKind::Folder => " [folder]",
            };
            text.push_str(&format!(
                "{prefix}{connector}{} ({}){tag}\n",
                terminal::line(&node.title),
                node.id
            ));
            let child_prefix = format!("{prefix}{}", if is_last { "    " } else { "│   " });
            let last = node.children.len().saturating_sub(1);
            for (i, child) in node.children.iter().enumerate() {
                push_node(text, child, &child_prefix, i == last);
            }
        }
        let mut text = String::new();
        push_node(&mut text, &self.root, "", true);
        text
    }

    /// Noun phrase describing the root page and its descendants, e.g.
    /// `"page 100 (Root) and 2 items under it (1 page and 1 folder; 3 in all)"`
    /// or `"page 100 (Root)"` when nothing is under it.
    #[must_use]
    pub fn target_phrase(&self) -> String {
        let status = if self.root_status == "current" {
            String::new()
        } else {
            format!("{} ", self.root_status)
        };
        let title = terminal::line(&self.root.title);
        let root_desc = format!("{status}page {} ({title})", self.root.id);
        let (pages, folders) = self.counts();
        let child_pages = pages.saturating_sub(1);
        let total = pages + folders;
        match (child_pages, folders) {
            (0, 0) => root_desc,
            (cp, 0) => {
                let noun = if cp == 1 { "page" } else { "pages" };
                format!("{root_desc} and {cp} {noun} under it ({total} pages in all)")
            }
            (0, f) => {
                let noun = if f == 1 { "folder" } else { "folders" };
                format!("{root_desc} and {f} {noun} under it ({total} items in all)")
            }
            (cp, f) => {
                let under = cp + f;
                let p_noun = if cp == 1 { "page" } else { "pages" };
                let f_noun = if f == 1 { "folder" } else { "folders" };
                format!(
                    "{root_desc} and {under} items under it ({cp} {p_noun} and {f} {f_noun}; \
                     {total} in all)"
                )
            }
        }
    }

    /// Note explaining former parent placement and how Confluence restores
    /// trashed items (`past_tense` selects `"was under"` vs `"is under"`).
    #[must_use]
    pub fn restore_note(&self, past_tense: bool) -> Option<String> {
        let verb = if past_tense { "was" } else { "is" };
        match (&self.parent, self.count() > 1) {
            (Some(parent), true) => Some(format!(
                "Page {} {verb} under {parent}; restoring from the trash puts each item under \
                 the space's home page on its own.",
                self.root.id
            )),
            (Some(parent), false) => Some(format!(
                "It {verb} under {parent}; a restore from the trash puts it under the space's \
                 home page."
            )),
            (None, true) => Some(
                "Restoring from the trash puts each item under the space's home page on its own."
                    .to_string(),
            ),
            (None, false) => None,
        }
    }

    /// Fails unless `self.count() == expected`.
    pub fn expect_count(&self, expected: usize, wording: SubtreeWording) -> Result<()> {
        let actual = self.count();
        if expected != actual {
            let noun = if actual == 1 { "item" } else { "items" };
            bail!(
                "Refusing to move {} to the trash: the subtree has {actual} {noun}, not the \
                 {expected} expected, so nothing was deleted. Run with {} to see the subtree.",
                self.target_phrase(),
                wording.dry_run_flag
            );
        }
        Ok(())
    }

    /// Builds a [`SubtreeDeleteReport`] from per-item outcomes in
    /// [`Self::delete_order`].
    fn report(&self, outcomes: Vec<(SubtreeOutcome, Option<String>)>) -> SubtreeDeleteReport {
        let items = self.delete_order();
        let count = items.len();
        let mut ids = SubtreeIds::default();
        let results = items
            .into_iter()
            .zip(outcomes)
            .map(|(item, (outcome, detail))| {
                match outcome {
                    SubtreeOutcome::Trashed => &mut ids.trashed,
                    SubtreeOutcome::Failed => &mut ids.failed,
                    SubtreeOutcome::NotTried => &mut ids.not_tried,
                }
                .push(item.id.clone());
                SubtreeResult {
                    id: item.id,
                    kind: item.kind,
                    title: item.title,
                    parent_id: item.parent_id,
                    outcome,
                    detail,
                }
            })
            .collect();
        let failure = ids.failure(&self.root.id, count);
        let notes = if failure.is_none() {
            self.restore_note(true).into_iter().collect()
        } else {
            Vec::new()
        };
        SubtreeDeleteReport {
            root_id: self.root.id.clone(),
            space_key: self.space_key.clone(),
            count,
            former_parent: self.parent.clone(),
            failure,
            ids,
            notes,
            results,
        }
    }
}

/// Arena node used during iterative level-by-level subtree discovery so no
/// recursive async future is needed.
struct ArenaNode {
    id: String,
    kind: SubtreeKind,
    title: String,
    parent_id: Option<String>,
    children: Vec<usize>,
}

/// Rebuilds a [`SubtreeNode`] tree from `arena` starting at `idx`.
fn build_tree(arena: &[ArenaNode], idx: usize) -> SubtreeNode {
    let node = &arena[idx];
    SubtreeNode {
        id: node.id.clone(),
        kind: node.kind,
        title: node.title.clone(),
        parent_id: node.parent_id.clone(),
        children: node
            .children
            .iter()
            .map(|&child_idx| build_tree(arena, child_idx))
            .collect(),
    }
}

/// Outcome of attempting to move one item to the trash.
enum ItemTrashStep {
    Trashed,
    Failed(String),
    Cancelled,
}

impl ConfluenceApi {
    /// Reads page `id` and recursively walks every page and folder beneath it,
    /// returning a checked [`SubtreeDeletePlan`] without deleting anything.
    ///
    /// # Errors
    ///
    /// Refuses before sending any `DELETE` when:
    /// - the client uses a Server/Data Center personal access token;
    /// - `id` is not a valid page ID, does not exist, or is another content type;
    /// - the root page is a draft or already in the trash;
    /// - the root page or any descendant is the space's home page;
    /// - the subtree exceeds [`MAX_SUBTREE_ITEMS`];
    /// - any descendant is not `current` (such as an unpublished draft) or is
    ///   a content type jiraiya cannot move to the trash (`whiteboard`,
    ///   `database`, `embed`, `slide`, ...).
    pub async fn plan_subtree_delete(
        &self,
        id: &str,
        wording: SubtreeWording,
    ) -> Result<SubtreeDeletePlan> {
        self.require_cloud("Deleting a Confluence page subtree", Gap::CloudOnly)?;
        let id = id.trim();
        path_segment("page ID", id)?;
        let page = ConfluenceContentType::Page;
        let subject = self
            .hint_content_type(self.removal_subject(page, id).await, page, id, wording.hint)
            .await?;
        ContentRemoval::plan(page, id, &subject.status, false, false)?;

        let (space_key, homepage_id) = match subject.space_id.as_deref().filter(|s| !s.is_empty()) {
            Some(space_id) => match self.read_space_by_id(space_id).await {
                Ok(space) => (Some(space.key), space.homepage_id),
                Err(err) if is_scope_mismatch(&err) => (None, None),
                Err(err) => return Err(err),
            },
            None => (None, None),
        };
        let in_space = space_key
            .as_deref()
            .map_or_else(|| "its space".to_string(), |key| format!("space {key}"));
        if homepage_id.as_deref() == Some(id) {
            bail!(
                "Refusing to delete page {id} ({}): it is the home page of {in_space}, which \
                 Confluence does not allow to be deleted. Nothing was deleted.",
                terminal::line(&subject.title)
            );
        }

        let mut arena = vec![ArenaNode {
            id: id.to_string(),
            kind: SubtreeKind::Page,
            title: subject.title,
            parent_id: subject.parent.as_ref().map(|p| p.id.clone()),
            children: Vec::new(),
        }];
        let mut visited = HashSet::from([id.to_string()]);
        let mut seen_count: usize = 1;
        let mut non_current = Vec::new();
        let mut unsupported = Vec::new();
        let mut homepage_under: Option<(String, String)> = None;
        let mut frontier = vec![0usize];

        while !frontier.is_empty() {
            let fetches: Vec<_> = frontier
                .iter()
                .map(|&idx| {
                    let node_id = arena[idx].id.clone();
                    let kind = arena[idx].kind;
                    async move {
                        let entries = self.raw_direct_children(kind, &node_id).await?;
                        Ok::<(usize, Vec<ConfluenceChildEntry>), anyhow::Error>((idx, entries))
                    }
                })
                .collect();
            let batches = stream::iter(fetches)
                .buffered(CONCURRENT_READS)
                .try_collect::<Vec<_>>()
                .await?;

            let mut next_frontier = Vec::new();
            for (parent_idx, raw_children) in batches {
                let parent_id = arena[parent_idx].id.clone();
                for child in raw_children {
                    if !visited.insert(child.id.clone()) {
                        continue;
                    }
                    seen_count += 1;
                    if seen_count > MAX_SUBTREE_ITEMS {
                        bail!(
                            "The subtree of page {id} has more than {MAX_SUBTREE_ITEMS} items, \
                             the most one recursive delete takes; delete smaller branches under \
                             it first. Nothing was deleted."
                        );
                    }
                    let kind_str = child.content_type.as_deref().unwrap_or(PAGE_CONTENT_TYPE);
                    let child_title = terminal::line(&child.title);
                    if !is_current(child.status.as_deref()) {
                        let status = child.status.as_deref().unwrap_or("unknown");
                        non_current.push(format!(
                            "{status} {kind_str} {} ({child_title:?})",
                            child.id
                        ));
                        continue;
                    }
                    if homepage_id.as_deref() == Some(child.id.as_str()) {
                        homepage_under.get_or_insert((child.id.clone(), child.title.clone()));
                    }
                    let child_kind = match kind_str {
                        PAGE_CONTENT_TYPE => SubtreeKind::Page,
                        FOLDER_CONTENT_TYPE => SubtreeKind::Folder,
                        other => {
                            unsupported.push(format!("{other} {} ({child_title:?})", child.id));
                            continue;
                        }
                    };
                    let child_idx = arena.len();
                    arena.push(ArenaNode {
                        id: child.id,
                        kind: child_kind,
                        title: child.title,
                        parent_id: Some(parent_id.clone()),
                        children: Vec::new(),
                    });
                    arena[parent_idx].children.push(child_idx);
                    next_frontier.push(child_idx);
                }
            }
            frontier = next_frontier;
        }

        if let Some((home_id, home_title)) = homepage_under {
            bail!(
                "Refusing to delete the subtree of page {id}: page {home_id} ({}) under it is \
                 the home page of {in_space}, which Confluence does not allow to be deleted. \
                 Nothing was deleted.",
                terminal::line(&home_title)
            );
        }
        if !non_current.is_empty() {
            bail!(
                "Refusing to delete the subtree of page {id}: it contains content that is not \
                 current ({}) and cannot be moved to the trash with it (for example, a draft is \
                 deleted permanently rather than trashed). Publish, restore or discard that \
                 content first, or {} to move page {id} alone to the trash. Nothing was deleted.",
                some_of(&non_current),
                wording.without_flag
            );
        }
        if !unsupported.is_empty() {
            bail!(
                "Refusing to delete the subtree of page {id}: it contains content jiraiya cannot \
                 move to the trash ({}). Move or delete it in Confluence first, or {} to move \
                 page {id} alone to the trash. Nothing was deleted.",
                some_of(&unsupported),
                wording.without_flag
            );
        }

        Ok(SubtreeDeletePlan {
            root: build_tree(&arena, 0),
            root_status: subject.status,
            parent: subject.parent,
            space_key,
        })
    }

    /// Drains `/wiki/api/v2/{pages,folders}/{id}/direct-children?limit=250`
    /// without filtering out drafts or non-current entries, so subtree
    /// planning can refuse them explicitly instead of silently leaving them
    /// behind.
    async fn raw_direct_children(
        &self,
        kind: SubtreeKind,
        content_id: &str,
    ) -> Result<Vec<ConfluenceChildEntry>> {
        let url = format!(
            "{}/wiki/api/v2/{}/{}/direct-children?limit=250",
            self.client.instance_url(),
            kind.collection(),
            path_segment(kind.id_label(), content_id)?
        );
        self.drain_listing(url, "child content")
            .await
            .with_context(|| {
                format!(
                    "Failed to list what is under {} {content_id}; nothing was deleted",
                    kind.noun()
                )
            })
    }

    /// Executes `plan`, moving each item in [`SubtreeDeletePlan::delete_order`]
    /// (leaves first, root page last) to the space's trash.
    ///
    /// Stops on the first failed `DELETE` or cancellation so no ancestor of a
    /// surviving item is deleted (preventing Confluence from reparenting
    /// surviving children upward). If cancelled before the first `DELETE` goes
    /// out, returns [`Cancelled`] with nothing submitted.
    pub async fn apply_subtree_delete(
        &self,
        plan: &SubtreeDeletePlan,
        expected_count: Option<usize>,
        wording: SubtreeWording,
    ) -> Result<SubtreeDeleteReport> {
        self.require_cloud("Deleting a Confluence page subtree", Gap::CloudOnly)?;
        if let Some(expected) = expected_count {
            plan.expect_count(expected, wording)?;
        }
        let items = plan.delete_order();
        let mut outcomes = Vec::with_capacity(items.len());
        let mut stop_reason: Option<String> = None;

        for (index, item) in items.iter().enumerate() {
            if let Some(reason) = &stop_reason {
                outcomes.push((SubtreeOutcome::NotTried, Some(reason.clone())));
                continue;
            }
            match self.send_subtree_item_trash(item, index == 0).await? {
                ItemTrashStep::Trashed => outcomes.push((SubtreeOutcome::Trashed, None)),
                ItemTrashStep::Cancelled => {
                    outcomes.push((SubtreeOutcome::NotTried, Some(NOT_SENT.to_string())));
                    stop_reason = Some(NOT_SENT.to_string());
                }
                ItemTrashStep::Failed(detail) => {
                    let after = format!(
                        "the delete stopped after {} {} failed",
                        item.kind.noun(),
                        item.id
                    );
                    outcomes.push((SubtreeOutcome::Failed, Some(detail)));
                    stop_reason = Some(after);
                }
            }
        }

        Ok(plan.report(outcomes))
    }

    /// Sends one `DELETE` for `item`, checking cancellation both before the
    /// call and inside [`crate::atlassian::client::AtlassianClient::delete_checked`]
    /// (past any OAuth token refresh).
    async fn send_subtree_item_trash(
        &self,
        item: &SubtreeItem,
        is_first: bool,
    ) -> Result<ItemTrashStep> {
        let url = match item.kind {
            SubtreeKind::Page => self.content_v2_url(ConfluenceContentType::Page, &item.id)?,
            SubtreeKind::Folder => self.folder_url(&item.id)?,
        };
        let check = || {
            if interrupt::requested() {
                Err(Cancelled(NOTHING_SUBMITTED.to_string()).into())
            } else {
                Ok(())
            }
        };
        if let Err(err) = check() {
            return if is_first {
                Err(err)
            } else {
                Ok(ItemTrashStep::Cancelled)
            };
        }
        let response = match self.client.delete_checked(&url, check).await {
            Ok(response) => response,
            Err(err) if err.downcast_ref::<Cancelled>().is_some() => {
                return if is_first {
                    Err(err)
                } else {
                    Ok(ItemTrashStep::Cancelled)
                };
            }
            Err(err) => return Ok(ItemTrashStep::Failed(format!("{err:#}"))),
        };
        if response.status().is_success() {
            return Ok(ItemTrashStep::Trashed);
        }
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if status == 404 {
            let what = item.kind.capitalized();
            return Ok(ItemTrashStep::Failed(format!(
                "{what} {} not found or insufficient permissions. Confluence returns 404 when \
                 the API user lacks space-level delete permission. Check Space Settings > \
                 Permissions.",
                item.id
            )));
        }
        let err: anyhow::Error = AtlassianError::ApiRequestFailed { status, body }.into();
        Ok(ItemTrashStep::Failed(format!("{err:#}")))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};
    use crate::test_support::{pat_client, sent_requests};

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    async fn mount_page(
        server: &MockServer,
        id: &str,
        title: &str,
        status: &str,
        parent: Option<(&str, &str)>,
    ) {
        let (parent_id, parent_type) = match parent {
            Some((pid, ptype)) => (json!(pid), json!(ptype)),
            None => (Value::Null, Value::Null),
        };
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id,
                "title": title,
                "status": status,
                "spaceId": "98765",
                "version": {"number": 1},
                "parentId": parent_id,
                "parentType": parent_type,
            })))
            .mount(server)
            .await;
    }

    async fn mount_space(server: &MockServer, homepage_id: Option<&str>) {
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "key": "ENG",
                "homepageId": homepage_id,
            })))
            .mount(server)
            .await;
    }

    async fn mount_children(server: &MockServer, collection: &str, id: &str, children: Value) {
        Mock::given(method("GET"))
            .and(path(format!(
                "/wiki/api/v2/{collection}/{id}/direct-children"
            )))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": children,
            })))
            .mount(server)
            .await;
    }

    async fn delete_paths(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| {
                let q = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{}{q}", r.url.path())
            })
            .collect()
    }

    #[tokio::test]
    async fn plans_and_deletes_pages_and_folders_bottom_up() {
        let server = MockServer::start().await;
        mount_page(&server, "100", "Root", "current", Some(("50", "page"))).await;
        mount_space(&server, Some("1")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([
                {"id": "200", "type": "folder", "title": "Specs", "status": "current"},
                {"id": "400", "type": "page", "title": "Roadmap", "status": "current"},
            ]),
        )
        .await;
        mount_children(
            &server,
            "folders",
            "200",
            json!([{"id": "300", "type": "page", "title": "API Design", "status": "current"}]),
        )
        .await;
        mount_children(&server, "pages", "300", json!([])).await;
        mount_children(&server, "pages", "400", json!([])).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let api = api(&server);
        let plan = api.plan_subtree_delete("100", SUBTREE_CLI).await.unwrap();
        assert_eq!(plan.count(), 4);
        assert_eq!(plan.counts(), (3, 1));
        assert_eq!(
            plan.target_phrase(),
            "page 100 (Root) and 3 items under it (2 pages and 1 folder; 4 in all)"
        );
        assert_eq!(
            plan.format_tree(),
            "└── Root (100)\n    ├── Specs (200) [folder]\n    │   └── API Design (300)\n    └── Roadmap (400)\n"
        );
        assert_eq!(
            plan.removal_paths().unwrap(),
            [
                "/wiki/api/v2/pages/300",
                "/wiki/api/v2/folders/200",
                "/wiki/api/v2/pages/400",
                "/wiki/api/v2/pages/100",
            ]
        );

        let report = api
            .apply_subtree_delete(&plan, Some(4), SUBTREE_CLI)
            .await
            .unwrap();
        assert_eq!(report.failure, None);
        assert_eq!(report.ids.trashed, ["300", "200", "400", "100"]);
        assert_eq!(
            delete_paths(&server).await,
            [
                "/wiki/api/v2/pages/300",
                "/wiki/api/v2/folders/200",
                "/wiki/api/v2/pages/400",
                "/wiki/api/v2/pages/100",
            ]
        );
    }

    #[test]
    fn target_phrases_and_restore_notes_cover_all_combinations() {
        let leaf = SubtreeDeletePlan {
            root: SubtreeNode {
                id: "10".to_string(),
                kind: SubtreeKind::Page,
                title: "Solo".to_string(),
                parent_id: None,
                children: Vec::new(),
            },
            root_status: "archived".to_string(),
            parent: None,
            space_key: Some("ENG".to_string()),
        };
        assert_eq!(leaf.target_phrase(), "archived page 10 (Solo)");
        assert_eq!(leaf.restore_note(false), None);
        assert_eq!(leaf.restore_note(true), None);

        let pages_only = SubtreeDeletePlan {
            root: SubtreeNode {
                id: "10".to_string(),
                kind: SubtreeKind::Page,
                title: "Root".to_string(),
                parent_id: None,
                children: vec![SubtreeNode {
                    id: "11".to_string(),
                    kind: SubtreeKind::Page,
                    title: "Child".to_string(),
                    parent_id: Some("10".to_string()),
                    children: Vec::new(),
                }],
            },
            root_status: "current".to_string(),
            parent: None,
            space_key: None,
        };
        assert_eq!(
            pages_only.target_phrase(),
            "page 10 (Root) and 1 page under it (2 pages in all)"
        );
        assert_eq!(
            pages_only.restore_note(true).as_deref(),
            Some("Restoring from the trash puts each item under the space's home page on its own.")
        );

        let folders_only = SubtreeDeletePlan {
            root: SubtreeNode {
                id: "10".to_string(),
                kind: SubtreeKind::Page,
                title: "Root".to_string(),
                parent_id: Some("5".to_string()),
                children: vec![SubtreeNode {
                    id: "11".to_string(),
                    kind: SubtreeKind::Folder,
                    title: "Docs".to_string(),
                    parent_id: Some("10".to_string()),
                    children: Vec::new(),
                }],
            },
            root_status: "current".to_string(),
            parent: Some(ContentParent {
                id: "5".to_string(),
                content_type: Some("folder".to_string()),
            }),
            space_key: None,
        };
        assert_eq!(
            folders_only.target_phrase(),
            "page 10 (Root) and 1 folder under it (2 items in all)"
        );
        assert_eq!(
            folders_only.restore_note(false).as_deref(),
            Some(
                "Page 10 is under folder 5; restoring from the trash puts each item under the \
                 space's home page on its own."
            )
        );
        assert!(folders_only.expect_count(1, SUBTREE_MCP).is_err());
    }

    #[tokio::test]
    async fn refuses_space_homepage_at_root_or_under_subtree() {
        // Root is the space homepage.
        let server = MockServer::start().await;
        mount_page(&server, "100", "Home", "current", None).await;
        mount_space(&server, Some("100")).await;
        let err = api(&server)
            .plan_subtree_delete("100", SUBTREE_CLI)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("home page of space ENG") && err.contains("Nothing was deleted"),
            "{err}"
        );

        // Descendant is the space homepage.
        let server = MockServer::start().await;
        mount_page(&server, "100", "Wrapper", "current", None).await;
        mount_space(&server, Some("200")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([{"id": "200", "type": "page", "title": "Home", "status": "current"}]),
        )
        .await;
        mount_children(&server, "pages", "200", json!([])).await;
        let err = api(&server)
            .plan_subtree_delete("100", SUBTREE_CLI)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("page 200 (Home) under it is the home page of space ENG"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn refuses_non_current_or_unsupported_descendants_before_deleting() {
        // Draft child under root.
        let server = MockServer::start().await;
        mount_page(&server, "100", "Root", "current", None).await;
        mount_space(&server, Some("1")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([{"id": "200", "type": "page", "title": "WIP", "status": "draft"}]),
        )
        .await;
        let err = api(&server)
            .plan_subtree_delete("100", SUBTREE_CLI)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("draft page 200") && err.contains("omit `--recursive`"),
            "{err}"
        );

        // Whiteboard child under root.
        let server = MockServer::start().await;
        mount_page(&server, "100", "Root", "current", None).await;
        mount_space(&server, Some("1")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([{"id": "200", "type": "whiteboard", "title": "Board", "status": "current"}]),
        )
        .await;
        let err = api(&server)
            .plan_subtree_delete("100", SUBTREE_MCP)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("whiteboard 200") && err.contains("omit `recursive: true`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn refuses_subtrees_exceeding_max_items() {
        let server = MockServer::start().await;
        mount_page(&server, "1", "Root", "current", None).await;
        mount_space(&server, None).await;
        let many: Vec<Value> = (2..=502)
            .map(
                |n| json!({"id": n.to_string(), "type": "page", "title": "P", "status": "current"}),
            )
            .collect();
        mount_children(&server, "pages", "1", Value::Array(many)).await;
        let err = api(&server)
            .plan_subtree_delete("1", SUBTREE_CLI)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("more than 500 items"), "{err}");
    }

    #[tokio::test]
    async fn stops_on_first_failure_without_deleting_ancestors() {
        let server = MockServer::start().await;
        mount_page(&server, "100", "Root", "current", None).await;
        mount_space(&server, Some("1")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([{"id": "200", "type": "page", "title": "Mid", "status": "current"}]),
        )
        .await;
        mount_children(
            &server,
            "pages",
            "200",
            json!([
                {"id": "300", "type": "page", "title": "Leaf 1", "status": "current"},
                {"id": "301", "type": "page", "title": "Leaf 2", "status": "current"},
            ]),
        )
        .await;
        mount_children(&server, "pages", "300", json!([])).await;
        mount_children(&server, "pages", "301", json!([])).await;

        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/300"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/301"))
            .respond_with(ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let plan = api.plan_subtree_delete("100", SUBTREE_CLI).await.unwrap();
        let report = api
            .apply_subtree_delete(&plan, None, SUBTREE_CLI)
            .await
            .unwrap();
        assert_eq!(report.ids.trashed, ["300"]);
        assert_eq!(report.ids.failed, ["301"]);
        assert_eq!(report.ids.not_tried, ["200", "100"]);
        assert_eq!(
            report.failure.as_deref(),
            Some(
                "Subtree delete of page 100 did not complete: of 4 items, 1 trashed, 1 failed \
                 and 2 not tried"
            )
        );
        assert_eq!(
            delete_paths(&server).await,
            ["/wiki/api/v2/pages/300", "/wiki/api/v2/pages/301"]
        );
    }

    #[tokio::test]
    async fn cancellation_before_and_between_deletes_is_honoured() {
        let server = MockServer::start().await;
        mount_page(&server, "100", "Root", "current", None).await;
        mount_space(&server, Some("1")).await;
        mount_children(
            &server,
            "pages",
            "100",
            json!([{"id": "200", "type": "page", "title": "Leaf", "status": "current"}]),
        )
        .await;
        mount_children(&server, "pages", "200", json!([])).await;

        let api = api(&server);
        let plan = api.plan_subtree_delete("100", SUBTREE_MCP).await.unwrap();

        // Cancelled before the first DELETE: fails with Cancelled and sends nothing.
        let err = interrupt::scope(
            cancelled(),
            api.apply_subtree_delete(&plan, Some(2), SUBTREE_MCP),
        )
        .await
        .unwrap_err();
        assert!(err.downcast_ref::<Cancelled>().is_some(), "{err}");
        assert!(delete_paths(&server).await.is_empty());

        // Cancelled while the first DELETE is in flight: sends the first, skips the root.
        let token = CancellationToken::new();
        Mock::given(method("DELETE"))
            .and(path("/wiki/api/v2/pages/200"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(204),
            })
            .expect(1)
            .mount(&server)
            .await;

        let report = interrupt::scope(token, api.apply_subtree_delete(&plan, Some(2), SUBTREE_MCP))
            .await
            .unwrap();
        assert_eq!(report.ids.trashed, ["200"]);
        assert_eq!(report.ids.not_tried, ["100"]);
        assert_eq!(report.results[1].detail.as_deref(), Some(NOT_SENT));
        assert_eq!(delete_paths(&server).await, ["/wiki/api/v2/pages/200"]);
    }

    #[tokio::test]
    async fn refused_under_server_dc_pat_before_any_request() {
        let server = MockServer::start().await;
        let api = ConfluenceApi::new(pat_client(&server.uri()));
        assert!(api.plan_subtree_delete("100", SUBTREE_CLI).await.is_err());
        let dummy = SubtreeDeletePlan {
            root: SubtreeNode {
                id: "100".to_string(),
                kind: SubtreeKind::Page,
                title: "Root".to_string(),
                parent_id: None,
                children: Vec::new(),
            },
            root_status: "current".to_string(),
            parent: None,
            space_key: None,
        };
        assert!(api
            .apply_subtree_delete(&dummy, None, SUBTREE_CLI)
            .await
            .is_err());
        assert!(sent_requests(&server).await.is_empty());
    }

    #[test]
    fn some_of_truncates_after_ten_items() {
        let eleven: Vec<String> = (1..=11).map(|n| format!("p{n}")).collect();
        assert!(some_of(&eleven).ends_with("and 1 more"));
    }
}
