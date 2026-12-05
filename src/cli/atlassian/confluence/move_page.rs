//! CLI command for moving/reparenting Confluence pages and folders.
//!
//! What moves goes to the target's space. A target in another space is refused
//! unless `--allow-cross-space` is passed, and the output names the space it
//! left.

use anyhow::{Context, Result};
use clap::{Parser, ValueEnum};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{
    CrossSpaceMove, MovePosition as ApiMovePosition, MovedPage,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal;

/// Position for a Confluence page or folder move.
#[derive(Clone, Copy, Debug, Default, ValueEnum, PartialEq, Eq)]
pub enum MovePosition {
    /// Place it as the last child of the target (target becomes the new parent).
    #[default]
    Append,
    /// Place it as a sibling immediately before the target.
    Before,
    /// Place it as a sibling immediately after the target.
    After,
}

impl From<MovePosition> for ApiMovePosition {
    fn from(value: MovePosition) -> Self {
        match value {
            MovePosition::Append => Self::Append,
            MovePosition::Before => Self::Before,
            MovePosition::After => Self::After,
        }
    }
}

/// Moves or reparents a Confluence page or folder.
// Its `--help` is the doc comment of `ConfluenceSubcommands::Move`, which
// would hide a longer one here (rust-works/jiraiya#553).
#[derive(Parser)]
pub struct MoveCommand {
    /// ID of the page or folder to move. Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Target page or folder ID — new parent for `append`, or sibling reference for
    /// `before`/`after`. Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub target: String,

    /// Position relative to the target.
    #[arg(long, value_enum, default_value_t = MovePosition::Append)]
    pub position: MovePosition,

    /// Allow a target in another space, which moves the page or folder, with
    /// everything under it, to that space and changes their permissions, URLs
    /// and search scope.
    #[arg(long)]
    pub allow_cross_space: bool,
}

impl MoveCommand {
    /// Executes the move command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let cross_space = self.cross_space();
        run_move(
            &api,
            &self.id,
            &self.target,
            self.position.into(),
            cross_space,
        )
        .await
    }

    /// Whether the move may take the page into another space.
    fn cross_space(&self) -> CrossSpaceMove {
        if self.allow_cross_space {
            CrossSpaceMove::Allow
        } else {
            CrossSpaceMove::Refuse(Some("pass --allow-cross-space"))
        }
    }
}

/// Performs the move and prints the resulting [`MovedPage`] as YAML.
async fn run_move(
    api: &ConfluenceApi,
    page_id: &str,
    target_id: &str,
    position: ApiMovePosition,
    cross_space: CrossSpaceMove,
) -> Result<()> {
    let moved = api
        .move_page(page_id, target_id, position, cross_space)
        .await?;
    print_moved_page(&moved)
}

fn print_moved_page(moved: &MovedPage) -> Result<()> {
    let yaml = terminal::stdout_yaml(moved).context("Failed to serialize moved page as YAML")?;
    print!("{yaml}");
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;

    // ── MoveCommand struct ─────────────────────────────────────────

    #[test]
    fn move_command_struct_fields() {
        let cmd = MoveCommand {
            id: "12345".to_string(),
            target: "456".to_string(),
            position: MovePosition::Append,
            allow_cross_space: false,
        };
        assert_eq!(cmd.id, "12345");
        assert_eq!(cmd.target, "456");
        assert_eq!(cmd.position, MovePosition::Append);
    }

    #[test]
    fn move_position_default_is_append() {
        assert_eq!(MovePosition::default(), MovePosition::Append);
    }

    #[test]
    fn move_position_from_cli_to_api() {
        assert_eq!(
            ApiMovePosition::from(MovePosition::Append),
            ApiMovePosition::Append
        );
        assert_eq!(
            ApiMovePosition::from(MovePosition::Before),
            ApiMovePosition::Before
        );
        assert_eq!(
            ApiMovePosition::from(MovePosition::After),
            ApiMovePosition::After
        );
    }

    // ── print_moved_page ───────────────────────────────────────────

    #[test]
    fn print_moved_page_emits_valid_yaml() {
        let moved = MovedPage {
            id: "12345".to_string(),
            title: Some("Moved".to_string()),
            space_key: Some("OPS".to_string()),
            previous_space_key: Some("ENG".to_string()),
            parent_id: Some("456".to_string()),
            ancestors: Some(vec!["10".to_string(), "456".to_string()]),
            warning: None,
        };
        // Only checks that no error is returned; output goes to stdout.
        assert!(print_moved_page(&moved).is_ok());
    }

    // ── run_move ───────────────────────────────────────────────────

    /// Mounts the space reads of page 12345 and target 456.
    async fn mock_spaces(server: &wiremock::MockServer, page_space: &str, target_space: &str) {
        for (id, key) in [("12345", page_space), ("456", target_space)] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/rest/api/content/{id}"
                )))
                .and(wiremock::matchers::query_param("expand", "space"))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": id, "space": {"key": key}})),
                )
                .mount(server)
                .await;
        }
    }

    async fn mock_move_endpoints(server: &wiremock::MockServer, position: &str) {
        mock_spaces(server, "ENG", "ENG").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/12345/move/{position}/456"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"pageId": "12345"})),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345",
                    "title": "Moved",
                    "status": "current",
                    "spaceId": "98765",
                    "parentId": "456"
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/pages/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "10"}, {"id": "456"}]})),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn run_move_append_success() {
        let server = wiremock::MockServer::start().await;
        mock_move_endpoints(&server, "append").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let result = run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::Append,
            CrossSpaceMove::Refuse(None),
        )
        .await;
        assert!(result.is_ok(), "got: {result:?}");
    }

    #[tokio::test]
    async fn run_move_before_success() {
        let server = wiremock::MockServer::start().await;
        mock_move_endpoints(&server, "before").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let result = run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::Before,
            CrossSpaceMove::Refuse(None),
        )
        .await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_move_after_success() {
        let server = wiremock::MockServer::start().await;
        mock_move_endpoints(&server, "after").await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let result = run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::After,
            CrossSpaceMove::Refuse(None),
        )
        .await;
        assert!(result.is_ok());
    }

    /// Drives `MoveCommand::execute` past `create_client()` with injected
    /// fake credentials so the dispatch line runs. The downstream API call
    /// fails (no mock server) and we only care that the entrypoint executes.
    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn move_command_execute_dispatch() {
        // Serialise on the one canonical env mutex (issue #950); this mutation
        // was previously unguarded and could clobber concurrent credential tests.
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "test@example.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake-token");

        let cmd = MoveCommand {
            id: "12345".to_string(),
            target: "456".to_string(),
            position: MovePosition::Append,
            allow_cross_space: false,
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[test]
    fn cross_space_moves_are_refused_unless_allowed() {
        let mut cmd = MoveCommand {
            id: "12345".to_string(),
            target: "456".to_string(),
            position: MovePosition::Append,
            allow_cross_space: false,
        };
        assert_eq!(
            cmd.cross_space(),
            CrossSpaceMove::Refuse(Some("pass --allow-cross-space"))
        );
        cmd.allow_cross_space = true;
        assert_eq!(cmd.cross_space(), CrossSpaceMove::Allow);
    }

    #[tokio::test]
    async fn run_move_refuses_a_target_in_another_space() {
        let server = wiremock::MockServer::start().await;
        mock_spaces(&server, "ENG", "OPS").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(0)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::Append,
            CrossSpaceMove::Refuse(Some("pass --allow-cross-space")),
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("pass --allow-cross-space"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn run_move_reads_a_folder_back_through_the_folder_endpoints() {
        let server = wiremock::MockServer::start().await;
        // Folder 12345 is read from the v2 folder endpoint; page 456, which v2
        // does not answer here, from v1.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/content/456"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "456", "type": "page", "status": "current",
                    "space": {"key": "ENG"}
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "98", "key": "ENG"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/folders/12345"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "12345", "status": "current", "spaceId": "98", "title": "Plans", "parentId": "456"
                })),
            )
            .expect(3)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/folders/12345/ancestors",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "456"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::Append,
            CrossSpaceMove::Refuse(None),
        )
        .await
        .unwrap();

        let requests = server.received_requests().await.unwrap();
        // A folder is not read back as a page, and needs no v1 read.
        assert!(requests.iter().all(|request| {
            let path = request.url.path();
            path != "/wiki/api/v2/pages/12345/ancestors" && path != "/wiki/rest/api/content/12345"
        }));
    }

    #[tokio::test]
    async fn run_move_propagates_api_error() {
        let server = wiremock::MockServer::start().await;
        mock_spaces(&server, "ENG", "ENG").await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/12345/move/append/456",
            ))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_move(
            &api,
            "12345",
            "456",
            ApiMovePosition::Append,
            CrossSpaceMove::Refuse(None),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("insufficient permissions"));
    }
}
