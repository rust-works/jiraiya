//! CLI commands for JIRA Cloud groups: searching groups and listing their
//! members.

use std::io::{self, Write};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_group_role::{
    GroupSelector, JiraGroupMemberList, JiraGroupSearchResults,
};
use crate::cli::atlassian::format::{
    write_items_jsonl, write_listing, Cell, Column, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;

/// JIRA group operations.
#[derive(Parser)]
pub struct GroupCommand {
    /// The group subcommand to execute.
    #[command(subcommand)]
    pub command: GroupSubcommands,
}

/// JIRA group subcommands.
#[derive(Subcommand)]
pub enum GroupSubcommands {
    /// Searches or lists JIRA Cloud groups by name (mirrors the `jira_group_search` MCP tool).
    ///
    /// Matches substrings in group names, ignoring case. Omit `--query` to list
    /// groups. The group names and IDs can be used with comment/worklog
    /// `--visibility-type group`, `jira notify --group`, and filter shares.
    Search(GroupSearchCommand),
    /// Lists members of a JIRA Cloud group (mirrors the `jira_group_members` MCP tool).
    ///
    /// Pass either a group name or `--group-id`. Requires the Administer Jira
    /// global permission on Jira Cloud.
    Members(GroupMembersCommand),
}

impl GroupCommand {
    /// Executes the group command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            GroupSubcommands::Search(cmd) => cmd.execute().await,
            GroupSubcommands::Members(cmd) => cmd.execute().await,
        }
    }
}

/// Searches or lists JIRA Cloud groups.
#[derive(Parser)]
pub struct GroupSearchCommand {
    /// Substring to match anywhere in a group name, ignoring case. Omit to list
    /// groups.
    #[arg(long, value_name = "TEXT")]
    pub query: Option<String>,

    /// Maximum number of results, 0 for up to Jira's picker cap of 1000 (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GroupSearchCommand {
    /// Fetches and prints matching groups.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        run_group_search(
            client,
            self.query.as_deref(),
            self.limit,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }
}

/// Lists members of a JIRA Cloud group.
#[derive(Parser)]
#[command(group(
    clap::ArgGroup::new("group_selector")
        .required(true)
        .args(["group", "group_id"]),
))]
pub struct GroupMembersCommand {
    /// Group name (from `jira group search`). Mutually exclusive with `--group-id`.
    #[arg(value_name = "GROUP")]
    pub group: Option<String>,

    /// Immutable group ID (from `jira group search`). Mutually exclusive with GROUP.
    #[arg(long = "group-id", value_name = "ID")]
    pub group_id: Option<String>,

    /// Include inactive user accounts in the results.
    #[arg(long)]
    pub include_inactive: bool,

    /// Maximum number of results, 0 for unlimited (default: 50).
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GroupMembersCommand {
    /// Fetches and prints the group's members.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.execute_with(&client).await
    }

    async fn execute_with(&self, client: &AtlassianClient) -> Result<()> {
        let selector = self.selector()?;
        run_group_members(
            client,
            &selector,
            self.include_inactive,
            self.limit,
            &self.output,
            &mut io::stdout(),
        )
        .await
    }

    fn selector(&self) -> Result<GroupSelector> {
        match (&self.group, &self.group_id) {
            (Some(name), None) => Ok(GroupSelector::Name(name.clone())),
            (None, Some(id)) => Ok(GroupSelector::Id(id.clone())),
            _ => bail!("Pass either a group name or `--group-id`, not both."),
        }
    }
}

impl JsonlSerialize for JiraGroupSearchResults {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.groups.iter(), out)
    }
}

impl JsonlSerialize for JiraGroupMemberList {
    fn write_jsonl(&self, out: &mut dyn Write) -> Result<()> {
        write_items_jsonl(self.members.iter(), out)
    }
}

/// Searches JIRA groups and writes the formatted output to `out`.
async fn run_group_search(
    client: &AtlassianClient,
    query: Option<&str>,
    limit: u32,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client.search_jira_groups(query, limit).await?;
    write_listing(&result, output, out, || groups_listing(&result))
}

/// Group search results as a listing.
fn groups_listing(result: &JiraGroupSearchResults) -> Listing {
    let rows = result.groups.iter().map(|group| {
        vec![
            Cell::new(&group.name),
            Cell::optional(group.group_id.as_deref()),
        ]
    });
    let noun = if result.total == 1 { "group" } else { "groups" };
    Listing::new(Table::new(["NAME", "GROUP_ID"]).full_rule().rows(rows))
        .empty_text("No groups found.")
        .maybe_note(result.has_more.then(|| {
            format!(
                "Showing the first {} {noun}; more match (raise --limit, or 0 for up to 1000).",
                result.total
            )
        }))
}

/// Fetches a group's members and writes the formatted output to `out`.
async fn run_group_members(
    client: &AtlassianClient,
    selector: &GroupSelector,
    include_inactive: bool,
    limit: u32,
    output: &OutputFormat,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let result = client
        .get_jira_group_members(selector, include_inactive, limit)
        .await?;
    write_listing(&result, output, out, || group_members_listing(&result))
}

/// Group members as a listing.
fn group_members_listing(result: &JiraGroupMemberList) -> Listing {
    let columns = [
        Column::new("ACCOUNT_ID").min_width(10),
        Column::new("NAME"),
        Column::new("ACTIVE"),
        Column::new("EMAIL"),
    ];
    let rows = result.members.iter().map(|m| {
        vec![
            Cell::new(&m.account_id),
            Cell::optional(m.display_name.as_deref()),
            Cell::new(if m.active { "yes" } else { "no" }),
            Cell::optional(m.email_address.as_deref()),
        ]
    });
    let noun = if result.total == 1 {
        "member"
    } else {
        "members"
    };
    Listing::new(Table::new(columns).rows(rows))
        .empty_text("No members found.")
        .maybe_note(result.has_more.then(|| {
            format!(
                "Showing the first {} {noun}; more exist (raise --limit, or 0 for all).",
                result.total
            )
        }))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;

    #[tokio::test]
    async fn run_group_search_renders_table_and_truncation_note() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 3,
                "groups": [
                    { "name": "developers", "groupId": "grp-1" }
                ]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_group_search(&client, Some("dev"), 1, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("NAME"));
        assert!(text.contains("GROUP_ID"));
        assert!(text.contains("developers"));
        assert!(text.contains("grp-1"));
        assert!(text.contains("Showing the first 1 group; more match"));

        let mut jsonl_out = Vec::new();
        run_group_search(
            &client,
            Some("dev"),
            1,
            &OutputFormat::Jsonl,
            &mut jsonl_out,
        )
        .await
        .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"name\":\"developers\""));
    }

    #[tokio::test]
    async fn run_group_search_empty_and_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 0,
                "groups": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_group_search(&client, None, 50, &OutputFormat::Table, &mut out)
            .await
            .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), "No groups found.");

        let mut json_out = Vec::new();
        run_group_search(&client, None, 50, &OutputFormat::Json, &mut json_out)
            .await
            .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&json_out).unwrap();
        assert_eq!(v["total"], 0);
        assert_eq!(v["has_more"], false);
    }

    #[tokio::test]
    async fn run_group_members_renders_table_and_note() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 1,
                "total": 2,
                "isLast": false,
                "values": [{
                    "accountId": "acc-1",
                    "displayName": "Alice",
                    "emailAddress": "alice@example.com",
                    "active": true
                }]
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_group_members(
            &client,
            &GroupSelector::Name("developers".to_string()),
            false,
            1,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ACCOUNT_ID"));
        assert!(text.contains("acc-1"));
        assert!(text.contains("Alice"));
        assert!(text.contains("yes"));
        assert!(text.contains("alice@example.com"));
        assert!(text.contains("Showing the first 1 member; more exist"));

        let mut jsonl_out = Vec::new();
        run_group_members(
            &client,
            &GroupSelector::Name("developers".to_string()),
            false,
            1,
            &OutputFormat::Jsonl,
            &mut jsonl_out,
        )
        .await
        .unwrap();
        let jsonl = String::from_utf8(jsonl_out).unwrap();
        assert!(jsonl.contains("\"account_id\":\"acc-1\""));
    }

    #[tokio::test]
    async fn run_group_members_empty_and_inactive() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "values": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let mut out = Vec::new();
        run_group_members(
            &client,
            &GroupSelector::Id("grp-1".to_string()),
            true,
            50,
            &OutputFormat::Table,
            &mut out,
        )
        .await
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap().trim(), "No members found.");
    }

    #[test]
    fn group_members_selector_validation() {
        let by_name = GroupMembersCommand {
            group: Some("devs".to_string()),
            group_id: None,
            include_inactive: false,
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(
            by_name.selector().unwrap(),
            GroupSelector::Name("devs".to_string())
        );

        let by_id = GroupMembersCommand {
            group: None,
            group_id: Some("grp-1".to_string()),
            include_inactive: false,
            limit: 50,
            output: OutputFormat::Table,
        };
        assert_eq!(
            by_id.selector().unwrap(),
            GroupSelector::Id("grp-1".to_string())
        );

        let both = GroupMembersCommand {
            group: Some("devs".to_string()),
            group_id: Some("grp-1".to_string()),
            include_inactive: false,
            limit: 50,
            output: OutputFormat::Table,
        };
        assert!(both.selector().is_err());
    }

    #[tokio::test]
    async fn group_commands_execute_with_dispatches_through_client() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/groups/picker"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "total": 0,
                "groups": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/group/member"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 0,
                "isLast": true,
                "values": []
            })))
            .mount(&server)
            .await;

        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let search_cmd = GroupSearchCommand {
            query: None,
            limit: 50,
            output: OutputFormat::Json,
        };
        assert!(search_cmd.execute_with(&client).await.is_ok());

        let members_cmd = GroupMembersCommand {
            group: Some("devs".to_string()),
            group_id: None,
            include_inactive: false,
            limit: 50,
            output: OutputFormat::Json,
        };
        assert!(members_cmd.execute_with(&client).await.is_ok());
    }

    #[tokio::test(flavor = "current_thread")]
    #[allow(clippy::await_holding_lock)]
    async fn group_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let search = GroupCommand {
            command: GroupSubcommands::Search(GroupSearchCommand {
                query: None,
                limit: 50,
                output: OutputFormat::Json,
            }),
        };
        assert!(search.execute().await.is_err());

        let members = GroupCommand {
            command: GroupSubcommands::Members(GroupMembersCommand {
                group: Some("devs".to_string()),
                group_id: None,
                include_inactive: false,
                limit: 50,
                output: OutputFormat::Json,
            }),
        };
        assert!(members.execute().await.is_err());
    }
}
