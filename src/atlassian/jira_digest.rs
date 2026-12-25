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

use std::borrow::Cow;
use std::collections::BTreeMap;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::atlassian::adf_compare::normalized_without_local_ids;
use crate::atlassian::adf_schema::drift::hex_encode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_write::same_site;
use crate::atlassian::document::is_adf_document;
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

    /// Whether every field was read (the `scope=all` entry), so that one with
    /// no fingerprint was empty.
    pub all_fields: bool,

    /// Entries that could not be read, as written.
    pub unreadable: Vec<String>,
}

/// The name of the entry that says which issue was read. No field has it.
const ISSUE_ENTRY: &str = "issue";

/// The entry of a read of every field. No field has its name either.
const ALL_FIELDS_ENTRY: &str = "scope=all";

/// Whether `value` is spelled as [`fingerprint`] spells one.
fn is_fingerprint(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| {
        hex.len() == 2 * DIGEST_BYTES && hex.bytes().all(|byte| byte.is_ascii_hexdigit())
    })
}

impl From<Vec<String>> for ReadDigest {
    /// An entry that is neither of the above nor a field's fingerprint is kept
    /// as unreadable.
    fn from(entries: Vec<String>) -> Self {
        let mut digest = Self::default();
        for entry in entries {
            match entry.split_once('=') {
                _ if entry == ALL_FIELDS_ENTRY => digest.all_fields = true,
                Some((ISSUE_ENTRY, url)) => digest.issue = url.to_string(),
                Some((name, value)) if !name.is_empty() && is_fingerprint(value) => {
                    digest.fields.insert(name.to_string(), value.to_string());
                }
                _ => digest.unreadable.push(entry),
            }
        }
        digest
    }
}

impl From<ReadDigest> for Vec<String> {
    fn from(digest: ReadDigest) -> Self {
        std::iter::once(format!("{ISSUE_ENTRY}={}", digest.issue))
            .chain(digest.all_fields.then(|| ALL_FIELDS_ENTRY.to_string()))
            .chain(
                digest
                    .fields
                    .iter()
                    .map(|(name, value)| format!("{name}={value}")),
            )
            .chain(digest.unreadable)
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
            ..Self::default()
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

    /// Whether this is the digest of issue `key` of `instance_url`, the site
    /// written to. A document retargeted at another issue keeps the digest of
    /// the one it was read from, which says nothing about the new one.
    fn is_of(&self, key: &str, instance_url: &str) -> bool {
        self.issue
            .rsplit_once("/browse/")
            .is_some_and(|(site, read)| {
                read.eq_ignore_ascii_case(key.trim()) && same_site(site, instance_url)
            })
    }

    /// What field `id` held when read, or `None` when nothing says.
    fn recorded(&self, id: &str) -> Option<Cow<'_, str>> {
        if let Some(read) = self.fields.get(id) {
            return Some(Cow::Borrowed(read));
        }
        // A read of every field gives no value for an empty one.
        let entry = |unread: &String| unread.split_once('=').is_some_and(|(name, _)| name == id);
        (self.all_fields && !self.unreadable.iter().any(entry))
            .then(|| Cow::Owned(fingerprint(&Value::Null)))
    }

    /// The IDs among `sent` whose value in `now` is not the one recorded
    /// here. A field nothing was recorded for is not among them.
    fn changed_in<'a>(&self, now: &Self, sent: &[&'a str]) -> Vec<&'a str> {
        let absent = fingerprint(&Value::Null);
        sent.iter()
            .copied()
            .filter(|id| {
                self.recorded(id)
                    .is_some_and(|read| read != *now.fields.get(*id).unwrap_or(&absent))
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
        // A document that says nothing is an empty field, as `null` is.
        let doc = normalized_without_local_ids(value);
        return if doc.get("content").is_some() {
            doc
        } else {
            Value::Null
        };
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
     Nothing was written. Read the issue again and make your edit on the new document, or \
     {remedy}"
)]
pub struct IssueChangedSinceRead {
    key: String,
    changes: String,
    remedy: &'static str,
}

/// Warns that `ids`, fields `plan` sends, are written without a check, for
/// the reason `why`.
pub(crate) fn warn_unchecked(plan: &mut FieldPlan, ids: &[String], why: &str) {
    if ids.is_empty() {
        return;
    }
    let names: Vec<String> = ids
        .iter()
        .map(|id| {
            let name = plan.changes.get(id).map_or(id, |change| &change.field);
            format!("`{name}`")
        })
        .collect();
    plan.warnings.push(format!(
        "written without checking whether someone else changed {}: {why}",
        names.join(", ")
    ));
}

/// The IDs of the fields `plan` sends that are not standard ones, which alone
/// an editor shows.
pub(crate) fn custom_sent(plan: &FieldPlan) -> Vec<String> {
    sent_from_document(plan, &BTreeMap::new())
        .into_iter()
        .filter(|id| !STANDARD_FIELDS.contains(id))
        .map(str::to_string)
        .collect()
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
    // Owned, since warnings are added to the plan while they are in use.
    let sent: Vec<String> = sent_from_document(plan, explicit)
        .into_iter()
        .map(str::to_string)
        .collect();
    let sent: Vec<&str> = sent.iter().map(String::as_str).collect();
    // A document with no key is not tied to any issue.
    if sent.is_empty() || frontmatter.key.trim().is_empty() {
        return Ok(());
    }
    let Some(read) = frontmatter
        .digest
        .as_deref()
        .filter(|read| read.is_of(&frontmatter.key, instance_url))
    else {
        plan.warnings.push(UNCHECKED_WARNING.to_string());
        return Ok(());
    };
    if !read.unreadable.is_empty() {
        let entries = read.unreadable.join("`, `");
        plan.warnings.push(format!(
            "the document's `digest` has entries that could not be read, and so check \
             nothing: `{}`",
            crate::utils::terminal::line(&entries)
        ));
    }
    let now = ReadDigest::of_issue(current, instance_url);
    let changed = read.changed_in(&now, &sent);
    let unchecked: Vec<String> = sent
        .iter()
        .filter(|id| read.recorded(id).is_none())
        .map(|id| (*id).to_string())
        .collect();
    if changed.is_empty() || overwrite {
        warn_unchecked(
            plan,
            &unchecked,
            "the read recorded nothing for it (it was empty or not asked for then)",
        );
    }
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
/// was in `seen`, the issue the change was made or confirmed against. The
/// fields of `explicit`, values the caller asked for by name, are not compared.
pub(crate) async fn check_still_as_seen(
    client: &AtlassianClient,
    key: &str,
    seen: &JiraIssue,
    plan: &FieldPlan,
    explicit: &BTreeMap<String, Value>,
    remedy: &'static str,
) -> Result<()> {
    let sent = sent_from_document(plan, explicit);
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
    fn a_digest_is_of_the_issue_and_site_written_to() {
        let read = ReadDigest {
            issue: "https://a.atlassian.net/browse/PROJ-1".to_string(),
            ..ReadDigest::default()
        };
        assert!(read.is_of("proj-1", "https://a.atlassian.net/"));
        assert!(!read.is_of("PROJ-2", "https://a.atlassian.net"));
        assert!(!read.is_of("PROJ-1", "https://b.atlassian.net"));
        assert!(!ReadDigest::default().is_of("PROJ-1", "https://a.atlassian.net"));
    }

    #[test]
    fn entries_round_trip_and_those_unreadable_are_kept_apart() {
        let entries: Vec<String> = [
            "issue=https://a.atlassian.net/browse/PROJ-1",
            "scope=all",
            "labels=sha256:0123456789abcdef",
            "summary=sha256:012",
            "priority",
        ]
        .map(str::to_string)
        .to_vec();
        let read = ReadDigest::from(entries.clone());
        assert!(read.all_fields);
        assert_eq!(read.unreadable, ["summary=sha256:012", "priority"]);
        assert_eq!(Vec::from(read.clone()), entries);
        // An unreadable entry is not taken for an empty field.
        assert!(read.recorded("summary").is_none());
        assert_eq!(
            read.recorded("customfield_1").unwrap(),
            fingerprint(&Value::Null)
        );
    }

    #[test]
    fn a_plain_read_and_a_field_read_record_the_same_of_an_issue() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        use crate::atlassian::document::{
            content_item_to_document, issue_to_jfm_document, JfmFrontmatter,
        };

        let adf = paragraph("Body", "1");
        let issue: JiraIssue = JiraIssue {
            key: "PROJ-1".to_string(),
            summary: "S".to_string(),
            description_adf: Some(adf.clone()),
            status: Some("Open".to_string()),
            issue_type: Some("Task".to_string()),
            assignee: Some("A".to_string()),
            assignee_account_id: Some("1".to_string()),
            reporter: Some("B".to_string()),
            reporter_account_id: Some("2".to_string()),
            priority: Some("High".to_string()),
            labels: vec!["x".to_string()],
            parent: Some("PROJ-2".to_string()),
            custom_fields: Vec::new(),
        };
        let item = ContentItem {
            id: issue.key.clone(),
            title: issue.summary.clone(),
            body_adf: Some(adf),
            metadata: ContentMetadata::Jira {
                status: issue.status.clone(),
                issue_type: issue.issue_type.clone(),
                assignee: issue.assignee.clone(),
                assignee_account_id: issue.assignee_account_id.clone(),
                reporter: issue.reporter.clone(),
                reporter_account_id: issue.reporter_account_id.clone(),
                priority: issue.priority.clone(),
                labels: issue.labels.clone(),
                parent: issue.parent.clone(),
            },
        };
        let digest = |frontmatter| match frontmatter {
            JfmFrontmatter::Jira(jira) => jira.digest.unwrap(),
            JfmFrontmatter::Confluence(_) => unreachable!(),
        };
        let site = "https://a.atlassian.net";
        assert_eq!(
            digest(content_item_to_document(&item, site).unwrap().frontmatter),
            digest(issue_to_jfm_document(&issue, site).unwrap().frontmatter)
        );
    }

    #[test]
    fn a_description_that_says_nothing_is_no_description() {
        let empty = json!({"type": "doc", "version": 1, "content": []});
        let blank = json!({"type": "doc", "version": 1, "content": [{"type": "paragraph"}]});
        for doc in [empty, blank] {
            assert_eq!(fingerprint(&doc), fingerprint(&Value::Null), "{doc}");
        }
    }

    #[test]
    fn a_retargeted_document_and_a_mangled_entry_are_warned_of() {
        let plan = || {
            let mut plan = FieldPlan::default();
            plan.fields.insert("summary".to_string(), json!("Mine"));
            plan.fields.insert("customfield_1".to_string(), json!(1));
            plan
        };
        let issue = JiraIssue {
            key: "PROJ-2".to_string(),
            summary: "Theirs".to_string(),
            description_adf: None,
            status: None,
            issue_type: None,
            assignee: None,
            assignee_account_id: None,
            reporter: None,
            reporter_account_id: None,
            priority: None,
            labels: Vec::new(),
            parent: None,
            custom_fields: Vec::new(),
        };
        let site = "https://a.atlassian.net";
        let warnings = |digest: &str| {
            let document = JiraDocument::parse(&format!(
                "---\ntype: jira\ninstance: ''\nkey: PROJ-2\nsummary: Mine\ndigest:\n{digest}---\n"
            ))
            .unwrap();
            let mut plan = plan();
            check_read_digest(&document, &issue, site, &mut plan, &BTreeMap::new(), false).unwrap();
            plan.warnings
        };
        // Read from another issue, then pointed at this one.
        assert_eq!(
            warnings(&format!("- issue={site}/browse/PROJ-1\n")),
            [UNCHECKED_WARNING]
        );
        // With no `instance`, the site written to is the one compared.
        assert_eq!(
            warnings("- issue=https://b.atlassian.net/browse/PROJ-2\n"),
            [UNCHECKED_WARNING]
        );
        let told = warnings(&format!(
            "- issue={site}/browse/PROJ-2\n- summary=sha256:oops\n"
        ));
        assert!(told[0].contains("`summary=sha256:oops`"), "{told:?}");
        assert!(
            told[1].contains("`summary`") && told[1].contains("`customfield_1`"),
            "{told:?}"
        );
    }
}
