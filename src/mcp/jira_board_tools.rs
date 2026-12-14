//! MCP tool handlers that create and delete agile boards and read a board's
//! quick filters, versions and projects (rust-works/jiraiya#471).
//!
//! As in [`super::jira_tools`], each tool is a thin handler that builds a
//! client with `create_client` and delegates to a `*_yaml` helper, which
//! takes the client directly so tests can point it at a `wiremock` server.

use anyhow::{anyhow, Context, Result};
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::dry_run::{dry_run_checked_yaml, dry_run_outcome_yaml};
use super::error::tool_error;
use super::server::JiraiyaServer;
use super::truncate::{build_truncated_result, opening_record_result, write_result};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_board::{BoardLocation, BoardType, NewBoard};
use crate::cli::atlassian::helpers::create_client;

/// Default `limit` of the listings, matching the CLI.
const fn default_limit_50() -> u32 {
    50
}

/// Parameters for the `jira_board_create` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardCreateParams {
    /// Board name, at most 255 characters.
    pub name: String,
    /// `scrum` or `kanban`.
    pub board_type: BoardType,
    /// ID of the saved filter whose issues the board shows (from
    /// `jira_filter_list` or `jira_filter_create`). Without `ORDER BY Rank`
    /// in its JQL, issues cannot be reordered on the board.
    pub filter_id: String,
    /// Puts the board in this project, by key (in Jira's case) or ID. Without
    /// this or `user` the board has no location.
    #[serde(default)]
    pub project: Option<String>,
    /// Puts the board among your own boards instead of in a project. Cannot
    /// be combined with `project`. Defaults to false.
    #[serde(default)]
    pub user: bool,
    /// When true, check the name, filter and project by reading only, and
    /// return the would-be request without creating the board. Defaults to
    /// `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_board_delete` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardDeleteParams {
    /// Board ID.
    pub board_id: u64,
    /// Must be `true` to authorise the irreversible delete; the tool refuses
    /// (without calling the API) when `false`. Not needed with `dry_run`.
    #[serde(default)]
    pub confirm: bool,
    /// When true, read the board (and a scrum board's sprints) and return the
    /// would-be request, with what the delete keeps, without deleting it (and
    /// without requiring `confirm`). Defaults to `false`.
    #[serde(default)]
    pub dry_run: bool,
}

/// Parameters for the `jira_board_compare` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardCompareParams {
    /// Board ID.
    pub board_id: u64,
    /// The ID of the board to compare it with.
    pub with_board_id: u64,
}

/// Parameters for the `jira_board_quick_filters` and `jira_board_projects`
/// tools.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardListingParams {
    /// Board ID.
    pub board_id: u64,
    /// Maximum number of results. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// Parameters for the `jira_board_versions` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct BoardVersionsParams {
    /// Board ID.
    pub board_id: u64,
    /// Keep only the released (`true`) or unreleased (`false`) versions; omit
    /// for all.
    #[serde(default)]
    pub released: Option<bool>,
    /// Maximum number of versions. `0` means unlimited (default 50).
    #[serde(default = "default_limit_50")]
    pub limit: u32,
}

/// The board `params` asks for.
fn new_board(params: &BoardCreateParams) -> Result<NewBoard> {
    let location = match (&params.project, params.user) {
        (Some(_), true) => return Err(anyhow!("Give `project` or `user`, not both.")),
        (Some(project), false) => Some(BoardLocation::Project(project.clone())),
        (None, true) => Some(BoardLocation::User),
        (None, false) => None,
    };
    Ok(NewBoard {
        name: params.name.clone(),
        board_type: params.board_type,
        filter_id: params.filter_id.clone(),
        location,
    })
}

pub(crate) async fn board_create_yaml(
    client: &AtlassianClient,
    params: &BoardCreateParams,
) -> Result<String> {
    let new = new_board(params)?;
    if params.dry_run {
        let plan = client.plan_board_create(&new).await?;
        return dry_run_checked_yaml(
            format!("Board {:?} would be created.", new.name),
            plan.request.method,
            client.path_of(&plan.request.url),
            plan.request.body,
            plan.warnings,
            plan.not_checked,
        );
    }
    let board = client.create_board(&new).await?;
    serde_norway::to_string(&board).context("Failed to serialize board as YAML")
}

pub(crate) async fn board_compare_yaml(
    client: &AtlassianClient,
    params: &BoardCompareParams,
) -> Result<String> {
    let comparison = client
        .compare_boards(params.board_id, params.with_board_id)
        .await?;
    serde_norway::to_string(&comparison).context("Failed to serialize the comparison as YAML")
}

/// Refuses an unconfirmed delete, before anything is read.
fn ensure_delete_confirmed(board_id: u64, confirm: bool) -> Result<()> {
    if confirm {
        return Ok(());
    }
    Err(anyhow!(
        "Refusing to delete board {board_id}: pass `confirm: true` to authorise this \
         irreversible operation. `dry_run: true` shows what it keeps."
    ))
}

pub(crate) async fn board_delete_yaml(
    client: &AtlassianClient,
    board_id: u64,
    confirm: bool,
    dry_run: bool,
) -> Result<String> {
    if dry_run {
        let url = client.board_url(board_id);
        let (target, consequences) = client.board_delete_target(board_id).await?;
        return dry_run_outcome_yaml(
            format!(
                "{} would be deleted. {consequences}",
                capitalised(&target.name)
            ),
            "DELETE",
            client.path_of(&url),
            None,
        );
    }
    ensure_delete_confirmed(board_id, confirm)?;
    client.delete_board(board_id).await?;
    Ok("status: ok\n".to_string())
}

#[allow(missing_docs)] // #[tool_router] generates a pub `jira_board_tool_router` fn.
#[tool_router(router = jira_board_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: create a board.
    #[tool(
        description = "Create a JIRA agile board (`scrum` or `kanban`) over a saved filter \
                       (`filter_id`), in a `project`, among your own boards (`user: true`) or \
                       with no location. Only those are set: columns, status mapping, limits, \
                       sub-query, estimation, quick filters, swimlanes, card layout and every \
                       other setting are left at Jira's defaults (`jira_board_compare` shows \
                       how a board differs from another). Jira allows two boards of one name, \
                       so calling again makes a second. Returns YAML for the created board (`id`, `name`, \
                       `board_type`). Set `dry_run: true` to check the name, filter and project \
                       by reading only and preview the request; it warns of a board that \
                       already has the name. Mirrors `jiraiya jira board create`.",
        annotations(
            title = "Create Jira board",
            read_only_hint = false,
            destructive_hint = false,
            idempotent_hint = false,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_create(
        &self,
        Parameters(params): Parameters<BoardCreateParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let yaml = board_create_yaml(&client, &params).await;
            // Even a failed create may have made the board.
            if !params.dry_run {
                self.catalogue_cache.forget_boards().await;
            }
            yaml
        })
        .await
        .map_err(tool_error)?;
        if params.dry_run {
            return Ok(build_truncated_result(yaml));
        }
        Ok(opening_record_result(false, 1, yaml))
    }

    /// Tool: delete a board.
    #[tool(
        description = "Delete a JIRA agile board (by `board_id`). Irreversible: pass \
                       `confirm: true` to authorise — without it the tool refuses and makes no \
                       API call. The board's columns, quick filters and settings go with it; its \
                       filter, issues and the sprints created on it are kept, and those sprints \
                       then name a board that no longer exists. Jira does not delete a \
                       team-managed project's board. Returns YAML `{status: ok}`. Use \
                       `dry_run: true` (no `confirm` needed) first to see the board and the \
                       sprints it would leave. Mirrors `jiraiya jira board delete`.",
        annotations(
            title = "Delete Jira board",
            read_only_hint = false,
            destructive_hint = true,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_delete(
        &self,
        Parameters(params): Parameters<BoardDeleteParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            if !params.dry_run {
                ensure_delete_confirmed(params.board_id, params.confirm)?;
            }
            let (client, _) = create_client()?;
            let yaml =
                board_delete_yaml(&client, params.board_id, params.confirm, params.dry_run).await;
            if !params.dry_run {
                self.catalogue_cache.forget_boards().await;
            }
            yaml
        })
        .await
        .map_err(tool_error)?;
        Ok(write_result(params.dry_run, yaml))
    }

    /// Tool: compare two boards' settings.
    #[tool(
        description = "Compare the settings of two JIRA agile boards (`board_id`, \
                       `with_board_id`), reading both and writing nothing: board type, column \
                       names and order, the statuses mapped to each, column limits, kanban \
                       sub-query, estimation, rank field and quick filters. Returns YAML \
                       `{result, board, with, not_read, not_compared, compared, matching, \
                       matched_by_name, differences}`. `result` is `different`, \
                       `no_differences_in_compared_settings` or `incomplete` (no difference \
                       found, but something could not be read), never that the boards match: \
                       swimlanes, card layout and whatever else Jira's public API does not \
                       expose are not compared, and `not_compared` names them. One status ID is \
                       the same status; two IDs are the same only across two filters, by name \
                       and status category, when neither is mapped on the other board; \
                       `matching` states the rules. \
                       Mirrors `jiraiya jira board compare`.",
        annotations(
            title = "Compare Jira board settings",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_compare(
        &self,
        Parameters(params): Parameters<BoardCompareParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            board_compare_yaml(&client, &params).await
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list a board's quick filters.
    #[tool(
        description = "List the quick filters of a JIRA board (by `board_id`), in their order on \
                       the board. Returns YAML `{quick_filters: [{id, name, jql, description, \
                       position}], total, has_more}`. Mirrors \
                       `jiraiya jira board quick-filters`.",
        annotations(
            title = "List Jira board quick filters",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_quick_filters(
        &self,
        Parameters(params): Parameters<BoardListingParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let list = client
                .get_board_quick_filters(params.board_id, params.limit)
                .await?;
            serde_norway::to_string(&list).context("Failed to serialize quick filters as YAML")
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list the versions of a board's projects.
    #[tool(
        description = "List the versions of the projects on a JIRA board (by `board_id`), \
                       optionally only the `released` or unreleased ones. Returns YAML \
                       `{versions: [{id, name, project_id, released, archived, release_date, \
                       start_date, description}], total, has_more}`. Mirrors \
                       `jiraiya jira board versions`.",
        annotations(
            title = "List Jira board versions",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_versions(
        &self,
        Parameters(params): Parameters<BoardVersionsParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let list = client
                .get_board_versions(params.board_id, params.released, params.limit)
                .await?;
            serde_norway::to_string(&list).context("Failed to serialize versions as YAML")
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }

    /// Tool: list a board's projects.
    #[tool(
        description = "List the projects of a JIRA board (by `board_id`): those its filter \
                       refers to and those with an issue on it. Returns YAML `{projects: [{id, \
                       key, name, project_type}], total, has_more}` (`lead` is not listed here). \
                       Mirrors `jiraiya jira board projects`.",
        annotations(
            title = "List Jira board projects",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = true
        )
    )]
    pub async fn jira_board_projects(
        &self,
        Parameters(params): Parameters<BoardListingParams>,
    ) -> Result<CallToolResult, McpError> {
        let yaml = (async {
            let (client, _) = create_client()?;
            let list = client
                .get_board_projects(params.board_id, params.limit)
                .await?;
            serde_norway::to_string(&list).context("Failed to serialize projects as YAML")
        })
        .await
        .map_err(tool_error)?;
        Ok(build_truncated_result(yaml))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn params(value: serde_json::Value) -> BoardCreateParams {
        serde_json::from_value(value).unwrap()
    }

    async fn get(server: &MockServer, at: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Creates and deletes through the handlers, each of which must drop the
    /// cached board list, after a success or a failure.
    #[tokio::test(flavor = "current_thread")]
    async fn the_write_handlers_drop_the_cached_board_list() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"values": [], "isLast": true})),
            )
            .expect(4)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 9, "name": "T", "type": "kanban"})),
            )
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/agile/1.0/board/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let s = JiraiyaServer::new();
        let cached = client(&server);
        let create = || {
            s.jira_board_create(Parameters(params(serde_json::json!({
                "name": "T", "board_type": "kanban", "filter_id": "5"
            }))))
        };

        s.catalogue_cache.boards(&cached).await.unwrap();
        create().await.unwrap();
        s.catalogue_cache.boards(&cached).await.unwrap();
        s.jira_board_delete(Parameters(BoardDeleteParams {
            board_id: 7,
            confirm: true,
            dry_run: false,
        }))
        .await
        .unwrap();
        s.catalogue_cache.boards(&cached).await.unwrap();
        // The POST has no answer left, so this create fails.
        assert!(create().await.is_err());
        s.catalogue_cache.boards(&cached).await.unwrap();
    }

    #[tokio::test]
    async fn create_returns_the_board() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/board"))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!({"id": 9, "name": "T", "type": "kanban"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let params = params(serde_json::json!({
            "name": "T", "board_type": "kanban", "filter_id": "5", "user": true
        }));
        let yaml = board_create_yaml(&client(&server), &params).await.unwrap();
        assert!(yaml.starts_with("id: 9\n"), "{yaml}");
        assert!(yaml.contains("board_type: kanban"), "{yaml}");
    }

    #[tokio::test]
    async fn create_dry_run_reads_and_posts_nothing() {
        let server = MockServer::start().await;
        get(
            &server,
            "/rest/api/3/filter/5",
            serde_json::json!({"id": "5", "name": "f", "jql": ""}),
        )
        .await;
        get(
            &server,
            "/rest/agile/1.0/board",
            serde_json::json!({"values": [], "isLast": true}),
        )
        .await;
        let params = params(serde_json::json!({
            "name": "T", "board_type": "scrum", "filter_id": "5", "dry_run": true
        }));
        let yaml = board_create_yaml(&client(&server), &params).await.unwrap();
        assert!(yaml.contains("dry_run: true"), "{yaml}");
        assert!(yaml.contains("path: /rest/agile/1.0/board"), "{yaml}");
        assert!(yaml.contains("filterId: 5"), "{yaml}");
    }

    #[tokio::test]
    async fn create_refuses_two_locations_without_a_request() {
        let server = MockServer::start().await;
        let params = params(serde_json::json!({
            "name": "T", "board_type": "scrum", "filter_id": "5",
            "project": "PROJ", "user": true
        }));
        let err = board_create_yaml(&client(&server), &params)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("not both"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn create_takes_only_the_types_jira_creates() {
        for board_type in ["simple", "", "Scrum", "agility"] {
            let value = serde_json::json!({
                "name": "T", "board_type": board_type, "filter_id": "5"
            });
            assert!(serde_json::from_value::<BoardCreateParams>(value).is_err());
        }
    }

    #[tokio::test]
    async fn delete_refuses_without_confirm_and_without_a_request() {
        let server = MockServer::start().await;
        let err = board_delete_yaml(&client(&server), 7, false, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("confirm: true"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn delete_confirmed_sends_only_the_delete() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/agile/1.0/board/7"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let yaml = board_delete_yaml(&client(&server), 7, true, false)
            .await
            .unwrap();
        assert_eq!(yaml, "status: ok\n");
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn delete_dry_run_names_the_board_and_the_sprints_it_keeps() {
        let server = MockServer::start().await;
        get(
            &server,
            "/rest/agile/1.0/board/7",
            serde_json::json!({"id": 7, "name": "Team", "type": "scrum"}),
        )
        .await;
        get(
            &server,
            "/rest/agile/1.0/board/7/sprint",
            serde_json::json!({"values": [
                {"id": 1, "name": "S1", "state": "active", "originBoardId": 7},
            ], "isLast": true}),
        )
        .await;
        let yaml = board_delete_yaml(&client(&server), 7, false, true)
            .await
            .unwrap();
        assert!(
            yaml.contains("Board 7 (Team, scrum) would be deleted."),
            "{yaml}"
        );
        assert!(yaml.contains("sprint 1 (S1, active)"), "{yaml}");
        assert!(yaml.contains("method: DELETE"), "{yaml}");
        assert!(yaml.contains("path: /rest/agile/1.0/board/7"), "{yaml}");
    }

    #[tokio::test]
    async fn compare_returns_the_comparison_with_what_was_left_out() {
        use crate::test_support::board_compare::{config, mount_board, mount_statuses};

        let server = MockServer::start().await;
        mount_statuses(&server).await;
        mount_board(&server, 1, config(1), serde_json::json!([])).await;
        mount_board(&server, 2, config(2), serde_json::json!([])).await;
        let params = BoardCompareParams {
            board_id: 1,
            with_board_id: 2,
        };
        let yaml = board_compare_yaml(&client(&server), &params).await.unwrap();
        assert!(
            yaml.starts_with("result: no_differences_in_compared_settings\n"),
            "{yaml}"
        );
        // What was left out comes before the differences, which a long answer
        // is cut in.
        let at = |key: &str| yaml.find(key).unwrap_or_else(|| panic!("{key}: {yaml}"));
        assert!(at("not_compared:") < at("differences:"), "{yaml}");
        assert!(yaml.contains("swimlanes"), "{yaml}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn the_compare_handler_answers_from_the_configured_site() {
        use crate::test_support::board_compare::{config, mount_board, mount_statuses};

        let server = MockServer::start().await;
        mount_statuses(&server).await;
        mount_board(&server, 1, config(1), serde_json::json!([])).await;
        mount_board(&server, 2, config(2), serde_json::json!([])).await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        let result = JiraiyaServer::new()
            .jira_board_compare(Parameters(BoardCompareParams {
                board_id: 1,
                with_board_id: 2,
            }))
            .await
            .unwrap();
        let text = &result.content[0].as_text().unwrap().text;
        assert!(text.contains("not_compared:"), "{text}");
    }
}
