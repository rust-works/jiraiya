//! CLI commands for managing Confluence page content restrictions.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::confluence_api::{content_noun, ConfluenceApi, ResolvedRestriction};
use crate::atlassian::confluence_types::{
    ConfluenceGroup, ConfluenceInheritedRestriction, ConfluenceRestrictionUser,
    ConfluenceRestrictions, RestrictionReadOptions,
};
use crate::atlassian::delete_target::capitalised;
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Manages read/update restrictions on a Confluence page, blog post or folder.
#[derive(Parser)]
pub struct RestrictionCommand {
    /// The restriction subcommand to execute.
    #[command(subcommand)]
    pub command: RestrictionSubcommands,
}

/// Restriction subcommands.
#[derive(Subcommand)]
pub enum RestrictionSubcommands {
    /// Shows who may view and edit a restricted page (mirrors the `confluence_restriction_get` MCP tool).
    ///
    /// Lists the users and groups its restrictions name: `read` restricts viewing and `update` editing, and an operation with no user or group is not restricted on the page itself. Takes a blog post or a folder, too. Email addresses are left out unless `--include-email`.
    ///
    /// Confluence passes view restrictions, not edit restrictions, down to everything under a page or folder. `--inherited` also lists each ancestor that has a view restriction, from the top of the space down. To view the content, a user must be named, directly or through a group, by each view restriction listed. Space permissions apply as well, and are not shown.
    Get(GetCommand),
    /// Grants a user or group a restriction for an operation (mirrors the `confluence_restriction_grant` MCP tool).
    ///
    /// Keeps the grant from shutting you out, as `confluence bulk restrict` does. Where the operation has no user or group yet, and the one named is not you, your own account is granted first. Someone a view restriction names can edit only if an edit restriction names them too, so the first `read` restriction on content that is not restricted for editing grants you `update` first. The output says what you were granted.
    ///
    /// Reads your account and the content's restrictions before granting, and looks up a user named other than you where you are to be granted ahead of them. A user or group the restriction already names is said so, with nothing sent. Content that is missing or in the trash is refused.
    Grant(GrantCommand),
    /// Revokes a user's or group's restriction for an operation (mirrors the `confluence_restriction_revoke` MCP tool).
    ///
    /// Prompts for confirmation unless `--force`. Before asking or revoking, and for `--dry-run`, reads what the content is and its current restrictions: one that is not in place is said so, with nothing revoked. Content in the trash is refused, as Confluence does not give its restrictions. Revoking `read` from a user or group that also holds `update` on content that would stay view-restricted is refused: revoke `update` first.
    Revoke(RevokeCommand),
}

impl RestrictionCommand {
    /// Executes the restriction command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            RestrictionSubcommands::Get(cmd) => cmd.execute().await,
            RestrictionSubcommands::Grant(cmd) => cmd.execute().await,
            RestrictionSubcommands::Revoke(cmd) => cmd.execute().await,
        }
    }
}

/// The operation a restriction applies to.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum RestrictionOperation {
    /// Restrict who can view the content.
    Read,
    /// Restrict who can edit the content.
    Update,
}

impl RestrictionOperation {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Update => "update",
        }
    }
}

/// Shows current restrictions on a page or other content.
#[derive(Parser)]
pub struct GetCommand {
    /// ID of a page, blog post, folder or other content. Also takes the URL of
    /// a page, blog post or folder.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// Also lists the view restrictions inherited from ancestors. Reads the
    /// ancestors, and the restrictions of each.
    #[arg(long)]
    pub inherited: bool,

    /// Includes each user's email address, where Confluence gives it.
    #[arg(long)]
    pub include_email: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run(&api, &mut io::stdout()).await
    }

    /// Reads the restrictions with the given API and writes them to `out`.
    async fn run(&self, api: &ConfluenceApi, out: &mut (dyn Write + Send)) -> Result<()> {
        let options = RestrictionReadOptions {
            inherited: self.inherited,
            include_email: self.include_email,
        };
        let result = api.get_content_restrictions(&self.id, options).await?;
        write_listing(&result, &self.output, out, || restrictions_listing(&result))
    }
}

/// Restrictions as a listing of one user or group per row: the content's own,
/// then those it inherits, each naming the ancestor it comes from.
fn restrictions_listing(result: &ConfluenceRestrictions) -> Listing {
    let mut table = Table::new([
        Column::new("OPERATION"),
        Column::new("TYPE"),
        Column::new("NAME"),
        Column::new("ID"),
        Column::new("EMAIL").when_filled(),
        Column::new("FROM ID").when_filled(),
        Column::new("FROM TYPE").when_filled(),
        Column::new("FROM TITLE").when_filled(),
    ]);
    let mut rows = 0;
    for own in &result.restrictions {
        rows += push_subjects(&mut table, &own.operation, &own.users, &own.groups, None);
    }
    let mut inherited_rows = 0;
    for from in result.inherited.iter().flatten() {
        inherited_rows += push_subjects(&mut table, "read", &from.users, &from.groups, Some(from));
    }
    rows += inherited_rows;

    // Only content of the page tree has ancestors to inherit from.
    let in_tree = result.is_in_page_tree();
    let noun = content_noun(result.content_type.as_deref());
    let content = terminal::line(&format!("{noun} {}", result.id));
    if rows == 0 {
        let empty = match &result.inherited {
            _ if !in_tree => format!("No restrictions on {content}."),
            Some(_) => format!("No restrictions on {content}, and none inherited."),
            None => format!(
                "No restrictions on {content} itself. View restrictions of its ancestors are not \
                 shown: add --inherited."
            ),
        };
        return Listing::new(table).empty_text(empty);
    }
    let hint = match &result.inherited {
        _ if !in_tree => None,
        None => Some("View restrictions of ancestors are not shown: add --inherited."),
        Some(_) if inherited_rows == 0 => Some("No view restriction is inherited."),
        Some(_) => None,
    };
    // The hint is for a reader of the table, so `csv` and `plain` do not
    // repeat it on stderr.
    match hint {
        Some(hint) => {
            let text = format!("{}\n{hint}\n", table.text());
            Listing::new(table).text(text)
        }
        None => Listing::new(table),
    }
}

/// Adds a row for each user and group an `operation` is restricted to, on the
/// content itself or on the ancestor `from`, and returns how many.
fn push_subjects(
    table: &mut Table,
    operation: &str,
    users: &[ConfluenceRestrictionUser],
    groups: &[ConfluenceGroup],
    from: Option<&ConfluenceInheritedRestriction>,
) -> usize {
    let from_cells = || {
        [
            Cell::optional(from.map(|from| &from.id)),
            Cell::optional(from.map(|from| &from.content_type)),
            Cell::optional(from.and_then(|from| from.title.as_ref())),
        ]
    };
    for user in users {
        let mut row = vec![
            Cell::new(operation),
            Cell::new("user"),
            Cell::optional(user.display_name.as_ref()),
            Cell::optional(user.account_id.as_ref()),
            Cell::optional(user.email.as_ref()),
        ];
        row.extend(from_cells());
        table.push(row);
    }
    for group in groups {
        let mut row = vec![
            Cell::new(operation),
            Cell::new("group"),
            Cell::new(&group.name),
            Cell::new(&group.id),
            Cell::optional(None::<&str>),
        ];
        row.extend(from_cells());
        table.push(row);
    }
    users.len() + groups.len()
}

/// The content, operation and user or group of a grant or revocation.
#[derive(Parser)]
pub struct SubjectCommand {
    /// ID of a page, blog post, folder or other content. Also takes the URL of
    /// a page, blog post or folder.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// Operation the restriction applies to.
    #[arg(long, value_enum)]
    pub operation: RestrictionOperation,

    /// Atlassian `accountId` of the user. Mutually exclusive with `--group`.
    #[arg(long, conflicts_with = "group")]
    pub account_id: Option<String>,

    /// Group ID or name; a name is looked up to find its ID (see
    /// `confluence group search`). Mutually exclusive with `--account-id`.
    #[arg(long, conflicts_with = "account_id")]
    pub group: Option<String>,
}

/// Grants a user or group a restriction on a Confluence page, blog post or
/// folder.
#[derive(Parser)]
pub struct GrantCommand {
    /// The restriction to grant.
    #[command(flatten)]
    pub subject: SubjectCommand,

    /// Prints what would be granted, to you as well, without granting it.
    /// Makes the reads the grant makes.
    #[arg(long)]
    pub dry_run: bool,
}

impl GrantCommand {
    /// Grants the restriction.
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.execute_with_io(&api, &mut io::stdout()).await
    }

    /// Inner form taking explicit API and output handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let subject = &self.subject;
        let op = subject.operation.as_str();
        let plan = api
            .plan_restriction_grant(
                &subject.id,
                op,
                subject.account_id.as_deref(),
                subject.group.as_deref(),
            )
            .await?;
        let content = plan.content();
        let who = terminal::line(&plan.subject().label());
        if plan.is_in_place() {
            safe_writeln!(
                writer,
                "{} already has the {op} restriction for {who}; nothing {}.",
                capitalised(content),
                if self.dry_run {
                    "would be granted"
                } else {
                    "was granted"
                }
            )?;
            return Ok(());
        }
        let what = format!("{op} restriction on {content} to {who}");
        if self.dry_run {
            let besides = plan
                .foretold()
                .map_or_else(String::new, |said| format!(": {said}"));
            safe_writeln!(writer, "Would grant {what}{besides}.")?;
        } else {
            api.apply_restriction_grant(&plan).await?;
            let besides = plan
                .granted_too()
                .map_or_else(String::new, |said| format!("; {said}"));
            safe_writeln!(writer, "Granted {what}{besides}.")?;
        }
        Ok(())
    }
}

/// Revokes a user's or group's restriction on a Confluence page, blog post or
/// folder.
#[derive(Parser)]
pub struct RevokeCommand {
    /// The restriction to revoke.
    #[command(flatten)]
    pub subject: SubjectCommand,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be revoked without revoking it. Reads the site to
    /// look up a group, what the content is and whether the restriction is in
    /// place.
    #[arg(long)]
    pub dry_run: bool,
}

impl RevokeCommand {
    /// Revokes the restriction.
    async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.execute_with_io(&api, &mut reader, &mut writer).await
    }

    /// Inner form taking explicit API and IO handles, for unit tests.
    async fn execute_with_io(
        self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let subject = &self.subject;
        let op = subject.operation.as_str();
        // Rejects an ID or subject the revocation would, and looks a group up,
        // before asking.
        let restriction = subject.resolve(api).await?;
        let who = terminal::line(&restriction.subject.label());
        let target = api
            .restriction_removal_target(&subject.id, &restriction)
            .await?;
        if !target.in_place {
            // Not there to revoke: say so rather than ask
            // (rust-works/jiraiya#490).
            safe_writeln!(
                writer,
                "{} has no {op} restriction for {who}; nothing {}.",
                capitalised(&target.name),
                if self.dry_run {
                    "would be revoked"
                } else {
                    "was revoked"
                }
            )?;
            return Ok(());
        }
        let content = target.name;
        let what = format!("{op} restriction on {content} from {who}");
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Revoke {what}? [y/N] "),
                dry_run_message: &format!("Would revoke {what}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.revoke_restriction(&restriction).await?;
            safe_writeln!(writer, "Revoked {what}.")?;
        }
        Ok(())
    }
}

impl SubjectCommand {
    /// Checks the content ID, operation and subject, and looks a group up.
    async fn resolve(&self, api: &ConfluenceApi) -> Result<ResolvedRestriction> {
        api.resolve_restriction(
            &self.id,
            self.operation.as_str(),
            self.account_id.as_deref(),
            self.group.as_deref(),
        )
        .await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// The ID of the `devs` group the mock site knows.
    const DEVS_ID: &str = "5f0c2e1a-3b4d-4c6e-8f9a-0b1c2d3e4f5a";

    /// Answers a group search for `devs` with that one group, and any other
    /// group search with none.
    async fn mount_devs_group(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .with_priority(10)
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/group/picker"))
            .and(wiremock::matchers::query_param("query", "devs"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{"id": DEVS_ID, "name": "devs", "type": "group"}]
                })),
            )
            .mount(server)
            .await;
    }

    /// Each request as `METHOD path?query`.
    fn described(requests: &[wiremock::Request]) -> Vec<String> {
        requests
            .iter()
            .map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            })
            .collect()
    }

    #[test]
    fn restriction_command_grant_variant() {
        let cmd = RestrictionCommand {
            command: RestrictionSubcommands::Grant(grant_command(
                RestrictionOperation::Read,
                Some("acc-1"),
                None,
                false,
            )),
        };
        assert!(matches!(cmd.command, RestrictionSubcommands::Grant(_)));
    }

    #[test]
    fn operation_as_str_maps() {
        assert_eq!(RestrictionOperation::Read.as_str(), "read");
        assert_eq!(RestrictionOperation::Update.as_str(), "update");
    }

    fn get(inherited: bool, include_email: bool, output: OutputFormat) -> GetCommand {
        GetCommand {
            id: "12345".to_string(),
            inherited,
            include_email,
            output,
        }
    }

    /// One content's restrictions: these view and edit users, and edit groups.
    fn restrictions_body(
        content_type: &str,
        title: &str,
        view: serde_json::Value,
        edit: serde_json::Value,
        edit_groups: serde_json::Value,
    ) -> serde_json::Value {
        let content = serde_json::json!({"type": content_type, "title": title});
        let entry = |operation: &str, users: &serde_json::Value, groups: &serde_json::Value| {
            serde_json::json!({
                "operation": operation,
                "restrictions": {"user": {"results": users}, "group": {"results": groups}},
                "content": content
            })
        };
        serde_json::json!({"results": [
            entry("read", &view, &serde_json::json!([])),
            entry("update", &edit, &edit_groups)
        ]})
    }

    fn ada() -> serde_json::Value {
        serde_json::json!({
            "accountId": "acc-1",
            "accountType": "atlassian",
            "displayName": "Ada",
            "email": "ada@example.com"
        })
    }

    async fn mount_get(server: &wiremock::MockServer, path: &str, body: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(path))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Runs `command` against `server` and returns what it writes.
    async fn run_get(server: &wiremock::MockServer, command: GetCommand) -> String {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let mut out = Vec::<u8>::new();
        command
            .run(&ConfluenceApi::new(client), &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    /// A page whose editing is restricted to Ada and a group, under a folder
    /// that restricts viewing to Ada.
    async fn restricted_page() -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        let none = || serde_json::json!([]);
        mount_get(
            &server,
            "/wiki/rest/api/content/12345/restriction",
            restrictions_body(
                "page",
                "Leaf",
                none(),
                serde_json::json!([ada()]),
                serde_json::json!([{"id": "g-1", "name": "devs"}]),
            ),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/12345/ancestors",
            serde_json::json!({"results": [{"id": "9", "type": "folder"}]}),
        )
        .await;
        mount_get(
            &server,
            "/wiki/rest/api/content/9/restriction",
            restrictions_body(
                "folder",
                "Plans",
                serde_json::json!([ada()]),
                none(),
                none(),
            ),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn get_table_lists_own_restrictions_and_says_ancestors_are_not_shown() {
        let server = restricted_page().await;
        let out = run_get(&server, get(false, false, OutputFormat::Table)).await;
        assert_eq!(
            out,
            "OPERATION  TYPE   NAME  ID\n\
             ---------  -----  ----  --\n\
             update     user   Ada   acc-1\n\
             update     group  devs  g-1\n\
             \n\
             View restrictions of ancestors are not shown: add --inherited.\n"
        );
    }

    #[tokio::test]
    async fn get_table_names_the_ancestor_a_restriction_comes_from() {
        let server = restricted_page().await;
        let out = run_get(&server, get(true, true, OutputFormat::Table)).await;
        assert_eq!(
            out,
            "OPERATION  TYPE   NAME  ID     EMAIL            FROM ID  FROM TYPE  FROM TITLE\n\
             ---------  -----  ----  -----  ---------------  -------  ---------  ----------\n\
             update     user   Ada   acc-1  ada@example.com  -        -          -\n\
             update     group  devs  g-1    -                -        -          -\n\
             read       user   Ada   acc-1  ada@example.com  9        folder     Plans\n"
        );
    }

    #[tokio::test]
    async fn get_shows_no_email_in_any_format_unless_asked() {
        let server = restricted_page().await;
        for output in [
            OutputFormat::Table,
            OutputFormat::Json,
            OutputFormat::Yaml,
            OutputFormat::Yamls,
            OutputFormat::Jsonl,
            OutputFormat::Csv,
            OutputFormat::Plain,
        ] {
            let out = run_get(&server, get(true, false, output.clone())).await;
            assert!(out.contains("acc-1"), "{output:?}: {out}");
            assert!(!out.contains("ada@example.com"), "{output:?}: {out}");
            let out = run_get(&server, get(true, true, output.clone())).await;
            assert!(out.contains("ada@example.com"), "{output:?}: {out}");
        }
    }

    #[tokio::test]
    async fn get_csv_has_the_same_columns_whatever_comes_back() {
        let server = restricted_page().await;
        let out = run_get(&server, get(false, false, OutputFormat::Csv)).await;
        assert_eq!(
            out,
            "OPERATION,TYPE,NAME,ID,EMAIL,FROM ID,FROM TYPE,FROM TITLE\r\n\
             update,user,Ada,acc-1,,,,\r\n\
             update,group,devs,g-1,,,,\r\n"
        );
    }

    #[tokio::test]
    async fn get_table_says_what_an_empty_listing_leaves_out() {
        for (content_type, inherited, expected) in [
            (
                "page",
                false,
                "No restrictions on page 12345 itself. View restrictions of its ancestors are \
                 not shown: add --inherited.\n",
            ),
            (
                "page",
                true,
                "No restrictions on page 12345, and none inherited.\n",
            ),
            ("blogpost", false, "No restrictions on blog post 12345.\n"),
            ("blogpost", true, "No restrictions on blog post 12345.\n"),
            ("comment", false, "No restrictions on comment 12345.\n"),
        ] {
            let server = wiremock::MockServer::start().await;
            let none = || serde_json::json!([]);
            mount_get(
                &server,
                "/wiki/rest/api/content/12345/restriction",
                restrictions_body(content_type, "T", none(), none(), none()),
            )
            .await;
            mount_get(
                &server,
                "/wiki/api/v2/pages/12345/ancestors",
                serde_json::json!({"results": []}),
            )
            .await;
            let out = run_get(&server, get(inherited, false, OutputFormat::Table)).await;
            assert_eq!(out, expected, "{content_type} {inherited}");
        }
    }

    #[tokio::test]
    async fn get_table_says_when_nothing_is_inherited() {
        let server = wiremock::MockServer::start().await;
        let none = || serde_json::json!([]);
        mount_get(
            &server,
            "/wiki/rest/api/content/12345/restriction",
            restrictions_body("page", "T", serde_json::json!([ada()]), none(), none()),
        )
        .await;
        mount_get(
            &server,
            "/wiki/api/v2/pages/12345/ancestors",
            serde_json::json!({"results": []}),
        )
        .await;
        let out = run_get(&server, get(true, false, OutputFormat::Table)).await;
        assert!(
            out.ends_with("\n\nNo view restriction is inherited.\n"),
            "{out}"
        );
    }

    #[test]
    fn restrictions_listing_names_content_of_an_unsaid_type() {
        let result = ConfluenceRestrictions {
            id: "7".to_string(),
            content_type: None,
            title: None,
            restrictions: Vec::new(),
            inherited: Some(Vec::new()),
        };
        assert_eq!(
            restrictions_listing(&result).table_view(),
            "No restrictions on content 7, and none inherited.\n"
        );
    }

    // ── execute() end-to-end (drives create_client + the API call) ──

    #[tokio::test]
    async fn get_execute_prints_restrictions() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = restricted_page().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Get` dispatch arm is covered too.
        RestrictionCommand {
            command: RestrictionSubcommands::Get(get(true, false, OutputFormat::Json)),
        }
        .execute()
        .await
        .unwrap();
    }

    /// The caller's account ID on the mock sites of the grants.
    const ME: &str = "0000000000000000000acc01";

    fn grant_command(
        operation: RestrictionOperation,
        account_id: Option<&str>,
        group: Option<&str>,
        dry_run: bool,
    ) -> GrantCommand {
        GrantCommand {
            subject: SubjectCommand {
                id: "12345".to_string(),
                operation,
                account_id: account_id.map(ToString::to_string),
                group: group.map(ToString::to_string),
            },
            dry_run,
        }
    }

    /// A site where the caller is [`ME`] and page `12345` has these view and
    /// edit users, which accepts every grant and knows the `devs` group.
    async fn grant_site(view: &[&str], edit: &[&str]) -> wiremock::MockServer {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        mount_get(
            &server,
            "/wiki/rest/api/user/current",
            serde_json::json!({"accountId": ME, "displayName": "Me"}),
        )
        .await;
        let users = |ids: &[&str]| {
            serde_json::Value::from(
                ids.iter()
                    .map(|id| serde_json::json!({"accountId": id}))
                    .collect::<Vec<_>>(),
            )
        };
        mount_get(
            &server,
            "/wiki/rest/api/content/12345/restriction",
            restrictions_body("page", "T", users(view), users(edit), serde_json::json!([])),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("PUT"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
            .mount(&server)
            .await;
        server
    }

    /// Runs `command` against `server`; returns its output and the requests
    /// that changed something.
    async fn run_grant(
        server: &wiremock::MockServer,
        command: GrantCommand,
    ) -> (String, Vec<String>) {
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let mut out = Vec::<u8>::new();
        command
            .execute_with_io(&ConfluenceApi::new(client), &mut out)
            .await
            .unwrap();
        let writes: Vec<_> = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() != "GET")
            .collect();
        (String::from_utf8(out).unwrap(), described(&writes))
    }

    fn put_me(operation: &str) -> String {
        format!("PUT /wiki/rest/api/content/12345/restriction/byOperation/{operation}/user?accountId={ME}")
    }

    #[tokio::test]
    async fn grant_execute_puts_user_restriction() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = grant_site(&[], &[]).await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Grant` dispatch arm is covered too.
        RestrictionCommand {
            command: RestrictionSubcommands::Grant(grant_command(
                RestrictionOperation::Update,
                Some(ME),
                None,
                false,
            )),
        }
        .execute()
        .await
        .unwrap();
        assert_eq!(
            crate::test_support::writes_sent(&server).await.len(),
            1,
            "update to yourself needs nothing besides"
        );
    }

    /// rust-works/jiraiya#805: restricting viewing to yourself keeps you
    /// editing.
    #[tokio::test]
    async fn grant_of_the_first_view_restriction_grants_the_caller_update_first() {
        let command = |dry_run| grant_command(RestrictionOperation::Read, Some(ME), None, dry_run);
        let server = grant_site(&[], &[]).await;
        let (out, writes) = run_grant(&server, command(true)).await;
        assert_eq!(
            out,
            format!(
                "Would grant read restriction on page 12345 to user {ME}: you are granted update \
                 too, so that you can still edit.\n"
            )
        );
        assert!(writes.is_empty());

        let (out, writes) = run_grant(&server, command(false)).await;
        assert_eq!(
            out,
            format!(
                "Granted read restriction on page 12345 to user {ME}; you were granted update \
                 too.\n"
            )
        );
        assert_eq!(writes, [put_me("update"), put_me("read")]);
    }

    #[tokio::test]
    async fn grant_looks_the_group_up_and_puts_it_by_id() {
        let server = grant_site(&[], &[ME]).await;
        let (out, writes) = run_grant(
            &server,
            grant_command(RestrictionOperation::Update, None, Some("devs"), false),
        )
        .await;
        assert_eq!(
            out,
            format!("Granted update restriction on page 12345 to group devs ({DEVS_ID}).\n")
        );
        assert_eq!(
            writes,
            [format!(
                "PUT /wiki/rest/api/content/12345/restriction/byOperation/update/byGroupId/{DEVS_ID}"
            )]
        );
    }

    #[tokio::test]
    async fn grant_dry_run_that_adds_nothing_says_only_what_is_asked() {
        let server = grant_site(&[], &[ME]).await;
        let (out, writes) = run_grant(
            &server,
            grant_command(RestrictionOperation::Update, None, Some("devs"), true),
        )
        .await;
        assert_eq!(
            out,
            format!("Would grant update restriction on page 12345 to group devs ({DEVS_ID}).\n")
        );
        assert!(writes.is_empty());
    }

    #[tokio::test]
    async fn grant_of_a_restriction_already_there_sends_nothing() {
        let server = grant_site(&[ME], &[]).await;
        for (dry_run, outcome) in [(true, "would be granted"), (false, "was granted")] {
            let (out, writes) = run_grant(
                &server,
                grant_command(RestrictionOperation::Read, Some(ME), None, dry_run),
            )
            .await;
            assert_eq!(
                out,
                format!(
                    "Page 12345 already has the read restriction for user {ME}; nothing \
                     {outcome}.\n"
                )
            );
            assert!(writes.is_empty());
        }
    }

    /// A write failure on any of the command's lines is reported.
    #[tokio::test]
    async fn grant_reports_a_failed_write_of_its_output() {
        for (view, dry_run) in [(&[ME][..], false), (&[], true), (&[], false)] {
            let server = grant_site(view, &[]).await;
            let client =
                crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                    .unwrap();
            let err = grant_command(RestrictionOperation::Read, Some(ME), None, dry_run)
                .execute_with_io(
                    &ConfluenceApi::new(client),
                    &mut crate::test_support::failing_io::FailingWriter,
                )
                .await
                .unwrap_err();
            assert!(err.to_string().contains("simulated write failure"), "{err}");
        }
    }

    #[tokio::test]
    async fn grant_of_an_unknown_group_sends_no_write() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut out = Vec::<u8>::new();
        let err = grant_command(RestrictionOperation::Read, None, Some("nobody"), false)
            .execute_with_io(&api, &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("No Confluence group"), "{err}");
        assert!(out.is_empty());
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn revoke_execute_deletes_group_restriction_by_id() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        crate::test_support::mount_content_restrictions(
            &server,
            "12345",
            "page",
            (&[], &[(DEVS_ID, "devs")]),
            (&[], &[]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .and(wiremock::matchers::path(format!(
                "/wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{DEVS_ID}"
            )))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        // Routed through the parent so the `Revoke` dispatch arm is covered too.
        RestrictionCommand {
            command: RestrictionSubcommands::Revoke(revoke_command(true, false)),
        }
        .execute()
        .await
        .unwrap();
    }

    fn revoke_command(force: bool, dry_run: bool) -> RevokeCommand {
        RevokeCommand {
            subject: SubjectCommand {
                id: "12345".to_string(),
                operation: RestrictionOperation::Read,
                account_id: None,
                group: Some("devs".to_string()),
            },
            force,
            dry_run,
        }
    }

    /// Runs `command` against a site that knows the `devs` group and accepts
    /// the revocation, with `input` on standard input; returns its result, its
    /// output and the requests that changed something.
    async fn run_revoke(
        command: RevokeCommand,
        input: &[u8],
    ) -> (Result<()>, String, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        mount_devs_group(&server).await;
        // The group holds the restriction (rust-works/jiraiya#490).
        crate::test_support::mount_content_restrictions(
            &server,
            "12345",
            "page",
            (&[], &[(DEVS_ID, "devs")]),
            (&[], &[]),
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut reader = io::Cursor::new(input.to_vec());
        let mut writer = Vec::<u8>::new();
        let result = command
            .execute_with_io(&api, &mut reader, &mut writer)
            .await;
        let writes = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| r.method.as_str() != "GET")
            .collect();
        (result, String::from_utf8(writer).unwrap(), writes)
    }

    #[tokio::test]
    async fn revoke_asks_before_revoking() {
        let (result, out, writes) = run_revoke(revoke_command(false, false), b"n\n").await;
        result.unwrap();
        assert_eq!(
            out,
            format!(
                "Revoke read restriction on page 12345 from group devs ({DEVS_ID})? [y/N] Cancelled.\n"
            )
        );
        assert!(writes.is_empty());

        let (result, out, writes) = run_revoke(revoke_command(false, false), b"y\n").await;
        result.unwrap();
        assert!(
            out.ends_with(&format!(
                "Revoked read restriction on page 12345 from group devs ({DEVS_ID}).\n"
            )),
            "{out}"
        );
        assert_eq!(
            described(&writes),
            [format!(
            "DELETE /wiki/rest/api/content/12345/restriction/byOperation/read/byGroupId/{DEVS_ID}"
        )]
        );

        let (result, _, writes) = run_revoke(revoke_command(false, false), b"").await;
        assert!(result.unwrap_err().to_string().contains("Pass --force"));
        assert!(writes.is_empty());
    }

    /// `--force` skips the confirmation prompt while still reading the
    /// content's restrictions (rust-works/jiraiya#814).
    #[tokio::test]
    async fn a_forced_revoke_skips_the_prompt_and_names_the_content_type() {
        let (result, out, writes) = run_revoke(revoke_command(true, false), b"").await;
        result.unwrap();
        assert_eq!(
            out,
            format!("Revoked read restriction on page 12345 from group devs ({DEVS_ID}).\n")
        );
        assert_eq!(writes.len(), 1);
    }

    /// rust-works/jiraiya#814: revoking `read` from a group that also holds
    /// `update` on view-restricted content is refused in interactive,
    /// `--dry-run`, and `--force` modes without sending `DELETE`.
    #[tokio::test]
    async fn revoke_refuses_read_when_subject_holds_update_on_view_restricted_content() {
        for (force, dry_run) in [(false, false), (false, true), (true, false)] {
            let server = wiremock::MockServer::start().await;
            mount_devs_group(&server).await;
            crate::test_support::mount_content_restrictions(
                &server,
                "12345",
                "page",
                (&[ME], &[(DEVS_ID, "devs")]),
                (&[ME], &[(DEVS_ID, "devs")]),
            )
            .await;
            let client =
                crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                    .unwrap();
            let api = ConfluenceApi::new(client);
            let mut writer = Vec::<u8>::new();
            let err = revoke_command(force, dry_run)
                .execute_with_io(&api, &mut io::Cursor::new(b"y\n".to_vec()), &mut writer)
                .await
                .unwrap_err();
            assert!(
                err.to_string().contains("Revoke update first"),
                "force={force} dry_run={dry_run}: {err}"
            );
            assert!(writer.is_empty());
            assert!(crate::test_support::writes_sent(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn revoke_dry_run_only_describes_the_revocation() {
        for force in [false, true] {
            let (result, out, writes) = run_revoke(revoke_command(force, true), b"").await;
            result.unwrap();
            assert_eq!(
                out,
                format!(
                    "Would revoke read restriction on page 12345 from group devs ({DEVS_ID}).\n"
                )
            );
            assert!(writes.is_empty());
        }
    }

    /// A user's revocation reads only what the content is and whether the user
    /// holds the restriction (rust-works/jiraiya#490), and sends nothing.
    #[tokio::test]
    async fn revoke_dry_run_for_a_user_sends_nothing() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_content_restrictions(
            &server,
            "12345",
            "folder",
            (&["0000000000000000000acc01"], &[]),
            (&[], &[]),
        )
        .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let mut command = revoke_command(false, true);
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let mut writer = Vec::<u8>::new();
        command
            .execute_with_io(&api, &mut io::Cursor::new(Vec::new()), &mut writer)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(writer).unwrap(),
            "Would revoke read restriction on folder 12345 from user 0000000000000000000acc01.\n"
        );
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    /// rust-works/jiraiya#490: a restriction the user does not hold is
    /// reported, with nothing asked or revoked, on a folder as on a page
    /// (rust-works/jiraiya#796), and missing content fails.
    #[tokio::test]
    async fn revoke_of_a_restriction_that_is_not_there_revokes_nothing() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_restricted_content(&server, "12345", "folder").await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "u@t.com", "tok")
                .unwrap(),
        );
        for (dry_run, input, outcome) in [
            (true, &b""[..], "would be revoked"),
            (false, &b"y\n"[..], "was revoked"),
        ] {
            let mut command = revoke_command(false, dry_run);
            command.subject.group = None;
            command.subject.account_id = Some("0000000000000000000acc01".to_string());
            let mut writer = Vec::<u8>::new();
            command
                .execute_with_io(&api, &mut io::Cursor::new(input.to_vec()), &mut writer)
                .await
                .unwrap();
            assert_eq!(
                String::from_utf8(writer).unwrap(),
                format!(
                    "Folder 12345 has no read restriction for user 0000000000000000000acc01; \
                     nothing {outcome}.\n"
                )
            );
        }
        // A write failure on that line is reported.
        let mut command = revoke_command(false, true);
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let err = command
            .execute_with_io(
                &api,
                &mut io::Cursor::new(Vec::new()),
                &mut crate::test_support::failing_io::FailingWriter,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("simulated write failure"));
        let mut command = revoke_command(false, true);
        command.subject.id = "99999".to_string();
        command.subject.group = None;
        command.subject.account_id = Some("0000000000000000000acc01".to_string());
        let mut writer = Vec::<u8>::new();
        let err = command
            .execute_with_io(&api, &mut io::Cursor::new(Vec::new()), &mut writer)
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Content 99999 does not exist, or you cannot see it, so nothing was revoked"
        );
        assert!(writer.is_empty());
        assert!(crate::test_support::writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn revoke_dry_run_rejects_what_the_revocation_would_reject() {
        let mut no_subject = revoke_command(false, true);
        no_subject.subject.group = None;
        let mut bad_id = revoke_command(false, true);
        bad_id.subject.id = "1/2".to_string();
        let mut unknown_group = revoke_command(false, true);
        unknown_group.subject.group = Some("nobody".to_string());
        for (command, wanted) in [
            (no_subject, "Specify a user"),
            (bad_id, "Invalid content ID"),
            (unknown_group, "No Confluence group has the name \"nobody\""),
        ] {
            let (result, out, writes) = run_revoke(command, b"").await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains(wanted), "{err}");
            assert_eq!(out, "");
            assert!(writes.is_empty());
        }
    }
}
