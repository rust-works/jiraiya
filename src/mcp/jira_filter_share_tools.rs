//! MCP tool handlers for the share and edit permissions of saved JIRA
//! filters.
//!
//! As in [`super::jira_filter_tools`], each tool is a thin handler that
//! builds a client with `create_client` and delegates to a `*_yaml` helper,
//! which takes the client directly so tests can point it at a `wiremock`
//! server.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::{Deserialize, Serialize};

use super::dry_run::dry_run_outcome_yaml;
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_record_result, build_truncated_result, confirmation_result};
use crate::atlassian::client::{AtlassianClient, PlannedRequest};
use crate::atlassian::jira_filter_share::{FilterSharePermission, FilterShareSpec, ShareScope};
use crate::cli::atlassian::helpers::create_client;

/// Parameters for the `jira_filter_share_list` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct FilterShareListParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// `true` lists who besides the owner can edit the filter instead of who
    /// it is shared with.
    #[serde(default)]
    pub edit: bool,
}

/// One share target, in the `share` and `editors` lists of
/// `jira_filter_create` and `jira_filter_update`. Name exactly one of
/// `project`, `group`, `group_id`, `account_id`, `authenticated` or `global`.
#[derive(Debug, Clone, Default, Deserialize, schemars::JsonSchema)]
pub struct FilterShareTarget {
    /// This project (key or ID), or one role in it when `role` is set.
    #[serde(default)]
    pub project: Option<String>,
    /// This role (name or ID) of `project` instead of the whole project.
    /// Needs `project`.
    #[serde(default)]
    pub role: Option<String>,
    /// This group, by name.
    #[serde(default)]
    pub group: Option<String>,
    /// This group, by ID.
    #[serde(default)]
    pub group_id: Option<String>,
    /// This user (account ID, from `jira_user_search`).
    #[serde(default)]
    pub account_id: Option<String>,
    /// `true` for every logged-in user (shares only).
    #[serde(default)]
    pub authenticated: bool,
    /// `true` for everyone, including anonymous users (shares only; most
    /// sites refuse it).
    #[serde(default)]
    pub global: bool,
}

/// Parameters for the `jira_filter_share_add` tool. Name exactly one of
/// `project`, `group`, `group_id`, `account_id`, `authenticated` or `global`.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct FilterShareAddParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// Shares with this project (key or ID), or with one role in it when
    /// `role` is set.
    #[serde(default)]
    pub project: Option<String>,
    /// Shares with this role (name or ID) of `project` instead of the whole
    /// project. Needs `project`.
    #[serde(default)]
    pub role: Option<String>,
    /// Shares with this group, by name.
    #[serde(default)]
    pub group: Option<String>,
    /// Shares with this group, by ID.
    #[serde(default)]
    pub group_id: Option<String>,
    /// Shares with this user (account ID, or on Server/Data Center a user
    /// name, from `jira_user_search`).
    #[serde(default)]
    pub account_id: Option<String>,
    /// `true` shares with every logged-in user.
    #[serde(default)]
    pub authenticated: bool,
    /// `true` shares with everyone, including anonymous users (most sites
    /// refuse it).
    #[serde(default)]
    pub global: bool,
    /// `true` lets the target edit the filter (and so see it) instead of only
    /// see it. Not with `authenticated` or `global`.
    #[serde(default)]
    pub edit: bool,
}

impl FilterShareAddParams {
    /// The target the parameters name.
    fn target(&self) -> FilterShareTarget {
        FilterShareTarget {
            project: self.project.clone(),
            role: self.role.clone(),
            group: self.group.clone(),
            group_id: self.group_id.clone(),
            account_id: self.account_id.clone(),
            authenticated: self.authenticated,
            global: self.global,
        }
    }
}

/// Parameters for the `jira_filter_share_remove` tool.
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct FilterShareRemoveParams {
    /// Filter ID (from `jira_filter_list`).
    pub filter_id: String,
    /// Share permission ID (from `jira_filter_share_list`), or edit
    /// permission ID with `edit: true` (from `jira_filter_share_list` with
    /// `edit: true`). Jira renumbers a filter's permissions whenever they
    /// change.
    pub permission_id: String,
    /// `true` removes an edit permission instead of a share.
    #[serde(default)]
    pub edit: bool,
    /// Must be `true` to authorise the removal; the tool refuses (without
    /// calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, check that the filter has the permission and return the
    /// would-be request (`outcome` naming it, method, path, body) without
    /// removing it (and without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_filter_share_default` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct FilterShareDefaultParams {
    /// Sets your default share scope for new filters and dashboards to
    /// `global`, `authenticated` or `private`. Omit to read it.
    #[serde(default)]
    pub scope: Option<ShareScope>,
}

/// The one share target `target` names, or an error when it names none, more
/// than one, or a `role` without a `project`.
fn share_spec(target: &FilterShareTarget) -> Result<FilterShareSpec> {
    if target.role.is_some() && target.project.is_none() {
        return Err(anyhow!(
            "`role` needs `project`: name the project the role belongs to."
        ));
    }
    let mut specs = Vec::new();
    if let Some(project) = &target.project {
        specs.push(FilterShareSpec::Project {
            project: project.clone(),
            role: target.role.clone(),
        });
    }
    if let Some(group) = &target.group {
        specs.push(FilterShareSpec::Group(group.clone()));
    }
    if let Some(group_id) = &target.group_id {
        specs.push(FilterShareSpec::GroupId(group_id.clone()));
    }
    if let Some(account_id) = &target.account_id {
        specs.push(FilterShareSpec::User(account_id.clone()));
    }
    if target.authenticated {
        specs.push(FilterShareSpec::Authenticated);
    }
    if target.global {
        specs.push(FilterShareSpec::Global);
    }
    match (specs.pop(), specs.is_empty()) {
        (Some(spec), true) => Ok(spec),
        _ => Err(anyhow!(
            "Name exactly one of `project`, `group`, `group_id`, `account_id`, \
             `authenticated: true` or `global: true` to share with."
        )),
    }
}

/// Which list of targets [`share_specs`] reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetList {
    /// `share`: who can see the filter.
    Share,
    /// `editors`: who besides the owner can edit it.
    Editors,
}

/// The targets of a `share` or `editors` list, or `None` when the list is
/// absent. Editors cannot be every logged-in user or everyone.
pub(crate) fn share_specs(
    which: TargetList,
    targets: Option<&[FilterShareTarget]>,
) -> Result<Option<Vec<FilterShareSpec>>> {
    let list = match which {
        TargetList::Share => "share",
        TargetList::Editors => "editors",
    };
    let Some(targets) = targets else {
        return Ok(None);
    };
    let mut specs = Vec::with_capacity(targets.len());
    for (i, target) in targets.iter().enumerate() {
        let spec = share_spec(target)
            .and_then(|spec| {
                if which == TargetList::Editors {
                    spec.ensure_editor()?;
                }
                Ok(spec)
            })
            .map_err(|err| anyhow!("`{list}[{i}]`: {err}"))?;
        specs.push(spec);
    }
    Ok(Some(specs))
}

pub(crate) async fn filter_share_list_yaml(
    client: &AtlassianClient,
    params: &FilterShareListParams,
) -> Result<String> {
    let shares = if params.edit {
        client
            .get_filter_edit_permissions(&params.filter_id)
            .await?
    } else {
        client
            .get_filter_share_permissions(&params.filter_id)
            .await?
    };
    serde_norway::to_string(&shares).context("Failed to serialize share permissions as YAML")
}

/// Adds the share (or edit permission) and returns the filter's permissions
/// as YAML, with the reason when nothing was added.
pub(crate) async fn filter_share_add_yaml(
    client: &AtlassianClient,
    params: &FilterShareAddParams,
) -> Result<(Option<String>, String)> {
    let spec = share_spec(&params.target())?;
    let shares = if params.edit {
        client
            .add_filter_edit_permission(&params.filter_id, &spec)
            .await?
    } else {
        client
            .add_filter_share_permission(&params.filter_id, &spec)
            .await?
    };
    let yaml = serde_norway::to_string(&shares)
        .context("Failed to serialize share permissions as YAML")?;
    Ok((shares.note, yaml))
}

/// Refuses an unconfirmed removal. The handler checks this before reading
/// credentials, so the refusal is what a caller sees either way.
fn ensure_remove_confirmed(params: &FilterShareRemoveParams) -> Result<()> {
    if params.confirm {
        return Ok(());
    }
    Err(anyhow!(
        "Refusing to remove {} permission {} from filter {}: pass `confirm: true` to authorise \
         it.",
        if params.edit { "edit" } else { "share" },
        params.permission_id,
        params.filter_id
    ))
}

/// What `jira_filter_share_remove` returns.
#[derive(Serialize)]
struct ShareRemoved {
    status: &'static str,
    /// Who a removed share was with.
    #[serde(skip_serializing_if = "Option::is_none")]
    shared_with: Option<String>,
    /// Who a removed edit permission let edit the filter.
    #[serde(skip_serializing_if = "Option::is_none")]
    editable_by: Option<String>,
    removed: FilterSharePermission,
}

/// The dry run of a share (or edit permission) removal: the permission, as
/// read, and the request that removes it. An edit permission is removed on
/// Cloud by writing back the others.
async fn filter_share_remove_preview(
    client: &AtlassianClient,
    params: &FilterShareRemoveParams,
) -> Result<String> {
    let (permission, noun, request) = if params.edit {
        let permission = client
            .find_filter_edit_permission(&params.filter_id, &params.permission_id)
            .await?;
        let request = client
            .filter_edit_removal_request(&params.filter_id, &permission)
            .await?;
        (permission, "Edit permission", request)
    } else {
        let url = client.filter_share_delete_url(&params.filter_id, &params.permission_id)?;
        let permission = client
            .find_filter_share_permission(&params.filter_id, &params.permission_id)
            .await?;
        let request = PlannedRequest {
            method: "DELETE",
            url,
            body: None,
        };
        (permission, "Share", request)
    };
    dry_run_outcome_yaml(
        format!(
            "{noun} {} ({}) would be removed from filter {}.",
            permission.id,
            permission.describe(),
            params.filter_id
        ),
        request.method,
        client.path_of(&request.url),
        request.body,
    )
}

/// Removes the share (or edit) permission after checking the filter still
/// has it: Jira answers a delete of an ID the filter does not have with
/// success. A dry run needs no `confirm`: it makes the same check and previews
/// the request (see [`filter_share_remove_preview`]).
pub(crate) async fn filter_share_remove_yaml(
    client: &AtlassianClient,
    params: &FilterShareRemoveParams,
) -> Result<String> {
    if params.dry_run {
        return filter_share_remove_preview(client, params).await;
    }
    ensure_remove_confirmed(params)?;
    let permission = if params.edit {
        let permission = client
            .find_filter_edit_permission(&params.filter_id, &params.permission_id)
            .await?;
        client
            .remove_filter_edit_permission(&params.filter_id, &permission)
            .await?;
        permission
    } else {
        let permission = client
            .find_filter_share_permission(&params.filter_id, &params.permission_id)
            .await?;
        client
            .delete_filter_share_permission(&params.filter_id, &params.permission_id)
            .await?;
        permission
    };
    let described = Some(permission.describe());
    let (shared_with, editable_by) = if params.edit {
        (None, described)
    } else {
        (described, None)
    };
    serde_norway::to_string(&ShareRemoved {
        status: "ok",
        shared_with,
        editable_by,
        removed: permission,
    })
    .context("Failed to serialize status as YAML")
}

pub(crate) async fn filter_share_default_yaml(
    client: &AtlassianClient,
    scope: Option<ShareScope>,
) -> Result<String> {
    let scope = match scope {
        Some(scope) => client.set_default_share_scope(scope).await?,
        None => client.get_default_share_scope().await?,
    };
    serde_norway::to_string(&scope).context("Failed to serialize share scope as YAML")
}

/// The answer of `jira_filter_share_add`: the filter's share (or `edit`)
/// permissions after the add, `yaml`, which grow with the filter and so are
/// capped, under a YAML comment saying the add was made, or the `nothing`
/// added and why, which is not.
fn share_added_result(edit: bool, nothing: Option<&str>, yaml: String) -> CallToolResult {
    let kind = if edit { "edit" } else { "share" };
    let record = match nothing {
        Some(note) => format!(
            "# Nothing added. {}\n# The filter's {kind} permissions are:\n",
            note.replace(['\r', '\n'], " ")
        ),
        None => format!("# Added. The filter's {kind} permissions are now:\n"),
    };
    let end = record.len();
    build_record_result(record + &yaml, 0..end)
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_filter_share_tool_router` fn.
#[tool_router(router = jira_filter_share_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: list a filter's share permissions.
    #[tool(
        description = "List who a saved JIRA filter (by `filter_id`) is shared with, or with \
                       `edit: true` who besides its owner can edit it: each permission's `id`, \
                       `type` and its project, role, group or user. An empty list means only the \
                       owner can see (or edit) it. Jira renumbers the IDs whenever the \
                       permissions change. Returns YAML. Mirrors \
                       `jiraiya jira filter share list`.",
        annotations(
            title = "List Jira filter shares",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_list(
        &self,
        Parameters(params): Parameters<FilterShareListParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_share_list_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: share a filter.
    #[tool(
        description = "Share a saved JIRA filter (by `filter_id`) with exactly one of: \
                       `project` (key or ID; add `role`, a name or ID, for one project role), \
                       `group` (name), `group_id` (Cloud only), `account_id` (a user, from \
                       `jira_user_search`; a user name on Server/Data Center), \
                       `authenticated: true` (every logged-in user) or `global: true` \
                       (everyone; most sites refuse it). `authenticated` and `global` replace \
                       the filter's other shares. `edit: true` lets the target edit the \
                       filter instead (not `authenticated` or `global`). Only the owner can. Returns YAML for all of the filter's share (or edit) \
                       permissions, renumbered, with a `note` when nothing was added: Jira adds \
                       no share for a target an edit permission already lets see the filter, \
                       and on Cloud nothing is sent for one that can already edit it. Mirrors \
                       `jiraiya jira filter share add`.",
        annotations(
            title = "Share Jira filter",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_add(
        &self,
        Parameters(params): Parameters<FilterShareAddParams>,
    ) -> Result<CallToolResult, McpError> {
        let (nothing, yaml) = (async {
            let (client, _) = create_client()?;
            filter_share_add_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(share_added_result(params.edit, nothing.as_deref(), yaml))
    }

    /// Tool: remove one of a filter's share permissions.
    #[tool(
        description = "Remove one share permission (`permission_id`, from \
                       `jira_filter_share_list`) from a saved JIRA filter (`filter_id`), or one \
                       edit permission with `edit: true`. On Server/Data Center a share holds \
                       both, so removing an edit permission removes the target's view too, and \
                       removing a share that lets edit takes the edit with it. Only the owner \
                       can. Pass `confirm: true` to authorise — without it the tool \
                       refuses and makes no API call. Fails, removing nothing, when the filter \
                       has no such permission (IDs change whenever its shares change). Returns \
                       YAML `{status: ok, shared_with (or editable_by), removed}`. Set \
                       `dry_run: true` (no `confirm` needed) to make the same check and \
                       preview the request (`outcome` naming the permission, method, path, \
                       body: on Cloud an edit permission is removed by writing back the \
                       others) without removing anything. Mirrors \
                       `jiraiya jira filter share remove` (and `--dry-run`).",
        annotations(
            title = "Remove Jira filter share",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_remove(
        &self,
        Parameters(params): Parameters<FilterShareRemoveParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            if !params.dry_run {
                ensure_remove_confirmed(&params)?;
            }
            let (client, _) = create_client()?;
            filter_share_remove_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(if params.dry_run {
            build_truncated_result(yaml)
        } else {
            confirmation_result(yaml)
        })
    }

    /// Tool: read or set the default share scope.
    #[tool(
        description = "Read your default share scope for new saved JIRA filters and dashboards \
                       (`GLOBAL`, `AUTHENTICATED` or `PRIVATE`), or set it with `scope`: \
                       `global`, `authenticated` or `private`. Returns YAML `{scope}`. Mirrors \
                       `jiraiya jira filter share default`.",
        annotations(
            title = "Show or set default filter share scope",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_filter_share_default(
        &self,
        Parameters(params): Parameters<FilterShareDefaultParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            filter_share_default_yaml(&client, params.scope).await
        })
        .await
        .map_err(tool_error)?;
        Ok(match params.scope {
            Some(_) => confirmation_result(yaml),
            None => build_truncated_result(yaml),
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_filter_share::tests::{project_share_json, role_share_json};
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn add_params(json: serde_json::Value) -> FilterShareAddParams {
        serde_json::from_value(json).unwrap()
    }

    fn remove_params(permission_id: &str, confirm: bool) -> FilterShareRemoveParams {
        FilterShareRemoveParams {
            dry_run: false,
            filter_id: "10000".to_string(),
            permission_id: permission_id.to_string(),
            confirm,
            edit: false,
        }
    }

    /// Points credentials at `server`; bind both values for the call.
    fn handler_env(
        server: &MockServer,
    ) -> (
        crate::atlassian::auth::test_util::EnvGuard,
        tempfile::TempDir,
    ) {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&server.uri());
        (guard, home)
    }

    async fn mount_list(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_share_json(7),
                role_share_json(20002)
            ])))
            .mount(server)
            .await;
    }

    #[test]
    fn share_spec_maps_each_target() {
        let cases = [
            (
                serde_json::json!({"filter_id": "1", "project": "PROJ"}),
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
            ),
            (
                serde_json::json!({"filter_id": "1", "project": "PROJ", "role": "Developers"}),
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
            ),
            (
                serde_json::json!({"filter_id": "1", "group": "devs"}),
                FilterShareSpec::Group("devs".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "group_id": "g-1"}),
                FilterShareSpec::GroupId("g-1".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "account_id": "acc-1"}),
                FilterShareSpec::User("acc-1".to_string()),
            ),
            (
                serde_json::json!({"filter_id": "1", "authenticated": true}),
                FilterShareSpec::Authenticated,
            ),
            (
                serde_json::json!({"filter_id": "1", "global": true}),
                FilterShareSpec::Global,
            ),
        ];
        for (json, spec) in cases {
            assert_eq!(
                share_spec(&add_params(json.clone()).target()).unwrap(),
                spec,
                "{json}"
            );
        }
    }

    #[test]
    fn share_spec_needs_exactly_one_target() {
        for json in [
            serde_json::json!({"filter_id": "1"}),
            serde_json::json!({"filter_id": "1", "project": "PROJ", "group": "devs"}),
            serde_json::json!({"filter_id": "1", "authenticated": true, "global": true}),
        ] {
            let err = share_spec(&add_params(json).target()).unwrap_err();
            assert!(err.to_string().starts_with("Name exactly one of"), "{err}");
        }
        let err = share_spec(
            &add_params(
                serde_json::json!({"filter_id": "1", "role": "Developers", "group": "devs"}),
            )
            .target(),
        )
        .unwrap_err();
        assert!(
            err.to_string().starts_with("`role` needs `project`"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filter_share_list_yaml_lists_the_permissions() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        let yaml = filter_share_list_yaml(
            &mock_client(&server),
            &FilterShareListParams {
                filter_id: "10000".to_string(),
                edit: false,
            },
        )
        .await
        .unwrap();
        assert!(
            yaml.starts_with("filter_id: '10000'\npermissions:\n"),
            "{yaml}"
        );
        assert!(yaml.contains("role_name: Developers"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_add_yaml_posts_the_share() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(
                serde_json::json!({"type": "user", "accountId": "0000000000000000000acc01"}),
            ))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!([
                {"id": 3, "type": "user", "user": {"accountId": "0000000000000000000acc01", "displayName": "Alice"}}
            ])))
            .expect(1)
            .mount(&server)
            .await;
        let (nothing, yaml) = filter_share_add_yaml(
            &mock_client(&server),
            &add_params(
                serde_json::json!({"filter_id": "10000", "account_id": "0000000000000000000acc01"}),
            ),
        )
        .await
        .unwrap();
        assert_eq!(nothing, None);
        assert!(yaml.contains("user_display_name: Alice"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn share_add_handler_says_when_jira_added_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        let (_guard, _home) = handler_env(&server);
        let result = JiraiyaServer::new()
            .jira_filter_share_add(Parameters(add_params(
                serde_json::json!({"filter_id": "10000", "authenticated": true}),
            )))
            .await
            .unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        assert!(
            text.starts_with(
                "# Nothing added. Jira added no share with all logged-in users, as when an edit \
                 permission already lets that target see the filter.\n\
                 # The filter's share permissions are:\n"
            ),
            "{text}"
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&text).unwrap();
        assert!(parsed["note"]
            .as_str()
            .unwrap()
            .starts_with("Jira added no share"));
    }

    #[tokio::test]
    async fn filter_share_add_yaml_rejects_no_target_without_a_request() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err =
            filter_share_add_yaml(&client, &add_params(serde_json::json!({"filter_id": "1"})))
                .await
                .unwrap_err();
        assert!(err.to_string().starts_with("Name exactly one of"), "{err}");
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_refuses_without_confirm() {
        let client = AtlassianClient::new("http://127.0.0.1:1", "u", "t").unwrap();
        let err = filter_share_remove_yaml(&client, &remove_params("20002", false))
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to remove share permission 20002 from filter 10000: pass `confirm: true` \
             to authorise it."
        );
        let err = filter_share_remove_yaml(
            &client,
            &FilterShareRemoveParams {
                edit: true,
                ..remove_params("9", false)
            },
        )
        .await
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Refusing to remove edit permission 9 from filter 10000: pass `confirm: true` to \
             authorise it."
        );
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_checks_then_deletes() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/20002"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = filter_share_remove_yaml(&mock_client(&server), &remove_params("20002", true))
            .await
            .unwrap();
        assert!(
            yaml.starts_with("status: ok\nshared_with: project PROJ, role Developers\nremoved:\n"),
            "{yaml}"
        );
        assert!(
            yaml.contains("shared_with: project PROJ, role Developers"),
            "{yaml}"
        );
        assert!(yaml.contains("id: '20002'"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_refuses_a_stale_id_without_a_delete() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let err = filter_share_remove_yaml(&mock_client(&server), &remove_params("20001", true))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no share permission 20001."),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_propagates_a_delete_error() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/7"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not the owner"))
            .mount(&server)
            .await;
        let err = filter_share_remove_yaml(&mock_client(&server), &remove_params("7", true))
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn filter_share_default_yaml_reads_and_sets() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .and(body_json(serde_json::json!({"scope": "GLOBAL"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "GLOBAL"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = mock_client(&server);
        assert_eq!(
            filter_share_default_yaml(&client, None).await.unwrap(),
            "scope: PRIVATE\n"
        );
        assert_eq!(
            filter_share_default_yaml(&client, Some(ShareScope::Global))
                .await
                .unwrap(),
            "scope: GLOBAL\n"
        );
    }

    #[test]
    fn default_params_take_a_lowercase_scope() {
        let params: FilterShareDefaultParams =
            serde_json::from_value(serde_json::json!({"scope": "authenticated"})).unwrap();
        assert_eq!(params.scope, Some(ShareScope::Authenticated));
        let params: FilterShareDefaultParams =
            serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(params.scope, None);
    }

    #[test]
    fn router_registers_every_share_tool() {
        let router = JiraiyaServer::jira_filter_share_tool_router();
        for name in [
            "jira_filter_share_list",
            "jira_filter_share_add",
            "jira_filter_share_remove",
            "jira_filter_share_default",
        ] {
            assert!(router.has_route(name), "missing route: {name}");
        }
    }

    // ── handlers, end to end through create_client ─────────────────

    #[tokio::test(flavor = "current_thread")]
    async fn handlers_reach_the_api() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(serde_json::json!({"type": "authenticated"})))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!([{"id": 9, "type": "loggedin"}])),
            )
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let (_g, _home) = handler_env(&server);
        let s = JiraiyaServer::new();
        let results = [
            s.jira_filter_share_list(Parameters(FilterShareListParams {
                filter_id: "10000".to_string(),
                edit: false,
            }))
            .await,
            s.jira_filter_share_add(Parameters(FilterShareAddParams {
                filter_id: "10000".to_string(),
                authenticated: true,
                ..FilterShareAddParams::default()
            }))
            .await,
            s.jira_filter_share_remove(Parameters(remove_params("7", true)))
                .await,
            s.jira_filter_share_default(Parameters(FilterShareDefaultParams { scope: None }))
                .await,
        ];
        for r in results {
            assert!(!r.unwrap().is_error.unwrap_or(false));
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn remove_handler_previews_without_confirm() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        let (_g, _home) = handler_env(&server);

        let result = JiraiyaServer::new()
            .jira_filter_share_remove(Parameters(FilterShareRemoveParams {
                dry_run: true,
                ..remove_params("20002", false)
            }))
            .await
            .unwrap();

        assert!(!result.is_error.unwrap_or(false));
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn unconfirmed_remove_is_refused_before_reading_credentials() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let err = JiraiyaServer::new()
            .jira_filter_share_remove(Parameters(remove_params("7", false)))
            .await
            .unwrap_err();
        assert!(err.message.contains("pass `confirm: true`"), "{err:?}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn handler_errors_become_tool_errors() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();
        let s = JiraiyaServer::new();
        assert!(s
            .jira_filter_share_list(Parameters(FilterShareListParams {
                filter_id: "10000".to_string(),
                edit: false,
            }))
            .await
            .is_err());
        assert!(s
            .jira_filter_share_add(Parameters(FilterShareAddParams {
                filter_id: "10000".to_string(),
                global: true,
                ..FilterShareAddParams::default()
            }))
            .await
            .is_err());
        assert!(s
            .jira_filter_share_default(Parameters(FilterShareDefaultParams {
                scope: Some(ShareScope::Private),
            }))
            .await
            .is_err());
    }

    #[test]
    fn share_specs_maps_lists_and_names_the_bad_entry() {
        assert_eq!(share_specs(TargetList::Share, None).unwrap(), None);
        let targets = [
            FilterShareTarget {
                global: true,
                ..FilterShareTarget::default()
            },
            FilterShareTarget {
                project: Some("PROJ".to_string()),
                role: Some("Developers".to_string()),
                ..FilterShareTarget::default()
            },
        ];
        assert_eq!(
            share_specs(TargetList::Share, Some(&targets)).unwrap(),
            Some(vec![
                FilterShareSpec::Global,
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
            ])
        );
        let err = share_specs(TargetList::Editors, Some(&targets)).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("`editors[0]`: Edit permissions go to"),
            "{err}"
        );
        let err =
            share_specs(TargetList::Share, Some(&[FilterShareTarget::default()])).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("`share[0]`: Name exactly one of"),
            "{err}"
        );
        assert_eq!(
            share_specs(TargetList::Share, Some(&[])).unwrap(),
            Some(vec![])
        );
    }

    /// Mounts `GET /rest/api/3/filter/10000` with `edit` as its edit
    /// permissions, expected `times` times.
    async fn mount_filter_edits(server: &MockServer, edit: serde_json::Value, times: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "Bugs",
                "editPermissions": edit
            })))
            .expect(times)
            .mount(server)
            .await;
    }

    /// Mounts a `PUT /rest/api/3/filter/10000` expecting `edit` as its edit
    /// permissions, expected once.
    async fn mount_put_edits(server: &MockServer, edit: serde_json::Value) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({ "editPermissions": edit })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "Bugs",
                "editPermissions": [role_share_json(12)]
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn filter_share_list_yaml_lists_edit_permissions() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([role_share_json(9)]), 1).await;
        let yaml = filter_share_list_yaml(
            &mock_client(&server),
            &FilterShareListParams {
                filter_id: "10000".to_string(),
                edit: true,
            },
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: '9'"), "{yaml}");
        assert!(yaml.contains("role_name: Developers"), "{yaml}");
    }

    #[tokio::test]
    async fn filter_share_add_yaml_with_edit_writes_back_the_edit_permissions() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([]), 1).await;
        mount_put_edits(
            &server,
            serde_json::json!([{"type": "user", "user": {"accountId": "0000000000000000000acc01"}}]),
        )
        .await;
        let (_, yaml) = filter_share_add_yaml(
            &mock_client(&server),
            &add_params(
                serde_json::json!({"filter_id": "10000", "account_id": "0000000000000000000acc01", "edit": true}),
            ),
        )
        .await
        .unwrap();
        assert!(yaml.contains("id: '12'"), "{yaml}");
        let err = filter_share_add_yaml(
            &mock_client(&server),
            &add_params(serde_json::json!({"filter_id": "10000", "global": true, "edit": true})),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().starts_with("Edit permissions go to"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn filter_share_remove_yaml_with_edit_writes_back_the_rest() {
        let server = MockServer::start().await;
        mount_filter_edits(
            &server,
            serde_json::json!([project_share_json(7), role_share_json(9)]),
            2,
        )
        .await;
        mount_put_edits(
            &server,
            serde_json::json!([{"type": "project", "project": {"id": "10001"}}]),
        )
        .await;
        let yaml = filter_share_remove_yaml(
            &mock_client(&server),
            &FilterShareRemoveParams {
                edit: true,
                ..remove_params("9", true)
            },
        )
        .await
        .unwrap();
        assert!(
            yaml.starts_with("status: ok\neditable_by: project PROJ, role Developers\nremoved:\n"),
            "{yaml}"
        );
    }

    #[tokio::test]
    async fn filter_share_remove_dry_run_checks_the_permission_and_removes_nothing() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        let client = mock_client(&server);
        let params = |permission_id: &str| FilterShareRemoveParams {
            dry_run: true,
            ..remove_params(permission_id, false)
        };

        let yaml = filter_share_remove_yaml(&client, &params("20002"))
            .await
            .unwrap();

        assert!(yaml.contains("Share 20002 ("), "{yaml}");
        assert!(
            yaml.contains("would be removed from filter 10000."),
            "{yaml}"
        );
        assert!(yaml.contains("method: DELETE"), "{yaml}");
        assert!(
            yaml.contains("path: /rest/api/3/filter/10000/permission/20002"),
            "{yaml}"
        );
        assert!(filter_share_remove_yaml(&client, &params("999"))
            .await
            .is_err());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn filter_share_remove_dry_run_with_edit_shows_what_would_be_written_back() {
        let server = MockServer::start().await;
        mount_filter_edits(
            &server,
            serde_json::json!([project_share_json(7), role_share_json(9)]),
            2,
        )
        .await;

        let yaml = filter_share_remove_yaml(
            &mock_client(&server),
            &FilterShareRemoveParams {
                dry_run: true,
                edit: true,
                ..remove_params("9", false)
            },
        )
        .await
        .unwrap();

        assert!(
            yaml.contains("Edit permission 9 (project PROJ, role Developers) would be removed"),
            "{yaml}"
        );
        let parsed: serde_norway::Value = serde_norway::from_str(&yaml).unwrap();
        assert_eq!(parsed["method"].as_str(), Some("PUT"), "{yaml}");
        assert_eq!(parsed["path"].as_str(), Some("/rest/api/3/filter/10000"));
        let kept = parsed["body"]["editPermissions"].as_sequence().unwrap();
        assert_eq!(kept.len(), 1, "{yaml}");
        assert_eq!(kept[0]["type"].as_str(), Some("project"), "{yaml}");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    // ── max_response_bytes (rust-works/jiraiya#568) ──

    use crate::mcp::truncate::capping::{cap_responses_at, cut_answer, texts};

    #[tokio::test]
    async fn share_answers_are_capped_but_keep_what_a_write_did() {
        let server = MockServer::start().await;
        mount_list(&server).await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!([
                project_share_json(7),
                {"id": 8, "type": "loggedin"}
            ])))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/7"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;
        for verb in ["GET", "PUT"] {
            Mock::given(method(verb))
                .and(path("/rest/api/3/filter/defaultShareScope"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"scope": "PRIVATE"})),
                )
                .mount(&server)
                .await;
        }
        let (_guard, _home) = handler_env(&server);
        let cap = cap_responses_at(1);
        let tools = JiraiyaServer::new();

        let listed = tools
            .jira_filter_share_list(Parameters(
                serde_json::from_value(serde_json::json!({"filter_id": "10000"})).unwrap(),
            ))
            .await
            .unwrap();
        assert!(cut_answer(&listed).ends_with("[output truncated]"));

        let added = tools
            .jira_filter_share_add(Parameters(add_params(
                serde_json::json!({"filter_id": "10000", "authenticated": true}),
            )))
            .await
            .unwrap();
        assert_eq!(
            cut_answer(&added),
            "# Added. The filter's share permissions are now:\n\n\n[output truncated]"
        );
        drop(cap);
        let whole = tools
            .jira_filter_share_add(Parameters(add_params(
                serde_json::json!({"filter_id": "10000", "authenticated": true}),
            )))
            .await
            .unwrap();
        // The comment leaves the answer the YAML document it was.
        let listed: serde_norway::Value = serde_norway::from_str(&texts(&whole)[0]).unwrap();
        let key = &listed["permissions"][0]["project_key"];
        assert_eq!(key.as_str(), Some("PROJ"), "{whole:?}");
        let _cap = cap_responses_at(1);

        let removed = tools
            .jira_filter_share_remove(Parameters(remove_params("7", true)))
            .await
            .unwrap();
        let removed = texts(&removed);
        assert_eq!(removed.len(), 1, "{removed:?}");
        assert!(removed[0].starts_with("status: ok\n"), "{removed:?}");

        let read = tools
            .jira_filter_share_default(Parameters(FilterShareDefaultParams { scope: None }))
            .await
            .unwrap();
        assert_eq!(cut_answer(&read), "s\n\n[output truncated]");
        let set = tools
            .jira_filter_share_default(Parameters(FilterShareDefaultParams {
                scope: Some(ShareScope::Private),
            }))
            .await
            .unwrap();
        assert_eq!(texts(&set), ["scope: PRIVATE\n"]);
    }
}
