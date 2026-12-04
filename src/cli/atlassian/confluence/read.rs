//! CLI command for reading Confluence pages.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::adf_patch::SectionSelector;
use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::confluence_api::{ConfluenceApi, READ_CLI};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::cli::atlassian::format::ContentFormat;
use crate::cli::atlassian::helpers::{create_client, output_text, render_content_item};
use crate::cli::atlassian::pasted_url;
use crate::cli::atlassian::section::{output_section, SectionArgs};
use crate::cli::atlassian::web::{self, WebArgs};
use crate::utils::terminal::{safe_eprintln, Document};

/// Fetches a Confluence page and outputs it as JFM markdown, ADF JSON or, with
/// `--rendered`, as it shows. `--section` outputs one section of it.
#[derive(Parser)]
pub struct ReadCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// Output file (writes to stdout if omitted).
    #[arg(long = "out-file", value_name = "PATH", conflicts_with_all = ["web", "print"])]
    pub out_file: Option<String>,

    /// Deprecated: use `--out-file` instead.
    #[arg(long = "output", hide = true, conflicts_with_all = ["web", "print"])]
    pub output: Option<String>,

    /// Output format.
    #[arg(long, value_enum, default_value_t = ContentFormat::Jfm, conflicts_with_all = ["web", "print"])]
    pub format: ContentFormat,

    /// Read a specific historical version instead of the current head
    /// (e.g. `--version 3`). Confluence stores each version as an immutable
    /// snapshot; omit for the latest.
    #[arg(long, conflicts_with_all = ["web", "print"])]
    pub version: Option<u32>,

    /// `--web` and `--print`: opens the page instead.
    #[command(flatten)]
    pub web: WebArgs,

    /// `--section`, `--level` and `--occurrence`: reads one section.
    #[command(flatten)]
    pub section: SectionArgs,

    /// Output the page as it shows, with its macros (includes, excerpts, the
    /// table of contents, Jira issues and so on) expanded by Confluence, as
    /// readable markdown. The output is read-only: no command writes it back.
    #[arg(long, conflicts_with_all = ["format", "section", "web", "print"])]
    pub rendered: bool,
}

impl ReadCommand {
    /// Fetches the page and outputs it.
    pub async fn execute(mut self) -> Result<()> {
        if let Some(output) = self.output.take() {
            eprintln!("warning: --output is deprecated; use --out-file instead");
            self.out_file = Some(output);
        }

        let section = self.section.selector(&self.format)?;
        let (client, instance_url) = create_client()?;
        if self.web.web {
            let url = web::content_url(&instance_url, client.auth_mode(), &self.id)?;
            return web::open_url(&url, self.web.print);
        }
        let api = ConfluenceApi::new(client);
        if let Some(selector) = section {
            return run_read_section_content(
                &api,
                ConfluenceContentType::Page,
                &self.id,
                self.version,
                &selector,
                self.out_file.as_deref(),
                &instance_url,
            )
            .await;
        }
        if self.rendered {
            return run_read_rendered_content(
                &api,
                ConfluenceContentType::Page,
                &self.id,
                self.version,
                self.out_file.as_deref(),
                &instance_url,
            )
            .await;
        }
        run_read_content(
            &api,
            ConfluenceContentType::Page,
            &self.id,
            self.version,
            self.out_file.as_deref(),
            &self.format,
            &instance_url,
        )
        .await
    }
}

/// Fetches `content_type` content `id` as Confluence renders it, at historical
/// `version` if one is given, and outputs it to `out_file` (or stdout) as a
/// read-only document. When the ID is the other type's, the error names the
/// command that reads it.
pub(super) async fn run_read_rendered_content(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
    out_file: Option<&str>,
    instance_url: &str,
) -> Result<()> {
    let content = api.get_rendered_content(content_type, id, version).await;
    let content = api
        .hint_content_type(content, content_type, id, READ_CLI)
        .await?;
    output_text(
        &content.to_document(instance_url)?,
        Document::Text,
        out_file,
    )?;
    if let Some(path) = out_file {
        safe_eprintln!("Saved to: {path}");
    }
    Ok(())
}

/// Fetches `content_type` content `id`, at historical `version` if one is
/// given, and outputs the section `selector` names to `out_file` (or stdout).
/// When the ID is the other type's, the error names the command that reads it.
pub(super) async fn run_read_section_content(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
    selector: &SectionSelector,
    out_file: Option<&str>,
    instance_url: &str,
) -> Result<()> {
    let item = fetch_content(api, content_type, id, version).await?;
    output_section(&item, selector, out_file, instance_url)
}

/// Fetches `content_type` content `id`, at historical `version` if one is
/// given. When the ID is the other type's, the error names the command that
/// reads it.
async fn fetch_content(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
) -> Result<ContentItem> {
    let item = match version {
        Some(version) => api.get_content_at_version(content_type, id, version).await,
        None => api.content(content_type).get_content(id).await,
    };
    api.hint_content_type(item, content_type, id, READ_CLI)
        .await
}

/// Fetches `content_type` content `id`, at historical `version` if one is
/// given, and outputs it to `out_file` (or stdout) in `format`. When the ID
/// is the other type's, the error names the command that reads it.
pub(super) async fn run_read_content(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    version: Option<u32>,
    out_file: Option<&str>,
    format: &ContentFormat,
    instance_url: &str,
) -> Result<()> {
    let item = fetch_content(api, content_type, id, version).await?;
    render_content_item(&item, out_file, format, instance_url)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::test_support::{assert_rendered_macros, mount_rendered, RENDERED_MACRO_HTML};

    #[test]
    fn read_command_struct_fields() {
        let cmd = ReadCommand {
            id: "12345".to_string(),
            out_file: Some("page.md".to_string()),
            output: None,
            format: ContentFormat::Jfm,
            version: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert_eq!(cmd.id, "12345");
        assert_eq!(cmd.out_file.as_deref(), Some("page.md"));
        assert!(matches!(cmd.format, ContentFormat::Jfm));
        assert!(cmd.version.is_none());
    }

    #[test]
    fn read_command_adf_format() {
        let cmd = ReadCommand {
            id: "99999".to_string(),
            out_file: None,
            output: None,
            format: ContentFormat::Adf,
            version: Some(3),
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert_eq!(cmd.id, "99999");
        assert!(cmd.out_file.is_none());
        assert!(matches!(cmd.format, ContentFormat::Adf));
        assert_eq!(cmd.version, Some(3));
    }

    // ── ReadCommand::execute ────────────────────────────────────────

    fn set_atlassian_env(uri: &str) {
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL, uri);
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_EMAIL, "user@test.com");
        crate::test_support::redirect_home();
        std::env::set_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN, "t");
    }

    fn clear_atlassian_env() {
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_INSTANCE_URL);
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_EMAIL);
        crate::test_support::restore_home();
        std::env::remove_var(crate::atlassian::auth::ATLASSIAN_API_TOKEN);
    }

    /// Mounts a page response (optionally version-pinned via the `version`
    /// query parameter) plus its space lookup.
    async fn mount_page(server: &wiremock::MockServer, version: Option<u32>, text: &str) {
        let adf_value = format!(
            "{{\"version\":1,\"type\":\"doc\",\"content\":[{{\"type\":\"paragraph\",\"content\":[{{\"type\":\"text\",\"text\":{}}}]}}]}}",
            serde_json::Value::String(text.to_string())
        );
        let mut mock = wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"));
        if let Some(v) = version {
            mock = mock.and(wiremock::matchers::query_param("version", v.to_string()));
        }
        mock.respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Mock Page",
                "status": "current",
                "spaceId": "98",
                "version": {"number": version.unwrap_or(1)},
                "body": {"atlas_doc_format": {"value": adf_value}}
            })),
        )
        .mount(server)
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn read_command_execute_propagates_create_client_error() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        let cmd = ReadCommand {
            id: "12345".to_string(),
            out_file: None,
            output: None,
            format: ContentFormat::Jfm,
            version: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test]
    async fn read_command_execute_folds_deprecated_output_flag() {
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.clear_credentials();

        // The deprecated `--output` (file destination) is folded into
        // `out_file` with a warning before the credential-less client is built.
        let cmd = ReadCommand {
            id: "12345".to_string(),
            out_file: None,
            output: Some("page.md".to_string()),
            format: ContentFormat::Jfm,
            version: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        assert!(cmd.execute().await.is_err());
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_command_execute_latest_version_writes_output_file() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        mount_page(&server, None, "Latest body").await;

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("page.md");

        set_atlassian_env(&server.uri());
        let cmd = ReadCommand {
            id: "12345".to_string(),
            out_file: Some(out_path.to_str().unwrap().to_string()),
            output: None,
            format: ContentFormat::Jfm,
            version: None,
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");

        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("Latest body"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_command_execute_at_version_writes_output_file() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        let server = wiremock::MockServer::start().await;
        mount_page(&server, Some(3), "Version three body").await;

        let temp_dir = tempfile::tempdir().unwrap();
        let out_path = temp_dir.path().join("page-v3.md");

        set_atlassian_env(&server.uri());
        let cmd = ReadCommand {
            id: "12345".to_string(),
            out_file: Some(out_path.to_str().unwrap().to_string()),
            output: None,
            format: ContentFormat::Jfm,
            version: Some(3),
            web: crate::cli::atlassian::web::WebArgs::default(),
            rendered: false,
            section: crate::cli::atlassian::section::SectionArgs::default(),
        };
        let result = cmd.execute().await;
        clear_atlassian_env();
        assert!(result.is_ok(), "{result:?}");

        let written = std::fs::read_to_string(&out_path).unwrap();
        assert!(written.contains("Version three body"));
    }

    #[tokio::test]
    async fn the_other_content_types_id_names_the_command_that_reads_it() {
        use crate::atlassian::client::AtlassianClient;
        use crate::atlassian::confluence_api::READ_CLI;
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for version in [None, Some(2)] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_the_other_type(&server, "777", asked).await;
                let api = ConfluenceApi::new(
                    AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap(),
                );
                let err = run_read_content(
                    &api,
                    asked,
                    "777",
                    version,
                    None,
                    &ContentFormat::Jfm,
                    &server.uri(),
                )
                .await
                .unwrap_err();
                assert_eq!(err.to_string(), other_type_hint("777", asked, READ_CLI));
                assert_other_type_probed(&server, "777", asked).await;
            }
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn read_command_execute_rendered_writes_the_macro_output() {
        let _lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        for version in [None, Some(3)] {
            let server = wiremock::MockServer::start().await;
            mount_rendered(
                &server,
                ConfluenceContentType::Page,
                version,
                RENDERED_MACRO_HTML,
            )
            .await;
            let temp_dir = tempfile::tempdir().unwrap();
            let out_path = temp_dir.path().join("rendered.md");

            set_atlassian_env(&server.uri());
            let cmd = ReadCommand {
                id: "12345".to_string(),
                out_file: Some(out_path.to_str().unwrap().to_string()),
                output: None,
                format: ContentFormat::Jfm,
                version,
                web: crate::cli::atlassian::web::WebArgs::default(),
                rendered: true,
                section: crate::cli::atlassian::section::SectionArgs::default(),
            };
            let result = cmd.execute().await;
            clear_atlassian_env();
            assert!(result.is_ok(), "{result:?}");

            assert_rendered_macros(&std::fs::read_to_string(&out_path).unwrap());
        }
    }

    #[tokio::test]
    async fn a_rendered_read_goes_to_stdout_or_fails_with_its_destination() {
        use crate::atlassian::client::AtlassianClient;

        let server = wiremock::MockServer::start().await;
        mount_rendered(&server, ConfluenceContentType::Page, None, "<p>x</p>").await;
        let api = ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
        let read = |out_file| {
            run_read_rendered_content(
                &api,
                ConfluenceContentType::Page,
                "12345",
                None,
                out_file,
                "https://example.atlassian.net",
            )
        };

        read(None).await.unwrap();
        let error = read(Some("/nonexistent_zxq/out.md")).await.unwrap_err();
        assert!(error.to_string().contains("/nonexistent_zxq"), "{error:#}");
    }

    #[tokio::test]
    async fn a_rendered_read_of_the_other_types_id_names_the_command_that_reads_it() {
        use crate::atlassian::client::AtlassianClient;
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            let server = wiremock::MockServer::start().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let api =
                ConfluenceApi::new(AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap());
            let err = run_read_rendered_content(&api, asked, "777", None, None, &server.uri())
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), other_type_hint("777", asked, READ_CLI));
            assert_other_type_probed(&server, "777", asked).await;
        }
    }

    #[test]
    fn rendered_is_a_flag_that_excludes_a_format_and_the_browser() {
        let command = ReadCommand::try_parse_from(["read", "1", "--rendered"]).unwrap();
        assert!(command.rendered);
        assert!(!ReadCommand::try_parse_from(["read", "1"]).unwrap().rendered);
        for other in [
            &["--format", "jfm"][..],
            &["--format", "adf"],
            &["--web"],
            &["--web", "--print"],
        ] {
            let error =
                ReadCommand::try_parse_from(["read", "1", "--rendered"].iter().chain(other))
                    .err()
                    .unwrap();
            assert_eq!(error.kind(), clap::error::ErrorKind::ArgumentConflict);
        }
    }

    #[tokio::test]
    async fn a_folders_id_names_the_commands_for_it() {
        use crate::atlassian::client::AtlassianClient;
        use crate::test_support::{assert_content_type_looked_up, mount_read_as_other_content};
        for asked in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for version in [None, Some(2)] {
                let server = wiremock::MockServer::start().await;
                mount_read_as_other_content(&server, "777", "folder").await;
                let api = ConfluenceApi::new(
                    AtlassianClient::new(&server.uri(), "u@t.com", "t").unwrap(),
                );
                let err = run_read_content(
                    &api,
                    asked,
                    "777",
                    version,
                    None,
                    &ContentFormat::Jfm,
                    &server.uri(),
                )
                .await
                .unwrap_err();
                assert_eq!(
                    err.to_string(),
                    format!(
                        "777 is a folder, not a {}: use `confluence folder get` for a folder, \
                         or `confluence children` to list what it holds",
                        asked.noun()
                    )
                );
                assert!(format!("{err:#}").contains("HTTP 404"), "{err:#}");
                assert_content_type_looked_up(&server, "777").await;
            }
        }
    }
}
