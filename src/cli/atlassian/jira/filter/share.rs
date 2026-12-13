//! `jira filter share`: who a saved JIRA filter is shared with or editable
//! by, and your default share scope for new filters.

use anyhow::Result;
use clap::{ArgGroup, Parser, Subcommand};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_filter_share::{
    DefaultShareScope, FilterShareList, FilterShareSpec, ShareScope,
};
use crate::cli::atlassian::format::{
    print_listing, write_items_jsonl, write_scalar_jsonl, Cell, JsonlSerialize, Listing,
    OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages who a saved filter is shared with.
#[derive(Parser)]
pub struct ShareCommand {
    /// The share subcommand to execute.
    #[command(subcommand)]
    pub command: ShareSubcommands,
}

/// Filter share subcommands.
#[derive(Subcommand)]
pub enum ShareSubcommands {
    /// Lists who a filter is shared with, or with `--edit` who else can edit it (mirrors the `jira_filter_share_list` MCP tool).
    List(ShareListCommand),
    /// Shares a filter with a project, project role, group, user, every logged-in user or everyone, or with `--edit` lets one edit it (mirrors the `jira_filter_share_add` MCP tool).
    ///
    /// Name the target with `--share SPEC` or `--editor SPEC`, as `filter
    /// create` does, or with the flag for its kind. A share with every
    /// logged-in user or everyone replaces the filter's other shares.
    Add(ShareAddCommand),
    /// Removes one of a filter's share or edit permissions; on Server/Data Center a share that lets edit takes the edit with it (mirrors the `jira_filter_share_remove` MCP tool).
    Remove(ShareRemoveCommand),
    /// Shows or sets your default share scope for new filters and dashboards (mirrors the `jira_filter_share_default` MCP tool).
    Default(ShareDefaultCommand),
}

impl ShareCommand {
    /// Executes the share command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            ShareSubcommands::List(cmd) => cmd.execute().await,
            ShareSubcommands::Add(cmd) => cmd.execute().await,
            ShareSubcommands::Remove(cmd) => cmd.execute().await,
            ShareSubcommands::Default(cmd) => cmd.execute().await,
        }
    }

    /// Dispatches against an injected client result (issue #950 DI seam).
    #[cfg(test)]
    pub(super) async fn execute_with(
        self,
        client: Result<(AtlassianClient, String)>,
    ) -> Result<()> {
        match self.command {
            ShareSubcommands::List(cmd) => cmd.execute_with(client).await,
            ShareSubcommands::Add(cmd) => cmd.execute_with(client).await,
            ShareSubcommands::Remove(cmd) => cmd.execute_with(client).await,
            ShareSubcommands::Default(cmd) => cmd.execute_with(client).await,
        }
    }
}

/// Lists a filter's share permissions, or its edit permissions.
#[derive(Parser)]
pub struct ShareListCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Lists who besides the owner can edit the filter instead.
    #[arg(long)]
    pub edit: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShareListCommand {
    /// Fetches and displays the share permissions.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let shares = if self.edit {
            client.get_filter_edit_permissions(&self.filter_id).await?
        } else {
            client.get_filter_share_permissions(&self.filter_id).await?
        };
        print_listing(&shares, &self.output, || shares_listing(&shares, self.edit))
    }
}

/// Shares a filter with one project, project role, group or user, with every
/// logged-in user, or with everyone; or, with `--edit` or `--editor`, lets one
/// project, project role, group or user edit it. Only the filter's owner can.
#[derive(Parser)]
#[command(group(
    ArgGroup::new("target")
        .required(true)
        .args(["share", "editor", "project", "group", "group_id", "user", "authenticated", "global"])
))]
pub struct ShareAddCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Shares with SPEC: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID, user:ACCOUNT_ID, authenticated or global.
    /// KEY may be the project's URL. `authenticated` and `global` replace the filter's other shares.
    #[arg(long, value_name = "SPEC", value_parser = pasted_url::share_spec)]
    pub share: Option<FilterShareSpec>,

    /// Lets SPEC edit the filter, as `--share SPEC --edit` does: project:KEY, project:KEY:ROLE, group:NAME, group-id:ID or user:ACCOUNT_ID.
    /// KEY may be the project's URL.
    #[arg(long, value_name = "SPEC", value_parser = pasted_url::share_spec)]
    pub editor: Option<FilterShareSpec>,

    /// Shares with this project (key or ID), or with one role in it with `--role`.
    /// Also takes the project's URL.
    #[arg(long, value_name = "KEY", value_parser = pasted_url::project_key)]
    pub project: Option<String>,

    /// Shares with this role (name or ID) of `--project` instead of the whole project.
    #[arg(
        long,
        value_name = "ROLE",
        requires = "project",
        conflicts_with_all = ["share", "editor", "group", "group_id", "user", "authenticated", "global"]
    )]
    pub role: Option<String>,

    /// Shares with this group, by name.
    #[arg(long, value_name = "NAME")]
    pub group: Option<String>,

    /// Shares with this group, by ID.
    #[arg(long, value_name = "ID")]
    pub group_id: Option<String>,

    /// Shares with this user (an account ID, or on Server/Data Center a user name, from `jira user search`).
    #[arg(long, value_name = "USER")]
    pub user: Option<String>,

    /// Shares with every logged-in user, replacing the filter's other shares.
    #[arg(long)]
    pub authenticated: bool,

    /// Shares with everyone, including anonymous users, replacing the filter's other shares (most sites refuse it).
    #[arg(long)]
    pub global: bool,

    /// Lets the target edit the filter (and so see it) instead of only see it.
    #[arg(long, conflicts_with_all = ["authenticated", "global"])]
    pub edit: bool,

    /// Output format of the filter's share (or edit) permissions afterwards.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShareAddCommand {
    /// Adds the share permission.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let spec = self.spec();
        let edit = self.edit || self.editor.is_some();
        let shares = if edit {
            client
                .add_filter_edit_permission(&self.filter_id, &spec)
                .await?
        } else {
            client
                .add_filter_share_permission(&self.filter_id, &spec)
                .await?
        };
        print_listing(&shares, &self.output, || added_listing(&shares, edit))
    }

    /// The target the flags name. Clap requires exactly one, and `--role`
    /// only with `--project`.
    fn spec(&self) -> FilterShareSpec {
        if let Some(spec) = self.share.as_ref().or(self.editor.as_ref()) {
            spec.clone()
        } else if let Some(project) = &self.project {
            FilterShareSpec::Project {
                project: project.clone(),
                role: self.role.clone(),
            }
        } else if let Some(group) = &self.group {
            FilterShareSpec::Group(group.clone())
        } else if let Some(group_id) = &self.group_id {
            FilterShareSpec::GroupId(group_id.clone())
        } else if let Some(user) = &self.user {
            FilterShareSpec::User(user.clone())
        } else if self.authenticated {
            FilterShareSpec::Authenticated
        } else {
            FilterShareSpec::Global
        }
    }
}

/// Removes one of a filter's share permissions, or with `--edit` one of its
/// edit permissions. Only the filter's owner can.
#[derive(Parser)]
pub struct ShareRemoveCommand {
    /// Filter ID (from `filter list`).
    /// Also takes the filter's URL.
    #[arg(value_parser = pasted_url::filter_id)]
    pub filter_id: String,

    /// Share permission ID (from `filter share list`), or edit permission ID
    /// with `--edit` (from `filter share list --edit`). Jira renumbers a
    /// filter's permissions whenever they change.
    pub permission_id: String,

    /// Removes an edit permission instead of a share. On Server/Data Center an
    /// edit permission is a share that also lets edit, so the target loses
    /// the view it gave too.
    #[arg(long)]
    pub edit: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without changing anything.
    #[arg(long)]
    pub dry_run: bool,
}

impl ShareRemoveCommand {
    /// Removes the share permission.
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
    ///
    /// Reads the filter's current permissions first: Jira answers a delete of
    /// a share ID the filter does not have with success, so a stale ID would
    /// otherwise report a removal that never happened.
    async fn execute_with_io(
        self,
        client: &AtlassianClient,
        reader: &mut (dyn std::io::BufRead + Send),
        writer: &mut (dyn std::io::Write + Send),
    ) -> Result<()> {
        let (permission, noun) = if self.edit {
            let found = client
                .find_filter_edit_permission(&self.filter_id, &self.permission_id)
                .await?;
            (found, "edit permission")
        } else {
            let found = client
                .find_filter_share_permission(&self.filter_id, &self.permission_id)
                .await?;
            (found, "share")
        };
        let what = format!(
            "{noun} {} ({}) from filter {}",
            permission.id,
            terminal::line(&permission.describe()),
            self.filter_id
        );
        if !self.force || self.dry_run {
            let prompt = format!("Remove {what}? [y/N] ");
            let dry_run_message = format!("Would remove {what}.");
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
            // A change to the filter's shares while the prompt waited
            // renumbers them, so the ID may now name another share. Removing
            // an edit permission makes this check itself.
            if !self.edit {
                let current = client
                    .find_filter_share_permission(&self.filter_id, &self.permission_id)
                    .await?;
                if !current.same_share(&permission) {
                    anyhow::bail!(
                        "Filter {}'s shares changed while waiting: share {} is now {}. Nothing \
                         was removed; list them again for the current IDs.",
                        self.filter_id,
                        self.permission_id,
                        current.describe()
                    );
                }
            }
        }

        if self.edit {
            client
                .remove_filter_edit_permission(&self.filter_id, &permission)
                .await?;
        } else {
            client
                .delete_filter_share_permission(&self.filter_id, &self.permission_id)
                .await?;
        }
        safe_writeln!(writer, "Removed {what}.")?;
        Ok(())
    }
}

/// Shows your default share scope for new filters and dashboards, or sets it
/// with `--set`.
#[derive(Parser)]
pub struct ShareDefaultCommand {
    /// Sets the default share scope instead of showing it.
    #[arg(long, value_enum, value_name = "SCOPE")]
    pub set: Option<ShareScope>,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ShareDefaultCommand {
    /// Reads or sets the default share scope.
    pub async fn execute(self) -> Result<()> {
        self.execute_with(create_client()).await
    }

    /// Runs against an injected client result (issue #950 DI seam).
    async fn execute_with(self, client: Result<(AtlassianClient, String)>) -> Result<()> {
        let (client, _instance_url) = client?;
        let scope = match self.set {
            Some(scope) => client.set_default_share_scope(scope).await?,
            None => client.get_default_share_scope().await?,
        };
        print_listing(&scope, &self.output, || {
            default_scope_listing(&scope, self.set.is_some())
        })
    }
}

impl JsonlSerialize for FilterShareList {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_items_jsonl(self.permissions.iter(), out)
    }
}

impl JsonlSerialize for DefaultShareScope {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        write_scalar_jsonl(self, out)
    }
}

/// A filter's share (or edit) permissions after an add: the listing, headed
/// in `table` by what changed, or by why nothing did.
fn added_listing(shares: &FilterShareList, edit: bool) -> Listing {
    let heading = if let Some(note) = &shares.note {
        let kind = if edit { "edit" } else { "share" };
        format!(
            "{}\nFilter {}'s {kind} permissions are:",
            terminal::line(note),
            shares.filter_id
        )
    } else if edit {
        format!(
            "Changed who can edit filter {}. Its edit permissions are now:",
            shares.filter_id
        )
    } else {
        format!(
            "Shared filter {}. Its share permissions are now:",
            shares.filter_id
        )
    };
    let text = format!("{heading}\n{}", shares_text(shares, edit));
    shares_listing(shares, edit).text(text)
}

/// The default share scope, saying in `table` whether it was just set.
fn default_scope_listing(scope: &DefaultShareScope, set: bool) -> Listing {
    let verb = if set { "is now" } else { "is" };
    let text = format!(
        "Your default share scope for new filters and dashboards {verb} {}.\n",
        scope.scope
    );
    let row = vec![Cell::new(&scope.scope)];
    Listing::new(Table::new(["SCOPE"]).rows([row])).text(text)
}

/// A filter's share (or edit) permissions: their IDs and who they share with
/// (or who can edit).
fn shares_table(shares: &FilterShareList, edit: bool) -> Table {
    let header = if edit { "EDITABLE BY" } else { "SHARED WITH" };
    let rows = shares.permissions.iter().map(|p| {
        // Server and Data Center keep editing in the share itself.
        let can_edit = if !edit && p.edit == Some(true) {
            " (can edit)"
        } else {
            ""
        };
        vec![
            Cell::new(&p.id),
            Cell::new(format!("{}{can_edit}", p.describe())),
        ]
    });
    Table::new(["ID", header]).without_rule().rows(rows)
}

/// What `-o table` shows for share (or edit) permissions.
fn shares_text(shares: &FilterShareList, edit: bool) -> String {
    if !shares.permissions.is_empty() {
        return shares_table(shares, edit).text();
    }
    if edit {
        format!("Only the owner can edit filter {}.\n", shares.filter_id)
    } else {
        format!(
            "Filter {} is not shared: only its owner and editors can see it.\n",
            shares.filter_id
        )
    }
}

/// A filter's share (or edit) permissions as a listing.
fn shares_listing(shares: &FilterShareList, edit: bool) -> Listing {
    Listing::new(shares_table(shares, edit)).text(shares_text(shares, edit))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::FilterCommand;
    use super::*;
    use crate::atlassian::auth::AtlassianCredentials;
    use crate::atlassian::jira_filter_share::tests::{project_share_json, role_share_json};
    use crate::atlassian::jira_filter_share::FilterSharePermission;
    use crate::cli::atlassian::helpers::create_client_from;
    use wiremock::matchers::{body_json, method, path};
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

    fn parse(args: &[&str]) -> Result<FilterCommand, clap::Error> {
        FilterCommand::try_parse_from(["filter", "share"].into_iter().chain(args.iter().copied()))
    }

    fn parse_add(args: &[&str]) -> Result<ShareAddCommand, clap::Error> {
        ShareAddCommand::try_parse_from(["add", "10000"].into_iter().chain(args.iter().copied()))
    }

    fn sample_shares() -> FilterShareList {
        let permissions: Vec<FilterSharePermission> = serde_json::from_value::<
            Vec<crate::atlassian::jira_filter_share::SharePermissionEntry>,
        >(serde_json::json!([
            project_share_json(7),
            role_share_json(20002)
        ]))
        .unwrap()
        .into_iter()
        .map(Into::into)
        .collect();
        FilterShareList {
            filter_id: "10000".to_string(),
            note: None,
            permissions,
        }
    }

    #[test]
    fn add_needs_exactly_one_target() {
        let err = parse_add(&[]).err().expect("no target");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        for args in [
            ["--project", "PROJ", "--group", "devs"].as_slice(),
            ["--user", "acc-1", "--authenticated"].as_slice(),
            ["--group-id", "g-1", "--global"].as_slice(),
        ] {
            let err = parse_add(args).err().expect("two targets");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[test]
    fn add_role_needs_a_project() {
        let err = parse_add(&["--role", "Developers"])
            .err()
            .expect("role without project");
        assert_eq!(err.kind(), clap::error::ErrorKind::MissingRequiredArgument);
        let err = parse_add(&["--role", "Developers", "--group", "devs"])
            .err()
            .expect("role with another target");
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn add_maps_each_flag_to_a_target() {
        let cases: [(&[&str], FilterShareSpec); 7] = [
            (
                &["--project", "PROJ"],
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: None,
                },
            ),
            (
                &["--project", "PROJ", "--role", "Developers"],
                FilterShareSpec::Project {
                    project: "PROJ".to_string(),
                    role: Some("Developers".to_string()),
                },
            ),
            (
                &["--group", "devs"],
                FilterShareSpec::Group("devs".to_string()),
            ),
            (
                &["--group-id", "g-1"],
                FilterShareSpec::GroupId("g-1".to_string()),
            ),
            (
                &["--user", "acc-1"],
                FilterShareSpec::User("acc-1".to_string()),
            ),
            (&["--authenticated"], FilterShareSpec::Authenticated),
            (&["--global"], FilterShareSpec::Global),
        ];
        for (args, spec) in cases {
            assert_eq!(parse_add(args).unwrap().spec(), spec, "{args:?}");
        }
    }

    #[test]
    fn shares_listing_marks_a_server_share_that_lets_edit() {
        let mut shares = sample_shares();
        shares.permissions[0].edit = Some(true);
        shares.permissions[1].edit = Some(false);
        let out = shares_listing(&shares, false).table_view();
        assert!(out.contains(" (can edit)\n"), "{out}");
        assert_eq!(out.matches("(can edit)").count(), 1, "{out}");
        let out = shares_listing(&shares, true).table_view();
        assert!(!out.contains("(can edit)"));
    }

    #[test]
    fn shares_listing_lists_each_permission() {
        let listing = shares_listing(&sample_shares(), false);
        assert_eq!(
            listing.table_view(),
            "ID     SHARED WITH\n\
             7      project PROJ\n\
             20002  project PROJ, role Developers\n"
        );
        assert_eq!(
            listing.csv_view(),
            "\"ID\",SHARED WITH\r\n7,project PROJ\r\n20002,\"project PROJ, role Developers\"\r\n"
        );
    }

    #[test]
    fn added_listing_heads_the_table() {
        let listing = added_listing(&sample_shares(), false);
        assert!(listing.table_view().starts_with(
            "Shared filter 10000. Its share permissions are now:\nID     SHARED WITH\n"
        ));
        assert!(listing.plain_view().starts_with("7\tproject PROJ\n"));
    }

    #[test]
    fn added_listing_says_when_nothing_was_added() {
        let mut shares = sample_shares();
        shares.note = Some("Nothing was sent: group devs can already edit filter 10000.".into());
        for (edit, kind) in [(true, "edit"), (false, "share")] {
            let listing = added_listing(&shares, edit);
            let table = listing.table_view();
            assert!(
                table.starts_with(&format!(
                    "Nothing was sent: group devs can already edit filter 10000.\n\
                     Filter 10000's {kind} permissions are:\nID "
                )),
                "{table}"
            );
            assert!(listing.plain_view().starts_with("7\tproject PROJ\n"));
        }
    }

    #[test]
    fn shares_listing_says_when_nothing_is_shared() {
        let listing = shares_listing(
            &FilterShareList {
                filter_id: "10000".to_string(),
                note: None,
                permissions: vec![],
            },
            false,
        );
        assert_eq!(
            listing.table_view(),
            "Filter 10000 is not shared: only its owner and editors can see it.\n"
        );
        assert_eq!(listing.csv_view(), "\"ID\",SHARED WITH\r\n");
    }

    #[test]
    fn jsonl_writes_one_line_per_permission_and_one_for_the_scope() {
        let mut out = Vec::new();
        sample_shares().write_jsonl(&mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap().lines().count(), 2);
        let mut out = Vec::new();
        DefaultShareScope {
            scope: "PRIVATE".to_string(),
        }
        .write_jsonl(&mut out)
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "{\"scope\":\"PRIVATE\"}\n");
    }

    /// Mounts `GET /rest/api/3/filter/10000/permission` answering two shares.
    async fn mount_list(server: &MockServer, times: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                project_share_json(7),
                role_share_json(20002)
            ])))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn list_reads_the_permissions_as_a_table_and_json() {
        let server = MockServer::start().await;
        mount_list(&server, 2).await;
        for args in [
            ["list", "10000"].as_slice(),
            ["list", "10000", "-o", "json"].as_slice(),
        ] {
            parse(args)
                .unwrap()
                .execute_with(client_for(&server))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn list_propagates_a_client_error() {
        let err = parse(&["list", "10000"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no credentials");
    }

    #[tokio::test]
    async fn add_resolves_the_project_and_posts_the_role_share() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/PROJ"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10001",
                "key": "PROJ",
                "roles": {"Developers": "https://example.atlassian.net/rest/api/3/project/10001/role/10100"}
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .and(body_json(serde_json::json!({
                "type": "projectRole",
                "projectId": "10001",
                "projectRoleId": "10100"
            })))
            .respond_with(
                ResponseTemplate::new(201)
                    .set_body_json(serde_json::json!([role_share_json(20002)])),
            )
            .expect(2)
            .mount(&server)
            .await;
        for output in ["table", "yaml"] {
            parse(&[
                "add",
                "10000",
                "--project",
                "PROJ",
                "--role",
                "Developers",
                "-o",
                output,
            ])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn add_propagates_a_client_error() {
        let err = parse(&["add", "10000", "--authenticated"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no credentials");
    }

    fn remove_command(permission_id: &str, force: bool, dry_run: bool) -> ShareRemoveCommand {
        ShareRemoveCommand {
            filter_id: "10000".to_string(),
            permission_id: permission_id.to_string(),
            edit: false,
            force,
            dry_run,
        }
    }

    /// Mounts the `DELETE` of share 20002, expected `times` times.
    async fn mount_delete(server: &MockServer, times: u64) {
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/20002"))
            .respond_with(ResponseTemplate::new(204))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn remove_with_force_deletes() {
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        mount_delete(&server, 1).await;
        parse(&["remove", "10000", "20002", "--force"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn remove_prompt_yes_deletes_and_names_the_share() {
        let server = MockServer::start().await;
        mount_list(&server, 2).await;
        mount_delete(&server, 1).await;
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        remove_command("20002", false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(
            out.starts_with(
                "Remove share 20002 (project PROJ, role Developers) from filter 10000? [y/N] "
            ),
            "{out}"
        );
        assert!(
            out.ends_with(
                "Removed share 20002 (project PROJ, role Developers) from filter 10000.\n"
            ),
            "{out}"
        );
    }

    #[tokio::test]
    async fn remove_refuses_when_the_id_names_another_share_after_the_prompt() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([role_share_json(20002)])),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/10000/permission"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!([project_share_json(20002)])),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_delete(&server, 0).await;
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        let err = remove_command("20002", false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Filter 10000's shares changed while waiting: share 20002 is now project PROJ. \
             Nothing was removed; list them again for the current IDs."
        );
    }

    #[tokio::test]
    async fn remove_prompt_no_cancels_without_a_delete() {
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        mount_delete(&server, 0).await;
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        remove_command("20002", false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let out = String::from_utf8(output).unwrap();
        assert!(out.contains("Cancelled."), "{out}");
        assert!(!out.contains("Removed share"), "{out}");
    }

    #[tokio::test]
    async fn remove_dry_run_reads_but_does_not_delete_even_with_force() {
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        mount_delete(&server, 0).await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        remove_command("20002", true, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Would remove share 20002 (project PROJ, role Developers) from filter 10000.\n"
        );
    }

    #[tokio::test]
    async fn remove_refuses_a_stale_id_without_a_delete() {
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let err = parse(&["remove", "10000", "20001", "--force"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no share permission 20001."),
            "{err}"
        );
    }

    #[tokio::test]
    async fn remove_propagates_a_delete_error() {
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        Mock::given(method("DELETE"))
            .and(path("/rest/api/3/filter/10000/permission/20002"))
            .respond_with(ResponseTemplate::new(403).set_body_string("not the owner"))
            .mount(&server)
            .await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let mut output = Vec::<u8>::new();
        let err = remove_command("20002", true, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("403"), "{err:#}");
    }

    #[tokio::test]
    async fn remove_dry_run_propagates_a_write_error() {
        use crate::test_support::failing_io::FailingWriter;
        let server = MockServer::start().await;
        mount_list(&server, 1).await;
        let mut input = std::io::Cursor::new(Vec::<u8>::new());
        let err = remove_command("20002", false, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut FailingWriter)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"), "{err}");
    }

    #[tokio::test]
    async fn remove_propagates_a_client_error() {
        let err = parse(&["remove", "10000", "20002"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no credentials");
    }

    #[test]
    fn default_set_takes_a_scope() {
        let err = parse(&["default", "--set", "everyone"])
            .err()
            .expect("unknown scope");
        assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue);
        assert!(parse(&["default", "--set", "authenticated"]).is_ok());
    }

    #[tokio::test]
    async fn default_reads_the_scope() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(2)
            .mount(&server)
            .await;
        for args in [["default"].as_slice(), ["default", "-o", "json"].as_slice()] {
            parse(args)
                .unwrap()
                .execute_with(client_for(&server))
                .await
                .unwrap();
        }
    }

    #[tokio::test]
    async fn default_set_puts_the_scope() {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/defaultShareScope"))
            .and(body_json(serde_json::json!({"scope": "PRIVATE"})))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"scope": "PRIVATE"})),
            )
            .expect(1)
            .mount(&server)
            .await;
        parse(&["default", "--set", "private"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[test]
    fn default_scope_listing_says_whether_it_was_set() {
        let scope = DefaultShareScope {
            scope: "PRIVATE".to_string(),
        };
        assert_eq!(
            default_scope_listing(&scope, false).table_view(),
            "Your default share scope for new filters and dashboards is PRIVATE.\n"
        );
        let listing = default_scope_listing(&scope, true);
        assert_eq!(
            listing.table_view(),
            "Your default share scope for new filters and dashboards is now PRIVATE.\n"
        );
        assert_eq!(listing.csv_view(), "SCOPE\r\nPRIVATE\r\n");
    }

    #[tokio::test]
    async fn default_propagates_a_client_error() {
        let err = parse(&["default"])
            .unwrap()
            .execute_with(Err(anyhow::anyhow!("no credentials")))
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "no credentials");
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
    /// permissions, expected `times` times.
    async fn mount_put_edits(server: &MockServer, edit: serde_json::Value, times: u64) {
        Mock::given(method("PUT"))
            .and(path("/rest/api/3/filter/10000"))
            .and(body_json(serde_json::json!({ "editPermissions": edit })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000",
                "name": "Bugs",
                "editPermissions": [project_share_json(11)]
            })))
            .expect(times)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn list_edit_reads_the_filters_edit_permissions() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([role_share_json(9)]), 2).await;
        for args in [
            ["list", "10000", "--edit"].as_slice(),
            ["list", "10000", "--edit", "-o", "json"].as_slice(),
        ] {
            parse(args)
                .unwrap()
                .execute_with(client_for(&server))
                .await
                .unwrap();
        }
    }

    #[test]
    fn shares_and_added_listings_name_edit_permissions() {
        assert_eq!(
            added_listing(&sample_shares(), true).table_view(),
            "Changed who can edit filter 10000. Its edit permissions are now:\n\
             ID     EDITABLE BY\n\
             7      project PROJ\n\
             20002  project PROJ, role Developers\n"
        );
        let empty = FilterShareList {
            filter_id: "10000".to_string(),
            note: None,
            permissions: vec![],
        };
        let listing = shares_listing(&empty, true);
        assert_eq!(
            listing.table_view(),
            "Only the owner can edit filter 10000.\n"
        );
        assert_eq!(listing.csv_view(), "\"ID\",EDITABLE BY\r\n");
    }

    #[test]
    fn add_edit_refuses_everyone_and_every_logged_in_user() {
        for target in ["--authenticated", "--global"] {
            let err = parse_add(&[target, "--edit"]).err().expect("conflict");
            assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[tokio::test]
    async fn add_edit_writes_back_the_edit_permissions() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([project_share_json(7)]), 2).await;
        mount_put_edits(
            &server,
            serde_json::json!([
                {"type": "project", "project": {"id": "10001"}},
                {"type": "group", "group": {"name": "devs"}}
            ]),
            2,
        )
        .await;
        for output in ["table", "yaml"] {
            parse(&["add", "10000", "--group", "devs", "--edit", "-o", output])
                .unwrap()
                .execute_with(client_for(&server))
                .await
                .unwrap();
        }
    }

    fn remove_edit_command(force: bool, dry_run: bool) -> ShareRemoveCommand {
        ShareRemoveCommand {
            edit: true,
            ..remove_command("9", force, dry_run)
        }
    }

    #[tokio::test]
    async fn remove_edit_with_force_writes_back_the_rest() {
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
            1,
        )
        .await;
        parse(&["remove", "10000", "9", "--edit", "--force"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn remove_edit_prompt_yes_names_the_edit_permission() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([role_share_json(9)]), 2).await;
        mount_put_edits(&server, serde_json::json!([]), 1).await;
        let mut input = std::io::Cursor::new(b"y\n".to_vec());
        let mut output = Vec::<u8>::new();
        remove_edit_command(false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Remove edit permission 9 (project PROJ, role Developers) from filter 10000? [y/N] \
             Removed edit permission 9 (project PROJ, role Developers) from filter 10000.\n"
        );
    }

    #[tokio::test]
    async fn remove_edit_prompt_no_and_dry_run_write_nothing() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([role_share_json(9)]), 2).await;
        mount_put_edits(&server, serde_json::json!([]), 0).await;
        let mut input = std::io::Cursor::new(b"n\n".to_vec());
        let mut output = Vec::<u8>::new();
        remove_edit_command(false, false)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        let mut input = std::io::Cursor::new(Vec::new());
        let mut output = Vec::<u8>::new();
        remove_edit_command(true, true)
            .execute_with_io(&mock_client(&server.uri()), &mut input, &mut output)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Would remove edit permission 9 (project PROJ, role Developers) from filter 10000.\n"
        );
    }

    #[tokio::test]
    async fn remove_edit_refuses_a_stale_id() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([]), 1).await;
        mount_put_edits(&server, serde_json::json!([]), 0).await;
        let err = parse(&["remove", "10000", "9", "--edit", "--force"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Filter 10000 has no edit permission 9."),
            "{err}"
        );
    }

    #[test]
    fn add_takes_a_spec_as_filter_create_does() {
        for spec in [
            "project:PROJ",
            "project:PROJ:Developers",
            "group:devs",
            "group-id:g-1",
            "user:acc-1",
            "authenticated",
            "global",
        ] {
            let expected: FilterShareSpec = spec.parse().unwrap();
            for flag in ["--share", "--editor"] {
                assert_eq!(parse_add(&[flag, spec]).unwrap().spec(), expected, "{spec}");
            }
        }
        let url = parse_add(&[
            "--share",
            "project:https://example.atlassian.net/browse/PROJ:Developers",
        ])
        .unwrap();
        assert_eq!(url.spec(), "project:PROJ:Developers".parse().unwrap());
    }

    #[test]
    fn add_takes_one_spec_and_no_other_target_beside_it() {
        for args in [
            ["--share", "global", "--editor", "group:devs"].as_slice(),
            ["--share", "global", "--share", "authenticated"].as_slice(),
            ["--share", "group:devs", "--group", "devs"].as_slice(),
            ["--editor", "group:devs", "--authenticated"].as_slice(),
            ["--share", "project:PROJ", "--role", "Developers"].as_slice(),
        ] {
            assert!(parse_add(args).is_err(), "{args:?}");
        }
        assert!(parse_add(&["--share", "nonsense"]).is_err());
    }

    #[tokio::test]
    async fn add_editor_spec_writes_back_the_edit_permissions() {
        let server = MockServer::start().await;
        mount_filter_edits(&server, serde_json::json!([]), 1).await;
        mount_put_edits(
            &server,
            serde_json::json!([{"type": "group", "group": {"name": "devs"}}]),
            1,
        )
        .await;
        parse_add(&["--editor", "group:devs"])
            .unwrap()
            .execute_with(client_for(&server))
            .await
            .unwrap();
    }
}
