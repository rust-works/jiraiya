//! Tells whether a write of a JFM document would replace what someone else
//! changed in the issue after the document was read (rust-works/jiraiya#1008).
//!
//! A read records, in the document's `digest:`, a fingerprint of the value of
//! every field a write of the document can change. A write compares, for the
//! fields it is about to send and no others, that fingerprint with the value
//! the issue holds now. So a comment, a status change, or an edit of a field
//! the write leaves alone does not stop it.
//!
//! Jira offers no update conditional on a version or a value, so a change made
//! between the read that is compared and the update is still not seen.

use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::atlassian::adf_compare::normalized_without_local_ids;
use crate::atlassian::adf_schema::drift::hex_encode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::{is_adf_document, JiraFrontmatter};
use crate::atlassian::jira_types::{FieldSelection, JiraIssue};
use crate::atlassian::jira_write::{FieldPlan, JiraDocument};

/// How many bytes of each SHA-256 are kept. These tell a change from none, and
/// guard against no adversary.
const DIGEST_BYTES: usize = 8;

/// The field ID of the description.
const DESCRIPTION: &str = "description";

/// The fields every read and write fetches.
const STANDARD_FIELDS: [&str; 8] = [
    "summary",
    DESCRIPTION,
    "issuetype",
    "priority",
    "assignee",
    "reporter",
    "labels",
    "parent",
];

/// System fields a read of every field gives that no document can write, so
/// nothing is recorded of them.
const UNWRITABLE_FIELDS: [&str; 21] = [
    "aggregateprogress",
    "aggregatetimeestimate",
    "aggregatetimeoriginalestimate",
    "aggregatetimespent",
    "attachment",
    "comment",
    "created",
    "creator",
    "lastViewed",
    "progress",
    "project",
    "resolutiondate",
    "softArchived",
    "status",
    "statusCategory",
    "statuscategorychangedate",
    "subtasks",
    "updated",
    "votes",
    "watches",
    "worklog",
];

/// What a read recorded of an issue, in a document's `digest:`.
///
/// It is written as a list of `name=value` entries, so that no line of it
/// reads as a frontmatter field.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "Vec<String>", into = "Vec<String>")]
pub struct ReadDigest {
    /// The URL of the issue read, the `issue=` entry.
    pub issue: String,

    /// A fingerprint of each writable field's value, keyed by field ID.
    pub fields: BTreeMap<String, String>,
}

/// The name of the entry that says which issue was read. No field has it.
const ISSUE_ENTRY: &str = "issue";

impl From<Vec<String>> for ReadDigest {
    /// An entry that is not `name=value` says nothing.
    fn from(entries: Vec<String>) -> Self {
        let mut digest = Self::default();
        for (name, value) in entries.iter().filter_map(|entry| entry.split_once('=')) {
            if name == ISSUE_ENTRY {
                digest.issue = value.to_string();
            } else {
                digest.fields.insert(name.to_string(), value.to_string());
            }
        }
        digest
    }
}

impl From<ReadDigest> for Vec<String> {
    fn from(digest: ReadDigest) -> Self {
        std::iter::once(format!("{ISSUE_ENTRY}={}", digest.issue))
            .chain(
                digest
                    .fields
                    .iter()
                    .map(|(name, value)| format!("{name}={value}")),
            )
            .collect()
    }
}

/// The values of an issue's standard fields that a document write can change.
pub(crate) struct StandardValues<'a> {
    pub summary: &'a str,
    pub description: Option<&'a Value>,
    pub issue_type: Option<&'a str>,
    pub priority: Option<&'a str>,
    pub assignee: Option<&'a str>,
    pub reporter: Option<&'a str>,
    pub labels: &'a [String],
    pub parent: Option<&'a str>,
}

impl ReadDigest {
    /// The digest of the standard fields of issue `key` of `instance_url`.
    pub(crate) fn of_standard(instance_url: &str, key: &str, values: &StandardValues<'_>) -> Self {
        let values: [(&str, Value); 8] = [
            ("summary", json!(values.summary)),
            (DESCRIPTION, json!(values.description)),
            ("issuetype", json!(values.issue_type)),
            ("priority", json!(values.priority)),
            ("assignee", json!(values.assignee)),
            ("reporter", json!(values.reporter)),
            ("labels", json!(values.labels)),
            ("parent", json!(values.parent)),
        ];
        Self {
            issue: format!("{}/browse/{key}", instance_url.trim_end_matches('/')),
            fields: values
                .iter()
                .map(|(id, value)| ((*id).to_string(), fingerprint(value)))
                .collect(),
        }
    }

    /// The digest of `issue`: its standard fields, and each other field it
    /// was fetched with.
    pub(crate) fn of_issue(issue: &JiraIssue, instance_url: &str) -> Self {
        let mut digest = Self::of_standard(
            instance_url,
            &issue.key,
            &StandardValues {
                summary: &issue.summary,
                description: issue.description_adf.as_ref(),
                issue_type: issue.issue_type.as_deref(),
                priority: issue.priority.as_deref(),
                assignee: issue
                    .assignee_account_id
                    .as_deref()
                    .or(issue.assignee.as_deref()),
                reporter: issue
                    .reporter_account_id
                    .as_deref()
                    .or(issue.reporter.as_deref()),
                labels: &issue.labels,
                parent: issue.parent.as_deref(),
            },
        );
        let writable = issue
            .custom_fields
            .iter()
            .filter(|field| !UNWRITABLE_FIELDS.contains(&field.id.as_str()));
        for field in writable {
            digest
                .fields
                .entry(field.id.clone())
                .or_insert_with(|| fingerprint(&field.value));
        }
        digest
    }

    /// Whether this is the digest of the issue `frontmatter` names. A document
    /// retargeted at another issue keeps the digest of the one it was read
    /// from, which says nothing about the new one.
    fn is_of(&self, frontmatter: &JiraFrontmatter) -> bool {
        let Some((site, key)) = self.issue.rsplit_once("/browse/") else {
            return false;
        };
        let instance = frontmatter.instance.trim();
        key.eq_ignore_ascii_case(frontmatter.key.trim())
            && (instance.is_empty() || same_site(site, instance))
    }

    /// The IDs among `sent` whose value in `now` is not the one recorded
    /// here. A field nothing was recorded for is not among them.
    fn changed_in<'a>(&self, now: &Self, sent: &[&'a str]) -> Vec<&'a str> {
        let absent = fingerprint(&Value::Null);
        sent.iter()
            .copied()
            .filter(|id| {
                self.fields
                    .get(*id)
                    .is_some_and(|read| read != now.fields.get(*id).unwrap_or(&absent))
            })
            .collect()
    }
}

/// A fingerprint of a field's value: of what identifies it, so that a renamed
/// option, a user's new avatar or a closed sprint is no change.
fn fingerprint(value: &Value) -> String {
    let hash = Sha256::digest(identity(value).to_string());
    format!(
        "sha256:{}",
        hex_encode(hash.get(..DIGEST_BYTES).unwrap_or(&hash))
    )
}

/// What of a field's value a write of it would replace. Every empty value is
/// `null`, and lists are unordered.
fn identity(value: &Value) -> Value {
    if is_adf_document(value) {
        return normalized_without_local_ids(value);
    }
    match value {
        Value::String(text) if text.is_empty() => Value::Null,
        Value::Array(items) if items.is_empty() => Value::Null,
        Value::Array(items) => {
            let mut items: Vec<Value> = items.iter().map(identity).collect();
            items.sort_by_cached_key(Value::to_string);
            Value::Array(items)
        }
        Value::Object(map) => {
            if let Some(account) = map.get("accountId") {
                return account.clone();
            }
            // Time tracking: time spent is logged, not written.
            let estimates = ["originalEstimateSeconds", "remainingEstimateSeconds"];
            let time_tracking = estimates.iter().any(|key| map.contains_key(*key))
                || map.contains_key("timeSpentSeconds");
            if map.is_empty() {
                return Value::Null;
            }
            if time_tracking {
                let [original, remaining] = estimates.map(|key| map.get(key));
                return match (original, remaining) {
                    (None, None) => Value::Null,
                    _ => json!([original, remaining]),
                };
            }
            if let Some(id) = map.get("id") {
                // A cascading select holds its second option in `child`.
                return json!([id, map.get("child").map(identity)]);
            }
            if let Some(key) = map.get("key") {
                return key.clone();
            }
            Value::Object(
                map.iter()
                    .filter(|(key, _)| *key != "self")
                    .map(|(key, value)| (key.clone(), identity(value)))
                    .collect(),
            )
        }
        other => other.clone(),
    }
}

/// A write refused because it would replace what was changed in the issue
/// after it was read.
#[derive(Debug, thiserror::Error)]
#[error(
    "{key} has changed since it was read, and writing would replace what changed:\n{changes}\n\
     Nothing was written. Read the issue again and make your edit on the new document (a field \
     whose line is removed from a document is left alone), or {remedy}"
)]
pub struct IssueChangedSinceRead {
    key: String,
    changes: String,
    remedy: &'static str,
}

/// The IDs of the fields `plan` sends from the document: not those `explicit`
/// values, which the caller asked for by name, replace.
fn sent_from_document<'a>(plan: &'a FieldPlan, explicit: &BTreeMap<String, Value>) -> Vec<&'a str> {
    plan.description
        .sends()
        .then_some(DESCRIPTION)
        .into_iter()
        .chain(plan.fields.keys().map(String::as_str))
        .filter(|id| !explicit.contains_key(*id))
        .collect()
}

/// The refusal naming the `changed` fields of `plan`.
fn refusal(
    key: &str,
    plan: &FieldPlan,
    changed: &[&str],
    remedy: &'static str,
) -> IssueChangedSinceRead {
    let changes: Vec<String> = changed
        .iter()
        .map(|id| match plan.changes.get(*id) {
            Some(change) => format!("  {change}"),
            None => format!("  {id}"),
        })
        .collect();
    IssueChangedSinceRead {
        key: key.to_string(),
        changes: crate::utils::terminal::block(&changes.join("\n")),
        remedy,
    }
}

/// What is said of a document whose changes cannot be checked.
pub(crate) const UNCHECKED_WARNING: &str =
    "the document has no `digest` of this issue (it was written by hand or by an earlier version \
     of jiraiya, or retargeted), so a change someone else made since it was read cannot be \
     detected: every field that differs is written over the issue's";

/// Refuses a write of `document`, planned against `current` as `plan`, that
/// would replace a change made since the document was read.
///
/// With `overwrite` it is warned of instead. A document with no digest of the
/// issue is written, with [`UNCHECKED_WARNING`].
pub(crate) fn check_read_digest(
    document: &JiraDocument,
    current: &JiraIssue,
    instance_url: &str,
    plan: &mut FieldPlan,
    explicit: &BTreeMap<String, Value>,
    overwrite: bool,
) -> Result<(), IssueChangedSinceRead> {
    let frontmatter = &document.frontmatter;
    let sent = sent_from_document(plan, explicit);
    // A document with no key is not tied to any issue.
    if sent.is_empty() || frontmatter.key.trim().is_empty() {
        return Ok(());
    }
    let Some(read) = frontmatter
        .digest
        .as_ref()
        .filter(|read| read.is_of(frontmatter))
    else {
        plan.warnings.push(UNCHECKED_WARNING.to_string());
        return Ok(());
    };
    let now = ReadDigest::of_issue(current, instance_url);
    let changed = read.changed_in(&now, &sent);
    if changed.is_empty() {
        return Ok(());
    }
    if overwrite {
        let warning = format!(
            "writing over what changed in {} since it was read: {}",
            current.key,
            changed.join(", ")
        );
        plan.warnings.push(warning);
        return Ok(());
    }
    Err(refusal(
        &current.key,
        plan,
        &changed,
        "pass --overwrite-changed-fields (MCP: `overwrite_changed_fields: true`) to write over it",
    ))
}

/// Reads the issue again and refuses `plan` when a field it sends is not as it
/// was in `seen`, the issue the change was made or confirmed against.
pub(crate) async fn check_still_as_seen(
    client: &AtlassianClient,
    key: &str,
    seen: &JiraIssue,
    plan: &FieldPlan,
    remedy: &'static str,
) -> Result<()> {
    let sent = sent_from_document(plan, &BTreeMap::new());
    if sent.is_empty() {
        return Ok(());
    }
    let selection = if sent.iter().all(|id| STANDARD_FIELDS.contains(id)) {
        FieldSelection::Standard
    } else {
        FieldSelection::All
    };
    let now = client.get_issue_with_fields(key, selection).await?;
    let read = ReadDigest::of_issue(seen, client.instance_url());
    let now = ReadDigest::of_issue(&now, client.instance_url());
    // A field `seen` was not fetched with is empty there.
    let absent = fingerprint(&Value::Null);
    let changed: Vec<&str> = sent
        .into_iter()
        .filter(|id| {
            read.fields.get(*id).unwrap_or(&absent) != now.fields.get(*id).unwrap_or(&absent)
        })
        .collect();
    if changed.is_empty() {
        return Ok(());
    }
    Err(refusal(key, plan, &changed, remedy).into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn paragraph(text: &str, local_id: &str) -> Value {
        json!({"type": "doc", "version": 1, "content": [{
            "type": "paragraph", "attrs": {"localId": local_id},
            "content": [{"type": "text", "text": text}]
        }]})
    }

    #[test]
    fn a_fingerprint_is_of_what_a_write_would_replace() {
        for (one, same) in [
            (json!(null), json!("")),
            (json!(null), json!([])),
            (json!(null), json!({})),
            (json!(null), json!({"timeSpentSeconds": 60})),
            (json!(["a", "b"]), json!(["b", "a"])),
            (paragraph("x", "1"), paragraph("x", "2")),
            (
                json!({"accountId": "1", "displayName": "A", "avatarUrls": {}}),
                json!({"accountId": "1", "displayName": "B"}),
            ),
            (
                json!([{"id": 7, "name": "S1", "state": "active"}]),
                json!([{"id": 7, "name": "S1", "state": "closed"}]),
            ),
            (
                json!({"originalEstimateSeconds": 60, "timeSpentSeconds": 1}),
                json!({"originalEstimateSeconds": 60, "timeSpentSeconds": 90}),
            ),
        ] {
            assert_eq!(fingerprint(&one), fingerprint(&same), "{one} {same}");
        }
        for (one, other) in [
            (json!("a"), json!("b")),
            (json!(null), json!(0)),
            (paragraph("x", "1"), paragraph("y", "1")),
            (json!({"accountId": "1"}), json!({"accountId": "2"})),
            (
                json!({"id": "1", "child": {"id": "2"}}),
                json!({"id": "1", "child": {"id": "3"}}),
            ),
            (
                json!({"originalEstimateSeconds": 60}),
                json!({"originalEstimateSeconds": 90}),
            ),
        ] {
            assert_ne!(fingerprint(&one), fingerprint(&other), "{one} {other}");
        }
        assert_eq!(fingerprint(&json!("a")).len(), "sha256:".len() + 16);
    }

    #[test]
    fn a_digest_is_of_the_issue_its_document_names() {
        let read = ReadDigest {
            issue: "https://a.atlassian.net/browse/PROJ-1".to_string(),
            fields: BTreeMap::new(),
        };
        let names = |instance: &str, key: &str| {
            let yaml = format!("instance: '{instance}'\nkey: {key}\nsummary: s\n");
            read.is_of(&serde_norway::from_str(&yaml).unwrap())
        };
        assert!(names("https://a.atlassian.net/", "proj-1"));
        assert!(names("", "PROJ-1"));
        assert!(!names("https://a.atlassian.net", "PROJ-2"));
        assert!(!names("https://b.atlassian.net", "PROJ-1"));
        assert!(!ReadDigest::default()
            .is_of(&serde_norway::from_str("instance: ''\nkey: PROJ-1\nsummary: s\n").unwrap()));
    }
}
