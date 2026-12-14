//! CLI commands for Confluence user operations.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_types::{ConfluenceUserGetResults, ConfluenceUserSearchResults};
use crate::atlassian::jira_types::named_by_user_name;
use crate::cli::atlassian::format::{print_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;

/// Confluence user operations.
#[derive(Parser)]
pub struct UserCommand {
    /// The user subcommand to execute.
    #[command(subcommand)]
    pub command: UserSubcommands,
}

/// Confluence user subcommands.
#[derive(Subcommand)]
pub enum UserSubcommands {
    /// Searches Confluence users by display name (mirrors the `confluence_user_search` MCP tool).
    Search(UserSearchCommand),
    /// Resolves account IDs (user names or keys on Server/Data Center) to user records — the reverse of `search` (mirrors the `confluence_user_get` MCP tool).
    Get(UserGetCommand),
}

impl UserCommand {
    /// Executes the user command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            UserSubcommands::Search(cmd) => cmd.execute().await,
            UserSubcommands::Get(cmd) => cmd.execute().await,
        }
    }
}

/// Searches Confluence users by display name.
#[derive(Parser)]
pub struct UserSearchCommand {
    /// Search text (matches display names; for email use `jira user search`).
    #[arg(long)]
    pub query: String,

    /// Maximum number of results, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl UserSearchCommand {
    /// Executes the user search and prints results.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_search(&client, &self.query, self.limit, &self.output).await
    }
}

/// Fetches and displays Confluence users using the given client.
async fn run_search(
    client: &AtlassianClient,
    query: &str,
    limit: u32,
    output: &OutputFormat,
) -> Result<()> {
    let result = client.search_confluence_users(query, limit).await?;
    print_listing(&result, output, || users_listing(&result))
}

/// An empty table of Confluence users, whose ID column is headed `id`.
fn user_columns(id: &'static str) -> Table {
    Table::new([
        Column::new(id).min_width(10),
        Column::new("NAME"),
        Column::new("EMAIL"),
    ])
}

/// User search results as a listing.
fn users_listing(result: &ConfluenceUserSearchResults) -> Listing {
    let rows = result.users.iter().map(|user| {
        vec![
            Cell::optional(user.account_id.as_deref()),
            Cell::new(&user.display_name),
            Cell::optional(user.email.as_deref()),
        ]
    });
    let shown = result.users.len();
    let more = (result.total > shown as u32)
        .then(|| format!("Showing {shown} of {} results.", result.total));
    Listing::new(user_columns("ACCOUNT_ID").rows(rows))
        .empty_text("No users found.")
        .maybe_note(more)
}

/// Resolves Confluence account IDs to user records (the reverse of `search`).
#[derive(Parser)]
pub struct UserGetCommand {
    /// Account ID to resolve (repeat for a bulk lookup). On Server/Data Center,
    /// give a user name, or `key:` and a user key. Unknown or deactivated IDs
    /// are returned as a stub record with an `error` field rather than failing
    /// the whole batch.
    #[arg(long = "account-id", required = true)]
    pub account_id: Vec<String>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl UserGetCommand {
    /// Executes the user lookup and prints results.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_get(&client, &self.account_id, &self.output).await
    }
}

/// Resolves the given account IDs and prints the records using the given client.
async fn run_get(
    client: &AtlassianClient,
    account_ids: &[String],
    output: &OutputFormat,
) -> Result<()> {
    let result = client.get_confluence_users(account_ids).await?;
    print_listing(&result, output, || user_records_listing(&result))
}

/// Resolved Confluence user records as a listing.
fn user_records_listing(result: &ConfluenceUserGetResults) -> Listing {
    let rows = result.users.iter().map(|user| {
        // A failed lookup carries only account_id + error; surface the reason
        // in the NAME column so a table reader still sees what went wrong.
        let name = match (&user.display_name, &user.error) {
            (Some(name), _) => Cell::new(name),
            (None, Some(err)) => Cell::new(format!("({err})")),
            (None, None) => Cell::optional(None::<String>),
        };
        vec![
            Cell::new(user.id()),
            name,
            Cell::optional(user.email.as_deref()),
        ]
    });
    let ids = result.users.iter().map(|user| {
        let name = user.name.as_deref().or(user.key.as_deref());
        (user.account_id.as_str(), name)
    });
    let heading = if named_by_user_name(ids) {
        "USERNAME"
    } else {
        "ACCOUNT_ID"
    };
    Listing::new(user_columns(heading).rows(rows)).empty_text("No users resolved.")
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::await_holding_lock // env lock intentionally held across await on a single-thread runtime
)]
mod tests {
    use super::*;
    use crate::atlassian::auth::{ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL};
    use crate::atlassian::confluence_types::{ConfluenceUserRecord, ConfluenceUserSearchResult};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn sample_user(
        account_id: Option<&str>,
        display_name: &str,
        email: Option<&str>,
    ) -> ConfluenceUserSearchResult {
        ConfluenceUserSearchResult {
            account_id: account_id.map(String::from),
            display_name: display_name.to_string(),
            email: email.map(String::from),
        }
    }

    // ── print_user_results ────────────────────────────────────────

    #[test]
    fn users_listing_without_users() {
        let result = ConfluenceUserSearchResults {
            users: vec![],
            total: 0,
        };
        assert_eq!(users_listing(&result).table_view(), "No users found.\n");
    }

    #[test]
    fn users_listing_orders_its_columns() {
        let result = ConfluenceUserSearchResults {
            users: vec![
                sample_user(Some("abc123"), "Alice Smith", Some("alice@example.com")),
                sample_user(Some("def456"), "Bob Jones", Some("bob@example.com")),
            ],
            total: 2,
        };
        assert_eq!(
            users_listing(&result).csv_view(),
            "ACCOUNT_ID,NAME,EMAIL\r\nabc123,Alice Smith,alice@example.com\r\n\
             def456,Bob Jones,bob@example.com\r\n"
        );
    }

    #[test]
    fn users_listing_with_missing_email() {
        let result = ConfluenceUserSearchResults {
            users: vec![sample_user(Some("abc123"), "Alice Smith", None)],
            total: 1,
        };
        assert_eq!(
            users_listing(&result).plain_view(),
            "abc123\tAlice Smith\t\n"
        );
    }

    #[test]
    fn users_listing_with_missing_account_id() {
        let result = ConfluenceUserSearchResults {
            users: vec![sample_user(None, "App User", None)],
            total: 1,
        };
        let table = users_listing(&result).table_view();
        assert!(table.ends_with("\n-           App User  -\n"), "{table}");
    }

    #[test]
    fn users_listing_notes_further_results() {
        let result = ConfluenceUserSearchResults {
            users: vec![sample_user(
                Some("abc123"),
                "Alice Smith",
                Some("alice@example.com"),
            )],
            total: 50,
        };
        let table = users_listing(&result).table_view();
        assert!(table.ends_with("\nShowing 1 of 50 results.\n"), "{table}");
    }

    // ── UserSearchCommand struct ──────────────────────────────────

    #[test]
    fn user_search_command_defaults() {
        let cmd = UserSearchCommand {
            query: "alice".to_string(),
            limit: 25,
            output: OutputFormat::Table,
        };
        assert_eq!(cmd.query, "alice");
        assert_eq!(cmd.limit, 25);
    }

    // ── run_search ────────────────────────────────────────────────

    #[tokio::test]
    async fn run_search_table_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "abc123",
                                "displayName": "Alice Smith",
                                "email": "alice@example.com"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_search(&client, "alice", 25, &OutputFormat::Table).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_search_json_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [
                        {
                            "user": {
                                "accountId": "abc123",
                                "displayName": "Alice Smith"
                            }
                        }
                    ]
                })),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_search(&client, "alice", 25, &OutputFormat::Json).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_search_yaml_output() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_search(&client, "nobody", 25, &OutputFormat::Yaml).await;
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn run_search_api_error() {
        let server = wiremock::MockServer::start().await;

        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/search/user"))
            .respond_with(wiremock::ResponseTemplate::new(403).set_body_string("Forbidden"))
            .expect(1)
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let result = run_search(&client, "alice", 25, &OutputFormat::Table).await;
        assert!(result.is_err());
    }

    // ── user get (account ID → record) ────────────────────────────

    fn sample_record(
        account_id: &str,
        display_name: Option<&str>,
        error: Option<&str>,
    ) -> ConfluenceUserRecord {
        ConfluenceUserRecord {
            account_id: account_id.to_string(),
            name: None,
            key: None,
            display_name: display_name.map(String::from),
            email: None,
            account_type: Some("atlassian".to_string()),
            active: None,
            error: error.map(String::from),
        }
    }

    #[test]
    fn user_records_listing_without_users() {
        let listing = user_records_listing(&ConfluenceUserGetResults { users: vec![] });
        assert_eq!(listing.table_view(), "No users resolved.\n");
    }

    #[test]
    fn user_records_listing_shows_a_failed_lookup_as_the_name() {
        let result = ConfluenceUserGetResults {
            users: vec![
                sample_record("abc123", Some("Alice Smith"), None),
                sample_record("bad", None, Some("HTTP 404")),
                // No display name and no error — exercises the "-" fallback arm.
                sample_record("noinfo", None, None),
            ],
        };
        assert_eq!(
            user_records_listing(&result).csv_view(),
            "ACCOUNT_ID,NAME,EMAIL\r\nabc123,Alice Smith,\r\nbad,(HTTP 404),\r\nnoinfo,,\r\n"
        );
    }

    #[tokio::test]
    async fn run_get_table_output() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "000000000000000000abc123",
                    "accountType": "atlassian",
                    "displayName": "Alice Smith",
                    "email": "alice@example.com"
                })),
            )
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let ids = vec!["000000000000000000abc123".to_string()];
        assert!(run_get(&client, &ids, &OutputFormat::Table).await.is_ok());
    }

    #[tokio::test]
    async fn run_get_json_output_stub_on_404() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let ids = vec!["00000000000000000000dead".to_string()];
        assert!(run_get(&client, &ids, &OutputFormat::Json).await.is_ok());
    }

    #[tokio::test]
    async fn run_get_batch_survives_bad_id() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000600d",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "00000000000000000000600d",
                    "displayName": "Good User"
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .and(wiremock::matchers::query_param(
                "accountId",
                "00000000000000000000bad0",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let client = mock_client(&server.uri());
        let ids = vec![
            "00000000000000000000600d".to_string(),
            "00000000000000000000bad0".to_string(),
        ];
        assert!(run_get(&client, &ids, &OutputFormat::Yaml).await.is_ok());
    }

    // ── execute() with env-backed credentials ─────────────────────

    fn env_lock() -> crate::test_support::EnvLock {
        crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct EnvGuard;

    impl EnvGuard {
        fn set(instance_url: &str) -> Self {
            std::env::set_var(ATLASSIAN_INSTANCE_URL, instance_url);
            std::env::set_var(ATLASSIAN_EMAIL, "user@test.com");
            crate::test_support::redirect_home();
            std::env::set_var(ATLASSIAN_API_TOKEN, "fake-token");
            Self
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var(ATLASSIAN_INSTANCE_URL);
            std::env::remove_var(ATLASSIAN_EMAIL);
            crate::test_support::restore_home();
            std::env::remove_var(ATLASSIAN_API_TOKEN);
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn user_get_command_execute_round_trip() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "000000000000000000abc123",
                    "accountType": "atlassian",
                    "displayName": "Alice"
                })),
            )
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let cmd = UserGetCommand {
            account_id: vec!["000000000000000000abc123".to_string()],
            output: OutputFormat::Json,
        };
        cmd.execute().await.unwrap();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn user_command_dispatches_to_get() {
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/user"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not found"))
            .mount(&server)
            .await;
        let _env = EnvGuard::set(&server.uri());

        let cmd = UserCommand {
            command: UserSubcommands::Get(UserGetCommand {
                account_id: vec!["00000000000000000000dead".to_string()],
                output: OutputFormat::Yaml,
            }),
        };
        cmd.execute().await.unwrap();
    }

    #[test]
    fn server_dc_user_records_are_listed_by_user_name() {
        let user = |name: Option<&str>, key: Option<&str>| ConfluenceUserRecord {
            account_id: String::new(),
            name: name.map(String::from),
            key: key.map(String::from),
            display_name: Some("Joe".to_string()),
            email: None,
            account_type: None,
            active: None,
            error: None,
        };
        let result = ConfluenceUserGetResults {
            users: vec![user(Some("jsmith"), Some("k1")), user(None, Some("k2"))],
        };
        assert_eq!(
            user_records_listing(&result).csv_view(),
            "USERNAME,NAME,EMAIL\r\njsmith,Joe,\r\nkey:k2,Joe,\r\n"
        );
    }
}
