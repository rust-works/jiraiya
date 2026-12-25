//! CLI commands for Confluence page templates.

use std::io::{self, BufRead, Write};

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::{
    ConfluenceApi, NewTemplate, TemplateUpdateInput, TemplateUpdatePlan,
    TEMPLATE_DELETE_CONSEQUENCES,
};
use crate::atlassian::confluence_template::{
    ConfluenceTemplate, ConfluenceTemplatePage, TemplateBodyInput, TemplateFormat, TemplateKind,
};
use crate::cli::atlassian::format::{
    print_listing, write_listing, Cell, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::{create_client, read_input};
use crate::cli::atlassian::pasted_url;
use crate::cli::confirm::{guard_destructive_with_io, GuardOptions, GuardOutcome};
use crate::utils::terminal::{self, print_document, safe_writeln, Document};

/// Lists, reads, creates, updates and deletes Confluence page templates.
/// Create a page from one with `confluence create --template`.
#[derive(Parser)]
pub struct TemplateCommand {
    /// The template subcommand to execute.
    #[command(subcommand)]
    pub command: TemplateSubcommands,
}

/// Template subcommands.
#[derive(Subcommand)]
pub enum TemplateSubcommands {
    /// Lists the global or a space's templates (mirrors the `confluence_template_list` MCP tool).
    List(ListCommand),
    /// Prints a template's body as JFM, ADF or storage format (mirrors the `confluence_template_read` MCP tool).
    ///
    /// JFM is the body alone, with no frontmatter: edit it and create a page
    /// with `confluence create FILE --space KEY --title TITLE`, or create one
    /// straight from the template with `confluence create --template ID`.
    Read(ReadCommand),
    /// Creates a Confluence content template (mirrors the `confluence_template_create` MCP tool).
    ///
    /// Reads the template body from `FILE` (or stdin when omitted or `-`). JFM
    /// is body-only markdown with no frontmatter, matching `template read`.
    /// Omit `--space` to create a global template (requires Confluence
    /// Administrator permission); pass `--space KEY` for a space template
    /// (requires space Admin permission).
    ///
    /// Confluence Cloud only.
    Create(CreateCommand),
    /// Updates a Confluence content template (mirrors the `confluence_template_update` MCP tool).
    ///
    /// Reads the template first so any field you omit keeps its current value.
    /// When `--file` is omitted the existing storage body is kept, and gains a
    /// declaration for each template variable that it uses but does not
    /// declare (Confluence drops such a variable from the ADF). Pass
    /// `--description ""` to clear the description, `--label` to replace all
    /// labels, or `--clear-labels` to remove them. Blueprint templates cannot
    /// be updated.
    ///
    /// Confluence Cloud only.
    Update(UpdateCommand),
    /// Permanently deletes a Confluence content template (mirrors the `confluence_template_delete` MCP tool).
    ///
    /// Templates do not go to the trash and cannot be restored. The command
    /// reads the template first, refuses blueprint templates, asks for
    /// confirmation unless `--force` is given, and rechecks the template
    /// after `y`.
    ///
    /// Confluence Cloud only.
    Delete(DeleteCommand),
}

impl TemplateCommand {
    /// Executes the template command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            TemplateSubcommands::List(cmd) => cmd.execute().await,
            TemplateSubcommands::Read(cmd) => cmd.execute().await,
            TemplateSubcommands::Create(cmd) => cmd.execute().await,
            TemplateSubcommands::Update(cmd) => cmd.execute().await,
            TemplateSubcommands::Delete(cmd) => cmd.execute().await,
        }
    }
}

/// Lists Confluence page templates: the global content templates, or those
/// of a space with `--space`.
#[derive(Parser)]
pub struct ListCommand {
    /// Space key (e.g. `ENG`) whose templates to list, instead of the global
    /// ones. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Lists blueprint templates (those that come with Confluence and its
    /// apps) instead of content templates.
    #[arg(long)]
    pub blueprints: bool,

    /// Pagination cursor (returned as `next_cursor` from a previous call).
    #[arg(long)]
    pub cursor: Option<String>,

    /// Maximum number of templates to return per page, 0 for every template.
    #[arg(long, default_value_t = 25)]
    pub limit: u32,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl ListCommand {
    /// Executes the list command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_list(&ConfluenceApi::new(client), &self).await
    }

    /// Which templates to list.
    fn kind(&self) -> TemplateKind {
        if self.blueprints {
            TemplateKind::Blueprint
        } else {
            TemplateKind::Content
        }
    }
}

/// Fetches and displays a page of templates.
async fn run_list(api: &ConfluenceApi, cmd: &ListCommand) -> Result<()> {
    let page = api
        .list_templates(
            cmd.kind(),
            cmd.space.as_deref(),
            cmd.cursor.as_deref(),
            cmd.limit,
        )
        .await?;
    print_listing(&page, &cmd.output, || templates_listing(&page))
}

/// The templates of `page` as a listing, with the cursor of the next page.
fn templates_listing(page: &ConfluenceTemplatePage) -> Listing {
    let rows = page.results.iter().map(|t| {
        let space = t.space_key.as_deref();
        vec![
            Cell::new(&t.id),
            Cell::new(&t.name),
            Cell::new(space.unwrap_or_default()).shown_as(space.unwrap_or("(global)")),
            Cell::new(t.labels.join(",")),
            Cell::new(&t.description),
        ]
    });
    let table = Table::new(["ID", "NAME", "SPACE", "LABELS", "DESCRIPTION"])
        .full_rule()
        .rows(rows);
    let next = page.next_cursor.as_ref();
    Listing::new(table)
        .empty_text("No templates found.")
        .maybe_note(next.map(|cursor| format!("Next page: --cursor {cursor}")))
}

/// Prints a Confluence template's body.
#[derive(Parser)]
pub struct ReadCommand {
    /// Template ID, as `template list` shows it.
    pub id: String,

    /// Output format: `jfm` (markdown), `adf` (ADF JSON) or `storage`
    /// (Confluence storage format, as Confluence keeps the template).
    #[arg(long, value_enum, default_value_t = TemplateFormat::Jfm)]
    pub format: TemplateFormat,
}

impl ReadCommand {
    /// Executes the read command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        run_read(&ConfluenceApi::new(client), &self).await
    }
}

/// Fetches and prints a template's body.
async fn run_read(api: &ConfluenceApi, cmd: &ReadCommand) -> Result<()> {
    let rendered = api.read_template(&cmd.id, cmd.format).await?;
    let document = match cmd.format {
        TemplateFormat::Adf => Document::Json,
        TemplateFormat::Jfm | TemplateFormat::Storage => Document::Text,
    };
    let end = if rendered.ends_with('\n') { "" } else { "\n" };
    print_document(&format!("{rendered}{end}"), document);
    Ok(())
}

/// Creates a Confluence content template.
#[derive(Parser)]
pub struct CreateCommand {
    /// Input file containing the template body (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Display name for the new template.
    #[arg(long)]
    pub name: String,

    /// Space key (e.g. `ENG`) for a space template; omit for a global template.
    /// Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Plain-text description for the template.
    #[arg(long)]
    pub description: Option<String>,

    /// Global label to attach to the template (repeatable).
    #[arg(long = "label", value_name = "LABEL")]
    pub labels: Vec<String>,

    /// Input format: `jfm` (body-only markdown), `adf` (ADF JSON) or `storage`
    /// (Confluence storage format).
    #[arg(long, value_enum, default_value_t = TemplateFormat::Jfm)]
    pub format: TemplateFormat,

    /// Validates the input and prints the request without creating the template.
    #[arg(long)]
    pub dry_run: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl CreateCommand {
    /// Executes the create command.
    pub async fn execute(self) -> Result<()> {
        let raw = read_input(self.file.as_deref())?;
        let new = self.build_request(&raw)?;
        let mut out = io::stdout();
        if self.dry_run {
            return write_create_dry_run(&new, &mut out);
        }
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run_with_io(&api, &raw, &mut out).await
    }

    /// Parses and validates the create request from `raw` body input.
    fn build_request(&self, raw: &str) -> Result<NewTemplate> {
        let body = TemplateBodyInput::parse(self.format, raw)?;
        NewTemplate::new(
            &self.name,
            self.space.as_deref(),
            self.description.as_deref(),
            &self.labels,
            body,
        )
    }

    /// Creates the template or prints the dry-run preview.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        raw: &str,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let new = self.build_request(raw)?;
        if self.dry_run {
            return write_create_dry_run(&new, writer);
        }
        let created = api.create_template(&new).await?;
        write_listing(&created, &self.output, writer, || {
            template_listing(&created)
        })
    }
}

/// Writes what a template create would send.
fn write_create_dry_run(new: &NewTemplate, writer: &mut (dyn Write + Send)) -> Result<()> {
    let space = terminal::line(new.space_key.as_deref().unwrap_or("(global)"));
    let description = terminal::line(new.description.as_deref().unwrap_or("-"));
    let labels = if new.labels.is_empty() {
        "-".to_string()
    } else {
        terminal::line(&new.labels.join(", "))
    };
    let body = terminal::json(&serde_json::to_string_pretty(&new.body())?);
    let lines = [
        "Dry run — would create template:".to_string(),
        format!("  Name:         {}", terminal::line(&new.name)),
        format!("  Space:        {space}"),
        format!("  Labels:       {labels}"),
        format!("  Description:  {description}"),
        String::new(),
        format!("POST {}", NewTemplate::PATH),
        body,
    ];
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Updates a Confluence content template.
#[derive(Parser)]
pub struct UpdateCommand {
    /// Template ID, as `template list` shows it.
    pub id: String,

    /// File containing the replacement body (`"-"` for stdin); omit to keep
    /// the current body.
    #[arg(long)]
    pub file: Option<String>,

    /// Input format for `--file`: `jfm` (body-only markdown), `adf` (ADF JSON)
    /// or `storage` (Confluence storage format).
    #[arg(long, value_enum, default_value_t = TemplateFormat::Jfm, requires = "file")]
    pub format: TemplateFormat,

    /// New display name for the template.
    #[arg(long)]
    pub name: Option<String>,

    /// New description for the template; pass `""` to clear it.
    #[arg(long)]
    pub description: Option<String>,

    /// Replacement global labels (repeatable); replaces existing labels.
    #[arg(long = "label", value_name = "LABEL", conflicts_with = "clear_labels")]
    pub labels: Vec<String>,

    /// Removes all labels from the template.
    #[arg(long, conflicts_with = "labels")]
    pub clear_labels: bool,

    /// Reads the template and prints the merged request without updating it.
    #[arg(long)]
    pub dry_run: bool,

    /// Output format.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Table)]
    pub output: OutputFormat,
}

impl UpdateCommand {
    /// Builds [`TemplateUpdateInput`] from the flags and optional raw body.
    fn build_input(&self, raw_body: Option<&str>) -> Result<TemplateUpdateInput> {
        let body = match raw_body {
            Some(raw) => Some(TemplateBodyInput::parse(self.format, raw)?),
            None => None,
        };
        let labels = if self.clear_labels {
            Some(Vec::new())
        } else if !self.labels.is_empty() {
            Some(self.labels.clone())
        } else {
            None
        };
        let input = TemplateUpdateInput {
            name: self.name.clone(),
            description: self.description.clone(),
            labels,
            body,
        };
        input.validate()?;
        Ok(input)
    }

    /// Executes the update command.
    pub async fn execute(self) -> Result<()> {
        let raw_body = match self.file.as_deref() {
            Some(path) => Some(read_input(Some(path))?),
            None => None,
        };
        let _ = self.build_input(raw_body.as_deref())?;
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut out = io::stdout();
        self.run_with_io(&api, raw_body.as_deref(), &mut out).await
    }

    /// Plans and sends the template update, or prints the dry-run preview.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        raw_body: Option<&str>,
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let input = self.build_input(raw_body)?;
        let plan = api.plan_template_update(&self.id, &input).await?;
        if self.dry_run {
            return write_update_dry_run(&plan, writer);
        }
        let updated = api.send_template_update(&plan).await?;
        write_listing(&updated, &self.output, writer, || {
            template_listing(&updated)
        })
    }
}

/// Writes what a template update would send.
fn write_update_dry_run(plan: &TemplateUpdatePlan, writer: &mut (dyn Write + Send)) -> Result<()> {
    let space = terminal::line(plan.space_key.as_deref().unwrap_or("(global)"));
    let description = if plan.description.is_empty() {
        "-".to_string()
    } else {
        terminal::line(&plan.description)
    };
    let labels = if plan.labels.is_empty() {
        "-".to_string()
    } else {
        terminal::line(&plan.labels.join(", "))
    };
    let body = terminal::json(&serde_json::to_string_pretty(&plan.body())?);
    let lines = [
        format!("Dry run — would update {}:", terminal::line(&plan.named())),
        format!("  Name:         {}", terminal::line(&plan.name)),
        format!("  Space:        {space}"),
        format!("  Labels:       {labels}"),
        format!("  Description:  {description}"),
        String::new(),
        format!("PUT {}", TemplateUpdatePlan::PATH),
        body,
    ];
    safe_writeln!(writer, "{}", lines.join("\n"))?;
    Ok(())
}

/// Permanently deletes a Confluence content template.
#[derive(Parser)]
pub struct DeleteCommand {
    /// Template ID, as `template list` shows it.
    pub id: String,

    /// Skips the confirmation prompt.
    #[arg(long)]
    pub force: bool,

    /// Reads the template and prints what would be deleted without deleting it.
    #[arg(long)]
    pub dry_run: bool,
}

impl DeleteCommand {
    /// Executes the delete command.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let mut reader = crate::cli::confirm::stdin_reader();
        let mut writer = io::stdout();
        self.run_with_io(&api, &mut reader, &mut writer).await
    }

    /// Plans, confirms, rechecks and executes the template delete.
    pub(crate) async fn run_with_io(
        &self,
        api: &ConfluenceApi,
        reader: &mut (dyn BufRead + Send),
        writer: &mut (dyn Write + Send),
    ) -> Result<()> {
        let mut plan = api.plan_template_delete(&self.id).await.map_err(|e| {
            if self.dry_run {
                e.context(format!("Deleting template {} would be refused", self.id))
            } else {
                e
            }
        })?;
        let named = terminal::line(&plan.named());
        let prompt = format!("Delete {named} permanently? {TEMPLATE_DELETE_CONSEQUENCES} [y/N] ");
        let dry_run_message = format!(
            "Would delete {named} permanently. {TEMPLATE_DELETE_CONSEQUENCES}\n\nDELETE {}",
            plan.path()?
        );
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
            match api.plan_template_delete(&plan.template.id).await {
                Ok(again) => {
                    plan.recheck(Ok(again.clone()))?;
                    plan = again;
                }
                Err(err) => plan.recheck(Err(err))?,
            }
        }
        api.send_template_delete(&plan).await?;
        let named = terminal::line(&plan.named());
        safe_writeln!(writer, "Deleted {named} permanently.")?;
        Ok(())
    }
}

/// Formats a single [`ConfluenceTemplate`] across `table`, `csv` and `plain`.
fn template_listing(t: &ConfluenceTemplate) -> Listing {
    let space = t.space_key.as_deref();
    let labels = (!t.labels.is_empty()).then(|| t.labels.join(", "));
    let description = (!t.description.is_empty()).then_some(t.description.as_str());
    let mut table = Table::fields([
        ("ID", Cell::new(&t.id)),
        ("Name", Cell::new(&t.name)),
        ("Type", Cell::new(&t.template_type)),
        (
            "Space",
            Cell::new(space.unwrap_or_default()).shown_as(space.unwrap_or("(global)")),
        ),
    ]);
    table.push(vec!["Labels".into(), Cell::optional(labels)]);
    table.push(vec!["Description".into(), Cell::optional(description)]);
    Listing::new(table).text(template_text(t))
}

/// Labelled-line view of a [`ConfluenceTemplate`] for `-o table`.
fn template_text(t: &ConfluenceTemplate) -> String {
    let space = terminal::line(t.space_key.as_deref().unwrap_or("(global)"));
    let labels = if t.labels.is_empty() {
        "-".to_string()
    } else {
        terminal::line(&t.labels.join(", "))
    };
    let description = if t.description.is_empty() {
        "-".to_string()
    } else {
        terminal::block(&t.description)
            .lines()
            .collect::<Vec<_>>()
            .join(&format!("\n{:13}", ""))
    };
    format!(
        "ID:          {}\nName:        {}\nType:        {}\nSpace:       {space}\n\
         Labels:      {labels}\nDescription: {description}\n",
        terminal::line(&t.id),
        terminal::line(&t.name),
        terminal::line(&t.template_type),
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_template::ConfluenceTemplate;

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap(),
        )
    }

    fn list(blueprints: bool, output: OutputFormat) -> ListCommand {
        ListCommand {
            space: Some("ENG".to_string()),
            blueprints,
            cursor: None,
            limit: 25,
            output,
        }
    }

    fn template(id: &str, space_key: Option<&str>, labels: &[&str]) -> ConfluenceTemplate {
        ConfluenceTemplate {
            id: id.to_string(),
            name: format!("Template {id}"),
            description: "About it".to_string(),
            template_type: "page".to_string(),
            space_key: space_key.map(str::to_string),
            labels: labels.iter().map(|l| (*l).to_string()).collect(),
        }
    }

    #[test]
    fn list_command_picks_the_kind() {
        assert_eq!(
            list(false, OutputFormat::Table).kind(),
            TemplateKind::Content
        );
        assert_eq!(
            list(true, OutputFormat::Table).kind(),
            TemplateKind::Blueprint
        );
    }

    #[test]
    fn templates_table_lays_out_each_template() {
        let page = ConfluenceTemplatePage {
            results: vec![
                template("1", Some("ENG"), &["a", "b"]),
                template("22", None, &[]),
            ],
            next_cursor: Some("2".to_string()),
        };
        assert_eq!(
            templates_listing(&page).csv_view(),
            "\"ID\",NAME,SPACE,LABELS,DESCRIPTION\r\n1,Template 1,ENG,\"a,b\",About it\r\n\
             22,Template 22,,,About it\r\n"
        );
        assert_eq!(
            templates_listing(&page).table_view(),
            "ID  NAME         SPACE     LABELS  DESCRIPTION\n\
             --  -----------  --------  ------  -----------\n\
             1   Template 1   ENG       a,b     About it\n\
             22  Template 22  (global)          About it\n\
             \nNext page: --cursor 2\n"
        );
        let empty = ConfluenceTemplatePage {
            results: vec![],
            next_cursor: None,
        };
        assert_eq!(
            templates_listing(&empty).table_view(),
            "No templates found.\n"
        );
    }

    #[tokio::test]
    async fn run_list_lists_the_space_s_templates_in_each_output() {
        let server = MockServer::start().await;
        for (route, id) in [("page", "1"), ("blueprint", "u-1")] {
            Mock::given(method("GET"))
                .and(path(format!("/wiki/rest/api/template/{route}")))
                .and(query_param("spaceKey", "ENG"))
                .and(query_param("limit", "25"))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "results": [{"templateId": id, "name": "T", "space": {"key": "ENG"}}]
                })))
                .mount(&server)
                .await;
        }
        let api = api(&server);
        run_list(&api, &list(false, OutputFormat::Table))
            .await
            .unwrap();
        run_list(&api, &list(true, OutputFormat::Json))
            .await
            .unwrap();
        let paths: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            paths,
            [
                "/wiki/rest/api/template/page",
                "/wiki/rest/api/template/blueprint"
            ]
        );
    }

    #[tokio::test]
    async fn run_read_reads_the_body_in_the_format_asked_for() {
        let server = MockServer::start().await;
        let adf = json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Hi"}]}
        ]});
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.atlas_doc_format,body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "body": {"atlas_doc_format": {"value": adf.to_string()}}
            })))
            .expect(2)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "body": {"storage": {"value": "<p>Hi</p>"}}
            })))
            .expect(1)
            .mount(&server)
            .await;
        let api = api(&server);
        for format in [
            TemplateFormat::Jfm,
            TemplateFormat::Adf,
            TemplateFormat::Storage,
        ] {
            let cmd = ReadCommand {
                id: "77".to_string(),
                format,
            };
            run_read(&api, &cmd).await.unwrap();
        }
    }

    #[tokio::test]
    async fn run_create_supports_dry_run_and_real_create() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "99",
                "name": "Notes",
                "description": "Weekly",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": [{"prefix": "global", "name": "meeting"}]
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let mut cmd = CreateCommand {
            file: None,
            name: "Notes".to_string(),
            space: Some("ENG".to_string()),
            description: Some("Weekly".to_string()),
            labels: vec!["meeting".to_string()],
            format: TemplateFormat::Jfm,
            dry_run: true,
            output: OutputFormat::Table,
        };
        let mut buf = Vec::new();
        cmd.run_with_io(&api, "## Agenda\n", &mut buf)
            .await
            .unwrap();
        let preview = String::from_utf8(buf).unwrap();
        assert!(
            preview.contains("Dry run — would create template:"),
            "{preview}"
        );
        assert!(
            preview.contains("POST /wiki/rest/api/template"),
            "{preview}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        cmd.dry_run = false;
        let mut buf = Vec::new();
        cmd.run_with_io(&api, "## Agenda\n", &mut buf)
            .await
            .unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("ID:          99"), "{out}");
        assert!(out.contains("Space:       ENG"), "{out}");
        assert!(out.contains("Labels:      meeting"), "{out}");
    }

    #[tokio::test]
    async fn run_update_supports_dry_run_and_real_update() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Old",
                "description": "Desc",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": [{"prefix": "global", "name": "old"}],
                "body": {"storage": {"value": "<p>Body</p>"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "New",
                "description": "",
                "templateType": "page",
                "space": {"key": "ENG"},
                "labels": []
            })))
            .expect(1)
            .mount(&server)
            .await;

        let api = api(&server);
        let mut cmd = UpdateCommand {
            id: "77".to_string(),
            file: None,
            format: TemplateFormat::Jfm,
            name: Some("New".to_string()),
            description: Some(String::new()),
            labels: vec![],
            clear_labels: true,
            dry_run: true,
            output: OutputFormat::Table,
        };
        let mut buf = Vec::new();
        cmd.run_with_io(&api, None, &mut buf).await.unwrap();
        let preview = String::from_utf8(buf).unwrap();
        assert!(
            preview.contains("Dry run — would update template 77"),
            "{preview}"
        );
        assert!(preview.contains("PUT /wiki/rest/api/template"), "{preview}");

        cmd.dry_run = false;
        let mut buf = Vec::new();
        cmd.run_with_io(&api, None, &mut buf).await.unwrap();
        let out = String::from_utf8(buf).unwrap();
        assert!(out.contains("Name:        New"), "{out}");
        assert!(out.contains("Labels:      -"), "{out}");
    }

    #[tokio::test]
    async fn run_delete_handles_dry_run_cancel_confirm_and_force() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Notes",
                "templateType": "page",
                "space": {"key": "ENG"}
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(204))
            .expect(2)
            .mount(&server)
            .await;

        let api = api(&server);

        // Dry run
        let mut reader = io::Cursor::new(b"");
        let mut writer = Vec::new();
        DeleteCommand {
            id: "77".to_string(),
            force: false,
            dry_run: true,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap();
        let out = String::from_utf8(writer).unwrap();
        assert!(out.contains("Would delete template 77"), "{out}");
        assert!(out.contains("DELETE /wiki/rest/api/template/77"), "{out}");

        // Cancelled
        let mut reader = io::Cursor::new(b"n\n");
        let mut writer = Vec::new();
        DeleteCommand {
            id: "77".to_string(),
            force: false,
            dry_run: false,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap();
        assert!(String::from_utf8(writer).unwrap().contains("Cancelled."));

        // Confirmed (with recheck)
        let mut reader = io::Cursor::new(b"y\n");
        let mut writer = Vec::new();
        DeleteCommand {
            id: "77".to_string(),
            force: false,
            dry_run: false,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap();
        assert!(String::from_utf8(writer)
            .unwrap()
            .contains("Deleted template 77 (\"Notes\", space ENG) permanently."));

        // Force
        let mut reader = io::Cursor::new(b"");
        let mut writer = Vec::new();
        DeleteCommand {
            id: "77".to_string(),
            force: true,
            dry_run: false,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap();
        assert!(String::from_utf8(writer)
            .unwrap()
            .contains("Deleted template 77 (\"Notes\", space ENG) permanently."));
    }

    #[test]
    fn template_listing_formats_global_and_space_templates() {
        let t = template("1", Some("ENG"), &["a", "b"]);
        let csv = template_listing(&t).csv_view();
        assert!(csv.contains("ID,1\r\n"), "{csv}");
        assert!(csv.contains("Space,ENG\r\n"), "{csv}");
        let global = template("2", None, &[]);
        let text = template_listing(&global).table_view();
        assert!(text.contains("Space:       (global)"), "{text}");
        assert!(text.contains("Labels:      -"), "{text}");

        // Global dry-run create & update with labels and replacement body
        let mut buf = Vec::new();
        let new = NewTemplate::new(
            "Global",
            None,
            None,
            &[],
            TemplateBodyInput::parse(TemplateFormat::Storage, "<p>x</p>").unwrap(),
        )
        .unwrap();
        write_create_dry_run(&new, &mut buf).unwrap();
        let preview = String::from_utf8(buf).unwrap();
        assert!(preview.contains("Space:        (global)"), "{preview}");
        assert!(preview.contains("Labels:       -"), "{preview}");
    }

    #[tokio::test]
    async fn run_update_with_body_and_labels_and_delete_dry_run_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Old",
                "description": "",
                "templateType": "page",
                "labels": []
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;

        let api = api(&server);
        let cmd = UpdateCommand {
            id: "77".to_string(),
            file: Some("body.md".to_string()),
            format: TemplateFormat::Jfm,
            name: None,
            description: None,
            labels: vec!["retro".to_string()],
            clear_labels: false,
            dry_run: true,
            output: OutputFormat::Table,
        };
        let mut buf = Vec::new();
        cmd.run_with_io(&api, Some("## New\n"), &mut buf)
            .await
            .unwrap();
        let preview = String::from_utf8(buf).unwrap();
        assert!(preview.contains("Labels:       retro"), "{preview}");
        assert!(preview.contains("Description:  -"), "{preview}");

        let mut reader = io::Cursor::new(b"");
        let mut writer = Vec::new();
        let err = DeleteCommand {
            id: "404".to_string(),
            force: false,
            dry_run: true,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap_err();
        assert!(
            err.to_string()
                .contains("Deleting template 404 would be refused"),
            "{err}"
        );
    }

    #[test]
    fn update_command_flags_parse_and_enforce_conflicts() {
        let parsed =
            TemplateCommand::try_parse_from(["template", "update", "77", "--name", "New"]).unwrap();
        let TemplateSubcommands::Update(cmd) = parsed.command else {
            panic!("expected Update");
        };
        assert_eq!(cmd.id, "77");
        assert_eq!(cmd.name.as_deref(), Some("New"));
        assert!(cmd.file.is_none());

        assert!(
            TemplateCommand::try_parse_from(["template", "update", "77", "--format", "adf"])
                .is_err()
        );
        assert!(TemplateCommand::try_parse_from([
            "template",
            "update",
            "77",
            "--label",
            "a",
            "--clear-labels",
        ])
        .is_err());
    }

    #[tokio::test]
    async fn run_update_dry_run_with_description_and_delete_error_paths() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/77"))
            .and(query_param("expand", "body.storage"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77",
                "name": "Old",
                "description": "Keep desc",
                "templateType": "page",
                "body": {"storage": {"value": "<p>Body</p>"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/404"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;
        // First read succeeds, recheck fails with 404.
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/88"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "88",
                "name": "Gone",
                "templateType": "page"
            })))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/88"))
            .respond_with(ResponseTemplate::new(404).set_body_string("{}"))
            .mount(&server)
            .await;

        let api = api(&server);
        let cmd = UpdateCommand {
            id: "77".to_string(),
            file: None,
            format: TemplateFormat::Jfm,
            name: Some("New".to_string()),
            description: None,
            labels: vec![],
            clear_labels: false,
            dry_run: true,
            output: OutputFormat::Table,
        };
        let mut buf = Vec::new();
        cmd.run_with_io(&api, None, &mut buf).await.unwrap();
        assert!(String::from_utf8(buf)
            .unwrap()
            .contains("Description:  Keep desc"));

        let mut reader = io::Cursor::new(b"");
        let mut writer = Vec::new();
        assert!(DeleteCommand {
            id: "404".to_string(),
            force: false,
            dry_run: false,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .is_err());

        let mut reader = io::Cursor::new(b"y\n");
        let mut writer = Vec::new();
        assert!(DeleteCommand {
            id: "88".to_string(),
            force: false,
            dry_run: false,
        }
        .run_with_io(&api, &mut reader, &mut writer)
        .await
        .unwrap_err()
        .to_string()
        .contains("could not be re-read after confirmation"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn template_command_execute_dispatches_create_update_delete() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "99",
                "name": "T",
                "templateType": "page"
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/template/99"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "99",
                "name": "T",
                "templateType": "page",
                "body": {"storage": {"value": "<p>x</p>"}}
            })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path("/wiki/rest/api/template"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "99",
                "name": "T2",
                "templateType": "page"
            })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/template/99"))
            .respond_with(ResponseTemplate::new(204))
            .mount(&server)
            .await;

        let dir = tempfile::tempdir().unwrap();
        let body_path = dir.path().join("body.md");
        std::fs::write(&body_path, "Hello\n").unwrap();
        let file = body_path.to_str().unwrap().to_string();

        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());

        TemplateCommand {
            command: TemplateSubcommands::Create(CreateCommand {
                file: Some(file.clone()),
                name: "T".to_string(),
                space: None,
                description: None,
                labels: vec![],
                format: TemplateFormat::Jfm,
                dry_run: true,
                output: OutputFormat::Table,
            }),
        }
        .execute()
        .await
        .unwrap();

        TemplateCommand {
            command: TemplateSubcommands::Create(CreateCommand {
                file: Some(file.clone()),
                name: "T".to_string(),
                space: None,
                description: None,
                labels: vec![],
                format: TemplateFormat::Jfm,
                dry_run: false,
                output: OutputFormat::Table,
            }),
        }
        .execute()
        .await
        .unwrap();

        TemplateCommand {
            command: TemplateSubcommands::Update(UpdateCommand {
                id: "99".to_string(),
                file: Some(file),
                format: TemplateFormat::Jfm,
                name: Some("T2".to_string()),
                description: None,
                labels: vec![],
                clear_labels: false,
                dry_run: false,
                output: OutputFormat::Table,
            }),
        }
        .execute()
        .await
        .unwrap();

        TemplateCommand {
            command: TemplateSubcommands::Update(UpdateCommand {
                id: "99".to_string(),
                file: None,
                format: TemplateFormat::Jfm,
                name: Some("T3".to_string()),
                description: None,
                labels: vec![],
                clear_labels: false,
                dry_run: true,
                output: OutputFormat::Table,
            }),
        }
        .execute()
        .await
        .unwrap();

        TemplateCommand {
            command: TemplateSubcommands::Delete(DeleteCommand {
                id: "99".to_string(),
                force: true,
                dry_run: false,
            }),
        }
        .execute()
        .await
        .unwrap();
    }
}
