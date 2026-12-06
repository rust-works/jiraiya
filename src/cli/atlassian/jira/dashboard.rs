//! CLI commands for JIRA Cloud dashboards.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_dashboard::{
    DashboardListScope, JiraDashboard, JiraDashboardGadget, JiraDashboardGadgetList,
    JiraDashboardList,
};
use crate::cli::atlassian::format::{
    print_listing, write_items_jsonl, write_scalar_jsonl, Cell, Column, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_writeln};

/// Lists, searches and inspects JIRA Cloud dashboards and their gadgets.
#[derive(Parser)]
pub struct DashboardCommand {
    /// The dashboard subcommand to execute.
    #[command(subcommand)]
    pub command: DashboardSubcommands,
}

/// Dashboard subcommands.
#[derive(Subcommand)]
pub enum DashboardSubcommands {
    /// Lists or searches dashboards: all visible ones, yours, or your favourites (mirrors the `jira_dashboard_list` MCP tool).
    List(ListCommand),
    /// Shows one dashboard with its metadata, shares and gadgets (mirrors the `jira_dashboard_get` MCP tool).
    Show(ShowCommand),
    /// Lists the gadgets on one dashboard (mirrors the `jira_dashboard_gadgets` MCP tool).
    Gadgets(GadgetsCommand),
}

impl DashboardCommand {
    /// Executes the dashboard command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            DashboardSubcommands::List(cmd) => cmd.execute().await,
            DashboardSubcommands::Show(cmd) => cmd.execute().await,
            DashboardSubcommands::Gadgets(cmd) => cmd.execute().await,
        }
    }

    /// Dispatches against an injected client result, so tests drive the
    /// dispatch without mutating process-global env.
    #[cfg(test)]
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        match self.command {
            DashboardSubcommands::List(cmd) => cmd.execute_with(client).await,
            DashboardSubcommands::Show(cmd) => cmd.execute_with(client).await,
            DashboardSubcommands::Gadgets(cmd) => cmd.execute_with(client).await,
        }
    }
}

/// Lists or searches dashboards.
#[derive(Parser)]
pub struct ListCommand {
    /// Lists only the dashboards you own.
    #[arg(long, conflicts_with_all = ["favourite", "name", "owner"])]
    pub mine: bool,

    /// Lists only your favourite dashboards.
    #[arg(long, conflicts_with_all = ["name", "owner"])]
    pub favourite: bool,

    /// Lists dashboards whose name contains this text.
    #[arg(long, value_name = "TEXT")]
    pub name: Option<String>,

    /// Lists dashboards owned by this account ID (from `jira user search`).
    #[arg(long, value_name = "ACCOUNT_ID")]
    pub owner: Option<String>,

    /// Maximum number of dashboards, 0 for unlimited.
    #[arg(long, default_value_t = 50)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Fetches and displays dashboards.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let scope = list_scope(self.mine, self.favourite, self.name, self.owner);
        let dashboards = client.get_dashboards(&scope, self.limit).await?;
        print_listing(&dashboards, &self.output, || {
            dashboards_listing(&dashboards)
        })
    }
}

/// The listing the `list` flags ask for. Clap keeps `--mine`, `--favourite`
/// and `--name`/`--owner` apart.
fn list_scope(
    mine: bool,
    favourite: bool,
    name: Option<String>,
    owner_account_id: Option<String>,
) -> DashboardListScope {
    if mine {
        DashboardListScope::Mine
    } else if favourite {
        DashboardListScope::Favourite
    } else {
        DashboardListScope::Search {
            name,
            owner_account_id,
        }
    }
}

/// Shows one dashboard with its gadgets.
#[derive(Parser)]
pub struct ShowCommand {
    /// Dashboard ID (from `dashboard list`).
    /// Also takes the dashboard's URL.
    #[arg(value_parser = pasted_url::dashboard_id)]
    pub dashboard_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShowCommand {
    /// Fetches and displays the dashboard with its gadgets.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let dashboard = client.get_dashboard(&self.dashboard_id).await?;
        let text = dashboard_text(&dashboard)?;
        print_listing(&dashboard, &self.output, || {
            dashboard_listing(&dashboard, text)
        })
    }
}

/// Lists the gadgets on one dashboard.
#[derive(Parser)]
pub struct GadgetsCommand {
    /// Dashboard ID (from `dashboard list`).
    /// Also takes the dashboard's URL.
    #[arg(value_parser = pasted_url::dashboard_id)]
    pub dashboard_id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GadgetsCommand {
    /// Fetches and displays the dashboard's gadgets.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result.
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let gadgets = client.get_dashboard_gadgets(&self.dashboard_id).await?;
        print_listing(&gadgets, &self.output, || gadgets_listing(&gadgets))
    }
}

impl JsonlSerialize for JiraDashboardList {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_items_jsonl(self.dashboards.iter(), out)
    }
}

impl JsonlSerialize for JiraDashboard {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

impl JsonlSerialize for JiraDashboardGadgetList {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_items_jsonl(self.gadgets.iter(), out)
    }
}

/// The dashboards as a listing: ID, name, owner, favourite (`*` in `table`),
/// and description.
fn dashboards_listing(list: &JiraDashboardList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("NAME"),
        Column::new("OWNER"),
        Column::new("FAV"),
        Column::new("DESCRIPTION"),
    ];
    let rows = list.dashboards.iter().map(|d| {
        let favourite = if d.favourite {
            Cell::new("yes").shown_as("*")
        } else {
            Cell::new("no").shown_as("")
        };
        vec![
            Cell::new(&d.id),
            Cell::new(&d.name),
            Cell::optional(d.owner.as_deref()),
            favourite,
            Cell::optional(d.description.as_deref()),
        ]
    });
    Listing::new(Table::new(columns).without_rule().rows(rows)).empty_text("No dashboards found.")
}

/// Formats one share or edit permission for display, omitting the ID suffix
/// when Jira did not return one (e.g. the built-in System Dashboard).
fn format_permission(who: &str, kind: &str, id: &str) -> String {
    if id.is_empty() {
        who.to_string()
    } else {
        format!("{who} ({kind} {id})")
    }
}

/// Formats a gadget's module key or URI, if either is present.
fn gadget_module(gadget: &JiraDashboardGadget) -> Option<&str> {
    gadget
        .module_key
        .as_deref()
        .filter(|s| !s.is_empty())
        .or_else(|| gadget.uri.as_deref().filter(|s| !s.is_empty()))
}

/// Summarises one gadget as a single line for `dashboard show`.
fn format_gadget_summary(gadget: &JiraDashboardGadget) -> String {
    let mut parts = Vec::new();
    let title = terminal::line(&gadget.title);
    if title.is_empty() {
        parts.push(format!("#{}", gadget.id));
    } else {
        parts.push(format!("{title} (#{})", gadget.id));
    }
    if let Some(pos) = &gadget.position {
        parts.push(format!("row {}, col {}", pos.row, pos.column));
    }
    if let Some(color) = gadget.color.as_deref().filter(|c| !c.is_empty()) {
        parts.push(terminal::line(color));
    }
    if let Some(module) = gadget_module(gadget) {
        parts.push(terminal::line(module));
    }
    parts.join(" — ")
}

/// One dashboard: `table` shows `text` (see [`dashboard_text`]); `csv` and
/// `plain` show one row per field, permission and gadget.
fn dashboard_listing(dashboard: &JiraDashboard, text: String) -> Listing {
    let mut fields = vec![
        ("ID", dashboard.id.clone()),
        ("Name", dashboard.name.clone()),
    ];
    fields.extend(dashboard.owner.clone().map(|owner| ("Owner", owner)));
    fields.push((
        "Favourite",
        if dashboard.favourite { "yes" } else { "no" }.to_string(),
    ));
    if let Some(popularity) = dashboard.popularity {
        fields.push(("Popularity", popularity.to_string()));
    }
    let optional = [
        ("Description", &dashboard.description),
        ("URL", &dashboard.view_url),
    ];
    for (name, value) in optional {
        fields.extend(
            value
                .clone()
                .filter(|v| !v.is_empty())
                .map(|value| (name, value)),
        );
    }
    if dashboard
        .share_permissions
        .as_ref()
        .is_some_and(Vec::is_empty)
    {
        fields.push(("Shared with", nobody_shared_with(dashboard).to_string()));
    }
    for share in dashboard.share_permissions.iter().flatten() {
        fields.push((
            "Shared with",
            format_permission(&share.describe(), "share", &share.id),
        ));
    }
    for edit in dashboard.edit_permissions.iter().flatten() {
        fields.push((
            "Editable by",
            format_permission(&edit.describe(), "edit", &edit.id),
        ));
    }
    if let Some(gadgets) = &dashboard.gadgets {
        if gadgets.is_empty() {
            fields.push(("Gadgets", "none".to_string()));
        } else {
            for gadget in gadgets {
                fields.push(("Gadget", format_gadget_summary(gadget)));
            }
        }
    }
    Listing::new(Table::fields(fields)).text(text)
}

/// One dashboard as the labelled lines `table` shows.
fn dashboard_text(dashboard: &JiraDashboard) -> Result<String> {
    let mut text = Vec::new();
    print_dashboard(dashboard, &mut text)?;
    Ok(String::from_utf8_lossy(&text).into_owned())
}

/// Prints one dashboard as labelled lines.
fn print_dashboard(dashboard: &JiraDashboard, out: &mut dyn std::io::Write) -> Result<()> {
    safe_writeln!(out, "ID:          {}", dashboard.id)?;
    safe_writeln!(out, "Name:        {}", terminal::line(&dashboard.name))?;
    if let Some(owner) = &dashboard.owner {
        safe_writeln!(out, "Owner:       {}", terminal::line(owner))?;
    }
    safe_writeln!(
        out,
        "Favourite:   {}",
        if dashboard.favourite { "yes" } else { "no" }
    )?;
    if let Some(popularity) = dashboard.popularity {
        safe_writeln!(out, "Popularity:  {popularity}")?;
    }
    if let Some(description) = dashboard.description.as_deref().filter(|d| !d.is_empty()) {
        let description = terminal::indented(description, 13);
        safe_writeln!(out, "Description: {description}")?;
    }
    if let Some(url) = &dashboard.view_url {
        safe_writeln!(out, "URL:         {url}")?;
    }
    print_dashboard_permissions(dashboard, out)?;
    if let Some(gadgets) = &dashboard.gadgets {
        if gadgets.is_empty() {
            safe_writeln!(out, "Gadgets:     none")?;
        } else {
            for (i, gadget) in gadgets.iter().enumerate() {
                let label = if i == 0 { "Gadgets:" } else { "" };
                safe_writeln!(out, "{label:<12} {}", format_gadget_summary(gadget))?;
            }
        }
    }
    Ok(())
}

/// Who sees a dashboard that has no share permissions.
fn nobody_shared_with(dashboard: &JiraDashboard) -> &'static str {
    let has_editors = dashboard
        .edit_permissions
        .as_ref()
        .is_some_and(|e| !e.is_empty());
    if has_editors {
        "only its editors"
    } else {
        "nobody (private)"
    }
}

/// Prints who a dashboard is shared with and who else can edit it.
fn print_dashboard_permissions(
    dashboard: &JiraDashboard,
    out: &mut dyn std::io::Write,
) -> Result<()> {
    if let Some(shares) = &dashboard.share_permissions {
        if shares.is_empty() {
            safe_writeln!(out, "Shared with: {}", nobody_shared_with(dashboard))?;
        }
        for (i, share) in shares.iter().enumerate() {
            let label = if i == 0 { "Shared with:" } else { "" };
            let who = terminal::line(&share.describe());
            safe_writeln!(
                out,
                "{label:<12} {}",
                format_permission(&who, "share", &share.id)
            )?;
        }
    }
    for (i, edit) in dashboard.edit_permissions.iter().flatten().enumerate() {
        let label = if i == 0 { "Editable by:" } else { "" };
        let who = terminal::line(&edit.describe());
        safe_writeln!(
            out,
            "{label:<12} {}",
            format_permission(&who, "edit", &edit.id)
        )?;
    }
    Ok(())
}

/// The gadgets of a dashboard as a listing: ID, title, row, column, colour,
/// and module key (or URI).
fn gadgets_listing(list: &JiraDashboardGadgetList) -> Listing {
    let columns = [
        Column::new("ID"),
        Column::new("TITLE"),
        Column::new("ROW"),
        Column::new("COL"),
        Column::new("COLOR"),
        Column::new("MODULE"),
    ];
    let rows = list.gadgets.iter().map(|g| {
        let row = g.position.as_ref().map(|p| p.row.to_string());
        let col = g.position.as_ref().map(|p| p.column.to_string());
        vec![
            Cell::new(g.id.to_string()),
            Cell::new(&g.title),
            Cell::optional(row.as_deref()),
            Cell::optional(col.as_deref()),
            Cell::optional(g.color.as_deref()),
            Cell::optional(gadget_module(g)),
        ]
    });
    Listing::new(Table::new(columns).without_rule().rows(rows)).empty_text("No gadgets found.")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::auth::AtlassianCredentials;
    use crate::atlassian::jira_dashboard::JiraDashboardGadgetPosition;
    use crate::atlassian::jira_filter_share::FilterSharePermission;
    use crate::cli::atlassian::format::Columnar;
    use crate::cli::atlassian::helpers::create_client_from;
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn parse(args: &[&str]) -> Result<DashboardCommand, clap::Error> {
        DashboardCommand::try_parse_from(std::iter::once("dashboard").chain(args.iter().copied()))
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

    #[test]
    fn clap_list_flags_and_conflicts() {
        let cmd = parse(&["list"]).unwrap();
        assert!(matches!(
            cmd.command,
            DashboardSubcommands::List(ListCommand {
                mine: false,
                favourite: false,
                name: None,
                owner: None,
                limit: 50,
                output: OutputFormat::Table,
            })
        ));

        let cmd = parse(&["list", "--name", "Ops", "--owner", "acc-1", "--limit", "0"]).unwrap();
        let DashboardSubcommands::List(list) = cmd.command else {
            panic!("expected List");
        };
        assert_eq!(list.name.as_deref(), Some("Ops"));
        assert_eq!(list.owner.as_deref(), Some("acc-1"));
        assert_eq!(list.limit, 0);

        assert!(parse(&["list", "--mine", "--favourite"]).is_err());
        assert!(parse(&["list", "--mine", "--name", "x"]).is_err());
        assert!(parse(&["list", "--favourite", "--owner", "acc-1"]).is_err());
    }

    #[test]
    fn clap_show_and_gadgets_accept_pasted_urls() {
        let cmd = parse(&[
            "show",
            "https://example.atlassian.net/jira/dashboards/10000",
        ])
        .unwrap();
        let DashboardSubcommands::Show(show) = cmd.command else {
            panic!("expected Show");
        };
        assert_eq!(show.dashboard_id, "10000");

        let cmd = parse(&[
            "gadgets",
            "https://example.atlassian.net/secure/Dashboard.jspa?selectPageId=10001",
        ])
        .unwrap();
        let DashboardSubcommands::Gadgets(gadgets) = cmd.command else {
            panic!("expected Gadgets");
        };
        assert_eq!(gadgets.dashboard_id, "10001");
        let _ = pasted_url::take_parsed_urls();
    }

    #[test]
    fn list_scope_selects_expected_variant() {
        assert_eq!(
            list_scope(true, false, None, None),
            DashboardListScope::Mine
        );
        assert_eq!(
            list_scope(false, true, None, None),
            DashboardListScope::Favourite
        );
        assert_eq!(
            list_scope(false, false, Some("Ops".into()), Some("acc-1".into())),
            DashboardListScope::Search {
                name: Some("Ops".into()),
                owner_account_id: Some("acc-1".into()),
            }
        );
    }

    #[test]
    fn dashboards_listing_and_jsonl_formatting() {
        let empty = JiraDashboardList {
            dashboards: vec![],
            total: 0,
        };
        assert!(dashboards_listing(&empty)
            .rendered(Columnar::Table)
            .0
            .contains("No dashboards found."));

        let list = JiraDashboardList {
            dashboards: vec![
                JiraDashboard {
                    id: "10000".into(),
                    name: "System Dashboard".into(),
                    description: Some("Default overview".into()),
                    owner: Some("Alice".into()),
                    owner_account_id: Some("acc-1".into()),
                    favourite: true,
                    popularity: Some(2),
                    view_url: None,
                    share_permissions: None,
                    edit_permissions: None,
                    gadgets: None,
                },
                JiraDashboard {
                    id: "10001".into(),
                    name: "Team".into(),
                    description: None,
                    owner: None,
                    owner_account_id: None,
                    favourite: false,
                    popularity: None,
                    view_url: None,
                    share_permissions: None,
                    edit_permissions: None,
                    gadgets: None,
                },
            ],
            total: 2,
        };
        let rendered = dashboards_listing(&list).rendered(Columnar::Table).0;
        assert!(rendered.contains("System Dashboard"));
        assert!(rendered.contains('*'));
        assert!(rendered.contains("Default overview"));

        let mut buf = Vec::new();
        list.write_jsonl(&mut buf).unwrap();
        let jsonl = String::from_utf8(buf).unwrap();
        assert_eq!(jsonl.lines().count(), 2);
    }

    #[test]
    fn dashboard_text_and_listing_cover_permissions_and_gadgets() {
        let mut dashboard = JiraDashboard {
            id: "10000".into(),
            name: "Ops".into(),
            description: Some("Line 1\nLine 2".into()),
            owner: Some("Alice".into()),
            owner_account_id: Some("acc-1".into()),
            favourite: true,
            popularity: Some(5),
            view_url: Some("https://example.atlassian.net/jira/dashboards/10000".into()),
            share_permissions: Some(vec![
                FilterSharePermission {
                    id: String::new(),
                    share_type: "global".into(),
                    project_id: None,
                    project_key: None,
                    project_name: None,
                    role_id: None,
                    role_name: None,
                    group_name: None,
                    group_id: None,
                    user_account_id: None,
                    user_name: None,
                    user_key: None,
                    user_display_name: None,
                    view: None,
                    edit: None,
                },
                FilterSharePermission {
                    id: "10".into(),
                    share_type: "authenticated".into(),
                    project_id: None,
                    project_key: None,
                    project_name: None,
                    role_id: None,
                    role_name: None,
                    group_name: None,
                    group_id: None,
                    user_account_id: None,
                    user_name: None,
                    user_key: None,
                    user_display_name: None,
                    view: None,
                    edit: None,
                },
            ]),
            edit_permissions: Some(vec![FilterSharePermission {
                id: "20".into(),
                share_type: "group".into(),
                project_id: None,
                project_key: None,
                project_name: None,
                role_id: None,
                role_name: None,
                group_name: Some("devs".into()),
                group_id: None,
                user_account_id: None,
                user_name: None,
                user_key: None,
                user_display_name: None,
                view: None,
                edit: None,
            }]),
            gadgets: Some(vec![
                JiraDashboardGadget {
                    id: 1,
                    title: "Assigned to Me".into(),
                    module_key: Some("com.atlassian.jira.gadgets:assigned".into()),
                    uri: None,
                    color: Some("blue".into()),
                    position: Some(JiraDashboardGadgetPosition { row: 0, column: 0 }),
                },
                JiraDashboardGadget {
                    id: 2,
                    title: String::new(),
                    module_key: None,
                    uri: Some("https://example.atlassian.net/g.xml".into()),
                    color: None,
                    position: None,
                },
            ]),
        };

        let text = dashboard_text(&dashboard).unwrap();
        assert!(text.contains("ID:          10000"));
        assert!(text.contains("Popularity:  5"));
        assert!(text.contains("everyone (public)\n"));
        assert!(text.contains("all logged-in users (share 10)"));
        assert!(text.contains("group devs (edit 20)"));
        assert!(text.contains("Assigned to Me (#1) — row 0, col 0 — blue"));
        assert!(text.contains("#2 — https://example.atlassian.net/g.xml"));

        let csv = dashboard_listing(&dashboard, text)
            .rendered(Columnar::Csv)
            .0;
        assert!(csv.contains("Popularity,5"));
        assert!(csv.contains("Gadget,"));

        let mut buf = Vec::new();
        dashboard.write_jsonl(&mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap().lines().count(), 1);

        // Private / editor-only and empty gadgets branches.
        dashboard.favourite = false;
        dashboard.share_permissions = Some(vec![]);
        dashboard.gadgets = Some(vec![]);
        let text_editors = dashboard_text(&dashboard).unwrap();
        assert!(text_editors.contains("Shared with: only its editors"));
        assert!(text_editors.contains("Gadgets:     none"));
        let plain = dashboard_listing(&dashboard, text_editors)
            .rendered(Columnar::Plain)
            .0;
        assert!(plain.contains("only its editors"));
        assert!(plain.contains("none"));

        dashboard.edit_permissions = Some(vec![]);
        assert_eq!(nobody_shared_with(&dashboard), "nobody (private)");
    }

    #[test]
    fn gadgets_listing_and_jsonl_formatting() {
        let empty = JiraDashboardGadgetList {
            dashboard_id: "10000".into(),
            gadgets: vec![],
            total: 0,
        };
        assert!(gadgets_listing(&empty)
            .rendered(Columnar::Table)
            .0
            .contains("No gadgets found."));

        let list = JiraDashboardGadgetList {
            dashboard_id: "10000".into(),
            gadgets: vec![JiraDashboardGadget {
                id: 101,
                title: "Filter Results".into(),
                module_key: Some("mod:filter".into()),
                uri: None,
                color: Some("green".into()),
                position: Some(JiraDashboardGadgetPosition { row: 1, column: 2 }),
            }],
            total: 1,
        };
        let rendered = gadgets_listing(&list).rendered(Columnar::Table).0;
        assert!(rendered.contains("Filter Results"));
        assert!(rendered.contains("mod:filter"));

        let mut buf = Vec::new();
        list.write_jsonl(&mut buf).unwrap();
        assert_eq!(String::from_utf8(buf).unwrap().lines().count(), 1);
    }

    #[tokio::test]
    async fn execute_with_dispatches_list_show_and_gadgets() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard"))
            .and(query_param("filter", "my"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "startAt": 0,
                "maxResults": 50,
                "total": 1,
                "dashboards": [{"id": "10000", "name": "Mine"}]
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "id": "10000",
                "name": "Mine"
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/dashboard/10000/gadget"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "gadgets": [{"id": 1, "title": "Intro"}]
            })))
            .expect(2)
            .mount(&server)
            .await;

        parse(&["list", "--mine", "-o", "json"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
        parse(&["show", "10000", "-o", "yaml"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
        parse(&["gadgets", "10000", "-o", "table"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }
}
