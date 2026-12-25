//! CLI commands that manage JIRA projects: creating, updating, deleting,
//! archiving and restoring one.

use std::io::{self, BufRead, Write};

use anyhow::{bail, Result};
use clap::{Parser, ValueEnum};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::delete_target::capitalised;
use crate::atlassian::jira_project::{
    JiraNewProject, JiraNewProjectSchemes, JiraProjectAssigneeType, JiraProjectEdit,
    JiraProjectType, ProjectSchemesPlan, ProjectState, SHARING_IS_NOT_COPYING,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, safe_writeln};

/// The kind of project to create.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CliProjectType {
    /// A business project.
    Business,
    /// A software project.
    Software,
    /// A Jira Service Management project.
    #[value(alias = "service_desk")]
    ServiceDesk,
    /// A Jira Customer Service Management project.
    #[value(alias = "customer_service")]
    CustomerService,
}

impl From<CliProjectType> for JiraProjectType {
    fn from(value: CliProjectType) -> Self {
        match value {
            CliProjectType::Business => Self::Business,
            CliProjectType::Software => Self::Software,
            CliProjectType::ServiceDesk => Self::ServiceDesk,
            CliProjectType::CustomerService => Self::CustomerService,
        }
    }
}

/// Whom a project's new issues are assigned to by default.
#[derive(Copy, Clone, Debug, PartialEq, Eq, ValueEnum)]
pub enum CliProjectAssigneeType {
    /// The project's lead.
    #[value(alias = "PROJECT_LEAD")]
    ProjectLead,
    /// Nobody.
    #[value(alias = "UNASSIGNED")]
    Unassigned,
}

impl From<CliProjectAssigneeType> for JiraProjectAssigneeType {
    fn from(value: CliProjectAssigneeType) -> Self {
        match value {
            CliProjectAssigneeType::ProjectLead => Self::ProjectLead,
            CliProjectAssigneeType::Unassigned => Self::Unassigned,
        }
    }
}

/// Creates a JIRA project.
#[derive(Parser)]
pub struct CreateCommand {
    /// Key of the new project, 2 to 10 characters: an uppercase letter, then
    /// uppercase letters or digits.
    #[arg(long)]
    pub key: String,

    /// Name of the new project.
    #[arg(long)]
    pub name: String,

    /// Project type. May be left out when --template or --shared-with is
    /// given.
    #[arg(
        long = "type",
        value_enum,
        ignore_case = true,
        required_unless_present_any = ["template", "shared_with"]
    )]
    pub project_type: Option<CliProjectType>,

    /// Template key, such as
    /// `com.pyxis.greenhopper.jira:gh-simplified-agility-scrum`. Without one,
    /// Jira picks the default of the type.
    #[arg(long, value_name = "TEMPLATE_KEY")]
    pub template: Option<String>,

    /// Project lead: an account ID or `me` (default: me).
    #[arg(long, value_name = "USER")]
    pub lead: Option<String>,

    /// Project description.
    #[arg(long)]
    pub description: Option<String>,

    /// Link to information about the project.
    #[arg(long)]
    pub url: Option<String>,

    /// Whom new issues are assigned by default.
    #[arg(long, value_enum, ignore_case = true)]
    pub assignee_type: Option<CliProjectAssigneeType>,

    /// Uses the schemes of this company-managed project, so that the two share
    /// its workflows, screens and permissions: nothing is copied. A scheme
    /// flag given beside it wins. Also takes the project's URL.
    #[arg(long, value_name = "PROJECT", value_parser = pasted_url::project_key)]
    pub shared_with: Option<String>,

    /// Existing workflow scheme to use, by ID. Not with --template.
    #[arg(long, value_name = "ID")]
    pub workflow_scheme: Option<u64>,

    /// Existing issue type scheme to use, by ID. Not with --template.
    #[arg(long, value_name = "ID")]
    pub issue_type_scheme: Option<u64>,

    /// Existing issue type screen scheme to use, by ID. Not with --template.
    #[arg(long, value_name = "ID")]
    pub issue_type_screen_scheme: Option<u64>,

    /// Existing field scheme to use, by ID. Not with --template.
    #[arg(long, value_name = "ID")]
    pub field_scheme: Option<u64>,

    /// Existing permission scheme to use, by ID.
    #[arg(long, value_name = "ID")]
    pub permission_scheme: Option<u64>,

    /// Existing notification scheme to use, by ID.
    #[arg(long, value_name = "ID")]
    pub notification_scheme: Option<u64>,

    /// Existing issue security scheme to use, by ID.
    #[arg(long, value_name = "ID")]
    pub issue_security_scheme: Option<u64>,

    /// Checks the key and name, and prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl CreateCommand {
    /// Creates the project.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        self.run(&client, &mut io::stdout()).await
    }

    /// Creates the project, or with `--dry-run` shows how.
    async fn run(&self, client: &AtlassianClient, out: &mut (dyn Write + Send)) -> Result<()> {
        let new = JiraNewProject {
            key: &self.key,
            name: &self.name,
            project_type: self.project_type.map(Into::into),
            template: self.template.as_deref(),
            shared_with: self.shared_with.as_deref(),
            schemes: JiraNewProjectSchemes {
                workflow: self.workflow_scheme,
                issue_type: self.issue_type_scheme,
                issue_type_screen: self.issue_type_screen_scheme,
                field: self.field_scheme,
                permission: self.permission_scheme,
                notification: self.notification_scheme,
                issue_security: self.issue_security_scheme,
            },
            lead: self.lead.as_deref(),
            description: self.description.as_deref(),
            url: self.url.as_deref(),
            assignee_type: self.assignee_type.map(Into::into),
        };
        let plan = client.plan_project_create(&new).await?;
        if self.dry_run {
            client.check_project_create(&plan).await?;
            let mut heading = format!(
                "Would create project {} ({})",
                terminal::line(&plan.key),
                terminal::line(&plan.name)
            );
            let schemes = if let Some(sharing) = &plan.sharing {
                heading = format!("{heading}, {}", sharing.heading());
                format!("{}\n\n", schemes_text(sharing))
            } else {
                String::new()
            };
            safe_writeln!(
                out,
                "{heading}.\n\n{schemes}POST {}\n{}\n\nNot checked: {}.",
                plan.path,
                terminal::json(&serde_json::to_string_pretty(&plan.body)?),
                plan.not_checked(),
            )?;
            return Ok(());
        }
        let created = client.send_project_create(&plan).await?;
        safe_writeln!(
            out,
            "Created project {} (id: {}).",
            terminal::line(&created.key),
            terminal::line(&created.id)
        )?;
        if let Some(sharing) = &plan.sharing {
            // Reading them back can fail, after the project is there.
            let check = client.confirm_project_schemes(&plan, &created).await?;
            let said = if check.confirmed {
                format!("It was created {}.", sharing.heading())
            } else {
                format!(
                    "It was asked to be created {}, but that could not be confirmed.",
                    sharing.heading()
                )
            };
            safe_writeln!(out, "\n{said}\n{}", schemes_text(sharing))?;
            for note in check.notes {
                safe_writeln!(out, "{}", terminal::line(&note))?;
            }
        }
        Ok(())
    }
}

/// The schemes a new project is given, one a line, and that they are shared.
fn schemes_text(sharing: &ProjectSchemesPlan) -> String {
    format!(
        "  {}\n\n{SHARING_IS_NOT_COPYING}",
        sharing.lines().join("\n  ")
    )
}

/// Updates a JIRA project.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Project key (e.g., "PROJ") or ID.
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
    pub project: String,

    /// New project name.
    #[arg(long)]
    pub name: Option<String>,

    /// New description; "" clears it.
    #[arg(long)]
    pub description: Option<String>,

    /// New link to information about the project; "" clears it.
    #[arg(long)]
    pub url: Option<String>,

    /// New project lead: an account ID or `me`.
    #[arg(long, value_name = "USER")]
    pub lead: Option<String>,

    /// Whom new issues are assigned by default.
    #[arg(long, value_enum, ignore_case = true)]
    pub assignee_type: Option<CliProjectAssigneeType>,

    /// Reads the project and prints the request without sending it.
    #[arg(long)]
    pub dry_run: bool,
}

impl UpdateCommand {
    /// Updates the project.
    pub async fn execute(self) -> Result<()> {
        // Refused before credentials are asked for.
        if self.edit() == JiraProjectEdit::default() {
            bail!(
                "Nothing to update: pass --name, --description, --url, --lead and/or \
                 --assignee-type."
            );
        }
        let (client, _instance_url) = create_client()?;
        self.run(&client, &mut io::stdout()).await
    }

    /// The changes the flags ask for.
    fn edit(&self) -> JiraProjectEdit<'_> {
        JiraProjectEdit {
            name: self.name.as_deref(),
            description: self.description.as_deref(),
            url: self.url.as_deref(),
            lead: self.lead.as_deref(),
            assignee_type: self.assignee_type.map(Into::into),
        }
    }

    /// Updates the project, or with `--dry-run` shows how.
    async fn run(&self, client: &AtlassianClient, out: &mut (dyn Write + Send)) -> Result<()> {
        let plan = client
            .plan_project_update(&self.project, &self.edit())
            .await?;
        let key = terminal::line(&plan.key);
        if self.dry_run {
            safe_writeln!(
                out,
                "Would update project {key} ({}).\n\nPUT {}\n{}",
                terminal::line(&plan.name),
                plan.path,
                terminal::json(&serde_json::to_string_pretty(&plan.body)?),
            )?;
            return Ok(());
        }
        client.send_project_update(&plan).await?;
        safe_writeln!(out, "Updated project {key}.")?;
        Ok(())
    }
}

/// Deletes a JIRA project.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Project key (e.g., "PROJ") or ID.
    /// Also takes the project's own URL, not one of something inside it.
    #[arg(value_parser = pasted_url::own_project_key)]
    pub project: String,

    /// Deletes the project for good instead of moving it to the trash, also
    /// one already there. This cannot be undone.
    #[arg(long)]
    pub permanent: bool,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Reads the project and prints what would be deleted without deleting it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Deletes the project.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.run_with_io(&client, &mut reader, &mut writer).await
    }

    /// Reads the project, asks, reads it again and deletes it.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut plan = client
            .plan_project_delete(&self.project, self.permanent)
            .await?;
        let action = plan.action();
        let restore = format!("`jira project restore {}`", plan.project.key);
        let consequences = plan.consequences(&restore);
        let prompt = format!("{}? {consequences} [y/N] ", capitalised(&action));
        let dry_run_message = format!("Would {action}. {consequences}\n\nDELETE {}", plan.path);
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
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            // Nothing is deleted if it changed while the question waited
            // (rust-works/jiraiya#728).
            let again = client
                .plan_project_delete(&plan.project.id, self.permanent)
                .await;
            match again {
                Ok(again) => {
                    plan.recheck(Ok(again.clone()))?;
                    plan = again;
                }
                Err(err) => plan.recheck(Err(err))?,
            }
        }
        client.send_project_delete(&plan).await?;
        safe_writeln!(writer, "{}", plan.done())?;
        Ok(())
    }
}

/// Archives a JIRA project.
#[derive(Parser)]
pub struct ArchiveProjectCommand {
    /// Project key (e.g., "PROJ") or ID.
    /// Also takes the project's own URL, not one of something inside it.
    #[arg(value_parser = pasted_url::own_project_key)]
    pub project: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Reads the project and prints what would be archived without doing it.
    #[arg(long)]
    pub dry_run: bool,
}

impl ArchiveProjectCommand {
    /// Archives the project.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Reads the project, asks, reads it again and archives it.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut plan = client.plan_project_archive(&self.project).await?;
        let action = format!("archive {}", plan.project.named());
        let consequences =
            plan.consequences(&format!("`jira project restore {}`", plan.project.key));
        let prompt = format!("{}? {consequences} [y/N] ", capitalised(&action));
        let dry_run_message = format!("Would {action}. {consequences}\n\nPOST {}", plan.path);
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
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        if !self.force {
            match client.plan_project_archive(&plan.project.id).await {
                Ok(again) => {
                    plan.recheck(Ok(again.clone()))?;
                    plan = again;
                }
                Err(err) => plan.recheck(Err(err))?,
            }
        }
        client.send_project_archive(&plan).await?;
        safe_writeln!(
            writer,
            "Archived {}. `jira project restore {}` brings it back.",
            plan.project.named(),
            plan.project.key
        )?;
        Ok(())
    }
}

/// Restores a JIRA project from the trash or the archive.
#[derive(Parser)]
pub struct RestoreCommand {
    /// Project key (e.g., "PROJ") or ID.
    /// Also takes the project's URL.
    #[arg(value_parser = pasted_url::project_key)]
    pub project: String,

    /// Skips the confirmation prompt, which restoring an archived project
    /// asks.
    #[arg(long)]
    pub force: bool,

    /// Reads the project and prints what would be restored without doing it.
    #[arg(long)]
    pub dry_run: bool,
}

impl RestoreCommand {
    /// Restores the project.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let mut reader = crate::cli::confirm::stdin_reader();
        self.run_with_io(&client, &mut reader, &mut io::stdout())
            .await
    }

    /// Restores the project, or with `--dry-run` shows how. An archived one is
    /// asked about first; one in the trash is not.
    async fn run_with_io(
        &self,
        client: &AtlassianClient,
        reader: &mut (dyn BufRead + Send),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let plan = client.plan_project_restore(&self.project).await?;
        let named = plan.project.named();
        let archived = plan.project.state == ProjectState::Archived;
        let from = if archived { "archive" } else { "trash" };
        let prompt = format!("Restore {named} from the archive, back into use? [y/N] ");
        let dry_run_message = format!(
            "Would restore {named} from the {from}.\n\nPOST {}",
            plan.path
        );
        let outcome = guard_destructive_with_io(
            &GuardOptions {
                prompt: &prompt,
                dry_run_message: &dry_run_message,
                force: self.force || !archived,
                dry_run: self.dry_run,
            },
            reader,
            out,
        )?;
        if outcome != GuardOutcome::Proceed {
            return Ok(());
        }
        client.send_project_restore(&plan).await?;
        safe_writeln!(out, "Restored {named} from the {from}.")?;
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;

    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_project::tests::server_for_sharing;
    use crate::test_support::atlassian_env::AtlassianEnvGuard;
    use crate::test_support::writes_sent;

    const ME: &str = "123456:00000000-0000-0000-0000-00000000000a";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    fn parse<C: Parser>(args: &[&str]) -> C {
        C::try_parse_from(std::iter::once("cmd").chain(args.iter().copied())).unwrap()
    }

    async fn mount(server: &MockServer, verb: &str, at: &str, status: u16, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(status).set_body_json(body))
            .mount(server)
            .await;
    }

    /// A server with project 10005 (NEW), live or in the trash.
    async fn server_with_project(trashed: bool) -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/search",
            200,
            json!({"values": [{
                "id": "10005", "key": "NEW", "name": "New thing",
                "deleted": trashed, "insight": {"totalIssueCount": 1},
            }]}),
        )
        .await;
        server
    }

    /// A server that takes a create of NEW.
    async fn server_for_create() -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/myself",
            200,
            json!({"accountId": ME, "displayName": "Alice"}),
        )
        .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/projectvalidate/key",
            200,
            json!({"errorMessages": [], "errors": {}}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing"))
            .mount(&server)
            .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project",
            201,
            json!({"id": 10005, "key": "NEW"}),
        )
        .await;
        server
    }

    const CREATE: [&str; 6] = ["--key", "NEW", "--name", "New thing", "--type", "business"];

    #[test]
    fn create_needs_a_type_or_a_template() {
        let base = ["cmd", "--key", "NEW", "--name", "n"];
        assert!(CreateCommand::try_parse_from(base).is_err());
        for extra in [["--template", "a:b"], ["--type", "service_desk"]] {
            CreateCommand::try_parse_from(base.iter().chain(extra.iter())).unwrap();
        }
    }

    #[tokio::test]
    async fn create_reports_the_key_and_id() {
        let server = server_for_create().await;
        let mut out = Vec::<u8>::new();
        parse::<CreateCommand>(&CREATE)
            .run(&client(&server), &mut out)
            .await
            .unwrap();
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Created project NEW (id: 10005).\n"
        );
    }

    #[tokio::test]
    async fn create_dry_run_shows_the_request_and_sends_nothing() {
        let server = server_for_create().await;
        let mut command = parse::<CreateCommand>(&CREATE);
        command.dry_run = true;
        let mut out = Vec::<u8>::new();
        command.run(&client(&server), &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with("Would create project NEW (New thing).\n\nPOST /rest/api/3/project\n")
        );
        assert!(out.contains("\"projectTypeKey\": \"business\""), "{out}");
        assert!(writes_sent(&server).await.is_empty());
    }

    const SHARED: [&str; 6] = [
        "--key",
        "NEW",
        "--name",
        "New thing",
        "--shared-with",
        "PROJ",
    ];

    /// The checks a dry run makes, on top of [`server_for_sharing`].
    async fn mount_create_checks(server: &MockServer) {
        mount(
            server,
            "GET",
            "/rest/api/3/projectvalidate/key",
            200,
            json!({}),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/projectvalidate/validProjectName"))
            .respond_with(ResponseTemplate::new(200).set_body_string("New thing"))
            .mount(server)
            .await;
    }

    #[test]
    fn create_takes_the_scheme_flags_and_needs_no_type_beside_shared_with() {
        let command = parse::<CreateCommand>(&[
            "--key",
            "NEW",
            "--name",
            "n",
            "--shared-with",
            "https://example.atlassian.net/browse/PROJ",
            "--workflow-scheme",
            "1",
            "--issue-type-scheme",
            "2",
            "--issue-type-screen-scheme",
            "3",
            "--field-scheme",
            "4",
            "--permission-scheme",
            "5",
            "--notification-scheme",
            "6",
            "--issue-security-scheme",
            "7",
        ]);
        assert_eq!(command.shared_with.as_deref(), Some("PROJ"));
        assert_eq!(command.issue_security_scheme, Some(7));
        pasted_url::take_parsed_urls();
    }

    #[tokio::test]
    async fn a_shared_dry_run_says_what_is_shared_and_sends_nothing() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        mount_create_checks(&server).await;
        let mut command = parse::<CreateCommand>(&SHARED);
        command.dry_run = true;
        let mut out = Vec::<u8>::new();
        command.run(&client(&server), &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        for said in [
            "Would create project NEW (New thing), sharing schemes with PROJ (Project).\n",
            "\n  workflow scheme: 500 (PROJ workflows)\n",
            "\n  issue security scheme: 902 (Security)\n",
            "\nSharing is not copying: ",
            "\"fieldScheme\": 800",
            "and that Jira takes these schemes for it.\n",
        ] {
            assert!(out.contains(said), "{said}: {out}");
        }
        assert!(!writes_sent(&server)
            .await
            .contains(&"POST /rest/api/3/project".to_string()));
    }

    #[tokio::test]
    async fn a_shared_create_says_that_it_shares() {
        let server = server_for_sharing(Some(901), Some(902)).await;
        let mut out = Vec::<u8>::new();
        parse::<CreateCommand>(&SHARED)
            .run(&client(&server), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(
            out.starts_with(
                "Created project NEW (id: 10005).\n\nIt was created sharing schemes with PROJ \
                 (Project).\n  workflow scheme: 500"
            ),
            "{out}"
        );
        assert!(out.contains("Sharing is not copying: "), "{out}");
    }

    /// The project exists by the time its schemes are read back, so that is
    /// said even when they are not the ones asked for.
    #[tokio::test]
    async fn a_shared_create_that_shares_less_fails_after_saying_it_created() {
        let server = server_for_sharing(Some(901), None).await;
        let mut out = Vec::<u8>::new();
        let err = parse::<CreateCommand>(&SHARED)
            .run(&client(&server), &mut out)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("was created, but"), "{err}");
        assert_eq!(
            String::from_utf8(out).unwrap(),
            "Created project NEW (id: 10005).\n"
        );
    }

    #[tokio::test]
    async fn a_read_back_note_is_printed() {
        // The source has a notification scheme no read back can confirm
        // without the new project.
        let server = server_for_sharing(Some(901), Some(902)).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/project/NEW"))
            .respond_with(ResponseTemplate::new(500))
            .with_priority(1)
            .mount(&server)
            .await;
        let mut out = Vec::<u8>::new();
        parse::<CreateCommand>(&SHARED)
            .run(&client(&server), &mut out)
            .await
            .unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out.contains("could not be read back"), "{out}");
        assert!(
            out.contains(
                "It was asked to be created sharing schemes with PROJ (Project), but that could \
                 not be confirmed."
            ),
            "{out}"
        );
        assert!(!out.contains("It was created"), "{out}");
    }

    #[tokio::test]
    async fn update_confirms_and_its_dry_run_sends_nothing() {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/NEW",
            200,
            json!({"id": "10005", "key": "NEW", "name": "New thing"}),
        )
        .await;
        mount(&server, "PUT", "/rest/api/3/project/NEW", 200, json!({})).await;
        let client = client(&server);
        let mut command = parse::<UpdateCommand>(&["NEW", "--name", "Renamed"]);
        command.dry_run = true;
        let mut out = Vec::<u8>::new();
        command.run(&client, &mut out).await.unwrap();
        assert!(writes_sent(&server).await.is_empty());
        command.dry_run = false;
        command.run(&client, &mut out).await.unwrap();
        let out = String::from_utf8(out).unwrap();
        assert!(out
            .starts_with("Would update project NEW (New thing).\n\nPUT /rest/api/3/project/NEW\n"));
        assert!(out.ends_with("Updated project NEW.\n"), "{out}");
    }

    #[tokio::test]
    async fn update_with_nothing_to_change_is_refused_before_credentials() {
        let err = parse::<UpdateCommand>(&["NEW"])
            .execute()
            .await
            .unwrap_err();
        assert!(err.to_string().starts_with("Nothing to update"), "{err}");
    }

    /// Runs `command` against `server`, answering its question with `input`.
    async fn delete(server: &MockServer, command: &[&str], input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::<u8>::new();
        let result = parse::<DeleteCommand>(command)
            .run_with_io(&client(server), &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    #[tokio::test]
    async fn delete_asks_and_moves_to_the_trash() {
        let server = server_with_project(false).await;
        mount(
            &server,
            "DELETE",
            "/rest/api/3/project/10005",
            204,
            json!(null),
        )
        .await;
        // The second read is by ID.
        let (result, out) = delete(&server, &["NEW"], b"y\n").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Move project NEW (New thing) to the trash? Jira counts 1 issue in it. Jira \
                 keeps it in the trash for 60 days"
            ),
            "{out}"
        );
        assert!(out.ends_with(
            "Moved project NEW (New thing) to the trash. `jira project restore NEW` brings it \
             back.\n"
        ));
        assert_eq!(writes_sent(&server).await.len(), 1);
    }

    #[tokio::test]
    async fn delete_declined_or_unanswered_deletes_nothing() {
        let server = server_with_project(false).await;
        let (result, out) = delete(&server, &["NEW"], b"n\n").await;
        result.unwrap();
        assert!(out.ends_with("Cancelled.\n"), "{out}");
        let (result, _) = delete(&server, &["NEW"], b"").await;
        assert!(result.unwrap_err().to_string().starts_with("Not confirmed"));
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_dry_run_says_what_would_go_even_with_force() {
        let server = server_with_project(false).await;
        let (result, out) = delete(
            &server,
            &["NEW", "--permanent", "--force", "--dry-run"],
            b"",
        )
        .await;
        result.unwrap();
        assert_eq!(
            out,
            "Would permanently delete project NEW (New thing). Jira counts 1 issue in it. \
             Everything in it is lost and cannot be restored.\n\nDELETE \
             /rest/api/3/project/10005?enableUndo=false\n"
        );
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn delete_refuses_a_project_that_changed_while_asked() {
        let server = MockServer::start().await;
        let found = |name: &str| {
            ResponseTemplate::new(200)
                .set_body_json(json!({"values": [{"id": "10005", "key": "NEW", "name": name}]}))
        };
        Mock::given(method("GET"))
            .respond_with(found("New thing"))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(found("Something else"))
            .mount(&server)
            .await;
        let (result, _) = delete(&server, &["NEW"], b"y\n").await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with("Nothing was deleted: the name of project NEW"),
            "{err}"
        );
        assert!(writes_sent(&server).await.is_empty());
    }

    /// The read after the `y` is by the ID the first one found, so a key
    /// that has moved on cannot stand in for the project that was named.
    #[tokio::test]
    async fn delete_reads_the_project_again_by_its_id() {
        let server = MockServer::start().await;
        for (name, value) in [("keys", "NEW"), ("id", "10005")] {
            Mock::given(method("GET"))
                .and(path("/rest/api/3/project/search"))
                .and(query_param(name, value))
                .respond_with(ResponseTemplate::new(200).set_body_json(
                    json!({"values": [{"id": "10005", "key": "NEW", "name": "New thing"}]}),
                ))
                .expect(1)
                .mount(&server)
                .await;
        }
        mount(
            &server,
            "DELETE",
            "/rest/api/3/project/10005",
            204,
            json!(null),
        )
        .await;
        let (result, _) = delete(&server, &["NEW"], b"y\n").await;
        result.unwrap();
    }

    #[tokio::test]
    async fn delete_and_restore_refuse_a_blank_project_without_a_request() {
        let server = server_with_project(false).await;
        for blank in ["", "  "] {
            let (result, _) = delete(&server, &[blank, "--permanent", "--force"], b"").await;
            assert!(result.unwrap_err().to_string().contains("is blank"));
            let err = restore(&server, &[blank], b"").await.0.unwrap_err();
            assert!(err.to_string().contains("is blank"), "{err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// Runs a restore against `server`, answering its question with `input`.
    async fn restore(server: &MockServer, args: &[&str], input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::<u8>::new();
        let result = parse::<RestoreCommand>(args)
            .run_with_io(&client(server), &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    /// Runs an archive against `server`, answering its question with `input`.
    async fn archive(server: &MockServer, args: &[&str], input: &[u8]) -> (Result<()>, String) {
        let mut reader = Cursor::new(input.to_vec());
        let mut out = Vec::<u8>::new();
        let result = parse::<ArchiveProjectCommand>(args)
            .run_with_io(&client(server), &mut reader, &mut out)
            .await;
        (result, String::from_utf8(out).unwrap())
    }

    /// A server with the archived project 10005 (NEW), which it restores.
    async fn server_with_archived() -> MockServer {
        let server = MockServer::start().await;
        mount(
            &server,
            "GET",
            "/rest/api/3/project/search",
            200,
            json!({"values": [{"id": "10005", "key": "NEW", "name": "New thing",
                               "archived": true}]}),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/restore",
            200,
            json!({}),
        )
        .await;
        server
    }

    #[tokio::test]
    async fn archive_asks_and_archives() {
        let server = server_with_project(false).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/archive",
            204,
            json!(null),
        )
        .await;
        let (result, out) = archive(&server, &["NEW"], b"y\n").await;
        result.unwrap();
        assert!(
            out.starts_with(
                "Archive project NEW (New thing)? Jira counts 1 issue in it. The project"
            ),
            "{out}"
        );
        assert!(out.ends_with(
            "Archived project NEW (New thing). `jira project restore NEW` brings it back.\n"
        ));
        assert_eq!(
            writes_sent(&server).await,
            ["POST /rest/api/3/project/10005/archive"]
        );
    }

    #[tokio::test]
    async fn archive_declined_or_previewed_archives_nothing() {
        let server = server_with_project(false).await;
        let (result, out) = archive(&server, &["NEW"], b"n\n").await;
        result.unwrap();
        assert!(out.ends_with("Cancelled.\n"), "{out}");
        let (result, _) = archive(&server, &["NEW"], b"").await;
        assert!(result.unwrap_err().to_string().starts_with("Not confirmed"));
        let (result, out) = archive(&server, &["NEW", "--force", "--dry-run"], b"").await;
        result.unwrap();
        assert!(
            out.ends_with("POST /rest/api/3/project/10005/archive\n"),
            "{out}"
        );
        let (result, _) = archive(&server, &["  ", "--force"], b"").await;
        assert!(result.unwrap_err().to_string().contains("is blank"));
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn archive_refuses_a_project_that_changed_while_asked() {
        let server = MockServer::start().await;
        let found = |archived: bool| {
            ResponseTemplate::new(200).set_body_json(json!({"values": [
                {"id": "10005", "key": "NEW", "name": "New thing", "archived": archived}
            ]}))
        };
        Mock::given(method("GET"))
            .respond_with(found(false))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .respond_with(found(true))
            .mount(&server)
            .await;
        let (result, _) = archive(&server, &["NEW"], b"y\n").await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.starts_with("Nothing was archived"), "{err}");
        assert!(writes_sent(&server).await.is_empty());
    }

    #[tokio::test]
    async fn restoring_an_archived_project_asks_first() {
        let server = server_with_archived().await;
        let (result, out) = restore(&server, &["NEW"], b"n\n").await;
        result.unwrap();
        assert!(
            out.starts_with("Restore project NEW (New thing) from the archive, back into use?"),
            "{out}"
        );
        let (result, _) = restore(&server, &["NEW"], b"").await;
        assert!(result.unwrap_err().to_string().starts_with("Not confirmed"));
        let (result, out) = restore(&server, &["NEW", "--dry-run"], b"").await;
        result.unwrap();
        assert!(out.starts_with("Would restore project NEW (New thing) from the archive."));
        assert!(writes_sent(&server).await.is_empty());
        for args in [&["NEW"][..], &["NEW", "--force"]] {
            let (result, out) = restore(&server, args, b"y\n").await;
            result.unwrap();
            assert!(out.ends_with("Restored project NEW (New thing) from the archive.\n"));
        }
        assert_eq!(writes_sent(&server).await.len(), 2);
    }

    #[test]
    fn delete_takes_only_the_url_of_the_project_itself() {
        for inside in [
            "https://example.atlassian.net/jira/software/projects/NEW/issues/NEW-1",
            "https://example.atlassian.net/jira/software/projects/NEW/boards/1?selectedIssue=NEW-1",
        ] {
            let err = DeleteCommand::try_parse_from(["cmd", inside])
                .err()
                .unwrap()
                .to_string();
            assert!(err.contains("not the project's own URL"), "{err}");
        }
        let command = parse::<DeleteCommand>(&["https://example.atlassian.net/browse/NEW"]);
        assert_eq!(command.project, "NEW");
        pasted_url::take_parsed_urls();
    }

    #[tokio::test]
    async fn restore_restores_and_its_dry_run_sends_nothing() {
        let server = server_with_project(true).await;
        mount(
            &server,
            "POST",
            "/rest/api/3/project/10005/restore",
            200,
            json!({}),
        )
        .await;
        let (result, preview) = restore(&server, &["NEW", "--dry-run"], b"").await;
        result.unwrap();
        assert!(writes_sent(&server).await.is_empty());
        // A project in the trash is restored without a question.
        let (result, out) = restore(&server, &["NEW"], b"").await;
        result.unwrap();
        assert_eq!(
            format!("{preview}{out}"),
            "Would restore project NEW (New thing) from the trash.\n\nPOST \
             /rest/api/3/project/10005/restore\nRestored project NEW (New thing) from the \
             trash.\n"
        );
    }

    /// The public `execute()` wrappers resolve the credentials and reach the
    /// API; `--force` and the dry runs read no standard input.
    #[tokio::test]
    async fn execute_drives_create_client() {
        let server = server_for_create().await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        parse::<CreateCommand>(&CREATE).execute().await.unwrap();
        for failing in [
            parse::<UpdateCommand>(&["NEW", "--name", "n"])
                .execute()
                .await,
            parse::<DeleteCommand>(&["NEW", "--force"]).execute().await,
            parse::<RestoreCommand>(&["NEW"]).execute().await,
            parse::<ArchiveProjectCommand>(&["NEW", "--force"])
                .execute()
                .await,
        ] {
            // Nothing serves a project to read.
            failing.unwrap_err();
        }
    }
}
