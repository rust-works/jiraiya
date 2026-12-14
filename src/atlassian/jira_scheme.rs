//! The schemes a company-managed Jira Cloud project uses, and the site's
//! workflow schemes (rust-works/jiraiya#953), all read-only:
//! - `GET /rest/api/3/workflowscheme` and `POST /rest/api/3/workflowscheme/read`
//! - `GET /rest/api/3/workflowscheme/project?projectId=…`
//! - `GET /rest/api/3/issuetypescheme/project?projectId=…`
//! - `GET /rest/api/3/issuetypescreenscheme/project?projectId=…` and `/mapping`
//! - `GET /rest/api/3/screenscheme` and `GET /rest/api/3/screens`
//! - `GET /rest/api/3/config/fieldschemes/projects?projectId=…` and
//!   `/fieldschemes/{id}` (experimental in Atlassian's document)
//! - `GET /rest/api/3/project/{key}/permissionscheme`,
//!   `/notificationscheme` and `/issuesecuritylevelscheme`
//!
//! [`AtlassianClient::get_jira_project_scheme_refs`] is the step that names the
//! schemes alone, by ID, for whatever goes on to use them;
//! [`AtlassianClient::get_jira_project_schemes`] also resolves each issue type
//! to its workflow and screens.
//!
//! Most of these endpoints do not serve a team-managed project, and Jira
//! answers some of them for one with an empty list rather than an error, so
//! such a project is refused here. A scheme Jira does not report is never just
//! left out: a note says so.
//!
//! Server and Data Center are not supported; every method refuses a personal
//! access token before sending anything.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use anyhow::{anyhow, bail, Context, Result};
use reqwest::StatusCode;
use serde::{Deserialize, Serialize};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::{string_or_number, JiraProjectDetails};

/// Items asked for in one page of a scheme listing.
const PAGE_SIZE: u64 = 100;

/// IDs put in one query string.
const IDS_PER_REQUEST: usize = 50;

/// The `style` Jira gives a team-managed project.
pub(crate) const TEAM_MANAGED: &str = "next-gen";

/// What a note says where a site has no field schemes to read.
pub(crate) const FIELD_SCHEMES_UNSERVED: &str =
    "This site does not serve field schemes (HTTP 404). It may use a field configuration scheme \
     instead, which jiraiya does not read.";

/// The name of the workflow scheme that has no ID.
const DEFAULT_WORKFLOW_SCHEME: &str = "Default Workflow Scheme";

/// A scheme or a screen.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraSchemeRef {
    /// Its numeric ID.
    pub id: u64,
    /// Its name, unless Jira did not give one.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

/// The workflow scheme a project uses.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectWorkflowScheme {
    /// Its numeric ID. Jira's default workflow scheme has none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<u64>,
    /// Its name.
    pub name: String,
}

/// A workflow.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowRef {
    /// Its ID, unless Jira gave only its name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Its name.
    pub name: String,
}

/// The schemes a company-managed project uses, by ID and name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectSchemeRefs {
    /// Project ID.
    pub project_id: String,
    /// Project key.
    pub project_key: String,
    /// Project name.
    pub project_name: String,
    /// The workflow scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow_scheme: Option<JiraProjectWorkflowScheme>,
    /// The issue type scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type_scheme: Option<JiraSchemeRef>,
    /// The issue type screen scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type_screen_scheme: Option<JiraSchemeRef>,
    /// The field scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field_scheme: Option<JiraSchemeRef>,
    /// The permission scheme.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permission_scheme: Option<JiraSchemeRef>,
    /// The notification scheme; a project may have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub notification_scheme: Option<JiraSchemeRef>,
    /// The issue security scheme; a project may have none.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_security_scheme: Option<JiraSchemeRef>,
    /// Why anything above, or of an issue type, is absent or incomplete.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
}

/// What a project's schemes give one of its issue types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraIssueTypeSchemes {
    /// Issue type ID.
    pub id: String,
    /// Issue type name.
    pub name: String,
    /// Whether it is a sub-task type.
    pub subtask: bool,
    /// The workflow its issues follow.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workflow: Option<JiraWorkflowRef>,
    /// The screen scheme that picks its screens.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screen_scheme: Option<JiraSchemeRef>,
    /// The screen shown to create an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub create_screen: Option<JiraSchemeRef>,
    /// The screen shown to edit an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub edit_screen: Option<JiraSchemeRef>,
    /// The screen shown to view an issue.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub view_screen: Option<JiraSchemeRef>,
}

/// A project's schemes, and what they give each of its issue types.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraProjectSchemes {
    /// The schemes.
    #[serde(flatten)]
    pub schemes: JiraProjectSchemeRefs,
    /// The project's issue types.
    pub issue_types: Vec<JiraIssueTypeSchemes>,
}

/// One workflow scheme of a listing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowSchemeSummary {
    /// Its numeric ID.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its description, when not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// The name of the workflow of every issue type not mapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_workflow: Option<String>,
    /// Issue type ID to workflow name.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub issue_type_mappings: BTreeMap<String, String>,
}

/// The site's workflow schemes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowSchemeList {
    /// Schemes returned.
    pub workflow_schemes: Vec<JiraWorkflowSchemeSummary>,
    /// Number of schemes returned.
    pub total: u32,
    /// Whether more schemes exist beyond the returned ones.
    pub has_more: bool,
}

/// One issue type a workflow scheme maps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowSchemeMapping {
    /// Issue type ID.
    pub issue_type_id: String,
    /// Issue type name, when the site lists the type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue_type: Option<String>,
    /// The workflow of its issues.
    pub workflow: JiraWorkflowRef,
}

/// One workflow scheme.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JiraWorkflowScheme {
    /// Its numeric ID.
    pub id: u64,
    /// Its name.
    pub name: String,
    /// Its description, when not empty.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// `GLOBAL` for company-managed projects, `PROJECT` for a team-managed
    /// project's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_type: Option<String>,
    /// The project a `PROJECT` scheme belongs to.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope_project_id: Option<String>,
    /// The version ID, which Jira asks for when the scheme is changed.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_id: Option<String>,
    /// The version number.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub version_number: Option<i64>,
    /// The workflow of every issue type not mapped.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_workflow: Option<JiraWorkflowRef>,
    /// The issue types mapped to a workflow of their own.
    pub mappings: Vec<JiraWorkflowSchemeMapping>,
}

/// One page of a `startAt` listing.
#[derive(Deserialize)]
pub(crate) struct PageWire<T> {
    #[serde(default = "Vec::new")]
    pub(crate) values: Vec<T>,
    #[serde(rename = "isLast", default)]
    is_last: Option<bool>,
    #[serde(default)]
    pub(crate) total: Option<u64>,
}

impl<T> PageWire<T> {
    /// Whether Jira has nothing after this page, `seen` items into the listing.
    pub(crate) fn is_final(&self, seen: u64) -> bool {
        self.values.is_empty()
            || match (self.is_last, self.total) {
                (Some(last), _) => last,
                (None, Some(total)) => seen >= total,
                (None, None) => true,
            }
    }
}

/// A scheme as most of these endpoints give one: the ID is a number from some
/// and a string from others.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SchemeWire {
    #[serde(default, deserialize_with = "string_or_number")]
    pub(crate) id: Option<String>,
    #[serde(default)]
    pub(crate) name: Option<String>,
}

impl SchemeWire {
    pub(crate) fn into_ref(self, what: &str) -> Result<JiraSchemeRef> {
        Ok(JiraSchemeRef {
            id: numeric_id(what, self.id.as_deref())?,
            name: self.name.filter(|n| !n.is_empty()),
        })
    }
}

#[derive(Deserialize)]
struct WorkflowSchemeAssociationsWire {
    #[serde(default)]
    values: Vec<WorkflowSchemeAssociationWire>,
}

#[derive(Deserialize)]
struct WorkflowSchemeAssociationWire {
    #[serde(rename = "workflowScheme")]
    workflow_scheme: WorkflowSchemeWire,
}

/// The `WorkflowScheme` of the v3 listing and project association, which name
/// workflows without IDs.
#[derive(Debug, Clone, Deserialize)]
struct WorkflowSchemeWire {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(rename = "defaultWorkflow", default)]
    default_workflow: Option<String>,
    #[serde(rename = "issueTypeMappings", default)]
    issue_type_mappings: Option<BTreeMap<String, String>>,
}

#[derive(Deserialize)]
struct IssueTypeSchemeProjectsWire {
    #[serde(rename = "issueTypeScheme")]
    scheme: SchemeWire,
}

#[derive(Deserialize)]
struct IssueTypeScreenSchemeProjectsWire {
    #[serde(rename = "issueTypeScreenScheme")]
    scheme: SchemeWire,
}

#[derive(Deserialize)]
pub(crate) struct ScreenSchemeItemWire {
    #[serde(
        rename = "issueTypeScreenSchemeId",
        default,
        deserialize_with = "string_or_number"
    )]
    pub(crate) issue_type_screen_scheme_id: Option<String>,
    #[serde(rename = "issueTypeId")]
    pub(crate) issue_type_id: String,
    #[serde(
        rename = "screenSchemeId",
        default,
        deserialize_with = "string_or_number"
    )]
    pub(crate) screen_scheme_id: Option<String>,
}

#[derive(Clone, Deserialize)]
pub(crate) struct ScreenSchemeWire {
    pub(crate) id: u64,
    #[serde(default)]
    pub(crate) name: Option<String>,
    #[serde(default)]
    pub(crate) description: Option<String>,
    #[serde(default)]
    pub(crate) screens: ScreenTypesWire,
}

/// The screens of a screen scheme. An operation with none of its own uses the
/// default.
#[derive(Default, Clone, Copy, Deserialize)]
pub(crate) struct ScreenTypesWire {
    #[serde(default)]
    pub(crate) default: Option<u64>,
    #[serde(default)]
    pub(crate) create: Option<u64>,
    #[serde(default)]
    pub(crate) edit: Option<u64>,
    #[serde(default)]
    pub(crate) view: Option<u64>,
}

#[derive(Deserialize)]
struct ProjectFieldSchemeWire {
    #[serde(rename = "projectId", default, deserialize_with = "string_or_number")]
    project_id: Option<String>,
    #[serde(rename = "schemeId", default, deserialize_with = "string_or_number")]
    scheme_id: Option<String>,
}

#[derive(Serialize)]
struct WorkflowSchemeReadRequestWire {
    #[serde(rename = "workflowSchemeIds")]
    workflow_scheme_ids: Vec<String>,
}

#[derive(Deserialize)]
struct WorkflowSchemeReadWire {
    #[serde(default, deserialize_with = "string_or_number")]
    id: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    scope: Option<ScopeWire>,
    #[serde(default)]
    version: Option<VersionWire>,
    #[serde(rename = "defaultWorkflow", default)]
    default_workflow: Option<WorkflowMetadataWire>,
    /// `None` when Jira left it out, which is not the same as empty to a
    /// write of the whole scheme.
    #[serde(rename = "workflowsForIssueTypes", default)]
    workflows_for_issue_types: Option<Vec<WorkflowForIssueTypesWire>>,
}

#[derive(Deserialize)]
struct ScopeWire {
    #[serde(rename = "type", default)]
    scope_type: Option<String>,
    #[serde(default)]
    project: Option<ScopeProjectWire>,
}

#[derive(Deserialize)]
struct ScopeProjectWire {
    #[serde(default)]
    id: Option<String>,
}

#[derive(Deserialize)]
struct VersionWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "versionNumber", default)]
    version_number: Option<i64>,
}

#[derive(Deserialize)]
struct WorkflowMetadataWire {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: String,
}

impl From<&WorkflowMetadataWire> for JiraWorkflowRef {
    fn from(wire: &WorkflowMetadataWire) -> Self {
        Self {
            id: wire.id.clone(),
            name: wire.name.clone(),
        }
    }
}

#[derive(Deserialize)]
struct WorkflowForIssueTypesWire {
    workflow: WorkflowMetadataWire,
    #[serde(rename = "issueTypeIds", default)]
    issue_type_ids: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct IssueTypeWire {
    id: String,
    #[serde(default)]
    name: String,
}

/// A project's schemes, with what reading them also told.
struct ProjectLookup {
    project: JiraProjectDetails,
    refs: JiraProjectSchemeRefs,
    /// The workflow scheme as the project association gave it.
    workflow_scheme: Option<WorkflowSchemeWire>,
}

/// Jira's numeric ID of `what`, which it sends as a number or as a string.
pub(crate) fn numeric_id(what: &str, id: Option<&str>) -> Result<u64> {
    let id = id.ok_or_else(|| anyhow!("Jira returned a {what} without an ID"))?;
    id.parse().with_context(|| {
        format!("Jira returned a {what} with the ID {id:?}, which is not a number")
    })
}

/// Whether Jira answered the request behind `error` with `wanted`.
fn answered(error: &anyhow::Error, wanted: u16) -> bool {
    matches!(
        error.downcast_ref::<AtlassianError>(),
        Some(AtlassianError::ApiRequestFailed { status, .. }) if *status == wanted
    )
}

/// Names the permission a refusal is for.
pub(crate) fn needs_administer_jira(error: anyhow::Error) -> anyhow::Error {
    if answered(&error, 403) {
        error.context("Reading Jira's schemes takes the Administer Jira global permission")
    } else {
        error
    }
}

/// Query pairs that repeat `name` for each of `ids`, a chunk at a time.
pub(crate) fn id_queries(name: &str, ids: &BTreeSet<u64>) -> Vec<String> {
    let ids: Vec<String> = ids.iter().map(|id| format!("{name}={id}")).collect();
    ids.chunks(IDS_PER_REQUEST).map(|c| c.join("&")).collect()
}

/// The workflow of `issue_type` in the scheme `read` in full.
fn workflow_from_read(read: &WorkflowSchemeReadWire, issue_type: &str) -> Option<JiraWorkflowRef> {
    read.workflows_for_issue_types
        .iter()
        .flatten()
        .find(|m| m.issue_type_ids.iter().flatten().any(|id| id == issue_type))
        .map(|m| &m.workflow)
        .or(read.default_workflow.as_ref())
        .map(JiraWorkflowRef::from)
}

/// The workflow of `issue_type` in a scheme that only names its workflows.
fn workflow_by_name(scheme: &WorkflowSchemeWire, issue_type: &str) -> Option<JiraWorkflowRef> {
    scheme
        .issue_type_mappings
        .as_ref()
        .and_then(|m| m.get(issue_type))
        .or(scheme.default_workflow.as_ref())
        .map(|name| JiraWorkflowRef {
            id: None,
            name: name.clone(),
        })
}

impl AtlassianClient {
    pub(crate) async fn get_scheme_json<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<T> {
        let url = format!("{}{path}", self.instance_url());
        let response = self.get_json(&url).await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira scheme response",
        )
        .await
    }

    /// Every item of the listing at `path`, whose query may already hold
    /// filters.
    pub(crate) async fn get_all_scheme_pages<T: serde::de::DeserializeOwned>(
        &self,
        path: &str,
    ) -> Result<Vec<T>> {
        let separator = if path.contains('?') { '&' } else { '?' };
        let mut items = Vec::new();
        loop {
            let seen = items.len() as u64;
            let page: PageWire<T> = self
                .get_scheme_json(&format!(
                    "{path}{separator}startAt={seen}&maxResults={PAGE_SIZE}"
                ))
                .await?;
            let last = page.is_final(seen + page.values.len() as u64);
            items.extend(page.values);
            if last {
                return Ok(items);
            }
        }
    }

    async fn read_workflow_scheme(&self, id: u64) -> Result<Option<WorkflowSchemeReadWire>> {
        let url = format!("{}/rest/api/3/workflowscheme/read", self.instance_url());
        let body = WorkflowSchemeReadRequestWire {
            workflow_scheme_ids: vec![id.to_string()],
        };
        let response = self.post_json(&url, &body).await?;
        // This endpoint answers 401, not 403, without the permission.
        let response = Self::ensure_success(response).await.map_err(|error| {
            if answered(&error, 401) {
                error.context(
                    "Jira answers 401 to a workflow scheme read without the Administer Jira \
                     global permission",
                )
            } else {
                needs_administer_jira(error)
            }
        })?;
        let schemes: Vec<WorkflowSchemeReadWire> =
            Self::parse_json(response, "Failed to parse Jira workflow scheme response").await?;
        let wanted = id.to_string();
        Ok(schemes
            .into_iter()
            .find(|s| s.id.as_deref() == Some(wanted.as_str())))
    }

    async fn lookup_project_schemes(&self, project: &str) -> Result<ProjectLookup> {
        self.require_jira_cloud("Reading a Jira project's schemes", ServerDcGap::CloudOnly)?;
        let project = project.trim();
        if project.is_empty() {
            bail!("Project key or ID must not be empty.");
        }
        let project = self.get_project(project).await?;
        let key = &project.key;
        if project.style.as_deref() == Some(TEAM_MANAGED) {
            bail!(
                "{key} is a team-managed project, which has no schemes to show: its issue types, \
                 fields, screens and workflows are set in the project itself. `jiraiya jira \
                 project read {key}` lists its issue types, and `jiraiya jira workflow show \
                 --project {key} --issue-type TYPE` shows a workflow."
            );
        }
        let id = numeric_id("project", Some(&project.id))?;
        let mut notes = Vec::new();

        // The calls that take Administer Jira come first: a 404 for the
        // notification scheme can then only mean there is none.
        let associations: WorkflowSchemeAssociationsWire = self
            .get_scheme_json(&format!(
                "/rest/api/3/workflowscheme/project?projectId={id}"
            ))
            .await
            .map_err(needs_administer_jira)?;
        let workflow_scheme = associations
            .values
            .into_iter()
            .next()
            .map(|a| a.workflow_scheme);
        let workflow_ref = workflow_scheme
            .as_ref()
            .map(|scheme| {
                anyhow::Ok(JiraProjectWorkflowScheme {
                    id: scheme
                        .id
                        .as_deref()
                        .map(|i| numeric_id("workflow scheme", Some(i)))
                        .transpose()?,
                    name: scheme
                        .name
                        .clone()
                        .filter(|n| !n.is_empty())
                        .unwrap_or_else(|| DEFAULT_WORKFLOW_SCHEME.to_string()),
                })
            })
            .transpose()?;
        if workflow_ref.is_none() {
            notes.push("Jira reported no workflow scheme for this project.".to_string());
        }

        let issue_type_scheme = self
            .get_all_scheme_pages::<IssueTypeSchemeProjectsWire>(&format!(
                "/rest/api/3/issuetypescheme/project?projectId={id}"
            ))
            .await
            .map_err(needs_administer_jira)?
            .into_iter()
            .next()
            .map(|p| p.scheme.into_ref("issue type scheme"))
            .transpose()?;
        if issue_type_scheme.is_none() {
            notes.push("Jira reported no issue type scheme for this project.".to_string());
        }

        let issue_type_screen_scheme = self
            .get_all_scheme_pages::<IssueTypeScreenSchemeProjectsWire>(&format!(
                "/rest/api/3/issuetypescreenscheme/project?projectId={id}"
            ))
            .await
            .map_err(needs_administer_jira)?
            .into_iter()
            .next()
            .map(|p| p.scheme.into_ref("issue type screen scheme"))
            .transpose()?;
        if issue_type_screen_scheme.is_none() {
            notes.push("Jira reported no issue type screen scheme for this project.".to_string());
        }

        let field_scheme = self.project_field_scheme(id, &mut notes).await?;

        let segment = crate::atlassian::request_url::path_segment("project key", key)?;
        let permission_scheme: SchemeWire = self
            .get_scheme_json(&format!("/rest/api/3/project/{segment}/permissionscheme"))
            .await?;
        let permission_scheme = Some(permission_scheme.into_ref("permission scheme")?);

        let notification_scheme = self
            .optional_project_scheme(
                &segment,
                "notificationscheme",
                "notification scheme",
                &mut notes,
            )
            .await?;
        let issue_security_scheme = self
            .optional_project_scheme(
                &segment,
                "issuesecuritylevelscheme",
                "issue security scheme",
                &mut notes,
            )
            .await?;

        let refs = JiraProjectSchemeRefs {
            project_id: project.id.clone(),
            project_key: project.key.clone(),
            project_name: project.name.clone(),
            workflow_scheme: workflow_ref,
            issue_type_scheme,
            issue_type_screen_scheme,
            field_scheme,
            permission_scheme,
            notification_scheme,
            issue_security_scheme,
            notes,
        };
        Ok(ProjectLookup {
            project,
            refs,
            workflow_scheme,
        })
    }

    /// A scheme a project may have none of, read from
    /// `/rest/api/3/project/{segment}/{resource}`. Jira answers 404 when there
    /// is none, which a note then says; any other failure is an error.
    async fn optional_project_scheme(
        &self,
        segment: &str,
        resource: &str,
        what: &str,
        notes: &mut Vec<String>,
    ) -> Result<Option<JiraSchemeRef>> {
        let url = format!(
            "{}/rest/api/3/project/{segment}/{resource}",
            self.instance_url()
        );
        let response = self.get_json(&url).await?;
        if response.status() == StatusCode::NOT_FOUND {
            notes.push(format!("The project has no {what}."));
            return Ok(None);
        }
        let scheme: SchemeWire = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse Jira project scheme response",
        )
        .await?;
        scheme.into_ref(what).map(Some)
    }

    /// The field scheme of project `id`. Jira answers 404 where a site does
    /// not serve field schemes, which a note then says.
    async fn project_field_scheme(
        &self,
        id: u64,
        notes: &mut Vec<String>,
    ) -> Result<Option<JiraSchemeRef>> {
        let projects: Vec<ProjectFieldSchemeWire> = match self
            .get_all_scheme_pages(&format!(
                "/rest/api/3/config/fieldschemes/projects?projectId={id}"
            ))
            .await
        {
            Ok(projects) => projects,
            Err(error)
                if matches!(
                    error.downcast_ref::<AtlassianError>(),
                    Some(AtlassianError::ApiRequestFailed { status: 404, .. })
                ) =>
            {
                notes.push(FIELD_SCHEMES_UNSERVED.to_string());
                return Ok(None);
            }
            Err(error) => return Err(needs_administer_jira(error)),
        };
        let wanted = id.to_string();
        let Some(scheme_id) = projects
            .into_iter()
            .find(|p| p.project_id.as_deref() == Some(wanted.as_str()))
            .and_then(|p| p.scheme_id)
        else {
            notes.push("Jira reported no field scheme for this project.".to_string());
            return Ok(None);
        };
        let scheme_id = numeric_id("field scheme", Some(&scheme_id))?;
        let scheme: SchemeWire = self
            .get_scheme_json(&format!("/rest/api/3/config/fieldschemes/{scheme_id}"))
            .await
            .map_err(needs_administer_jira)?;
        Ok(Some(JiraSchemeRef {
            id: scheme_id,
            name: scheme.name.filter(|n| !n.is_empty()),
        }))
    }

    /// The schemes the company-managed project `project` (key or ID) uses,
    /// by ID and name. A team-managed project is refused.
    pub async fn get_jira_project_scheme_refs(
        &self,
        project: &str,
    ) -> Result<JiraProjectSchemeRefs> {
        Ok(self.lookup_project_schemes(project).await?.refs)
    }

    /// [`Self::get_jira_project_scheme_refs`], with the project's type key,
    /// for a new project that is to share those schemes.
    pub(crate) async fn get_jira_sharing_source(
        &self,
        project: &str,
    ) -> Result<(Option<String>, JiraProjectSchemeRefs)> {
        let found = self.lookup_project_schemes(project).await?;
        Ok((found.project.project_type, found.refs))
    }

    /// [`Self::get_jira_project_scheme_refs`], with the workflow and the
    /// create, edit and view screens of each of the project's issue types.
    pub async fn get_jira_project_schemes(&self, project: &str) -> Result<JiraProjectSchemes> {
        let ProjectLookup {
            project,
            mut refs,
            workflow_scheme,
        } = self.lookup_project_schemes(project).await?;

        let mut read = None;
        if let Some(id) = refs.workflow_scheme.as_ref().and_then(|s| s.id) {
            read = self.read_workflow_scheme(id).await?;
            if read.is_none() {
                refs.notes.push(format!(
                    "Jira did not return workflow scheme {id} when asked for its workflows, so \
                     they are named without IDs."
                ));
            }
        }

        // Issue type ID (or `default`) to screen scheme ID.
        let mut screen_scheme_of: HashMap<String, u64> = HashMap::new();
        if let Some(scheme) = &refs.issue_type_screen_scheme {
            let items: Vec<ScreenSchemeItemWire> = self
                .get_all_scheme_pages(&format!(
                    "/rest/api/3/issuetypescreenscheme/mapping?issueTypeScreenSchemeId={}",
                    scheme.id
                ))
                .await?;
            for item in items {
                screen_scheme_of.insert(
                    item.issue_type_id,
                    numeric_id("screen scheme", item.screen_scheme_id.as_deref())?,
                );
            }
        }
        let screen_scheme_for = |issue_type: &str| {
            screen_scheme_of
                .get(issue_type)
                .or_else(|| screen_scheme_of.get("default"))
                .copied()
        };

        if refs.issue_type_screen_scheme.is_some() {
            let unmapped: Vec<&str> = project
                .issue_types
                .iter()
                .filter(|t| screen_scheme_for(&t.id).is_none())
                .map(|t| t.name.as_str())
                .collect();
            if !unmapped.is_empty() {
                refs.notes.push(format!(
                    "The issue type screen scheme maps no screen scheme to {}, and has no \
                     default, so no screens are shown there.",
                    unmapped.join(", ")
                ));
            }
        }

        let wanted: BTreeSet<u64> = project
            .issue_types
            .iter()
            .filter_map(|t| screen_scheme_for(&t.id))
            .collect();
        let mut screen_schemes: HashMap<u64, ScreenSchemeWire> = HashMap::new();
        for query in id_queries("id", &wanted) {
            let found: Vec<ScreenSchemeWire> = self
                .get_all_scheme_pages(&format!("/rest/api/3/screenscheme?{query}"))
                .await?;
            screen_schemes.extend(found.into_iter().map(|s| (s.id, s)));
        }
        for id in wanted.iter().filter(|id| !screen_schemes.contains_key(id)) {
            refs.notes.push(format!(
                "Jira did not return screen scheme {id}, so its screens are not shown."
            ));
        }

        let wanted: BTreeSet<u64> = screen_schemes
            .values()
            .flat_map(|s| {
                let t = s.screens;
                [t.default, t.create, t.edit, t.view]
            })
            .flatten()
            .collect();
        let mut screen_names: HashMap<u64, String> = HashMap::new();
        for query in id_queries("id", &wanted) {
            let found: Vec<SchemeWire> = self
                .get_all_scheme_pages(&format!("/rest/api/3/screens?{query}"))
                .await?;
            for screen in found {
                let screen = screen.into_ref("screen")?;
                if let Some(name) = screen.name {
                    screen_names.insert(screen.id, name);
                }
            }
        }
        let screen = |id: Option<u64>| {
            id.map(|id| JiraSchemeRef {
                id,
                name: screen_names.get(&id).cloned(),
            })
        };

        let issue_types = project
            .issue_types
            .into_iter()
            .map(|issue_type| {
                let workflow = match &read {
                    Some(read) => workflow_from_read(read, &issue_type.id),
                    None => workflow_scheme
                        .as_ref()
                        .and_then(|s| workflow_by_name(s, &issue_type.id)),
                };
                let scheme_id = screen_scheme_for(&issue_type.id);
                let scheme = scheme_id.and_then(|id| screen_schemes.get(&id));
                let screens = scheme.map(|s| s.screens).unwrap_or_default();
                JiraIssueTypeSchemes {
                    workflow,
                    screen_scheme: scheme_id.map(|id| JiraSchemeRef {
                        id,
                        name: scheme.and_then(|s| s.name.clone()),
                    }),
                    create_screen: screen(screens.create.or(screens.default)),
                    edit_screen: screen(screens.edit.or(screens.default)),
                    view_screen: screen(screens.view.or(screens.default)),
                    id: issue_type.id,
                    name: issue_type.name,
                    subtask: issue_type.subtask,
                }
            })
            .collect();

        Ok(JiraProjectSchemes {
            schemes: refs,
            issue_types,
        })
    }

    /// Lists the workflow schemes of company-managed projects, up to `limit`
    /// (`0` for all).
    pub async fn list_jira_workflow_schemes(&self, limit: u32) -> Result<JiraWorkflowSchemeList> {
        self.require_jira_cloud("Listing Jira workflow schemes", ServerDcGap::CloudOnly)?;

        let wanted = if limit == 0 {
            usize::MAX
        } else {
            limit as usize
        };
        let mut schemes = Vec::new();
        let mut has_more = false;
        loop {
            let seen = schemes.len();
            let size = ((wanted - seen) as u64).min(PAGE_SIZE);
            let page: PageWire<WorkflowSchemeWire> = self
                .get_scheme_json(&format!(
                    "/rest/api/3/workflowscheme?startAt={seen}&maxResults={size}"
                ))
                .await
                .map_err(needs_administer_jira)?;
            let last = page.is_final((seen + page.values.len()) as u64);
            for scheme in page.values {
                schemes.push(JiraWorkflowSchemeSummary {
                    id: numeric_id("workflow scheme", scheme.id.as_deref())?,
                    name: scheme.name.unwrap_or_default(),
                    description: scheme.description.filter(|d| !d.trim().is_empty()),
                    default_workflow: scheme.default_workflow,
                    issue_type_mappings: scheme.issue_type_mappings.unwrap_or_default(),
                });
            }
            if schemes.len() >= wanted {
                has_more = !last || schemes.len() > wanted;
                schemes.truncate(wanted);
                break;
            }
            if last {
                break;
            }
        }
        Ok(JiraWorkflowSchemeList {
            total: schemes.len() as u32,
            workflow_schemes: schemes,
            has_more,
        })
    }

    /// Reads workflow scheme `id`, naming the issue types it maps.
    pub async fn get_jira_workflow_scheme(&self, id: u64) -> Result<JiraWorkflowScheme> {
        Ok(self.read_jira_workflow_scheme(id).await?.0)
    }

    /// [`Self::get_jira_workflow_scheme`], and whether Jira gave every mapping
    /// with its issue types, which a write of the whole scheme needs.
    pub(crate) async fn read_jira_workflow_scheme(
        &self,
        id: u64,
    ) -> Result<(JiraWorkflowScheme, bool)> {
        self.require_jira_cloud("Reading a Jira workflow scheme", ServerDcGap::CloudOnly)?;

        let Some(read) = self.read_workflow_scheme(id).await? else {
            bail!("Workflow scheme {id} was not found.");
        };

        let mappings_read = read
            .workflows_for_issue_types
            .as_ref()
            .is_some_and(|all| all.iter().all(|m| m.issue_type_ids.is_some()));
        let read_mappings = read.workflows_for_issue_types.unwrap_or_default();
        let names: HashMap<String, String> = if read_mappings.is_empty() {
            HashMap::new()
        } else {
            let types: Vec<IssueTypeWire> = self.get_scheme_json("/rest/api/3/issuetype").await?;
            types.into_iter().map(|t| (t.id, t.name)).collect()
        };
        let mappings = read_mappings
            .iter()
            .flat_map(|m| {
                m.issue_type_ids
                    .iter()
                    .flatten()
                    .map(|issue_type_id| JiraWorkflowSchemeMapping {
                        issue_type_id: issue_type_id.clone(),
                        issue_type: names.get(issue_type_id).cloned(),
                        workflow: JiraWorkflowRef::from(&m.workflow),
                    })
            })
            .collect();

        let (scope_type, scope_project_id) = read.scope.map_or((None, None), |s| {
            (s.scope_type, s.project.and_then(|p| p.id))
        });
        let (version_id, version_number) = read
            .version
            .map_or((None, None), |v| (v.id, v.version_number));
        let scheme = JiraWorkflowScheme {
            id,
            name: read.name,
            description: read.description.filter(|d| !d.trim().is_empty()),
            scope_type,
            scope_project_id,
            version_id,
            version_number,
            default_workflow: read.default_workflow.as_ref().map(JiraWorkflowRef::from),
            mappings,
        };
        Ok((scheme, mappings_read))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@example.com", "tok").unwrap()
    }

    fn ok(body: &Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    fn page(values: Value) -> Value {
        json!({ "startAt": 0, "isLast": true, "values": values })
    }

    pub(crate) async fn mount_get(server: &MockServer, at: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    /// The project `PROJ` (10001), with the types Bug (1) and Task (3).
    pub(crate) async fn mount_project(server: &MockServer, style: &str) {
        mount_get(
            server,
            "/rest/api/3/project/PROJ",
            ok(&json!({
                "id": "10001", "key": "PROJ", "name": "Project", "style": style,
                "projectTypeKey": "software",
                "issueTypes": [
                    { "id": "1", "name": "Bug", "subtask": false },
                    { "id": "3", "name": "Task", "subtask": false }
                ]
            })),
        )
        .await;
    }

    async fn mount_workflow_association(server: &MockServer, scheme: Value) {
        mount_get(
            server,
            "/rest/api/3/workflowscheme/project",
            ok(&json!({ "values": [{ "projectIds": ["10001"], "workflowScheme": scheme }] })),
        )
        .await;
    }

    async fn mount_scheme_read(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflowscheme/read"))
            .and(body_json(json!({ "workflowSchemeIds": ["500"] })))
            .respond_with(ok(&json!([{
                "id": "500", "name": "PROJ workflows", "description": "Both",
                "scope": { "type": "GLOBAL" },
                "version": { "id": "v-1", "versionNumber": 2 },
                "defaultWorkflow": { "id": "wf-d", "name": "Default flow" },
                "workflowsForIssueTypes": [
                    { "workflow": { "id": "wf-b", "name": "Bug flow" }, "issueTypeIds": ["1", "99"] }
                ]
            }])))
            .mount(server)
            .await;
    }

    async fn mount_type_and_screen_schemes(server: &MockServer) {
        mount_get(
            server,
            "/rest/api/3/issuetypescheme/project",
            ok(&page(json!([{
                "issueTypeScheme": { "id": "600", "name": "PROJ types" },
                "projectIds": ["10001"]
            }]))),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/issuetypescreenscheme/project",
            ok(&page(json!([{
                "issueTypeScreenScheme": { "id": "700", "name": "PROJ screens" },
                "projectIds": ["10001"]
            }]))),
        )
        .await;
    }

    async fn mount_permission_and_notification(server: &MockServer) {
        mount_get(
            server,
            "/rest/api/3/project/PROJ/permissionscheme",
            ok(&json!({ "id": 900, "name": "Permissions" })),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/project/PROJ/notificationscheme",
            ok(&json!({ "id": 901, "name": "Notifications" })),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/project/PROJ/issuesecuritylevelscheme",
            ok(&json!({ "id": 902, "name": "Security", "levels": [] })),
        )
        .await;
    }

    /// Every request behind the seven schemes of `PROJ`.
    pub(crate) async fn mount_schemes(server: &MockServer) {
        mount_project(server, "classic").await;
        mount_workflow_association(
            server,
            json!({
                "id": 500, "name": "PROJ workflows",
                "defaultWorkflow": "Default flow",
                "issueTypeMappings": { "1": "Bug flow" }
            }),
        )
        .await;
        mount_type_and_screen_schemes(server).await;
        mount_get(
            server,
            "/rest/api/3/config/fieldschemes/projects",
            ok(&page(json!([{ "projectId": 10001, "schemeId": 800 }]))),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/config/fieldschemes/800",
            ok(&json!({ "id": "800", "name": "Fields" })),
        )
        .await;
        mount_permission_and_notification(server).await;
    }

    /// [`mount_schemes`] and what resolves each issue type.
    pub(crate) async fn mount_resolution(server: &MockServer) {
        mount_schemes(server).await;
        mount_scheme_read(server).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/mapping"))
            .and(query_param("issueTypeScreenSchemeId", "700"))
            .respond_with(ok(&page(json!([
                { "issueTypeScreenSchemeId": "700", "issueTypeId": "default", "screenSchemeId": "10" },
                { "issueTypeScreenSchemeId": "700", "issueTypeId": "1", "screenSchemeId": "11" }
            ]))))
            .mount(server)
            .await;
        mount_get(
            server,
            "/rest/api/3/screenscheme",
            ok(&page(json!([
                { "id": 10, "name": "Plain", "screens": { "default": 20 } },
                { "id": 11, "name": "Bugs", "screens": { "default": 20, "create": 21, "view": 22 } }
            ]))),
        )
        .await;
        mount_get(
            server,
            "/rest/api/3/screens",
            ok(&page(json!([
                { "id": 20, "name": "All fields" },
                { "id": 21, "name": "New bug" }
            ]))),
        )
        .await;
    }

    fn scheme(id: u64, name: &str) -> Option<JiraSchemeRef> {
        Some(JiraSchemeRef {
            id,
            name: Some(name.to_string()),
        })
    }

    fn flow(id: Option<&str>, name: &str) -> Option<JiraWorkflowRef> {
        Some(JiraWorkflowRef {
            id: id.map(str::to_string),
            name: name.to_string(),
        })
    }

    #[tokio::test]
    async fn the_scheme_refs_give_every_id_without_resolving_issue_types() {
        let server = MockServer::start().await;
        mount_schemes(&server).await;

        let refs = client(&server)
            .get_jira_project_scheme_refs(" PROJ ")
            .await
            .unwrap();

        assert_eq!(refs.project_id, "10001");
        assert_eq!(
            refs.workflow_scheme,
            Some(JiraProjectWorkflowScheme {
                id: Some(500),
                name: "PROJ workflows".to_string()
            })
        );
        assert_eq!(refs.issue_type_scheme, scheme(600, "PROJ types"));
        assert_eq!(refs.issue_type_screen_scheme, scheme(700, "PROJ screens"));
        assert_eq!(refs.field_scheme, scheme(800, "Fields"));
        assert_eq!(refs.permission_scheme, scheme(900, "Permissions"));
        assert_eq!(refs.notification_scheme, scheme(901, "Notifications"));
        assert_eq!(refs.issue_security_scheme, scheme(902, "Security"));
        assert!(refs.notes.is_empty(), "{:?}", refs.notes);
        let sent = server.received_requests().await.unwrap();
        assert!(sent.iter().all(|r| r.method.as_str() == "GET"), "{sent:?}");
    }

    #[tokio::test]
    async fn each_issue_type_is_resolved_to_its_workflow_and_screens() {
        let server = MockServer::start().await;
        mount_resolution(&server).await;

        let schemes = client(&server)
            .get_jira_project_schemes("PROJ")
            .await
            .unwrap();

        let [bug, task] = schemes.issue_types.as_slice() else {
            panic!("{:?}", schemes.issue_types);
        };
        assert_eq!(bug.workflow, flow(Some("wf-b"), "Bug flow"));
        assert_eq!(bug.screen_scheme, scheme(11, "Bugs"));
        assert_eq!(bug.create_screen, scheme(21, "New bug"));
        // No edit screen of its own: the default.
        assert_eq!(bug.edit_screen, scheme(20, "All fields"));
        // A screen Jira did not name keeps its ID.
        assert_eq!(bug.view_screen, Some(JiraSchemeRef { id: 22, name: None }));
        // Task is mapped by neither scheme.
        assert_eq!(task.workflow, flow(Some("wf-d"), "Default flow"));
        assert_eq!(task.screen_scheme, scheme(10, "Plain"));
        assert_eq!(task.create_screen, scheme(20, "All fields"));
        assert_eq!(task.view_screen, scheme(20, "All fields"));
    }

    #[tokio::test]
    async fn the_default_workflow_scheme_has_no_id_and_gives_names() {
        let server = MockServer::start().await;
        mount_project(&server, "classic").await;
        mount_workflow_association(
            &server,
            json!({ "defaultWorkflow": "jira", "issueTypeMappings": { "1": "Bug flow" } }),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/issuetypescheme/project",
            ok(&page(json!([]))),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/issuetypescreenscheme/project",
            ok(&page(json!([]))),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/config/fieldschemes/projects",
            ResponseTemplate::new(404),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ/permissionscheme",
            ok(&json!({ "id": 900, "name": "Permissions" })),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/project/PROJ/notificationscheme",
            ResponseTemplate::new(404),
        )
        .await;

        let schemes = client(&server)
            .get_jira_project_schemes("PROJ")
            .await
            .unwrap();

        assert_eq!(
            schemes.schemes.workflow_scheme,
            Some(JiraProjectWorkflowScheme {
                id: None,
                name: "Default Workflow Scheme".to_string()
            })
        );
        assert_eq!(schemes.issue_types[0].workflow, flow(None, "Bug flow"));
        assert_eq!(schemes.issue_types[1].workflow, flow(None, "jira"));
        assert_eq!(schemes.issue_types[1].create_screen, None);
        assert_eq!(schemes.schemes.field_scheme, None);
        assert_eq!(schemes.schemes.notification_scheme, None);
        assert_eq!(schemes.schemes.issue_security_scheme, None);
        let notes = schemes.schemes.notes.join("\n");
        for said in [
            "no issue type scheme",
            "no issue type screen scheme",
            "does not serve field schemes",
            "no notification scheme",
            "no issue security scheme",
        ] {
            assert!(notes.contains(said), "{said}: {notes}");
        }
    }

    #[tokio::test]
    async fn what_jira_does_not_report_is_noted() {
        let server = MockServer::start().await;
        mount_project(&server, "classic").await;
        mount_get(
            &server,
            "/rest/api/3/workflowscheme/project",
            ok(&json!({ "values": [] })),
        )
        .await;
        mount_type_and_screen_schemes(&server).await;
        mount_get(
            &server,
            "/rest/api/3/config/fieldschemes/projects",
            ok(&page(json!([]))),
        )
        .await;
        mount_permission_and_notification(&server).await;

        let refs = client(&server)
            .get_jira_project_scheme_refs("PROJ")
            .await
            .unwrap();

        assert_eq!(refs.workflow_scheme, None);
        assert_eq!(refs.field_scheme, None);
        let notes = refs.notes.join("\n");
        assert!(notes.contains("no workflow scheme"), "{notes}");
        assert!(notes.contains("no field scheme"), "{notes}");
    }

    #[tokio::test]
    async fn a_team_managed_project_is_refused_after_one_read() {
        let server = MockServer::start().await;
        mount_project(&server, "next-gen").await;

        let said = client(&server)
            .get_jira_project_schemes("PROJ")
            .await
            .unwrap_err()
            .to_string();

        assert!(said.starts_with("PROJ is a team-managed project"), "{said}");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn a_refusal_names_the_permission() {
        let server = MockServer::start().await;
        mount_project(&server, "classic").await;
        mount_get(
            &server,
            "/rest/api/3/workflowscheme/project",
            ResponseTemplate::new(403),
        )
        .await;
        mount_get(
            &server,
            "/rest/api/3/workflowscheme",
            ResponseTemplate::new(403),
        )
        .await;
        let client = client(&server);

        for error in [
            client.get_jira_project_schemes("PROJ").await.unwrap_err(),
            client.list_jira_workflow_schemes(0).await.unwrap_err(),
        ] {
            let said = format!("{error:#}");
            assert!(said.contains("Administer Jira"), "{said}");
        }
    }

    #[tokio::test]
    async fn a_failed_field_scheme_read_is_not_taken_for_none() {
        let server = MockServer::start().await;
        mount_project(&server, "classic").await;
        mount_workflow_association(&server, json!({ "id": 500, "name": "W" })).await;
        mount_type_and_screen_schemes(&server).await;
        mount_get(
            &server,
            "/rest/api/3/config/fieldschemes/projects",
            ResponseTemplate::new(400),
        )
        .await;

        let said = client(&server)
            .get_jira_project_scheme_refs("PROJ")
            .await
            .unwrap_err()
            .to_string();

        assert!(said.contains("400"), "{said}");
    }

    #[tokio::test]
    async fn a_server_login_sends_nothing() {
        let server = MockServer::start().await;
        let client = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();

        assert!(client.get_jira_project_schemes("PROJ").await.is_err());
        assert!(client.get_jira_project_scheme_refs("PROJ").await.is_err());
        assert!(client.list_jira_workflow_schemes(0).await.is_err());
        assert!(client.get_jira_workflow_scheme(1).await.is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_blank_project_sends_nothing() {
        let server = MockServer::start().await;
        assert!(client(&server)
            .get_jira_project_schemes("  ")
            .await
            .is_err());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_workflow_scheme_jira_does_not_return_is_noted() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/workflowscheme/read"))
            .respond_with(ok(&json!([])))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_resolution(&server).await;

        let schemes = client(&server)
            .get_jira_project_schemes("PROJ")
            .await
            .unwrap();

        assert_eq!(schemes.issue_types[0].workflow, flow(None, "Bug flow"));
        assert_eq!(schemes.issue_types[1].workflow, flow(None, "Default flow"));
        let notes = schemes.schemes.notes.join("\n");
        assert!(
            notes.contains("did not return workflow scheme 500"),
            "{notes}"
        );
    }

    #[tokio::test]
    async fn screens_that_cannot_be_resolved_are_noted() {
        let server = MockServer::start().await;
        // No default, and only Bug is mapped, to a scheme Jira leaves out.
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issuetypescreenscheme/mapping"))
            .respond_with(ok(&page(json!([
                { "issueTypeScreenSchemeId": "700", "issueTypeId": "1", "screenSchemeId": "11" }
            ]))))
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/screenscheme"))
            .respond_with(ok(&page(json!([]))))
            .with_priority(1)
            .mount(&server)
            .await;
        mount_resolution(&server).await;

        let schemes = client(&server)
            .get_jira_project_schemes("PROJ")
            .await
            .unwrap();

        let [bug, task] = schemes.issue_types.as_slice() else {
            panic!("{:?}", schemes.issue_types);
        };
        assert_eq!(
            bug.screen_scheme,
            Some(JiraSchemeRef { id: 11, name: None })
        );
        assert_eq!(bug.create_screen, None);
        assert_eq!(task.screen_scheme, None);
        let notes = schemes.schemes.notes.join("\n");
        assert!(notes.contains("did not return screen scheme 11"), "{notes}");
        assert!(notes.contains("no screen scheme to Task,"), "{notes}");
    }

    #[tokio::test]
    async fn a_refused_scheme_read_names_the_permission() {
        for status in [401, 403] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .mount(&server)
                .await;

            let error = client(&server)
                .get_jira_workflow_scheme(7)
                .await
                .unwrap_err();

            let said = format!("{error:#}");
            assert!(said.contains("Administer Jira"), "{said}");
            assert!(said.contains(&status.to_string()), "{said}");
        }
    }

    fn listed(id: u64) -> Value {
        json!({ "id": id, "name": format!("Scheme {id}"), "description": "" })
    }

    async fn mount_listing_page(server: &MockServer, start: &str, ids: &[u64], is_last: bool) {
        let values: Vec<Value> = ids.iter().map(|&id| listed(id)).collect();
        Mock::given(method("GET"))
            .and(path("/rest/api/3/workflowscheme"))
            .and(query_param("startAt", start))
            .respond_with(ok(&json!({ "isLast": is_last, "values": values })))
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn the_listing_follows_pages_and_reports_a_cut() {
        let server = MockServer::start().await;
        mount_listing_page(&server, "0", &[1, 2], false).await;
        mount_listing_page(&server, "2", &[3], true).await;
        let client = client(&server);

        let all = client.list_jira_workflow_schemes(0).await.unwrap();
        assert_eq!((all.total, all.has_more), (3, false));
        assert_eq!(all.workflow_schemes[2].name, "Scheme 3");
        assert_eq!(all.workflow_schemes[0].description, None);

        // A limit that a page fills, or overfills, says there is more.
        for limit in [1, 2] {
            let cut = client.list_jira_workflow_schemes(limit).await.unwrap();
            assert_eq!((cut.total, cut.has_more), (limit, true));
        }
        let exact = client.list_jira_workflow_schemes(3).await.unwrap();
        assert_eq!((exact.total, exact.has_more), (3, false));
    }

    #[tokio::test]
    async fn a_scheme_names_the_issue_types_it_maps() {
        let server = MockServer::start().await;
        mount_scheme_read(&server).await;
        mount_get(
            &server,
            "/rest/api/3/issuetype",
            ok(&json!([{ "id": "1", "name": "Bug" }])),
        )
        .await;

        let scheme = client(&server).get_jira_workflow_scheme(500).await.unwrap();

        assert_eq!(scheme.version_id.as_deref(), Some("v-1"));
        assert_eq!(scheme.version_number, Some(2));
        assert_eq!(scheme.scope_type.as_deref(), Some("GLOBAL"));
        assert_eq!(scheme.default_workflow, flow(Some("wf-d"), "Default flow"));
        let named: Vec<_> = scheme
            .mappings
            .iter()
            .map(|m| (m.issue_type_id.as_str(), m.issue_type.as_deref()))
            .collect();
        assert_eq!(named, [("1", Some("Bug")), ("99", None)]);
    }

    #[tokio::test]
    async fn an_unknown_scheme_is_not_found() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ok(&json!([])))
            .mount(&server)
            .await;

        let said = client(&server)
            .get_jira_workflow_scheme(7)
            .await
            .unwrap_err()
            .to_string();

        assert_eq!(said, "Workflow scheme 7 was not found.");
    }

    #[test]
    fn an_id_that_is_missing_or_not_a_number_is_an_error() {
        assert!(numeric_id("screen", None).is_err());
        assert!(numeric_id("screen", Some("abc")).is_err());
        assert_eq!(numeric_id("screen", Some("12")).unwrap(), 12);
    }

    #[test]
    fn many_ids_are_asked_for_a_chunk_at_a_time() {
        let ids: BTreeSet<u64> = (1..=51).collect();
        let queries = id_queries("id", &ids);
        assert_eq!(queries.len(), 2);
        assert!(queries[0].starts_with("id=1&id=2&"));
        assert_eq!(queries[1], "id=51");
        assert!(id_queries("id", &BTreeSet::new()).is_empty());
    }

    #[test]
    fn a_page_without_is_last_is_judged_by_the_total() {
        let page = |is_last, total| PageWire {
            values: vec![()],
            is_last,
            total,
        };
        assert!(!page(None, Some(5)).is_final(1));
        assert!(page(None, Some(1)).is_final(1));
        assert!(page(None, None).is_final(1));
    }
}
