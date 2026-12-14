//! MCP tool handlers that manage JIRA Cloud projects: creating, updating,
//! deleting, archiving and restoring one. The tools that read projects are in
//! [`super::jira_tools`].
//!
//! Each tool builds a client with `create_client` and delegates to a `*_yaml`
//! helper, which takes the client directly so tests can point it at a
//! `wiremock` server.

use anyhow::{bail, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::dry_run::{dry_run_checked_yaml, dry_run_outcome_yaml};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::write_result;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_project::{
    JiraCreatedProject, JiraNewProject, JiraNewProjectSchemes, JiraProjectAssigneeType,
    JiraProjectEdit, JiraProjectType, ProjectState, SHARING_IS_NOT_COPYING,
};
use crate::cli::atlassian::helpers::create_client;

/// The kind of project to create.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ProjectType {
    /// A business project.
    Business,
    /// A software project.
    Software,
    /// A Jira Service Management project.
    ServiceDesk,
    /// A Jira Customer Service Management project.
    CustomerService,
}

impl From<ProjectType> for JiraProjectType {
    fn from(value: ProjectType) -> Self {
        match value {
            ProjectType::Business => Self::Business,
            ProjectType::Software => Self::Software,
            ProjectType::ServiceDesk => Self::ServiceDesk,
            ProjectType::CustomerService => Self::CustomerService,
        }
    }
}

/// Whom a project's new issues are assigned to by default.
#[derive(Debug, Clone, Copy, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum ProjectAssigneeType {
    /// The project's lead.
    ProjectLead,
    /// Nobody.
    Unassigned,
}

impl From<ProjectAssigneeType> for JiraProjectAssigneeType {
    fn from(value: ProjectAssigneeType) -> Self {
        match value {
            ProjectAssigneeType::ProjectLead => Self::ProjectLead,
            ProjectAssigneeType::Unassigned => Self::Unassigned,
        }
    }
}

/// Parameters for the `jira_project_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectCreateParams {
    /// Key of the new project, 2 to 10 characters: an uppercase letter, then
    /// uppercase letters or digits.
    pub key: String,
    /// Name of the new project.
    pub name: String,
    /// Project type. May be left out when `template` or `shared_with` is
    /// given.
    #[serde(default)]
    pub project_type: Option<ProjectType>,
    /// Template key, such as
    /// `com.pyxis.greenhopper.jira:gh-simplified-agility-scrum`. Without one,
    /// Jira picks the default of the type.
    #[serde(default)]
    pub template: Option<String>,
    /// Project lead: an account ID or `me`, the default.
    #[serde(default)]
    pub lead: Option<String>,
    /// Project description.
    #[serde(default)]
    pub description: Option<String>,
    /// Link to information about the project.
    #[serde(default)]
    pub url: Option<String>,
    /// Whom new issues are assigned by default.
    #[serde(default)]
    pub assignee_type: Option<ProjectAssigneeType>,
    /// Use the schemes of this company-managed project (key or ID), so that
    /// the two share its workflows, screens and permissions: nothing is
    /// copied. A scheme given beside it wins.
    #[serde(default)]
    pub shared_with: Option<String>,
    /// Existing workflow scheme to use, by ID. Not with `template`.
    #[serde(default)]
    pub workflow_scheme: Option<u64>,
    /// Existing issue type scheme to use, by ID. Not with `template`.
    #[serde(default)]
    pub issue_type_scheme: Option<u64>,
    /// Existing issue type screen scheme to use, by ID. Not with `template`.
    #[serde(default)]
    pub issue_type_screen_scheme: Option<u64>,
    /// Existing field scheme to use, by ID. Not with `template`.
    #[serde(default)]
    pub field_scheme: Option<u64>,
    /// Existing permission scheme to use, by ID.
    #[serde(default)]
    pub permission_scheme: Option<u64>,
    /// Existing notification scheme to use, by ID.
    #[serde(default)]
    pub notification_scheme: Option<u64>,
    /// Existing issue security scheme to use, by ID.
    #[serde(default)]
    pub issue_security_scheme: Option<u64>,
    /// Check the key and name, and return the request that would be sent
    /// without creating the project. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_project_update` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectUpdateParams {
    /// Project key or ID (e.g. `PROJ`).
    pub project: String,
    /// New project name. Omit to leave unchanged.
    #[serde(default)]
    pub name: Option<String>,
    /// New description; `""` clears it. Omit to leave unchanged.
    #[serde(default)]
    pub description: Option<String>,
    /// New link to information about the project; `""` clears it. Omit to
    /// leave unchanged.
    #[serde(default)]
    pub url: Option<String>,
    /// New project lead: an account ID or `me`. Omit to leave unchanged.
    #[serde(default)]
    pub lead: Option<String>,
    /// Whom new issues are assigned by default. Omit to leave unchanged.
    #[serde(default)]
    pub assignee_type: Option<ProjectAssigneeType>,
    /// Read the project and return the request that would be sent without
    /// updating it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_project_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectDeleteParams {
    /// Project key or ID (e.g. `PROJ`).
    pub project: String,
    /// Delete the project for good instead of moving it to the trash, also one
    /// already there. This cannot be undone. Defaults to `false`.
    #[serde(default)]
    pub permanent: bool,
    /// Must be `true` to authorise the delete; the tool refuses (without
    /// calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Read the project and return the would-be request (`outcome` naming it,
    /// method, path) without deleting it (and without requiring `confirm`).
    /// Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_project_archive` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectArchiveParams {
    /// Project key or ID (e.g. `PROJ`).
    pub project: String,
    /// Must be `true` to authorise archiving. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// Read the project and return the request that would be sent without
    /// archiving it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_project_restore` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct ProjectRestoreParams {
    /// Key or ID of a project in the trash or archived (e.g. `PROJ`).
    pub project: String,
    /// Must be `true` to restore an archived project; not needed for one in
    /// the trash, or with `dry_run`.
    #[serde(default)]
    pub allow_unarchive: bool,
    /// Read the project and return the request that would be sent without
    /// restoring it. Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

impl JiraiyaServer {
    /// Drops the cached project and board lists after a call that may have
    /// written to a project, whether or not it succeeded.
    async fn forget_project_lists(&self, dry_run: bool) {
        if !dry_run {
            self.catalogue_cache.forget_projects().await;
        }
    }
}

/// What a write to a project answers.
#[derive(Serialize)]
struct ProjectWritten<'a> {
    status: &'static str,
    key: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    id: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    permanent: Option<bool>,
}

impl<'a> ProjectWritten<'a> {
    const fn new(key: &'a str) -> Self {
        Self {
            status: "ok",
            key,
            name: None,
            id: None,
            permanent: None,
        }
    }

    fn yaml(&self) -> Result<String> {
        Ok(serde_norway::to_string(self)?)
    }
}

/// What a create of a project that was given existing schemes answers.
#[derive(Serialize)]
struct ProjectCreatedSharing<'a> {
    #[serde(flatten)]
    created: &'a JiraCreatedProject,
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_with: Option<&'a str>,
    schemes: Vec<String>,
    sharing: &'static str,
    /// Whether the schemes were read back as asked for.
    confirmed: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    notes: Vec<String>,
}

pub(crate) async fn project_create_yaml(
    client: &AtlassianClient,
    params: &ProjectCreateParams,
) -> Result<String> {
    let new = JiraNewProject {
        key: &params.key,
        name: &params.name,
        project_type: params.project_type.map(Into::into),
        template: params.template.as_deref(),
        shared_with: params.shared_with.as_deref(),
        schemes: JiraNewProjectSchemes {
            workflow: params.workflow_scheme,
            issue_type: params.issue_type_scheme,
            issue_type_screen: params.issue_type_screen_scheme,
            field: params.field_scheme,
            permission: params.permission_scheme,
            notification: params.notification_scheme,
            issue_security: params.issue_security_scheme,
        },
        lead: params.lead.as_deref(),
        description: params.description.as_deref(),
        url: params.url.as_deref(),
        assignee_type: params.assignee_type.map(Into::into),
    };
    let plan = client.plan_project_create(&new).await?;
    if params.dry_run {
        client.check_project_create(&plan).await?;
        let mut outcome = format!("Would create project {} ({})", plan.key, plan.name);
        let mut warnings = Vec::new();
        let not_checked = plan.not_checked().to_string();
        if let Some(sharing) = &plan.sharing {
            outcome = format!("{outcome}, {}", sharing.heading());
            warnings.push(SHARING_IS_NOT_COPYING.to_string());
            warnings.extend(sharing.unsent_lines());
        }
        return dry_run_checked_yaml(
            format!("{outcome}."),
            "POST",
            plan.path,
            Some(plan.body),
            warnings,
            vec![not_checked],
        );
    }
    let created = client.send_project_create(&plan).await?;
    let Some(sharing) = &plan.sharing else {
        return Ok(serde_norway::to_string(&created)?);
    };
    let check = client.confirm_project_schemes(&plan, &created).await?;
    Ok(serde_norway::to_string(&ProjectCreatedSharing {
        created: &created,
        shared_with: sharing.source.as_ref().map(|(key, _)| key.as_str()),
        schemes: sharing.lines(),
        sharing: SHARING_IS_NOT_COPYING,
        confirmed: check.confirmed,
        notes: check.notes,
    })?)
}

pub(crate) async fn project_update_yaml(
    client: &AtlassianClient,
    params: &ProjectUpdateParams,
) -> Result<String> {
    let edit = JiraProjectEdit {
        name: params.name.as_deref(),
        description: params.description.as_deref(),
        url: params.url.as_deref(),
        lead: params.lead.as_deref(),
        assignee_type: params.assignee_type.map(Into::into),
    };
    if edit == JiraProjectEdit::default() {
        bail!(
            "Nothing to update: supply at least one of `name`, `description`, `url`, `lead` or \
             `assignee_type`."
        );
    }
    let plan = client.plan_project_update(&params.project, &edit).await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!("Would update project {} ({}).", plan.key, plan.name),
            "PUT",
            plan.path,
            Some(plan.body),
        );
    }
    client.send_project_update(&plan).await?;
    ProjectWritten::new(&plan.key).yaml()
}

/// Fails unless `jira_project_delete` was confirmed or is a dry run.
fn check_delete_confirmed(params: &ProjectDeleteParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to delete project {}: pass `confirm: true` to authorise this destructive \
             operation. `dry_run: true` previews what would be deleted.",
            params.project
        );
    }
    Ok(())
}

pub(crate) async fn project_delete_yaml(
    client: &AtlassianClient,
    params: &ProjectDeleteParams,
) -> Result<String> {
    check_delete_confirmed(params)?;
    let plan = client
        .plan_project_delete(&params.project, params.permanent)
        .await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!(
                "{}. {}",
                capitalised(&format!("would {}", plan.action())),
                plan.consequences("`jira_project_restore`")
            ),
            "DELETE",
            plan.path,
            None,
        );
    }
    client.send_project_delete(&plan).await?;
    ProjectWritten {
        name: Some(&plan.project.name),
        id: Some(&plan.project.id),
        permanent: Some(plan.permanent),
        ..ProjectWritten::new(&plan.project.key)
    }
    .yaml()
}

/// Fails unless `jira_project_archive` was confirmed or is a dry run.
fn check_archive_confirmed(params: &ProjectArchiveParams) -> Result<()> {
    if !params.confirm && !params.dry_run {
        bail!(
            "Refusing to archive project {}: pass `confirm: true` to authorise it. `dry_run: \
             true` previews what would be archived.",
            params.project
        );
    }
    Ok(())
}

pub(crate) async fn project_archive_yaml(
    client: &AtlassianClient,
    params: &ProjectArchiveParams,
) -> Result<String> {
    check_archive_confirmed(params)?;
    let plan = client.plan_project_archive(&params.project).await?;
    if params.dry_run {
        return dry_run_outcome_yaml(
            format!(
                "Would archive {}. {}",
                plan.project.named(),
                plan.consequences("`jira_project_restore`")
            ),
            "POST",
            plan.path,
            None,
        );
    }
    client.send_project_archive(&plan).await?;
    ProjectWritten {
        name: Some(&plan.project.name),
        id: Some(&plan.project.id),
        ..ProjectWritten::new(&plan.project.key)
    }
    .yaml()
}

pub(crate) async fn project_restore_yaml(
    client: &AtlassianClient,
    params: &ProjectRestoreParams,
) -> Result<String> {
    let plan = client.plan_project_restore(&params.project).await?;
    let archived = plan.project.state == ProjectState::Archived;
    if params.dry_run {
        let from = if archived { "archive" } else { "trash" };
        return dry_run_outcome_yaml(
            format!("Would restore {} from the {from}.", plan.project.named()),
            "POST",
            plan.path,
            None,
        );
    }
    if archived && !params.allow_unarchive {
        bail!(
            "Project {} is archived: pass `allow_unarchive: true` to authorise bringing it back \
             into use, or `dry_run: true` to preview it. Nothing was restored.",
            plan.project.key
        );
    }
    client.send_project_restore(&plan).await?;
    ProjectWritten {
        name: Some(&plan.project.name),
        id: Some(&plan.project.id),
        ..ProjectWritten::new(&plan.project.key)
    }
    .yaml()
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_project_tool_router` fn.
#[tool_router(router = jira_project_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: create a project.
    #[tool(
        description = "Create a JIRA project (`key`, `name`, and `project_type` or `template` \
                       or both; optional `lead` — an account ID or `me`, the default — \
                       `description`, `url` and `assignee_type`). Without a template Jira \
                       picks the type's default, which for `software` is company-managed. \
                       `shared_with` makes the project use a company-managed project's \
                       schemes, and the `*_scheme` parameters name them by ID; no `template` \
                       goes with `shared_with` or the workflow, issue type, issue type screen \
                       or field scheme. Sharing is not copying: a later change to a shared \
                       workflow or screen changes every project that uses it, so tell the user. \
                       The priority scheme is not shared, as Jira's create takes none. \
                       Requires the Administer Jira permission. Returns YAML `{id, key}`, with \
                       the schemes and any `notes` when it was given schemes. Set \
                       `dry_run: true` to check that the key and name are free and return the \
                       request without creating the project. Jira Cloud only. Mirrors \
                       `jiraiya jira project create` (and `--dry-run`).",
        annotations(
            title = "Create Jira project",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_create(
        &self,
        Parameters(params): Parameters<ProjectCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_create_yaml(&client, &params).await
        })
        .await;
        self.forget_project_lists(params.dry_run).await;
        let yaml = yaml.map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: update a project.
    #[tool(
        description = "Update a JIRA project's `name`, `description`, `url` (`\"\"` clears \
                       either of these two), `lead` (an account ID or `me`) or \
                       `assignee_type`; supply at least one. Only what is given is changed. \
                       Requires the Administer Projects permission. Returns YAML `{status, \
                       key}`. Set `dry_run: true` to read the project and return the request \
                       without updating it. Jira Cloud only. Mirrors `jiraiya jira project \
                       update` (and `--dry-run`).",
        annotations(
            title = "Update Jira project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_update(
        &self,
        Parameters(params): Parameters<ProjectUpdateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_update_yaml(&client, &params).await
        })
        .await;
        self.forget_project_lists(params.dry_run).await;
        let yaml = yaml.map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: delete a project.
    #[tool(
        description = "Delete a JIRA project with all its issues. By default it is moved to the \
                       trash, which keeps it for 60 days, during which `jira_project_restore` \
                       brings it back; `permanent: true` deletes it for good, also from the \
                       trash, and cannot be undone. Ask the user before deleting, and do not \
                       pass `permanent` unless they asked for that. Requires `confirm: true`. \
                       Set `dry_run: true` (no `confirm` needed) first to read the project and \
                       return what would be deleted, with Jira's count of its issues. An \
                       archived project is refused. Requires the Administer Jira permission. \
                       Returns YAML `{status, key, name, id, permanent}`. Jira Cloud only. \
                       Mirrors `jiraiya jira project delete` (and `--dry-run`).",
        annotations(
            title = "Delete Jira project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_delete(
        &self,
        Parameters(params): Parameters<ProjectDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            // Refused before credentials are asked for.
            check_delete_confirmed(&params)?;
            let (client, _) = create_client()?;
            project_delete_yaml(&client, &params).await
        })
        .await;
        self.forget_project_lists(params.dry_run).await;
        let yaml = yaml.map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: archive a project.
    #[tool(
        description = "Archive a JIRA project, which takes it and its issues out of use until \
                       `jira_project_restore` brings them back. Ask the user before \
                       archiving. Requires `confirm: true`. Set `dry_run: true` (no `confirm` \
                       needed) first to read the project and return what would be archived, \
                       with Jira's count of its issues. A project that is archived or in the \
                       trash is refused. Requires the Administer Jira permission and a \
                       Premium or Enterprise plan. Returns YAML `{status, key, name, id}`. \
                       Jira Cloud only; not tested against a site. Mirrors `jiraiya jira \
                       project archive` (and `--dry-run`).",
        annotations(
            title = "Archive Jira project",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_archive(
        &self,
        Parameters(params): Parameters<ProjectArchiveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            // Refused before credentials are asked for.
            check_archive_confirmed(&params)?;
            let (client, _) = create_client()?;
            project_archive_yaml(&client, &params).await
        })
        .await;
        self.forget_project_lists(params.dry_run).await;
        let yaml = yaml.map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: restore a project from the trash or the archive.
    #[tool(
        description = "Restore a JIRA project from the trash or the archive, by key or ID. A \
                       project that is in neither is refused. An archived project also needs \
                       `allow_unarchive: true`; restoring one is not tested against a site. \
                       Requires the Administer Jira permission, or for a team-managed \
                       project its Administer Projects permission. Returns YAML `{status, key, name, id}`. Set `dry_run: true` to \
                       read the project and return the request without restoring it. Jira \
                       Cloud only. Mirrors `jiraiya jira project restore` (and `--dry-run`).",
        annotations(
            title = "Restore Jira project",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_project_restore(
        &self,
        Parameters(params): Parameters<ProjectRestoreParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            project_restore_yaml(&client, &params).await
        })
        .await;
        self.forget_project_lists(params.dry_run).await;
        let yaml = yaml.map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_project::tests::server_for_sharing;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::writes_sent;

    const ME: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    async fn server_with_project(trashed: bool) -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/search",
            200,
            json!({"isLast": true, "values": [{
                "id": "10005", "key": "NEW", "name": "New thing", "deleted": trashed,
            }]}),
        )
        .await;
        server
    }

    fn create_params(dry_run: bool) -> ProjectCreateParams {
        serde_json::from_value(json!({
            "key": "NEW", "name": "New thing", "project_type": "service_desk",
            "assignee_type": "PROJECT_LEAD", "dry_run": dry_run,
        }))
        .unwrap()
    }

    #[tokio::test]
    async fn create_returns_the_id_and_key_and_its_dry_run_posts_nothing() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/myself",
            200,
            json!({"accountId": ME, "displayName": "Alice"}),
        )
        .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/projectvalidate/key",
            200,
            json!({}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing"))
            .mount(&server)
            .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project",
            201,
            json!({"id": 10005, "key": "NEW"}),
        )
        .await;
        let client = client(&server);
        let preview = project_create_yaml(&client, &create_params(true))
            .await
            .unwrap();
        assert!(
            preview.contains("projectTypeKey: service_desk"),
            "{preview}"
        );
        assert!(preview.contains("not_checked:"), "{preview}");
        assert!(writes_sent(&server).await.is_empty());
        let created = project_create_yaml(&client, &create_params(false))
            .await
            .unwrap();
        assert_eq!(created, "id: '10005'\nkey: NEW\n");
    }

    #[tokio::test]
    async fn a_shared_create_says_what_is_shared() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        mount(
            &server,
            "GET",
            "/rest/api/3/projectvalidate/key",
            200,
            json!({}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing"))
            .mount(&server)
            .await;
        let client = client(&server);
        let params = |dry_run: bool| -> ProjectCreateParams {
            serde_json::from_value(json!({
                "key": "NEW", "name": "New thing", "shared_with": "PROJ",
                "permission_scheme": 900, "dry_run": dry_run,
            }))
            .unwrap()
        };
        let preview = project_create_yaml(&client, &params(true)).await.unwrap();
        for said in [
            "outcome: Would create project NEW (New thing), sharing schemes with PROJ (Project).",
            "Sharing is not copying",
            "workflowScheme: 500",
            "projectTypeKey: software",
            "takes these schemes for it",
        ] {
            assert!(preview.contains(said), "{said}: {preview}");
        }
        let created = project_create_yaml(&client, &params(false)).await.unwrap();
        for said in [
            "id: '10005'\nkey: NEW\nshared_with: PROJ\nschemes:\n",
            "- 'workflow scheme: 500 (PROJ workflows)'",
            "- 'permission scheme: 900, as given'",
            "sharing: ",
            "confirmed: true",
        ] {
            assert!(created.contains(said), "{said}: {created}");
        }
        assert!(!created.contains("notes:"), "{created}");
    }

    #[tokio::test]
    async fn update_needs_a_change_and_reports_the_key() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/NEW",
            200,
            json!({"id": "10005", "key": "NEW", "name": "New thing"}),
        )
        .await;
        mount(&server, "PUT", "/rest/api/3/project/NEW", 200, json!({})).await;
        let client = client(&server);
        let params = |value: Value| serde_json::from_value::<ProjectUpdateParams>(value).unwrap();
        let err = project_update_yaml(&client, &params(json!({"project": "NEW"})))
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Nothing to update"), "{err}");
        let preview = project_update_yaml(
            &client,
            &params(json!({"project": "NEW", "name": "Renamed", "dry_run": true})),
        )
        .await
        .unwrap();
        assert!(
            preview.contains("path: /rest/api/3/project/NEW"),
            "{preview}"
        );
        assert!(writes_sent(&server).await.is_empty());
        let updated = project_update_yaml(
            &client,
            &params(json!({"project": "NEW", "name": "Renamed"})),
        )
        .await
        .unwrap();
        assert_eq!(updated, "status: ok\nkey: NEW\n");
    }

    fn delete_params(value: Value) -> ProjectDeleteParams {
        serde_json::from_value(value).unwrap()
    }

    #[tokio::test]
    async fn delete_without_confirm_makes_no_request() {
        let server = server_with_project(false).await;
        for permanent in [false, true] {
            let params = delete_params(json!({"project": "NEW", "permanent": permanent}));
            let err = project_delete_yaml(&client(&server), &params)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("confirm: true"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_previews_then_deletes() {
        let server = server_with_project(false).await;
        mount(
            &server,
            "DELETE",
            "/rest/api/3/project/10005",
            204,
            json!(null),
        )
        .await;
        let client = client(&server);
        let preview = project_delete_yaml(
            &client,
            &delete_params(json!({"project": "NEW", "dry_run": true})),
        )
        .await
        .unwrap();
        assert!(
            preview.contains("Would move project NEW (New thing) to the trash."),
            "{preview}"
        );
        assert!(preview.contains("jira_project_restore"), "{preview}");
        assert!(writes_sent(&server).await.is_empty());
        let deleted = project_delete_yaml(
            &client,
            &delete_params(json!({"project": "NEW", "confirm": true})),
        )
        .await
        .unwrap();
        assert_eq!(
            deleted,
            "status: ok\nkey: NEW\nname: New thing\nid: '10005'\npermanent: false\n"
        );
        assert_eq!(writes_sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn a_permanent_delete_is_sent_as_one() {
        let server = server_with_project(false).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/project/10005"))
            .and(query_param("enableUndo", "false"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let client = client(&server);
        let preview = project_delete_yaml(
            &client,
            &delete_params(json!({"project": "NEW", "permanent": true, "dry_run": true})),
        )
        .await
        .unwrap();
        assert!(
            preview.contains("Would permanently delete project NEW"),
            "{preview}"
        );
        assert!(preview.contains("enableUndo=false"), "{preview}");
        let deleted = project_delete_yaml(
            &client,
            &delete_params(json!({"project": "NEW", "permanent": true, "confirm": true})),
        )
        .await
        .unwrap();
        assert!(deleted.ends_with("permanent: true\n"), "{deleted}");
    }

    #[tokio::test]
    async fn delete_and_restore_refuse_a_blank_project_without_a_request() {
        let server = server_with_project(false).await;
        let client = client(&server);
        for blank in ["", "  "] {
            let params =
                delete_params(json!({"project": blank, "permanent": true, "confirm": true}));
            let err = project_delete_yaml(&client, &params).await.unwrap_err();
            assert!(err.to_string().contains("is blank"), "{err}");
            let params = ProjectRestoreParams {
                project: blank.to_string(),
                allow_unarchive: true,
                dry_run: false,
            };
            let err = project_restore_yaml(&client, &params).await.unwrap_err();
            assert!(err.to_string().contains("is blank"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn restore_previews_then_restores() {
        let server = server_with_project(true).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/restore",
            200,
            json!({}),
        )
        .await;
        let client = client(&server);
        let params = |dry_run| ProjectRestoreParams {
            project: "NEW".to_string(),
            allow_unarchive: false,
            dry_run,
        };
        let preview = project_restore_yaml(&client, &params(true)).await.unwrap();
        assert!(preview.contains("Would restore project NEW"), "{preview}");
        assert!(writes_sent(&server).await.is_empty());
        let restored = project_restore_yaml(&client, &params(false)).await.unwrap();
        assert!(restored.starts_with("status: ok\nkey: NEW\n"), "{restored}");
    }

    #[tokio::test]
    async fn archive_needs_confirmation_then_previews_and_archives() {
        let server = server_with_project(false).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/archive",
            204,
            json!(null),
        )
        .await;
        let client = client(&server);
        let params = |confirm, dry_run| ProjectArchiveParams {
            project: "NEW".to_string(),
            confirm,
            dry_run,
        };
        let err = project_archive_yaml(&client, &params(false, false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
        let preview = project_archive_yaml(&client, &params(false, true))
            .await
            .unwrap();
        assert!(
            preview.contains("Would archive project NEW (New thing). The project and its"),
            "{preview}"
        );
        assert!(writes_sent(&server).await.is_empty());
        let archived = project_archive_yaml(&client, &params(true, false))
            .await
            .unwrap();
        assert_eq!(
            archived,
            "status: ok\nkey: NEW\nname: New thing\nid: '10005'\n"
        );
    }

    #[tokio::test]
    async fn restoring_an_archived_project_needs_confirmation() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/search",
            200,
            json!({"values": [{"id": "10005", "key": "NEW", "name": "New thing",
                               "archived": true}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/restore",
            200,
            json!({}),
        )
        .await;
        let client = client(&server);
        let params = |allow_unarchive, dry_run| ProjectRestoreParams {
            project: "NEW".to_string(),
            allow_unarchive,
            dry_run,
        };
        let preview = project_restore_yaml(&client, &params(false, true))
            .await
            .unwrap();
        assert!(preview.contains("from the archive."), "{preview}");
        let err = project_restore_yaml(&client, &params(false, false))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Nothing was restored"), "{err}");
        assert!(writes_sent(&server).await.is_empty());
        project_restore_yaml(&client, &params(true, false))
            .await
            .unwrap();
        assert_eq!(writes_sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn the_archive_handler_refuses_before_credentials_and_reaches_the_api() {
        let server = server_with_project(false).await;
        let handler = JiraiyaServer::new();
        let params = |confirm, dry_run| {
            Parameters(ProjectArchiveParams {
                project: "NEW".to_string(),
                confirm,
                dry_run,
            })
        };
        handler
            .jira_project_archive(params(false, false))
            .await
            .unwrap_err();
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        handler
            .jira_project_archive(params(false, true))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_write_forgets_the_cached_project_list() {
        let server = server_with_project(true).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/restore",
            200,
            json!({}),
        )
        .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tools = JiraiyaServer::new();
        let listing = client(&server);
        let lists = || async {
            tools.catalogue_cache.projects(&listing).await.unwrap();
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.query().is_some_and(|q| !q.contains("status=")))
                .count()
        };
        let restore = |dry_run| {
            Parameters(ProjectRestoreParams {
                project: "NEW".to_string(),
                allow_unarchive: false,
                dry_run,
            })
        };
        let first = lists().await;
        tools.jira_project_restore(restore(true)).await.unwrap();
        assert_eq!(lists().await, first, "a dry run keeps the list");
        tools.jira_project_restore(restore(false)).await.unwrap();
        assert!(lists().await > first, "a write reads it again");
    }

    /// The handlers resolve the credentials and pass failures on.
    #[tokio::test]
    async fn handlers_report_failures() {
        let server = MockServer::start().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let tools = JiraiyaServer::new();
        let create = create_params(false);
        assert!(tools.jira_project_create(Parameters(create)).await.is_err());
        let update = serde_json::from_value(json!({"project": "NEW", "name": "n"})).unwrap();
        assert!(tools.jira_project_update(Parameters(update)).await.is_err());
        let delete = delete_params(json!({"project": "NEW", "confirm": true}));
        assert!(tools.jira_project_delete(Parameters(delete)).await.is_err());
        let restore = serde_json::from_value(json!({"project": "NEW"})).unwrap();
        assert!(tools
            .jira_project_restore(Parameters(restore))
            .await
            .is_err());
    }
}
