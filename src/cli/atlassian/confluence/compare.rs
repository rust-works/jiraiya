//! CLI command for diffing two versions of a Confluence page or blog post.
//!
//! Wires up [`crate::atlassian::diff`] (structural ADF diff) and
//! [`crate::atlassian::diff_format`] (output rendering) on top of the
//! Confluence v2 API.

use anyhow::{anyhow, Context, Result};
use clap::{Parser, Subcommand, ValueEnum};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::api::ContentMetadata;
use crate::atlassian::confluence_api::{resolve_version, ConfluenceApi, BLOG_FLAG_CLI};
use crate::atlassian::confluence_types::{ConfluenceContentType, PageVersion};
use crate::atlassian::diff::{diff_documents, ChangeKind, DiffOptions};
use crate::atlassian::diff_format::{
    render, render_section, CompareContext, CompareOutput, Cursor, Detail, Filter, Includes,
    SectionFormat, VersionInfo, DEFAULT_OUTPUT_BUDGET,
};
use crate::atlassian::request_url::query_value;
use crate::cli::atlassian::format::{
    print_listing, Cell, JsonlSerialize, Listing, OutputFormat, Table,
};
use crate::cli::atlassian::helpers::create_client;
use crate::cli::atlassian::pasted_url;
use crate::data::yaml::to_yaml;
use crate::utils::terminal::safe_println;

/// Compares two versions of a Confluence page or blog post.
#[derive(Parser)]
pub struct CompareCommand {
    /// Confluence page ID, or blog post ID with `--blog`. Also takes the page's or blog post's URL.
    #[arg(value_parser = pasted_url::content_id)]
    pub id: String,

    /// The ID is a blog post's.
    #[arg(long)]
    pub blog: bool,

    /// `from` version reference. Accepts `latest`, `previous`, `v-N`, a
    /// numeric version, or an ISO 8601 date or timestamp, meaning the latest
    /// version at or before it. Without an offset it is UTC; a date alone is
    /// its midnight.
    #[arg(long, default_value = "previous")]
    pub from: String,

    /// `to` version reference. Same accepted forms as `--from`.
    #[arg(long, default_value = "latest")]
    pub to: String,

    /// Detail level: `summary`, `outline`, or `full`.
    #[arg(long, value_enum, default_value_t = DetailArg::Outline)]
    pub detail: DetailArg,

    /// Top-level fields to include. Comma-separated. Accepted values:
    /// `body`, `title`, `metadata`. Defaults to `body,title,metadata`. The
    /// summary counts the body's changes, so without `body` they are zero.
    #[arg(long, default_value = "body,title,metadata")]
    pub include: String,

    /// Collapses runs of whitespace inside text to a single space before
    /// diffing. Pass `--ignore-whitespace=false` to report whitespace changes.
    #[arg(
        long,
        default_value_t = true,
        default_missing_value = "true",
        num_args = 0..=1,
        require_equals = true,
        action = clap::ArgAction::Set
    )]
    pub ignore_whitespace: bool,

    /// Drop section deltas with fewer than this many characters of total
    /// changed text. `0` disables the filter.
    #[arg(long, default_value_t = 0)]
    pub min_change_chars: u32,

    /// Restrict to sections whose path matches one of the given strings.
    /// Repeatable: `--filter-section /h2#a --filter-section /h2#b`.
    #[arg(long = "filter-section")]
    pub filter_sections: Vec<String>,

    /// Output budget in bytes. Defaults to ~16 KiB (≈4000 tokens).
    #[arg(long, default_value_t = DEFAULT_OUTPUT_BUDGET)]
    pub budget: usize,

    /// Output format. `yaml` is the most useful target for AI agents.
    //
    // Intentionally defaults to `Yaml` rather than the `Table` used by sibling
    // `-o/--output` commands: a diff summary is consumed by agents, not read as
    // a table. This deviation was reviewed and kept under #1125.
    #[arg(short = 'o', long, value_enum, default_value_t = OutputFormat::Yaml)]
    pub output: OutputFormat,
}

/// Detail level (CLI surface for [`Detail`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum DetailArg {
    /// Counts only.
    Summary,
    /// Per-section change kind, one-line summaries, drill-in cursors.
    Outline,
    /// Embed per-section deltas. Budget-truncated.
    Full,
}

impl From<DetailArg> for Detail {
    fn from(d: DetailArg) -> Self {
        match d {
            DetailArg::Summary => Self::Summary,
            DetailArg::Outline => Self::Outline,
            DetailArg::Full => Self::Full,
        }
    }
}

/// Drill-in subcommand: returns a per-section diff in a chosen text format.
#[derive(Parser)]
pub struct CompareSectionCommand {
    /// Cursor returned by an outline-mode `confluence compare` call.
    #[arg(long)]
    pub cursor: String,

    /// Output text format.
    #[arg(long, value_enum, default_value_t = SectionFormatArg::Unified)]
    pub format: SectionFormatArg,
}

/// Output format for a single section diff (CLI surface for [`SectionFormat`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, ValueEnum)]
pub enum SectionFormatArg {
    /// Unified diff (`+`/`-` markers).
    Unified,
    /// Side-by-side: `from` on the left, `to` on the right.
    SideBySide,
    /// Markdown with inline `+added+` / `~~removed~~` markers.
    MarkdownInline,
}

impl From<SectionFormatArg> for SectionFormat {
    fn from(f: SectionFormatArg) -> Self {
        match f {
            SectionFormatArg::Unified => Self::Unified,
            SectionFormatArg::SideBySide => Self::SideBySide,
            SectionFormatArg::MarkdownInline => Self::MarkdownInline,
        }
    }
}

/// Top-level compare command grouping (`compare` + `compare-section`).
#[derive(Parser)]
pub struct CompareCommandGroup {
    /// Subcommand to dispatch.
    #[command(subcommand)]
    pub command: CompareSubcommands,
}

/// Subcommands inside the compare group.
#[derive(Subcommand)]
pub enum CompareSubcommands {
    /// Diff two versions of a Confluence page or blog post (mirrors the `confluence_compare` MCP tool).
    Run(CompareCommand),
    /// Drill in to a section diff using a cursor from a prior `run` (mirrors the `confluence_compare_section` MCP tool).
    Section(CompareSectionCommand),
}

impl CompareCommandGroup {
    /// Dispatches to the requested subcommand.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            CompareSubcommands::Run(cmd) => cmd.execute().await,
            CompareSubcommands::Section(cmd) => cmd.execute().await,
        }
    }
}

impl CompareCommand {
    /// Executes the command end-to-end (network + render + output).
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        self.run(&api, &instance_url).await
    }

    async fn run(self, api: &ConfluenceApi, instance_url: &str) -> Result<()> {
        let output = self.output.clone();
        let compare = api
            .hint_content_type(
                run_compare(api, instance_url, &self, COMPARE_FLAGS_CLI).await,
                ConfluenceContentType::from_blog_flag(self.blog),
                &self.id,
                BLOG_FLAG_CLI,
            )
            .await?;
        // A compare is a document: `table` prints it as YAML.
        let yaml = to_yaml(&compare)?;
        print_listing(&compare, &output, || compare_listing(&compare, &yaml))
    }
}

/// A compare as a listing: `table` shows the whole document as `yaml`; `csv`
/// and `plain` show a row per changed section, and note on stderr what the rows
/// leave out.
fn compare_listing(compare: &CompareOutput, yaml: &str) -> Listing {
    let columns = ["PATH", "CHANGE", "HEADING", "SUMMARY", "CURSOR"];
    let rows = compare.sections.iter().map(|section| {
        vec![
            Cell::new(&section.path),
            Cell::new(change_label(section.change)),
            Cell::new(&section.heading),
            Cell::new(&section.summary),
            Cell::new(&section.cursor),
        ]
    });
    let listing = Listing::new(Table::new(columns).rows(rows)).text(format!("{yaml}\n"));
    let title = compare
        .title_change
        .as_ref()
        .map(|title| format!("Title changed from {:?} to {:?}.", title.from, title.to));
    let changes = compare.summary.total_changes;
    // A summary counts changes without listing sections, and the section
    // filters can leave none to list.
    let unlisted = (compare.sections.is_empty() && changes > 0 && !compare.truncated).then(|| {
        format!(
            "{changes} change(s) counted, but no section is listed: see --detail, \
             --filter-section and --min-change-chars."
        )
    });
    let truncated = compare
        .truncated
        .then(|| "The output stopped at --budget; raise it to list the rest.".to_string());
    listing
        .maybe_note(title)
        .maybe_note(unlisted)
        .maybe_note(truncated)
}

/// A change kind as the serialized forms name it.
fn change_label(change: ChangeKind) -> &'static str {
    match change {
        ChangeKind::Added => "added",
        ChangeKind::Removed => "removed",
        ChangeKind::Modified => "modified",
        ChangeKind::Unchanged => "unchanged",
        ChangeKind::Moved => "moved",
    }
}

impl JsonlSerialize for CompareOutput {
    fn write_jsonl(&self, out: &mut dyn std::io::Write) -> Result<()> {
        crate::cli::atlassian::format::write_scalar_jsonl(self, out)
    }
}

/// How a caller names the two versions a compare is given, for its errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VersionSelectors {
    /// The name of the older version's selector.
    pub from: &'static str,
    /// The name of the newer version's selector.
    pub to: &'static str,
}

/// The `compare run` flags.
pub const COMPARE_FLAGS_CLI: VersionSelectors = VersionSelectors {
    from: "--from",
    to: "--to",
};

/// Builds a [`CompareOutput`] for the given page or blog post and version
/// pair. Used by both the CLI and the MCP tool so the schema stays in lockstep;
/// its errors name the version selectors as `selectors` does.
pub async fn run_compare(
    api: &ConfluenceApi,
    instance_url: &str,
    cmd: &CompareCommand,
    selectors: VersionSelectors,
) -> Result<CompareOutput> {
    // An unknown or refused include fails before any request.
    let includes = parse_includes(&cmd.include)?;
    let content_type = ConfluenceContentType::from_blog_flag(cmd.blog);
    // The versions are listed first, and their bodies cannot be read on
    // Server/Data Center.
    api.require_bodies("Comparing Confluence versions")?;

    // 1. List versions (single fetch — feeds both `from` and `to` resolvers).
    //    The whole history is listed, so every selector reaches every
    //    version, however old.
    let (versions, _truncated) = api
        .list_versions_of(content_type, &cmd.id, None, 0)
        .await
        .with_context(|| format!("Failed to list {content_type} versions"))?;
    if versions.is_empty() {
        anyhow::bail!(
            "{} {} has no version history",
            content_type.capitalized(),
            cmd.id
        );
    }

    // 2. Resolve `to` first (with anchor = latest), then `from` relative to `to`.
    let latest = versions[0].number;
    let VersionSelectors { from, to } = selectors;
    let to_v = resolve_version(&cmd.to, &versions, latest, content_type)
        .with_context(|| format!("Failed to resolve {to} \"{}\"", cmd.to))?;
    let from_v = resolve_version(&cmd.from, &versions, to_v, content_type)
        .with_context(|| format!("Failed to resolve {from} \"{}\"", cmd.from))?;
    if from_v == to_v {
        anyhow::bail!(
            "{from} and {to} resolved to the same version ({from_v}); nothing to compare"
        );
    }

    // 3. Fetch each version. Both use `body-format=atlas_doc_format`.
    let (from_item, to_item) = tokio::try_join!(
        api.get_content_at_version(content_type, &cmd.id, from_v),
        api.get_content_at_version(content_type, &cmd.id, to_v),
    )?;

    // 4. Convert ADF JSON values to AdfDocument trees.
    let from_doc = adf_from_item_body(&from_item, "from")?;
    let to_doc = adf_from_item_body(&to_item, "to")?;

    // 5. Run structural diff.
    let opts = DiffOptions {
        ignore_whitespace: cmd.ignore_whitespace,
    };
    let diff = diff_documents(&from_doc, &to_doc, &opts);

    // 6. Build the render context.
    let from_v_meta = version_info_for(&versions, from_v);
    let to_v_meta = version_info_for(&versions, to_v);
    let url = page_url(instance_url, &to_item);

    let ctx = CompareContext {
        page_id: cmd.id.clone(),
        content_type,
        page_title: to_item.title.clone(),
        page_url: url,
        from_version: from_v_meta,
        to_version: to_v_meta,
        from_title: from_item.title,
        to_title: to_item.title,
        from_labels: Vec::new(),
        to_labels: Vec::new(),
        exact_whitespace: !cmd.ignore_whitespace,
    };

    // 7. Build filter and renderer arguments.
    let filter = Filter {
        sections: cmd.filter_sections.clone(),
        min_change_chars: cmd.min_change_chars,
        kinds: Vec::new(),
    };

    render(diff, &ctx, cmd.detail.into(), includes, &filter, cmd.budget)
}

fn version_info_for(versions: &[PageVersion], n: u32) -> VersionInfo {
    versions
        .iter()
        .find(|v| v.number == n)
        .map(|v| VersionInfo {
            number: v.number,
            created_at: v.created_at.clone(),
            author: v.author_id.clone(),
            message: v.message.clone(),
        })
        .unwrap_or(VersionInfo {
            number: n,
            ..VersionInfo::default()
        })
}

fn adf_from_item_body(
    item: &crate::atlassian::api::ContentItem,
    side: &str,
) -> Result<AdfDocument> {
    match &item.body_adf {
        Some(value) => serde_json::from_value(value.clone())
            .with_context(|| format!("Failed to parse ADF document for {side} version")),
        None => Ok(AdfDocument::default()),
    }
}

/// The web address of the compared page or blog post.
///
/// A blog post's own link carries its publication date, which the version
/// read does not return, so its address is the one Confluence redirects to
/// that link.
fn page_url(instance_url: &str, item: &crate::atlassian::api::ContentItem) -> Option<String> {
    if let ContentMetadata::Confluence {
        space_key,
        content_type,
        ..
    } = &item.metadata
    {
        match content_type {
            ConfluenceContentType::BlogPost => {
                return Some(format!(
                    "{instance_url}/wiki/pages/viewpage.action?pageId={}",
                    query_value(&item.id)
                ));
            }
            ConfluenceContentType::Page if !space_key.is_empty() => {
                return Some(format!(
                    "{instance_url}/wiki/spaces/{space_key}/pages/{}",
                    item.id
                ));
            }
            ConfluenceContentType::Page => {}
        }
    }
    None
}

fn parse_includes(spec: &str) -> Result<Includes> {
    let mut inc = Includes {
        body: false,
        title: false,
        labels: false,
        metadata: false,
    };
    for raw in spec.split(',') {
        match raw.trim().to_ascii_lowercase().as_str() {
            "body" => inc.body = true,
            "title" => inc.title = true,
            // Confluence keeps no history of a page's labels, so there is
            // nothing to compare.
            "labels" => {
                return Err(anyhow!(
                    "Labels cannot be compared: Confluence keeps no history of a page's labels"
                ))
            }
            "metadata" => inc.metadata = true,
            "" => {}
            other => return Err(anyhow!("Unknown include flag \"{other}\"")),
        }
    }
    Ok(inc)
}

impl CompareSectionCommand {
    /// Executes the section drill-in.
    pub async fn execute(self) -> Result<()> {
        let (client, _instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);
        let cur = Cursor::decode(&self.cursor).context("Invalid --cursor")?;
        let text = run_compare_section(&api, &cur, self.format.into()).await?;
        safe_println!("{text}");
        Ok(())
    }
}

/// Re-fetches the cursor's version pair, of the page or blog post the
/// cursor names, and renders a single section's diff in the requested format.
pub async fn run_compare_section(
    api: &ConfluenceApi,
    cur: &Cursor,
    format: SectionFormat,
) -> Result<String> {
    let (from_item, to_item) = tokio::try_join!(
        api.get_content_at_version(cur.content_type, &cur.page_id, cur.from_v),
        api.get_content_at_version(cur.content_type, &cur.page_id, cur.to_v),
    )?;
    let from_doc = adf_from_item_body(&from_item, "from")?;
    let to_doc = adf_from_item_body(&to_item, "to")?;
    let opts = DiffOptions {
        ignore_whitespace: !cur.exact_whitespace,
    };
    let diff = diff_documents(&from_doc, &to_doc, &opts);
    render_section(&diff, cur, format)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use crate::cli::atlassian::format::Columnar;
    use serde_json::json;

    async fn setup_api() -> (wiremock::MockServer, ConfluenceApi) {
        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        (server, api)
    }

    fn page_response(id: &str, title: &str, version: u32, body_text: &str) -> serde_json::Value {
        let adf = format!(
            r#"{{"version":1,"type":"doc","content":[{{"type":"heading","attrs":{{"level":2}},"content":[{{"type":"text","text":"Background"}}]}},{{"type":"paragraph","content":[{{"type":"text","text":"{body_text}"}}]}}]}}"#
        );
        json!({
            "id": id,
            "title": title,
            "status": "current",
            "spaceId": "98",
            "version": {"number": version},
            "body": {
                "atlas_doc_format": {"value": adf}
            }
        })
    }

    async fn mount_page(
        server: &wiremock::MockServer,
        id: &str,
        version: u32,
        title: &str,
        body: &str,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
            .and(wiremock::matchers::query_param(
                "version",
                version.to_string(),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(page_response(id, title, version, body)),
            )
            .mount(server)
            .await;
    }

    async fn mount_versions(server: &wiremock::MockServer, id: &str, results: serde_json::Value) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{id}/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({ "results": results })),
            )
            .mount(server)
            .await;
    }

    async fn mount_space(server: &wiremock::MockServer) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(server)
            .await;
    }

    fn cmd(id: &str) -> CompareCommand {
        CompareCommand {
            id: id.to_string(),
            blog: false,
            from: "previous".to_string(),
            to: "latest".to_string(),
            detail: DetailArg::Outline,
            include: "body,title,metadata".to_string(),
            ignore_whitespace: true,
            min_change_chars: 0,
            filter_sections: Vec::new(),
            budget: DEFAULT_OUTPUT_BUDGET,
            output: OutputFormat::Yaml,
        }
    }

    #[tokio::test]
    async fn compare_is_refused_on_server_dc_before_any_request() {
        let server = wiremock::MockServer::start().await;
        let client = crate::atlassian::client::AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Comparing Confluence versions is not supported"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn detail_arg_to_detail() {
        assert_eq!(Detail::from(DetailArg::Summary), Detail::Summary);
        assert_eq!(Detail::from(DetailArg::Outline), Detail::Outline);
        assert_eq!(Detail::from(DetailArg::Full), Detail::Full);
    }

    #[test]
    fn ignore_whitespace_is_on_by_default_and_can_be_turned_off() {
        let parse = |args: &[&str]| {
            let argv = std::iter::once(&"run").chain(args);
            CompareCommand::try_parse_from(argv).unwrap()
        };
        assert!(parse(&["12"]).ignore_whitespace);
        assert!(parse(&["--ignore-whitespace", "12"]).ignore_whitespace);
        assert!(parse(&["--ignore-whitespace=true", "12"]).ignore_whitespace);
        let off = parse(&["--ignore-whitespace=false", "12"]);
        assert!(!off.ignore_whitespace);
        assert_eq!(off.id, "12");
    }

    /// A drill-in compares whitespace as the run that made its cursor did.
    #[tokio::test]
    async fn run_compare_section_keeps_the_runs_whitespace_setting() {
        let (server, api) = setup_api().await;
        mount_versions(&server, "12", json!([{"number": 2}, {"number": 1}])).await;
        mount_page(&server, "12", 1, "T", "a b").await;
        mount_page(&server, "12", 2, "T", "a  b").await;
        mount_space(&server).await;

        for (ignore_whitespace, change) in [(true, "unchanged"), (false, "modified")] {
            let mut command = cmd("12");
            command.ignore_whitespace = ignore_whitespace;
            let out = run_compare(&api, &server.uri(), &command, COMPARE_FLAGS_CLI)
                .await
                .unwrap();
            assert_eq!(
                out.summary.by_kind.sections_modified,
                u32::from(!ignore_whitespace)
            );
            let cursor = Cursor::decode(&out.sections[0].cursor).unwrap();
            let text = run_compare_section(&api, &cursor, SectionFormat::Unified)
                .await
                .unwrap();
            assert!(text.contains(change), "{text}");
        }
    }

    /// Issue #88: only the newest 200 versions were listed, so older ones
    /// could not be selected.
    #[tokio::test]
    async fn selectors_reach_versions_older_than_the_newest_200() {
        let (server, api) = setup_api().await;
        let versions = |numbers: std::ops::RangeInclusive<u32>| {
            json!(numbers
                .rev()
                .map(|n| json!({"number": n}))
                .collect::<Vec<_>>())
        };
        for (cursor, numbers, next) in [
            (None, 106..=205, Some("c1")),
            (Some("c1"), 6..=105, Some("c2")),
            (Some("c2"), 1..=5, None),
        ] {
            let mut body = json!({ "results": versions(numbers) });
            if let Some(next) = next {
                body["_links"] = json!({
                    "next": format!("/wiki/api/v2/pages/12/versions?cursor={next}&limit=100")
                });
            }
            let mut mock = wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"));
            mock = match cursor {
                Some(cursor) => mock.and(wiremock::matchers::query_param("cursor", cursor)),
                None => mock.and(wiremock::matchers::query_param_is_missing("cursor")),
            };
            mock.respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
                .expect(1)
                .mount(&server)
                .await;
        }
        mount_page(&server, "12", 1, "T", "old").await;
        mount_page(&server, "12", 205, "T", "new").await;
        mount_space(&server).await;

        let mut command = cmd("12");
        command.from = "1".to_string();
        let out = run_compare(&api, &server.uri(), &command, COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        let versions = out.versions.unwrap();
        assert_eq!(versions.from.number, 1);
        assert_eq!(versions.to.number, 205);
    }

    #[test]
    fn parse_includes_default_set() {
        let inc = parse_includes("body,title,metadata").unwrap();
        assert!(inc.body && inc.title && inc.metadata);
        assert!(!inc.labels);
    }

    #[test]
    fn parse_includes_refuses_labels() {
        // Issue #88: the label lists were always empty.
        let err = parse_includes("body,labels").unwrap_err();
        assert!(err.to_string().contains("no history"), "{err}");
    }

    #[test]
    fn parse_includes_unknown_value_errors() {
        let err = parse_includes("body,attachments").unwrap_err();
        assert!(err.to_string().contains("Unknown include flag"));
    }

    #[test]
    fn parse_includes_handles_whitespace_and_empty_segments() {
        let inc = parse_includes("body, , title").unwrap();
        assert!(inc.body && inc.title);
    }

    #[tokio::test]
    async fn run_compare_outline_against_mock() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "alice", "message": "v2", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "bob", "message": "v1", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "Page v1", "version 12").await;
        mount_page(&server, "12", 2, "Page v2", "version 14").await;
        mount_space(&server).await;

        let out = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        assert_eq!(out.page.id, "12");
        assert_eq!(out.page.title, "Page v2");
        assert_eq!(
            out.versions.as_ref().expect("versions present").from.number,
            1
        );
        assert_eq!(
            out.versions.as_ref().expect("versions present").to.number,
            2
        );
        // Background section was modified (12 → 14).
        assert!(out.summary.by_kind.sections_modified >= 1);
        let bg = out
            .sections
            .iter()
            .find(|s| s.path == "/h2#background")
            .expect("background section");
        assert!(!bg.cursor.is_empty());
    }

    #[tokio::test]
    async fn run_compare_same_version_errors() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 5, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        let mut c = cmd("12");
        c.from = "5".to_string();
        c.to = "latest".to_string();
        let err = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("same version"));
    }

    #[tokio::test]
    async fn run_compare_no_versions_errors() {
        let (server, api) = setup_api().await;
        mount_versions(&server, "12", json!([])).await;
        let err = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no version history"));
    }

    #[tokio::test]
    async fn run_compare_section_round_trip() {
        let (server, api) = setup_api().await;
        mount_page(&server, "12", 1, "T", "version 12").await;
        mount_page(&server, "12", 2, "T", "version 14").await;
        mount_space(&server).await;

        let cur = Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        };
        let text = run_compare_section(&api, &cur, SectionFormat::Unified)
            .await
            .unwrap();
        assert!(text.contains("/h2#background"));
        assert!(text.contains("version 12"));
        assert!(text.contains("version 14"));
    }

    #[tokio::test]
    async fn run_compare_full_includes_diff_payload() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "version 12").await;
        mount_page(&server, "12", 2, "T", "version 14").await;
        mount_space(&server).await;

        let mut c = cmd("12");
        c.detail = DetailArg::Full;
        let out = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        let bg = out
            .sections
            .iter()
            .find(|s| s.path == "/h2#background")
            .expect("background section");
        assert!(!bg.diff.is_empty(), "full mode should embed diff payload");
    }

    /// Mounts version `version` of page 12, titled `title`, whose body is `adf`.
    async fn mount_adf(
        server: &wiremock::MockServer,
        version: u32,
        title: &str,
        adf: &serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
            .and(wiremock::matchers::query_param(
                "version",
                version.to_string(),
            ))
            .and(wiremock::matchers::query_param(
                "body-format",
                "atlas_doc_format",
            ))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "id": "12",
                "title": title,
                "status": "current",
                "spaceId": "98",
                "version": {"number": version},
                "body": {"atlas_doc_format": {"value": adf.to_string()}}
            })))
            .expect(1..)
            .mount(server)
            .await;
    }

    /// Page 12 at a stored version 1 and a current version 2, whose bodies
    /// differ in one paragraph and in the attributes Confluence adds to a
    /// stored version's.
    async fn mount_stored_and_current(server: &wiremock::MockServer) {
        use crate::test_support::{current_version_adf, stored_version_adf};
        mount_versions(server, "12", json!([{"number": 2}, {"number": 1}])).await;
        mount_adf(server, 1, "Old title", &stored_version_adf("Some text.")).await;
        mount_adf(
            server,
            2,
            "New title",
            &current_version_adf("Some revised text."),
        )
        .await;
        mount_space(server).await;
    }

    /// Issue rust-works/jiraiya#491: the attributes Confluence adds to a stored version's body
    /// are not reported as formatting changes, here or in a drill-in.
    #[tokio::test]
    async fn run_compare_reports_only_the_edit_since_a_stored_version() {
        let (server, api) = setup_api().await;
        mount_stored_and_current(&server).await;

        let mut c = cmd("12");
        c.detail = DetailArg::Full;
        let out = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        let by_kind = &out.summary.by_kind;
        assert_eq!(by_kind.blocks_reformatted, 0);
        assert_eq!(by_kind.paragraphs_modified, 1);
        assert_eq!(by_kind.sections_modified, 1);
        assert_eq!(out.summary.total_changes, 2);
        let yaml = to_yaml(&out).unwrap();
        assert!(!yaml.contains("__"), "{yaml}");
        assert!(!yaml.contains("formatting"), "{yaml}");

        let overview = out
            .sections
            .iter()
            .find(|s| s.path == "/h1#overview")
            .unwrap();
        let cursor = Cursor::decode(&overview.cursor).unwrap();
        let text = run_compare_section(&api, &cursor, SectionFormat::Unified)
            .await
            .unwrap();
        assert!(text.contains("unchanged"), "{text}");
        assert!(!text.contains("__"), "{text}");
    }

    /// Issue rust-works/jiraiya#491: comparing the title alone does not count the body's changes.
    #[tokio::test]
    async fn run_compare_of_the_title_alone_counts_no_body_changes() {
        let (server, api) = setup_api().await;
        mount_stored_and_current(&server).await;

        for detail in [DetailArg::Summary, DetailArg::Outline, DetailArg::Full] {
            let mut c = cmd("12");
            c.detail = detail;
            c.include = "title".to_string();
            let out = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
                .await
                .unwrap();
            let yaml = to_yaml(&out).unwrap();
            assert_eq!(out.summary.total_changes, 0, "{yaml}");
            assert_eq!(out.summary.by_kind.paragraphs_modified, 0, "{yaml}");
            assert_eq!(out.summary.net.chars_added, 0, "{yaml}");
            assert!(out.sections.is_empty(), "{yaml}");
            assert!(out.versions.is_none(), "{yaml}");
            let title = out.title_change.expect("title change");
            assert_eq!(
                (title.from.as_str(), title.to.as_str()),
                ("Old title", "New title")
            );
        }

        let out = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        assert_eq!(out.summary.total_changes, 2);
        assert!(out.title_change.is_some());
    }

    #[tokio::test]
    async fn run_compare_summary_omits_sections() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "v1").await;
        mount_page(&server, "12", 2, "T", "v2").await;
        mount_space(&server).await;

        let mut c = cmd("12");
        c.detail = DetailArg::Summary;
        let out = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        assert!(out.sections.is_empty());
        assert!(out.summary.total_changes >= 1);
    }

    // ── SectionFormatArg::From ────────────────────────────────────

    #[test]
    fn section_format_arg_to_section_format() {
        assert_eq!(
            SectionFormat::from(SectionFormatArg::Unified),
            SectionFormat::Unified
        );
        assert_eq!(
            SectionFormat::from(SectionFormatArg::SideBySide),
            SectionFormat::SideBySide
        );
        assert_eq!(
            SectionFormat::from(SectionFormatArg::MarkdownInline),
            SectionFormat::MarkdownInline
        );
    }

    // ── parse_includes: empty / unknown ───────────────────────────

    #[test]
    fn parse_includes_empty_returns_all_disabled() {
        let inc = parse_includes("").unwrap();
        assert!(!inc.body && !inc.title && !inc.labels && !inc.metadata);
    }

    #[test]
    fn parse_includes_all_three_flags() {
        let inc = parse_includes("body,title,metadata").unwrap();
        assert!(inc.body && inc.title && inc.metadata && !inc.labels);
    }

    // ── version_info_for: hit and miss ────────────────────────────

    #[test]
    fn version_info_for_hit_returns_full_metadata() {
        let versions = vec![PageVersion {
            number: 4,
            created_at: "2026-05-08T10:00:00Z".to_string(),
            author_id: "alice".to_string(),
            message: "v4".to_string(),
            minor_edit: false,
        }];
        let info = version_info_for(&versions, 4);
        assert_eq!(info.number, 4);
        assert_eq!(info.author, "alice");
        assert_eq!(info.message, "v4");
    }

    #[test]
    fn version_info_for_miss_returns_default_with_number() {
        let info = version_info_for(&[], 99);
        assert_eq!(info.number, 99);
        assert!(info.created_at.is_empty());
        assert!(info.author.is_empty());
    }

    // ── page_url ──────────────────────────────────────────────────

    #[test]
    fn page_url_built_when_space_key_present() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "12".to_string(),
            title: "T".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: None,
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        };
        assert_eq!(
            page_url("https://x.atlassian.net", &item).as_deref(),
            Some("https://x.atlassian.net/wiki/spaces/ENG/pages/12")
        );
    }

    #[test]
    fn page_url_none_when_space_key_empty() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "12".to_string(),
            title: "T".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                space_key: String::new(),
                status: None,
                version: None,
                parent_id: None,
                live_doc: false,
            },
        };
        assert!(page_url("https://x.atlassian.net", &item).is_none());
    }

    #[test]
    fn page_url_none_when_jira_metadata() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "PROJ-1".to_string(),
            title: "T".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Jira {
                status: Some("Open".to_string()),
                issue_type: Some("Bug".to_string()),
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: Vec::new(),
                parent: None,
            },
        };
        assert!(page_url("https://x.atlassian.net", &item).is_none());
    }

    #[test]
    fn page_url_of_a_blog_post_is_the_link_confluence_redirects_to_its_date() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "777".to_string(),
            title: "T".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: ConfluenceContentType::BlogPost,
                space_key: "ENG".to_string(),
                status: None,
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        };
        assert_eq!(
            page_url("https://x.atlassian.net", &item).as_deref(),
            Some("https://x.atlassian.net/wiki/pages/viewpage.action?pageId=777")
        );
    }

    // ── blog posts ────────────────────────────────────────────────

    /// Mounts version `version` of blog post `id`.
    async fn mount_blog_post(server: &wiremock::MockServer, id: &str, version: u32, body: &str) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/blogposts/{id}"
            )))
            .and(wiremock::matchers::query_param(
                "version",
                version.to_string(),
            ))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(page_response(
                    id,
                    "Release notes",
                    version,
                    body,
                )),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// Mounts the version listing of blog post `id`.
    async fn mount_blog_versions(
        server: &wiremock::MockServer,
        id: &str,
        results: serde_json::Value,
    ) {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/blogposts/{id}/versions"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(json!({ "results": results })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    /// The paths of the requests `server` received.
    async fn request_paths(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|r| r.url.path().to_string())
            .collect()
    }

    #[tokio::test]
    async fn run_compare_of_a_blog_post_reads_the_blogposts_collection() {
        let (server, api) = setup_api().await;
        mount_blog_versions(
            &server,
            "777",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_blog_post(&server, "777", 1, "version 12").await;
        mount_blog_post(&server, "777", 2, "version 14").await;
        mount_space(&server).await;

        let mut blog = cmd("777");
        blog.blog = true;
        let out = run_compare(&api, &server.uri(), &blog, COMPARE_FLAGS_CLI)
            .await
            .unwrap();

        assert_eq!(out.page.content_type, ConfluenceContentType::BlogPost);
        assert_eq!(
            out.page.url.as_deref(),
            Some(format!("{}/wiki/pages/viewpage.action?pageId=777", server.uri()).as_str())
        );
        let yaml = to_yaml(&out).unwrap();
        assert!(yaml.contains("content_type: blogpost"), "{yaml}");
        // The drill-in cursor sends `compare section` to the blog post too.
        let section = out
            .sections
            .iter()
            .find(|s| s.path == "/h2#background")
            .expect("background section");
        let cursor = Cursor::decode(&section.cursor).unwrap();
        assert_eq!(cursor.content_type, ConfluenceContentType::BlogPost);
        let paths = request_paths(&server).await;
        assert!(!paths.iter().any(|p| p.contains("/pages/")), "{paths:?}");
    }

    #[tokio::test]
    async fn run_compare_of_a_page_leaves_the_content_type_out() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "version 12").await;
        mount_page(&server, "12", 2, "T", "version 14").await;
        mount_space(&server).await;

        let out = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap();
        let yaml = to_yaml(&out).unwrap();
        assert!(!yaml.contains("content_type"), "{yaml}");
        let section = out.sections.first().expect("a section");
        let decoded = base64::Engine::decode(
            &base64::engine::general_purpose::URL_SAFE_NO_PAD,
            &section.cursor,
        )
        .unwrap();
        let raw = String::from_utf8(decoded).unwrap();
        assert!(!raw.contains("content_type"), "{raw}");
    }

    #[tokio::test]
    async fn run_compare_of_a_blog_post_without_versions_names_the_blog_post() {
        let (server, api) = setup_api().await;
        mount_blog_versions(&server, "777", json!([])).await;
        let mut blog = cmd("777");
        blog.blog = true;
        let err = run_compare(&api, &server.uri(), &blog, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Blog post 777 has no version history");
    }

    #[tokio::test]
    async fn run_compare_of_a_blog_post_names_it_when_its_versions_cannot_be_listed() {
        let (server, api) = setup_api().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(
                "/wiki/api/v2/blogposts/777/versions",
            ))
            .respond_with(wiremock::ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let mut blog = cmd("777");
        blog.blog = true;
        let err = run_compare(&api, &server.uri(), &blog, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "Failed to list blog post versions");
    }

    #[tokio::test]
    async fn run_compare_section_with_a_blog_cursor_reads_the_blog_post() {
        let (server, api) = setup_api().await;
        mount_blog_post(&server, "777", 1, "version 12").await;
        mount_blog_post(&server, "777", 2, "version 14").await;
        mount_space(&server).await;

        let cur = Cursor {
            page_id: "777".to_string(),
            content_type: ConfluenceContentType::BlogPost,
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
        };
        let text = run_compare_section(&api, &cur, SectionFormat::Unified)
            .await
            .unwrap();
        assert!(text.contains("version 14"), "{text}");
        let paths = request_paths(&server).await;
        assert!(!paths.iter().any(|p| p.contains("/pages/")), "{paths:?}");
    }

    #[test]
    fn compare_run_parses_the_blog_flag() {
        let cmd = CompareCommand::try_parse_from(["run", "777", "--blog"]).unwrap();
        assert!(cmd.blog);
        let cmd = CompareCommand::try_parse_from(["run", "12"]).unwrap();
        assert!(!cmd.blog);
    }

    // ── run_compare error: failed list_versions ───────────────────

    #[tokio::test]
    async fn run_compare_propagates_list_versions_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("Not Found"))
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap();
        let api = ConfluenceApi::new(client);
        let err = run_compare(&api, &server.uri(), &cmd("12"), COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        // The error from list_page_versions is wrapped in a context.
        assert!(
            err.to_string().contains("Failed to list page versions"),
            "got: {err}"
        );
    }

    // ── run_compare error: bad include ────────────────────────────

    #[tokio::test]
    async fn run_compare_propagates_bad_include() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "v1").await;
        mount_page(&server, "12", 2, "T", "v2").await;
        mount_space(&server).await;
        let mut c = cmd("12");
        c.include = "body,bogus".to_string();
        let err = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Unknown include flag"));
    }

    // ── run_compare error: bad to ─────────────────────────────────

    #[tokio::test]
    async fn run_compare_propagates_bad_to() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        let mut c = cmd("12");
        c.to = "garbage".to_string();
        let err = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to resolve --to"));
    }

    // ── run_compare errors: each caller's names for the versions ──

    #[tokio::test]
    async fn run_compare_errors_name_the_versions_as_the_caller_does() {
        for (selectors, from, to) in [
            (COMPARE_FLAGS_CLI, "--from", "--to"),
            (
                VersionSelectors {
                    from: "`from`",
                    to: "`to`",
                },
                "`from`",
                "`to`",
            ),
        ] {
            // One version: "previous" has nothing before it.
            let (server, api) = setup_api().await;
            mount_versions(
                &server,
                "12",
                json!([
                    {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
                ]),
            )
            .await;
            let err = run_compare(&api, &server.uri(), &cmd("12"), selectors)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Failed to resolve {from} \"previous\"")
            );

            let mut c = cmd("12");
            c.to = "garbage".to_string();
            let err = run_compare(&api, &server.uri(), &c, selectors)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Failed to resolve {to} \"garbage\"")
            );

            let mut c = cmd("12");
            c.from = "1".to_string();
            let err = run_compare(&api, &server.uri(), &c, selectors)
                .await
                .unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("{from} and {to} resolved to the same version (1); nothing to compare")
            );
        }
    }

    // ── run_compare error: a version not in the history ───────────

    #[tokio::test]
    async fn run_compare_names_the_content_type_of_a_missing_version() {
        for (blog, collection, history) in [
            (false, "pages", "page history"),
            (true, "blogposts", "blog post history"),
        ] {
            let (server, api) = setup_api().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(format!(
                    "/wiki/api/v2/{collection}/12/versions"
                )))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                    "results": [
                        {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                        {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
                    ]
                })))
                .mount(&server)
                .await;
            let mut c = cmd("12");
            c.blog = blog;
            c.from = "99".to_string();
            let err = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
                .await
                .unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!("Failed to resolve --from \"99\": Version 99 not found in {history}")
            );
        }
    }

    // ── run_compare error: bad from ───────────────────────────────

    #[tokio::test]
    async fn run_compare_propagates_bad_from() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        let mut c = cmd("12");
        c.from = "garbage".to_string();
        let err = run_compare(&api, &server.uri(), &c, COMPARE_FLAGS_CLI)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("Failed to resolve --from"));
    }

    // ── adf_from_item_body: missing body returns default ─────────

    #[test]
    fn adf_from_item_body_missing_body_returns_default() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "12".to_string(),
            title: "T".to_string(),
            body_adf: None,
            metadata: ContentMetadata::Confluence {
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: None,
                version: None,
                parent_id: None,
                live_doc: false,
            },
        };
        let doc = adf_from_item_body(&item, "test").unwrap();
        assert_eq!(doc.content.len(), 0);
    }

    #[test]
    fn adf_from_item_body_invalid_json_errors() {
        use crate::atlassian::api::{ContentItem, ContentMetadata};
        let item = ContentItem {
            id: "12".to_string(),
            title: "T".to_string(),
            // Wrong shape — missing required fields.
            body_adf: Some(json!({"unexpected": "shape"})),
            metadata: ContentMetadata::Confluence {
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: None,
                version: None,
                parent_id: None,
                live_doc: false,
            },
        };
        let err = adf_from_item_body(&item, "from").unwrap_err();
        assert!(err.to_string().contains("from"));
    }

    // ── run_compare_section returns rendered text ─────────────────

    #[tokio::test]
    async fn run_compare_section_unified_via_helper() {
        let (server, api) = setup_api().await;
        mount_page(&server, "12", 1, "T", "v1").await;
        mount_page(&server, "12", 2, "T", "v2").await;
        mount_space(&server).await;
        let cur = Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        };
        let text = run_compare_section(&api, &cur, SectionFormat::Unified)
            .await
            .unwrap();
        assert!(text.contains("/h2#background"));
    }

    // ── execute paths via env-based create_client ─────────────────

    /// Sets Atlassian credentials, runs a closure that may call
    /// `create_client()`, then unsets credentials. Tests serialize on the one
    /// canonical env mutex (issue #950) because env vars are process-global —
    /// an independent lock would not exclude the other Atlassian credential
    /// tests.
    fn env_lock() -> std::sync::MutexGuard<'static, ()> {
        crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_command_execute_dispatches_with_creds() {
        let _lock = env_lock();
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cmd = CompareCommand {
            id: "12".to_string(),
            blog: false,
            from: "previous".to_string(),
            to: "latest".to_string(),
            detail: DetailArg::Outline,
            include: "body,title,metadata".to_string(),
            ignore_whitespace: true,
            min_change_chars: 0,
            filter_sections: Vec::new(),
            budget: DEFAULT_OUTPUT_BUDGET,
            output: OutputFormat::Yaml,
        };
        // Allow this to fail (no real server); we only care that the dispatch
        // line runs and exercise create_client + the run path.
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_section_command_execute_dispatches_with_creds() {
        let _lock = env_lock();
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cur = Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        };
        let cmd = CompareSectionCommand {
            cursor: cur.encode().unwrap(),
            format: SectionFormatArg::Unified,
        };
        let _ = cmd.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_section_command_execute_happy_path_via_mock() {
        // Pointing ATLASSIAN_INSTANCE_URL at a real (mock) server lets the
        // happy-path body of `CompareSectionCommand::execute` run all the way
        // through `println!` + `Ok(())` — exercises the success branch that
        // the dispatch-only test cannot reach.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        // Both versions for the cursor.
        let mount_page = |version: u32, body: &'static str| {
            let s = &server;
            async move {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
                    .and(wiremock::matchers::query_param(
                        "version",
                        version.to_string(),
                    ))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "id": "12",
                        "title": "T",
                        "status": "current",
                        "spaceId": "98",
                        "version": {"number": version},
                        "body": {"atlas_doc_format": {"value": body}}
                    })))
                    .mount(s)
                    .await;
            }
        };
        mount_page(
            1,
            r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Background"}]},{"type":"paragraph","content":[{"type":"text","text":"v1"}]}]}"#,
        )
        .await;
        mount_page(
            2,
            r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"Background"}]},{"type":"paragraph","content":[{"type":"text","text":"v2"}]}]}"#,
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;

        std::env::set_var("ATLASSIAN_INSTANCE_URL", server.uri());
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cur = Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        };
        let cmd = CompareSectionCommand {
            cursor: cur.encode().unwrap(),
            format: SectionFormatArg::Unified,
        };
        cmd.execute().await.unwrap();

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_command_execute_happy_path_via_mock() {
        // Drives `CompareCommand::execute` all the way through to the
        // YAML-print branch using a real wiremock server.
        let _lock = env_lock();
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/12/versions"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "results": [
                    {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                    {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
                ]
            })))
            .mount(&server)
            .await;
        let mount_page = |version: u32, body: &'static str| {
            let s = &server;
            async move {
                wiremock::Mock::given(wiremock::matchers::method("GET"))
                    .and(wiremock::matchers::path("/wiki/api/v2/pages/12"))
                    .and(wiremock::matchers::query_param(
                        "version",
                        version.to_string(),
                    ))
                    .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                        "id": "12",
                        "title": "T",
                        "status": "current",
                        "spaceId": "98",
                        "version": {"number": version},
                        "body": {"atlas_doc_format": {"value": body}}
                    })))
                    .mount(s)
                    .await;
            }
        };
        mount_page(
            1,
            r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"H"}]},{"type":"paragraph","content":[{"type":"text","text":"v1"}]}]}"#,
        )
        .await;
        mount_page(
            2,
            r#"{"version":1,"type":"doc","content":[{"type":"heading","attrs":{"level":2},"content":[{"type":"text","text":"H"}]},{"type":"paragraph","content":[{"type":"text","text":"v2"}]}]}"#,
        )
        .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/98"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;

        std::env::set_var("ATLASSIAN_INSTANCE_URL", server.uri());
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cmd = CompareCommand {
            id: "12".to_string(),
            blog: false,
            from: "previous".to_string(),
            to: "latest".to_string(),
            detail: DetailArg::Outline,
            include: "body,title,metadata".to_string(),
            ignore_whitespace: true,
            min_change_chars: 0,
            filter_sections: Vec::new(),
            budget: DEFAULT_OUTPUT_BUDGET,
            output: OutputFormat::Yaml,
        };
        cmd.execute().await.unwrap();

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_section_command_execute_invalid_cursor_errors() {
        let _lock = env_lock();
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cmd = CompareSectionCommand {
            cursor: "!!!not-a-cursor".to_string(),
            format: SectionFormatArg::Unified,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("Invalid --cursor"));

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_command_group_execute_dispatches_run() {
        let _lock = env_lock();
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let group = CompareCommandGroup {
            command: CompareSubcommands::Run(CompareCommand {
                id: "12".to_string(),
                blog: false,
                from: "previous".to_string(),
                to: "latest".to_string(),
                detail: DetailArg::Outline,
                include: "body".to_string(),
                ignore_whitespace: true,
                min_change_chars: 0,
                filter_sections: Vec::new(),
                budget: DEFAULT_OUTPUT_BUDGET,
                output: OutputFormat::Yaml,
            }),
        };
        let _ = group.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn compare_command_group_execute_dispatches_section() {
        let _lock = env_lock();
        std::env::set_var("ATLASSIAN_INSTANCE_URL", "http://127.0.0.1:1");
        std::env::set_var("ATLASSIAN_EMAIL", "u@t.com");
        crate::test_support::redirect_home();
        std::env::set_var("ATLASSIAN_API_TOKEN", "fake");

        let cur = Cursor {
            page_id: "12".to_string(),
            from_v: 1,
            to_v: 2,
            section_path: "/h2#background".to_string(),
            exact_whitespace: false,
            content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
        };
        let group = CompareCommandGroup {
            command: CompareSubcommands::Section(CompareSectionCommand {
                cursor: cur.encode().unwrap(),
                format: SectionFormatArg::Unified,
            }),
        };
        let _ = group.execute().await;

        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        crate::test_support::restore_home();
        std::env::remove_var("ATLASSIAN_API_TOKEN");
    }

    // ── CompareCommand::run prints YAML on default output ─────────

    #[tokio::test]
    async fn compare_command_run_prints_yaml_for_default_output() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "v1").await;
        mount_page(&server, "12", 2, "T", "v2").await;
        mount_space(&server).await;

        let mut c = cmd("12");
        // `table` prints the document as YAML.
        c.output = OutputFormat::Table;
        c.run(&api, &server.uri()).await.unwrap();
    }

    #[tokio::test]
    async fn compare_listing_shows_a_row_per_changed_section() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "Before", "v1").await;
        mount_page(&server, "12", 2, "After", "v2").await;
        mount_space(&server).await;
        let compared = |detail: DetailArg, budget: usize| {
            let mut c = cmd("12");
            c.detail = detail;
            c.budget = budget;
            let (api, uri) = (&api, server.uri());
            async move { run_compare(api, &uri, &c, COMPARE_FLAGS_CLI).await.unwrap() }
        };

        let outline = compared(DetailArg::Outline, DEFAULT_OUTPUT_BUDGET).await;
        let listing = compare_listing(&outline, "the: document\n");
        assert_eq!(listing.table_view(), "the: document\n\n");
        let (csv, notes) = listing.rendered(Columnar::Csv);
        let section = &outline.sections[0];
        assert!(
            csv.starts_with("PATH,CHANGE,HEADING,SUMMARY,CURSOR\r\n"),
            "{csv}"
        );
        assert!(csv.contains(",modified,"), "{csv}");
        assert!(csv.ends_with(&format!(",{}\r\n", section.cursor)), "{csv}");
        assert_eq!(notes, "Title changed from \"Before\" to \"After\".\n");

        // A summary counts the sections without listing them.
        let summary = compared(DetailArg::Summary, DEFAULT_OUTPUT_BUDGET).await;
        let (rows, notes) = compare_listing(&summary, "").rendered(Columnar::Plain);
        assert_eq!(rows, "");
        assert!(
            notes.contains("change(s) counted, but no section is listed: see --detail"),
            "{notes}"
        );

        let cut = compared(DetailArg::Full, 1).await;
        assert!(cut.truncated);
        let (_, notes) = compare_listing(&cut, "").rendered(Columnar::Plain);
        assert!(notes.contains("stopped at --budget"), "{notes}");
        assert!(!notes.contains("no section is listed"), "{notes}");
    }

    #[test]
    fn change_labels_are_the_serialized_names() {
        for change in [
            ChangeKind::Added,
            ChangeKind::Removed,
            ChangeKind::Modified,
            ChangeKind::Unchanged,
            ChangeKind::Moved,
        ] {
            assert_eq!(
                serde_json::to_value(change).unwrap(),
                json!(change_label(change))
            );
        }
    }

    #[tokio::test]
    async fn compare_command_run_yaml_explicit_output() {
        let (server, api) = setup_api().await;
        mount_versions(
            &server,
            "12",
            json!([
                {"number": 2, "createdAt": "2026-05-08T10:00:00Z", "authorId": "a", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-07T10:00:00Z", "authorId": "b", "message": "", "minorEdit": false},
            ]),
        )
        .await;
        mount_page(&server, "12", 1, "T", "v1").await;
        mount_page(&server, "12", 2, "T", "v2").await;
        mount_space(&server).await;

        let c = cmd("12");
        c.run(&api, &server.uri()).await.unwrap();
    }

    // ── JsonlSerialize for CompareOutput ──────────────────────────

    #[test]
    fn compare_output_jsonl_emits_single_line() {
        use crate::atlassian::diff_format::{
            ByKind, CompareOutput, NetCounts, PageHeader, SummaryBlock,
        };
        let out = CompareOutput {
            page: PageHeader {
                id: "1".to_string(),
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                title: "T".to_string(),
                url: None,
            },
            versions: None,
            summary: SummaryBlock {
                total_changes: 0,
                by_kind: ByKind::default(),
                net: NetCounts::default(),
            },
            title_change: None,
            labels: None,
            sections: Vec::new(),
            truncated: false,
            continuation: None,
        };
        let mut buf: Vec<u8> = Vec::new();
        out.write_jsonl(&mut buf).unwrap();
        let s = String::from_utf8(buf).unwrap();
        assert_eq!(s.lines().count(), 1);
        assert!(s.contains("\"id\":\"1\""));
    }

    #[tokio::test]
    async fn run_of_the_other_content_types_id_says_how_to_read_it() {
        use crate::test_support::{
            assert_other_type_probed, mount_read_as_the_other_type, other_type_hint,
        };
        for blog in [false, true] {
            let asked = ConfluenceContentType::from_blog_flag(blog);
            let (server, api) = setup_api().await;
            mount_read_as_the_other_type(&server, "777", asked).await;
            let command = CompareCommand { blog, ..cmd("777") };
            let err = command.run(&api, &server.uri()).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                other_type_hint(
                    "777",
                    asked,
                    crate::atlassian::confluence_api::BLOG_FLAG_CLI
                )
            );
            assert_other_type_probed(&server, "777", asked).await;
        }
    }
}
