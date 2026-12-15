//! CLI command for creating Confluence pages.

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use clap::Parser;

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_api::{ConfluenceApi, NewStorageContent, TemplatePage};
use crate::atlassian::confluence_links::{check_body, LinkWrite};
use crate::atlassian::confluence_media::{check_unknown_media, BodyWrite, OnUnknownMedia};
use crate::atlassian::confluence_template::parse_variables;
use crate::atlassian::confluence_types::{
    check_page_title, ConfluenceContentType, NewContentOptions, PageStatus,
};
use crate::atlassian::create::{resolve_confluence_create, DocumentSite};
use crate::atlassian::pasted_url::offline_reason;
use crate::atlassian::section_view::refuse_view;
use crate::atlassian::warnings;
use crate::cli::atlassian::confluence::storage;
use crate::cli::atlassian::format::{ConfluenceWriteFormat, ContentFormat};
use crate::cli::atlassian::helpers::{create_client, read_input};
use crate::cli::atlassian::pasted_url;
use crate::utils::terminal::{self, safe_eprintln, safe_println};

/// Creates a new Confluence page.
#[derive(Parser)]
pub struct CreateCommand {
    /// Input file containing a JFM document, markdown without frontmatter, or ADF
    /// JSON (reads from stdin if omitted or "-").
    pub file: Option<String>,

    /// Input format. `storage` sends the input as it is, as the body of new
    /// content on Confluence Server or Data Center; --space and --title are
    /// then required.
    #[arg(long, value_enum, default_value_t = ConfluenceWriteFormat::Jfm)]
    pub format: ConfluenceWriteFormat,

    /// ID of a template to create the page from (see `confluence template
    /// list`), instead of an input file. Needs `--space` and `--title`; the
    /// page is published and given the template's labels.
    #[arg(long, value_name = "ID", conflicts_with_all = ["file", "format"])]
    pub template: Option<String>,

    /// Fills the template variable NAME with VALUE (repeatable). A variable
    /// given no value shows on the page as `{NAME}`, with a warning.
    #[arg(
        long = "var",
        value_name = "NAME=VALUE",
        requires = "template",
        conflicts_with_all = ["file", "format"]
    )]
    pub vars: Vec<String>,

    /// Space key (e.g., "ENG"). Overrides frontmatter; required when the input
    /// has no `space_key`, as with `--format adf`. Also takes a URL in the space.
    #[arg(long, value_parser = pasted_url::space_key)]
    pub space: Option<String>,

    /// Page title. Overrides frontmatter; required when the input has no
    /// `title`, as with `--format adf`.
    #[arg(long)]
    pub title: Option<String>,

    /// ID of the page or folder to create the page under (e.g., 12345678). Also takes its URL.
    #[arg(long, value_parser = pasted_url::page_id)]
    pub parent: Option<String>,

    /// Creates a private page, which only you can view and edit. This is made
    /// of page restrictions, which Confluence's Free plan does not have.
    #[arg(long)]
    pub private: bool,

    /// Creates the page at the root level of the space, outside the tree of
    /// its home page, with no parent. A document's `parent_id` is not applied,
    /// with a warning.
    #[arg(long, conflicts_with = "parent")]
    pub root_level: bool,

    /// Creates a live doc, whose edits Confluence publishes by itself, instead
    /// of a page. It cannot be a draft: a document with `status: draft` is
    /// refused.
    #[arg(long)]
    pub live: bool,

    /// Creates from a body, or a template, holding media the new page would
    /// not show: media of a stored file, such as another page's attachment,
    /// which Confluence keeps by file name alone (a file of that name
    /// uploaded to the new page then shows), and media whose attachment
    /// Confluence cannot find (`id=UNKNOWN_MEDIA_ID`), which it stores as
    /// `UNKNOWN_ATTACHMENT`. Without it such a create is refused.
    #[arg(long)]
    pub unlink_media: bool,

    /// Shows what would be sent without creating. Makes the create's checks:
    /// reads the space, looks up the title in it, and reads the parent (and
    /// reads the template, with `--template`). With `--format storage` only
    /// the input is checked: nothing is read from the site.
    #[arg(long)]
    pub dry_run: bool,
}

/// What a page created from a template is made from.
#[derive(Debug)]
struct TemplateCreate<'a> {
    template_id: &'a str,
    space: &'a str,
    title: &'a str,
    parent_id: Option<&'a str>,
    values: BTreeMap<String, String>,
    on_unknown_media: OnUnknownMedia,
    options: NewContentOptions,
}

/// Parameters extracted for page or blog post creation.
#[derive(Debug)]
struct CreateParams {
    content_type: ConfluenceContentType,
    space: String,
    title: String,
    parent_id: Option<String>,
    status: PageStatus,
    adf: ValidatedAdfDocument,
    options: NewContentOptions,
    /// What the document says about its site, checked once the client is
    /// built.
    site: DocumentSite,
}

impl CreateCommand {
    /// Executes the create command.
    pub async fn execute(self) -> Result<()> {
        self.execute_as(ConfluenceContentType::Page).await
    }

    /// Creates a page or a blog post (which takes no `parent`).
    pub(crate) async fn execute_as(self, content_type: ConfluenceContentType) -> Result<()> {
        self.dispatch_as(content_type, || create_client().map(|(client, _)| client))
            .await
    }

    /// Runs the command for a page; see [`Self::dispatch_as`].
    #[cfg(test)]
    async fn dispatch<F>(self, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        self.dispatch_as(ConfluenceContentType::Page, make_client)
            .await
    }

    /// Runs the command, building a client with `make_client` only once the
    /// input has passed every check that needs no request.
    async fn dispatch_as<F>(self, content_type: ConfluenceContentType, make_client: F) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        if let Some(template_id) = self.template.as_deref() {
            let create = self.resolve_template(template_id)?;
            return run_template_create(&ConfluenceApi::new(make_client()?), &create, self.dry_run)
                .await;
        }
        if self.format == ConfluenceWriteFormat::Storage {
            return self.create_storage(content_type, make_client).await;
        }
        let params = self.resolve_params_as(content_type)?;

        if self.dry_run {
            return dry_run(&params, make_client).await;
        }

        let client = make_client()?;
        check_site(&params, &client)?;
        run_create(&ConfluenceApi::new(client), &params).await
    }

    /// `--format storage`: the input is the body, as it is, and the rest
    /// comes from flags.
    async fn create_storage<F>(
        &self,
        content_type: ConfluenceContentType,
        make_client: F,
    ) -> Result<()>
    where
        F: FnOnce() -> Result<AtlassianClient>,
    {
        for (given, flag) in [
            (self.private, "--private"),
            (self.root_level, "--root-level"),
            (self.live, "--live"),
            (self.unlink_media, "--unlink-media"),
            (!self.vars.is_empty(), "--var"),
        ] {
            if given {
                anyhow::bail!("{flag} does not apply to --format storage");
            }
        }
        let space = self
            .space
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--space is required with --format storage"))?;
        let title = self
            .title
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--title is required with --format storage"))?;
        let body = read_input(self.file.as_deref())?;
        let new = NewStorageContent {
            content_type,
            space,
            title,
            parent_id: self.parent.as_deref(),
            body: &body,
        };
        // Refused before any credential is read.
        new.request()?;
        storage::run_create(&ConfluenceApi::new(make_client()?), &new, self.dry_run).await
    }

    /// Resolves a create from template `template_id`, checking what can be
    /// checked without a request.
    fn resolve_template<'a>(&'a self, template_id: &'a str) -> Result<TemplateCreate<'a>> {
        let space = self
            .space
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--space is required with --template"))?;
        let title = self
            .title
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("--title is required with --template"))?;
        check_page_title(title)?;
        Ok(TemplateCreate {
            template_id,
            space,
            title,
            parent_id: self.parent.as_deref(),
            values: parse_variables(&self.vars)?,
            on_unknown_media: self.on_unknown_media(),
            options: self.options(),
        })
    }

    /// What the page is to be created as, as `--private`, `--root-level` and
    /// `--live` say.
    fn options(&self) -> NewContentOptions {
        NewContentOptions {
            private: self.private,
            root_level: self.root_level,
            live_doc: self.live,
        }
    }

    /// What to do with media the new content would not show, as
    /// `--unlink-media` says.
    fn on_unknown_media(&self) -> OnUnknownMedia {
        if self.unlink_media {
            OnUnknownMedia::Unlink
        } else {
            OnUnknownMedia::Refuse(Some("pass --unlink-media"))
        }
    }

    /// Resolves page creation parameters from input file and CLI flags.
    #[cfg(test)]
    fn resolve_params(&self) -> Result<CreateParams> {
        self.resolve_params_as(ConfluenceContentType::Page)
    }

    /// Resolves creation parameters from input file and CLI flags, and checks
    /// what can be checked without a request.
    fn resolve_params_as(&self, content_type: ConfluenceContentType) -> Result<CreateParams> {
        if content_type == ConfluenceContentType::BlogPost && self.parent.is_some() {
            anyhow::bail!("A blog post has no parent page");
        }
        let params = match self.format.converted() {
            Some(ContentFormat::Jfm) => self.resolve_from_jfm(content_type),
            Some(ContentFormat::Adf) => self.resolve_from_adf(content_type),
            None => anyhow::bail!("--format storage is sent as it is, not read as a document"),
        }?;
        check_page_title(&params.title)?;
        params
            .options
            .check(content_type, params.parent_id.as_deref(), params.status)?;
        report_unknown_media(
            &params.adf,
            BodyWrite::Create,
            content_type,
            &params.title,
            self.on_unknown_media(),
        )?;
        Ok(params)
    }

    /// Resolves parameters from JFM input, with CLI flags as overrides.
    fn resolve_from_jfm(&self, content_type: ConfluenceContentType) -> Result<CreateParams> {
        let input = read_input(self.file.as_deref())?;
        let mut resolved = resolve_confluence_create(
            content_type,
            &input,
            self.space.as_deref(),
            self.title.as_deref(),
            self.parent.as_deref(),
        )?;
        for shadowed in &resolved.shadowed {
            safe_eprintln!("{}", shadowed.warning_line());
        }
        // `--root-level` conflicts with `--parent`, so the parent is the
        // document's.
        if self.root_level {
            if let Some(warning) = resolved.drop_parent_for_root_level() {
                warnings::report(warning);
            }
        }

        Ok(CreateParams {
            content_type,
            space: resolved.space_key,
            title: resolved.title,
            parent_id: resolved.parent_id,
            status: resolved.status,
            adf: resolved.adf,
            options: self.options(),
            site: resolved.site,
        })
    }

    /// Resolves parameters from ADF input — all metadata must come from CLI flags.
    fn resolve_from_adf(&self, content_type: ConfluenceContentType) -> Result<CreateParams> {
        let input = read_input(self.file.as_deref())?;
        refuse_view(&input)?;
        let adf: AdfDocument =
            serde_json::from_str(&input).context("Failed to parse ADF JSON input")?;
        let adf = ValidatedAdfDocument::try_new(adf)?;
        check_body(&adf, LinkWrite::Create)?;

        let space = self
            .space
            .clone()
            .ok_or_else(|| anyhow::anyhow!("--space is required when using ADF format"))?;

        let title = self
            .title
            .clone()
            .ok_or_else(|| anyhow::anyhow!("--title is required when using ADF format"))?;

        Ok(CreateParams {
            content_type,
            space,
            title,
            parent_id: self.parent.clone(),
            status: PageStatus::Current,
            adf,
            options: self.options(),
            site: DocumentSite::default(),
        })
    }
}

/// Checks the document's site against the one `client` creates on, before any
/// request (see [`DocumentSite::check`]).
fn check_site(params: &CreateParams, client: &AtlassianClient) -> Result<()> {
    params.site.check(client.instance_url())
}

/// Refuses the create of `title` from a body holding media the new content
/// would not show, or reports what `on_unknown` lets it unlink (see
/// [`check_unknown_media`]).
fn report_unknown_media(
    adf: &AdfDocument,
    write: BodyWrite,
    content_type: ConfluenceContentType,
    title: &str,
    on_unknown: OnUnknownMedia,
) -> Result<()> {
    for warning in check_unknown_media(adf, write, content_type, title, on_unknown)? {
        warnings::report(warning);
    }
    Ok(())
}

/// Creates a Confluence page or blog post from resolved parameters.
async fn run_create(api: &ConfluenceApi, params: &CreateParams) -> Result<()> {
    let page_id = api
        .create_content_with(
            params.content_type,
            &params.space,
            &params.title,
            &params.adf,
            params.parent_id.as_deref(),
            params.status,
            params.options,
        )
        .await?;

    safe_println!("{page_id}");
    Ok(())
}

/// Creates a page from a template, or with `dry_run` shows the page that would
/// be created after making the create's checks. A variable given no value is
/// reported as a warning.
async fn run_template_create(
    api: &ConfluenceApi,
    create: &TemplateCreate<'_>,
    dry_run: bool,
) -> Result<()> {
    let page = api
        .template_page(create.template_id, &create.values)
        .await?;
    // The body is the template's, so it can only be checked once that is read.
    report_unknown_media(
        &page.adf,
        BodyWrite::TemplateCreate,
        ConfluenceContentType::Page,
        create.title,
        create.on_unknown_media,
    )?;
    if dry_run {
        let check = api
            .check_new_content(
                ConfluenceContentType::Page,
                create.space,
                create.title,
                create.parent_id,
                PageStatus::Current,
            )
            .await?;
        check.unchecked.into_iter().for_each(warnings::report);
        print_template_dry_run(create, &page, &check.space_id)
    } else {
        let id = api
            .create_from_template_with(
                &page,
                create.space,
                create.title,
                create.parent_id,
                create.options,
            )
            .await?;
        safe_println!("{id}");
        Ok(())
    }
}

/// Prints a dry-run summary of a page created from a template.
fn print_template_dry_run(
    create: &TemplateCreate<'_>,
    page: &TemplatePage,
    space_id: &str,
) -> Result<()> {
    safe_println!(
        "Dry run — would create page from template {} ({}):",
        page.template.id,
        terminal::line(&page.template.name)
    );
    safe_println!("  Space:      {} (ID {space_id})", create.space);
    safe_println!("  Title:      {}", terminal::line(create.title));
    if let Some(parent) = create.parent_id {
        safe_println!("  Parent ID:  {parent}");
    }
    safe_println!("  Status:     {}", PageStatus::Current.as_str());
    print_options(create.options);
    if !page.labels.is_empty() {
        safe_println!("  Labels:     {}", terminal::line(&page.labels.join(", ")));
    }
    let json = serde_json::to_string_pretty(&page.adf).context("Failed to serialize ADF")?;
    safe_println!("\nADF body:\n{}", terminal::json(&json));
    Ok(())
}

/// Shows the page or blog post that would be created, after making the
/// checks the create makes: its space, its title and, for a page, its parent.
async fn dry_run<F>(params: &CreateParams, make_client: F) -> Result<()>
where
    F: FnOnce() -> Result<AtlassianClient>,
{
    let space_id = match make_client() {
        Ok(client) => {
            check_site(params, &client)?;
            let check = ConfluenceApi::new(client)
                .check_new_content(
                    params.content_type,
                    &params.space,
                    &params.title,
                    params.parent_id.as_deref(),
                    params.status,
                )
                .await?;
            if let Some(unchecked) = check.unchecked {
                safe_eprintln!("warning: {unchecked}");
            }
            Some(check.space_id)
        }
        // The input can still be checked offline.
        Err(err) => {
            let err = offline_reason(err)?;
            safe_eprintln!("warning: the site was not read ({err:#}); checking the input alone");
            None
        }
    };
    print_create_dry_run(params, space_id.as_deref())
}

/// The lines a dry run adds for what a page is created as, besides an ordinary
/// page.
fn print_options(options: NewContentOptions) {
    if options.private {
        safe_println!("  Private:    yes");
    }
    if options.root_level {
        safe_println!("  Root level: yes");
    }
    if options.live_doc {
        safe_println!("  Live doc:   yes");
    }
}

/// Prints a dry-run summary for page or blog post creation. `space_id` is
/// `None` when the space was not read.
fn print_create_dry_run(params: &CreateParams, space_id: Option<&str>) -> Result<()> {
    safe_println!("Dry run — would create {}:", params.content_type);
    match space_id {
        Some(id) => safe_println!("  Space:      {} (ID {id})", params.space),
        None => safe_println!("  Space:      {}", params.space),
    }
    safe_println!("  Title:      {}", terminal::line(&params.title));
    if let Some(ref parent) = params.parent_id {
        safe_println!("  Parent ID:  {parent}");
    }
    safe_println!("  Status:     {}", params.status.as_str());
    print_options(params.options);
    let json = serde_json::to_string_pretty(&params.adf).context("Failed to serialize ADF")?;
    safe_println!("\nADF body:\n{}", terminal::json(&json));
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use std::fs;

    // ── resolve_params ─────────────────────────────────────────────

    #[test]
    fn resolve_from_jfm_with_all_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: My Page\nspace_key: ENG\nparent_id: '11111'\n---\n\nPage body\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.space, "ENG");
        assert_eq!(params.title, "My Page");
        assert_eq!(params.parent_id.as_deref(), Some("11111"));
    }

    #[test]
    fn resolve_from_jfm_without_parent() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Root Page\nspace_key: DOC\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.space, "DOC");
        assert!(params.parent_id.is_none());
    }

    #[test]
    fn resolve_from_jfm_rejects_invalid_adf_nesting() {
        // Issue #714: page body that produces invalid ADF (panel→expand)
        // must be rejected at resolve time, before the API call.
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: P\nspace_key: ENG\n---\n\n:::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };
        let err = cmd.resolve_params().unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("invalid ADF nesting"));
        assert!(msg.contains("`expand` cannot be a child of `panel`"));
    }

    #[test]
    fn cli_flags_override_frontmatter() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Old Title\nspace_key: OLD\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: Some("NEW".to_string()),
            title: Some("New Title".to_string()),
            parent: Some("99999".to_string()),
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.space, "NEW");
        assert_eq!(params.title, "New Title");
        assert_eq!(params.parent_id.as_deref(), Some("99999"));
    }

    #[test]
    fn jira_frontmatter_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("issue.md");
        let content = "---\ntype: jira\ninstance: https://org.atlassian.net\nkey: PROJ-1\nsummary: Test\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("JIRA"));
    }

    #[test]
    fn resolve_from_adf_with_flags() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        let adf_json = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        fs::write(&file_path, adf_json).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: Some("ENG".to_string()),
            title: Some("New Page".to_string()),
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let params = cmd.resolve_params().unwrap();
        assert_eq!(params.space, "ENG");
        assert_eq!(params.title, "New Page");
    }

    #[test]
    fn resolving_reports_a_bare_fragment_as_a_create_stores_it() {
        // Issue #292: a create treats a bare fragment as a relative address.
        let temp_dir = tempfile::tempdir().unwrap();
        let jfm = temp_dir.path().join("page.md");
        fs::write(
            &jfm,
            "---\ntype: confluence\ntitle: T\nspace_key: ENG\n---\n\n[top](#top) [gap](#a(b))\n",
        )
        .unwrap();
        let cmd = CreateCommand {
            file: Some(jfm.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };
        let (params, warnings) = crate::atlassian::warnings::collect_sync(|| cmd.resolve_params());
        params.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("\"gap\" as `#`"), "{warnings:?}");
        assert!(warnings[0].contains("`%28`"), "{warnings:?}");
    }

    #[test]
    fn resolving_either_format_reports_what_confluence_changes_in_links() {
        // Issues #124 and #204: `confluence create` warns about links.
        let temp_dir = tempfile::tempdir().unwrap();
        let jfm = temp_dir.path().join("page.md");
        fs::write(
            &jfm,
            "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: T\nspace_key: ENG\n---\n\n[a](https://example.com \"t\") [b](javascript:x)\n",
        )
        .unwrap();
        let adf = temp_dir.path().join("page.json");
        fs::write(
            &adf,
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"a","marks":[{"type":"link","attrs":{"href":"https://example.com","title":"t"}}]},{"type":"text","text":" "},{"type":"text","text":"b","marks":[{"type":"link","attrs":{"href":"javascript:x"}}]}]}]}"#,
        )
        .unwrap();
        for (file, format) in [
            (&jfm, ConfluenceWriteFormat::Jfm),
            (&adf, ConfluenceWriteFormat::Adf),
        ] {
            let cmd = CreateCommand {
                file: Some(file.to_str().unwrap().to_string()),
                format,
                space: Some("ENG".to_string()),
                title: Some("New Page".to_string()),
                parent: None,
                private: false,
                root_level: false,
                live: false,
                unlink_media: false,
                dry_run: false,
                template: None,
                vars: vec![],
            };
            let (params, warnings) =
                crate::atlassian::warnings::collect_sync(|| cmd.resolve_params());
            params.unwrap();
            assert_eq!(warnings.len(), 2, "{file:?}: {warnings:?}");
            assert!(warnings[0].contains("link titles"), "{warnings:?}");
            assert!(warnings[1].contains("\"b\" as `#`"), "{warnings:?}");
        }
    }

    #[tokio::test]
    async fn a_control_character_confluence_refuses_is_refused_before_a_client_is_made() {
        // Issue #253: Confluence refuses the body with an HTTP 400 naming
        // nothing.
        let temp_dir = tempfile::tempdir().unwrap();
        let jfm = temp_dir.path().join("page.md");
        fs::write(
            &jfm,
            "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: T\nspace_key: ENG\n---\n\n[docs](<https://example.com/a\u{1}b>)\n",
        )
        .unwrap();
        let adf = temp_dir.path().join("page.json");
        fs::write(
            &adf,
            r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"docs","marks":[{"type":"link","attrs":{"href":"a\u0001b"}}]}]}]}"#,
        )
        .unwrap();
        for (file, format) in [
            (&jfm, ConfluenceWriteFormat::Jfm),
            (&adf, ConfluenceWriteFormat::Adf),
        ] {
            let cmd = CreateCommand {
                file: Some(file.to_str().unwrap().to_string()),
                format,
                space: Some("ENG".to_string()),
                title: Some("New Page".to_string()),
                parent: None,
                private: false,
                root_level: false,
                live: false,
                unlink_media: false,
                dry_run: false,
                template: None,
                vars: vec![],
            };
            let err = cmd
                .dispatch(|| unreachable!())
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("the link \"docs\" holds U+0001 in its `href`"),
                "{err}"
            );
        }
    }

    #[test]
    fn resolve_from_adf_missing_space_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: None,
            title: Some("Title".to_string()),
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("--space"));
    }

    #[test]
    fn resolve_from_adf_missing_title_errors() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: Some("ENG".to_string()),
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };

        let err = cmd.resolve_params().unwrap_err();
        assert!(err.to_string().contains("--title"));
    }

    // ── dry run ────────────────────────────────────────────────────

    #[test]
    fn dry_run_jfm() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Test\nspace_key: ENG\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: true,
            template: None,
            vars: vec![],
        };

        // Without credentials the dry run still previews the input.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(cmd.dispatch(|| anyhow::bail!("no credentials configured")));
        assert!(result.is_ok());
    }

    #[test]
    fn dry_run_adf() {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();

        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: Some("ENG".to_string()),
            title: Some("Test".to_string()),
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: true,
            template: None,
            vars: vec![],
        };

        // Without credentials the dry run still previews the input.
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(cmd.dispatch(|| anyhow::bail!("no credentials configured")));
        assert!(result.is_ok());
    }

    /// Runs a dry run against a site whose space lookup returns `spaces`, and
    /// returns its result with the requests it made.
    async fn dry_run_against(spaces: serde_json::Value) -> (Result<()>, Vec<wiremock::Request>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": spaces })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&server)
            .await;
        dry_run_on(server, |_| {}).await
    }

    /// Runs a dry run of an ADF page titled "Test" in space `ENG` against
    /// `server`, after `adjust` changes the command, and returns its result
    /// with the requests it made.
    async fn dry_run_on(
        server: wiremock::MockServer,
        adjust: impl FnOnce(&mut CreateCommand),
    ) -> (Result<()>, Vec<wiremock::Request>) {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();
        let mut cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: Some("ENG".to_string()),
            title: Some("Test".to_string()),
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: true,
            template: None,
            vars: vec![],
        };
        adjust(&mut cmd);
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let result = cmd.dispatch(move || Ok(client)).await;
        (result, server.received_requests().await.unwrap())
    }

    #[tokio::test(flavor = "current_thread")]
    async fn execute_dry_run_looks_up_the_pages_space() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        // A page's title is looked up in the space, as the create does.
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98765/pages"))
            .and(wiremock::matchers::query_param("title", "Test"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": []})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("body.json");
        fs::write(&file_path, r#"{"version":1,"type":"doc","content":[]}"#).unwrap();
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&server.uri());
        CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Adf,
            space: Some("ENG".to_string()),
            title: Some("Test".to_string()),
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: true,
            template: None,
            vars: vec![],
        }
        .execute()
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn dry_run_looks_up_the_space_and_creates_nothing() {
        let (result, requests) = dry_run_against(serde_json::json!([
            { "id": "98765", "key": "ENG", "name": "Engineering" }
        ]))
        .await;
        result.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        // The title is looked up among the pages that hold titles.
        assert_eq!(requests[1].url.path(), "/wiki/api/v2/spaces/98765/pages");
        assert_eq!(
            requests[1].url.query(),
            Some("title=Test&status=current,archived")
        );
    }

    #[tokio::test]
    async fn dry_run_rejects_a_title_taken_in_the_space() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(
            &server,
            "98765",
            serde_json::json!([{"id": "555", "title": "TEST", "status": "current"}]),
        )
        .await;
        let (result, requests) = dry_run_on(server, |_| {}).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("page 555 is titled \"TEST\""), "{err}");
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn dry_run_rejects_a_parent_in_another_space() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_parent(&server, "11111", "current", 4242, "OPS").await;
        let (result, requests) =
            dry_run_on(server, |cmd| cmd.parent = Some("11111".to_string())).await;
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Parent 11111 is in space OPS, not ENG"),
            "{err}"
        );
        assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
    }

    #[tokio::test]
    async fn a_blog_post_parent_is_refused_by_the_dry_run_and_the_real_create() {
        for dry_run in [true, false] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_parent_of_type(
                &server, "11111", "blogpost", "current", 98765, "ENG",
            )
            .await;
            let (result, requests) = dry_run_on(server, |cmd| {
                cmd.parent = Some("11111".to_string());
                cmd.dry_run = dry_run;
            })
            .await;
            let err = result.unwrap_err().to_string();
            assert!(
                err.contains("Parent 11111 is a blog post, which cannot have a page under it"),
                "{err}"
            );
            assert!(requests.iter().all(|r| r.method.as_str() == "GET"));
        }
    }

    #[tokio::test]
    async fn dry_run_accepts_a_parent_in_the_space() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        crate::test_support::mount_parent(&server, "11111", "draft", 98765, "ENG").await;
        let (result, requests) =
            dry_run_on(server, |cmd| cmd.parent = Some("11111".to_string())).await;
        result.unwrap();
        assert_eq!(requests.len(), 3);
    }

    #[tokio::test]
    async fn a_title_too_long_is_refused_before_a_client_is_made() {
        let (result, _) = dry_run_on(wiremock::MockServer::start().await, |cmd| {
            cmd.title = Some("x".repeat(256));
        })
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("at most 255"), "{err}");

        // The real create is refused the same way, before any request.
        let (result, requests) = dry_run_on(wiremock::MockServer::start().await, |cmd| {
            cmd.title = Some("x".repeat(256));
            cmd.dry_run = false;
        })
        .await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("at most 255"), "{err}");
        assert!(requests.is_empty());
    }

    #[tokio::test]
    async fn dry_run_rejects_a_space_that_does_not_exist() {
        let (result, requests) = dry_run_against(serde_json::json!([])).await;
        let err = result.unwrap_err();
        assert_eq!(err.to_string(), "Space with key \"ENG\" not found");
        assert_eq!(requests.len(), 1);
    }

    // ── print_create_dry_run ───────────────────────────────────────

    #[test]
    fn dry_run_with_parent() {
        let params = CreateParams {
            content_type: ConfluenceContentType::Page,
            space: "ENG".to_string(),
            title: "Child Page".to_string(),
            parent_id: Some("11111".to_string()),
            status: PageStatus::Draft,
            adf: ValidatedAdfDocument::empty(),
            options: NewContentOptions::default(),
            site: DocumentSite::default(),
        };
        assert!(print_create_dry_run(&params, None).is_ok());
    }

    #[test]
    fn dry_run_without_parent() {
        let params = CreateParams {
            content_type: ConfluenceContentType::Page,
            space: "ENG".to_string(),
            title: "Root Page".to_string(),
            parent_id: None,
            status: PageStatus::Current,
            adf: ValidatedAdfDocument::empty(),
            options: NewContentOptions::default(),
            site: DocumentSite::default(),
        };
        assert!(print_create_dry_run(&params, None).is_ok());
    }

    // ── struct fields ──────────────────────────────────────────────

    #[test]
    fn create_command_defaults() {
        let cmd = CreateCommand {
            file: None,
            format: ConfluenceWriteFormat::default(),
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };
        assert!(cmd.file.is_none());
        assert!(cmd.space.is_none());
        assert!(!cmd.dry_run);
    }

    // ── run_create ─────────────────────────────────────────────────

    fn sample_params() -> CreateParams {
        CreateParams {
            content_type: ConfluenceContentType::Page,
            space: "ENG".to_string(),
            title: "New Page".to_string(),
            parent_id: None,
            status: PageStatus::Current,
            adf: ValidatedAdfDocument::empty(),
            options: NewContentOptions::default(),
            site: DocumentSite::default(),
        }
    }

    #[tokio::test]
    async fn run_create_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        assert!(run_create(&api, &sample_params()).await.is_ok());
    }

    #[tokio::test]
    async fn a_draft_document_creates_a_draft() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .and(wiremock::matchers::body_partial_json(
                serde_json::json!({"status": "draft"}),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .expect(1)
            .mount(&server)
            .await;

        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("page.md");
        let content = "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: P\nspace_key: ENG\nstatus: draft\n---\n\nBody\n";
        fs::write(&file_path, content).unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };
        let params = cmd.resolve_params().unwrap();

        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        run_create(&ConfluenceApi::new(client), &params)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn run_create_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"results": [{"id": "98765"}]})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(wiremock::ResponseTemplate::new(400).set_body_string("Bad"))
            .mount(&server)
            .await;

        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_create(&api, &sample_params()).await.unwrap_err();
        assert!(err.to_string().contains("400"));
    }

    /// Creates a blog post through `cmd` against a mock site, returning the
    /// result and the method, path and body of every write sent.
    async fn create_blog_post(
        cmd: CreateCommand,
    ) -> (Result<()>, Vec<(String, serde_json::Value)>) {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
            .and(wiremock::matchers::query_param("keys", "ENG"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [{"id": "98765"}] })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "888"})),
            )
            .mount(&server)
            .await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let result = cmd
            .dispatch_as(ConfluenceContentType::BlogPost, move || Ok(client))
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| {
                (
                    format!("{} {}", r.method, r.url.path()),
                    r.body_json().unwrap(),
                )
            })
            .collect();
        (result, sent)
    }

    fn blog_command(document: &str) -> (tempfile::TempDir, CreateCommand) {
        let temp_dir = tempfile::tempdir().unwrap();
        let file_path = temp_dir.path().join("post.md");
        fs::write(&file_path, document).unwrap();
        let cmd = CreateCommand {
            file: Some(file_path.to_str().unwrap().to_string()),
            format: ConfluenceWriteFormat::Jfm,
            space: None,
            title: None,
            parent: None,
            private: false,
            root_level: false,
            live: false,
            unlink_media: false,
            dry_run: false,
            template: None,
            vars: vec![],
        };
        (temp_dir, cmd)
    }

    #[tokio::test]
    async fn a_blog_post_is_posted_to_the_blogposts_collection() {
        let (_dir, cmd) = blog_command(
            "---\ntype: confluence\ncontent_type: blogpost\ninstance: https://org.atlassian.net\ntitle: Launch\nspace_key: ENG\nstatus: draft\n---\n\nPost body\n",
        );
        let (result, sent) = create_blog_post(cmd).await;
        result.unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, "POST /wiki/api/v2/blogposts");
        assert_eq!(sent[0].1["spaceId"], "98765");
        assert_eq!(sent[0].1["title"], "Launch");
        assert_eq!(sent[0].1["status"], "draft");
        assert!(sent[0].1.get("parentId").is_none());
    }

    /// Creates (or with `dry_run` previews) the published blog post "Launch"
    /// in space ENG at noon UTC on 2026-11-30, on a site in UTC whose blog
    /// posts that hold the title are `holders`, or whose time zone cannot be
    /// read when `holders` is `None`. Returns the result and the writes sent.
    async fn create_dated_blog_post(
        holders: Option<serde_json::Value>,
        dry_run: bool,
    ) -> (Result<()>, Vec<String>) {
        let _now = crate::atlassian::blog_date::fix_now("2026-11-30T12:00:00Z".parse().unwrap());
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        if let Some(holders) = holders {
            crate::test_support::mount_blog_title_lookup(&server, "98765", holders).await;
        }
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "888"})),
            )
            .mount(&server)
            .await;
        let (_dir, mut cmd) = blog_command(
            "---\ntype: confluence\ncontent_type: blogpost\ninstance: https://org.atlassian.net\ntitle: Launch\nspace_key: ENG\n---\n\nPost body\n",
        );
        cmd.dry_run = dry_run;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let result = cmd
            .dispatch_as(ConfluenceContentType::BlogPost, move || Ok(client))
            .await;
        let sent = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        (result, sent)
    }

    #[tokio::test]
    async fn a_blog_post_title_held_the_same_day_is_refused_even_in_a_dry_run() {
        let holders = serde_json::json!([crate::test_support::dated_blog_post(
            "555",
            "launch",
            "2026/11/30"
        )]);
        for dry_run in [true, false] {
            let (result, sent) = create_dated_blog_post(Some(holders.clone()), dry_run).await;
            let error = result.unwrap_err().to_string();
            assert!(
                error.starts_with(
                    "The title \"Launch\" is taken in space ENG on 2026-11-30: blog post 555"
                ),
                "{error}"
            );
            assert!(sent.is_empty(), "{sent:?}");
        }
    }

    #[tokio::test]
    async fn a_blog_post_title_held_another_day_or_unchecked_is_created() {
        let holders = serde_json::json!([crate::test_support::dated_blog_post(
            "555",
            "Launch",
            "2026/11/29"
        )]);
        let (result, sent) = create_dated_blog_post(Some(holders), false).await;
        result.unwrap();
        assert_eq!(sent, ["POST /wiki/api/v2/blogposts"]);
        // Without the site's time zone, the dry run warns and the create is
        // left to Confluence.
        let (result, sent) = create_dated_blog_post(None, true).await;
        result.unwrap();
        assert!(sent.is_empty(), "{sent:?}");
        let (result, sent) = create_dated_blog_post(None, false).await;
        result.unwrap();
        assert_eq!(sent, ["POST /wiki/api/v2/blogposts"]);
    }

    /// Issue rust-works/jiraiya#612: a real create says that the title was not
    /// checked, as the dry run does on stderr.
    #[tokio::test]
    async fn a_blog_post_create_reports_a_title_it_could_not_check() {
        for (holders, unchecked) in [(None, 1), (Some(serde_json::json!([])), 0)] {
            let ((result, sent), warned) =
                crate::atlassian::warnings::collect(create_dated_blog_post(holders, false)).await;
            result.unwrap();
            assert_eq!(sent, ["POST /wiki/api/v2/blogposts"]);
            // The document also names another site than the mock, which warns.
            let about_title = warned
                .iter()
                .filter(|warning| {
                    warning.starts_with(
                        "the title was not checked against the blog posts of space ENG: the \
                         site's time zone could not be read",
                    )
                })
                .count();
            assert_eq!(about_title, unchecked, "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_blog_post_with_a_parent_sends_nothing() {
        let (_dir, cmd) = blog_command(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\ntitle: Launch\nspace_key: ENG\nparent_id: '5'\n---\n\nBody\n",
        );
        let (result, sent) = create_blog_post(cmd).await;
        assert!(result.unwrap_err().to_string().contains("no parent page"));
        assert!(sent.is_empty());

        let (_dir, mut cmd) = blog_command("Body\n");
        cmd.format = ConfluenceWriteFormat::Adf;
        cmd.parent = Some("5".to_string());
        let err = cmd
            .resolve_params_as(ConfluenceContentType::BlogPost)
            .unwrap_err();
        assert!(err.to_string().contains("no parent page"));
    }

    /// Creates a page from `document` with `--space ENG --title "New page"`
    /// against a mock site, returning the result and the body of every page
    /// posted.
    async fn create_page_with_flags(document: &str) -> (Result<()>, Vec<serde_json::Value>) {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&server)
            .await;
        let (_dir, mut cmd) = blog_command(document);
        cmd.space = Some("ENG".to_string());
        cmd.title = Some("New page".to_string());
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let result = cmd.dispatch(move || Ok(client)).await;
        let posted = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method == wiremock::http::Method::POST)
            .map(|r| r.body_json().unwrap())
            .collect();
        (result, posted)
    }

    #[tokio::test]
    async fn the_flags_supply_what_the_document_leaves_out() {
        for document in [
            // No frontmatter at all, as `jira create` takes.
            "just body\n",
            // A frontmatter block without `title` or `space_key`.
            "---\ntype: confluence\ninstance: https://example.atlassian.net\n---\n\njust body\n",
            // Nor `instance`.
            "---\ntype: confluence\ntitle: Overridden\n---\n\njust body\n",
        ] {
            let (result, posted) = create_page_with_flags(document).await;
            result.unwrap();
            assert_eq!(posted.len(), 1, "{document:?}");
            assert_eq!(posted[0]["spaceId"], "98765");
            assert_eq!(posted[0]["title"], "New page");
            let body = posted[0]["body"]["value"].as_str().unwrap();
            assert!(body.contains("just body"), "{body}");
        }
    }

    #[tokio::test]
    async fn an_unknown_frontmatter_key_is_refused_before_any_request() {
        // Issue #264: `parent:` for `parent_id:` made the page at the space
        // root. Neither a create nor a dry run, of a page or a blog post,
        // reaches the site.
        let document =
            "---\ntype: confluence\ntitle: Child\nspace_key: ENG\nparent: 42\n---\n\nBody\n";
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for dry_run in [false, true] {
                let server = wiremock::MockServer::start().await;
                let (_dir, mut cmd) = blog_command(document);
                cmd.dry_run = dry_run;
                let client = crate::atlassian::client::AtlassianClient::new(
                    &server.uri(),
                    "user@test.com",
                    "token",
                )
                .unwrap();
                let err = cmd
                    .dispatch_as(content_type, move || Ok(client))
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(
                    err.contains("parent (did you mean `parent_id`?)"),
                    "{content_type} dry_run={dry_run}: {err}"
                );
                assert!(server.received_requests().await.unwrap().is_empty());
            }
        }
    }

    #[tokio::test]
    async fn a_document_from_another_site_is_refused_for_its_parent() {
        // Issue #277: a parent ID from another site names some other page,
        // or none. Neither a create nor a dry run reaches the site.
        let document = "---\ntype: confluence\ninstance: https://other.example.net\n\
                        title: Child\nspace_key: ENG\nparent_id: 42\n---\n\nBody\n";
        for dry_run in [false, true] {
            let server = wiremock::MockServer::start().await;
            let (_dir, mut cmd) = blog_command(document);
            cmd.dry_run = dry_run;
            let client = crate::atlassian::client::AtlassianClient::new(
                &server.uri(),
                "user@test.com",
                "token",
            )
            .unwrap();
            let err = cmd
                .dispatch(move || Ok(client))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with(
                    "Refusing to create the page under parent 42: the document's `instance` is \
                     https://other.example.net, but the page is being created on http://"
                ),
                "dry_run={dry_run}: {err}"
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_document_from_another_site_without_its_parent_is_created() {
        // Without a parent from the document, another site is only reported.
        let ((result, posted), warnings) =
            crate::atlassian::warnings::collect(create_page_with_flags(
                "---\ntype: confluence\ninstance: https://other.example.net\n---\n\njust body\n",
            ))
            .await;
        result.unwrap();
        assert_eq!(posted.len(), 1);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with(
                "the document's `instance` is https://other.example.net, but it is being created \
                 on http://"
            ),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_missing_title_names_the_flag() {
        let (_dir, mut cmd) = blog_command("just body\n");
        cmd.space = Some("ENG".to_string());
        let err = cmd.resolve_params().unwrap_err().to_string();
        assert!(err.contains("Title is required"), "{err}");
        assert!(err.contains("`--title`"), "{err}");
    }

    #[test]
    fn a_blog_post_dry_run_names_a_blog_post() {
        let params = CreateParams {
            content_type: ConfluenceContentType::BlogPost,
            space: "ENG".to_string(),
            title: "Launch".to_string(),
            parent_id: None,
            status: PageStatus::Current,
            adf: ValidatedAdfDocument::empty(),
            options: NewContentOptions::default(),
            site: DocumentSite::default(),
        };
        assert!(print_create_dry_run(&params, Some("98765")).is_ok());
    }

    // ── --template ─────────────────────────────────────────────────

    fn template_command(args: &[&str]) -> CreateCommand {
        let mut argv = vec!["create"];
        argv.extend_from_slice(args);
        CreateCommand::try_parse_from(argv).unwrap()
    }

    #[test]
    fn template_flags_parse_and_refuse_a_body() {
        let cmd = template_command(&[
            "--template",
            "77",
            "--space",
            "ENG",
            "--title",
            "T",
            "--var",
            "a=1",
            "--var",
            "b=2",
        ]);
        assert_eq!(cmd.template.as_deref(), Some("77"));
        assert_eq!(cmd.vars, ["a=1", "b=2"]);
        for args in [
            &["--template", "77", "page.md"][..],
            &["--template", "77", "--format", "adf"],
            &["--var", "a=1"],
            &["--var", "a=1", "page.md"],
        ] {
            let mut argv = vec!["create"];
            argv.extend_from_slice(args);
            assert!(CreateCommand::try_parse_from(argv).is_err(), "{args:?}");
        }
    }

    #[test]
    fn resolve_template_needs_a_space_a_title_and_good_variables() {
        let err = |args: &[&str]| {
            let cmd = template_command(args);
            cmd.resolve_template("77").unwrap_err().to_string()
        };
        assert_eq!(
            err(&["--template", "77", "--title", "T"]),
            "--space is required with --template"
        );
        assert_eq!(
            err(&["--template", "77", "--space", "ENG"]),
            "--title is required with --template"
        );
        let long = "x".repeat(300);
        assert!(
            err(&["--template", "77", "--space", "ENG", "--title", &long])
                .starts_with("The title is too long")
        );
        assert_eq!(
            err(&[
                "--template",
                "77",
                "--space",
                "ENG",
                "--title",
                "T",
                "--var",
                "x"
            ]),
            "Invalid template variable \"x\"; expected NAME=VALUE"
        );
        let cmd = template_command(&[
            "--template",
            "77",
            "--space",
            "ENG",
            "--title",
            "T",
            "--parent",
            "11",
            "--var",
            "a=1",
        ]);
        let create = cmd.resolve_template("77").unwrap();
        assert_eq!(create.space, "ENG");
        assert_eq!(create.title, "T");
        assert_eq!(create.parent_id, Some("11"));
        assert_eq!(create.values.get("a").map(String::as_str), Some("1"));
    }

    /// A site with template `77` (with variable `who` and label `meeting`)
    /// and space `ENG` (ID `98765`), which accepts a page create (`54321`)
    /// and a label add.
    async fn template_site() -> wiremock::MockServer {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [
                {"type": "text", "text": "By "},
                {"type": "inlineExtension", "attrs": {
                    "extensionType": "com.atlassian.confluence.template",
                    "extensionKey": "variable",
                    "parameters": {"name": "who", "type": "text"}
                }}
            ]}
        ]});
        template_site_with(body).await
    }

    /// [`template_site`] with `body` as the template's body.
    async fn template_site_with(body: serde_json::Value) -> wiremock::MockServer {
        use serde_json::json;
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/rest/api/template/77"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "templateId": "77", "name": "Notes", "labels": [{"name": "meeting"}],
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({"id": "54321"})),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path(
                "/wiki/rest/api/content/54321/label",
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({"results": []})),
            )
            .mount(&server)
            .await;
        crate::test_support::mount_parent(&server, "11111", "current", 98765, "ENG").await;
        server
    }

    /// The requests `server` received, as `METHOD path`, with the JSON body.
    async fn sent(server: &wiremock::MockServer) -> Vec<(String, Option<serde_json::Value>)> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| (format!("{} {}", r.method, r.url.path()), r.body_json().ok()))
            .collect()
    }

    #[tokio::test]
    async fn create_from_a_template_fills_it_and_adds_its_labels() {
        let server = template_site().await;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let cmd = template_command(&[
            "--template",
            "77",
            "--space",
            "ENG",
            "--title",
            "T",
            "--parent",
            "11111",
            "--var",
            "who=Ann",
        ]);
        let (result, warnings) =
            crate::atlassian::warnings::collect(cmd.dispatch(move || Ok(client))).await;
        result.unwrap();
        assert!(warnings.is_empty(), "{warnings:?}");
        let sent = sent(&server).await;
        let (_, create) = sent
            .iter()
            .find(|(r, _)| r == "POST /wiki/api/v2/pages")
            .unwrap();
        let create = create.as_ref().unwrap();
        assert_eq!(create["title"], "T");
        assert_eq!(create["parentId"], "11111");
        let body: serde_json::Value =
            serde_json::from_str(create["body"]["value"].as_str().unwrap()).unwrap();
        assert_eq!(
            body["content"][0]["content"],
            serde_json::json!([{"type": "text", "text": "By "}, {"type": "text", "text": "Ann"}])
        );
        let (_, labels) = sent
            .iter()
            .find(|(r, _)| r == "POST /wiki/rest/api/content/54321/label")
            .unwrap();
        assert_eq!(
            labels.as_ref().unwrap(),
            &serde_json::json!([{"prefix": "global", "name": "meeting"}])
        );
    }

    #[tokio::test]
    async fn a_template_dry_run_creates_nothing_and_reports_unfilled_variables() {
        let server = template_site().await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap(),
        );
        let cmd = template_command(&[
            "--template",
            "77",
            "--space",
            "ENG",
            "--title",
            "T",
            "--parent",
            "11111",
            "--dry-run",
        ]);
        let create = cmd.resolve_template("77").unwrap();
        let (result, warnings) =
            crate::atlassian::warnings::collect(run_template_create(&api, &create, true)).await;
        result.unwrap();
        assert_eq!(
            warnings,
            ["template variable \"who\" was given no value, so the page shows {who} in its place"]
        );
        assert!(!sent(&server)
            .await
            .iter()
            .any(|(r, _)| r.starts_with("POST")));
    }

    #[tokio::test]
    async fn a_template_dry_run_summary_without_labels_or_parent() {
        let server = template_site().await;
        let api = ConfluenceApi::new(
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap(),
        );
        let page = api.template_page("77", &BTreeMap::new()).await.unwrap();
        let create = TemplateCreate {
            template_id: "77",
            space: "ENG",
            title: "T",
            parent_id: None,
            values: BTreeMap::new(),
            on_unknown_media: OnUnknownMedia::Refuse(None),
            options: NewContentOptions::default(),
        };
        let mut unlabelled = page;
        unlabelled.labels.clear();
        print_template_dry_run(&create, &unlabelled, "98765").unwrap();
    }

    /// A rendered read is refused in either format (rust-works/jiraiya#448).
    #[test]
    fn a_rendered_read_creates_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("rendered.md");
        std::fs::write(
            &file,
            "---\ntype: confluence-rendered\nread_only: true\n---\n\ntext\n",
        )
        .unwrap();

        for format in ["jfm", "adf"] {
            let command = CreateCommand::try_parse_from([
                "create",
                file.to_str().unwrap(),
                "--space",
                "SPACE",
                "--title",
                "New",
                "--format",
                format,
            ])
            .unwrap();
            let error = command.resolve_params().err().unwrap();
            assert!(
                error.to_string().contains("rendered, read-only view"),
                "{error:#}"
            );
        }
    }

    // ── media Confluence cannot find ───────────────────────────────

    /// Markdown holding an inline file and an image as Confluence reads them
    /// when it cannot find their attachments.
    const UNKNOWN_MEDIA_MARKDOWN: &str = "See :media-inline[]{id=UNKNOWN_MEDIA_ID collection=} \
                                          here.\n\n![](){type=file id=UNKNOWN_MEDIA_ID collection=}\n";

    /// The same media as Confluence's ADF gives them, with the editor's name
    /// for the inline file.
    fn unknown_media_adf() -> serde_json::Value {
        serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "mediaInline", "attrs": {
                "id": "UNKNOWN_MEDIA_ID", "collection": "", "__fileName": "note.txt"
            }}]},
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": "UNKNOWN_MEDIA_ID", "collection": ""
                }}
            ]}
        ]})
    }

    /// How many times `text` names the ID of media Confluence cannot find.
    fn unknown_media_in(text: &str) -> usize {
        text.matches("\"id\":\"UNKNOWN_MEDIA_ID\"").count()
    }

    /// A create of a page or blog post "New page" in space `ENG` from a file
    /// of `body` in `format`, with the temporary directory that holds it.
    fn media_create(
        body: &str,
        format: ConfluenceWriteFormat,
    ) -> (tempfile::TempDir, CreateCommand) {
        let (dir, mut cmd) = blog_command(body);
        cmd.format = format;
        cmd.space = Some("ENG".to_string());
        cmd.title = Some("New page".to_string());
        (dir, cmd)
    }

    #[tokio::test]
    async fn media_confluence_cannot_find_are_refused_before_any_request() {
        let document = format!(
            "---\ntype: confluence\ninstance: https://org.atlassian.net\n---\n\n{UNKNOWN_MEDIA_MARKDOWN}"
        );
        let adf = unknown_media_adf().to_string();
        for (body, format) in [
            (document.as_str(), ConfluenceWriteFormat::Jfm),
            (UNKNOWN_MEDIA_MARKDOWN, ConfluenceWriteFormat::Jfm),
            (adf.as_str(), ConfluenceWriteFormat::Adf),
        ] {
            for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
                for dry_run in [false, true] {
                    let server = wiremock::MockServer::start().await;
                    let (_dir, mut cmd) = media_create(body, format);
                    cmd.dry_run = dry_run;
                    let client = crate::atlassian::client::AtlassianClient::new(
                        &server.uri(),
                        "user@test.com",
                        "token",
                    )
                    .unwrap();
                    let err = cmd
                        .dispatch_as(content_type, move || Ok(client))
                        .await
                        .unwrap_err()
                        .to_string();
                    assert!(
                        err.starts_with(&format!(
                            "Refusing to create {content_type} \"New page\": its body holds 2 \
                             media (an inline file"
                        )),
                        "{err}"
                    );
                    assert!(
                        err.ends_with("To unlink them anyway, pass --unlink-media"),
                        "{err}"
                    );
                    assert!(server.received_requests().await.unwrap().is_empty());
                }
            }
        }
    }

    #[tokio::test]
    async fn unlink_media_creates_with_media_confluence_cannot_find() {
        for (content_type, collection) in [
            (ConfluenceContentType::Page, "pages"),
            (ConfluenceContentType::BlogPost, "blogposts"),
        ] {
            let server = wiremock::MockServer::start().await;
            crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
            crate::test_support::mount_blog_title_lookup(&server, "98765", serde_json::json!([]))
                .await;
            wiremock::Mock::given(wiremock::matchers::method("POST"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/{collection}"
                )))
                .respond_with(
                    wiremock::ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"id": "54321"})),
                )
                .mount(&server)
                .await;
            let (_dir, mut cmd) = media_create(UNKNOWN_MEDIA_MARKDOWN, ConfluenceWriteFormat::Jfm);
            cmd.unlink_media = true;
            let client = crate::atlassian::client::AtlassianClient::new(
                &server.uri(),
                "user@test.com",
                "token",
            )
            .unwrap();
            let (result, warnings) = crate::atlassian::warnings::collect(
                cmd.dispatch_as(content_type, move || Ok(client)),
            )
            .await;
            result.unwrap();
            assert_eq!(
                warnings,
                [
                    "Confluence stores 2 media (an inline file and an image) whose attachment it \
                  cannot find as `UNKNOWN_ATTACHMENT`, leaving broken references"
                ]
            );
            let posted: Vec<serde_json::Value> = sent(&server)
                .await
                .into_iter()
                .filter(|(request, _)| request.starts_with("POST"))
                .filter_map(|(_, body)| body)
                .collect();
            assert_eq!(posted.len(), 1, "{posted:?}");
            let body = posted[0]["body"]["value"].as_str().unwrap();
            assert_eq!(unknown_media_in(body), 2, "{body}");
        }
    }

    /// A JFM read of page 111 as another page's create would be given it: an
    /// inline file and an image that are page 111's attachments.
    const BORROWED_MEDIA_MARKDOWN: &str =
        "See :media-inline[]{id=aaa collection=contentId-111} here.\n\n\
         ![](){type=file id=bbb collection=contentId-111}\n";

    /// The same media as a raw ADF read gives them, with the files' names.
    fn borrowed_media_adf() -> serde_json::Value {
        serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "mediaInline", "attrs": {
                "id": "aaa", "collection": "contentId-111", "__fileName": "note.txt"
            }}]},
            {"type": "mediaSingle", "attrs": {"layout": "center"}, "content": [
                {"type": "media", "attrs": {
                    "type": "file", "id": "bbb", "collection": "contentId-111",
                    "__fileName": "pic.png"
                }}
            ]}
        ]})
    }

    #[tokio::test]
    async fn media_of_another_pages_attachments_are_refused_before_any_request() {
        let adf = borrowed_media_adf().to_string();
        for (body, format, named) in [
            (
                BORROWED_MEDIA_MARKDOWN,
                ConfluenceWriteFormat::Jfm,
                "with file ID \"aaa\"",
            ),
            (
                adf.as_str(),
                ConfluenceWriteFormat::Adf,
                "named \"note.txt\"",
            ),
        ] {
            for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
                for dry_run in [false, true] {
                    let server = wiremock::MockServer::start().await;
                    let (_dir, mut cmd) = media_create(body, format);
                    cmd.dry_run = dry_run;
                    let client = crate::atlassian::client::AtlassianClient::new(
                        &server.uri(),
                        "user@test.com",
                        "token",
                    )
                    .unwrap();
                    let err = cmd
                        .dispatch_as(content_type, move || Ok(client))
                        .await
                        .unwrap_err()
                        .to_string();
                    assert!(
                        err.starts_with(&format!(
                            "Refusing to create {content_type} \"New page\": its body holds 2 \
                             media (an inline file {named} from content 111"
                        )),
                        "{err}"
                    );
                    let noun = content_type.noun();
                    assert!(
                        err.ends_with(&format!("To create the {noun} anyway, pass --unlink-media")),
                        "{err}"
                    );
                    assert!(server.received_requests().await.unwrap().is_empty());
                }
            }
        }
    }

    #[test]
    fn a_draft_document_with_another_pages_media_is_offered_the_upload() {
        let document =
            format!("---\ntype: confluence\nstatus: draft\n---\n\n{BORROWED_MEDIA_MARKDOWN}");
        let (_dir, cmd) = media_create(&document, ConfluenceWriteFormat::Jfm);
        let err = cmd.resolve_params().unwrap_err().to_string();
        assert!(
            err.contains("or create the page anyway and then upload files of the same names"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn unlink_media_creates_with_media_of_another_pages_attachments() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", serde_json::json!([])).await;
        wiremock::Mock::given(wiremock::matchers::method("POST"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "54321"})),
            )
            .mount(&server)
            .await;
        let (_dir, mut cmd) = media_create(BORROWED_MEDIA_MARKDOWN, ConfluenceWriteFormat::Jfm);
        cmd.unlink_media = true;
        let client =
            crate::atlassian::client::AtlassianClient::new(&server.uri(), "user@test.com", "token")
                .unwrap();
        let (result, warnings) =
            crate::atlassian::warnings::collect(cmd.dispatch(move || Ok(client))).await;
        result.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].starts_with("Confluence keeps 2 media"),
            "{warnings:?}"
        );
        let posted: Vec<serde_json::Value> = sent(&server)
            .await
            .into_iter()
            .filter(|(request, _)| request.starts_with("POST"))
            .filter_map(|(_, body)| body)
            .collect();
        assert_eq!(posted.len(), 1, "{posted:?}");
        let body = posted[0]["body"]["value"].as_str().unwrap();
        assert_eq!(
            body.matches("\"collection\":\"contentId-111\"").count(),
            2,
            "{body}"
        );
    }

    #[tokio::test]
    async fn a_template_holding_another_pages_media_creates_nothing() {
        for dry_run in [false, true] {
            let server = template_site_with(borrowed_media_adf()).await;
            let client = crate::atlassian::client::AtlassianClient::new(
                &server.uri(),
                "user@test.com",
                "token",
            )
            .unwrap();
            let mut cmd = template_command(&["--template", "77", "--space", "ENG", "--title", "T"]);
            cmd.dry_run = dry_run;
            let err = cmd
                .dispatch(move || Ok(client))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("Either remove them from the template"),
                "{err}"
            );
            let sent: Vec<String> = sent(&server).await.into_iter().map(|(r, _)| r).collect();
            assert_eq!(sent, ["GET /wiki/rest/api/template/77"]);
        }
    }

    #[tokio::test]
    async fn unlink_media_dry_run_warns_without_credentials() {
        let (_dir, mut cmd) =
            media_create(&unknown_media_adf().to_string(), ConfluenceWriteFormat::Adf);
        cmd.unlink_media = true;
        cmd.dry_run = true;
        let (result, warnings) =
            crate::atlassian::warnings::collect(cmd.dispatch(|| anyhow::bail!("no credentials")))
                .await;
        result.unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("by that name alone, as an attachment of the new page"),
            "{warnings:?}"
        );
    }

    #[tokio::test]
    async fn a_template_holding_media_confluence_cannot_find_creates_nothing() {
        for dry_run in [false, true] {
            let server = template_site_with(unknown_media_adf()).await;
            let client = crate::atlassian::client::AtlassianClient::new(
                &server.uri(),
                "user@test.com",
                "token",
            )
            .unwrap();
            let mut cmd = template_command(&["--template", "77", "--space", "ENG", "--title", "T"]);
            cmd.dry_run = dry_run;
            let err = cmd
                .dispatch(move || Ok(client))
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.starts_with("Refusing to create page \"T\": its body holds 2 media"),
                "{err}"
            );
            assert!(
                err.ends_with(
                    "Remove them from the template. To unlink them anyway, pass --unlink-media"
                ),
                "{err}"
            );
            // Only the template was read.
            let sent: Vec<String> = sent(&server).await.into_iter().map(|(r, _)| r).collect();
            assert_eq!(sent, ["GET /wiki/rest/api/template/77"]);
        }
    }

    #[tokio::test]
    async fn unlink_media_creates_from_a_template_holding_media_confluence_cannot_find() {
        for dry_run in [false, true] {
            let server = template_site_with(unknown_media_adf()).await;
            let client = crate::atlassian::client::AtlassianClient::new(
                &server.uri(),
                "user@test.com",
                "token",
            )
            .unwrap();
            let mut cmd = template_command(&[
                "--template",
                "77",
                "--space",
                "ENG",
                "--title",
                "T",
                "--unlink-media",
            ]);
            cmd.dry_run = dry_run;
            let (result, warnings) =
                crate::atlassian::warnings::collect(cmd.dispatch(move || Ok(client))).await;
            result.unwrap();
            assert_eq!(warnings.len(), 1, "{warnings:?}");
            assert!(warnings[0].contains("leaving broken references"));
            let posted: Vec<serde_json::Value> = sent(&server)
                .await
                .into_iter()
                .filter(|(request, _)| request == "POST /wiki/api/v2/pages")
                .filter_map(|(_, body)| body)
                .collect();
            if dry_run {
                assert!(posted.is_empty(), "{posted:?}");
            } else {
                let body = posted[0]["body"]["value"].as_str().unwrap();
                assert_eq!(unknown_media_in(body), 2, "{body}");
            }
        }
    }

    // ── --private, --root-level, --live (rust-works/jiraiya#764) ──

    #[test]
    fn root_level_takes_no_parent() {
        assert!(
            CreateCommand::try_parse_from(["create", "--root-level", "--parent", "11111"]).is_err()
        );
        let cmd = CreateCommand::try_parse_from(["create", "--private", "--root-level", "--live"])
            .unwrap();
        assert_eq!(
            cmd.options(),
            NewContentOptions {
                private: true,
                root_level: true,
                live_doc: true,
            }
        );
    }

    #[test]
    fn live_refuses_a_draft_document() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.md");
        fs::write(
            &file,
            "---\ntype: confluence\ntitle: T\nspace_key: ENG\nstatus: draft\n---\n\nBody\n",
        )
        .unwrap();
        let cmd = template_command(&[file.to_str().unwrap(), "--live"]);
        let error = cmd.resolve_params().err().unwrap().to_string();
        assert!(error.contains("cannot be created as a draft"), "{error}");
    }

    #[test]
    fn root_level_does_not_apply_the_documents_parent_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.md");
        fs::write(
            &file,
            "---\ntype: confluence\ninstance: https://other.atlassian.net\ntitle: T\n\
             space_key: ENG\nparent_id: '11111'\n---\n\nBody\n",
        )
        .unwrap();
        let cmd = template_command(&[file.to_str().unwrap(), "--root-level"]);
        let (params, warnings) = crate::atlassian::warnings::collect_sync(|| cmd.resolve_params());
        let params = params.unwrap();
        assert_eq!(params.parent_id, None);
        assert_eq!(
            warnings,
            [
                "frontmatter `parent_id` (\"11111\") was not applied: the page is created at the \
              root level of the space"
            ]
        );
        // The dropped parent no longer makes another site's document refused.
        let (checked, _) = crate::atlassian::warnings::collect_sync(|| {
            params.site.check("https://org.atlassian.net")
        });
        checked.unwrap();
        print_create_dry_run(&params, None).unwrap();
    }

    #[tokio::test]
    async fn a_page_is_created_as_the_flags_say() {
        let server = template_site().await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("page.md");
        fs::write(&file, "Body\n").unwrap();
        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap(),
        );

        let from_file = template_command(&[
            file.to_str().unwrap(),
            "--space",
            "ENG",
            "--title",
            "T",
            "--private",
            "--live",
        ]);
        let params = from_file.resolve_params().unwrap();
        run_create(&api, &params).await.unwrap();
        print_create_dry_run(&params, Some("98765")).unwrap();

        let from_template = template_command(&[
            "--template",
            "77",
            "--space",
            "ENG",
            "--title",
            "T",
            "--private",
            "--root-level",
        ]);
        let create = from_template.resolve_template("77").unwrap();
        run_template_create(&api, &create, true).await.unwrap();
        run_template_create(&api, &create, false).await.unwrap();

        let requests = server.received_requests().await.unwrap();
        let posts: Vec<_> = requests
            .iter()
            .filter(|r| r.method.as_str() == "POST" && r.url.path() == "/wiki/api/v2/pages")
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                (
                    r.url.query().map(str::to_string),
                    body.get("subtype").cloned(),
                )
            })
            .collect();
        assert_eq!(
            posts,
            [
                (
                    Some("private=true".to_string()),
                    Some(serde_json::json!("live"))
                ),
                (Some("private=true&root-level=true".to_string()), None),
            ]
        );
    }

    // ── an `attachment:` image nothing embeds (rust-works/jiraiya#915) ──

    #[tokio::test]
    async fn a_create_with_an_attachment_image_makes_no_client() {
        let adf = crate::test_support::broken_image_body().to_string();
        let document = "---\ntype: confluence\ninstance: https://org.atlassian.net\n\
                        title: T\nspace_key: ENG\n---\n\n![a](attachment:a.png)\n";
        for content_type in [ConfluenceContentType::Page, ConfluenceContentType::BlogPost] {
            for dry_run in [false, true] {
                for (format, input) in [
                    (ConfluenceWriteFormat::Jfm, document),
                    (ConfluenceWriteFormat::Adf, &adf),
                ] {
                    let (_dir, mut cmd) = blog_command(input);
                    cmd.format = format;
                    cmd.dry_run = dry_run;
                    cmd.space = Some("ENG".to_string());
                    cmd.title = Some("T".to_string());
                    // A blog post's document says that it is one.
                    if content_type == ConfluenceContentType::BlogPost
                        && matches!(cmd.format, ConfluenceWriteFormat::Jfm)
                    {
                        fs::write(
                            cmd.file.as_deref().unwrap(),
                            input.replace(
                                "type: confluence\n",
                                "type: confluence\ncontent_type: blogpost\n",
                            ),
                        )
                        .unwrap();
                    }
                    let err = cmd
                        .dispatch_as(content_type, || anyhow::bail!("no client is made"))
                        .await
                        .unwrap_err();
                    assert!(format!("{err:#}").contains("`attachment:a.png`"), "{err:#}");
                }
            }
        }
    }
}
