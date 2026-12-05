//! One change made to every page or blog post a CQL query matches
//! (rust-works/jiraiya#469): labels added or removed, a move, a move to the
//! trash, a restriction, a watch or its removal.
//!
//! Confluence has no bulk form of these requests, so the matches are changed
//! one at a time with the same calls the single-page commands make. A run has
//! two steps, shared by `jiraiya confluence bulk` and the `confluence_bulk_*`
//! MCP tools:
//!
//! 1. [`ConfluenceApi::plan_bulk`] runs the query and reads what it needs to
//!    say what each match would get. It changes nothing, and is all a dry run
//!    does.
//! 2. [`ConfluenceApi::apply_bulk`] carries the plan out.
//!
//! A query can match far more than was meant, so a caller that goes on to the
//! second step first holds the plan to a count of matches it expects
//! ([`BulkPlan::expect_count`]).

use std::collections::HashMap;

use anyhow::{bail, Context, Result};
use futures::stream::{self, StreamExt, TryStreamExt};
use serde::Serialize;

use super::{
    check_labels_can_be_added, container_collection, ensure_movable, label_names, partition_labels,
    ConfluenceApi, ContentTypeHint, Gap, MoveRole, ResolvedRestriction, RestrictionSubject,
    LABELS_CLI, LABELS_MCP,
};
use crate::atlassian::confluence_types::{
    ConfluenceContentType, ConfluenceRestrictions, ConfluenceSearchResult, CrossSpaceMove,
    MovePosition, RestrictionReadOptions, SearchExcerpt, WatchTarget,
};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED, NOT_SENT};
use crate::atlassian::request_url::path_segment;

/// The most content one bulk run takes. A query matching more is refused.
pub const MAX_BULK_MATCHES: usize = 500;

/// How many of a plan's reads run at once. Writes are sent one at a time.
const CONCURRENT_READS: usize = 4;

/// How many IDs a refusal names before it counts the rest.
const NAMED_IN_REFUSAL: usize = 10;

/// What a bulk run changes on each match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BulkChange {
    /// Adds these labels.
    AddLabels(Vec<String>),
    /// Removes those of these labels the content has.
    RemoveLabels(Vec<String>),
    /// Moves each match under `target`, a page or folder.
    Move {
        /// The new parent.
        target: String,
        /// Whether a match in another space than the target's moves there.
        allow_cross_space: bool,
    },
    /// Moves each match to the trash.
    Delete,
    /// Grants one user or group a restriction.
    Restrict {
        /// `read` or `update`.
        operation: String,
        /// The user, by account ID. Give this or `group`.
        account_id: Option<String>,
        /// The group, by name or ID.
        group: Option<String>,
    },
    /// Makes the caller watch each match.
    Watch,
    /// Removes the caller's watch from each match.
    Unwatch,
}

impl BulkChange {
    /// The change with its values trimmed and checked, as far as that needs no
    /// request.
    ///
    /// # Errors
    ///
    /// When labels are missing or invalid, the move target is not an ID, the
    /// restriction's operation is neither `read` nor `update`, or it names no
    /// user or group, or both.
    pub fn checked(self) -> Result<Self> {
        let labels = |labels: &[String]| -> Result<Vec<String>> {
            let names = label_names(labels)?;
            if names.is_empty() {
                bail!("Name at least one label");
            }
            Ok(names)
        };
        Ok(match self {
            Self::AddLabels(given) => {
                let names = labels(&given)?;
                check_labels_can_be_added(&names)?;
                Self::AddLabels(names)
            }
            Self::RemoveLabels(given) => Self::RemoveLabels(labels(&given)?),
            Self::Move {
                target,
                allow_cross_space,
            } => {
                let target = target.trim().to_string();
                path_segment("target page ID", &target)?;
                Self::Move {
                    target,
                    allow_cross_space,
                }
            }
            Self::Restrict {
                operation,
                account_id,
                group,
            } => {
                if !matches!(operation.as_str(), "read" | "update") {
                    bail!("Invalid operation {operation:?}: must be \"read\" or \"update\"");
                }
                // A blank value counts as absent, as MCP clients often send "".
                let present = |value: Option<String>| {
                    value
                        .map(|value| value.trim().to_string())
                        .filter(|value| !value.is_empty())
                };
                let (account_id, group) = (present(account_id), present(group));
                match (&account_id, &group) {
                    (Some(_), Some(_)) => bail!("Name a user or a group, not both"),
                    (None, None) => bail!("Name a user (by account ID) or a group"),
                    _ => {}
                }
                Self::Restrict {
                    operation,
                    account_id,
                    group,
                }
            }
            change @ (Self::Delete | Self::Watch | Self::Unwatch) => change,
        })
    }

    /// The change's name in a report: `label add`, `move`, ...
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::AddLabels(_) => "label add",
            Self::RemoveLabels(_) => "label remove",
            Self::Move { .. } => "move",
            Self::Delete => "delete",
            Self::Restrict { .. } => "restrict",
            Self::Watch => "watch",
            Self::Unwatch => "unwatch",
        }
    }

    /// The change as a refusal words it: `add labels`, `move`, ...
    #[must_use]
    pub const fn verb(&self) -> &'static str {
        match self {
            Self::AddLabels(_) => "add labels",
            Self::RemoveLabels(_) => "remove labels",
            Self::Move { .. } => "move",
            Self::Delete => "delete",
            Self::Restrict { .. } => "restrict",
            Self::Watch => "watch",
            Self::Unwatch => "unwatch",
        }
    }

    /// Whether the change can be made to content of type `content_type`: every
    /// one takes pages, and all but a move take blog posts.
    fn takes(&self, content_type: ConfluenceContentType) -> bool {
        !matches!(
            (self, content_type),
            (Self::Move { .. }, ConfluenceContentType::BlogPost)
        )
    }
}

/// How a caller spells what a refusal tells it to do.
#[derive(Debug, Clone, Copy)]
pub struct BulkWording {
    /// How to allow a move into another space.
    pub cross_space: &'static str,
    /// The advice of a label change that meets other content.
    pub labels: ContentTypeHint,
}

/// The wording of `jiraiya confluence bulk`.
pub const BULK_CLI: BulkWording = BulkWording {
    cross_space: "pass --allow-cross-space",
    labels: LABELS_CLI,
};

/// The wording of the `confluence_bulk_*` MCP tools.
pub const BULK_MCP: BulkWording = BulkWording {
    cross_space: "pass `allow_cross_space: true`",
    labels: LABELS_MCP,
};

/// One page or blog post a query matched.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Match {
    id: String,
    content_type: ConfluenceContentType,
    space_key: String,
    title: String,
}

/// What a plan does with one match.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    /// It is changed; the text says anything particular to it.
    Change(Option<String>),
    /// It is left as it is, for this reason.
    Unchanged(String),
    /// It is under the match at this index, and goes where that one goes.
    With(usize),
}

/// What a bulk run would do, read from the site.
#[derive(Debug, Clone)]
pub struct BulkPlan {
    cql: String,
    change: BulkChange,
    matches: Vec<Match>,
    steps: Vec<Step>,
    /// The resolved user or group of a restriction.
    restriction: Option<Restriction>,
    notes: Vec<String>,
}

/// The user or group a restriction names, and the caller.
#[derive(Debug, Clone)]
struct Restriction {
    operation: String,
    subject: RestrictionSubject,
    /// The caller's account ID.
    caller: String,
}

/// What a restriction run does with one match, by the restrictions it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Grant {
    /// The subject is already named.
    InPlace,
    /// The subject is granted, after what keeps the caller's own access.
    Needed {
        /// The caller is granted `update` first. Confluence lets someone a
        /// view restriction names edit only where an edit restriction names
        /// them too, so the first view restriction on content would otherwise
        /// leave the caller unable to edit it.
        keep_editing: bool,
        /// The caller is granted the operation before the subject: a
        /// restriction naming only others would shut the caller out.
        caller_first: bool,
    },
}

impl Restriction {
    fn grant(&self, on: &ConfluenceRestrictions) -> Grant {
        let restricted = |operation: &str| {
            on.restrictions.iter().any(|entry| {
                entry.operation == operation
                    && (!entry.users.is_empty() || !entry.groups.is_empty())
            })
        };
        let in_place = on
            .restrictions
            .iter()
            .filter(|entry| entry.operation == self.operation)
            .any(|entry| match &self.subject {
                RestrictionSubject::User(id) => entry
                    .users
                    .iter()
                    .any(|user| user.account_id.as_deref() == Some(id.as_str())),
                RestrictionSubject::Group(group) => {
                    entry.groups.iter().any(|named| named.id == group.id)
                }
            });
        if in_place {
            return Grant::InPlace;
        }
        let first = !restricted(&self.operation);
        let is_caller = matches!(&self.subject, RestrictionSubject::User(id) if *id == self.caller);
        Grant::Needed {
            keep_editing: first && self.operation == "read" && !restricted("update"),
            caller_first: first && !is_caller,
        }
    }

    /// The grants to send, as operation and subject: those that keep the
    /// caller's access, then the one asked for.
    fn grants(&self, keep_editing: bool, caller_first: bool) -> Vec<(&str, RestrictionSubject)> {
        let caller = || RestrictionSubject::User(self.caller.clone());
        let mut grants = Vec::new();
        if keep_editing {
            grants.push(("update", caller()));
        }
        if caller_first {
            grants.push((self.operation.as_str(), caller()));
        }
        grants.push((self.operation.as_str(), self.subject.clone()));
        grants
    }

    /// What a dry run says of a match that gets these grants.
    fn foretold(&self, keep_editing: bool, caller_first: bool) -> Option<String> {
        let operation = &self.operation;
        match (keep_editing, caller_first) {
            (true, true) => Some(format!(
                "not restricted for {operation} yet, so you are granted it too, and update, so \
                 that you can still edit"
            )),
            (true, false) => Some("you are granted update too, so that you can still edit".into()),
            (false, true) => Some(format!(
                "not restricted for {operation} yet, so you are granted it too"
            )),
            (false, false) => None,
        }
    }
}

/// What a report says of a match whose caller was granted something as well.
fn granted_too(keep_editing: bool, caller_first: bool) -> Option<String> {
    let said = match (keep_editing, caller_first) {
        (true, true) => "you were granted it too, and update",
        (true, false) => "you were granted update too",
        (false, true) => "you were granted it too",
        (false, false) => return None,
    };
    Some(said.to_string())
}

/// The context of a grant that failed after others to the caller were made on
/// the same content.
#[derive(Debug)]
struct HalfGranted(String);

impl std::fmt::Display for HalfGranted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The outcome of a match a cancel left alone.
fn not_sent() -> (BulkOutcome, Option<String>) {
    (BulkOutcome::NotTried, Some(NOT_SENT.to_string()))
}

/// Whether `error` is a cancel that came before anything was sent.
fn unsubmitted(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<Cancelled>()
        .is_some_and(|cancelled| cancelled.0 == NOTHING_SUBMITTED)
}

/// What happened, or in a dry run would happen, to one match.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BulkOutcome {
    /// A dry run: it would be changed.
    WouldChange,
    /// It was changed.
    Changed,
    /// There was nothing to change.
    Unchanged,
    /// The change failed; the detail says why.
    Failed,
    /// Nothing was sent for it, since the run was cancelled.
    NotTried,
}

impl BulkOutcome {
    /// The outcome as text output spells it.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::WouldChange => "would change",
            Self::Changed => "changed",
            Self::Unchanged => "unchanged",
            Self::Failed => "failed",
            Self::NotTried => "not tried",
        }
    }
}

/// One match in a [`BulkReport`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkResult {
    /// Content ID.
    pub id: String,
    /// `page` or `blogpost`.
    #[serde(rename = "type")]
    pub content_type: ConfluenceContentType,
    /// Space key, or empty when the search named none.
    pub space_key: String,
    /// Title.
    pub title: String,
    /// What happened to it.
    pub outcome: BulkOutcome,
    /// What is particular to it: the labels added, why it failed, ...
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// The IDs of a report's matches, by outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct BulkIds {
    /// Those a dry run would change.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub would_change: Vec<String>,
    /// Those changed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub changed: Vec<String>,
    /// Those with nothing to change.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub unchanged: Vec<String>,
    /// Those whose change failed.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub failed: Vec<String>,
    /// Those nothing was sent for.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_tried: Vec<String>,
}

/// What a bulk run did, or what its dry run would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct BulkReport {
    /// `label add`, `label remove`, `move`, `delete`, `restrict`, `watch` or
    /// `unwatch`.
    pub operation: &'static str,
    /// The query.
    pub cql: String,
    /// Whether nothing was changed because only a preview was asked for.
    pub dry_run: bool,
    /// How many pages and blog posts the query matched: the count a run that
    /// changes them must expect.
    pub matched: usize,
    /// Why the run did not do all it set out to, when it did not.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub failure: Option<String>,
    /// The matches' IDs by outcome.
    pub ids: BulkIds,
    /// What else the change does.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    /// Each match, in the order the search gave them.
    pub results: Vec<BulkResult>,
}

impl BulkIds {
    /// Why a run of `operation` over `matched` did not do all it set out to,
    /// when it did not.
    fn failure(&self, operation: &str, matched: usize) -> Option<String> {
        let mut parts = Vec::new();
        if !self.failed.is_empty() {
            parts.push(format!("{} failed", self.failed.len()));
        }
        if !self.not_tried.is_empty() {
            parts.push(format!("{} not tried", self.not_tried.len()));
        }
        (!parts.is_empty()).then(|| {
            format!(
                "Bulk {operation} did not complete: of {matched} matched, {}",
                parts.join(" and ")
            )
        })
    }
}

/// `1 page`, `3 blog posts`, `2 pages and 1 blog post`.
fn count_of<'a>(types: impl Iterator<Item = &'a ConfluenceContentType>) -> String {
    let (mut pages, mut posts) = (0_usize, 0_usize);
    for content_type in types {
        match content_type {
            ConfluenceContentType::Page => pages += 1,
            ConfluenceContentType::BlogPost => posts += 1,
        }
    }
    let named = |n: usize, noun: &str| format!("{n} {noun}{}", if n == 1 { "" } else { "s" });
    match (pages, posts) {
        (pages, 0) => named(pages, "page"),
        (0, posts) => named(posts, "blog post"),
        (pages, posts) => format!("{} and {}", named(pages, "page"), named(posts, "blog post")),
    }
}

/// Up to [`NAMED_IN_REFUSAL`] of `items`, with a count of the rest.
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

impl BulkPlan {
    /// How many pages and blog posts the query matched.
    #[must_use]
    pub fn matched(&self) -> usize {
        self.matches.len()
    }

    /// How many matches the run would change, counting those that go with
    /// another.
    fn changing(&self) -> usize {
        (0..self.matches.len())
            .filter(|&at| self.changes(at))
            .count()
    }

    fn changes(&self, at: usize) -> bool {
        match &self.steps[at] {
            Step::Change(_) => true,
            Step::Unchanged(_) => false,
            Step::With(root) => matches!(self.steps[*root], Step::Change(_)),
        }
    }

    /// Whether the run would send any change.
    #[must_use]
    pub fn changes_anything(&self) -> bool {
        self.changing() > 0
    }

    /// What the run does, as a lower-case verb phrase: `add the label draft to
    /// 3 pages`.
    #[must_use]
    pub fn summary(&self) -> String {
        let what = count_of(self.matches.iter().map(|found| &found.content_type));
        let labels = |names: &[String]| {
            format!(
                "the label{} {}",
                if names.len() == 1 { "" } else { "s" },
                names.join(", ")
            )
        };
        match &self.change {
            BulkChange::AddLabels(names) => format!("add {} to {what}", labels(names)),
            BulkChange::RemoveLabels(names) => format!("remove {} from {what}", labels(names)),
            BulkChange::Move { target, .. } => format!("move {what} under {target}"),
            BulkChange::Delete => format!("move {what} to the trash"),
            BulkChange::Restrict { operation, .. } => {
                let subject = self
                    .restriction
                    .as_ref()
                    .map_or_else(String::new, |restriction| restriction.subject.label());
                format!("grant the {operation} restriction on {what} to {subject}")
            }
            BulkChange::Watch => format!("watch {what}"),
            BulkChange::Unwatch => format!("stop watching {what}"),
        }
    }

    /// What else the change does.
    #[must_use]
    pub fn notes(&self) -> &[String] {
        &self.notes
    }

    /// Fails unless the query matched exactly `expected` pages and blog posts:
    /// a query can come to match more, or other content, than the caller meant.
    ///
    /// # Errors
    ///
    /// When it matched another number.
    pub fn expect_count(&self, expected: usize) -> Result<()> {
        if expected != self.matched() {
            bail!(
                "Refusing to {}: the query matches {}, not the {expected} expected, so nothing \
                 was changed. Run the dry run to see what it matches.",
                self.summary(),
                self.matched()
            );
        }
        Ok(())
    }

    /// The report of a dry run.
    #[must_use]
    pub fn preview(&self) -> BulkReport {
        let outcomes = (0..self.matches.len())
            .map(|at| match &self.steps[at] {
                Step::Change(detail) => (BulkOutcome::WouldChange, detail.clone()),
                Step::Unchanged(why) => (BulkOutcome::Unchanged, Some(why.clone())),
                Step::With(root) => {
                    let root_id = &self.matches[*root].id;
                    let outcome = if self.changes(at) {
                        BulkOutcome::WouldChange
                    } else {
                        BulkOutcome::Unchanged
                    };
                    (
                        outcome,
                        Some(format!("goes with {root_id}, which it is under")),
                    )
                }
            })
            .collect();
        self.report(true, outcomes)
    }

    fn report(&self, dry_run: bool, outcomes: Vec<(BulkOutcome, Option<String>)>) -> BulkReport {
        let mut ids = BulkIds::default();
        let results = self
            .matches
            .iter()
            .zip(outcomes)
            .map(|(found, (outcome, detail))| {
                match outcome {
                    BulkOutcome::WouldChange => &mut ids.would_change,
                    BulkOutcome::Changed => &mut ids.changed,
                    BulkOutcome::Unchanged => &mut ids.unchanged,
                    BulkOutcome::Failed => &mut ids.failed,
                    BulkOutcome::NotTried => &mut ids.not_tried,
                }
                .push(found.id.clone());
                BulkResult {
                    id: found.id.clone(),
                    content_type: found.content_type,
                    space_key: found.space_key.clone(),
                    title: found.title.clone(),
                    outcome,
                    detail,
                }
            })
            .collect();
        BulkReport {
            operation: self.change.name(),
            cql: self.cql.clone(),
            dry_run,
            matched: self.matched(),
            failure: ids.failure(self.change.name(), self.matched()),
            ids,
            notes: self.notes.clone(),
            results,
        }
    }
}

/// The pages and blog posts among `hits`, in order. Anything else the change
/// cannot be made to refuses the whole run, rather than be passed over: a
/// query that matches it is not the query the caller meant.
fn matches_of(change: &BulkChange, hits: Vec<ConfluenceSearchResult>) -> Result<Vec<Match>> {
    let mut matches = Vec::with_capacity(hits.len());
    let mut refused = Vec::new();
    for hit in hits {
        let content_type = [ConfluenceContentType::Page, ConfluenceContentType::BlogPost]
            .into_iter()
            .find(|known| known.as_str() == hit.content_type)
            .filter(|known| change.takes(*known));
        match content_type {
            Some(content_type) if !hit.id.is_empty() => matches.push(Match {
                id: hit.id,
                content_type,
                space_key: hit.space_key,
                title: hit.title,
            }),
            _ => refused.push(format!("{} {}", hit.content_type, hit.id)),
        }
    }
    if !refused.is_empty() {
        let (takes, narrow) = if change.takes(ConfluenceContentType::BlogPost) {
            ("pages and blog posts", "type IN (page, blogpost)")
        } else {
            ("pages", "type = page")
        };
        bail!(
            "Refusing to {}: the query also matches content it does not take ({}). It takes \
             {takes} only: add `{narrow}` to the query. Nothing was changed.",
            change.verb(),
            some_of(&refused)
        );
    }
    Ok(matches)
}

impl ConfluenceApi {
    /// Runs `cql` and works out what `change` would do to each match, reading
    /// only: the search, and for a move the target and each match's ancestors,
    /// for a restriction the group named, the caller and each match's
    /// restrictions.
    ///
    /// # Errors
    ///
    /// When the change is invalid, the query is blank, matches nothing, more
    /// than [`MAX_BULK_MATCHES`] or content the change does not take, when a
    /// move is one that cannot be made, or when a read fails.
    pub async fn plan_bulk(
        &self,
        cql: &str,
        change: BulkChange,
        wording: BulkWording,
    ) -> Result<BulkPlan> {
        let change = change.checked()?;
        self.require_cloud("Changing Confluence content in bulk", Gap::CloudOnly)?;
        let cql = cql.trim();
        if cql.is_empty() {
            bail!("The CQL query must not be blank");
        }
        // One more than the limit, to tell "exactly the limit" from "too many".
        let limit = u32::try_from(MAX_BULK_MATCHES + 1).unwrap_or(u32::MAX);
        let found = self
            .client
            .search_confluence(cql, limit, SearchExcerpt::None)
            .await?;
        if found.results.len() > MAX_BULK_MATCHES || found.has_more {
            bail!(
                "The CQL query matches more than {MAX_BULK_MATCHES} results, the most one bulk \
                 run takes; narrow the query. Nothing was changed."
            );
        }
        if found.results.is_empty() {
            bail!("The CQL query matched nothing, so there is nothing to change: {cql}");
        }
        let listed = found.results.len();
        let counted = found.total_size.map_or(0, |total| total as usize);
        let matches = matches_of(&change, found.results)?;

        let mut notes = Vec::new();
        if counted > listed {
            notes.push(format!(
                "Confluence counts {counted} matches but listed {listed}: only those listed are \
                 acted on."
            ));
        }
        let mut restriction = None;
        let steps = match &change {
            BulkChange::Move {
                target,
                allow_cross_space,
            } => {
                notes.push(
                    "Everything under a page moves with it, matched or not, and takes on the \
                     restrictions of its new place."
                        .to_string(),
                );
                self.plan_bulk_move(&matches, target, *allow_cross_space, wording)
                    .await?
            }
            BulkChange::Restrict {
                operation,
                account_id,
                group,
            } => {
                let subject = self
                    .restriction_subject(account_id.as_deref(), group.as_deref())
                    .await?;
                let named = Restriction {
                    operation: operation.clone(),
                    subject,
                    caller: self.current_account_id().await?,
                };
                self.ensure_user_exists(&named).await?;
                if operation == "read" {
                    notes.push(
                        "Confluence passes a view restriction down to everything under a page."
                            .to_string(),
                    );
                    notes.push(
                        "Someone a view restriction names can edit only if an edit restriction \
                         names them too. Where neither restricts yet, you are granted update, so \
                         that you can still edit."
                            .to_string(),
                    );
                }
                let steps = self.plan_bulk_restrict(&matches, &named).await?;
                restriction = Some(named);
                steps
            }
            BulkChange::AddLabels(names) => {
                self.plan_bulk_labels(&matches, names, true, wording)
                    .await?
            }
            BulkChange::RemoveLabels(names) => {
                self.plan_bulk_labels(&matches, names, false, wording)
                    .await?
            }
            change => {
                if *change == BulkChange::Delete {
                    notes.push(
                        "Pages and folders under a deleted page are not deleted unless the query \
                         matches them: they move up to its parent, and restoring the page does \
                         not move them back."
                            .to_string(),
                    );
                }
                vec![Step::Change(None); matches.len()]
            }
        };
        Ok(BulkPlan {
            cql: cql.to_string(),
            change,
            matches,
            steps,
            restriction,
            notes,
        })
    }

    /// Plans adding the labels `names` to each match, or with `adding` false
    /// removing them, reading each one's labels.
    async fn plan_bulk_labels(
        &self,
        matches: &[Match],
        names: &[String],
        adding: bool,
        wording: BulkWording,
    ) -> Result<Vec<Step>> {
        let reads: Vec<_> = matches
            .iter()
            .map(|found| self.plan_labels(found, names, adding, wording))
            .collect();
        stream::iter(reads)
            .buffered(CONCURRENT_READS)
            .try_collect()
            .await
    }

    /// Plans a label change of one match.
    async fn plan_labels(
        &self,
        found: &Match,
        names: &[String],
        adding: bool,
        wording: BulkWording,
    ) -> Result<Step> {
        let (_, labels) = self
            .find_labels(found.content_type, &found.id, wording.labels, None)
            .await
            .with_context(|| {
                format!(
                    "Failed to read the labels of {}; nothing was changed",
                    found.id
                )
            })?;
        let on: Vec<String> = labels.into_iter().map(|label| label.name).collect();
        let (present, absent) = partition_labels(names.to_vec(), &on);
        let (changing, verb, why) = if adding {
            (absent, "adds", "already has them")
        } else {
            (present, "removes", "has none of them")
        };
        Ok(if changing.is_empty() {
            Step::Unchanged(why.to_string())
        } else {
            Step::Change(Some(format!("{verb} {}", changing.join(", "))))
        })
    }

    /// The ancestors of every match, in the order of the matches.
    async fn bulk_ancestors(&self, matches: &[Match]) -> Result<Vec<Vec<String>>> {
        // Made into futures first: a stream that maps them from the matches
        // as it goes is not `Send` for every lifetime, as the MCP tools need.
        let reads: Vec<_> = matches
            .iter()
            .map(|found| self.complete_ancestor_ids("pages", &found.id))
            .collect();
        stream::iter(reads)
            .buffered(CONCURRENT_READS)
            .try_collect()
            .await
    }

    /// The IDs above content `id` of v2 `collection`, from the top of the space
    /// down, failing when the list stops short of the top: what sits under
    /// what could not be told from a part of it.
    async fn complete_ancestor_ids(&self, collection: &str, id: &str) -> Result<Vec<String>> {
        let walk = self
            .walk_ancestors(collection, id)
            .await
            .with_context(|| format!("Failed to read the ancestors of {id}; nothing was moved"))?;
        if !walk.reaches_top {
            bail!("The ancestors of {id} could not all be listed, so nothing was moved");
        }
        Ok(walk
            .ancestors
            .into_iter()
            .map(|ancestor| ancestor.id)
            .collect())
    }

    /// Plans moving `matches` under `target`.
    ///
    /// A match under another match is not moved by itself: it goes with that
    /// one, and moving both would take it out from under it. A match already
    /// directly under the target stays.
    async fn plan_bulk_move(
        &self,
        matches: &[Match],
        target: &str,
        allow_cross_space: bool,
        wording: BulkWording,
    ) -> Result<Vec<Step>> {
        let content = self
            .read_content_space(target)
            .await
            .with_context(|| format!("Failed to read the target {target}; nothing was moved"))?;
        ensure_movable(&content, MoveRole::Target, target)?;
        let index: HashMap<&str, usize> = matches
            .iter()
            .enumerate()
            .map(|(at, found)| (found.id.as_str(), at))
            .collect();
        if index.contains_key(target) {
            bail!(
                "The query matches the target {target}, which cannot move under itself: exclude \
                 it (`id != {target}`). Nothing was moved."
            );
        }
        let collection = container_collection(content.content_type.as_deref()).unwrap_or("pages");
        let above_target = self.complete_ancestor_ids(collection, target).await?;
        if let Some(over) = above_target
            .iter()
            .find(|id| index.contains_key(id.as_str()))
        {
            bail!(
                "The target {target} is under {over}, which the query matches: a page cannot \
                 move under what is below it. Nothing was moved."
            );
        }

        let ancestors = self.bulk_ancestors(matches).await?;
        let steps: Vec<Step> = ancestors
            .iter()
            .map(|above| {
                // The topmost match above it, which is under no match itself.
                if let Some(&root) = above.iter().find_map(|id| index.get(id.as_str())) {
                    Step::With(root)
                } else if above.last().is_some_and(|parent| parent == target) {
                    Step::Unchanged("already directly under the target".to_string())
                } else {
                    Step::Change(None)
                }
            })
            .collect();

        if !allow_cross_space {
            let space = content
                .space_key()
                .with_context(|| format!("The target {target}; nothing was moved"))?;
            let mut elsewhere = Vec::new();
            for (found, step) in matches.iter().zip(&steps) {
                if !matches!(step, Step::Change(_)) {
                    continue;
                }
                // The search may name no space: it is read then, so that no
                // run starts that would be refused part way.
                let theirs = if found.space_key.is_empty() {
                    self.read_content_space(&found.id)
                        .await
                        .and_then(|content| content.space_key())
                        .with_context(|| {
                            format!(
                                "Failed to read the space of {}; nothing was moved",
                                found.id
                            )
                        })?
                } else {
                    found.space_key.clone()
                };
                if theirs != space {
                    elsewhere.push(format!("{} in {theirs}", found.id));
                }
            }
            if !elsewhere.is_empty() {
                bail!(
                    "Refusing to move into space {space}, the target's, from another ({}): that \
                     changes permissions, URLs and search scope. Nothing was moved. To move \
                     them, {}.",
                    some_of(&elsewhere),
                    wording.cross_space
                );
            }
        }
        Ok(steps)
    }

    /// Plans a restriction, reading each match's restrictions.
    async fn plan_bulk_restrict(
        &self,
        matches: &[Match],
        restriction: &Restriction,
    ) -> Result<Vec<Step>> {
        let reads: Vec<_> = matches
            .iter()
            .map(|found| self.plan_restriction(&found.id, restriction))
            .collect();
        stream::iter(reads)
            .buffered(CONCURRENT_READS)
            .try_collect()
            .await
    }

    /// Fails unless the user a restriction names, when not the caller, can be
    /// looked up: the caller is granted before the user is, so an account ID
    /// that names nobody would leave every match restricted to the caller.
    async fn ensure_user_exists(&self, restriction: &Restriction) -> Result<()> {
        let RestrictionSubject::User(id) = &restriction.subject else {
            return Ok(());
        };
        if *id == restriction.caller {
            return Ok(());
        }
        let user = self
            .client
            .get_confluence_user(id)
            .await
            .context("Failed to look up the user; nothing was changed")?;
        if let Some(why) = user.error {
            bail!("The user {id} cannot be looked up ({why}), so nothing was changed");
        }
        Ok(())
    }

    /// Plans a restriction of content `id`.
    async fn plan_restriction(&self, id: &str, restriction: &Restriction) -> Result<Step> {
        let on = self
            .get_content_restrictions(id, RestrictionReadOptions::default())
            .await
            .with_context(|| {
                format!("Failed to read the restrictions of {id}; nothing was changed")
            })?;
        Ok(match restriction.grant(&on) {
            Grant::InPlace => Step::Unchanged("already named".to_string()),
            Grant::Needed {
                keep_editing,
                caller_first,
            } => Step::Change(restriction.foretold(keep_editing, caller_first)),
        })
    }

    /// Carries out `plan`, one match at a time, if the query matched exactly
    /// `expected` pages and blog posts ([`BulkPlan::expect_count`]). One that
    /// fails does not stop the rest; a cancelled run
    /// ([`interrupt::requested`]) sends nothing more. The report says what
    /// happened to each.
    ///
    /// # Errors
    ///
    /// When the count differs, in which case nothing is sent.
    pub async fn apply_bulk(
        &self,
        plan: &BulkPlan,
        expected: usize,
        wording: BulkWording,
    ) -> Result<BulkReport> {
        plan.expect_count(expected)?;
        let mut outcomes: Vec<Option<(BulkOutcome, Option<String>)>> =
            vec![None; plan.matches.len()];
        // The match whose grants could not be finished, once there is one.
        let mut half_granted: Option<&str> = None;
        for (at, step) in plan.steps.iter().enumerate() {
            let outcome = match step {
                // Filled in once what it goes with is.
                Step::With(_) => continue,
                Step::Unchanged(why) => (BulkOutcome::Unchanged, Some(why.clone())),
                Step::Change(_) if interrupt::requested() => not_sent(),
                Step::Change(_) => match half_granted {
                    Some(id) => (
                        BulkOutcome::NotTried,
                        Some(format!(
                            "the run stopped, since the grants on {id} could not be finished"
                        )),
                    ),
                    None => match self.apply_to(plan, &plan.matches[at], wording).await {
                        Ok(outcome) => outcome,
                        // Cancelled between a match's read and its change.
                        Err(error) if unsubmitted(&error) => not_sent(),
                        Err(error) => {
                            // What failed this grant is likely to fail the
                            // next, and each would be left restricted to the
                            // caller.
                            if error.downcast_ref::<HalfGranted>().is_some() {
                                half_granted = Some(&plan.matches[at].id);
                            }
                            (BulkOutcome::Failed, Some(format!("{error:#}")))
                        }
                    },
                },
            };
            outcomes[at] = Some(outcome);
        }
        let outcomes = plan
            .steps
            .iter()
            .enumerate()
            .map(|(at, step)| match step {
                Step::With(root) => {
                    let id = &plan.matches[*root].id;
                    match outcomes[*root].as_ref().map(|(outcome, _)| *outcome) {
                        Some(BulkOutcome::Changed) => {
                            (BulkOutcome::Changed, Some(format!("went with {id}")))
                        }
                        Some(BulkOutcome::Unchanged) => {
                            (BulkOutcome::Unchanged, Some(format!("stays under {id}")))
                        }
                        Some(outcome @ BulkOutcome::NotTried) => (
                            outcome,
                            Some(format!("goes with {id}, which was not tried")),
                        ),
                        _ => (
                            BulkOutcome::Failed,
                            Some(format!("not moved: it goes with {id}, which failed")),
                        ),
                    }
                }
                _ => outcomes[at]
                    .clone()
                    .unwrap_or((BulkOutcome::NotTried, None)),
            })
            .collect();
        Ok(plan.report(false, outcomes))
    }

    /// Makes the plan's change to one match.
    async fn apply_to(
        &self,
        plan: &BulkPlan,
        found: &Match,
        wording: BulkWording,
    ) -> Result<(BulkOutcome, Option<String>)> {
        let id = found.id.as_str();
        let changed = |detail| Ok((BulkOutcome::Changed, detail));
        match &plan.change {
            BulkChange::AddLabels(names) => {
                let (_, sent) = self
                    .add_labels_to(found.content_type, id, names, wording.labels)
                    .await?;
                if sent.added.is_empty() {
                    return Ok((BulkOutcome::Unchanged, Some("already has them".to_string())));
                }
                changed(Some(format!("added {}", sent.added.join(", "))))
            }
            BulkChange::RemoveLabels(names) => {
                let (content_type, on) = self
                    .label_removal_target(found.content_type, id, wording.labels)
                    .await?;
                let (present, _) = partition_labels(names.clone(), &on);
                if present.is_empty() {
                    return Ok((BulkOutcome::Unchanged, Some("has none of them".to_string())));
                }
                if interrupt::requested() {
                    return Ok(not_sent());
                }
                let removed = self.remove_labels_from(content_type, id, &present).await?;
                changed(Some(format!("removed {}", removed.join(", "))))
            }
            BulkChange::Move {
                target,
                allow_cross_space,
            } => {
                let cross_space = if *allow_cross_space {
                    CrossSpaceMove::Allow
                } else {
                    CrossSpaceMove::Refuse(Some(wording.cross_space))
                };
                let moved = self
                    .move_page(id, target, MovePosition::Append, cross_space)
                    .await?;
                let left = moved
                    .previous_space_key
                    .map(|space| format!("left space {space}"));
                let said: Vec<String> = left.into_iter().chain(moved.warning).collect();
                changed((!said.is_empty()).then(|| said.join("; ")))
            }
            BulkChange::Delete => {
                self.delete_content(found.content_type, id, false).await?;
                changed(None)
            }
            BulkChange::Restrict { .. } => {
                let restriction = plan
                    .restriction
                    .as_ref()
                    .context("The plan has no restriction to grant")?;
                self.apply_restriction(restriction, id).await
            }
            BulkChange::Watch => {
                self.add_watcher(WatchTarget::Content(id), None).await?;
                changed(None)
            }
            BulkChange::Unwatch => {
                self.remove_watcher(WatchTarget::Content(id), None).await?;
                changed(None)
            }
        }
    }

    /// The requests of `grants` on content `id`, all made before any is sent.
    fn resolve_grants(
        &self,
        id: &str,
        grants: &[(&str, RestrictionSubject)],
    ) -> Result<Vec<ResolvedRestriction>> {
        grants
            .iter()
            .map(|(operation, subject)| self.restriction_on(id, operation, subject.clone()))
            .collect()
    }

    /// Grants the restriction on content `id`. Its restrictions are read again
    /// first: they may have changed since the plan, while the caller was asked.
    async fn apply_restriction(
        &self,
        restriction: &Restriction,
        id: &str,
    ) -> Result<(BulkOutcome, Option<String>)> {
        let on = self
            .get_content_restrictions(id, RestrictionReadOptions::default())
            .await?;
        let Grant::Needed {
            keep_editing,
            caller_first,
        } = restriction.grant(&on)
        else {
            return Ok((BulkOutcome::Unchanged, Some("already named".to_string())));
        };
        if interrupt::requested() {
            return Ok(not_sent());
        }
        let grants = restriction.grants(keep_editing, caller_first);
        let resolved = self.resolve_grants(id, &grants)?;
        let mut made: Vec<&str> = Vec::new();
        for (at, ((operation, _), grant)) in grants.iter().zip(&resolved).enumerate() {
            if at == 0 {
                self.grant_restriction(grant).await.with_context(|| {
                    if grants.len() == 1 {
                        format!("Could not grant the {operation} restriction")
                    } else {
                        format!(
                            "Could not grant you the {operation} restriction first, so nothing \
                             else was sent"
                        )
                    }
                })?;
            } else {
                // Once a grant is made, a cancel does not leave it alone on
                // the content.
                interrupt::run_to_end(self.grant_restriction(grant))
                    .await
                    .map_err(|error| {
                        let (noun, stays) = if made.len() == 1 {
                            ("restriction", "it stays")
                        } else {
                            ("restrictions", "they stay")
                        };
                        error.context(HalfGranted(format!(
                            "You were granted the {} {noun} first, and {stays}",
                            made.join(" and ")
                        )))
                    })?;
            }
            made.push(operation);
        }
        Ok((
            BulkOutcome::Changed,
            granted_too(keep_editing, caller_first),
        ))
    }
}

/// A mock site the tests of the bulk surfaces share.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_site {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::ConfluenceApi;
    use crate::atlassian::client::AtlassianClient;

    /// The account ID of the caller.
    pub(crate) const ME: &str = "111111111111111111111111";
    /// Another user's.
    pub(crate) const OTHER: &str = "222222222222222222222222";

    pub(crate) fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    /// A search hit that is content.
    pub(crate) fn hit(id: &str, content_type: &str, space: &str) -> Value {
        json!({"content": {
            "id": id, "type": content_type, "title": format!("T{id}"),
            "space": {"key": space}
        }})
    }

    /// Answers every search with `hits`.
    pub(crate) async fn mount_search(server: &MockServer, hits: Vec<Value>) {
        let total = hits.len();
        mount_get(
            server,
            "/wiki/rest/api/search",
            json!({"results": hits, "totalSize": total}),
        )
        .await;
    }

    /// Answers every search with the pages `ids` of space `ENG`.
    pub(crate) async fn mount_pages(server: &MockServer, ids: &[&str]) {
        mount_search(
            server,
            ids.iter().map(|id| hit(id, "page", "ENG")).collect(),
        )
        .await;
    }

    pub(crate) async fn mount_get(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    pub(crate) async fn mount(server: &MockServer, verb: &str, at: &str, status: u16) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(json!({"results": []})))
            .mount(server)
            .await;
    }

    /// The type, status and space of content `id`.
    pub(crate) async fn mount_content(
        server: &MockServer,
        id: &str,
        content_type: &str,
        space: &str,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/rest/api/content/{id}")))
            .and(query_param("expand", "space"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": id, "type": content_type, "status": "current", "space": {"key": space}
            })))
            .mount(server)
            .await;
    }

    /// The ancestors of the content `id` of v2 `collection`.
    pub(crate) async fn mount_above(
        server: &MockServer,
        collection: &str,
        id: &str,
        above: &[&str],
    ) {
        let results: Vec<_> = above
            .iter()
            .map(|id| json!({"id": id, "type": "page"}))
            .collect();
        mount_get(
            server,
            &format!("/wiki/api/v2/{collection}/{id}/ancestors"),
            json!({"results": results}),
        )
        .await;
    }

    /// Restrictions of content `id`: for each of `read` and `update`, the
    /// account IDs and group IDs named.
    pub(crate) async fn mount_restrictions(
        server: &MockServer,
        id: &str,
        read: (&[&str], &[&str]),
        update: (&[&str], &[&str]),
    ) {
        let entry = |operation: &str, (users, groups): (&[&str], &[&str])| {
            let users: Vec<_> = users.iter().map(|id| json!({"accountId": id})).collect();
            let groups: Vec<_> = groups
                .iter()
                .map(|id| json!({"id": id, "name": id}))
                .collect();
            json!({"operation": operation, "restrictions": {
                "user": {"results": users}, "group": {"results": groups}
            }})
        };
        mount_get(
            server,
            &format!("/wiki/rest/api/content/{id}/restriction"),
            json!({"results": [entry("read", read), entry("update", update)]}),
        )
        .await;
    }

    /// The caller ([`ME`]), the user [`OTHER`] and a group `devs` with ID
    /// `g1`.
    pub(crate) async fn mount_people(server: &MockServer) {
        mount_get(
            server,
            "/wiki/rest/api/user",
            json!({"accountId": OTHER, "displayName": "Other"}),
        )
        .await;
        mount_get(
            server,
            "/wiki/rest/api/user/current",
            json!({"accountId": ME, "displayName": "Me"}),
        )
        .await;
        mount_get(
            server,
            "/wiki/rest/api/group/picker",
            json!({"results": [{"id": "g1", "name": "devs", "type": "group"}]}),
        )
        .await;
    }

    /// Each request that was no `GET`, as `METHOD path?query`.
    pub(crate) async fn writes(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|request| request.method.as_str() != "GET")
            .map(|request| {
                let query = request
                    .url
                    .query()
                    .map(|query| format!("?{query}"))
                    .unwrap_or_default();
                format!("{} {}{query}", request.method, request.url.path())
            })
            .collect()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::test_site::*;
    use super::*;
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};

    const CQL: &str = "label = \"x\"";

    async fn plan(server: &MockServer, change: BulkChange) -> Result<BulkPlan> {
        api(server).plan_bulk(CQL, change, BULK_CLI).await
    }

    async fn apply(server: &MockServer, change: BulkChange) -> BulkReport {
        let api = api(server);
        let plan = api.plan_bulk(CQL, change, BULK_CLI).await.unwrap();
        api.apply_bulk(&plan, plan.matched(), BULK_CLI)
            .await
            .unwrap()
    }

    fn move_to(target: &str) -> BulkChange {
        BulkChange::Move {
            target: target.to_string(),
            allow_cross_space: false,
        }
    }

    fn restrict(operation: &str, account_id: Option<&str>, group: Option<&str>) -> BulkChange {
        BulkChange::Restrict {
            operation: operation.to_string(),
            account_id: account_id.map(String::from),
            group: group.map(String::from),
        }
    }

    fn label_list(names: &[&str]) -> serde_json::Value {
        let results: Vec<_> = names
            .iter()
            .map(|name| json!({"id": "9", "name": name, "prefix": "global"}))
            .collect();
        json!({"results": results})
    }

    async fn mount_labels(server: &MockServer, id: &str, names: &[&str]) {
        let at = format!("/wiki/api/v2/pages/{id}/labels");
        mount_get(server, &at, label_list(names)).await;
    }

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(ToString::to_string).collect()
    }

    fn outcomes(report: &BulkReport) -> Vec<(&str, BulkOutcome, Option<&str>)> {
        report
            .results
            .iter()
            .map(|result| (result.id.as_str(), result.outcome, result.detail.as_deref()))
            .collect()
    }

    #[test]
    fn a_change_is_checked_before_any_request() {
        for (change, said) in [
            (BulkChange::AddLabels(Vec::new()), "at least one label"),
            (BulkChange::RemoveLabels(Vec::new()), "at least one label"),
            (BulkChange::AddLabels(labels(&["a b"])), "splits a label"),
            (BulkChange::RemoveLabels(labels(&[" "])), "label name"),
            (move_to("  "), "target page ID"),
            (restrict("view", Some("a"), None), "Invalid operation"),
            (restrict("read", Some("a"), Some("g")), "not both"),
            (restrict("read", Some(" "), None), "Name a user"),
        ] {
            let error = change.clone().checked().unwrap_err().to_string();
            assert!(error.contains(said), "{change:?}: {error}");
        }
        assert_eq!(
            BulkChange::AddLabels(labels(&[" a ", "A"]))
                .checked()
                .unwrap(),
            BulkChange::AddLabels(labels(&["a"]))
        );
        assert_eq!(
            restrict("read", Some(""), Some(" devs "))
                .checked()
                .unwrap(),
            restrict("read", None, Some("devs"))
        );
        assert_eq!(move_to(" 9 ").checked().unwrap(), move_to("9"));
        for change in [BulkChange::Delete, BulkChange::Watch, BulkChange::Unwatch] {
            assert_eq!(change.clone().checked().unwrap(), change);
        }
    }

    #[test]
    fn counts_name_pages_and_blog_posts() {
        use ConfluenceContentType::{BlogPost, Page};
        for (types, said) in [
            (vec![Page], "1 page"),
            (vec![Page, Page], "2 pages"),
            (vec![BlogPost, BlogPost], "2 blog posts"),
            (vec![Page, BlogPost, Page], "2 pages and 1 blog post"),
        ] {
            assert_eq!(count_of(types.iter()), said);
        }
        let many: Vec<String> = (1..=12).map(|n| n.to_string()).collect();
        assert_eq!(some_of(&many), "1, 2, 3, 4, 5, 6, 7, 8, 9, 10 and 2 more");
        assert_eq!(some_of(&many[..2]), "1, 2");
    }

    #[tokio::test]
    async fn a_blank_query_and_one_that_matches_nothing_are_refused() {
        let server = MockServer::start().await;
        let error = api(&server)
            .plan_bulk("  ", BulkChange::Delete, BULK_CLI)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("must not be blank"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
        mount_pages(&server, &[]).await;
        let error = plan(&server, BulkChange::Delete).await.unwrap_err();
        assert!(error.to_string().contains("matched nothing"), "{error}");
    }

    #[tokio::test]
    async fn a_query_that_matches_too_many_is_refused() {
        let server = MockServer::start().await;
        let ids: Vec<String> = (0..=MAX_BULK_MATCHES).map(|n| n.to_string()).collect();
        let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
        mount_pages(&server, &ids).await;
        let error = plan(&server, BulkChange::Delete).await.unwrap_err();
        assert!(
            error.to_string().contains("more than 500 results"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn content_a_change_does_not_take_refuses_the_whole_run() {
        let server = MockServer::start().await;
        mount_search(
            &server,
            vec![
                hit("1", "page", "ENG"),
                hit("2", "comment", "ENG"),
                hit("3", "blogpost", "ENG"),
                json!({"space": {"key": "OPS"}}),
            ],
        )
        .await;
        let error = plan(&server, BulkChange::Delete)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("(comment 2, space OPS)"), "{error}");
        assert!(error.contains("`type IN (page, blogpost)`"), "{error}");
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert!(
            error.contains("(comment 2, blogpost 3, space OPS)"),
            "{error}"
        );
        assert!(error.contains("add `type = page`"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_count_other_than_expected_changes_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        let api = api(&server);
        let plan = api
            .plan_bulk(CQL, BulkChange::Delete, BULK_CLI)
            .await
            .unwrap();
        for expected in [0, 1, 3] {
            let error = api
                .apply_bulk(&plan, expected, BULK_CLI)
                .await
                .unwrap_err()
                .to_string();
            assert_eq!(
                error,
                format!(
                    "Refusing to move 2 pages to the trash: the query matches 2, not the \
                     {expected} expected, so nothing was changed. Run the dry run to see what \
                     it matches."
                )
            );
        }
        // Only the search was sent.
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_preview_lists_every_match_and_a_longer_count_is_noted() {
        let server = MockServer::start().await;
        mount_get(
            &server,
            "/wiki/rest/api/search",
            json!({"results": [hit("1", "page", "ENG"), hit("2", "blogpost", "OPS")],
                   "totalSize": 5}),
        )
        .await;
        let plan = plan(&server, BulkChange::Watch).await.unwrap();
        assert_eq!(plan.summary(), "watch 1 page and 1 blog post");
        assert!(plan.changes_anything());
        let report = plan.preview();
        assert!(report.dry_run);
        assert_eq!(report.matched, 2);
        assert_eq!(report.ids.would_change, ["1", "2"]);
        assert_eq!(report.failure, None);
        assert_eq!(
            plan.notes(),
            ["Confluence counts 5 matches but listed 2: only those listed are acted on."]
        );
    }

    #[tokio::test]
    async fn one_that_fails_does_not_stop_the_rest() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2", "3"]).await;
        mount(&server, "POST", "/wiki/rest/api/user/watch/content/1", 204).await;
        mount(&server, "POST", "/wiki/rest/api/user/watch/content/2", 403).await;
        mount(&server, "POST", "/wiki/rest/api/user/watch/content/3", 204).await;
        let report = apply(&server, BulkChange::Watch).await;
        assert!(!report.dry_run);
        assert_eq!(report.ids.changed, ["1", "3"]);
        assert_eq!(report.ids.failed, ["2"]);
        assert!(report.results[1].detail.as_deref().unwrap().contains("403"));
        assert_eq!(
            report.failure.as_deref(),
            Some("Bulk watch did not complete: of 3 matched, 1 failed")
        );
    }

    #[tokio::test]
    async fn unwatch_removes_each_watch() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        for id in ["1", "2"] {
            let at = format!("/wiki/rest/api/user/watch/content/{id}");
            mount(&server, "DELETE", &at, 204).await;
        }
        let report = apply(&server, BulkChange::Unwatch).await;
        assert_eq!(report.ids.changed, ["1", "2"]);
        assert_eq!(
            writes(&server).await,
            [
                "DELETE /wiki/rest/api/user/watch/content/1",
                "DELETE /wiki/rest/api/user/watch/content/2"
            ]
        );
    }

    #[tokio::test]
    async fn delete_trashes_each_and_never_purges() {
        let server = MockServer::start().await;
        mount_search(
            &server,
            vec![
                hit("1", "page", "ENG"),
                hit("2", "blogpost", "ENG"),
                hit("3", "page", "ENG"),
            ],
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/1",
            json!({"title": "A", "status": "current"}),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/blogposts/2",
            json!({"title": "B", "status": "current"}),
        )
        .await;
        // Already in the trash, though the search still lists it.
        mount_get(
            &server,
            "/wiki/api/v2/pages/3",
            json!({"title": "C", "status": "trashed"}),
        )
        .await;
        mount(&server, "DELETE", "/wiki/api/v2/pages/1", 204).await;
        mount(&server, "DELETE", "/wiki/api/v2/blogposts/2", 204).await;
        let report = apply(&server, BulkChange::Delete).await;
        assert_eq!(report.ids.changed, ["1", "2"]);
        assert_eq!(report.ids.failed, ["3"]);
        assert_eq!(
            writes(&server).await,
            [
                "DELETE /wiki/api/v2/pages/1",
                "DELETE /wiki/api/v2/blogposts/2"
            ]
        );
        assert!(report.notes[0].contains("move up to its parent"));
    }

    #[tokio::test]
    async fn labels_are_added_and_those_already_there_said() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount_labels(&server, "1", &[]).await;
        mount_labels(&server, "2", &["draft"]).await;
        mount(&server, "POST", "/wiki/rest/api/content/1/label", 200).await;
        let change = BulkChange::AddLabels(labels(&["draft"]));
        let preview = plan(&server, change.clone()).await.unwrap().preview();
        assert_eq!(
            outcomes(&preview),
            [
                ("1", BulkOutcome::WouldChange, Some("adds draft")),
                ("2", BulkOutcome::Unchanged, Some("already has them")),
            ]
        );
        let report = apply(&server, change).await;
        assert_eq!(
            outcomes(&report),
            [
                ("1", BulkOutcome::Changed, Some("added draft")),
                ("2", BulkOutcome::Unchanged, Some("already has them")),
            ]
        );
        assert_eq!(
            writes(&server).await,
            ["POST /wiki/rest/api/content/1/label"]
        );
    }

    /// What a match has can change between the plan and the change, which
    /// reads it again.
    #[tokio::test]
    async fn labels_changed_since_the_plan_are_left() {
        for adding in [true, false] {
            let server = MockServer::start().await;
            mount_pages(&server, &["1"]).await;
            let (first, then): (&[&str], &[&str]) = if adding {
                (&[], &["draft"])
            } else {
                (&["draft"], &[])
            };
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/1/labels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(label_list(first)))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            mount_labels(&server, "1", then).await;
            mount(&server, "POST", "/wiki/rest/api/content/1/label", 200).await;
            let change = if adding {
                BulkChange::AddLabels(labels(&["draft"]))
            } else {
                BulkChange::RemoveLabels(labels(&["draft"]))
            };
            let report = apply(&server, change).await;
            assert_eq!(report.ids.unchanged, ["1"], "{report:?}");
        }
    }

    #[tokio::test]
    async fn a_label_change_names_itself_when_it_refuses_other_content() {
        for (change, said) in [
            (
                BulkChange::AddLabels(labels(&["a"])),
                "Refusing to add labels: the query",
            ),
            (
                BulkChange::RemoveLabels(labels(&["a"])),
                "Refusing to remove labels: the query",
            ),
        ] {
            let server = MockServer::start().await;
            mount_search(&server, vec![hit("2", "comment", "OPS")]).await;
            let error = plan(&server, change).await.unwrap_err().to_string();
            assert!(error.starts_with(said), "{error}");
        }
    }

    #[tokio::test]
    async fn labels_that_cannot_be_read_change_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount(&server, "GET", "/wiki/api/v2/pages/1/labels", 500).await;
        let error = plan(&server, BulkChange::AddLabels(labels(&["draft"])))
            .await
            .unwrap_err();
        assert!(
            format!("{error:#}").starts_with("Failed to read the labels of 1; nothing was changed"),
            "{error:#}"
        );
    }

    /// A cancel that arrives while a match is read before its change leaves
    /// it, and the rest, not tried.
    #[tokio::test]
    async fn a_cancel_between_a_read_and_its_change_sends_nothing() {
        let changes = [
            BulkChange::AddLabels(labels(&["new"])),
            BulkChange::RemoveLabels(labels(&["old"])),
        ];
        for change in changes {
            let server = MockServer::start().await;
            mount_pages(&server, &["1", "2"]).await;
            mount_labels(&server, "2", &["old"]).await;
            let token = tokio_util::sync::CancellationToken::new();
            // Planned without a cancel; the read before the change cancels.
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/1/labels"))
                .respond_with(ResponseTemplate::new(200).set_body_json(label_list(&["old"])))
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/1/labels"))
                .respond_with(CancelOnRequest {
                    token: token.clone(),
                    response: ResponseTemplate::new(200).set_body_json(label_list(&["old"])),
                })
                .mount(&server)
                .await;
            let api = api(&server);
            let plan = api.plan_bulk(CQL, change, BULK_CLI).await.unwrap();
            let report = interrupt::scope(token, api.apply_bulk(&plan, 2, BULK_CLI))
                .await
                .unwrap();
            assert_eq!(report.ids.not_tried, ["1", "2"], "{report:?}");
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn only_the_labels_each_has_are_removed() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount_labels(&server, "1", &["old"]).await;
        mount_labels(&server, "2", &[]).await;
        mount(&server, "DELETE", "/wiki/rest/api/content/1/label", 204).await;
        let report = apply(&server, BulkChange::RemoveLabels(labels(&["old", "gone"]))).await;
        assert_eq!(
            outcomes(&report),
            [
                ("1", BulkOutcome::Changed, Some("removed old")),
                ("2", BulkOutcome::Unchanged, Some("has none of them")),
            ]
        );
        assert_eq!(
            writes(&server).await,
            ["DELETE /wiki/rest/api/content/1/label?name=old"]
        );
    }

    /// Pages 1 (to move), 2 (under 1), 3 (already under the target 9) and 4
    /// (under 3).
    async fn mount_tree(server: &MockServer) {
        mount_pages(server, &["1", "2", "3", "4"]).await;
        mount_content(server, "9", "page", "ENG").await;
        mount_above(server, "pages", "9", &["100"]).await;
        mount_above(server, "pages", "1", &["100"]).await;
        mount_above(server, "pages", "2", &["100", "1"]).await;
        mount_above(server, "pages", "3", &["100", "9"]).await;
        mount_above(server, "pages", "4", &["100", "9", "3"]).await;
    }

    #[tokio::test]
    async fn a_move_takes_what_is_under_a_match_with_it() {
        let server = MockServer::start().await;
        mount_tree(&server).await;
        mount_content(&server, "1", "page", "ENG").await;
        mount(
            &server,
            "PUT",
            "/wiki/rest/api/content/1/move/append/9",
            200,
        )
        .await;
        let api = api(&server);
        let plan = api.plan_bulk(CQL, move_to("9"), BULK_CLI).await.unwrap();
        assert_eq!(plan.summary(), "move 4 pages under 9");
        assert_eq!(
            outcomes(&plan.preview()),
            [
                ("1", BulkOutcome::WouldChange, None),
                (
                    "2",
                    BulkOutcome::WouldChange,
                    Some("goes with 1, which it is under")
                ),
                (
                    "3",
                    BulkOutcome::Unchanged,
                    Some("already directly under the target")
                ),
                (
                    "4",
                    BulkOutcome::Unchanged,
                    Some("goes with 3, which it is under")
                ),
            ]
        );
        assert!(writes(&server).await.is_empty());
        let report = api.apply_bulk(&plan, 4, BULK_CLI).await.unwrap();
        // The new position could not be read back, which the move says.
        assert_eq!(report.ids.changed, ["1", "2"]);
        assert_eq!(report.results[1].detail.as_deref(), Some("went with 1"));
        assert_eq!(report.results[3].detail.as_deref(), Some("stays under 3"));
        assert_eq!(
            writes(&server).await,
            ["PUT /wiki/rest/api/content/1/move/append/9"]
        );
    }

    #[tokio::test]
    async fn what_goes_with_a_move_that_fails_did_not_move() {
        let server = MockServer::start().await;
        mount_tree(&server).await;
        mount_content(&server, "1", "page", "ENG").await;
        mount(
            &server,
            "PUT",
            "/wiki/rest/api/content/1/move/append/9",
            403,
        )
        .await;
        let report = apply(&server, move_to("9")).await;
        assert_eq!(report.ids.failed, ["1", "2"]);
        assert_eq!(
            report.results[1].detail.as_deref(),
            Some("not moved: it goes with 1, which failed")
        );
    }

    #[tokio::test]
    async fn a_cancelled_run_sends_nothing_more() {
        let server = MockServer::start().await;
        mount_tree(&server).await;
        let api = api(&server);
        let plan = api.plan_bulk(CQL, move_to("9"), BULK_CLI).await.unwrap();
        let report = interrupt::scope(cancelled(), api.apply_bulk(&plan, 4, BULK_CLI))
            .await
            .unwrap();
        assert_eq!(report.ids.not_tried, ["1", "2"]);
        assert_eq!(
            report.results[1].detail.as_deref(),
            Some("goes with 1, which was not tried")
        );
        assert_eq!(
            report.failure.as_deref(),
            Some("Bulk move did not complete: of 4 matched, 2 not tried")
        );
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_cancel_during_a_run_stops_before_the_next() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        let token = tokio_util::sync::CancellationToken::new();
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/user/watch/content/1"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(204),
            })
            .mount(&server)
            .await;
        let api = api(&server);
        let plan = api
            .plan_bulk(CQL, BulkChange::Watch, BULK_CLI)
            .await
            .unwrap();
        let report = interrupt::scope(token, api.apply_bulk(&plan, 2, BULK_CLI))
            .await
            .unwrap();
        assert_eq!(report.ids.changed, ["1"]);
        assert_eq!(report.ids.not_tried, ["2"]);
    }

    #[tokio::test]
    async fn a_move_of_or_under_the_target_is_refused() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "9"]).await;
        mount_content(&server, "9", "page", "ENG").await;
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert!(error.contains("matches the target 9"), "{error}");

        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_content(&server, "9", "folder", "ENG").await;
        mount_above(&server, "folders", "9", &["1"]).await;
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert!(error.contains("The target 9 is under 1"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_move_across_spaces_needs_to_be_allowed() {
        let server = MockServer::start().await;
        mount_search(&server, vec![hit("1", "page", "ENG")]).await;
        mount_content(&server, "9", "page", "OPS").await;
        mount_above(&server, "pages", "9", &[]).await;
        mount_above(&server, "pages", "1", &[]).await;
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert_eq!(
            error,
            "Refusing to move into space OPS, the target's, from another (1 in ENG): that \
             changes permissions, URLs and search scope. Nothing was moved. To move them, \
             pass --allow-cross-space."
        );
        mount_content(&server, "1", "page", "ENG").await;
        mount(
            &server,
            "PUT",
            "/wiki/rest/api/content/1/move/append/9",
            200,
        )
        .await;
        let change = BulkChange::Move {
            target: "9".to_string(),
            allow_cross_space: true,
        };
        let report = apply(&server, change).await;
        assert_eq!(report.ids.changed, ["1"]);
    }

    /// A match the search names no space for is read, so that the run is
    /// refused before anything moves, not part way.
    #[tokio::test]
    async fn a_space_the_search_leaves_out_is_read_before_anything_moves() {
        let server = MockServer::start().await;
        mount_search(&server, vec![hit("1", "page", "OPS"), hit("2", "page", "")]).await;
        mount_content(&server, "9", "page", "OPS").await;
        for id in ["9", "1", "2"] {
            mount_above(&server, "pages", id, &[]).await;
        }
        let error = format!("{:#}", plan(&server, move_to("9")).await.unwrap_err());
        assert!(
            error.starts_with("Failed to read the space of 2; nothing was moved"),
            "{error}"
        );
        mount_content(&server, "2", "page", "ENG").await;
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert!(error.contains("from another (2 in ENG)"), "{error}");
        assert!(writes(&server).await.is_empty());
    }

    /// What a move says of the space left is kept beside a warning.
    #[tokio::test]
    async fn a_move_that_cannot_be_read_back_still_names_the_space_left() {
        let server = MockServer::start().await;
        mount_search(&server, vec![hit("1", "page", "ENG")]).await;
        mount_content(&server, "9", "page", "OPS").await;
        mount_above(&server, "pages", "9", &[]).await;
        mount_above(&server, "pages", "1", &[]).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "1", "type": "page", "status": "current", "space": {"key": "ENG"}
            })))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_content(&server, "1", "page", "OPS").await;
        mount(
            &server,
            "PUT",
            "/wiki/rest/api/content/1/move/append/9",
            200,
        )
        .await;
        let change = BulkChange::Move {
            target: "9".to_string(),
            allow_cross_space: true,
        };
        let report = apply(&server, change).await;
        let detail = report.results[0].detail.clone().unwrap();
        assert!(
            detail.starts_with("left space ENG; Page 1 was moved, but"),
            "{detail}"
        );
    }

    #[tokio::test]
    async fn a_move_whose_reads_fail_moves_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        let error = format!("{:#}", plan(&server, move_to("9")).await.unwrap_err());
        assert!(error.contains("nothing was moved"), "{error}");
        mount_content(&server, "9", "page", "ENG").await;
        mount_above(&server, "pages", "9", &[]).await;
        let error = format!("{:#}", plan(&server, move_to("9")).await.unwrap_err());
        assert!(
            error.starts_with("Failed to read the ancestors of 1; nothing was moved"),
            "{error}"
        );
        // A full batch whose top is of no known kind cannot be read past.
        let above: Vec<_> = (0..250)
            .map(|n| json!({"id": n.to_string(), "type": "mystery"}))
            .collect();
        mount_get(
            &server,
            "/wiki/api/v2/pages/1/ancestors",
            json!({"results": above}),
        )
        .await;
        let error = plan(&server, move_to("9")).await.unwrap_err().to_string();
        assert!(error.contains("could not all be listed"), "{error}");
    }

    #[tokio::test]
    async fn a_restriction_never_shuts_the_caller_out() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2", "3", "4"]).await;
        mount_people(&server).await;
        // Unrestricted for read; restricted for read to the caller; already
        // names the group; restricted for update alone.
        mount_restrictions(&server, "1", (&[], &[]), (&[], &[])).await;
        mount_restrictions(&server, "2", (&[ME], &[]), (&[], &[])).await;
        mount_restrictions(&server, "3", (&[ME], &["g1"]), (&[], &[])).await;
        mount_restrictions(&server, "4", (&[], &[]), (&[ME], &[])).await;
        for id in ["1", "2", "4"] {
            for operation in ["read", "update"] {
                let at = format!("/wiki/rest/api/content/{id}/restriction/byOperation/{operation}");
                mount(&server, "PUT", &format!("{at}/user"), 200).await;
                mount(&server, "PUT", &format!("{at}/byGroupId/g1"), 200).await;
            }
        }
        let api = api(&server);
        let plan = api
            .plan_bulk(CQL, restrict("read", None, Some("devs")), BULK_CLI)
            .await
            .unwrap();
        assert_eq!(
            plan.summary(),
            "grant the read restriction on 4 pages to group devs (g1)"
        );
        assert!(
            plan.notes()[1].contains("you are granted update"),
            "{:?}",
            plan.notes()
        );
        assert_eq!(
            outcomes(&plan.preview()),
            [
                (
                    "1",
                    BulkOutcome::WouldChange,
                    Some(
                        "not restricted for read yet, so you are granted it too, and update, so \
                         that you can still edit"
                    )
                ),
                ("2", BulkOutcome::WouldChange, None),
                ("3", BulkOutcome::Unchanged, Some("already named")),
                (
                    "4",
                    BulkOutcome::WouldChange,
                    Some("not restricted for read yet, so you are granted it too")
                ),
            ]
        );
        assert!(writes(&server).await.is_empty());
        let report = api.apply_bulk(&plan, 4, BULK_CLI).await.unwrap();
        assert_eq!(report.ids.changed, ["1", "2", "4"]);
        let detail = |at: usize| report.results[at].detail.as_deref();
        assert_eq!(detail(0), Some("you were granted it too, and update"));
        assert_eq!(detail(1), None);
        assert_eq!(detail(3), Some("you were granted it too"));
        let at = |id: &str, tail: &str| {
            format!("PUT /wiki/rest/api/content/{id}/restriction/byOperation/{tail}")
        };
        let me = |id: &str, operation: &str| at(id, &format!("{operation}/user?accountId={ME}"));
        assert_eq!(
            writes(&server).await,
            [
                me("1", "update"),
                me("1", "read"),
                at("1", "read/byGroupId/g1"),
                at("2", "read/byGroupId/g1"),
                me("4", "read"),
                at("4", "read/byGroupId/g1"),
            ]
        );
    }

    /// The first view restriction on content leaves whoever it names unable
    /// to edit, so restricting viewing to the caller grants update as well.
    #[tokio::test]
    async fn restricting_viewing_to_the_caller_keeps_the_caller_editing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", (&[], &[]), (&[], &[])).await;
        for operation in ["read", "update"] {
            let at = format!("/wiki/rest/api/content/1/restriction/byOperation/{operation}/user");
            mount(&server, "PUT", &at, 200).await;
        }
        let change = restrict("read", Some(ME), None);
        let preview = plan(&server, change.clone()).await.unwrap().preview();
        assert_eq!(
            preview.results[0].detail.as_deref(),
            Some("you are granted update too, so that you can still edit")
        );
        let report = apply(&server, change).await;
        assert_eq!(
            outcomes(&report),
            [(
                "1",
                BulkOutcome::Changed,
                Some("you were granted update too")
            )]
        );
        let me = |operation: &str| {
            format!(
                "PUT /wiki/rest/api/content/1/restriction/byOperation/{operation}/user?accountId={ME}"
            )
        };
        assert_eq!(writes(&server).await, [me("update"), me("read")]);
    }

    #[tokio::test]
    async fn restricting_editing_to_the_caller_grants_only_that() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", (&[], &[]), (&[], &[])).await;
        mount(
            &server,
            "PUT",
            "/wiki/rest/api/content/1/restriction/byOperation/update/user",
            200,
        )
        .await;
        let report = apply(&server, restrict("update", Some(ME), None)).await;
        assert_eq!(outcomes(&report), [("1", BulkOutcome::Changed, None)]);
        assert_eq!(writes(&server).await.len(), 1);
    }

    /// The restrictions are read again before granting: one that gained the
    /// subject while the caller was asked is left.
    #[tokio::test]
    async fn a_restriction_made_since_the_plan_is_left() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1/restriction"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"results": []})))
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        mount_restrictions(&server, "1", (&[OTHER], &[]), (&[], &[])).await;
        let report = apply(&server, restrict("read", Some(OTHER), None)).await;
        assert_eq!(
            outcomes(&report),
            [("1", BulkOutcome::Unchanged, Some("already named"))]
        );
        assert!(writes(&server).await.is_empty());
    }

    /// A grant that fails with nothing granted to the caller leaves the run
    /// going on.
    #[tokio::test]
    async fn a_grant_that_leaves_nothing_behind_does_not_stop_the_run() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1", "2"]).await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", (&[], &[]), (&[], &[])).await;
        mount_restrictions(&server, "2", (&[ME], &[]), (&[], &[])).await;
        let at = |id: &str, tail: &str| {
            format!("/wiki/rest/api/content/{id}/restriction/byOperation/{tail}")
        };
        mount(&server, "PUT", &at("1", "update/user"), 403).await;
        mount(&server, "PUT", &at("2", "read/byGroupId/g1"), 403).await;
        let report = apply(&server, restrict("read", None, Some("devs"))).await;
        assert_eq!(report.ids.failed, ["1", "2"]);
        let detail = |at: usize| report.results[at].detail.clone().unwrap();
        assert!(
            detail(0).starts_with(
                "Could not grant you the update restriction first, so nothing else was sent"
            ),
            "{}",
            detail(0)
        );
        assert!(
            detail(1).starts_with("Could not grant the read restriction"),
            "{}",
            detail(1)
        );
        assert_eq!(writes(&server).await.len(), 2);
    }

    /// A grant that fails after the caller's stops the run: the next would
    /// likely fail too, leaving more content restricted to the caller alone.
    #[tokio::test]
    async fn a_grant_that_fails_after_the_callers_stops_the_run() {
        for (failing, said, sent) in [
            (
                "read/byGroupId/g1",
                "You were granted the update and read restrictions first, and they stay",
                3,
            ),
            (
                "read/user",
                "You were granted the update restriction first, and it stays",
                2,
            ),
        ] {
            let server = MockServer::start().await;
            mount_pages(&server, &["1", "2", "3"]).await;
            mount_people(&server).await;
            for id in ["1", "2"] {
                mount_restrictions(&server, id, (&[], &[]), (&[], &[])).await;
            }
            mount_restrictions(&server, "3", (&[ME], &["g1"]), (&[], &[])).await;
            let at =
                |tail: &str| format!("/wiki/rest/api/content/1/restriction/byOperation/{tail}");
            mount(&server, "PUT", &at(failing), 400).await;
            for tail in ["update/user", "read/user", "read/byGroupId/g1"] {
                if tail != failing {
                    mount(&server, "PUT", &at(tail), 200).await;
                }
            }
            let report = apply(&server, restrict("read", None, Some("devs"))).await;
            assert_eq!(report.ids.failed, ["1"]);
            assert_eq!(report.ids.not_tried, ["2"]);
            // What needs nothing is still said to need nothing.
            assert_eq!(report.ids.unchanged, ["3"]);
            let detail = |at: usize| report.results[at].detail.clone().unwrap();
            assert!(detail(0).starts_with(said), "{}", detail(0));
            assert_eq!(
                detail(1),
                "the run stopped, since the grants on 1 could not be finished"
            );
            assert_eq!(writes(&server).await.len(), sent);
        }
    }

    /// The caller is granted before the user named, so one who cannot be
    /// looked up is refused before anything is granted.
    #[tokio::test]
    async fn a_user_who_cannot_be_looked_up_is_granted_nothing() {
        for (status, said) in [
            (404, "cannot be looked up (HTTP 404"),
            (401, "Failed to look up the user; nothing was changed"),
        ] {
            let server = MockServer::start().await;
            mount_pages(&server, &["1"]).await;
            mount(&server, "GET", "/wiki/rest/api/user", status).await;
            mount_people(&server).await;
            let error = plan(&server, restrict("read", Some(OTHER), None))
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(said), "{error:#}");
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_cancel_while_restrictions_are_read_again_grants_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        let token = tokio_util::sync::CancellationToken::new();
        let unrestricted = ResponseTemplate::new(200).set_body_json(json!({"results": []}));
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1/restriction"))
            .respond_with(unrestricted.clone())
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1/restriction"))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: unrestricted,
            })
            .mount(&server)
            .await;
        let api = api(&server);
        let plan = api
            .plan_bulk(CQL, restrict("read", None, Some("devs")), BULK_CLI)
            .await
            .unwrap();
        let report = interrupt::scope(token, api.apply_bulk(&plan, 1, BULK_CLI))
            .await
            .unwrap();
        assert_eq!(report.ids.not_tried, ["1"], "{report:?}");
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn each_change_and_outcome_is_worded() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_labels(&server, "1", &[]).await;
        for (change, summary) in [
            (
                BulkChange::AddLabels(labels(&["a"])),
                "add the label a to 1 page",
            ),
            (
                BulkChange::RemoveLabels(labels(&["a", "b"])),
                "remove the labels a, b from 1 page",
            ),
            (BulkChange::Unwatch, "stop watching 1 page"),
        ] {
            assert_eq!(plan(&server, change).await.unwrap().summary(), summary);
        }
        assert_eq!(BulkOutcome::Failed.label(), "failed");
        assert_eq!(BulkOutcome::NotTried.label(), "not tried");
    }

    #[tokio::test]
    async fn a_target_in_no_known_space_moves_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_get(
            &server,
            "/wiki/rest/api/content/9",
            json!({"id": "9", "type": "page", "status": "current"}),
        )
        .await;
        mount_above(&server, "pages", "9", &[]).await;
        mount_above(&server, "pages", "1", &[]).await;
        let error = format!("{:#}", plan(&server, move_to("9")).await.unwrap_err());
        assert!(
            error.starts_with("The target 9; nothing was moved"),
            "{error}"
        );
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn restrictions_that_cannot_be_read_change_nothing() {
        let server = MockServer::start().await;
        mount_pages(&server, &["1"]).await;
        mount_people(&server).await;
        let error = format!(
            "{:#}",
            plan(&server, restrict("read", None, Some("devs")))
                .await
                .unwrap_err()
        );
        assert!(
            error.starts_with("Failed to read the restrictions of 1; nothing was changed"),
            "{error}"
        );
    }
}
