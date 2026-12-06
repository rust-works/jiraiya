//! JIRA Cloud issue picker (`GET /rest/api/3/issue/picker`).
//!
//! Returns grouped auto-completion suggestions (such as History Search and
//! Current Search) from partial text or an issue key. Server and Data Center
//! are not supported yet; requests under a personal access token are refused
//! before anything is sent.

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::request_url::query_value;

/// Filters and context for `GET /rest/api/3/issue/picker`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IssuePickerOptions {
    /// Partial text or issue key to match against issue keys and summaries.
    pub query: Option<String>,
    /// JQL expression restricting the Current Search section.
    pub current_jql: Option<String>,
    /// Issue key in context, excluded from suggestions.
    pub current_issue_key: Option<String>,
    /// Project key or numeric project ID to scope suggestions to.
    pub project: Option<String>,
    /// Whether to include sub-tasks (`None` leaves Jira's default, `true`).
    pub show_sub_tasks: Option<bool>,
    /// Whether to include the parent when `current_issue_key` is a sub-task
    /// (`None` leaves Jira's default, `true`).
    pub show_sub_task_parent: Option<bool>,
}

/// Suggestions returned by `GET /rest/api/3/issue/picker`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssuePickerResult {
    /// Suggestion sections (e.g. History Search, Current Search).
    pub sections: Vec<IssuePickerSection>,
}

/// One section of issue picker suggestions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssuePickerSection {
    /// Section identifier (e.g. `hs`, `cs`).
    pub id: String,
    /// Human-readable section heading (e.g. `History Search`, `Current Search`).
    pub label: String,
    /// Optional subtitle (e.g. `Showing 2 of 2 matching issues`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sub: Option<String>,
    /// Optional status message when a section has no matches.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub msg: Option<String>,
    /// Suggested issues in this section.
    pub issues: Vec<IssuePickerIssue>,
}

/// One suggested issue in an [`IssuePickerSection`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IssuePickerIssue {
    /// Numeric issue ID as a string, when returned by Jira.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Issue key (e.g. `PROJ-123`).
    pub key: String,
    /// Plain-text issue summary.
    pub summary: String,
}

/// Wire shape of an issue ID in `/rest/api/3/issue/picker` (Jira may send a
/// number or a string).
#[derive(Deserialize)]
#[serde(untagged)]
enum PickerIssueId {
    Str(String),
    Num(u64),
}

impl PickerIssueId {
    fn into_option(self) -> Option<String> {
        match self {
            Self::Str(s) => (!s.trim().is_empty()).then_some(s),
            Self::Num(n) => Some(n.to_string()),
        }
    }
}

/// Wire shape of one suggested issue.
#[derive(Deserialize)]
struct PickerIssueEntry {
    #[serde(default)]
    id: Option<PickerIssueId>,
    #[serde(default)]
    key: String,
    #[serde(rename = "summaryText", default)]
    summary_text: Option<String>,
    #[serde(default)]
    summary: Option<String>,
}

/// Wire shape of one suggestion section.
#[derive(Deserialize)]
struct PickerSectionEntry {
    #[serde(default)]
    id: String,
    #[serde(default)]
    label: String,
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    msg: Option<String>,
    #[serde(default)]
    issues: Vec<PickerIssueEntry>,
}

/// Wire shape of `GET /rest/api/3/issue/picker`.
#[derive(Deserialize)]
struct PickerResponse {
    #[serde(default)]
    sections: Vec<PickerSectionEntry>,
}

impl From<PickerIssueEntry> for IssuePickerIssue {
    fn from(entry: PickerIssueEntry) -> Self {
        let summary = entry
            .summary_text
            .filter(|s| !s.is_empty())
            .or(entry.summary)
            .unwrap_or_default();
        Self {
            id: entry.id.and_then(PickerIssueId::into_option),
            key: entry.key,
            summary,
        }
    }
}

impl From<PickerSectionEntry> for IssuePickerSection {
    fn from(entry: PickerSectionEntry) -> Self {
        Self {
            id: entry.id,
            label: entry.label,
            sub: entry.sub.filter(|s| !s.trim().is_empty()),
            msg: entry.msg.filter(|s| !s.trim().is_empty()),
            issues: entry.issues.into_iter().map(Into::into).collect(),
        }
    }
}

impl AtlassianClient {
    /// Suggests JIRA Cloud issues matching `options` via
    /// `GET /rest/api/3/issue/picker`.
    ///
    /// When `options.project` is a project key rather than a numeric ID, the
    /// project is looked up first to obtain its numeric ID for
    /// `currentProjectId`.
    ///
    /// # Errors
    ///
    /// Under a personal access token (Server and Data Center are not supported),
    /// when a project key lookup fails, or when Jira returns an error or an
    /// unreadable response.
    pub async fn pick_issues(&self, options: &IssuePickerOptions) -> Result<IssuePickerResult> {
        self.require_jira_cloud("Picking Jira issues", ServerDcGap::CloudOnly)?;

        let project_id = match options
            .project
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(p) if p.bytes().all(|b| b.is_ascii_digit()) => Some(p.to_string()),
            Some(key) => Some(self.get_project(key).await?.id),
            None => None,
        };

        let mut params: Vec<String> = Vec::new();
        if let Some(q) = options.query.as_deref().filter(|s| !s.is_empty()) {
            params.push(format!("query={}", query_value(q)));
        }
        if let Some(jql) = options
            .current_jql
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            params.push(format!("currentJQL={}", query_value(jql)));
        }
        if let Some(key) = options
            .current_issue_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            params.push(format!("currentIssueKey={}", query_value(key)));
        }
        if let Some(id) = project_id.as_deref() {
            params.push(format!("currentProjectId={}", query_value(id)));
        }
        if let Some(show) = options.show_sub_tasks {
            params.push(format!("showSubTasks={show}"));
        }
        if let Some(show) = options.show_sub_task_parent {
            params.push(format!("showSubTaskParent={show}"));
        }

        let url = if params.is_empty() {
            format!("{}/rest/api/3/issue/picker", self.instance_url())
        } else {
            format!(
                "{}/rest/api/3/issue/picker?{}",
                self.instance_url(),
                params.join("&")
            )
        };

        let response = self.get_json(&url).await?;
        let parsed: PickerResponse = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA issue picker response",
        )
        .await?;
        Ok(IssuePickerResult {
            sections: parsed.sections.into_iter().map(Into::into).collect(),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn pick_issues_sends_all_query_parameters_and_parses_sections() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/picker"))
            .and(query_param("query", "login bug"))
            .and(query_param("currentJQL", "project = PROJ"))
            .and(query_param("currentIssueKey", "PROJ-9"))
            .and(query_param("currentProjectId", "10042"))
            .and(query_param("showSubTasks", "false"))
            .and(query_param("showSubTaskParent", "false"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sections": [
                    {
                        "id": "hs",
                        "label": "History Search",
                        "sub": "Showing 2 of 2 matching issues",
                        "issues": [
                            {
                                "id": 10001,
                                "key": "PROJ-1",
                                "keyHtml": "<b>PROJ</b>-1",
                                "img": "/images/icons/bug.svg",
                                "summary": "Fix <b>login</b> bug",
                                "summaryText": "Fix login bug"
                            },
                            {
                                "id": "10002",
                                "key": "PROJ-2",
                                "summary": "Fallback summary"
                            }
                        ]
                    },
                    {
                        "id": "cs",
                        "label": "Current Search",
                        "sub": "",
                        "msg": "No matching issues found",
                        "issues": []
                    }
                ]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = client(&server)
            .pick_issues(&IssuePickerOptions {
                query: Some("login bug".to_string()),
                current_jql: Some("project = PROJ".to_string()),
                current_issue_key: Some("PROJ-9".to_string()),
                project: Some("10042".to_string()),
                show_sub_tasks: Some(false),
                show_sub_task_parent: Some(false),
            })
            .await
            .unwrap();

        assert_eq!(result.sections.len(), 2);
        assert_eq!(result.sections[0].id, "hs");
        assert_eq!(result.sections[0].label, "History Search");
        assert_eq!(
            result.sections[0].sub.as_deref(),
            Some("Showing 2 of 2 matching issues")
        );
        assert_eq!(result.sections[0].msg, None);
        assert_eq!(
            result.sections[0].issues,
            vec![
                IssuePickerIssue {
                    id: Some("10001".to_string()),
                    key: "PROJ-1".to_string(),
                    summary: "Fix login bug".to_string(),
                },
                IssuePickerIssue {
                    id: Some("10002".to_string()),
                    key: "PROJ-2".to_string(),
                    summary: "Fallback summary".to_string(),
                },
            ]
        );
        assert_eq!(result.sections[1].sub, None);
        assert_eq!(
            result.sections[1].msg.as_deref(),
            Some("No matching issues found")
        );
        assert!(result.sections[1].issues.is_empty());
    }

    #[tokio::test]
    async fn pick_issues_resolves_project_key_to_numeric_id() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10055",
                "key": "PROJ",
                "name": "Project"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/picker"))
            .and(query_param("currentProjectId", "10055"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "sections": [] })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let result = client(&server)
            .pick_issues(&IssuePickerOptions {
                project: Some("PROJ".to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        assert!(result.sections.is_empty());
    }

    #[tokio::test]
    async fn pick_issues_with_default_options_sends_no_query_string() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "sections": [{
                    "id": "hs",
                    "label": "History Search",
                    "issues": [{ "id": "", "key": "PROJ-3" }]
                }]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let result = client(&server)
            .pick_issues(&IssuePickerOptions::default())
            .await
            .unwrap();
        assert_eq!(result.sections[0].issues[0].id, None);
        assert_eq!(result.sections[0].issues[0].summary, "");
        let reqs = server.received_requests().await.unwrap();
        assert_eq!(reqs[0].url.query(), None);
    }

    #[tokio::test]
    async fn pick_issues_refuses_server_dc_before_sending() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = client
            .pick_issues(&IssuePickerOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Server/Data Center"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn pick_issues_surfaces_http_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/picker"))
            .respond_with(ResponseTemplate::new(500).set_body_string("boom"))
            .mount(&server)
            .await;

        let err = client(&server)
            .pick_issues(&IssuePickerOptions::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("500"), "{err}");
    }
}
