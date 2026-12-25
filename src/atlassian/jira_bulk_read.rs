//! Reading several Jira issues, or their changelogs, in a few requests:
//! `POST /rest/api/3/issue/bulkfetch` and `POST /rest/api/3/changelog/bulkfetch`.
//!
//! A bulk move reads the issues it selects the same way
//! (`AtlassianClient::read_current_issues`), and a move's and a delete's
//! previews read their sub-tasks so (`AtlassianClient::read_current_subtasks`),
//! since `issue/bulkfetch` reads the issues themselves while a JQL search reads
//! an index that lags behind writes (rust-works/jiraiya#656,
//! rust-works/jiraiya#692).
//!
//! Both are Jira Cloud endpoints. Under a personal access token (Server or
//! Data Center) both reads are refused before anything is sent.
//!
//! `issue/bulkfetch` takes up to [`BULK_FETCH_ISSUES_MAX`] issue keys or IDs
//! in every request shape, so a longer list is split. It answers with the
//! issues in ascending ID order. A key that does not exist, or that the
//! caller cannot see, is left out without an error, so each key asked for is
//! matched to the issue returned for it (see `match_requested`). Jira also
//! finds an issue whose key differs in case or that has moved, and returns it
//! under its current key, without saying which key asked for it. It returns
//! an issue once however many of the keys asked for name it. When either
//! leaves it unclear which issue a key names, the key is asked for again (see
//! `to_ask_again`).
//!
//! Observed on a Cloud site, where `changelog/bulkfetch` differs from its
//! published schema:
//!
//! - Each issue's changes are named by issue ID only, so the keys are first
//!   mapped to IDs with `issue/bulkfetch`.
//! - `created` is epoch milliseconds, not the declared `date-time` string.
//! - An issue's changes come newest first, though the documentation says
//!   oldest first.
//! - Pages hold fewer changes than `maxResults`, and consecutive pages can
//!   repeat a change. So every page is read, changes are deduplicated by ID,
//!   and each issue's changes are sorted oldest first here.

use std::collections::{HashMap, HashSet};

use anyhow::{bail, Context, Result};
use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::Value;
use tokio::time::Instant;

use crate::atlassian::client::{
    changelog_entry, keep_newest, report_older_left_out, AtlassianClient,
};
use crate::atlassian::jira_bulk::is_missing;
use crate::atlassian::jira_bulk_move::StatusRaw;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{
    FieldSelection, JiraChangelogEntry, JiraChangelogEntryResponse, JiraChangelogItemResponse,
    JiraCommentAuthor, JiraIssue, JiraIssueEnvelope,
};
use crate::atlassian::request_url::{path_segment, query_list};

/// The most issue keys or IDs one `issue/bulkfetch` request takes whatever
/// the fields asked for. (Jira takes up to 1000 only for some field lists.)
pub const BULK_FETCH_ISSUES_MAX: usize = 100;

/// The most issue keys or IDs one `changelog/bulkfetch` request takes.
pub const BULK_FETCH_CHANGELOGS_MAX: usize = 1000;

/// The changes asked for per `changelog/bulkfetch` page (Jira's default).
const CHANGELOG_PAGE_SIZE: u32 = 1000;

/// Why a key asked for has no issue in a bulk read.
pub const NOT_RETURNED: &str =
    "Jira returned no issue for this key: it does not exist, or you do not have permission to \
     see it";

/// What the reason a key has no issue goes on with when asking for it again,
/// to find which issue it names, failed.
pub(crate) const ASKED_AGAIN_FAILED: &str =
    ". Asking for it again, to find which issue it names, failed: ";

/// What a bulk read found for one issue key.
#[derive(Debug, Clone)]
pub enum BulkOutcome<T> {
    /// What was read.
    Read(T),
    /// Why nothing was read.
    Failed(String),
}

/// One issue of a bulk read.
#[derive(Debug, Clone)]
pub struct BulkEntry<T> {
    /// The issue's key when it was read. Otherwise the key or ID asked for,
    /// or, for an issue Jira reported a failure for without one being asked
    /// for by that ID, its issue ID.
    pub key: String,
    /// What was read, or why not.
    pub outcome: BulkOutcome<T>,
}

impl<T> BulkEntry<T> {
    fn read(key: String, value: T) -> Self {
        Self {
            key,
            outcome: BulkOutcome::Read(value),
        }
    }

    fn failed(key: String, error: String) -> Self {
        Self {
            key,
            outcome: BulkOutcome::Failed(error),
        }
    }
}

// ── wire types ─────────────────────────────────────────────────────────────

/// `issue/bulkfetch`'s response. `names` is for every issue at once.
#[derive(Deserialize)]
struct BulkIssuesResponse {
    #[serde(default)]
    issues: Vec<JiraIssueEnvelope>,
    #[serde(rename = "issueErrors", default)]
    issue_errors: Vec<BulkIssueError>,
    #[serde(default)]
    names: std::collections::BTreeMap<String, String>,
}

impl BulkIssuesResponse {
    /// Whether Jira returned no issue and no issue error.
    fn is_empty(&self) -> bool {
        self.issues.is_empty() && self.issue_errors.is_empty()
    }
}

/// An issue `issue/bulkfetch` could not return, by issue ID.
#[derive(Deserialize)]
struct BulkIssueError {
    #[serde(default)]
    id: String,
    #[serde(rename = "errorMessage", default)]
    error_message: String,
}

/// A page of `changelog/bulkfetch`.
#[derive(Deserialize)]
struct BulkChangelogPage {
    #[serde(rename = "issueChangeLogs", default)]
    issue_change_logs: Vec<BulkIssueChangelog>,
    #[serde(rename = "nextPageToken", default)]
    next_page_token: Option<String>,
}

/// One issue's changes on a page, named by issue ID.
#[derive(Deserialize)]
struct BulkIssueChangelog {
    #[serde(rename = "issueId")]
    issue_id: String,
    #[serde(rename = "changeHistories", default)]
    change_histories: Vec<BulkChange>,
}

/// One change. `created` is epoch milliseconds in practice; a string is
/// accepted too, as the schema declares one.
#[derive(Deserialize)]
struct BulkChange {
    id: String,
    #[serde(default)]
    author: Option<JiraCommentAuthor>,
    #[serde(default)]
    created: Option<serde_json::Value>,
    #[serde(default)]
    items: Vec<JiraChangelogItemResponse>,
}

/// One change of one field, extracted from a changelog entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FieldChange {
    /// When the change occurred.
    pub(crate) at: jiff::Timestamp,
    /// The changed field's ID, or its name when Jira gives no ID.
    pub(crate) field_id: String,
    /// Previous value's ID (`from`).
    pub(crate) from: Option<String>,
    /// Previous value as text (`fromString`).
    pub(crate) from_string: Option<String>,
    /// New value's ID (`to`).
    pub(crate) to: Option<String>,
    /// New value as text (`toString`).
    pub(crate) to_string: Option<String>,
}

/// One status transition item extracted from a Jira changelog entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StatusChangeRaw {
    /// When the status change occurred.
    pub(crate) at: jiff::Timestamp,
    /// Previous status ID (`from`), when Jira gives one.
    pub(crate) from_id: Option<String>,
    /// Previous status name (`fromString`), when Jira gives one.
    pub(crate) from_name: Option<String>,
    /// New status ID (`to`), when Jira gives one.
    pub(crate) to_id: Option<String>,
    /// New status name (`toString`), when Jira gives one.
    pub(crate) to_name: Option<String>,
}

impl BulkChange {
    /// The time of the change as a [`jiff::Timestamp`], whether Jira gave
    /// epoch milliseconds or an ISO 8601 string.
    fn created_timestamp(&self) -> Option<jiff::Timestamp> {
        match self.created.as_ref()? {
            serde_json::Value::Number(n) => n
                .as_i64()
                .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok()),
            serde_json::Value::String(s) => crate::atlassian::search::parse_timestamp(s),
            _ => None,
        }
    }

    /// Orders an issue's changes oldest first: by time, then by ID.
    fn order_key(&self) -> (Option<i64>, u64, String) {
        (
            self.created_timestamp()
                .map(jiff::Timestamp::as_millisecond),
            self.id.parse().unwrap_or(u64::MAX),
            self.id.clone(),
        )
    }

    /// Extracts status transition items from this change, oldest-order ready.
    fn into_status_changes(self) -> Vec<StatusChangeRaw> {
        let Some(at) = self.created_timestamp() else {
            return Vec::new();
        };
        self.items
            .into_iter()
            .filter(|item| {
                item.field_id
                    .as_deref()
                    .is_some_and(|id| id.eq_ignore_ascii_case("status"))
                    || item.field.eq_ignore_ascii_case("status")
            })
            .map(|item| StatusChangeRaw {
                at,
                from_id: item.from,
                from_name: item.from_string,
                to_id: item.to,
                to_name: item.to_string,
            })
            .collect()
    }

    /// The change as the CLI and MCP report it, its time as RFC 3339 in UTC.
    fn into_entry(self) -> JiraChangelogEntry {
        let created = match self.created {
            Some(serde_json::Value::Number(n)) => n
                .as_i64()
                .and_then(|millis| jiff::Timestamp::from_millisecond(millis).ok())
                .map(crate::utils::time::rfc3339_millis),
            Some(serde_json::Value::String(s)) => Some(s),
            _ => None,
        };
        changelog_entry(JiraChangelogEntryResponse {
            id: self.id,
            author: self.author,
            created,
            items: self.items,
        })
    }
}

// ── matching keys to issues ────────────────────────────────────────────────

/// An issue `issue/bulkfetch` returned: its ID, its key and what was read.
struct Fetched<T> {
    id: String,
    key: String,
    value: T,
}

impl<T> Fetched<T> {
    /// Whether `identifier` is this issue's key, in any case, or its ID.
    fn is_named(&self, identifier: &str) -> bool {
        self.key.eq_ignore_ascii_case(identifier) || self.id == identifier
    }
}

/// The identifiers of a request to ask Jira for again (see [`to_ask_again`]).
struct AskAgain<'a> {
    /// The identifiers, in the order asked, each to be asked for alone.
    identifiers: Vec<&'a String>,
    /// Whether to ask for them in one request first, and for none alone if
    /// that returns nothing.
    together_first: bool,
}

/// Which identifiers of `requested` to ask Jira for again, to learn which
/// issue each stands for. Only those that name no issue or error returned are
/// in question: a moved issue's old key, for example, or a key that does not
/// exist.
///
/// When something returned is named by no identifier, it answers one of them,
/// and the response does not say which: Jira orders issues by ID, whatever the
/// order asked. So each is asked for alone, unless there is only one.
///
/// Otherwise any of them may still name an issue that another identifier names
/// too, such as its current key, which Jira returns only once. Most often they
/// are just missing, so they are asked for together first. Nothing is asked
/// when the response holds nothing for them to name.
fn to_ask_again<'a, T>(
    requested: &'a [String],
    fetched: &[Fetched<T>],
    errors: &[BulkIssueError],
) -> AskAgain<'a> {
    let mut identifiers: Vec<&String> = requested
        .iter()
        .filter(|wanted| {
            !fetched.iter().any(|f| f.is_named(wanted)) && !errors.iter().any(|e| e.id == **wanted)
        })
        .collect();
    let left_over = fetched
        .iter()
        .any(|f| !requested.iter().any(|wanted| f.is_named(wanted)))
        || errors.iter().any(|e| !requested.contains(&e.id));
    let clear = if left_over {
        identifiers.len() == 1
    } else {
        fetched.is_empty() && errors.is_empty()
    };
    if clear {
        identifiers.clear();
    }
    AskAgain {
        identifiers,
        together_first: !left_over,
    }
}

/// Matches the keys or IDs asked for to the issues and errors Jira returned
/// for them, one entry per identifier in the order asked.
///
/// An identifier matches an issue with that key in any case, or with that ID,
/// or with the ID in `answers`: the one Jira returned when the identifier was
/// asked for alone. An unmatched one matches an error for that issue ID, or
/// for the ID in `answers`. Jira also returns an issue that has moved under
/// its new key. So when exactly one identifier is unmatched and exactly one
/// issue or error is left over, the two are paired. Otherwise each unmatched
/// identifier fails with [`NOT_RETURNED`] (saying what else came back), and
/// the leftovers follow the requested entries.
fn match_requested<T: Clone>(
    requested: &[String],
    fetched: Vec<Fetched<T>>,
    errors: Vec<BulkIssueError>,
    answers: &HashMap<&str, String>,
) -> Vec<BulkEntry<T>> {
    let mut used_issues = vec![false; fetched.len()];
    let mut used_errors = vec![false; errors.len()];
    let mut entries: Vec<Option<BulkEntry<T>>> = requested
        .iter()
        .map(|wanted| {
            let answer = answers.get(wanted.as_str());
            if let Some(i) = fetched
                .iter()
                .position(|f| f.is_named(wanted) || answer == Some(&f.id))
            {
                used_issues[i] = true;
                let issue = &fetched[i];
                return Some(BulkEntry::read(issue.key.clone(), issue.value.clone()));
            }
            if let Some(i) = errors.iter().position(|e| e.id == *wanted) {
                used_errors[i] = true;
                let message = errors[i].error_message.clone();
                return Some(BulkEntry::failed(wanted.clone(), message));
            }
            let i = errors.iter().position(|e| answer == Some(&e.id))?;
            used_errors[i] = true;
            let error = &errors[i];
            Some(BulkEntry::failed(
                wanted.clone(),
                with_issue_id(&error.error_message, &error.id),
            ))
        })
        .collect();

    let mut leftovers: Vec<BulkEntry<T>> = fetched
        .into_iter()
        .zip(&used_issues)
        .filter(|(_, used)| !**used)
        .map(|(f, _)| BulkEntry::read(f.key, f.value))
        .collect();
    leftovers.extend(
        errors
            .into_iter()
            .zip(&used_errors)
            .filter(|(_, used)| !**used)
            .map(|(e, _)| BulkEntry::failed(e.id, e.error_message)),
    );

    let unmatched: Vec<usize> = (0..entries.len())
        .filter(|&i| entries[i].is_none())
        .collect();
    if let ([slot], [_]) = (unmatched.as_slice(), leftovers.as_slice()) {
        let mut entry = leftovers.remove(0);
        if let BulkOutcome::Failed(error) = &entry.outcome {
            entry = BulkEntry::failed(requested[*slot].clone(), with_issue_id(error, &entry.key));
        }
        entries[*slot] = Some(entry);
    }

    let reason = if leftovers.is_empty() {
        NOT_RETURNED.to_string()
    } else {
        let others: Vec<&str> = leftovers.iter().map(|e| e.key.as_str()).collect();
        format!(
            "{NOT_RETURNED}. Jira also returned {} that no key asked for ({}), one of which may \
             be this issue under a new key",
            plural(others.len(), "issue"),
            others.join(", ")
        )
    };
    let mut result: Vec<BulkEntry<T>> = entries
        .into_iter()
        .zip(requested)
        .map(|(entry, wanted)| {
            entry.unwrap_or_else(|| BulkEntry::failed(wanted.clone(), reason.clone()))
        })
        .collect();
    result.extend(leftovers);
    result
}

/// `error`, for an issue asked for by something other than its ID `id`.
fn with_issue_id(error: &str, id: &str) -> String {
    format!("{error} (issue ID {id})")
}

/// `n` and `noun`, with an `s` unless `n` is 1.
fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

// ── client methods ─────────────────────────────────────────────────────────

/// What [`AtlassianClient::read_current_issues`] found.
pub(crate) struct CurrentIssues {
    /// The issues read, each once, under their current keys.
    pub(crate) issues: Vec<JiraIssueEnvelope>,
    /// The keys or IDs asked for that name no issue the caller can see.
    pub(crate) missing: Vec<String>,
}

/// An issue a key or ID stands for, as [`AtlassianClient::read_named_issues`]
/// finds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NamedIssue {
    /// Its ID.
    pub(crate) id: String,
    /// Its key, as Jira spells it now.
    pub(crate) key: String,
}

/// An entry of a `subtasks` field.
#[derive(Debug, Deserialize)]
pub(crate) struct SubtaskRaw {
    #[serde(default)]
    pub(crate) id: String,
    pub(crate) key: String,
    #[serde(default)]
    pub(crate) fields: SubtaskFieldsRaw,
}

/// The fields Jira gives with a [`SubtaskRaw`], as far as they are read.
#[derive(Debug, Default, Deserialize)]
pub(crate) struct SubtaskFieldsRaw {
    #[serde(default)]
    pub(crate) summary: Option<String>,
    #[serde(default)]
    pub(crate) status: Option<StatusRaw>,
}

/// What [`AtlassianClient::read_current_subtasks`] found.
pub(crate) struct CurrentSubtasks {
    /// The issues read, as in [`CurrentIssues::issues`], each with those of
    /// its sub-tasks that were not asked for themselves.
    pub(crate) issues: Vec<(JiraIssueEnvelope, Vec<SubtaskRaw>)>,
    /// The keys or IDs asked for that name no issue the caller can see.
    pub(crate) missing: Vec<String>,
}

/// Takes the field `name` out of `issue`; one left out reads as empty.
pub(crate) fn field_of<T: Default + DeserializeOwned>(
    issue: &mut JiraIssueEnvelope,
    name: &str,
) -> Result<T> {
    match issue.fields.remove(name) {
        None | Some(Value::Null) => Ok(T::default()),
        Some(value) => serde_json::from_value(value)
            .with_context(|| format!("Failed to parse the {name} of issue {}", issue.key)),
    }
}

impl AtlassianClient {
    /// Reads `fields` of the issues `keys` names (keys or IDs) as they are
    /// now, in requests of up to [`BULK_FETCH_ISSUES_MAX`] keys.
    ///
    /// `issue/bulkfetch` leaves out a key it cannot return and returns an
    /// issue that has moved under its new key. So when it returns fewer issues
    /// than it was asked for, each key none came back under is then read on
    /// its own. As many issues as keys leaves none unaccounted for, and no
    /// further read, however many came back under new keys.
    ///
    /// # Errors
    ///
    /// When a request fails; a key that names no issue is not an error.
    pub(crate) async fn read_current_issues(
        &self,
        keys: &[String],
        fields: &[String],
    ) -> Result<CurrentIssues> {
        let mut issues: Vec<JiraIssueEnvelope> = Vec::with_capacity(keys.len());
        let mut seen: HashSet<String> = HashSet::new();
        let mut missing = Vec::new();
        for chunk in keys.chunks(BULK_FETCH_ISSUES_MAX) {
            let response = self.post_issue_bulkfetch(chunk, fields, false).await?;
            let found: HashSet<String> = response
                .issues
                .iter()
                .flat_map(|i| [i.key.to_ascii_uppercase(), i.id.clone()])
                .collect();
            let returned: HashSet<&str> = response.issues.iter().map(|i| i.id.as_str()).collect();
            let all_returned = returned.len() >= chunk.len();
            issues.extend(
                response
                    .issues
                    .into_iter()
                    .filter(|i| seen.insert(i.id.clone())),
            );
            if all_returned {
                continue;
            }
            for key in chunk
                .iter()
                .filter(|k| !found.contains(&k.to_ascii_uppercase()))
            {
                match self.get_issue_envelope(key, fields).await {
                    Ok(issue) => {
                        if seen.insert(issue.id.clone()) {
                            issues.push(issue);
                        }
                    }
                    Err(err) if is_missing(&err) => missing.push(key.clone()),
                    Err(err) => return Err(err.context(format!("Failed to read issue {key}"))),
                }
            }
        }
        Ok(CurrentIssues { issues, missing })
    }

    /// Reads `fields` and the sub-tasks of the issues `keys` names, as
    /// [`Self::read_current_issues`] reads them, from the `subtasks` field of
    /// each: a search would miss a sub-task just created.
    ///
    /// A sub-task that is asked for itself is left out, so that it is not
    /// counted twice: one `keys` names by its key in any case or by its ID, or
    /// by another key that reads as it, such as the one it had before it
    /// moved.
    ///
    /// # Errors
    ///
    /// When a request fails or a `subtasks` field cannot be parsed; a key that
    /// names no issue is not an error.
    pub(crate) async fn read_current_subtasks(
        &self,
        keys: &[String],
        fields: &[String],
    ) -> Result<CurrentSubtasks> {
        let mut fields = fields.to_vec();
        fields.push("subtasks".to_string());
        let read = self.read_current_issues(keys, &fields).await?;
        let named: HashSet<String> = keys
            .iter()
            .cloned()
            .chain(
                read.issues
                    .iter()
                    .flat_map(|i| [i.key.clone(), i.id.clone()]),
            )
            .map(|k| k.to_ascii_uppercase())
            .collect();
        let mut issues = Vec::with_capacity(read.issues.len());
        for mut issue in read.issues {
            let mut subtasks: Vec<SubtaskRaw> = field_of(&mut issue, "subtasks")?;
            subtasks
                .retain(|s| !named.contains(&s.key.to_ascii_uppercase()) && !named.contains(&s.id));
            issues.push((issue, subtasks));
        }
        Ok(CurrentSubtasks {
            issues,
            missing: read.missing,
        })
    }

    /// Reads which issue each of `names` (keys or IDs) stands for now, in
    /// requests of up to [`BULK_FETCH_ISSUES_MAX`] names, and further ones as
    /// in [`Self::bulk_fetch_issues`]. A key in another case and a moved
    /// issue's old key stand for the issue.
    ///
    /// Returns one entry per name, in the order given, `None` where Jira
    /// returns no issue for it.
    ///
    /// # Errors
    ///
    /// When a request fails, a further one included, since a name left
    /// unmatched by it may stand for any issue.
    pub(crate) async fn read_named_issues(
        &self,
        names: &[String],
    ) -> Result<Vec<Option<NamedIssue>>> {
        let mut found = Vec::with_capacity(names.len());
        for chunk in names.chunks(BULK_FETCH_ISSUES_MAX) {
            let (entries, failed) = self.read_issue_ids(chunk).await?;
            if let Some(why) = failed {
                bail!("Failed to find which issue each key stands for: {why}");
            }
            // The first entries are those of `chunk`, in its order.
            found.extend(
                entries
                    .into_iter()
                    .take(chunk.len())
                    .map(|entry| match entry.outcome {
                        BulkOutcome::Read(id) => Some(NamedIssue { id, key: entry.key }),
                        BulkOutcome::Failed(_) => None,
                    }),
            );
        }
        Ok(found)
    }

    /// [`Self::match_chunk`] for one request for the IDs of the issues
    /// `chunk` names.
    async fn read_issue_ids(
        &self,
        chunk: &[String],
    ) -> Result<(Vec<BulkEntry<String>>, Option<String>)> {
        let summary = ["summary".to_string()];
        let response = self.post_issue_bulkfetch(chunk, &summary, false).await?;
        let fetched = response
            .issues
            .into_iter()
            .map(|envelope| Fetched {
                value: envelope.id.clone(),
                id: envelope.id,
                key: envelope.key,
            })
            .collect();
        Ok(self
            .match_chunk(chunk, fetched, response.issue_errors, None)
            .await)
    }

    /// `GET /rest/api/3/issue/{key}` with `fields`, as Jira answers it.
    async fn get_issue_envelope(&self, key: &str, fields: &[String]) -> Result<JiraIssueEnvelope> {
        let url = format!(
            "{}?fields={}",
            self.jira_api_url(&format!("issue/{}", path_segment("issue key", key)?)),
            query_list(fields.iter().map(String::as_str))
        );
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue response",
        )
        .await
    }

    /// Reads the issues `keys` names (keys or IDs) with the fields of
    /// `selection`, as [`Self::get_issue_with_fields`] reads one, in
    /// requests of up to [`BULK_FETCH_ISSUES_MAX`] keys.
    ///
    /// Returns one entry per key, in the order given, each the issue (under
    /// its own key) or why it could not be read; see `match_requested` for
    /// keys that differ from the issue's. When the response leaves it unclear
    /// which issue such a key names, if any, it is asked for again (see
    /// `to_ask_again`). If one of those requests fails, what was read is still
    /// returned, and the keys left unpaired say why.
    ///
    /// # Errors
    ///
    /// Under a personal access token, before anything is sent; when a field
    /// name cannot be resolved; or when a request fails.
    pub async fn bulk_fetch_issues(
        &self,
        keys: &[String],
        selection: FieldSelection,
    ) -> Result<Vec<BulkEntry<JiraIssue>>> {
        self.require_jira_cloud("Reading Jira issues in bulk", ServerDcGap::CloudOnly)?;
        let (fields, keeps_reporter) = self.issue_read_fields(&selection).await?;
        let mut entries = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BULK_FETCH_ISSUES_MAX) {
            let response = self.post_issue_bulkfetch(chunk, &fields, true).await?;
            let names = response.names;
            let fetched = response
                .issues
                .into_iter()
                .map(|envelope| {
                    let (id, key) = (envelope.id.clone(), envelope.key.clone());
                    let mut issue = envelope.into_issue_named(&selection, &names);
                    if !keeps_reporter {
                        issue.custom_fields.retain(|field| field.id != "reporter");
                    }
                    Fetched {
                        id,
                        key,
                        value: issue,
                    }
                })
                .collect();
            let (matched, _) = self
                .match_chunk(chunk, fetched, response.issue_errors, None)
                .await;
            entries.extend(matched);
        }
        Ok(entries)
    }

    /// Reads the changelogs of the issues `keys` names (keys or IDs), each
    /// oldest first and cut to its newest `limit` changes (`0` for all), with
    /// a warning for each issue that loses older ones, as
    /// [`Self::get_changelog`] reads one.
    ///
    /// Maps the keys to issue IDs with `issue/bulkfetch` (with further
    /// requests as in [`Self::bulk_fetch_issues`]), then reads every page of
    /// `changelog/bulkfetch` for up to [`BULK_FETCH_CHANGELOGS_MAX`] issues
    /// at a time. Returns one entry per key, as
    /// [`Self::bulk_fetch_issues`] does. Change times are RFC 3339 in UTC.
    ///
    /// # Errors
    ///
    /// Under a personal access token, before anything is sent; when a request
    /// fails; or when Jira gives a page token it has given before.
    pub async fn bulk_fetch_changelogs(
        &self,
        keys: &[String],
        limit: u32,
    ) -> Result<Vec<BulkEntry<Vec<JiraChangelogEntry>>>> {
        self.require_jira_cloud("Reading Jira changelogs in bulk", ServerDcGap::CloudOnly)?;
        let mut issue_ids: Vec<BulkEntry<String>> = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BULK_FETCH_ISSUES_MAX) {
            issue_ids.extend(self.read_issue_ids(chunk).await?.0);
        }

        let mut ids: Vec<String> = Vec::new();
        for entry in &issue_ids {
            if let BulkOutcome::Read(id) = &entry.outcome {
                if !ids.contains(id) {
                    ids.push(id.clone());
                }
            }
        }
        let mut changes: HashMap<String, HashMap<String, BulkChange>> = HashMap::new();
        for chunk in ids.chunks(BULK_FETCH_CHANGELOGS_MAX) {
            self.read_changelog_pages(chunk, None, &mut changes).await?;
        }

        let limit = limit as usize;
        // Each issue's kept entries, and how many it has in all.
        let changelogs: HashMap<String, (Vec<JiraChangelogEntry>, usize)> = changes
            .into_iter()
            .map(|(id, by_id)| {
                let mut list: Vec<BulkChange> = by_id.into_values().collect();
                list.sort_by_key(BulkChange::order_key);
                let total = list.len();
                keep_newest(&mut list, limit);
                let entries = list.into_iter().map(BulkChange::into_entry).collect();
                (id, (entries, total))
            })
            .collect();
        Ok(issue_ids
            .into_iter()
            .map(|entry| BulkEntry {
                outcome: match entry.outcome {
                    BulkOutcome::Read(id) => {
                        let (entries, total) = changelogs.get(&id).cloned().unwrap_or_default();
                        report_older_left_out(
                            &entry.key,
                            "changelog entries",
                            entries.len(),
                            total,
                        );
                        BulkOutcome::Read(entries)
                    }
                    BulkOutcome::Failed(error) => BulkOutcome::Failed(error),
                },
                key: entry.key,
            })
            .collect())
    }

    /// [`match_requested`] for the response to one request for `chunk`, after
    /// the further requests [`to_ask_again`] calls for.
    ///
    /// The first of those requests to fail ends them, so that what the
    /// response already holds is not lost with it. Each identifier still to
    /// be asked for alone that then fails for want of an issue says why, and
    /// so does the second value returned.
    async fn match_chunk<T: Clone + Send>(
        &self,
        chunk: &[String],
        fetched: Vec<Fetched<T>>,
        errors: Vec<BulkIssueError>,
        deadline: Option<Instant>,
    ) -> (Vec<BulkEntry<T>>, Option<String>) {
        let summary = ["summary".to_string()];
        let again = to_ask_again(chunk, &fetched, &errors);
        let mut ask = again.identifiers.as_slice();
        let mut answers = HashMap::new();
        let mut stopped = None;
        // Asking for a single identifier alone is asking for them together.
        if again.together_first && ask.len() > 1 {
            let together: Vec<String> = ask.iter().copied().cloned().collect();
            let answer = self.post_issue_bulkfetch_until(&together, &summary, deadline);
            match answer.await {
                Ok(response) if response.is_empty() => ask = &[],
                Ok(_) => {}
                Err(error) => {
                    stopped = Some((ask, format!("{error:#}")));
                    ask = &[];
                }
            }
        }
        for (at, identifier) in ask.iter().enumerate() {
            let alone = std::slice::from_ref(*identifier);
            let answer = self.post_issue_bulkfetch_until(alone, &summary, deadline);
            match answer.await {
                Ok(response) => {
                    let id = response
                        .issues
                        .into_iter()
                        .map(|issue| issue.id)
                        .chain(response.issue_errors.into_iter().map(|error| error.id))
                        .next();
                    if let Some(id) = id {
                        answers.insert(identifier.as_str(), id);
                    }
                }
                Err(error) => {
                    stopped = Some((&ask[at..], format!("{error:#}")));
                    break;
                }
            }
        }
        let mut entries = match_requested(chunk, fetched, errors, &answers);
        let failed = stopped.as_ref().map(|(_, why)| why.clone());
        if let Some((unasked, why)) = stopped {
            // The first entries are those of `chunk`, in its order.
            for (entry, wanted) in entries.iter_mut().zip(chunk) {
                match &mut entry.outcome {
                    BulkOutcome::Failed(reason)
                        if unasked.contains(&wanted) && reason.starts_with(NOT_RETURNED) =>
                    {
                        reason.push_str(ASKED_AGAIN_FAILED);
                        reason.push_str(&why);
                    }
                    _ => {}
                }
            }
        }
        (entries, failed)
    }

    /// `POST /rest/api/3/issue/bulkfetch` for `ids` with `fields`, and
    /// `expand: ["names"]` when `names` is set.
    async fn post_issue_bulkfetch(
        &self,
        ids: &[String],
        fields: &[String],
        names: bool,
    ) -> Result<BulkIssuesResponse> {
        let url = self.jira_api_url("issue/bulkfetch");
        let mut body = serde_json::json!({ "issueIdsOrKeys": ids, "fields": fields });
        if names {
            body["expand"] = serde_json::json!(["names"]);
        }
        let response = self
            .post_json(&url, &body)
            .await
            .context("Failed to send JIRA bulk issue read")?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA bulk issue response",
        )
        .await
    }

    /// Reads raw [`JiraIssueEnvelope`]s for `keys` (keys or IDs) with `fields`,
    /// preserving request order and resolving moved keys / case differences via
    /// [`Self::match_chunk`], reporting unreadable keys as
    /// [`BulkOutcome::Failed`].
    pub(crate) async fn bulk_fetch_issue_envelopes(
        &self,
        keys: &[String],
        fields: &[String],
    ) -> Result<Vec<BulkEntry<JiraIssueEnvelope>>> {
        self.bulk_fetch_issue_envelopes_until(keys, fields, None)
            .await
    }

    /// [`Self::bulk_fetch_issue_envelopes`], giving up at `deadline`. A
    /// further request still unanswered then ends them as one that fails
    /// does, so that what was already read is returned.
    ///
    /// # Errors
    ///
    /// Also with [`tokio::time::error::Elapsed`], when the request for a
    /// chunk of keys is unanswered at `deadline`.
    pub(crate) async fn bulk_fetch_issue_envelopes_until(
        &self,
        keys: &[String],
        fields: &[String],
        deadline: Option<Instant>,
    ) -> Result<Vec<BulkEntry<JiraIssueEnvelope>>> {
        self.require_jira_cloud("Reading Jira issues in bulk", ServerDcGap::CloudOnly)?;
        let mut entries = Vec::with_capacity(keys.len());
        for chunk in keys.chunks(BULK_FETCH_ISSUES_MAX) {
            let response = self
                .post_issue_bulkfetch_until(chunk, fields, deadline)
                .await?;
            let fetched = response
                .issues
                .into_iter()
                .map(|envelope| Fetched {
                    id: envelope.id.clone(),
                    key: envelope.key.clone(),
                    value: envelope,
                })
                .collect();
            let (matched, _) = self
                .match_chunk(chunk, fetched, response.issue_errors, deadline)
                .await;
            entries.extend(matched);
        }
        Ok(entries)
    }

    /// [`Self::post_issue_bulkfetch`] without `names`, unanswered at
    /// `deadline` given up.
    async fn post_issue_bulkfetch_until(
        &self,
        ids: &[String],
        fields: &[String],
        deadline: Option<Instant>,
    ) -> Result<BulkIssuesResponse> {
        let request = self.post_issue_bulkfetch(ids, fields, false);
        match deadline {
            Some(deadline) => tokio::time::timeout_at(deadline, request).await?,
            None => request.await,
        }
    }

    /// Reads status-only changelogs for `issue_ids` via
    /// `POST /rest/api/3/changelog/bulkfetch` (`fieldIds: ["status"]`),
    /// deduplicated by change ID and ordered oldest first.
    pub(crate) async fn bulk_fetch_status_changelogs(
        &self,
        issue_ids: &[String],
    ) -> Result<HashMap<String, Vec<StatusChangeRaw>>> {
        self.require_jira_cloud("Reading Jira changelogs in bulk", ServerDcGap::CloudOnly)?;
        let mut changes: HashMap<String, HashMap<String, BulkChange>> = HashMap::new();
        for chunk in issue_ids.chunks(BULK_FETCH_CHANGELOGS_MAX) {
            self.read_changelog_pages(chunk, Some(&["status"]), &mut changes)
                .await?;
        }
        Ok(changes
            .into_iter()
            .map(|(id, by_id)| {
                let mut list: Vec<BulkChange> = by_id.into_values().collect();
                list.sort_by_key(BulkChange::order_key);
                let items = list
                    .into_iter()
                    .flat_map(BulkChange::into_status_changes)
                    .collect();
                (id, items)
            })
            .collect())
    }

    /// Reads the changes of the fields `field_ids` (at most 10) of the issues
    /// `issue_ids`, by issue ID, deduplicated by change ID and ordered oldest
    /// first. An issue with none has no entry.
    ///
    /// # Errors
    ///
    /// Under a personal access token, before anything is sent; when a request
    /// fails; or when a change has no readable time, since leaving it out
    /// would misstate the history.
    pub(crate) async fn bulk_fetch_field_changes(
        &self,
        issue_ids: &[String],
        field_ids: &[&str],
    ) -> Result<HashMap<String, Vec<FieldChange>>> {
        self.require_jira_cloud("Reading Jira changelogs in bulk", ServerDcGap::CloudOnly)?;
        let mut changes: HashMap<String, HashMap<String, BulkChange>> = HashMap::new();
        for chunk in issue_ids.chunks(BULK_FETCH_CHANGELOGS_MAX) {
            self.read_changelog_pages(chunk, Some(field_ids), &mut changes)
                .await?;
        }
        let mut fields = HashMap::new();
        for (id, by_id) in changes {
            let mut list: Vec<BulkChange> = by_id.into_values().collect();
            list.sort_by_key(BulkChange::order_key);
            let mut items = Vec::new();
            for change in list {
                let Some(at) = change.created_timestamp() else {
                    bail!(
                        "Jira gave no readable time for change {} of issue {id}",
                        change.id
                    );
                };
                for item in change.items {
                    let field_id = item.field_id.unwrap_or(item.field);
                    if field_ids.contains(&field_id.as_str()) {
                        items.push(FieldChange {
                            at,
                            field_id,
                            from: item.from,
                            from_string: item.from_string,
                            to: item.to,
                            to_string: item.to_string,
                        });
                    }
                }
            }
            fields.insert(id, items);
        }
        Ok(fields)
    }

    /// Reads every page of `POST /rest/api/3/changelog/bulkfetch` for the
    /// issue `ids` into `changes`, by issue ID and then change ID, so a
    /// change repeated on a later page is kept once.
    async fn read_changelog_pages(
        &self,
        ids: &[String],
        field_ids: Option<&[&str]>,
        changes: &mut HashMap<String, HashMap<String, BulkChange>>,
    ) -> Result<()> {
        let url = self.jira_api_url("changelog/bulkfetch");
        let mut tokens: HashSet<String> = HashSet::new();
        let mut token: Option<String> = None;
        loop {
            let mut body = serde_json::json!({
                "issueIdsOrKeys": ids,
                "maxResults": CHANGELOG_PAGE_SIZE,
            });
            if let Some(fields) = field_ids.filter(|f| !f.is_empty()) {
                body["fieldIds"] = serde_json::json!(fields);
            }
            if let Some(token) = &token {
                body["nextPageToken"] = serde_json::json!(token);
            }
            let response = self
                .post_json(&url, &body)
                .await
                .context("Failed to send JIRA bulk changelog read")?;
            let page: BulkChangelogPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA bulk changelog response",
            )
            .await?;
            for log in page.issue_change_logs {
                let by_id = changes.entry(log.issue_id).or_default();
                for change in log.change_histories {
                    by_id.entry(change.id.clone()).or_insert(change);
                }
            }
            match page.next_page_token.filter(|t| !t.is_empty()) {
                Some(next) => {
                    if !tokens.insert(next.clone()) {
                        bail!(
                            "Jira gave a changelog page token it had given before, so the \
                             changelogs were not read to the end"
                        );
                    }
                    token = Some(next);
                }
                None => return Ok(()),
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;
    use wiremock::matchers::{body_json, body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "u@t.com", "tok").unwrap()
    }

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_string()).collect()
    }

    fn issue(id: &str, key: &str) -> serde_json::Value {
        json!({
            "id": id,
            "key": key,
            "fields": {
                "summary": format!("Summary of {key}"),
                "status": {"name": "To Do"},
                "reporter": {"displayName": "Alice", "accountId": "123456:abc"},
                "customfield_10001": 5
            }
        })
    }

    /// The JSON bodies of the requests the server received at `at`.
    async fn bodies(server: &MockServer, at: &str) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == at)
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    /// What was read for `entry`, if it was.
    fn read_of<T>(entry: &BulkEntry<T>) -> Option<&T> {
        match &entry.outcome {
            BulkOutcome::Read(value) => Some(value),
            BulkOutcome::Failed(_) => None,
        }
    }

    /// Why `entry` failed, if it did.
    fn failure_of<T>(entry: &BulkEntry<T>) -> Option<&str> {
        match &entry.outcome {
            BulkOutcome::Read(_) => None,
            BulkOutcome::Failed(error) => Some(error),
        }
    }

    fn summary(entry: &BulkEntry<JiraIssue>) -> &str {
        &read_of(entry).expect("read").summary
    }

    fn failure<T>(entry: &BulkEntry<T>) -> &str {
        failure_of(entry).expect("failed")
    }

    // ── match_requested ────────────────────────────────────────────────

    fn fetched(id: &str, key: &str) -> Fetched<String> {
        Fetched {
            id: id.to_string(),
            key: key.to_string(),
            value: format!("value of {key}"),
        }
    }

    fn error(id: &str, message: &str) -> BulkIssueError {
        BulkIssueError {
            id: id.to_string(),
            error_message: message.to_string(),
        }
    }

    fn read_value(entry: &BulkEntry<String>) -> &str {
        read_of(entry).expect("read")
    }

    #[test]
    fn the_test_helpers_tell_a_read_from_a_failure() {
        let read: BulkEntry<String> = BulkEntry::read("PROJ-1".to_string(), "v".to_string());
        let failed: BulkEntry<String> = BulkEntry::failed("PROJ-2".to_string(), "e".to_string());
        assert!(read_of(&failed).is_none());
        assert!(failure_of(&read).is_none());
        assert_eq!(read_value(&read), "v");
        assert_eq!(failure(&failed), "e");
    }

    #[test]
    fn matches_in_the_order_asked_by_key_in_any_case_or_by_id() {
        let entries = match_requested(
            &keys(&["PROJ-3", "proj-1", "10002"]),
            vec![
                fetched("10001", "PROJ-1"),
                fetched("10002", "PROJ-2"),
                fetched("10003", "PROJ-3"),
            ],
            vec![],
            &HashMap::new(),
        );
        let got: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| (e.key.as_str(), read_value(e)))
            .collect();
        assert_eq!(
            got,
            [
                ("PROJ-3", "value of PROJ-3"),
                ("PROJ-1", "value of PROJ-1"),
                ("PROJ-2", "value of PROJ-2"),
            ]
        );
    }

    #[test]
    fn a_key_left_out_fails_and_the_rest_are_read() {
        let entries = match_requested(
            &keys(&["PROJ-1", "PROJ-404"]),
            vec![fetched("10001", "PROJ-1")],
            vec![],
            &HashMap::new(),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(read_value(&entries[0]), "value of PROJ-1");
        assert_eq!(entries[1].key, "PROJ-404");
        assert_eq!(failure(&entries[1]), NOT_RETURNED);
    }

    #[test]
    fn an_error_for_an_id_asked_for_fails_that_id() {
        let entries = match_requested(
            &keys(&["10009", "PROJ-1"]),
            vec![fetched("10001", "PROJ-1")],
            vec![error("10009", "Try again later")],
            &HashMap::new(),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "10009");
        assert_eq!(failure(&entries[0]), "Try again later");
    }

    #[test]
    fn one_unmatched_key_takes_the_one_issue_returned_under_another_key() {
        // A moved issue comes back under its new key.
        let entries = match_requested(
            &keys(&["OLD-7", "PROJ-1"]),
            vec![fetched("10001", "PROJ-1"), fetched("10007", "NEW-3")],
            vec![],
            &HashMap::new(),
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "NEW-3");
        assert_eq!(read_value(&entries[0]), "value of NEW-3");
    }

    #[test]
    fn one_unmatched_key_takes_the_one_error_left_over() {
        let entries = match_requested::<String>(
            &keys(&["PROJ-9"]),
            vec![],
            vec![error("10009", "Try again later")],
            &HashMap::new(),
        );
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].key, "PROJ-9");
        assert_eq!(failure(&entries[0]), "Try again later (issue ID 10009)");
    }

    #[test]
    fn leftovers_that_cannot_be_paired_follow_and_are_named() {
        let entries = match_requested(
            &keys(&["OLD-1", "OLD-2"]),
            vec![fetched("10007", "NEW-3")],
            vec![error("10008", "Try again later")],
            &HashMap::new(),
        );
        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(names, ["OLD-1", "OLD-2", "NEW-3", "10008"]);
        for entry in &entries[..2] {
            let reason = failure(entry);
            assert!(reason.starts_with(NOT_RETURNED), "{reason}");
            assert!(
                reason.contains("Jira also returned 2 issues that no key asked for (NEW-3, 10008)"),
                "{reason}"
            );
        }
        assert_eq!(read_value(&entries[2]), "value of NEW-3");
        assert_eq!(failure(&entries[3]), "Try again later");
    }

    #[test]
    fn a_single_leftover_is_named_in_the_singular() {
        let entries = match_requested(
            &keys(&["OLD-1", "OLD-2"]),
            vec![fetched("10007", "NEW-3")],
            vec![],
            &HashMap::new(),
        );
        assert!(
            failure(&entries[0])
                .contains("Jira also returned 1 issue that no key asked for (NEW-3)"),
            "{}",
            failure(&entries[0])
        );
    }

    #[test]
    fn an_answer_pairs_a_key_with_the_issue_or_error_it_names() {
        let answers = HashMap::from([
            ("OLD-1", "10008".to_string()),
            ("OLD-2", "10007".to_string()),
            // Nothing returned has this ID.
            ("NOPE-1", "10099".to_string()),
        ]);
        let entries = match_requested(
            &keys(&["OLD-1", "NOPE-1", "OLD-2"]),
            vec![fetched("10007", "NEW-2")],
            vec![error("10008", "Try again later")],
            &answers,
        );
        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(names, ["OLD-1", "NOPE-1", "NEW-2"]);
        assert_eq!(failure(&entries[0]), "Try again later (issue ID 10008)");
        assert_eq!(failure(&entries[1]), NOT_RETURNED);
        assert_eq!(read_value(&entries[2]), "value of NEW-2");
    }

    #[test]
    fn keys_are_asked_again_when_the_response_leaves_them_unclear() {
        // The identifiers to ask about again, and whether together first.
        let ask = |wanted: &[&str], issues: &[(&str, &str)], errors: &[&str]| {
            let wanted = keys(wanted);
            let issues: Vec<Fetched<String>> =
                issues.iter().map(|(id, key)| fetched(id, key)).collect();
            let errors: Vec<BulkIssueError> = errors.iter().map(|id| error(id, "no")).collect();
            let again = to_ask_again(&wanted, &issues, &errors);
            let identifiers: Vec<String> = again.identifiers.into_iter().cloned().collect();
            (identifiers, again.together_first)
        };
        let none: [&str; 0] = [];
        // Two keys could each be either leftover, or the one there is.
        let two = [("10007", "NEW-1"), ("10008", "NEW-2")];
        assert_eq!(
            ask(&["OLD-2", "OLD-1"], &two, &[]),
            (keys(&["OLD-2", "OLD-1"]), false)
        );
        assert_eq!(ask(&["OLD-1", "NOPE-1"], &two[..1], &[]).0.len(), 2);
        assert_eq!(ask(&["OLD-1", "OLD-2"], &[], &["10007"]).0.len(), 2);
        // Only the unnamed ones are asked.
        assert_eq!(
            ask(&["new-1", "OLD-2", "10009", "NOPE-1"], &two, &["10009"]).0,
            ["OLD-2", "NOPE-1"]
        );
        // One unnamed key can only be the leftover's.
        assert_eq!(ask(&["OLD-1", "NEW-2"], &two, &[]).0, none);
        // Nothing is left over, so the unnamed keys may name what another
        // identifier names too, or nothing.
        assert_eq!(
            ask(&["NOPE-1", "OLD-1", "NEW-1"], &two[..1], &[]),
            (keys(&["NOPE-1", "OLD-1"]), true)
        );
        assert_eq!(
            ask(&["10009", "OLD-9"], &[], &["10009"]),
            (keys(&["OLD-9"]), true)
        );
        // Every key is named.
        assert_eq!(ask(&["NEW-1", "10007"], &two[..1], &[]).0, none);
        // Nothing came back for a key to name.
        assert_eq!(ask(&["NOPE-1", "NOPE-2"], &[], &[]).0, none);
    }

    // ── bulk_fetch_issues ──────────────────────────────────────────────

    #[tokio::test]
    async fn bulk_fetch_issues_sends_the_standard_fields_and_keeps_the_order_asked() {
        let server = MockServer::start().await;
        mount_nothing_for(&server, "PROJ-404").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "expand": "names",
                "issues": [issue("10001", "PROJ-1"), issue("10002", "PROJ-2")],
                "issueErrors": [],
                "names": {"summary": "Summary"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let entries = client
            .bulk_fetch_issues(
                &keys(&["PROJ-2", "PROJ-1", "PROJ-404"]),
                FieldSelection::Standard,
            )
            .await
            .unwrap();

        assert_eq!(
            bodies(&server, "/rest/api/3/issue/bulkfetch").await,
            [
                json!({
                    "issueIdsOrKeys": ["PROJ-2", "PROJ-1", "PROJ-404"],
                    "fields": [
                        "summary", "description", "status", "issuetype", "assignee",
                        "reporter", "priority", "labels", "parent"
                    ],
                    "expand": ["names"]
                }),
                json!({"issueIdsOrKeys": ["PROJ-404"], "fields": ["summary"]}),
            ]
        );
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].key, "PROJ-2");
        assert_eq!(summary(&entries[0]), "Summary of PROJ-2");
        assert_eq!(entries[1].key, "PROJ-1");
        assert_eq!(entries[2].key, "PROJ-404");
        assert_eq!(failure(&entries[2]), NOT_RETURNED);
        // The standard selection carries no custom fields.
        let first = read_of(&entries[0]).expect("read");
        assert!(first.custom_fields.is_empty());
        assert_eq!(first.reporter.as_deref(), Some("Alice"));
        assert_eq!(first.status.as_deref(), Some("To Do"));
    }

    #[tokio::test]
    async fn bulk_fetch_issues_splits_more_than_a_hundred_keys() {
        let server = MockServer::start().await;
        // PROJ-1 answers a request that asks for it, and one for PROJ-101.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(|request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let asked = body["issueIdsOrKeys"].as_array().unwrap();
                let found: Vec<_> = asked
                    .iter()
                    .any(|a| a == "PROJ-1" || a == "PROJ-101")
                    .then(|| issue("10001", "PROJ-1"))
                    .into_iter()
                    .collect();
                ResponseTemplate::new(200).set_body_json(json!({ "issues": found }))
            })
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let wanted: Vec<String> = (1..=101).map(|n| format!("PROJ-{n}")).collect();
        let entries = client
            .bulk_fetch_issues(&wanted, FieldSelection::All)
            .await
            .unwrap();

        let sent = bodies(&server, "/rest/api/3/issue/bulkfetch").await;
        assert_eq!(sent.len(), 3);
        assert_eq!(sent[0]["issueIdsOrKeys"].as_array().unwrap().len(), 100);
        // The first chunk's missing keys, asked for together.
        assert_eq!(sent[1]["issueIdsOrKeys"].as_array().unwrap().len(), 99);
        assert_eq!(sent[2]["issueIdsOrKeys"], json!(["PROJ-101"]));
        assert_eq!(sent[0]["fields"], json!(["*all"]));
        assert_eq!(entries.len(), 101);
        // The all-fields selection keeps the custom fields and the reporter,
        // named from the response's `names` where it gives one.
        let first = read_of(&entries[0]).expect("read");
        let ids: Vec<&str> = first.custom_fields.iter().map(|f| f.id.as_str()).collect();
        assert_eq!(ids, ["customfield_10001", "reporter"]);
        // The second request's issue is matched by its own key: PROJ-101 is
        // not returned, and PROJ-1 from it is left over, so they pair.
        assert_eq!(entries[100].key, "PROJ-1");
    }

    #[tokio::test]
    async fn bulk_fetch_issues_resolves_named_fields_once_and_drops_an_unasked_reporter() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "customfield_10001", "name": "Story Points", "custom": true}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue("10001", "PROJ-1")],
                "names": {"customfield_10001": "Story Points", "reporter": "Reporter"}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let entries = client
            .bulk_fetch_issues(
                &keys(&["PROJ-1"]),
                FieldSelection::Named(vec!["Story Points".to_string()]),
            )
            .await
            .unwrap();

        let sent = bodies(&server, "/rest/api/3/issue/bulkfetch").await;
        assert_eq!(sent[0]["fields"].as_array().unwrap().len(), 10);
        assert_eq!(sent[0]["fields"][9], "customfield_10001");
        let read = read_of(&entries[0]).expect("read");
        let fields: Vec<(&str, &str)> = read
            .custom_fields
            .iter()
            .map(|f| (f.id.as_str(), f.name.as_str()))
            .collect();
        assert_eq!(fields, [("customfield_10001", "Story Points")]);
    }

    /// Mounts `issue/bulkfetch` as a site that knows each of `known`, an
    /// identifier with the ID and key of the issue it names. It answers as
    /// Jira does: each issue once, under its current key, in ID order.
    async fn mount_site(server: &MockServer, known: &'static [(&str, &str, &str)]) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(move |request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let asked = body["issueIdsOrKeys"].as_array().unwrap();
                let found: std::collections::BTreeMap<&str, &str> = known
                    .iter()
                    .filter(|(identifier, ..)| asked.iter().any(|a| a == identifier))
                    .map(|(_, id, key)| (*id, *key))
                    .collect();
                let issues: Vec<_> = found.into_iter().map(|(id, key)| issue(id, key)).collect();
                ResponseTemplate::new(200).set_body_json(json!({ "issues": issues }))
            })
            .mount(server)
            .await;
    }

    /// The identifiers of each `issue/bulkfetch` request the server received.
    async fn asked(server: &MockServer) -> Vec<serde_json::Value> {
        bodies(server, "/rest/api/3/issue/bulkfetch")
            .await
            .into_iter()
            .map(|mut body| body["issueIdsOrKeys"].take())
            .collect()
    }

    const MOVED: &[(&str, &str, &str)] = &[
        ("OLD-1", "10007", "NEW-1"),
        // An earlier key of the same issue.
        ("OLDER-1", "10007", "NEW-1"),
        ("NEW-1", "10007", "NEW-1"),
        ("OLD-2", "10008", "NEW-2"),
        ("10008", "10008", "NEW-2"),
        ("PROJ-1", "10001", "PROJ-1"),
    ];

    /// Mounts `issue/bulkfetch` returning nothing for a request that asks
    /// again for `identifiers` alone, over any other mock of the path.
    async fn mount_nothing_for(server: &MockServer, identifier: &str) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(
                json!({"issueIdsOrKeys": [identifier], "fields": ["summary"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": []})))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// rust-works/jiraiya#655: each of several moved issues takes the place of
    /// its old key, although Jira returns them in ID order.
    #[tokio::test]
    async fn bulk_fetch_issues_reads_several_moved_issues_in_the_order_asked() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(&keys(&["OLD-2", "PROJ-1", "OLD-1"]), FieldSelection::All)
            .await
            .unwrap();

        let got: Vec<(&str, &str)> = entries
            .iter()
            .map(|e| (e.key.as_str(), summary(e)))
            .collect();
        assert_eq!(
            got,
            [
                ("NEW-2", "Summary of NEW-2"),
                ("PROJ-1", "Summary of PROJ-1"),
                ("NEW-1", "Summary of NEW-1"),
            ]
        );
        assert_eq!(
            asked(&server).await,
            [
                json!(["OLD-2", "PROJ-1", "OLD-1"]),
                json!(["OLD-2"]),
                json!(["OLD-1"])
            ]
        );
        // The second requests only identify the issue.
        let sent = bodies(&server, "/rest/api/3/issue/bulkfetch").await;
        assert_eq!(sent[1]["fields"], json!(["summary"]));
        assert!(sent[1].get("expand").is_none());
    }

    #[tokio::test]
    async fn bulk_fetch_issues_fails_a_missing_key_alone_beside_moved_ones() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(
                &keys(&["NOPE-1", "OLD-1", "OLDER-1"]),
                FieldSelection::Standard,
            )
            .await
            .unwrap();

        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(names, ["NOPE-1", "NEW-1", "NEW-1"]);
        assert_eq!(failure(&entries[0]), NOT_RETURNED);
        assert_eq!(summary(&entries[1]), "Summary of NEW-1");
        assert_eq!(summary(&entries[2]), "Summary of NEW-1");
    }

    #[tokio::test]
    async fn bulk_fetch_issues_asks_once_when_the_response_is_clear() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        let client = mock_client(&server.uri());
        // One moved key; one issue named twice; nothing but missing keys; one
        // missing key.
        let requests: [&[&str]; 4] = [
            &["PROJ-1", "OLD-1"],
            &["NEW-2", "new-2", "10008"],
            &["NOPE-1", "NOPE-2"],
            &["NOPE-1"],
        ];
        for wanted in requests {
            client
                .bulk_fetch_issues(&keys(wanted), FieldSelection::Standard)
                .await
                .unwrap();
        }
        let sent: Vec<serde_json::Value> = requests.iter().map(|wanted| json!(wanted)).collect();
        assert_eq!(asked(&server).await, sent);
    }

    /// rust-works/jiraiya#676: an old key asked for with the same issue's
    /// current key or ID, which leaves nothing returned over for it.
    #[tokio::test]
    async fn bulk_fetch_issues_reads_an_old_key_beside_the_current_key_or_id() {
        for current in ["NEW-1", "10007"] {
            let server = MockServer::start().await;
            // The site names an ID only where it is listed.
            mount_site(
                &server,
                &[
                    ("OLD-1", "10007", "NEW-1"),
                    ("NEW-1", "10007", "NEW-1"),
                    ("10007", "10007", "NEW-1"),
                ],
            )
            .await;
            let entries = mock_client(&server.uri())
                .bulk_fetch_issues(&keys(&["OLD-1", current]), FieldSelection::Standard)
                .await
                .unwrap();

            let got: Vec<(&str, &str)> = entries
                .iter()
                .map(|e| (e.key.as_str(), summary(e)))
                .collect();
            assert_eq!(got, [("NEW-1", "Summary of NEW-1"); 2]);
            // One unnamed key, so one further request.
            assert_eq!(
                asked(&server).await,
                [json!(["OLD-1", current]), json!(["OLD-1"])]
            );
        }
    }

    #[tokio::test]
    async fn bulk_fetch_issues_tells_old_keys_from_missing_ones_beside_current_ones() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(
                &keys(&["OLD-2", "NEW-1", "NOPE-1", "OLD-1", "10008"]),
                FieldSelection::Standard,
            )
            .await
            .unwrap();

        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(names, ["NEW-2", "NEW-1", "NOPE-1", "NEW-1", "NEW-2"]);
        assert_eq!(failure(&entries[2]), NOT_RETURNED);
        assert_eq!(summary(&entries[0]), "Summary of NEW-2");
        assert_eq!(summary(&entries[3]), "Summary of NEW-1");
        assert_eq!(
            asked(&server).await,
            [
                json!(["OLD-2", "NEW-1", "NOPE-1", "OLD-1", "10008"]),
                json!(["OLD-2", "NOPE-1", "OLD-1"]),
                json!(["OLD-2"]),
                json!(["NOPE-1"]),
                json!(["OLD-1"]),
            ]
        );
    }

    #[tokio::test]
    async fn bulk_fetch_issues_asks_for_missing_keys_together_once() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(
                &keys(&["PROJ-1", "NOPE-1", "NOPE-2"]),
                FieldSelection::Standard,
            )
            .await
            .unwrap();

        assert_eq!(summary(&entries[0]), "Summary of PROJ-1");
        assert_eq!(failure(&entries[1]), NOT_RETURNED);
        assert_eq!(failure(&entries[2]), NOT_RETURNED);
        assert_eq!(
            asked(&server).await,
            [
                json!(["PROJ-1", "NOPE-1", "NOPE-2"]),
                json!(["NOPE-1", "NOPE-2"])
            ]
        );
    }

    #[tokio::test]
    async fn bulk_fetch_issues_gives_an_old_key_the_error_of_its_current_id() {
        let server = MockServer::start().await;
        let error = json!({"id": "10008", "errorMessage": "Try again later"});
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issueErrors": [error]})))
            .expect(2)
            .mount(&server)
            .await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(&keys(&["OLD-2", "10008"]), FieldSelection::Standard)
            .await
            .unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(failure(&entries[0]), "Try again later (issue ID 10008)");
        assert_eq!(failure(&entries[1]), "Try again later");
    }

    #[tokio::test]
    async fn bulk_fetch_issues_keeps_what_it_read_when_keys_cannot_be_asked_again() {
        // The keys asked again are one, then two asked for together.
        for wanted in [
            &["PROJ-1", "NOPE-1"][..],
            &["PROJ-1", "NOPE-1", "NOPE-2"][..],
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"issues": [issue("10001", "PROJ-1")]})),
                )
                .up_to_n_times(1)
                .with_priority(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(ResponseTemplate::new(403).set_body_string("no"))
                .expect(1)
                .mount(&server)
                .await;
            let entries = mock_client(&server.uri())
                .bulk_fetch_issues(&keys(wanted), FieldSelection::Standard)
                .await
                .unwrap();

            assert_eq!(entries.len(), wanted.len());
            assert_eq!(summary(&entries[0]), "Summary of PROJ-1");
            for unread in &entries[1..] {
                let reason = failure(unread);
                assert!(
                    reason.starts_with(NOT_RETURNED)
                        && reason.contains(
                            "Asking for it again, to find which issue it names, failed: "
                        )
                        && reason.contains("403"),
                    "{reason}"
                );
            }
        }
    }

    #[tokio::test]
    async fn bulk_fetch_issues_places_an_issue_error_by_asking_alone() {
        let server = MockServer::start().await;
        let error = json!({"id": "10008", "errorMessage": "Try again later"});
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(move |request: &wiremock::Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let asked = &body["issueIdsOrKeys"];
                let moved = issue("10007", "NEW-1");
                ResponseTemplate::new(200).set_body_json(if *asked == json!(["OLD-1"]) {
                    json!({"issues": [moved]})
                } else if *asked == json!(["OLD-2"]) {
                    json!({"issueErrors": [error]})
                } else {
                    json!({"issues": [moved], "issueErrors": [error]})
                })
            })
            .expect(3)
            .mount(&server)
            .await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(&keys(&["OLD-2", "OLD-1"]), FieldSelection::Standard)
            .await
            .unwrap();

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].key, "OLD-2");
        assert_eq!(failure(&entries[0]), "Try again later (issue ID 10008)");
        assert_eq!(entries[1].key, "NEW-1");
    }

    #[tokio::test]
    async fn bulk_fetch_issues_keeps_what_it_read_when_a_key_cannot_be_asked_alone() {
        let server = MockServer::start().await;
        // The batch, then OLD-1 alone. Asking for OLD-2 alone is refused, and
        // OLD-3 is not asked for.
        for (body, times) in [
            (
                json!({"issues": [
                    issue("10001", "PROJ-1"),
                    issue("10007", "NEW-1"),
                    issue("10008", "NEW-2"),
                    issue("10009", "NEW-3")
                ]}),
                1,
            ),
            (json!({"issues": [issue("10007", "NEW-1")]}), 1),
        ] {
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(ResponseTemplate::new(200).set_body_json(body))
                .up_to_n_times(times)
                .with_priority(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no"))
            .expect(1)
            .mount(&server)
            .await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_issues(
                &keys(&["OLD-1", "OLD-2", "PROJ-1", "OLD-3"]),
                FieldSelection::Standard,
            )
            .await
            .unwrap();

        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(
            names,
            ["NEW-1", "OLD-2", "PROJ-1", "OLD-3", "NEW-2", "NEW-3"]
        );
        assert_eq!(summary(&entries[0]), "Summary of NEW-1");
        assert_eq!(summary(&entries[2]), "Summary of PROJ-1");
        assert_eq!(summary(&entries[4]), "Summary of NEW-2");
        for unpaired in [&entries[1], &entries[3]] {
            let reason = failure(unpaired);
            assert!(
                reason.starts_with(NOT_RETURNED)
                    && reason.contains("(NEW-2, NEW-3)")
                    && reason
                        .contains("Asking for it again, to find which issue it names, failed: ")
                    && reason.contains("403"),
                "{reason}"
            );
        }
    }

    #[tokio::test]
    async fn bulk_fetch_issues_reports_an_issue_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [issue("10001", "PROJ-1")],
                "issueErrors": [{"id": "10002", "errorMessage": "Try again later"}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let entries = client
            .bulk_fetch_issues(&keys(&["PROJ-1", "PROJ-2"]), FieldSelection::Standard)
            .await
            .unwrap();
        assert_eq!(entries[1].key, "PROJ-2");
        assert_eq!(failure(&entries[1]), "Try again later (issue ID 10002)");
    }

    #[tokio::test]
    async fn bulk_fetch_issues_fails_on_an_error_response() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(400).set_body_json(json!({
                "errorMessages": ["At least one issue 'ID' or 'key' is required."]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client
            .bulk_fetch_issues(&keys(&["PROJ-1"]), FieldSelection::Standard)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("400"), "{err:#}");
    }

    #[tokio::test]
    async fn bulk_reads_are_refused_under_a_personal_access_token() {
        let server = MockServer::start().await;
        let client = crate::test_support::pat_client(&server.uri());
        let err = client
            .bulk_fetch_issues(&keys(&["PROJ-1"]), FieldSelection::Standard)
            .await
            .unwrap_err();
        assert_eq!(
            err.downcast_ref::<crate::atlassian::jira_deployment::ServerDcUnsupported>(),
            Some(&crate::atlassian::jira_deployment::ServerDcUnsupported {
                what: "Reading Jira issues in bulk",
                gap: ServerDcGap::CloudOnly,
            })
        );
        let err = client
            .bulk_fetch_changelogs(&keys(&["PROJ-1"]), 50)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Reading Jira changelogs in bulk is not supported on Jira Server"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    // ── bulk_fetch_changelogs ──────────────────────────────────────────

    fn change(id: &str, created: serde_json::Value, to: &str) -> serde_json::Value {
        json!({
            "id": id,
            "author": {"displayName": "Alice", "accountId": "123456:abc"},
            "created": created,
            "items": [{"field": "status", "fromString": "Open", "toString": to}]
        })
    }

    async fn mount_ids(server: &MockServer) {
        mount_nothing_for(server, "PROJ-404").await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [
                    {"id": "10001", "key": "PROJ-1", "fields": {"summary": "One"}},
                    {"id": "10002", "key": "PROJ-2", "fields": {"summary": "Two"}},
                    {"id": "10003", "key": "PROJ-3", "fields": {"summary": "Three"}}
                ],
                "issueErrors": []
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_pages_dedupes_sorts_and_limits() {
        let server = MockServer::start().await;
        mount_ids(&server).await;
        // The second page, asked for with the first page's token. It repeats
        // change 3 of PROJ-1, as Jira's pages overlap.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_partial_json(json!({"nextPageToken": "page-2"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [
                    {"issueId": "10001", "changeHistories": [
                        change("3", json!(1_700_000_300_000_i64), "Done"),
                        change("1", json!(1_700_000_100_000_i64), "In Progress")
                    ]},
                    {"issueId": "10002", "changeHistories": [
                        change("5", json!("2026-04-21T10:00:00.000+1000"), "Review")
                    ]}
                ]
            })))
            .expect(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [
                    {"issueId": "10001", "changeHistories": [
                        change("4", json!(1_700_000_400_000_i64), "Closed"),
                        change("3", json!(1_700_000_300_000_i64), "Done"),
                        change("2", json!(1_700_000_200_000_i64), "Review")
                    ]}
                ],
                "nextPageToken": "page-2"
            })))
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let (entries, warned) = crate::atlassian::warnings::collect(
            client.bulk_fetch_changelogs(&keys(&["PROJ-2", "PROJ-1", "PROJ-3", "PROJ-404"]), 3),
        )
        .await;
        let entries = entries.unwrap();

        assert_eq!(
            asked(&server).await,
            [
                json!(["PROJ-2", "PROJ-1", "PROJ-3", "PROJ-404"]),
                json!(["PROJ-404"])
            ]
        );
        let ids = json!(["10002", "10001", "10003"]);
        assert_eq!(
            bodies(&server, "/rest/api/3/changelog/bulkfetch").await,
            [
                json!({"issueIdsOrKeys": ids, "maxResults": 1000}),
                json!({"issueIdsOrKeys": ids, "maxResults": 1000, "nextPageToken": "page-2"}),
            ]
        );

        let names: Vec<&str> = entries.iter().map(|e| e.key.as_str()).collect();
        assert_eq!(names, ["PROJ-2", "PROJ-1", "PROJ-3", "PROJ-404"]);
        let read = |i: usize| read_of(&entries[i]).expect("read").clone();
        // A string time is kept as it is.
        let two = read(0);
        assert_eq!(two.len(), 1);
        assert_eq!(two[0].created, "2026-04-21T10:00:00.000+1000");
        // Oldest first, each change once, cut to the newest three.
        let one = read(1);
        let got: Vec<(&str, &str)> = one
            .iter()
            .map(|c| (c.id.as_str(), c.created.as_str()))
            .collect();
        assert_eq!(
            got,
            [
                ("2", "2023-11-14T22:16:40.000Z"),
                ("3", "2023-11-14T22:18:20.000Z"),
                ("4", "2023-11-14T22:20:00.000Z"),
            ]
        );
        assert_eq!(
            warned,
            [
                "PROJ-1: showing the newest 3 of 4 changelog entries; older ones left out: 1 \
              (a limit of 0 shows all)"
            ]
        );
        assert_eq!(one[0].author, "Alice");
        assert_eq!(one[0].author_account_id.as_deref(), Some("123456:abc"));
        assert_eq!(one[0].items[0].to_string.as_deref(), Some("Review"));
        // An issue with no changes has an empty changelog.
        assert!(read(2).is_empty());
        assert_eq!(failure(&entries[3]), NOT_RETURNED);
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_reads_an_issue_named_twice_once() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [{"id": "10001", "key": "PROJ-1", "fields": {"summary": "One"}}]
            })))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{"issueId": "10001", "changeHistories": [
                    change("1", json!(1_700_000_100_000_i64), "Review")
                ]}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        // By key and by ID: the same issue.
        let entries = client
            .bulk_fetch_changelogs(&keys(&["PROJ-1", "10001"]), 50)
            .await
            .unwrap();
        assert_eq!(
            bodies(&server, "/rest/api/3/changelog/bulkfetch").await[0]["issueIdsOrKeys"],
            json!(["10001"])
        );
        for entry in &entries {
            assert_eq!(entry.key, "PROJ-1");
            assert_eq!(read_of(entry).expect("read").len(), 1);
        }
    }

    /// rust-works/jiraiya#655: the changelogs of several moved issues, by
    /// their old keys.
    #[tokio::test]
    async fn bulk_fetch_changelogs_reads_several_moved_issues() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{"issueId": "10008", "changeHistories": [
                    change("1", json!(1_700_000_100_000_i64), "Review")
                ]}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_changelogs(&keys(&["OLD-2", "OLD-1"]), 50)
            .await
            .unwrap();

        let got: Vec<(&str, usize)> = entries
            .iter()
            .map(|e| (e.key.as_str(), read_of(e).expect("read").len()))
            .collect();
        assert_eq!(got, [("NEW-2", 1), ("NEW-1", 0)]);
        assert_eq!(
            bodies(&server, "/rest/api/3/changelog/bulkfetch").await[0]["issueIdsOrKeys"],
            json!(["10008", "10007"])
        );
    }

    /// rust-works/jiraiya#676.
    #[tokio::test]
    async fn bulk_fetch_changelogs_reads_an_old_key_beside_the_current_one() {
        let server = MockServer::start().await;
        mount_site(&server, MOVED).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_partial_json(json!({"issueIdsOrKeys": ["10007"]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{"issueId": "10007", "changeHistories": [
                    change("1", json!(1_700_000_100_000_i64), "Done")
                ]}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        let entries = mock_client(&server.uri())
            .bulk_fetch_changelogs(&keys(&["NEW-1", "OLD-1"]), 0)
            .await
            .unwrap();

        let got: Vec<(&str, usize)> = entries
            .iter()
            .map(|e| (e.key.as_str(), read_of(e).expect("read").len()))
            .collect();
        assert_eq!(got, [("NEW-1", 1), ("NEW-1", 1)]);
        assert_eq!(
            asked(&server).await,
            [json!(["NEW-1", "OLD-1"]), json!(["OLD-1"])]
        );
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_with_no_limit_keeps_every_change() {
        let server = MockServer::start().await;
        mount_ids(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [{"issueId": "10001", "changeHistories": [
                    change("2", json!(1_700_000_200_000_i64), "Done"),
                    change("1", json!(1_700_000_100_000_i64), "Review")
                ]}]
            })))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let entries = client
            .bulk_fetch_changelogs(&keys(&["PROJ-1"]), 0)
            .await
            .unwrap();
        let changes = read_of(&entries[0]).expect("read");
        let ids: Vec<&str> = changes.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["1", "2"]);
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_skips_the_changelog_request_when_nothing_is_found() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"issues": [], "issueErrors": []})),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let entries = client
            .bulk_fetch_changelogs(&keys(&["PROJ-404"]), 50)
            .await
            .unwrap();
        assert_eq!(failure(&entries[0]), NOT_RETURNED);
        assert!(bodies(&server, "/rest/api/3/changelog/bulkfetch")
            .await
            .is_empty());
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_stops_at_a_repeated_page_token() {
        let server = MockServer::start().await;
        mount_ids(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issueChangeLogs": [],
                "nextPageToken": "same"
            })))
            .expect(2)
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client
            .bulk_fetch_changelogs(&keys(&["PROJ-1"]), 50)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("page token"), "{err}");
    }

    #[tokio::test]
    async fn bulk_fetch_changelogs_fails_on_an_error_response() {
        let server = MockServer::start().await;
        mount_ids(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let err = client
            .bulk_fetch_changelogs(&keys(&["PROJ-1"]), 50)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[test]
    fn a_change_without_a_time_has_an_empty_one() {
        let entry = BulkChange {
            id: "1".to_string(),
            author: None,
            created: Some(json!(null)),
            items: vec![],
        }
        .into_entry();
        assert_eq!(entry.created, "");
        assert_eq!(entry.author, "");
    }

    #[test]
    fn status_change_extraction_handles_missing_timestamp_and_field_variants() {
        let no_time = BulkChange {
            id: "1".to_string(),
            author: None,
            created: Some(json!(null)),
            items: vec![JiraChangelogItemResponse {
                field: "status".to_string(),
                field_id: None,
                from: Some("1".to_string()),
                from_string: Some("To Do".to_string()),
                to: Some("3".to_string()),
                to_string: Some("In Progress".to_string()),
            }],
        };
        assert!(no_time.into_status_changes().is_empty());

        let with_string_time = BulkChange {
            id: "2".to_string(),
            author: None,
            created: Some(json!("2026-04-01T10:00:00.000+0000")),
            items: vec![
                JiraChangelogItemResponse {
                    field: "assignee".to_string(),
                    field_id: Some("assignee".to_string()),
                    from: None,
                    from_string: None,
                    to: Some("u".to_string()),
                    to_string: Some("Alice".to_string()),
                },
                JiraChangelogItemResponse {
                    field: "Status".to_string(),
                    field_id: None,
                    from: Some("1".to_string()),
                    from_string: Some("To Do".to_string()),
                    to: Some("3".to_string()),
                    to_string: Some("In Progress".to_string()),
                },
            ],
        };
        let changes = with_string_time.into_status_changes();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].from_id.as_deref(), Some("1"));
        assert_eq!(changes[0].to_name.as_deref(), Some("In Progress"));
    }
}
