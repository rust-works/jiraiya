//! CLI commands for Confluence page templates.

use anyhow::Result;
use clap::{Parser, Subcommand};

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_template::{ConfluenceTemplatePage, TemplateFormat, TemplateKind};
use crate::cli::atlassian::format::{print_listing, Cell, Listing, OutputFormat, Table};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{print_document, Document};

/// Lists and reads Confluence page templates. Create a page from one with
/// `confluence create --template`.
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
}

impl TemplateCommand {
    /// Executes the template command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            TemplateSubcommands::List(cmd) => cmd.execute().await,
            TemplateSubcommands::Read(cmd) => cmd.execute().await,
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
            .and(query_param("expand", "body.atlas_doc_format"))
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
}
