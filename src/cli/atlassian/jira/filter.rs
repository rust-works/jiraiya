//! CLI commands for saved JIRA filters.

use std::io::Write as _;

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_filter::{
    FilterListScope, FilterUpdate, JiraFilter, JiraFilterList, NewFilter,
};
use crate::atlassian::jira_filter_create_check::FilterCreatePlan;
use crate::atlassian::jira_filter_share::FilterShareSpec;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::format::{
    print_listing, write_items_jsonl, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_eprintln, safe_println, safe_writeln};

mod share;

/// Manages saved JIRA filters.
#[derive(Parser)]
pub struct FilterCommand {
    /// The filter subcommand to execute.
    #[command(subcommand)]
    pub command: FilterSubcommands,
}

/// Filter subcommands.
#[derive(Subcommand)]
pub enum FilterSubcommands {
    /// Lists saved filters: all visible ones, yours, or your favourites (mirrors the `jira_filter_list` MCP tool).
    List(ListCommand),
    /// Shows one filter with its JQL (mirrors the `jira_filter_get` MCP tool).
    Show(ShowCommand),
    /// Creates a filter, optionally already shared (mirrors the `jira_filter_create` MCP tool).
    Create(CreateCommand),
    /// Changes a filter's name, JQL, description, shares or editors (mirrors the `jira_filter_update` MCP tool).
    Update(UpdateCommand),
    /// Deletes a filter (mirrors the `jira_filter_delete` MCP tool).
    Delete(DeleteCommand),
    /// Adds a filter to your favourites (mirrors the `jira_filter_favourite` MCP tool).
    Favourite(FavouriteCommand),
    /// Removes a filter from your favourites (mirrors the `jira_filter_favourite` MCP tool).
    Unfavourite(UnfavouriteCommand),
    /// Lists, adds and removes who a filter is shared with or editable by, and shows or sets your default share scope (mirrors the `jira_filter_share_*` MCP tools).
    Share(share::ShareCommand),
}

impl FilterCommand {
    /// Executes the filter command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            FilterSubcommands::List(cmd) => cmd.execute().await,
            FilterSubcommands::Show(cmd) => cmd.execute().await,
            FilterSubcommands::Create(cmd) => cmd.execute().await,
            FilterSubcommands::Update(cmd) => cmd.execute().await,
            FilterSubcommands::Delete(cmd) => cmd.execute().await,
            FilterSubcommands::Favourite(cmd) => cmd.execute().await,
            FilterSubcommands::Unfavourite(cmd) => cmd.execute().await,
            FilterSubcommands::Share(cmd) => cmd.execute().await,
        }
    }

    /// Dispatches against an injected client result (issue #950 DI seam), so
    /// tests drive the dispatch without mutating process-global env.
    #[cfg(test)]
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        match self.command {
            FilterSubcommands::List(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Show(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Create(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Update(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Delete(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Favourite(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Unfavourite(cmd) => cmd.execute_with(client).await,
            FilterSubcommands::Share(cmd) => cmd.execute_with(client).await,
        }
    }
}

/// Lists saved filters.
#[derive(Parser)]
pub struct ListCommand {
    /// Lists only the filters you own.
    #[arg(long, conflicts_with_all = ["favourite", "name", "owner"])]
    pub mine: bool,

    /// Lists only your favourite filters.
    #[arg(long, conflicts_with_all = ["name", "owner"])]
    pub favourite: bool,

    /// Lists filters whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    pub name: Option<String>,

    /// Lists filters owned by this account ID (from `jira user search`).
    #[arg(long, value_name = "ACCOUNT_ID")]
    pub owner: Option<String>,

    /// Maximum number of filters, 0 for unlimited.
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays filters.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let scope = list_scope(self.mine, self.favourite, self.name, self.owner);
        let filters = client.get_filters(&scope, self.limit).await?;
        print_listing(&filters, &self.output, || filters_listing(&filters))
    }
}

/// The listing the `list` flags ask for. Clap keeps `--mine`, `--favourite`
/// and `--name`/`--owner` apart.
fn list_scope(
    mine: bool,
    favourite: bool,
    name: Option<String>,
    owner_account_id: Option<String>,
) -> FilterListScope {
    if mine {
        FilterListScope::Mine
    } else if favourite {
        FilterListScope::Favourite
    } else {
        FilterListScope::Search {
            name,
            owner_account_id,
        }
    }
}

/// Shows one saved filter.
#[derive(Parser)]
pub struct ShowCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShowCommand {
    /// Fetches and displays the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let filter = client.get_filter(&self.filter_id).await?;
        let text = filter_text(&filter)?;
        print_listing(&filter, &self.output, || filter_listing(&filter, text))
    }
}

/// Creates a saved filter. Without `--share` it gets your account's default
/// share scope.
#[derive(Parser)]
pub struct CreateCommand {
    /// Filter name; it must be unique among your filters.
    #[arg(long)]
    pub name: String,

    /// The filter's JQL query.
    #[arg(long)]
    pub jql: String,

    /// Filter description.
    #[arg(long)]
    pub description: Option<String>,

    /// Also adds the filter to your favourites.
    #[arg(long)]
    pub favourite: bool,

    /// Shares the filter with SPEC: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID, user:ACCOUNT_ID, authenticated or global. Repeat for more.
    /// KEY may be the project's URL.
    #[arg(long, value_name = "SPEC", value_parser = pasted_url::share_spec)]
    pub share: Vec<FilterShareSpec>,

    /// Lets SPEC edit the filter: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID or user:ACCOUNT_ID. Repeat for more.
    /// KEY may be the project's URL.
    #[arg(long, value_name = "SPEC", value_parser = pasted_url::share_spec)]
    pub editor: Vec<FilterShareSpec>,

    /// Prints the filter that would be created without creating it. Reads Jira
    /// to check what it would refuse (the name, the JQL and the shares), and
    /// says what could not be checked.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateCommand {
    /// Creates the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        if self.dry_run {
            let plan = client.plan_filter_create(&self.new_filter()).await?;
            for warning in &plan.warnings {
                safe_eprintln!("warning: {}", terminal::line(warning));
            }
            return self.print_plan(&plan, &mut std::io::stdout());
        }
        let filter = client
            .create_filter(
                &self.name,
                &self.jql,
                self.description.as_deref(),
                self.favourite,
                &self.share,
                &self.editor,
            )
            .await?;
        let mut out = std::io::stdout();
        let name = terminal::line(&filter.name);
        safe_writeln!(out, "Created filter {name} (id: {}).", filter.id)?;
        if !self.share.is_empty() || !self.editor.is_empty() {
            print_filter_permissions(&filter, &mut out)?;
        }
        Ok(())
    }

    /// The filter the flags ask for.
    fn new_filter(&self) -> NewFilter<'_> {
        NewFilter {
            name: &self.name,
            jql: &self.jql,
            description: self.description.as_deref(),
            favourite: self.favourite,
            shares: &self.share,
            editors: &self.editor,
        }
    }

    /// Prints what a dry run found: the filter, then what was not checked.
    fn print_plan(&self, plan: &FilterCreatePlan, out: &mut dyn std::io::Write) -> Result<()> {
        safe_writeln!(out, "Would create filter {}.", terminal::line(&self.name))?;
        if let Some(description) = self.description.as_deref().filter(|d| !d.is_empty()) {
            let description = terminal::indented(description, 13);
            safe_writeln!(out, "Description: {description}")?;
        }
        safe_writeln!(out, "JQL:         {}", terminal::indented(&self.jql, 13))?;
        let favourite = if self.favourite { "yes" } else { "no" };
        safe_writeln!(out, "Favourite:   {favourite}")?;
        if self.share.is_empty() {
            safe_writeln!(out, "Shared with: your default share scope")?;
        }
        for (label, specs) in [
            ("Shared with:", &self.share),
            ("Editable by:", &self.editor),
        ] {
            for (i, spec) in specs.iter().enumerate() {
                let label = if i == 0 { label } else { "" };
                let who = terminal::line(&spec.describe());
                safe_writeln!(out, "{label:<12} {who}")?;
            }
        }
        for what in &plan.not_checked {
            safe_writeln!(out, "Not checked: {}", terminal::indented(what, 13))?;
        }
        Ok(())
    }
}

/// Changes a saved filter. Only its owner can.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// New filter name.
    #[arg(long)]
    pub name: Option<String>,

    /// New JQL query.
    #[arg(long)]
    pub jql: Option<String>,

    /// New description; an empty string clears it.
    #[arg(long)]
    pub description: Option<String>,

    /// Shares the filter with SPEC, replacing every current share: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID, user:ACCOUNT_ID, authenticated or global. Repeat for more.
    /// KEY may be the project's URL.
    #[arg(long, value_name = "SPEC", conflicts_with = "private", value_parser = pasted_url::share_spec)]
    pub share: Vec<FilterShareSpec>,

    /// Removes every share, so only the owner and editors can see the filter.
    #[arg(long)]
    pub private: bool,

    /// Lets SPEC edit the filter, replacing every current editor: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID or user:ACCOUNT_ID. Repeat for more.
    /// KEY may be the project's URL.
    #[arg(long, value_name = "SPEC", conflicts_with = "no_editors", value_parser = pasted_url::share_spec)]
    pub editor: Vec<FilterShareSpec>,

    /// Removes every editor, so only the owner can edit the filter.
    #[arg(long)]
    pub no_editors: bool,
}

/// The replacement list `--SPEC`s and a clearing flag ask for: `None` keeps
/// the current one. Clap keeps the two apart.
fn replacement(specs: Vec<FilterShareSpec>, clear: bool) -> Option<Vec<FilterShareSpec>> {
    (clear || !specs.is_empty()).then_some(specs)
}

impl UpdateCommand {
    /// Updates the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam). Checks
    /// that something would change before using the client.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let update = FilterUpdate {
            name: self.name,
            jql: self.jql,
            description: self.description,
            share_permissions: replacement(self.share, self.private),
            edit_permissions: replacement(self.editor, self.no_editors),
        };
        if update.is_empty() {
            anyhow::bail!(
                "Nothing to update: pass --name, --jql, --description, --share, --private, \
                 --editor and/or --no-editors."
            );
        }
        let (client, _instance_url) = client?;
        let filter = client.update_filter(&self.filter_id, &update).await?;
        let mut out = std::io::stdout();
        let name = terminal::line(&filter.name);
        safe_writeln!(out, "Updated filter {} ({name}).", filter.id)?;
        if update.share_permissions.is_some() || update.edit_permissions.is_some() {
            print_filter_permissions(&filter, &mut out)?;
        }
        Ok(())
    }
}

/// Deletes a saved filter. Only its owner or a Jira administrator can.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be deleted without deleting it. Reads the filter
    /// to name it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Deletes the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam), with the
    /// default stdin/stdout for the confirmation prompt.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let mut reader = std::io::BufReader::new(std::io::stdin());
        let mut writer = std::io::stdout();
        self.execute_with_io(&client, &mut reader, &mut writer)
            .await
    }

    /// Inner form taking explicit client and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        path_segment("filter ID", &self.filter_id)?;
        if !self.force || self.dry_run {
            // Read the filter first, so the prompt and the dry run name it and
            // a missing ID fails here (rust-works/jiraiya#490).
            let target = client.filter_delete_target(&self.filter_id).await?;
            let prompt = format!("Delete {target}? [y/N] ");
            let dry_run_message = format!("Would delete {target}.");
            let outcome = guard_destructive_with_io(
                &GuardOptions {
                    prompt: &prompt,
                    dry_run_message: &dry_run_message,
                    force: self.force,
                    dry_run: self.dry_run,
                },
                reader,
                writer,
            )?;
            match outcome {
                GuardOutcome::Cancelled | GuardOutcome::DryRun => return Ok(()),
                GuardOutcome::Proceed => {}
            }
            // Nothing is deleted if it changed while the question waited
            // (rust-works/jiraiya#728).
            target.recheck(client.filter_delete_target(&self.filter_id).await)?;
        }

        client.delete_filter(&self.filter_id).await?;
        safe_writeln!(writer, "Deleted filter {}.", self.filter_id)?;
        Ok(())
    }
}

/// Adds a saved filter to your favourites.
#[derive(Parser)]
pub struct FavouriteCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,
}

impl FavouriteCommand {
    /// Favourites the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let filter = client.set_filter_favourite(&self.filter_id, true).await?;
        safe_println!(
            "Added filter {} ({}) to your favourites.",
            filter.id,
            terminal::line(&filter.name)
        );
        Ok(())
    }
}

/// Removes a saved filter from your favourites.
#[derive(Parser)]
pub struct UnfavouriteCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,
}

impl UnfavouriteCommand {
    /// Unfavourites the filter.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let filter = client.set_filter_favourite(&self.filter_id, false).await?;
        safe_println!(
            "Removed filter {} ({}) from your favourites.",
            filter.id,
            terminal::line(&filter.name)
        );
        Ok(())
    }
}

impl JsonlSerialize for JiraFilterList {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_items_jsonl(self.filters.iter(), out)
    }
}

impl JsonlSerialize for JiraFilter {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// The filters as a listing: ID, name, owner, whether a favourite (a `*` in
/// `table`), and JQL.
fn filters_listing(list: &JiraFilterList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("OWNER"),
        Column::new("FAV"),
        Column::new("JQL"),
    ];
    let rows = list.filters.iter().map(|f| {
        let favourite = if f.favourite {
            Cell::new("yes").shown_as("*")
        } else {
            Cell::new("no").shown_as("")
        };
        vec![
            Cell::new(&f.id),
            Cell::new(&f.name),
            Cell::optional(f.owner.as_deref()),
            favourite,
            Cell::optional(f.jql.as_deref()),
        ]
    });
    Listing::new(Table::new(columns).without_rule().rows(rows)).empty_text("No filters found.")
}

/// One filter: `table` shows `text` (see [`filter_text`]); `csv` and `plain`
/// show one row per field and per permission.
fn filter_listing(filter: &JiraFilter, text: String) -> Listing {
    let mut fields = vec![("ID", filter.id.clone()), ("Name", filter.name.clone())];
    fields.extend(filter.owner.clone().map(|owner| ("Owner", owner)));
    fields.push((
        "Favourite",
        if filter.favourite { "yes" } else { "no" }.to_string(),
    ));
    let optional = [
        ("Description", &filter.description),
        ("JQL", &filter.jql),
        ("URL", &filter.view_url),
    ];
    for (name, value) in optional {
        fields.extend(
            value
                .clone()
                .filter(|v| !v.is_empty())
                .map(|value| (name, value)),
        );
    }
    if filter.share_permissions.as_ref().is_some_and(Vec::is_empty) {
        fields.push(("Shared with", nobody_shared_with(filter).to_string()));
    }
    for share in filter.share_permissions.iter().flatten() {
        let value = format!("{} (share {})", share.describe(), share.id);
        fields.push(("Shared with", value));
    }
    for edit in filter.edit_permissions.iter().flatten() {
        let value = format!("{} (edit {})", edit.describe(), edit.id);
        fields.push(("Editable by", value));
    }
    Listing::new(Table::fields(fields)).text(text)
}

/// One filter as the labelled lines `table` shows.
fn filter_text(filter: &JiraFilter) -> Result<String> {
    let mut text = Vec::new();
    print_filter(filter, &mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Prints one filter as labelled lines.
fn print_filter(filter: &JiraFilter, out: &mut dyn std::io::Write) -> Result<()> {
    safe_writeln!(out, "ID:          {}", filter.id)?;
    safe_writeln!(out, "Name:        {}", terminal::line(&filter.name))?;
    if let Some(owner) = &filter.owner {
        safe_writeln!(out, "Owner:       {}", terminal::line(owner))?;
    }
    safe_writeln!(
        out,
        "Favourite:   {}",
        if filter.favourite { "yes" } else { "no" }
    )?;
    if let Some(description) = filter.description.as_deref().filter(|d| !d.is_empty()) {
        let description = terminal::indented(description, 13);
        safe_writeln!(out, "Description: {description}")?;
    }
    if let Some(jql) = &filter.jql {
        let jql = terminal::indented(jql, 13);
        safe_writeln!(out, "JQL:         {jql}")?;
    }
    if let Some(url) = &filter.view_url {
        safe_writeln!(out, "URL:         {url}")?;
    }
    print_filter_permissions(filter, out)
}

/// Who sees a filter that has no share permissions.
fn nobody_shared_with(filter: &JiraFilter) -> &'static str {
    let has_editors = filter
        .edit_permissions
        .as_ref()
        .is_some_and(|e| !e.is_empty());
    if has_editors {
        "only its editors"
    } else {
        "nobody (private)"
    }
}

/// Prints who a filter is shared with and who else can edit it, each with
/// its permission ID, when the filter carries them.
fn print_filter_permissions(filter: &JiraFilter, out: &mut dyn std::io::Write) -> Result<()> {
    if let Some(shares) = &filter.share_permissions {
        if shares.is_empty() {
            safe_writeln!(out, "Shared with: {}", nobody_shared_with(filter))?;
        }
        for (i, share) in shares.iter().enumerate() {
            let label = if i == 0 { "Shared with:" } else { "" };
            let who = terminal::line(&share.describe());
            safe_writeln!(out, "{label:<12} {who} (share {})", share.id)?;
        }
    }
    for (i, edit) in filter.edit_permissions.iter().flatten().enumerate() {
        let label = if i == 0 { "Editable by:" } else { "" };
        let who = terminal::line(&edit.describe());
        safe_writeln!(out, "{label:<12} {who} (edit {})", edit.id)?;
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::AtlassianCredentials;
    use crate::cli::atlassian::helpers::create_client_from;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    fn client_for(server: &MockServer) -> Result<(AtlassianClient, String)> {
        create_client_from(AtlassianCredentials {
            instance_url: server.uri(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "test@example.com".to_string(),
                api_token: "test-token".into(),
            },
        })
    }

    fn filter_json(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": name,
            "jql": "type = Bug",
            "owner": {"displayName": "Alice", "accountId": "acc-1"},
            "favourite": true
        })
    }

    fn sample_filter() -> JiraFilter {
        JiraFilter {
            id: "10000".to_string(),
            name: "Bugs".to_string(),
            description: Some("Open bugs".to_string()),
            jql: Some("type = Bug".to_string()),
            owner: Some("Alice".to_string()),
            owner_account_id: Some("acc-1".to_string()),
            favourite: true,
            view_url: Some("https://example.atlassian.net/issues/?filter=10000".to_string()),
            share_permissions: None,
            edit_permissions: None,
        }
    }

    fn parse(args: &[&str]) -> Result<FilterCommand, clap::Error> {
        FilterCommand::try_parse_from(std::iter::once("filter").chain(args.iter().copied()))
    }

    #[test]
    fn list_scope_flags_conflict() {
        for args in [
            ["list", "--mine", "--favourite"],
            ["list", "--mine", "--name=x"],
            ["list", "--mine", "--owner=a"],
            ["list", "--favourite", "--name=x"],
            ["list", "--favourite", "--owner=a"],
        ] {
            let err = parse(&args).err().expect("conflicting flags");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
        assert!(parse(&["list", "--name", "x", "--owner", "a"]).is_ok());
    }

    #[test]
    fn list_scope_maps_the_flags() {
        assert_eq!(list_scope(true, false, None, None), FilterListScope::Mine);
        assert_eq!(
            list_scope(false, true, None, None),
            FilterListScope::Favourite
        );
        assert_eq!(
            list_scope(false, false, Some("x".into()), Some("a".into())),
            FilterListScope::Search {
                name: Some("x".into()),
                owner_account_id: Some("a".into()),
            }
        );
    }

    #[test]
    fn list_defaults_to_fifty() {
        assert!(matches!(
            parse(&["list"]).unwrap().command,
            FilterSubcommands::List(ListCommand { limit: 50, .. })
        ));
    }

    #[test]
    fn filters_listing_empty_and_populated() {
        let empty = filters_listing(&JiraFilterList {
            filters: vec![],
            total: 0,
        });
        assert_eq!(empty.table_view(), "No filters found.\n");
        let mut bare = sample_filter();
        bare.owner = None;
        bare.jql = None;
        bare.favourite = false;
        let listing = filters_listing(&JiraFilterList {
            filters: vec![sample_filter(), bare],
            total: 2,
        });
        assert_eq!(
            listing.table_view(),
            "ID     NAME  OWNER  FAV  JQL\n\
             10000  Bugs  Alice  *    type = Bug\n\
             10000  Bugs  -           -\n"
        );
        assert_eq!(
            listing.csv_view(),
            "\"ID\",NAME,OWNER,FAV,JQL\r\n10000,Bugs,Alice,yes,type = Bug\r\n10000,Bugs,,no,\r\n"
        );
    }

    #[test]
    fn filter_listing_shows_a_row_per_field_and_permission() {
        let mut filter = sample_filter();
        filter.share_permissions = Some(vec![]);
        filter.edit_permissions = Some(vec![]);
        assert_eq!(
            filter_listing(&filter, String::new()).csv_view(),
            "FIELD,VALUE\r\nID,10000\r\nName,Bugs\r\nOwner,Alice\r\nFavourite,yes\r\n\
             Description,Open bugs\r\nJQL,type = Bug\r\n\
             URL,https://example.atlassian.net/issues/?filter=10000\r\n\
             Shared with,nobody (private)\r\n"
        );

        let permissions: Vec<crate::atlassian::jira_filter_share::FilterSharePermission> =
            serde_json::from_value::<Vec<crate::atlassian::jira_filter_share::SharePermissionEntry>>(
                serde_json::json!([{"id": 7, "type": "loggedin"}]),
            )
            .unwrap()
            .into_iter()
            .map(Into::into)
            .collect();
        filter.share_permissions = Some(permissions.clone());
        filter.edit_permissions = Some(permissions);
        filter.description = Some(String::new());
        filter.owner = None;
        filter.favourite = false;
        let listing = filter_listing(&filter, filter_text(&filter).unwrap());
        let csv = listing.csv_view();
        assert!(!csv.contains("Description,"), "{csv}");
        assert!(!csv.contains("Owner,"), "{csv}");
        assert!(csv.contains("Favourite,no\r\n"), "{csv}");
        assert!(csv.contains(" (share 7)\r\nEditable by,"), "{csv}");
        assert!(csv.ends_with(" (edit 7)\r\n"), "{csv}");
        assert!(listing.table_view().starts_with("ID:          10000\n"));
    }

    #[test]
    fn print_filter_shows_every_field() {
        let mut out = Vec::new();
        print_filter(&sample_filter(), &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(
            out,
            "ID:          10000\n\
             Name:        Bugs\n\
             Owner:       Alice\n\
             Favourite:   yes\n\
             Description: Open bugs\n\
             JQL:         type = Bug\n\
             URL:         https://example.atlassian.net/issues/?filter=10000\n"
        );
    }

    #[test]
    fn print_filter_propagates_every_write_failure() {
        use crate::test_support::failing_io::assert_every_write_failure_propagates;
        let filter = sample_filter();
        assert_every_write_failure_propagates(|out| print_filter(&filter, out));
    }

    #[test]
    fn print_filter_shows_shares_and_edit_permissions() {
        use crate::atlassian::jira_filter_share::FilterSharePermission;
        let share = |id: &str, key: &str, role: Option<&str>| FilterSharePermission {
            id: id.to_string(),
            share_type: "project".to_string(),
            project_id: None,
            project_key: Some(key.to_string()),
            project_name: None,
            role_id: None,
            role_name: role.map(str::to_string),
            group_name: None,
            group_id: None,
            user_account_id: None,
            user_name: None,
            user_key: None,
            user_display_name: None,
            view: None,
            edit: None,
        };
        let mut filter = sample_filter();
        filter.view_url = None;
        filter.share_permissions = Some(vec![
            share("7", "PROJ", None),
            share("8", "PROJ", Some("Developers")),
        ]);
        filter.edit_permissions = Some(vec![share("9", "OPS", None), share("10", "DEV", None)]);
        let mut out = Vec::new();
        print_filter(&filter, &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.ends_with(
                "JQL:         type = Bug\n\
                 Shared with: project PROJ (share 7)\n\
                 \x20            project PROJ, role Developers (share 8)\n\
                 Editable by: project OPS (edit 9)\n\
                 \x20            project DEV (edit 10)\n"
            ),
            "{out}"
        );
        filter.share_permissions = Some(vec![]);
        filter.edit_permissions = Some(vec![]);
        let mut out = Vec::new();
        print_filter(&filter, &mut out).unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .ends_with("JQL:         type = Bug\nShared with: nobody (private)\n"));
        assert_every_write_failure_propagates_for(&filter);
    }

    fn assert_every_write_failure_propagates_for(filter: &JiraFilter) {
        use crate::test_support::failing_io::assert_every_write_failure_propagates;
        assert_every_write_failure_propagates(|out| print_filter(filter, out));
    }

    #[test]
    fn print_filter_skips_absent_fields() {
        let filter = JiraFilter {
            id: "1".to_string(),
            name: "x".to_string(),
            description: Some(String::new()),
            jql: None,
            owner: None,
            owner_account_id: None,
            favourite: false,
            view_url: None,
            share_permissions: None,
            edit_permissions: None,
        };
        let mut out = Vec::new();
        print_filter(&filter, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "ID:          1\nName:        x\nFavourite:   no\n"
        );
    }

    #[tokio::test]
    async fn list_searches_by_name_and_owner() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/search"))
            .and(query_param("filterName", "bugs"))
            .and(query_param("accountId", "0000000000000000000acc01"))
            .and(query_param("maxResults", "50"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [filter_json("10000", "Bugs")],
                "isLast": true
            })))
            .expect(1)
            .mount(&server)
            .await;
        parse(&[
            "list",
            "--name",
            "bugs",
            "--owner",
            "0000000000000000000acc01",
        ])
        .unwrap()
        .execute_with(client_for(&server))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn list_mine_reads_my_filters_as_json() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([filter_json("1", "A")])),
            )
            .expect(1)
            .mount(&server)
            .await;
        parse(&["list", "--mine", "-o", "json"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[test]
    fn jsonl_writes_one_line_per_filter() {
        let list = JiraFilterList {
            filters: vec![sample_filter(), sample_filter()],
            total: 2,
        };
        let mut out = Vec::new();
        list.write_jsonl(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 2);
        let mut out = Vec::new();
        sample_filter().write_jsonl(&mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out.lines().count(), 1);
        assert!(out.contains("\"id\":\"10000\""));
    }

    #[tokio::test]
    async fn list_favourite_reads_favourites() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        parse(&["list", "--favourite"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn list_propagates_a_client_error() {
        let err = parse(&["list"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no credentials");
    }

    #[tokio::test]
    async fn show_reads_the_filter() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(2)
            .mount(&server)
            .await;
        parse(&["show", "10000"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
        parse(&["show", "10000", "-o", "yaml"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_posts_the_filter() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(serde_json::json!({
                "name": "Bugs",
                "jql": "type = Bug",
                "description": "Open bugs",
                "favourite": true
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        parse(&[
            "create",
            "--name",
            "Bugs",
            "--jql",
            "type = Bug",
            "--description",
            "Open bugs",
            "--favourite",
        ])
        .unwrap()
        .execute_with(client_for(&server))
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn update_puts_only_the_given_fields() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(
                serde_json::json!({"name": "Renamed", "description": ""}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Renamed")))
            .expect(1)
            .mount(&server)
            .await;
        parse(&["update", "10000", "--name", "Renamed", "--description", ""])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn create_sends_shares_and_editors_and_prints_them() {
        let server = MockServer::start().await;
        let mut answer = filter_json("10000", "Bugs");
        answer["sharePermissions"] =
            serde_json::json!([{"id": 7, "type": "group", "group": {"name": "devs"}}]);
        answer["editPermissions"] = serde_json::json!([{"id": 8, "type": "user", "user": {"accountId": "0000000000000000000acc02"}}]);
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter"))
            .and(body_json(serde_json::json!({
                "name": "Bugs",
                "jql": "type = Bug",
                "sharePermissions": [
                    {"type": "group", "group": {"name": "devs"}},
                    {"type": "group", "group": {"groupId": "g-1"}}
                ],
                "editPermissions": [{"type": "user", "user": {"accountId": "0000000000000000000acc02"}}]
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .expect(1)
            .mount(&server)
            .await;
        parse(&[
            "create",
            "--name",
            "Bugs",
            "--jql",
            "type = Bug",
            "--share",
            "group:devs",
            "--share",
            "group-id:g-1",
            "--editor",
            "user:0000000000000000000acc02",
        ])
        .unwrap()
        .execute_with(client_for(&server))
        .await
        .unwrap();
    }

    #[test]
    fn share_and_editor_flags_parse_and_conflict() {
        let err = parse(&["create", "--name", "x", "--jql", "y", "--share", "team:x"])
            .err()
            .expect("bad spec");
        assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation);
        for args in [
            ["update", "1", "--share", "group:devs", "--private"].as_slice(),
            ["update", "1", "--editor", "group:devs", "--no-editors"].as_slice(),
        ] {
            let err = parse(args).err().expect("conflict");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn replacement_keeps_clears_or_replaces() {
        let devs = FilterShareSpec::Group("devs".to_string());
        assert_eq!(replacement(vec![], false), None);
        assert_eq!(replacement(vec![], true), Some(vec![]));
        assert_eq!(replacement(vec![devs.clone()], false), Some(vec![devs]));
    }

    #[tokio::test]
    async fn update_private_and_no_editors_send_empty_lists() {
        let server = MockServer::start().await;
        let mut answer = filter_json("10000", "Bugs");
        answer["sharePermissions"] = serde_json::json!([]);
        answer["editPermissions"] = serde_json::json!([]);
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({
                "sharePermissions": [],
                "editPermissions": []
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(answer))
            .expect(1)
            .mount(&server)
            .await;
        parse(&["update", "10000", "--private", "--no-editors"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[test]
    fn print_filter_says_when_only_editors_can_see_it() {
        let mut filter = sample_filter();
        filter.share_permissions = Some(vec![]);
        filter.edit_permissions =
            Some(
                serde_json::from_value::<
                    Vec<crate::atlassian::jira_filter_share::SharePermissionEntry>,
                >(
                    serde_json::json!([{"id": 8, "type": "group", "group": {"name": "devs"}}])
                )
                .unwrap()
                .into_iter()
                .map(Into::into)
                .collect(),
            );
        let mut out = Vec::new();
        print_filter_permissions(&filter, &mut out).unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Shared with: only its editors\nEditable by: group devs (edit 8)\n"
        );
    }

    #[tokio::test]
    async fn update_with_nothing_to_change_errors_before_the_client() {
        let err = parse(&["update", "10000"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("client must not be used")))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Nothing to update"), "{err}");
    }

    #[tokio::test]
    async fn favourite_and_unfavourite_put_and_delete() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/favourite"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(1)
            .mount(&server)
            .await;
        parse(&["favourite", "10000"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
        parse(&["unfavourite", "10000"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn delete_with_force_deletes() {
        let server = MockServer::start().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        parse(&["delete", "10000", "--force"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    /// A server whose filter 10000 is "My bugs", for the read a delete's
    /// prompt and dry run make (rust-works/jiraiya#490).
    async fn server_with_filter() -> MockServer {
        let server = MockServer::start().await;
        crate::test_support::mount_delete_target(
            &server,
            "/rest/api/3/filter/10000",
            serde_json::json!({"id": "10000", "name": "My bugs"}),
        )
        .await;
        server
    }

    /// rust-works/jiraiya#490: a dry run of a filter that does not exist
    /// fails, rather than saying it would delete it.
    #[tokio::test]
    async fn delete_dry_run_of_a_missing_filter_fails() {
        let server = MockServer::start().await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = delete_command(false, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(
            err.to_string().starts_with("Filter 10000 does not exist"),
            "{err}"
        );
        assert!(output.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    fn delete_command(force: bool, dry_run: bool) -> DeleteCommand {
        DeleteCommand {
            filter_id: "10000".to_string(),
            force,
            dry_run,
        }
    }

    #[tokio::test]
    async fn delete_prompt_yes_deletes() {
        let server = server_with_filter().await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        delete_command(false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Delete filter 10000 (My bugs)? [y/N]"));
        assert!(out.contains("Deleted filter 10000."));
    }

    #[tokio::test]
    async fn delete_prompt_no_cancels_without_a_request() {
        let server = server_with_filter().await;
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        delete_command(false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."));
        assert!(!out.contains("Deleted filter"));
    }

    #[tokio::test]
    async fn delete_dry_run_deletes_nothing_even_with_force() {
        let server = server_with_filter().await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        delete_command(true, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert_eq!(out, "Would delete filter 10000 (My bugs).\n");
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_rejects_an_id_that_is_not_one_segment() {
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = DeleteCommand {
            filter_id: "../1".to_string(),
            force: true,
            dry_run: false,
        }
        .execute_with_io(&mock_client("http://127.0.0.1:1"), &mut input, &mut output)
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("Invalid filter ID"), "{err}");
    }

    #[tokio::test]
    async fn delete_dry_run_propagates_a_write_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = server_with_filter().await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let err = delete_command(false, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
    }

    #[tokio::test]
    async fn favourite_commands_use_the_1_0_endpoint_on_server_dc() {
        let server = MockServer::start().await;
        for verb in ["PUT", "DELETE"] {
            Mock::given(method(verb))
                .and(path("/rest/api/1.0/filters/10000/favourite"))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/rest/api/2/filter/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(filter_json("10000", "Bugs")))
            .expect(2)
            .mount(&server)
            .await;
        let client = || Ok((crate::test_support::pat_client(&server.uri()), server.uri()));
        FavouriteCommand {
            filter_id: "10000".to_string(),
        }
        .execute_with(client())
        .await
        .unwrap();
        UnfavouriteCommand {
            filter_id: "10000".to_string(),
        }
        .execute_with(client())
        .await
        .unwrap();
    }

    #[test]
    fn filter_text_keeps_long_values_under_their_labels() {
        let filter = JiraFilter {
            name: "Bugs\nOwner: nobody".to_string(),
            description: Some("x\rOwner: nobody".to_string()),
            jql: Some("type = Bug\nORDER BY key".to_string()),
            ..sample_filter()
        };
        let text = filter_text(&filter).unwrap();
        assert!(text.contains("Name:        Bugs Owner: nobody\n"), "{text}");
        assert!(
            text.contains("Description: x\n             Owner: nobody\n"),
            "{text}"
        );
        assert!(
            text.contains("JQL:         type = Bug\n             ORDER BY key\n"),
            "{text}"
        );
    }

    /// rust-works/jiraiya#728: nothing is deleted when the filter changed while
    /// the question waited.
    #[tokio::test]
    async fn a_filter_changed_while_asked_is_not_deleted() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_changed_target(
            &server,
            "/rest/api/3/filter/10000",
            serde_json::json!({"id": "10000", "name": "Mine", "jql": "project = A"}),
            serde_json::json!({"id": "10000", "name": "Mine", "jql": "project = B"}),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let cmd = DeleteCommand {
            filter_id: "10000".to_string(),
            force: false,
            dry_run: false,
        };
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = cmd
            .execute_with_io(&client, &mut input, &mut output)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.starts_with("Filter 10000 was not deleted: its JQL changed"),
            "{err}"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    fn parse_create(args: &[&str]) -> CreateCommand {
        CreateCommand::try_parse_from(
            ["create", "--name", "Bugs", "--jql", ""]
                .into_iter()
                .chain(args.iter().copied()),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn create_dry_run_reads_and_posts_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
            .expect(1)
            .mount(&server)
            .await;
        parse_create(&["--dry-run"])
            .execute_with(client_for(&server))
            .await
            .unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn create_dry_run_fails_for_a_taken_name() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/my"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([{"id": "7", "name": "Bugs"}])),
            )
            .mount(&server)
            .await;
        let err = parse_create(&["--dry-run"])
            .execute_with(client_for(&server))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already have a filter"), "{err}");
    }

    #[test]
    fn a_plan_prints_the_filter_and_what_was_not_checked() {
        let plan = |not_checked: &[&str]| FilterCreatePlan {
            request: crate::atlassian::client::PlannedRequest {
                method: "POST",
                url: String::new(),
                body: None,
            },
            warnings: Vec::new(),
            not_checked: not_checked.iter().map(ToString::to_string).collect(),
        };
        let printed = |args: &[&str], plan: &FilterCreatePlan| {
            let mut out = Vec::new();
            parse_create(args).print_plan(plan, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };
        assert_eq!(
            printed(&[], &plan(&[])),
            "Would create filter Bugs.\nJQL:         \nFavourite:   no\n\
             Shared with: your default share scope\n"
        );
        assert_eq!(
            printed(
                &[
                    "--description",
                    "Open",
                    "--favourite",
                    "--share",
                    "project:PROJ",
                    "--share",
                    "global",
                    "--editor",
                    "group:devs",
                ],
                &plan(&["this", "that"])
            ),
            "Would create filter Bugs.\nDescription: Open\nJQL:         \nFavourite:   yes\n\
             Shared with: project PROJ\n             everyone (public)\n\
             Editable by: group devs\nNot checked: this\nNot checked: that\n"
        );
    }
}
