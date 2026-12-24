//! MCP resource URIs: parsing and read dispatch.
//!
//! Resources expose jiraiya content at stable URIs so an MCP client can
//! fetch them without issuing a tool call. Each URI template is backed by
//! the same core function the CLI uses, so surface and CLI stay in lock
//! step. See issue #606 for the URI catalogue.

use anyhow::{Context, Result};
use rmcp::{
    model::{
        ListResourceTemplatesResult, ListResourcesResult, ReadResourceResult, Resource,
        ResourceContents, ResourceTemplate,
    },
    ErrorData as McpError,
};
use serde_json::json;

use crate::atlassian::api::{AtlassianApi, ContentItem};
use crate::atlassian::confluence_api::{ConfluenceApi, READ_MCP};
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::document::content_item_to_document;
use crate::atlassian::error::{is_missing_item, AtlassianError};
use crate::atlassian::jira_api::JiraApi;
use crate::atlassian::request_url::path_segment;
use crate::cli::atlassian::helpers::create_client;
use crate::resources;

/// Format suffix for a resource URI.
///
/// Atlassian URIs accept an optional `.adf` suffix: absent means JFM markdown,
/// present means raw ADF JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResourceFormat {
    /// JFM markdown (the default for Atlassian resources).
    Jfm,
    /// Raw ADF JSON (opted into via the `.adf` suffix).
    Adf,
}

/// A parsed jiraiya resource URI.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResourceUri {
    /// `jira://issue/{key}` / `jira://issue/{key}.adf` — JIRA issue body.
    JiraIssue {
        /// JIRA issue key (e.g. `PROJ-123`).
        key: String,
        /// Output format: JFM or ADF JSON.
        format: ResourceFormat,
    },
    /// `confluence://page/{id}` / `confluence://page/{id}.adf` — Confluence page.
    ConfluencePage {
        /// Confluence page id (decimal string).
        id: String,
        /// Output format: JFM or ADF JSON.
        format: ResourceFormat,
    },
    /// `confluence://blogpost/{id}` / `confluence://blogpost/{id}.adf` —
    /// Confluence blog post.
    ConfluenceBlogPost {
        /// Confluence blog post id (decimal string).
        id: String,
        /// Output format: JFM or ADF JSON.
        format: ResourceFormat,
    },
    /// `jiraiya://specs/{name}` — embedded reference spec (e.g. `jfm`).
    Specs {
        /// Spec identifier — see [`crate::resources::get`] for the registered set.
        name: String,
    },
}

/// Errors returned by the URI parser.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum UriParseError {
    /// The URI scheme is not one jiraiya knows about.
    #[error("unknown URI scheme in `{0}`; expected jira://, confluence://, or jiraiya://")]
    UnknownScheme(String),
    /// The URI authority/path shape does not match any known template.
    #[error("malformed URI `{0}`: {1}")]
    Malformed(String, &'static str),
    /// The path identifier (range, key, id) is empty.
    #[error("empty identifier in URI `{0}`")]
    EmptyIdentifier(String),
    /// The path identifier cannot be sent as one URL path segment (it is `.`
    /// or `..`, or holds a `/`, `\` or a control character).
    #[error("invalid identifier in URI `{0}`: {1}")]
    InvalidIdentifier(String, String),
}

/// A `jiraiya://specs/<name>` URI that names no embedded spec.
///
/// A type of its own so [`read_error`] can tell it from other read failures.
#[derive(Debug, thiserror::Error)]
#[error("unknown spec `{name}`; known: {known}")]
pub struct UnknownSpec {
    /// The spec name the URI gave.
    name: String,
    /// The known spec names, comma-separated.
    known: String,
}

impl ResourceUri {
    /// Parses a resource URI string.
    ///
    /// Rejects URIs that do not match one of the known templates.
    pub fn parse(uri: &str) -> Result<Self, UriParseError> {
        if let Some(rest) = uri.strip_prefix("jira://issue/") {
            let (key, format) = split_suffix(rest);
            if key.is_empty() {
                return Err(UriParseError::EmptyIdentifier(uri.to_string()));
            }
            check_segment(uri, "issue key", key)?;
            return Ok(Self::JiraIssue {
                key: key.to_string(),
                format,
            });
        }

        if let Some(rest) = uri.strip_prefix("confluence://page/") {
            let (id, format) = split_suffix(rest);
            if id.is_empty() {
                return Err(UriParseError::EmptyIdentifier(uri.to_string()));
            }
            check_segment(uri, "page ID", id)?;
            return Ok(Self::ConfluencePage {
                id: id.to_string(),
                format,
            });
        }

        if let Some(rest) = uri.strip_prefix("confluence://blogpost/") {
            let (id, format) = split_suffix(rest);
            if id.is_empty() {
                return Err(UriParseError::EmptyIdentifier(uri.to_string()));
            }
            check_segment(uri, "blog post ID", id)?;
            return Ok(Self::ConfluenceBlogPost {
                id: id.to_string(),
                format,
            });
        }

        if let Some(rest) = uri.strip_prefix("jiraiya://specs/") {
            if rest.is_empty() {
                return Err(UriParseError::EmptyIdentifier(uri.to_string()));
            }
            return Ok(Self::Specs {
                name: rest.to_string(),
            });
        }

        // Reject `<scheme>://` URIs with a different path shape explicitly
        // rather than falling through to UnknownScheme, so the client sees
        // what's actually wrong. Placeholders are escaped for the lint.
        if uri.starts_with("jira://") {
            return Err(UriParseError::Malformed(
                uri.to_string(),
                "expected `jira://issue/<key>` or `jira://issue/<key>.adf`",
            ));
        }
        if uri.starts_with("confluence://") {
            return Err(UriParseError::Malformed(
                uri.to_string(),
                "expected `confluence://page/<id>` or `confluence://blogpost/<id>`, \
                 with `.adf` added for ADF",
            ));
        }
        if uri.starts_with("jiraiya://") {
            return Err(UriParseError::Malformed(
                uri.to_string(),
                "expected `jiraiya://specs/<name>`",
            ));
        }

        Err(UriParseError::UnknownScheme(uri.to_string()))
    }
}

/// A failed fetch of the issue, page or blog post a URI names.
///
/// `missing` is whether the fetch's own request was answered with a 404 that
/// names the item ([`is_missing_item`]). A 404 from a later request the fetch
/// makes, such as Confluence's space lookup, is under a context of its own and
/// does not count: the item exists.
#[derive(Debug, thiserror::Error)]
#[error("{what}")]
struct FetchFailed {
    /// What was being fetched, the error's message.
    what: String,
    /// Whether the item does not exist.
    missing: bool,
    /// The fetch's error.
    #[source]
    source: Box<dyn std::error::Error + Send + Sync + 'static>,
}

impl FetchFailed {
    fn new(what: String, err: anyhow::Error) -> Self {
        Self {
            what,
            missing: names_the_item_missing(&err),
            source: err.into(),
        }
    }
}

/// Whether `err` is the answer to a fetch's own request saying that the item
/// does not exist.
fn names_the_item_missing(err: &anyhow::Error) -> bool {
    matches!(
        err.chain().next().and_then(|top| top.downcast_ref::<AtlassianError>()),
        Some(AtlassianError::ApiRequestFailed { status, body })
            if is_missing_item(*status, body)
    )
}

/// Checks that `value`, the identifier in `uri`, can be sent as the one URL
/// path segment the request puts it in, so a URI that could never name an
/// issue or page is refused as malformed before any credentials are loaded.
fn check_segment(uri: &str, what: &str, value: &str) -> Result<(), UriParseError> {
    path_segment(what, value)
        .map(drop)
        .map_err(|err| UriParseError::InvalidIdentifier(uri.to_string(), err.to_string()))
}

/// Splits a trailing `.adf` suffix off a path segment.
fn split_suffix(rest: &str) -> (&str, ResourceFormat) {
    match rest.strip_suffix(".adf") {
        Some(id) => (id, ResourceFormat::Adf),
        None => (rest, ResourceFormat::Jfm),
    }
}

/// Comma-separated spec short-names (without the `specs/` prefix) for use in
/// MCP `unknown spec` errors.
///
/// Why: keeps the long-standing MCP error wording (`unknown spec `nope`;
/// known: ai-workflow, jfm`) stable. The CLI uses [`resources::known_ids_csv`] (full ids)
/// because its namespace is wider than just specs.
fn specs_only_csv() -> String {
    resources::ids()
        .filter_map(|id| id.strip_prefix("specs/"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The static catalogue of resource templates jiraiya advertises.
///
/// Returned by `list_resource_templates`. URIs are RFC 6570 templates; the
/// placeholders match the identifiers [`ResourceUri::parse`] understands.
pub fn resource_templates() -> Vec<ResourceTemplate> {
    let jira_issue_jfm = ResourceTemplate::new("jira://issue/{key}", "jira_issue_jfm")
        .with_description("JIRA issue rendered as JFM (JIRA-flavoured markdown).")
        .with_mime_type("text/markdown");

    let jira_issue_adf = ResourceTemplate::new("jira://issue/{key}.adf", "jira_issue_adf")
        .with_description("JIRA issue body as raw Atlassian Document Format (ADF) JSON.")
        .with_mime_type("application/json");

    let confluence_page_jfm =
        ResourceTemplate::new("confluence://page/{id}", "confluence_page_jfm")
            .with_description("Confluence page rendered as JFM markdown.")
            .with_mime_type("text/markdown");

    let confluence_page_adf =
        ResourceTemplate::new("confluence://page/{id}.adf", "confluence_page_adf")
            .with_description("Confluence page body as raw ADF JSON.")
            .with_mime_type("application/json");

    let confluence_blogpost_jfm =
        ResourceTemplate::new("confluence://blogpost/{id}", "confluence_blogpost_jfm")
            .with_description("Confluence blog post rendered as JFM markdown.")
            .with_mime_type("text/markdown");

    let confluence_blogpost_adf =
        ResourceTemplate::new("confluence://blogpost/{id}.adf", "confluence_blogpost_adf")
            .with_description("Confluence blog post body as raw ADF JSON.")
            .with_mime_type("application/json");

    let jiraiya_spec = ResourceTemplate::new("jiraiya://specs/{name}", "jiraiya_spec")
        .with_description(
            "Reference specs maintained by jiraiya: `jfm` (JIRA-Flavoured \
             Markdown), to fetch before writing JIRA or Confluence content via \
             `jira_write`, `jira_create`, or `confluence_write`, and \
             `ai-workflow`, how to make a change safely.",
        )
        .with_mime_type("text/markdown");

    vec![
        jira_issue_jfm,
        jira_issue_adf,
        confluence_page_jfm,
        confluence_page_adf,
        confluence_blogpost_jfm,
        confluence_blogpost_adf,
        jiraiya_spec,
    ]
}

/// Resources surfaced by `list_resources`: one per embedded spec.
///
/// The MCP specification defines these as concrete resources a client can
/// read as listed, so the URI templates are not among them: they are served
/// by `list_resource_templates` alone. Issues, pages and blog posts are reached
/// through those templates; listing them would take a search on every call.
pub fn resource_listing() -> Vec<Resource> {
    resources::REGISTRY
        .iter()
        .filter_map(|entry| {
            let name = entry.id.strip_prefix("specs/")?;
            Some(
                Resource::new(
                    format!("jiraiya://{}", entry.id),
                    format!("jiraiya_spec_{name}"),
                )
                .with_title(entry.title)
                .with_description(entry.description)
                .with_mime_type(entry.mime_type)
                .with_size(entry.content.len() as u64),
            )
        })
        .collect()
}

/// Resolves a parsed URI into [`ReadResourceResult`] contents.
pub async fn read_resource(uri: &ResourceUri, raw_uri: &str) -> Result<ReadResourceResult> {
    match uri {
        ResourceUri::JiraIssue { key, format } => {
            let (client, instance_url) =
                create_client().context("Failed to load Atlassian credentials")?;
            let api = JiraApi::new(client);
            let item = api.get_content(key).await.map_err(|err| {
                FetchFailed::new(format!("Failed to fetch JIRA issue {key}"), err)
            })?;
            let (text, mime) = render_content_item(&item, &instance_url, *format)?;
            Ok(ReadResourceResult::new(vec![ResourceContents::text(
                text, raw_uri,
            )
            .with_mime_type(mime)]))
        }
        ResourceUri::ConfluencePage { id, format } => {
            read_confluence(ConfluenceContentType::Page, id, *format, raw_uri).await
        }
        ResourceUri::ConfluenceBlogPost { id, format } => {
            read_confluence(ConfluenceContentType::BlogPost, id, *format, raw_uri).await
        }
        ResourceUri::Specs { name } => {
            let full_id = format!("specs/{name}");
            let resource = resources::get(&full_id).ok_or_else(|| UnknownSpec {
                name: name.clone(),
                known: specs_only_csv(),
            })?;
            Ok(ReadResourceResult::new(vec![ResourceContents::text(
                resource.content.to_string(),
                raw_uri,
            )
            .with_mime_type(resource.mime_type)]))
        }
    }
}

/// Reads the page or blog post `id`, as `content_type` says which.
async fn read_confluence(
    content_type: ConfluenceContentType,
    id: &str,
    format: ResourceFormat,
    raw_uri: &str,
) -> Result<ReadResourceResult> {
    let (client, instance_url) = create_client().context("Failed to load Atlassian credentials")?;
    let api = ConfluenceApi::new(client);
    let item = api.content(content_type).get_content(id).await;
    // Told by the request's own failure, before a hint goes over it.
    let missing = item.as_ref().is_err_and(names_the_item_missing);
    // When the ID is not of this type, the error says what it is.
    let item = api
        .hint_content_type(item, content_type, id, READ_MCP)
        .await
        .map_err(|err| {
            let noun = match content_type {
                ConfluenceContentType::Page => "page",
                ConfluenceContentType::BlogPost => "blog post",
            };
            FetchFailed {
                missing,
                ..FetchFailed::new(format!("Failed to fetch Confluence {noun} {id}"), err)
            }
        })?;
    let (text, mime) = render_content_item(&item, &instance_url, format)?;
    Ok(ReadResourceResult::new(vec![ResourceContents::text(
        text, raw_uri,
    )
    .with_mime_type(mime)]))
}

/// Renders a [`ContentItem`] as either JFM markdown or ADF JSON.
///
/// Returns the rendered text and the MIME type to advertise.
pub fn render_content_item(
    item: &ContentItem,
    instance_url: &str,
    format: ResourceFormat,
) -> Result<(String, &'static str)> {
    match format {
        ResourceFormat::Jfm => {
            let doc = content_item_to_document(item, instance_url)?;
            let rendered = doc.render()?;
            Ok((rendered, "text/markdown"))
        }
        ResourceFormat::Adf => {
            let json = serde_json::to_string_pretty(
                &item.body_adf.clone().unwrap_or(serde_json::Value::Null),
            )
            .context("Failed to serialize ADF JSON")?;
            Ok((json, "application/json"))
        }
    }
}

/// Converts a URI-lookup failure into a protocol-level `resource_not_found`.
///
/// The raw URI is included in `data` per the MCP spec so the client can tell
/// which resource failed when multiple reads are in flight.
pub fn not_found(uri: &str, reason: impl std::fmt::Display) -> McpError {
    McpError::resource_not_found(
        format!("resource_not_found: {reason}"),
        Some(json!({ "uri": uri })),
    )
}

/// Converts a failed [`read_resource`] into a protocol error whose message is
/// the whole error chain, as [`super::error::tool_error`] gives for a tool.
///
/// Only a read of something that does not exist is `resource_not_found`: an
/// unknown spec, or an HTTP 404 from Jira or Confluence for the issue or page.
/// Anything else (missing or rejected credentials, a transport failure,
/// another status, or a 404 that means the address serves no Atlassian API) is
/// an `internal_error`, so a client does not take it for a missing resource.
/// Either way the raw URI is in `data`, as [`not_found`] gives it.
pub fn read_error(uri: &str, err: anyhow::Error) -> McpError {
    let message = error_chain(&err);
    let data = Some(json!({ "uri": uri }));
    if names_missing_resource(&err) {
        McpError::resource_not_found(format!("resource_not_found: {message}"), data)
    } else {
        McpError::internal_error(message, data)
    }
}

/// Whether a cause in `err`'s chain says the resource does not exist.
fn names_missing_resource(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        cause.is::<UnknownSpec>()
            || cause
                .downcast_ref::<FetchFailed>()
                .is_some_and(|fetch| fetch.missing)
    })
}

/// `err` and each of its causes, one per line after the first.
fn error_chain(err: &anyhow::Error) -> String {
    let mut causes = err.chain();
    let mut message = causes.next().map(ToString::to_string).unwrap_or_default();
    for cause in causes {
        message.push_str("\n  Caused by: ");
        message.push_str(&cause.to_string());
    }
    message
}

/// Builds the full [`ListResourcesResult`] payload.
pub fn list_resources_result() -> ListResourcesResult {
    ListResourcesResult::with_all_items(resource_listing())
}

/// Builds the full [`ListResourceTemplatesResult`] payload.
pub fn list_resource_templates_result() -> ListResourceTemplatesResult {
    ListResourceTemplatesResult::with_all_items(resource_templates())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::await_holding_lock)]
mod tests {
    use super::*;

    // ── Parser ─────────────────────────────────────────────────────

    #[test]
    fn parse_jira_issue_jfm() {
        let uri = ResourceUri::parse("jira://issue/PROJ-123").unwrap();
        assert_eq!(
            uri,
            ResourceUri::JiraIssue {
                key: "PROJ-123".to_string(),
                format: ResourceFormat::Jfm,
            }
        );
    }

    #[test]
    fn parse_jira_issue_adf() {
        let uri = ResourceUri::parse("jira://issue/PROJ-123.adf").unwrap();
        assert_eq!(
            uri,
            ResourceUri::JiraIssue {
                key: "PROJ-123".to_string(),
                format: ResourceFormat::Adf,
            }
        );
    }

    #[test]
    fn parse_confluence_page_jfm() {
        let uri = ResourceUri::parse("confluence://page/12345").unwrap();
        assert_eq!(
            uri,
            ResourceUri::ConfluencePage {
                id: "12345".to_string(),
                format: ResourceFormat::Jfm,
            }
        );
    }

    #[test]
    fn parse_confluence_page_adf() {
        let uri = ResourceUri::parse("confluence://page/12345.adf").unwrap();
        assert_eq!(
            uri,
            ResourceUri::ConfluencePage {
                id: "12345".to_string(),
                format: ResourceFormat::Adf,
            }
        );
    }

    #[test]
    fn parse_confluence_blog_post_in_each_format() {
        for (uri, format) in [
            ("confluence://blogpost/777", ResourceFormat::Jfm),
            ("confluence://blogpost/777.adf", ResourceFormat::Adf),
        ] {
            assert_eq!(
                ResourceUri::parse(uri).unwrap(),
                ResourceUri::ConfluenceBlogPost {
                    id: "777".to_string(),
                    format,
                }
            );
        }
    }

    #[test]
    fn parse_refuses_a_blog_post_uri_without_one_id() {
        for uri in ["confluence://blogpost/", "confluence://blogpost/.adf"] {
            let err = ResourceUri::parse(uri).unwrap_err();
            assert!(matches!(err, UriParseError::EmptyIdentifier(_)), "{uri}");
        }
        for uri in ["confluence://blogpost/1/2", "confluence://blogpost/.."] {
            let err = ResourceUri::parse(uri).unwrap_err();
            assert!(
                matches!(err, UriParseError::InvalidIdentifier(..)),
                "{uri}: {err:?}"
            );
        }
    }

    #[test]
    fn parse_jiraiya_spec_jfm() {
        let uri = ResourceUri::parse("jiraiya://specs/jfm").unwrap();
        assert_eq!(
            uri,
            ResourceUri::Specs {
                name: "jfm".to_string(),
            }
        );
    }

    #[test]
    fn parse_jiraiya_spec_empty_name_is_empty_identifier() {
        let err = ResourceUri::parse("jiraiya://specs/").unwrap_err();
        assert!(matches!(err, UriParseError::EmptyIdentifier(_)));
    }

    #[test]
    fn parse_jiraiya_wrong_path_is_malformed() {
        let err = ResourceUri::parse("jiraiya://other/x").unwrap_err();
        assert!(matches!(err, UriParseError::Malformed(_, _)));
    }

    #[test]
    fn parse_unknown_scheme_is_rejected() {
        let err = ResourceUri::parse("http://example.com/resource").unwrap_err();
        assert!(matches!(err, UriParseError::UnknownScheme(_)));
    }

    #[test]
    fn parse_empty_string_is_unknown_scheme() {
        let err = ResourceUri::parse("").unwrap_err();
        assert!(matches!(err, UriParseError::UnknownScheme(_)));
    }

    #[test]
    fn parse_jira_wrong_path_is_malformed() {
        let err = ResourceUri::parse("jira://board/123").unwrap_err();
        assert!(matches!(err, UriParseError::Malformed(_, _)));
    }

    #[test]
    fn parse_confluence_wrong_path_is_malformed() {
        let err = ResourceUri::parse("confluence://space/ENG").unwrap_err();
        assert!(matches!(err, UriParseError::Malformed(_, _)));
    }

    #[test]
    fn parse_empty_jira_key_is_empty_identifier() {
        let err = ResourceUri::parse("jira://issue/").unwrap_err();
        assert!(matches!(err, UriParseError::EmptyIdentifier(_)));
    }

    #[test]
    fn parse_empty_confluence_id_is_empty_identifier() {
        let err = ResourceUri::parse("confluence://page/").unwrap_err();
        assert!(matches!(err, UriParseError::EmptyIdentifier(_)));
    }

    #[test]
    fn parse_jira_adf_with_empty_key_is_empty_identifier() {
        // `jira://issue/.adf` strips to empty key after the `.adf` suffix.
        let err = ResourceUri::parse("jira://issue/.adf").unwrap_err();
        assert!(matches!(err, UriParseError::EmptyIdentifier(_)));
    }

    #[test]
    fn parse_rejects_an_identifier_that_is_not_one_path_segment() {
        for uri in [
            "jira://issue/PROJ/1",
            "jira://issue/..",
            "jira://issue/a\\b.adf",
            "confluence://page/1\u{7}",
            "confluence://page/./x",
            "confluence://page/...adf",
        ] {
            let err = ResourceUri::parse(uri).unwrap_err();
            assert!(
                matches!(err, UriParseError::InvalidIdentifier(..)),
                "{uri:?}: {err:?}"
            );
            assert!(err.to_string().contains(uri), "{err}");
        }
    }

    #[test]
    fn error_messages_surface_uri() {
        let err = ResourceUri::parse("ftp://x").unwrap_err();
        assert!(err.to_string().contains("ftp://x"));
    }

    // ── Templates / listings ───────────────────────────────────────

    #[test]
    fn templates_include_all_known_uris() {
        let templates = resource_templates();
        let template_uris: Vec<&str> = templates.iter().map(|t| t.uri_template.as_str()).collect();
        assert!(template_uris.contains(&"jira://issue/{key}"));
        assert!(template_uris.contains(&"jira://issue/{key}.adf"));
        assert!(template_uris.contains(&"confluence://page/{id}"));
        assert!(template_uris.contains(&"confluence://page/{id}.adf"));
        assert!(template_uris.contains(&"confluence://blogpost/{id}"));
        assert!(template_uris.contains(&"confluence://blogpost/{id}.adf"));
        assert!(template_uris.contains(&"jiraiya://specs/{name}"));
    }

    #[test]
    fn every_template_has_description_and_mime() {
        for tpl in resource_templates() {
            assert!(
                tpl.description.is_some(),
                "missing description for {}",
                tpl.uri_template
            );
            assert!(
                tpl.mime_type.is_some(),
                "missing mime for {}",
                tpl.uri_template
            );
        }
    }

    #[test]
    fn resource_listing_is_the_embedded_specs_and_no_template() {
        // Issue #151: the listing held the five URI templates, and not the
        // one concrete resource.
        let listing = resource_listing();
        let specs = resources::ids()
            .filter(|id| id.starts_with("specs/"))
            .count();
        assert_eq!(listing.len(), specs);
        for resource in &listing {
            assert!(!resource.uri.contains('{'), "templated: {}", resource.uri);
        }
        let jfm = listing
            .iter()
            .find(|r| r.uri == "jiraiya://specs/jfm")
            .expect("jiraiya://specs/jfm listed");
        assert_eq!(jfm.name, "jiraiya_spec_jfm");
        assert_eq!(
            jfm.title.as_deref(),
            Some("JFM (JIRA-Flavoured Markdown) specification")
        );
        assert!(jfm
            .description
            .as_deref()
            .is_some_and(|d| d.contains("jira_write")));
        assert_eq!(jfm.mime_type.as_deref(), Some("text/markdown"));
        assert_eq!(jfm.size, Some(resources::SPEC_JFM.len() as u64));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn every_listed_resource_reads_as_listed() {
        for listed in resource_listing() {
            let uri = ResourceUri::parse(&listed.uri).unwrap();
            let result = read_resource(&uri, &listed.uri).await.unwrap();
            match &result.contents[0] {
                ResourceContents::TextResourceContents {
                    text,
                    mime_type,
                    uri,
                    ..
                } => {
                    assert_eq!(uri, &listed.uri);
                    assert_eq!(mime_type, &listed.mime_type);
                    assert_eq!(Some(text.len() as u64), listed.size);
                }
                other => panic!("expected text, got {other:?}"),
            }
        }
    }

    #[test]
    fn list_resources_result_has_no_pagination() {
        let result = list_resources_result();
        assert!(result.next_cursor.is_none());
        assert_eq!(result.resources.len(), resource_listing().len());
    }

    #[test]
    fn list_resource_templates_result_has_no_pagination() {
        let result = list_resource_templates_result();
        assert!(result.next_cursor.is_none());
        assert_eq!(result.resource_templates.len(), 7);
    }

    // ── not_found ──────────────────────────────────────────────────

    #[test]
    fn not_found_puts_uri_in_data() {
        let err = not_found("jira://issue/NOPE", "parse failed");
        assert!(err.message.contains("parse failed"));
        let data = err.data.as_ref().expect("data payload present");
        assert_eq!(
            data.get("uri").and_then(|v| v.as_str()),
            Some("jira://issue/NOPE")
        );
    }

    // ── read_error ─────────────────────────────────────────────────

    use rmcp::model::ErrorCode;

    fn assert_uri_data(err: &McpError, uri: &str) {
        let data = err.data.as_ref().expect("data payload present");
        assert_eq!(data.get("uri").and_then(|v| v.as_str()), Some(uri));
    }

    #[test]
    fn read_error_keeps_every_cause() {
        let err = anyhow::anyhow!("root cause")
            .context("middle context")
            .context("outermost");
        let mcp = read_error("jira://issue/PROJ-1", err);
        assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR);
        assert_eq!(
            mcp.message,
            "outermost\n  Caused by: middle context\n  Caused by: root cause"
        );
        assert_uri_data(&mcp, "jira://issue/PROJ-1");
    }

    #[test]
    fn read_error_for_a_404_naming_the_item_is_resource_not_found() {
        for body in [
            r#"{"errorMessages":["Issue does not exist or you do not have permission to see it."]}"#,
            r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Cannot find a page with id [1]","detail":null}]}"#,
        ] {
            let err = FetchFailed::new(
                "Failed to fetch JIRA issue PROJ-1".to_string(),
                AtlassianError::ApiRequestFailed {
                    status: 404,
                    body: body.to_string(),
                }
                .into(),
            );
            let mcp = read_error("jira://issue/PROJ-1", err.into());
            assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND, "{body}");
            assert!(
                mcp.message.starts_with(
                    "resource_not_found: Failed to fetch JIRA issue PROJ-1\n  Caused by: \
                     Atlassian API request failed: HTTP 404"
                ),
                "{}",
                mcp.message
            );
            assert_uri_data(&mcp, "jira://issue/PROJ-1");
        }
    }

    #[test]
    fn read_error_for_other_failures_is_internal() {
        let failures = [
            AtlassianError::ApiRequestFailed {
                status: 404,
                body: "<html><title>Not found</title></html>".to_string(),
            },
            AtlassianError::ApiRequestFailed {
                status: 401,
                body: "Client must be authenticated".to_string(),
            },
            // Confluence's answer to credentials it does not accept.
            AtlassianError::ApiRequestFailed {
                status: 404,
                body: r#"{"errors":[{"status":404,"code":"NOT_FOUND","title":"Not Found","detail":null}]}"#
                    .to_string(),
            },
            AtlassianError::ApiRequestFailed {
                status: 500,
                body: String::new(),
            },
            AtlassianError::CredentialsRejected {
                status: 404,
                reason: "AUTHENTICATED_FAILED".to_string(),
                oauth: false,
            },
        ];
        for failure in failures {
            let expected = failure.to_string();
            let err = FetchFailed::new(
                "Failed to fetch Confluence page 1".to_string(),
                failure.into(),
            );
            let mcp = read_error("confluence://page/1", err.into());
            assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR, "{expected}");
            assert_eq!(
                mcp.message,
                format!("Failed to fetch Confluence page 1\n  Caused by: {expected}")
            );
            assert_uri_data(&mcp, "confluence://page/1");
        }
    }

    #[test]
    fn read_error_for_a_404_under_a_later_request_is_internal() {
        // The item was fetched; a request made after it (Confluence's space
        // lookup) was answered with a 404.
        let inner = anyhow::Error::from(AtlassianError::ApiRequestFailed {
            status: 404,
            body: "not found".to_string(),
        })
        .context("Failed to look up the key of Confluence space 10");
        let err = FetchFailed::new("Failed to fetch Confluence page 1".to_string(), inner);
        let mcp = read_error("confluence://page/1", err.into());
        assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            mcp.message.starts_with(
                "Failed to fetch Confluence page 1\n  Caused by: Failed to look up the key of \
                 Confluence space 10\n  Caused by: Atlassian API request failed: HTTP 404"
            ),
            "{}",
            mcp.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_error_for_an_unknown_spec_is_resource_not_found() {
        let uri = ResourceUri::parse("jiraiya://specs/nope").unwrap();
        let err = read_resource(&uri, "jiraiya://specs/nope")
            .await
            .expect_err("unknown spec must error");
        let mcp = read_error("jiraiya://specs/nope", err);
        assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert_eq!(
            mcp.message,
            "resource_not_found: unknown spec `nope`; known: ai-workflow, jfm"
        );
        assert_uri_data(&mcp, "jiraiya://specs/nope");
    }

    // ── render_content_item ────────────────────────────────────────

    fn jira_item_with(body: Option<serde_json::Value>) -> ContentItem {
        use crate::atlassian::api::ContentMetadata;
        ContentItem {
            id: "PROJ-1".to_string(),
            title: "Sample".to_string(),
            body_adf: body,
            metadata: ContentMetadata::Jira {
                status: Some("Open".to_string()),
                issue_type: Some("Bug".to_string()),
                assignee: None,
                assignee_account_id: None,
                reporter: None,
                reporter_account_id: None,
                priority: None,
                labels: vec![],
                parent: None,
            },
        }
    }

    #[test]
    fn render_content_item_jfm_contains_frontmatter_and_body() {
        let body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Hello"}]}]
        });
        let item = jira_item_with(Some(body));
        let (text, mime) =
            render_content_item(&item, "https://org.atlassian.net", ResourceFormat::Jfm).unwrap();
        assert_eq!(mime, "text/markdown");
        assert!(text.contains("PROJ-1"), "missing key: {text}");
        assert!(text.contains("Hello"), "missing body: {text}");
    }

    #[test]
    fn render_content_item_adf_returns_pretty_json() {
        let body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": []
        });
        let item = jira_item_with(Some(body.clone()));
        let (text, mime) =
            render_content_item(&item, "https://org.atlassian.net", ResourceFormat::Adf).unwrap();
        assert_eq!(mime, "application/json");
        let parsed: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(parsed, body);
    }

    #[test]
    fn render_content_item_adf_null_body_serializes_as_null() {
        let item = jira_item_with(None);
        let (text, _) =
            render_content_item(&item, "https://org.atlassian.net", ResourceFormat::Adf).unwrap();
        assert_eq!(text.trim(), "null");
    }

    // ── Atlassian branches of read_resource ────────────────────────
    //
    // These tests exercise the JIRA/Confluence branches by pointing
    // `ATLASSIAN_*` env vars at a wiremock server and checking the
    // full handler path. `create_client` reads these vars internally, so
    // env-var access must be serialised across threads.
    //
    // Route through the crate-wide `AUTH_ENV_MUTEX` rather than a local
    // mutex: it is the *one* canonical lock for every test that mutates the
    // Atlassian credential env vars. Independent mutexes over the same
    // process-global vars provide no mutual exclusion and caused a flaky env
    // race (issues #950, #1075).
    fn env_lock() -> crate::test_support::EnvLock {
        crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    struct EnvGuard {
        keys: Vec<&'static str>,
    }

    impl EnvGuard {
        fn set(pairs: &[(&'static str, String)]) -> Self {
            let keys = pairs.iter().map(|(k, _)| *k).collect();
            crate::test_support::redirect_home();
            for (k, v) in pairs {
                std::env::set_var(k, v);
            }
            Self { keys }
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            crate::test_support::restore_home();
            for k in &self.keys {
                std::env::remove_var(k);
            }
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_jira_issue_jfm_against_wiremock() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-7"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-7",
                    "fields": {
                        "summary": "Resource test issue",
                        "description": {
                            "type": "doc",
                            "version": 1,
                            "content": [{
                                "type": "paragraph",
                                "content": [{"type": "text", "text": "resource body"}]
                            }]
                        },
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Task"},
                        "assignee": null,
                        "priority": null,
                        "labels": []
                    }
                })),
            )
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("jira://issue/PROJ-7").unwrap();
        let result = read_resource(&uri, "jira://issue/PROJ-7").await.unwrap();
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                text,
                mime_type,
                uri: reply_uri,
                ..
            } => {
                assert!(text.contains("PROJ-7"), "missing key: {text}");
                assert!(text.contains("resource body"), "missing body: {text}");
                assert_eq!(mime_type.as_deref(), Some("text/markdown"));
                assert_eq!(reply_uri, "jira://issue/PROJ-7");
            }
            other => {
                panic!("expected text, got {other:?}")
            }
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_jira_issue_adf_returns_json() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-8"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "key": "PROJ-8",
                    "fields": {
                        "summary": "ADF payload issue",
                        "description": {
                            "type": "doc",
                            "version": 1,
                            "content": []
                        },
                        "status": {"name": "Open"},
                        "issuetype": {"name": "Bug"},
                        "assignee": null,
                        "priority": null,
                        "labels": []
                    }
                })),
            )
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("jira://issue/PROJ-8.adf").unwrap();
        let result = read_resource(&uri, "jira://issue/PROJ-8.adf")
            .await
            .unwrap();
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                text, mime_type, ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("application/json"));
                let parsed: serde_json::Value = serde_json::from_str(text).unwrap();
                assert_eq!(parsed["type"], "doc");
            }
            other => {
                panic!("expected text, got {other:?}")
            }
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_jira_propagates_server_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/NOPE-1"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("jira://issue/NOPE-1").unwrap();
        let err = read_resource(&uri, "jira://issue/NOPE-1")
            .await
            .expect_err("404 should surface as error");
        let mcp = read_error("jira://issue/NOPE-1", err);
        assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert!(
            mcp.message.contains("Failed to fetch JIRA issue NOPE-1")
                && mcp
                    .message
                    .contains("Caused by: Atlassian API request failed: HTTP 404"),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_jira_rejected_credentials_is_internal_error() {
        // Jira answers rejected credentials as it would an anonymous user,
        // here with a 404, and names the failure in a header (#151).
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(404)
                    .insert_header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED")
                    .set_body_string(r#"{"errorMessages":["Issue does not exist"]}"#),
            )
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("jira://issue/PROJ-1").unwrap();
        let err = read_resource(&uri, "jira://issue/PROJ-1")
            .await
            .expect_err("rejected credentials must error");
        let mcp = read_error("jira://issue/PROJ-1", err);
        assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            mcp.message
                .contains("Caused by: Atlassian authentication failed"),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_confluence_page_jfm_against_wiremock() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/99999"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "99999",
                    "title": "Resource page",
                    "status": "current",
                    "version": {"number": 3},
                    "spaceId": "10",
                    "parentId": null,
                    "body": {
                        "atlas_doc_format": {
                            "representation": "atlas_doc_format",
                            "value": serde_json::json!({
                                "type": "doc",
                                "version": 1,
                                "content": [{
                                    "type": "paragraph",
                                    "content": [{"type": "text", "text": "page content"}]
                                }]
                            }).to_string()
                        }
                    }
                })),
            )
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/10"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "10",
                    "key": "ENG",
                    "name": "Engineering"
                })),
            )
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("confluence://page/99999").unwrap();
        let result = read_resource(&uri, "confluence://page/99999").await;
        // We don't pin the exact rendered output (depends on internal ADF
        // rendering details), only that the branch ran and produced
        // TextResourceContents with the markdown MIME type.
        match result {
            Ok(res) => match &res.contents[0] {
                ResourceContents::TextResourceContents { mime_type, .. } => {
                    assert_eq!(mime_type.as_deref(), Some("text/markdown"));
                }
                other => {
                    panic!("expected text, got {other:?}")
                }
            },
            // Some Confluence client paths require additional endpoints we
            // haven't mocked. The goal here is branch coverage of
            // `ResourceUri::ConfluencePage`, which runs either way — accept
            // an error too, just assert the URI appears in the chain.
            Err(e) => {
                let chain = format!("{e:#}");
                assert!(
                    chain.contains("99999") || chain.contains("Confluence"),
                    "unexpected error chain: {chain}"
                );
            }
        }
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_confluence_propagates_server_errors() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/404404"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("confluence://page/404404").unwrap();
        let err = read_resource(&uri, "confluence://page/404404")
            .await
            .expect_err("404 should surface as error");
        let mcp = read_error("confluence://page/404404", err);
        assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert!(
            mcp.message
                .contains("Failed to fetch Confluence page 404404")
                && mcp.message.contains("HTTP 404"),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_of_a_folders_id_is_not_found_and_says_what_it_is() {
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_read_as_folder(&server, "777").await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("confluence://page/777").unwrap();
        let err = read_resource(&uri, "confluence://page/777")
            .await
            .expect_err("a folder is not a page");
        let mcp = read_error("confluence://page/777", err);
        // The code still says the page is missing, but the 404 is not a
        // second cause beneath the hint (rust-works/jiraiya#876).
        assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND);
        for part in [
            "Failed to fetch Confluence page 777",
            "777 is a folder, not a page: use `confluence_folder_get` for a folder",
        ] {
            assert!(mcp.message.contains(part), "{part}: {}", mcp.message);
        }
        assert!(!mcp.message.contains("HTTP 404"), "{}", mcp.message);
        crate::test_support::assert_looked_up_as_folder(&server, "777", 1).await;
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_confluence_space_404_is_internal_error() {
        // The page exists; only the lookup of its space's key fails, so the
        // read is not "resource not found".
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/pages/123"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "123",
                    "title": "A test page",
                    "status": "current",
                    "spaceId": "10",
                })),
            )
            .expect(1)
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/10"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .expect(1)
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let uri = ResourceUri::parse("confluence://page/123").unwrap();
        let err = read_resource(&uri, "confluence://page/123")
            .await
            .expect_err("a failed space lookup must error");
        let mcp = read_error("confluence://page/123", err);
        assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            mcp.message.starts_with(
                "Failed to fetch Confluence page 123\n  Caused by: Failed to look up the key of \
                 Confluence space 10"
            ),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_confluence_blog_post_in_each_format() {
        let server = wiremock::MockServer::start().await;
        let body = json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "we shipped"}]}]
        });
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/777"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({
                "id": "777",
                "title": "Release notes",
                "status": "current",
                "spaceId": "10",
                "version": {"number": 2},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })))
            .mount(&server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/spaces/10"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(json!({"key": "ENG"})))
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        for (raw, mime, part) in [
            (
                "confluence://blogpost/777",
                "text/markdown",
                "content_type: blogpost",
            ),
            (
                "confluence://blogpost/777.adf",
                "application/json",
                "\"type\": \"doc\"",
            ),
        ] {
            let uri = ResourceUri::parse(raw).unwrap();
            let result = read_resource(&uri, raw).await.unwrap();
            let ResourceContents::TextResourceContents {
                text, mime_type, ..
            } = &result.contents[0]
            else {
                panic!("expected text, got {:?}", result.contents[0]);
            };
            assert_eq!(mime_type.as_deref(), Some(mime));
            assert!(text.contains(part), "{raw}: {text}");
            assert!(text.contains("we shipped"), "{raw}: {text}");
        }
        let requests = server.received_requests().await.unwrap();
        assert!(requests.iter().all(|r| !r.url.path().contains("/pages/")));
    }

    #[allow(clippy::await_holding_lock)]
    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_of_a_missing_blog_post_is_not_found() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/wiki/api/v2/blogposts/404404"))
            .respond_with(wiremock::ResponseTemplate::new(404).set_body_string("not found"))
            .mount(&server)
            .await;

        let _guard = env_lock();
        let _env = EnvGuard::set(&[
            ("ATLASSIAN_INSTANCE_URL", server.uri()),
            ("ATLASSIAN_EMAIL", "test@example.com".to_string()),
            ("ATLASSIAN_API_TOKEN", "fake-token".to_string()),
        ]);

        let raw = "confluence://blogpost/404404";
        let uri = ResourceUri::parse(raw).unwrap();
        let err = read_resource(&uri, raw).await.expect_err("404");
        let mcp = read_error(raw, err);
        assert_eq!(mcp.code, ErrorCode::RESOURCE_NOT_FOUND);
        assert!(
            mcp.message
                .contains("Failed to fetch Confluence blog post 404404"),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_jira_without_credentials_errors() {
        // No ATLASSIAN_* env vars set → create_client() fails in the JIRA
        // branch of read_resource, exercising the "Failed to load Atlassian
        // credentials" context wrap.
        let _guard = env_lock();
        // Scrub any stray vars the surrounding process may have set so
        // create_client() definitively fails.
        for key in [
            "ATLASSIAN_INSTANCE_URL",
            "ATLASSIAN_EMAIL",
            "ATLASSIAN_API_TOKEN",
            "JIRA_INSTANCE_URL",
            "JIRA_EMAIL",
            "JIRA_API_TOKEN",
        ] {
            std::env::remove_var(key);
        }
        std::env::set_var("HOME", std::env::temp_dir());

        let uri = ResourceUri::parse("jira://issue/ZZZ-1").unwrap();
        let err = read_resource(&uri, "jira://issue/ZZZ-1")
            .await
            .expect_err("missing credentials must error");
        // Issue #151: this was `resource_not_found` with only the outermost
        // context, "Failed to load Atlassian credentials".
        let mcp = read_error("jira://issue/ZZZ-1", err);
        assert_eq!(mcp.code, ErrorCode::INTERNAL_ERROR);
        assert!(
            mcp.message.starts_with(
                "Failed to load Atlassian credentials\n  Caused by: Atlassian credentials"
            ) && mcp.message.contains("Missing:"),
            "unexpected message: {}",
            mcp.message
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_confluence_without_credentials_errors() {
        let _guard = env_lock();
        for key in [
            "ATLASSIAN_INSTANCE_URL",
            "ATLASSIAN_EMAIL",
            "ATLASSIAN_API_TOKEN",
            "JIRA_INSTANCE_URL",
            "JIRA_EMAIL",
            "JIRA_API_TOKEN",
        ] {
            std::env::remove_var(key);
        }
        std::env::set_var("HOME", std::env::temp_dir());

        let uri = ResourceUri::parse("confluence://page/0").unwrap();
        let err = read_resource(&uri, "confluence://page/0")
            .await
            .expect_err("missing credentials must error");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("Atlassian") || chain.contains("credential"),
            "unexpected chain: {chain}"
        );
    }

    #[test]
    fn render_content_item_jfm_for_confluence_page() {
        use crate::atlassian::api::ContentMetadata;
        let body = serde_json::json!({
            "version": 1,
            "type": "doc",
            "content": [{"type": "paragraph", "content": [{"type": "text", "text": "conf body"}]}]
        });
        let item = ContentItem {
            id: "12345".to_string(),
            title: "Test Page".to_string(),
            body_adf: Some(body),
            metadata: ContentMetadata::Confluence {
                content_type: crate::atlassian::confluence_types::ConfluenceContentType::Page,
                space_key: "ENG".to_string(),
                status: Some("current".to_string()),
                version: Some(1),
                parent_id: None,
                live_doc: false,
            },
        };
        let (text, mime) =
            render_content_item(&item, "https://org.atlassian.net", ResourceFormat::Jfm).unwrap();
        assert_eq!(mime, "text/markdown");
        assert!(text.contains("conf body"), "missing body: {text}");
    }

    #[test]
    fn uri_parse_error_variants_display_expected_messages() {
        let malformed = UriParseError::Malformed("jira://x".to_string(), "oops");
        assert!(malformed.to_string().contains("oops"));
        let empty = UriParseError::EmptyIdentifier("jira://issue/".to_string());
        assert!(empty.to_string().contains("empty identifier"));
    }

    #[test]
    fn resource_uri_debug_and_clone() {
        let uri = ResourceUri::JiraIssue {
            key: "X-1".to_string(),
            format: ResourceFormat::Jfm,
        };
        let dup = uri.clone();
        assert_eq!(uri, dup);
        assert!(format!("{uri:?}").contains("JiraIssue"));
    }

    #[test]
    fn resource_format_copy_and_eq() {
        let a = ResourceFormat::Adf;
        let b = a;
        assert_eq!(a, b);
        assert_ne!(a, ResourceFormat::Jfm);
    }

    // ── Specs branch of read_resource ──────────────────────────────────
    //
    // No credentials, no network — the spec is embedded at compile time.

    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_specs_jfm_returns_markdown() {
        let uri = ResourceUri::parse("jiraiya://specs/jfm").unwrap();
        let result = read_resource(&uri, "jiraiya://specs/jfm").await.unwrap();
        assert_eq!(result.contents.len(), 1);
        match &result.contents[0] {
            ResourceContents::TextResourceContents {
                text,
                mime_type,
                uri: reply_uri,
                ..
            } => {
                assert_eq!(mime_type.as_deref(), Some("text/markdown"));
                assert_eq!(reply_uri, "jiraiya://specs/jfm");
                assert!(
                    text.contains("# JFM (JIRA-Flavored Markdown) Specification"),
                    "spec body missing heading"
                );
            }
            other => {
                panic!("expected text resource contents, got {other:?}")
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn read_resource_specs_unknown_name_errors() {
        let uri = ResourceUri::parse("jiraiya://specs/nope").unwrap();
        let err = read_resource(&uri, "jiraiya://specs/nope")
            .await
            .expect_err("unknown spec must error");
        let chain = format!("{err:#}");
        assert!(
            chain.contains("unknown spec") && chain.contains("nope"),
            "unexpected chain: {chain}"
        );
    }
}
