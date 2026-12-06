//! JIRA labels: the rules a label must meet, and adding or removing labels on
//! an issue so that the answer says what changed.
//!
//! `jira label add`/`remove` and the `jira_label_add`/`jira_label_remove` MCP
//! tools read the issue's labels first, so they can report which labels were
//! added or removed and which were already in the state asked for. Jira
//! answers an update that changes nothing with success, so without the read a
//! typo looks like a removal. The update still names every requested label
//! (both verbs are idempotent), so a change made by someone else between the
//! read and the update cannot leave the issue in a state other than the one
//! asked for; only the report can be out of date.

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::listing_note;

/// Maximum labels requested per page of `GET /rest/api/3/label`.
const LABEL_PAGE_SIZE: usize = 1000;

/// Site labels returned by `GET /rest/api/3/label`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraLabelList {
    /// Labels returned.
    pub labels: Vec<String>,
    /// Total number of labels: the site total (or count matching `search`),
    /// falling back to the number returned when Jira omits `total`.
    pub total: u32,
    /// Whether more labels exist than were returned: the limit cut the list
    /// short.
    pub has_more: bool,
}

impl JiraLabelList {
    /// The line a table of these labels ends with when it does not show
    /// every one, or `None` when it does.
    #[must_use]
    pub fn truncation_note(&self) -> Option<String> {
        listing_note(self.labels.len(), self.total, self.has_more, "labels")
    }
}

/// Wire shape of one page of `GET /rest/api/3/label`.
#[derive(Deserialize)]
struct LabelPage {
    #[serde(default)]
    values: Vec<String>,
    #[serde(default)]
    total: Option<u32>,
    #[serde(rename = "isLast", default)]
    is_last: Option<bool>,
}

impl AtlassianClient {
    /// Lists labels across the JIRA Cloud site via `GET /rest/api/3/label`.
    ///
    /// When `search` is non-blank, all pages are read and filtered
    /// case-insensitively by substring before applying `limit` (`0` means
    /// unlimited). When `search` is absent and `limit > 0`, paging stops as
    /// soon as `limit` labels are collected.
    ///
    /// # Errors
    ///
    /// Under a personal access token (Server and Data Center are not
    /// supported), or when Jira returns an error or an unreadable response.
    pub async fn list_labels(&self, search: Option<&str>, limit: u32) -> Result<JiraLabelList> {
        self.require_jira_cloud("Listing Jira labels", ServerDcGap::CloudOnly)?;

        let needle = search
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);
        let limit_usize = limit as usize;

        let mut labels: Vec<String> = Vec::new();
        let mut start_at: usize = 0;
        let mut reported_total: Option<u32> = None;
        let mut has_more = false;

        loop {
            let max_results = if needle.is_none() && limit > 0 {
                (limit_usize - labels.len()).min(LABEL_PAGE_SIZE)
            } else {
                LABEL_PAGE_SIZE
            };
            let url = format!(
                "{}/rest/api/3/label?startAt={start_at}&maxResults={max_results}",
                self.instance_url()
            );
            let response = self.get_json(&url).await?;
            let page: LabelPage = Self::parse_json(
                Self::ensure_success(response).await?,
                "Failed to parse JIRA labels response",
            )
            .await?;

            if reported_total.is_none() {
                reported_total = page.total;
            }
            let page_len = page.values.len();
            let is_last = page.is_last.unwrap_or_else(|| {
                page_len == 0
                    || page
                        .total
                        .is_some_and(|t| start_at + page_len >= t as usize)
            });

            if let Some(ref q) = needle {
                labels.extend(
                    page.values
                        .into_iter()
                        .filter(|l| l.to_lowercase().contains(q)),
                );
            } else {
                labels.extend(page.values);
                if limit > 0 && labels.len() >= limit_usize {
                    let overflowed = labels.len() > limit_usize;
                    labels.truncate(limit_usize);
                    has_more = overflowed || !is_last;
                    break;
                }
            }

            if is_last || page_len == 0 {
                break;
            }
            start_at += page_len;
        }

        if needle.is_some() {
            let matched = u32::try_from(labels.len()).unwrap_or(u32::MAX);
            if limit > 0 && labels.len() > limit_usize {
                labels.truncate(limit_usize);
                has_more = true;
            }
            Ok(JiraLabelList {
                labels,
                total: matched,
                has_more,
            })
        } else {
            let total =
                reported_total.unwrap_or_else(|| u32::try_from(labels.len()).unwrap_or(u32::MAX));
            Ok(JiraLabelList {
                labels,
                total,
                has_more,
            })
        }
    }
}

/// Rejects a label Jira would not store: an empty one, or one containing
/// whitespace (Jira answers `The label '…' can't contain spaces.`).
pub fn check_label(label: &str) -> Result<()> {
    if label.is_empty() {
        bail!("Invalid JIRA label: a label must not be empty");
    }
    if label.contains(char::is_whitespace) {
        bail!(
            "Invalid JIRA label {label:?}: JIRA labels cannot contain spaces. Join the words with \
             \"-\" or \"_\", or list the labels separately"
        );
    }
    Ok(())
}

/// Rejects the first label in `labels` that [`check_label`] rejects.
pub fn check_labels(labels: &[String]) -> Result<()> {
    labels.iter().try_for_each(|label| check_label(label))
}

/// The labels a `label add` or `label remove` request names: each without
/// surrounding whitespace, empty entries dropped, and each once. Jira labels
/// are case-sensitive, so `INV-A` and `inv-a` are both kept.
pub fn requested_labels(labels: &[String]) -> Vec<String> {
    let mut names: Vec<String> = Vec::new();
    for label in labels {
        let name = label.trim();
        if !name.is_empty() && !names.iter().any(|n| n == name) {
            names.push(name.to_string());
        }
    }
    names
}

/// What adding labels to an issue did.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelsAdded {
    /// The issue.
    pub key: String,
    /// Labels that were added.
    pub added: Vec<String>,
    /// Labels that were already on the issue, so were not added.
    pub already_present: Vec<String>,
}

impl LabelsAdded {
    /// Splits `requested` into the labels to add and those `existing` has.
    pub fn plan(key: &str, existing: &[String], requested: Vec<String>) -> Self {
        let (already_present, added) = requested
            .into_iter()
            .partition(|label| existing.contains(label));
        Self {
            key: key.to_string(),
            added,
            already_present,
        }
    }

    /// The report, one sentence per line.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![if self.added.is_empty() {
            format!("Added no labels to {}.", self.key)
        } else {
            format!("Added label(s) {} to {}.", self.added.join(", "), self.key)
        }];
        if !self.already_present.is_empty() {
            lines.push(format!(
                "Already on {}: {}.",
                self.key,
                self.already_present.join(", ")
            ));
        }
        lines
    }
}

/// What removing labels from an issue did, or, before it is applied, would do.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct LabelsRemoved {
    /// The issue.
    pub key: String,
    /// Labels that were (or are to be) removed.
    pub removed: Vec<String>,
    /// Labels that were not on the issue, so were not removed.
    pub not_present: Vec<String>,
}

impl LabelsAdded {
    /// Every requested label, as the update names them.
    fn requested(&self) -> Vec<String> {
        self.added
            .iter()
            .chain(&self.already_present)
            .cloned()
            .collect()
    }
}

impl LabelsRemoved {
    /// Every requested label, as the update names them.
    pub(crate) fn requested(&self) -> Vec<String> {
        self.removed
            .iter()
            .chain(&self.not_present)
            .cloned()
            .collect()
    }
}

impl LabelsRemoved {
    /// Splits `requested` into the labels to remove and those `existing` lacks.
    pub fn plan(key: &str, existing: &[String], requested: Vec<String>) -> Self {
        let (removed, not_present) = requested
            .into_iter()
            .partition(|label| existing.contains(label));
        Self {
            key: key.to_string(),
            removed,
            not_present,
        }
    }

    /// The labels to remove, for a prompt or a dry run: `label(s) a, b from
    /// PROJ-1`.
    pub fn what(&self) -> String {
        format!("label(s) {} from {}", self.removed.join(", "), self.key)
    }

    /// The line naming the labels that are not on the issue, if any.
    pub fn not_present_line(&self) -> Option<String> {
        (!self.not_present.is_empty())
            .then(|| format!("Not on {}: {}.", self.key, self.not_present.join(", ")))
    }

    /// The line reporting the removal, once applied.
    pub fn removed_line(&self) -> String {
        if self.removed.is_empty() {
            format!("Removed no labels from {}.", self.key)
        } else {
            format!("Removed {}.", self.what())
        }
    }

    /// The report, one sentence per line.
    pub fn lines(&self) -> Vec<String> {
        let mut lines = vec![self.removed_line()];
        lines.extend(self.not_present_line());
        lines
    }
}

/// Adds `labels` to issue `key`, reporting which it already had.
///
/// The labels are taken as [`requested_labels`] reads them, and each must pass
/// [`check_label`] before anything is sent. The update names every requested
/// label, so the issue ends with all of them even if one was removed after
/// the read.
pub async fn add_issue_labels(
    client: &AtlassianClient,
    key: &str,
    labels: &[String],
) -> Result<LabelsAdded> {
    let requested = requested_labels(labels);
    if requested.is_empty() {
        bail!("No labels supplied.");
    }
    check_labels(&requested)?;
    let existing = client.get_issue_labels(key).await?;
    let result = LabelsAdded::plan(key, &existing, requested);
    client
        .modify_issue_labels(key, &result.requested(), &[])
        .await?;
    Ok(result)
}

/// Reads issue `key` and works out which of `labels` a removal would remove.
/// Nothing is changed; [`remove_planned_labels`] applies the result.
pub async fn plan_label_removal(
    client: &AtlassianClient,
    key: &str,
    labels: &[String],
) -> Result<LabelsRemoved> {
    let requested = requested_labels(labels);
    if requested.is_empty() {
        bail!("No labels supplied.");
    }
    let existing = client.get_issue_labels(key).await?;
    Ok(LabelsRemoved::plan(key, &existing, requested))
}

/// Applies a removal [`plan_label_removal`] planned.
///
/// When the issue had some of the labels, the update names every requested
/// label, so one added after the read is removed too. When it had none,
/// nothing is sent.
pub async fn remove_planned_labels(client: &AtlassianClient, plan: &LabelsRemoved) -> Result<()> {
    if !plan.removed.is_empty() {
        client
            .modify_issue_labels(&plan.key, &[], &plan.requested())
            .await?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn strings(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn check_label_rejects_empty_and_whitespace() {
        check_label("backend").unwrap();
        check_label("a-b_c.d").unwrap();
        let empty = check_label("").unwrap_err().to_string();
        assert!(empty.contains("must not be empty"), "{empty}");
        for bad in ["two words", "tab\there", "new\nline"] {
            let err = check_label(bad).unwrap_err().to_string();
            assert!(err.contains("cannot contain spaces"), "{err}");
        }
        let err = check_labels(&strings(&["ok", "not ok"]))
            .unwrap_err()
            .to_string();
        assert!(err.contains("\"not ok\""), "{err}");
        check_labels(&strings(&["a", "b"])).unwrap();
    }

    #[test]
    fn requested_labels_trims_drops_empties_and_duplicates() {
        assert_eq!(
            requested_labels(&strings(&[" a", "", "b ", "a", "A", " "])),
            strings(&["a", "b", "A"])
        );
        assert!(requested_labels(&strings(&["", ""])).is_empty());
    }

    #[test]
    fn add_plan_separates_labels_already_present() {
        let plan = LabelsAdded::plan(
            "PROJ-1",
            &strings(&["old", "INV-A"]),
            strings(&["new", "old", "inv-a"]),
        );
        assert_eq!(plan.added, strings(&["new", "inv-a"]));
        assert_eq!(plan.already_present, strings(&["old"]));
        assert_eq!(
            plan.lines(),
            [
                "Added label(s) new, inv-a to PROJ-1.",
                "Already on PROJ-1: old."
            ]
        );

        let nothing = LabelsAdded::plan("PROJ-1", &strings(&["old"]), strings(&["old"]));
        assert_eq!(
            nothing.lines(),
            ["Added no labels to PROJ-1.", "Already on PROJ-1: old."]
        );
        let all = LabelsAdded::plan("PROJ-1", &[], strings(&["x"]));
        assert_eq!(all.lines(), ["Added label(s) x to PROJ-1."]);
    }

    #[test]
    fn remove_plan_separates_labels_not_present() {
        let plan = LabelsRemoved::plan(
            "PROJ-1",
            &strings(&["stale", "keep"]),
            strings(&["stale", "Stale", "nope"]),
        );
        assert_eq!(plan.removed, strings(&["stale"]));
        assert_eq!(plan.not_present, strings(&["Stale", "nope"]));
        assert_eq!(plan.what(), "label(s) stale from PROJ-1");
        assert_eq!(
            plan.lines(),
            [
                "Removed label(s) stale from PROJ-1.",
                "Not on PROJ-1: Stale, nope."
            ]
        );

        let nothing = LabelsRemoved::plan("PROJ-1", &[], strings(&["nope"]));
        assert_eq!(
            nothing.lines(),
            ["Removed no labels from PROJ-1.", "Not on PROJ-1: nope."]
        );
        let all = LabelsRemoved::plan("PROJ-1", &strings(&["x"]), strings(&["x"]));
        assert_eq!(all.not_present_line(), None);
    }

    /// A site whose issue `PROJ-1` has `labels` and accepts updates.
    async fn site(labels: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .and(query_param("fields", "labels"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"fields": {"labels": labels}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        server
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    /// The bodies of the updates `server` received.
    async fn updates(server: &MockServer) -> Vec<serde_json::Value> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| serde_json::from_slice(&r.body).unwrap())
            .collect()
    }

    #[tokio::test]
    async fn add_reports_the_new_labels_and_sends_every_label() {
        let server = site(&["old"]).await;
        let added = add_issue_labels(&client(&server), "PROJ-1", &strings(&["new", "old"]))
            .await
            .unwrap();
        assert_eq!(added.added, strings(&["new"]));
        assert_eq!(added.already_present, strings(&["old"]));
        // A label present at the read is still sent, in case it was removed
        // since: adding a label the issue has changes nothing.
        assert_eq!(
            updates(&server).await,
            [serde_json::json!({"update": {"labels": [{"add": "new"}, {"add": "old"}]}})]
        );
    }

    #[tokio::test]
    async fn add_of_present_labels_reports_nothing_added() {
        let server = site(&["old"]).await;
        let added = add_issue_labels(&client(&server), "PROJ-1", &strings(&["old"]))
            .await
            .unwrap();
        assert!(added.added.is_empty());
        assert_eq!(
            updates(&server).await,
            [serde_json::json!({"update": {"labels": [{"add": "old"}]}})]
        );
    }

    #[tokio::test]
    async fn add_rejects_bad_labels_before_any_request() {
        let server = MockServer::start().await;
        let c = client(&server);
        let err = add_issue_labels(&c, "PROJ-1", &strings(&["", " "]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No labels supplied"), "{err}");
        let err = add_issue_labels(&c, "PROJ-1", &strings(&["a", "two words"]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("cannot contain spaces"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn removal_is_planned_from_the_issue_and_applied_when_needed() {
        let server = site(&["stale", "keep"]).await;
        let c = client(&server);
        let plan = plan_label_removal(&c, "PROJ-1", &strings(&["stale", "nope"]))
            .await
            .unwrap();
        assert_eq!(plan.removed, strings(&["stale"]));
        assert_eq!(plan.not_present, strings(&["nope"]));
        assert!(updates(&server).await.is_empty());
        remove_planned_labels(&c, &plan).await.unwrap();
        // Every requested label is named, in case one was added since.
        assert_eq!(
            updates(&server).await,
            [serde_json::json!({"update": {"labels": [{"remove": "stale"}, {"remove": "nope"}]}})]
        );

        let none = plan_label_removal(&c, "PROJ-1", &strings(&["nope"]))
            .await
            .unwrap();
        remove_planned_labels(&c, &none).await.unwrap();
        assert_eq!(updates(&server).await.len(), 1);

        let err = plan_label_removal(&c, "PROJ-1", &strings(&[""]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No labels supplied"), "{err}");
    }

    #[tokio::test]
    async fn an_issue_without_labels_reads_as_none() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"fields": {}})),
            )
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(body_json(
                serde_json::json!({"update": {"labels": [{"add": "x"}]}}),
            ))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let added = add_issue_labels(&client(&server), "PROJ-1", &strings(&["x"]))
            .await
            .unwrap();
        assert_eq!(added.added, strings(&["x"]));
    }

    #[tokio::test]
    async fn a_failed_read_sends_no_update() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(404).set_body_string("Issue does not exist"))
            .mount(&server)
            .await;
        let err = add_issue_labels(&client(&server), "PROJ-1", &strings(&["x"]))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("404"), "{err}");
        assert!(updates(&server).await.is_empty());
    }

    #[tokio::test]
    async fn list_labels_paginates_all_pages_when_unlimited() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1000,
                "total": 3,
                "isLast": false,
                "values": ["alpha", "beta"]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "2"))
            .and(query_param("maxResults", "1000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 2,
                "maxResults": 1000,
                "total": 3,
                "isLast": true,
                "values": ["gamma"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = client(&server).list_labels(None, 0).await.unwrap();
        assert_eq!(list.labels, strings(&["alpha", "beta", "gamma"]));
        assert_eq!(list.total, 3);
        assert!(!list.has_more);
        assert_eq!(list.truncation_note(), None);
    }

    #[tokio::test]
    async fn list_labels_stops_early_at_limit_and_sets_has_more() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "0"))
            .and(query_param("maxResults", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 2,
                "total": 5,
                "isLast": false,
                "values": ["alpha", "beta"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = client(&server).list_labels(None, 2).await.unwrap();
        assert_eq!(list.labels, strings(&["alpha", "beta"]));
        assert_eq!(list.total, 5);
        assert!(list.has_more);
        assert!(list
            .truncation_note()
            .unwrap()
            .contains("Showing 2 of 5 labels"));
    }

    #[tokio::test]
    async fn list_labels_filters_case_insensitively_and_applies_limit() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 4,
                "isLast": false,
                "values": ["Backend", "frontend"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "2"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 4,
                "isLast": true,
                "values": ["back-office", "ops"]
            })))
            .mount(&server)
            .await;

        let list = client(&server).list_labels(Some("BACK"), 1).await.unwrap();
        assert_eq!(list.labels, strings(&["Backend"]));
        assert_eq!(list.total, 2);
        assert!(list.has_more);

        // Also cover the non-truncating search branch (limit = 0).
        let all_matching = client(&server).list_labels(Some("BACK"), 0).await.unwrap();
        assert_eq!(all_matching.labels, strings(&["Backend", "back-office"]));
        assert_eq!(all_matching.total, 2);
        assert!(!all_matching.has_more);
    }

    #[tokio::test]
    async fn list_labels_handles_missing_is_last_with_total() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 1,
                "values": ["only"]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let list = client(&server).list_labels(None, 50).await.unwrap();
        assert_eq!(list.labels, strings(&["only"]));
        assert_eq!(list.total, 1);
        assert!(!list.has_more);
    }

    #[tokio::test]
    async fn list_labels_handles_missing_is_last_and_total() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "0"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": ["only"]
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .and(query_param("startAt", "1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": []
            })))
            .mount(&server)
            .await;

        let list = client(&server).list_labels(None, 50).await.unwrap();
        assert_eq!(list.labels, strings(&["only"]));
        assert_eq!(list.total, 1);
        assert!(!list.has_more);
    }

    #[tokio::test]
    async fn list_labels_refuses_server_dc_before_sending() {
        let server = MockServer::start().await;
        let pat_client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = pat_client.list_labels(None, 50).await.unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn list_labels_surfaces_http_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/label"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let err = client(&server).list_labels(None, 50).await.unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
    }
}
