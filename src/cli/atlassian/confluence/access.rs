//! CLI commands for the general access and specific access of Confluence
//! content (rust-works/jiraiya#769).

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Args, Parser, Subcommand, ValueEnum};

use crate::atlassian::confluence_api::{inactive_entry_note, ConfluenceApi, SubjectAccess};
use crate::atlassian::confluence_types::{ConfluenceAccess, ConfluenceContentType, GeneralAccess};
use crate::cli::atlassian::format::{write_listing, Cell, Column, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// Shows and changes the general access and specific access of Confluence content.
#[derive(Parser)]
pub struct AccessCommand {
    /// The access subcommand to execute.
    #[command(subcommand)]
    pub command: AccessSubcommands,
}

/// Access subcommands.
#[derive(Subcommand)]
pub enum AccessSubcommands {
    /// Shows the general access of content, and who is listed in its specific access (mirrors the `confluence_access_get` MCP tool).
    ///
    /// General access is `open`, `edit-restricted` (only those listed with `update` may edit) or `view-restricted` (only those listed may view or edit). The list holds users and groups by ID, each with `read` (view) or `update` (view and edit): Confluence gives no names or email addresses here.
    ///
    /// Entries stay listed while general access leaves them without effect, and `restriction get`, which names users and groups, leaves those out. Neither setting includes what is inherited from ancestors (see `restriction get --inherited`), and space permissions apply as well.
    Get(GetCommand),
    /// Sets the general access of content (mirrors the `confluence_access_set` MCP tool).
    ///
    /// The users and groups listed stay. Confluence refuses a change that would remove your own edit access, and jiraiya never overrides that: before restricting, list yourself, or a group you are in, with `access grant --operation update`.
    ///
    /// Prompts for confirmation unless `--force`. Nothing is sent when general access is already what is asked.
    Set(SetCommand),
    /// Lists a user or group in the specific access of content, or changes how it is listed (mirrors the `confluence_access_grant` MCP tool).
    ///
    /// Each is listed once: `--operation update` lets it view and edit, and `read` view only, so `read` takes editing from one listed with `update`. General access is not changed, and the output says when it leaves the entry without effect. Confluence refuses a change that would remove your own edit access.
    Grant(GrantCommand),
    /// Takes a user or group off the specific access of content (mirrors the `confluence_access_revoke` MCP tool).
    ///
    /// General access is not changed. Confluence refuses a removal that would take your own edit access away. Prompts for confirmation unless `--force`. Nothing is sent when it is not listed.
    Revoke(RevokeCommand),
}

impl AccessCommand {
    /// Executes the access command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        match self.command {
            AccessSubcommands::Get(cmd) => cmd.run(&api, &mut writer).await,
            AccessSubcommands::Set(cmd) => cmd.run(&api, &mut reader, &mut writer).await,
            AccessSubcommands::Grant(cmd) => cmd.run(&api, &mut writer).await,
            AccessSubcommands::Revoke(cmd) => cmd.run(&api, &mut reader, &mut writer).await,
        }
    }
}

/// Shows general access and specific access.
#[derive(Parser)]
pub struct GetCommand {
    /// ID of a page, blog post, folder, whiteboard or database. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl GetCommand {
    /// Reads the access with the given API and writes it to `out`.
    async fn run(&self, api: &ConfluenceApi, out: &mut (dyn Write + Send)) -> Result<()> {
        let access = api.get_content_access(&self.id).await?;
        write_listing(&access, &self.output, out, || access_listing(&access))
    }
}

/// Access as a listing of one user or group per row. `csv` and `plain` repeat
/// the general access on each row, and have one row for it when nobody is
/// listed.
fn access_listing(access: &ConfluenceAccess) -> Listing {
    let general = &access.general_access;
    let mut data = Table::new([
        Column::new("GENERAL ACCESS"),
        Column::new("OPERATION"),
        Column::new("TYPE"),
        Column::new("ID"),
    ]);
    let mut shown = Table::new(["OPERATION", "TYPE", "ID"]);
    for entry in &access.specific_access {
        let cells = [&entry.operation, &entry.principal_type, &entry.principal_id];
        data.push(
            std::iter::once(general)
                .chain(cells)
                .map(Cell::from)
                .collect(),
        );
        shown.push(cells.into_iter().map(Cell::from).collect());
    }
    if access.specific_access.is_empty() {
        let none = || Cell::optional(None::<&str>);
        data.push(vec![Cell::new(general), none(), none(), none()]);
    }

    let blog_post = ConfluenceContentType::BlogPost;
    let is_blog_post = access.content_type == blog_post.as_str();
    let noun = if is_blog_post {
        blog_post.noun()
    } else {
        &access.content_type
    };
    let mut text = format!(
        "General access of {}: {}\n",
        terminal::line(&format!("{noun} {}", access.id)),
        terminal::line(general)
    );
    if access.specific_access.is_empty() {
        text.push_str("No user or group is listed in its specific access.\n");
    } else {
        text.push('\n');
        text.push_str(&shown.text());
    }
    let mut notes: Vec<&str> = access
        .specific_access
        .iter()
        .filter_map(|entry| inactive_entry_note(general, &entry.operation))
        .map(|_| {
            if general == GeneralAccess::Open.as_str() {
                "The entries listed restrict nothing while general access is open."
            } else {
                "read entries have no effect while general access is edit-restricted."
            }
        })
        .take(1)
        .collect();
    // A blog post is in no tree.
    if !is_blog_post {
        notes.push(
            "View restrictions inherited from ancestors are not included: see `confluence \
             restriction get --inherited`.",
        );
    }
    for note in notes {
        text.push('\n');
        text.push_str(note);
        text.push('\n');
    }
    Listing::new(data).text(text)
}

/// A setting of general access.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum GeneralAccessArg {
    /// No restriction of its own.
    Open,
    /// Only those listed with update may edit.
    EditRestricted,
    /// Only those listed may view or edit.
    ViewRestricted,
}

impl From<GeneralAccessArg> for GeneralAccess {
    fn from(arg: GeneralAccessArg) -> Self {
        match arg {
            GeneralAccessArg::Open => Self::Open,
            GeneralAccessArg::EditRestricted => Self::EditRestricted,
            GeneralAccessArg::ViewRestricted => Self::ViewRestricted,
        }
    }
}

/// Sets general access.
#[derive(Parser)]
pub struct SetCommand {
    /// ID of a page, blog post, folder, whiteboard or database. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The general access to set.
    #[arg(long, value_enum)]
    pub general: GeneralAccessArg,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would change without changing it. Reads the general access.
    #[arg(long)]
    pub dry_run: bool,
}

impl SetCommand {
    /// Sets the general access, taking explicit API and IO handles.
    async fn run(
        &self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let wanted = GeneralAccess::from(self.general);
        let target = api.find_access_target(&self.id).await?;
        let content = terminal::line(&target.label());
        if target.general_access == wanted.as_str() {
            safe_writeln!(
                writer,
                "The general access of {content} is already {}; nothing {}.",
                wanted.as_str(),
                if self.dry_run {
                    "would change"
                } else {
                    "was changed"
                }
            )?;
            return Ok(());
        }
        let what = format!(
            "the general access of {content} from {} to {}",
            terminal::line(&target.general_access),
            wanted.as_str()
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Change {what} ({})? [y/N] ", wanted.effect()),
                dry_run_message: &format!("Would change {what} ({}).", wanted.effect()),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.set_general_access(&target, wanted).await?;
            safe_writeln!(writer, "Changed {what}.")?;
        }
        Ok(())
    }
}

/// How a user or group is listed in specific access.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum AccessOperation {
    /// May view.
    Read,
    /// May view and edit.
    Update,
}

impl AccessOperation {
    fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Update => "update",
        }
    }
}

/// The user or group of a grant or revocation.
#[derive(Args)]
pub struct PrincipalArgs {
    /// Atlassian `accountId` of the user. Mutually exclusive with `--group`.
    #[arg(long, conflicts_with = "group")]
    pub account_id: Option<String>,

    /// Group ID or name; a name is looked up to find its ID (see
    /// `confluence group search`). Mutually exclusive with `--account-id`.
    #[arg(long, conflicts_with = "account_id")]
    pub group: Option<String>,
}

impl PrincipalArgs {
    /// Reads how `content_id` lists the user or group named.
    async fn read(
        &self,
        api: &ConfluenceApi,
        content_id: &str,
        operation: Option<&str>,
    ) -> Result<SubjectAccess> {
        api.read_subject_access(
            content_id,
            operation,
            self.account_id.as_deref(),
            self.group.as_deref(),
        )
        .await
    }
}

/// Lists a user or group in specific access.
#[derive(Parser)]
pub struct GrantCommand {
    /// ID of a page, blog post, folder, whiteboard or database. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// What the user or group may do.
    #[arg(long, value_enum)]
    pub operation: AccessOperation,

    /// The user or group.
    #[command(flatten)]
    pub principal: PrincipalArgs,
}

impl GrantCommand {
    /// Lists the user or group, taking explicit API and output handles.
    async fn run(&self, api: &ConfluenceApi, writer: &mut (dyn Write + Send)) -> Result<()> {
        let operation = self.operation.as_str();
        let read = self.principal.read(api, &self.id, Some(operation)).await?;
        let who = terminal::line(&read.subject.label());
        let content = terminal::line(&read.target.label());
        if read.operations == [operation] {
            safe_writeln!(
                writer,
                "The specific access of {content} already lists {who} with {operation}; nothing \
                 was changed."
            )?;
        } else {
            api.grant_access(&read.target, &read.subject, operation)
                .await?;
            let before = if read.operations.is_empty() {
                String::new()
            } else {
                format!(" (was {})", terminal::line(&read.operations.join(" and ")))
            };
            safe_writeln!(
                writer,
                "Listed {who} with {operation} in the specific access of {content}{before}."
            )?;
        }
        if let Some(note) = inactive_entry_note(&read.target.general_access, operation) {
            safe_writeln!(writer, "{note}")?;
        }
        Ok(())
    }
}

/// Takes a user or group off specific access.
#[derive(Parser)]
pub struct RevokeCommand {
    /// ID of a page, blog post, folder, whiteboard or database. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The user or group.
    #[command(flatten)]
    pub principal: PrincipalArgs,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Prints what would be removed without removing it. Reads the site to
    /// look up a group, and how the content lists the user or group.
    #[arg(long)]
    pub dry_run: bool,
}

impl RevokeCommand {
    /// Removes the entry, taking explicit API and IO handles.
    async fn run(
        &self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let read = self.principal.read(api, &self.id, None).await?;
        let who = terminal::line(&read.subject.label());
        let content = terminal::line(&read.target.label());
        if read.operations.is_empty() {
            safe_writeln!(
                writer,
                "The specific access of {content} does not list {who}; nothing {}.",
                if self.dry_run {
                    "would be removed"
                } else {
                    "was removed"
                }
            )?;
            return Ok(());
        }
        let what = format!(
            "{who}, listed with {}, from the specific access of {content}",
            terminal::line(&read.operations.join(" and "))
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &format!("Remove {what}? [y/N] "),
                dry_run_message: &format!("Would remove {what}."),
                force: self.force,
                dry_run: self.dry_run,
            },
            reader,
            writer,
        )?;
        if outcome == GuardOutcome::Proceed {
            api.revoke_access(&read.target, &read.subject).await?;
            safe_writeln!(writer, "Removed {what}.")?;
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_types::ConfluenceAccessEntry;

    const ACCOUNT: &str = "000000000000000000000abc";
    const STATE: &str = "/wiki/api/v2/pages/123/restriction-state";
    const PERMISSIONS: &str = "/wiki/api/v2/pages/123/permissions";

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap())
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, response: ResponseTemplate) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn ok(body: Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    /// Page 123 with general access `state`, listing the test user with
    /// `operations`, and taking every write.
    async fn page(state: &str, operations: &[&str]) -> MockServer {
        let server = MockServer::start().await;
        let entries: Vec<Value> = operations
            .iter()
            .map(|operation| {
                json!({
                    "operation": operation,
                    "principal": {"principalType": "user", "principalId": ACCOUNT},
                })
            })
            .collect();
        mount(&server, "GET", STATE, ok(json!({"state": state}))).await;
        mount(&server, "GET", PERMISSIONS, ok(json!({"results": entries}))).await;
        mount(
            &server,
            "POST",
            PERMISSIONS,
            ok(json!({"results": [], "_links": {}})),
        )
        .await;
        mount(&server, "DELETE", PERMISSIONS, ResponseTemplate::new(204)).await;
        server
    }

    /// The method of each request that changes the site.
    async fn writes(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.method.to_string())
            .filter(|method| method != "GET")
            .collect()
    }

    fn set(general: GeneralAccessArg, force: bool, dry_run: bool) -> SetCommand {
        SetCommand {
            id: "123".to_string(),
            general,
            force,
            dry_run,
        }
    }

    async fn run_set(server: &MockServer, command: SetCommand, answer: &str) -> String {
        let mut out = Vec::<u8>::new();
        command
            .run(&api(server), &mut Cursor::new(answer.to_string()), &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn principal() -> PrincipalArgs {
        PrincipalArgs {
            account_id: Some(ACCOUNT.to_string()),
            group: None,
        }
    }

    async fn run_grant(server: &MockServer, operation: AccessOperation) -> String {
        let command = GrantCommand {
            id: "123".to_string(),
            operation,
            principal: principal(),
        };
        let mut out = Vec::<u8>::new();
        command.run(&api(server), &mut out).await.unwrap();
        String::from_utf8(out).unwrap()
    }

    async fn run_revoke(server: &MockServer, force: bool, dry_run: bool, answer: &str) -> String {
        let command = RevokeCommand {
            id: "123".to_string(),
            principal: principal(),
            force,
            dry_run,
        };
        let mut out = Vec::<u8>::new();
        command
            .run(&api(server), &mut Cursor::new(answer.to_string()), &mut out)
            .await
            .unwrap();
        String::from_utf8(out).unwrap()
    }

    fn access(content_type: &str, general: &str, operations: &[&str]) -> ConfluenceAccess {
        ConfluenceAccess {
            id: "123".to_string(),
            content_type: content_type.to_string(),
            general_access: general.to_string(),
            set_at: None,
            set_by: None,
            specific_access: operations
                .iter()
                .map(|operation| ConfluenceAccessEntry {
                    operation: (*operation).to_string(),
                    principal_type: "user".to_string(),
                    principal_id: "acc-1".to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn the_listing_shows_the_general_access_and_each_entry() {
        let listing = access_listing(&access("page", "view-restricted", &["update"]));

        assert_eq!(
            listing.table_view(),
            "General access of page 123: view-restricted\n\
             \n\
             OPERATION  TYPE  ID\n\
             ---------  ----  --\n\
             update     user  acc-1\n\
             \n\
             View restrictions inherited from ancestors are not included: see `confluence \
             restriction get --inherited`.\n"
        );
        assert_eq!(
            listing.csv_view(),
            "GENERAL ACCESS,OPERATION,TYPE,ID\r\nview-restricted,update,user,acc-1\r\n"
        );
    }

    #[test]
    fn nobody_listed_still_gives_the_general_access_in_every_form() {
        let listing = access_listing(&access("blogpost", "open", &[]));

        assert_eq!(
            listing.table_view(),
            "General access of blog post 123: open\n\
             No user or group is listed in its specific access.\n"
        );
        assert_eq!(listing.plain_view(), "open\t\t\t\n");
    }

    #[test]
    fn entries_without_effect_are_pointed_out_once() {
        let open = access_listing(&access("blogpost", "open", &["read", "update"])).table_view();
        assert_eq!(open.matches("restrict nothing while").count(), 1, "{open}");

        let edit = access_listing(&access("blogpost", "edit-restricted", &["read", "update"]))
            .table_view();
        assert!(
            edit.ends_with(
                "\nread entries have no effect while general access is edit-restricted.\n"
            ),
            "{edit}"
        );

        let edit = access_listing(&access("blogpost", "edit-restricted", &["update"])).table_view();
        assert!(!edit.contains("no effect"), "{edit}");
    }

    #[tokio::test]
    async fn get_writes_the_access_read() {
        let server = page("VIEW_RESTRICTED", &["update"]).await;
        let command = GetCommand {
            id: "123".to_string(),
            output: OutputFormat::Jsonl,
        };
        let mut out = Vec::<u8>::new();

        command.run(&api(&server), &mut out).await.unwrap();

        let written: Value = serde_json::from_slice(&out).unwrap();
        assert_eq!(written["general_access"], "view-restricted");
        assert_eq!(written["specific_access"][0]["principal_id"], ACCOUNT);
    }

    #[tokio::test]
    async fn set_asks_first_and_sends_only_what_is_confirmed() {
        let server = page("OPEN", &[]).await;
        mount(
            &server,
            "PUT",
            STATE,
            ok(json!({"state": "VIEW_RESTRICTED"})),
        )
        .await;
        let wanted = GeneralAccessArg::ViewRestricted;

        let declined = run_set(&server, set(wanted, false, false), "n\n").await;
        assert_eq!(
            declined,
            "Change the general access of page 123 from open to view-restricted (only those \
             listed may view or edit it)? [y/N] Cancelled.\n"
        );
        let dry_run = run_set(&server, set(wanted, true, true), "").await;
        assert_eq!(
            dry_run,
            "Would change the general access of page 123 from open to view-restricted (only \
             those listed may view or edit it).\n"
        );
        assert!(writes(&server).await.is_empty());

        let forced = run_set(&server, set(wanted, true, false), "").await;
        assert_eq!(
            forced,
            "Changed the general access of page 123 from open to view-restricted.\n"
        );
        let answered = run_set(&server, set(wanted, false, false), "y\n").await;
        assert!(answered.ends_with("to view-restricted.\n"), "{answered}");
        assert_eq!(writes(&server).await, ["PUT", "PUT"]);
    }

    #[tokio::test]
    async fn set_sends_nothing_when_nothing_would_change() {
        let server = page("EDIT_RESTRICTED", &[]).await;
        let wanted = GeneralAccessArg::EditRestricted;

        for (dry_run, tail) in [
            (false, "nothing was changed"),
            (true, "nothing would change"),
        ] {
            let out = run_set(&server, set(wanted, false, dry_run), "").await;
            assert_eq!(
                out,
                format!("The general access of page 123 is already edit-restricted; {tail}.\n")
            );
        }
        assert!(writes(&server).await.is_empty());
    }

    #[test]
    fn each_general_access_argument_names_its_setting() {
        for (arg, expected) in GeneralAccessArg::value_variants()
            .iter()
            .zip(GeneralAccess::ALL)
        {
            assert_eq!(GeneralAccess::from(*arg), expected);
            let name = arg.to_possible_value().unwrap();
            assert_eq!(name.get_name(), expected.as_str());
        }
    }

    #[tokio::test]
    async fn grant_says_what_it_listed_and_what_was_there() {
        let server = page("VIEW_RESTRICTED", &[]).await;
        assert_eq!(
            run_grant(&server, AccessOperation::Read).await,
            format!("Listed user {ACCOUNT} with read in the specific access of page 123.\n")
        );

        let server = page("VIEW_RESTRICTED", &["update"]).await;
        assert_eq!(
            run_grant(&server, AccessOperation::Read).await,
            format!(
                "Listed user {ACCOUNT} with read in the specific access of page 123 (was \
                 update).\n"
            )
        );
        assert_eq!(writes(&server).await, ["POST"]);
    }

    #[tokio::test]
    async fn grant_sends_nothing_for_an_entry_already_there_and_says_if_it_has_no_effect() {
        let server = page("OPEN", &["update"]).await;

        assert_eq!(
            run_grant(&server, AccessOperation::Update).await,
            format!(
                "The specific access of page 123 already lists user {ACCOUNT} with update; \
                 nothing was changed.\n\
                 General access is open, so this entry restricts nothing until that changes.\n"
            )
        );
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn revoke_asks_first_and_sends_only_what_is_confirmed() {
        let server = page("OPEN", &["read"]).await;
        let what =
            format!("user {ACCOUNT}, listed with read, from the specific access of page 123");

        assert_eq!(
            run_revoke(&server, false, false, "n\n").await,
            format!("Remove {what}? [y/N] Cancelled.\n")
        );
        assert_eq!(
            run_revoke(&server, false, true, "").await,
            format!("Would remove {what}.\n")
        );
        assert!(writes(&server).await.is_empty());

        assert_eq!(
            run_revoke(&server, true, false, "").await,
            format!("Removed {what}.\n")
        );
        assert_eq!(writes(&server).await, ["DELETE"]);
    }

    #[tokio::test]
    async fn revoke_sends_nothing_for_one_not_listed() {
        let server = page("OPEN", &[]).await;

        for (force, dry_run, tail) in [
            (false, false, "nothing was removed"),
            (true, false, "nothing was removed"),
            (false, true, "nothing would be removed"),
        ] {
            assert_eq!(
                run_revoke(&server, force, dry_run, "").await,
                format!("The specific access of page 123 does not list user {ACCOUNT}; {tail}.\n")
            );
        }
        assert!(writes(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_failure_to_write_an_outcome_is_reported() {
        use crate::test_support::failing_io::FailingWriter;

        let listed = page("OPEN", &["update"]).await;
        let unlisted = page("OPEN", &[]).await;
        let grant = |operation| GrantCommand {
            id: "123".to_string(),
            operation,
            principal: principal(),
        };
        let revoke = RevokeCommand {
            id: "123".to_string(),
            principal: principal(),
            force: true,
            dry_run: false,
        };
        let mut no_answer = Cursor::new(Vec::new());

        let failures = [
            set(GeneralAccessArg::Open, true, false)
                .run(&api(&listed), &mut no_answer, &mut FailingWriter)
                .await,
            grant(AccessOperation::Update)
                .run(&api(&listed), &mut FailingWriter)
                .await,
            grant(AccessOperation::Read)
                .run(&api(&unlisted), &mut FailingWriter)
                .await,
            revoke
                .run(&api(&unlisted), &mut no_answer, &mut FailingWriter)
                .await,
        ];

        for failure in failures {
            let message = format!("{:#}", failure.unwrap_err());
            assert!(message.contains("simulated write failure"), "{message}");
        }
    }

    /// Runs each subcommand through [`AccessCommand::execute`], which fails
    /// against a site that has nothing.
    #[tokio::test]
    #[allow(clippy::await_holding_lock)]
    async fn execute_dispatches_each_subcommand() {
        let server = MockServer::start().await;
        let _env = crate::test_support::atlassian_env::AtlassianEnvGuard::new(
            &server.uri(),
            "u@t.com",
            "tok",
        );
        for command in [
            AccessSubcommands::Get(GetCommand {
                id: "123".to_string(),
                output: OutputFormat::Table,
            }),
            AccessSubcommands::Set(set(GeneralAccessArg::Open, true, false)),
            AccessSubcommands::Grant(GrantCommand {
                id: "123".to_string(),
                operation: AccessOperation::Update,
                principal: principal(),
            }),
            AccessSubcommands::Revoke(RevokeCommand {
                id: "123".to_string(),
                principal: principal(),
                force: true,
                dry_run: false,
            }),
        ] {
            assert!(AccessCommand { command }.execute().await.is_err());
        }
    }
}
