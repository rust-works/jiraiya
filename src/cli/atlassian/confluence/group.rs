//! CLI commands for Confluence groups.

use std::io::{self, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceGroupSearchResults;
use crate::cli::atlassian::format::OutputFormat;
use crate::cli::atlassian::helpers::create_client;
use crate::cli::format::write_output;

/// Confluence group operations.
#[derive(Parser)]
pub struct GroupCommand {
    /// The group subcommand to execute.
    #[command(subcommand)]
    pub command: GroupSubcommands,
}

/// Confluence group subcommands.
#[derive(Subcommand)]
pub enum GroupSubcommands {
    /// Searches Confluence groups by name, listing each group's name and ID (mirrors the `confluence_group_search` MCP tool).
    Search(GroupSearchCommand),
}

impl GroupCommand {
    /// Executes the group command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            GroupSubcommands::Search(cmd) => cmd.execute().await,
        }
    }
}

/// Searches Confluence groups by name.
///
/// A restriction's `--group` takes either the ID or the exact name this lists.
#[derive(Parser)]
pub struct GroupSearchCommand {
    /// Text to match anywhere in a group name, ignoring case. Omit it to list
    /// every group.
    #[arg(long)]
    pub query: Option<String>,

    /// Maximum number of results, 0 for unlimited (default: 25).
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GroupSearchCommand {
    /// Executes the group search and prints the results.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run(&api, &mut io::stdout()).await
    }

    /// Searches with the given API and writes the results to `out`.
    async fn run(&self, api: &ConfluenceApi, out: &mut (dyn Write + Send)) -> Result<()> {
        let result = api
            .search_groups(self.query.as_deref().unwrap_or(""), self.limit)
            .await?;
        if write_output(&result, &self.output, out)? {
            return Ok(());
        }
        write_group_table(&result, out)
    }
}

/// The width of a column holding `values` under `header`, in characters.
fn column_width<'a>(values: impl Iterator<Item = &'a str>, header: &str) -> usize {
    values
        .map(|v| v.chars().count())
        .chain([header.len()])
        .max()
        .unwrap_or(0)
}

/// Writes group search results as a NAME / ID table.
fn write_group_table(
    result: &ConfluenceGroupSearchResults,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    if result.groups.is_empty() {
        writeln!(out, "No groups found.")?;
        return Ok(());
    }
    let name_width = column_width(result.groups.iter().map(|g| g.name.as_str()), "NAME");
    let id_width = column_width(result.groups.iter().map(|g| g.id.as_str()), "ID");
    writeln!(out, "{:<name_width$}  ID", "NAME")?;
    writeln!(out, "{}  {}", "-".repeat(name_width), "-".repeat(id_width))?;
    for group in &result.groups {
        writeln!(out, "{:<name_width$}  {}", group.name, group.id)?;
    }
    if result.has_more {
        let noun = if result.total == 1 { "group" } else { "groups" };
        writeln!(
            out,
            "\nShowing the first {} {noun}; more match (raise --limit, or 0 for all).",
            result.total
        )?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;

    fn search(query: &str, limit: u32, output: OutputFormat) -> GroupSearchCommand {
        GroupSearchCommand {
            query: (!query.is_empty()).then(|| query.to_string()),
            limit,
            output,
        }
    }

    /// Runs `command` against a site whose group search answers `body`;
    /// returns the output and the query strings sent.
    async fn run(command: &GroupSearchCommand, body: serde_json::Value) -> (String, Vec<String>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(&server)
            .await;
        let api =
            ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap());
        let mut out = Vec::new();
        command.run(&api, &mut out).await.unwrap();
        let queries = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.query().unwrap_or_default().to_string())
            .collect();
        (String::from_utf8(out).unwrap(), queries)
    }

    fn two_groups() -> serde_json::Value {
        serde_json::json!({"results": [
            {"id": "g-1", "name": "jira-users", "type": "group"},
            {"id": "g-2", "name": "devs", "type": "group"}
        ]})
    }

    #[tokio::test]
    async fn table_lists_names_and_ids() {
        let (out, queries) = run(&search("j", 25, OutputFormat::Table), two_groups()).await;
        assert_eq!(
            out,
            "NAME        ID\n\
             ----------  ---\n\
             jira-users  g-1\n\
             devs        g-2\n"
        );
        assert_eq!(queries, ["query=j&limit=26"]);
    }

    #[tokio::test]
    async fn table_says_when_the_limit_cut_the_results() {
        let (out, queries) = run(&search("", 1, OutputFormat::Table), two_groups()).await;
        assert_eq!(
            out,
            "NAME        ID\n\
             ----------  ---\n\
             jira-users  g-1\n\
             \n\
             Showing the first 1 group; more match (raise --limit, or 0 for all).\n"
        );
        assert_eq!(queries, ["query=&limit=2"]);
    }

    #[tokio::test]
    async fn table_says_when_nothing_matched() {
        let (out, _) = run(
            &search("zzz", 0, OutputFormat::Table),
            serde_json::json!({"results": []}),
        )
        .await;
        assert_eq!(out, "No groups found.\n");
    }

    #[tokio::test]
    async fn json_output_has_ids_and_names() {
        let (out, _) = run(&search("", 0, OutputFormat::Json), two_groups()).await;
        let value: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(
            value,
            serde_json::json!({
                "groups": [
                    {"id": "g-1", "name": "jira-users"},
                    {"id": "g-2", "name": "devs"}
                ],
                "total": 2,
                "has_more": false
            })
        );
    }

    #[tokio::test]
    async fn jsonl_output_has_one_group_per_line() {
        let (out, _) = run(&search("", 0, OutputFormat::Jsonl), two_groups()).await;
        assert_eq!(
            out,
            "{\"id\":\"g-1\",\"name\":\"jira-users\"}\n{\"id\":\"g-2\",\"name\":\"devs\"}\n"
        );
    }

    #[tokio::test]
    async fn execute_searches_through_the_configured_site() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", "devs"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(two_groups()))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        GroupCommand {
            command: GroupSubcommands::Search(search("devs", 25, OutputFormat::Json)),
        }
        .execute()
        .await
        .unwrap();
    }
}
