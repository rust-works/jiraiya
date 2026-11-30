//! MCP tool handlers for stateless Atlassian operations.
//!
//! Tools in this module do not require an `AtlassianClient` — they are pure
//! conversion/validation helpers that can run without credentials. Anything
//! that talks to the Atlassian Cloud API belongs in `jira_tools.rs` or
//! `confluence_tools.rs`.

use super::truncate::whole_document_result;
use anyhow::Result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use crate::cli::atlassian::convert::{adf_json_to_jfm, jfm_to_adf_json};

use super::error::tool_error;
use super::server::JiraiyaServer;

/// Parameters for the `atlassian_convert` tool.
#[derive(Debug, Deserialize, schemars::JsonSchema)]
pub struct AtlassianConvertParams {
    /// The content to convert. For `to-adf` this is JFM markdown; for
    /// `from-adf` this is an ADF JSON document.
    pub content: String,
    /// Direction of the conversion: `to-adf` (markdown → ADF JSON) or
    /// `from-adf` (ADF JSON → markdown).
    pub direction: String,
    /// When `direction = to-adf`, emit compact JSON instead of pretty-printed.
    #[serde(default)]
    pub compact: Option<bool>,
    /// When `direction = to-adf`, check the converted document against the
    /// ADF content model and fail with every violation (and its line:column
    /// in the markdown body, counted after any frontmatter) instead of
    /// returning ADF a write tool would refuse.
    /// Defaults to `true`; `false` returns the ADF unchecked, for inspection,
    /// like `jiraiya convert to-adf --no-validate`.
    #[serde(default)]
    pub validate: Option<bool>,
    /// When `direction = from-adf`, strip `localId` attributes from output
    /// for better readability. For reading only — do NOT write stripped output
    /// back to Confluence, as `localId`s identify task items and other
    /// stateful nodes. Inline-comment `annotation-id` spans are kept.
    #[serde(default)]
    pub strip_local_ids: Option<bool>,
}

#[allow(missing_docs)] // #[tool_router] generates a pub `atlassian_tool_router` fn.
#[tool_router(router = atlassian_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Tool: convert between JFM markdown and ADF JSON without touching the API.
    #[tool(
        description = "Convert between JFM (JIRA-Flavoured Markdown) and ADF (Atlassian \
                       Document Format) JSON. Bidirectional and fully offline — performs no network \
                       I/O and needs no Atlassian credentials. Set `direction` to \"to-adf\" to \
                       convert JFM markdown into an ADF JSON document (e.g. `# Title` becomes \
                       `{\"version\":1,\"type\":\"doc\",\"content\":[...]}`), or \"from-adf\" to \
                       render an ADF JSON document back into JFM markdown. Use it to preview or \
                       inspect the ADF a JIRA/Confluence write tool would send. to-adf checks \
                       the result against the ADF content model, as `jiraiya convert to-adf` \
                       does, and fails listing every violation with its line:column in the \
                       body (after any frontmatter); pass \
                       `validate: false` to get the ADF unchecked. Output is the converted \
                       document (JSON for to-adf, markdown for from-adf). Mirrors \
                       `jiraiya convert to-adf` / `from-adf`.",
        annotations(
            title = "Convert between JFM and ADF",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn atlassian_convert(
        &self,
        Parameters(params): Parameters<AtlassianConvertParams>,
    ) -> Result<CallToolResult, McpError> {
        let output = run_convert(&params).map_err(tool_error)?;
        Ok(whole_document_result(output))
    }
}

/// Runs the conversion described by `params`.
///
/// Split out of the tool handler so it can be unit-tested directly without
/// spinning up an MCP server. The conversion itself is the `convert` command's
/// ([`jfm_to_adf_json`], [`adf_json_to_jfm`]), so the two cannot drift.
fn run_convert(params: &AtlassianConvertParams) -> Result<String> {
    match params.direction.as_str() {
        "to-adf" => jfm_to_adf_json(
            &params.content,
            params.compact.unwrap_or(false),
            params.validate.unwrap_or(true),
        ),
        "from-adf" => adf_json_to_jfm(&params.content, params.strip_local_ids.unwrap_or(false)),
        other => anyhow::bail!("Invalid direction \"{other}\": must be \"to-adf\" or \"from-adf\""),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn to_adf_pretty_returns_multi_line_json() {
        let params = AtlassianConvertParams {
            content: "# Title\n\nBody text.".to_string(),
            direction: "to-adf".to_string(),
            compact: None,
            validate: None,
            strip_local_ids: None,
        };
        let out = run_convert(&params).unwrap();
        assert!(out.contains("\"type\""));
        // Pretty-printed JSON contains newlines
        assert!(out.contains('\n'));
    }

    #[test]
    fn to_adf_drops_a_documents_frontmatter_but_keeps_a_leading_rule() {
        let convert = |content: &str| {
            run_convert(&AtlassianConvertParams {
                content: content.to_string(),
                direction: "to-adf".to_string(),
                compact: Some(true),
                validate: None,
                strip_local_ids: None,
            })
            .unwrap()
        };
        let document = "---\r\ntype: jira\r\nkey: PROJ-1\r\n---\r\n\r\nBody\r\n";
        assert_eq!(convert(document), convert("Body\n"));
        assert!(convert("---\n\nBody\n").contains(r#""type":"rule""#));
    }

    #[test]
    fn to_adf_compact_has_no_newlines() {
        let params = AtlassianConvertParams {
            content: "Plain body".to_string(),
            direction: "to-adf".to_string(),
            compact: Some(true),
            validate: None,
            strip_local_ids: None,
        };
        let out = run_convert(&params).unwrap();
        assert!(out.contains("\"type\""));
        assert!(!out.contains('\n'), "compact JSON must not have newlines");
    }

    #[test]
    fn from_adf_returns_markdown() {
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"paragraph","content":[{"type":"text","text":"Hello"}]}]}"#;
        let params = AtlassianConvertParams {
            content: adf.to_string(),
            direction: "from-adf".to_string(),
            compact: None,
            validate: None,
            strip_local_ids: None,
        };
        let out = run_convert(&params).unwrap();
        assert!(out.contains("Hello"));
    }

    #[test]
    fn from_adf_strip_local_ids_flag_plumbed_through() {
        // ADF with a localId on the paragraph. The renderer honours the
        // strip_local_ids option; we just assert it runs without error when
        // the flag is set.
        let adf = r#"{
            "version": 1, "type": "doc",
            "content": [{
                "type": "paragraph",
                "attrs": {"localId": "abc-123"},
                "content": [{"type": "text", "text": "Body"}]
            }]
        }"#;
        let params = AtlassianConvertParams {
            content: adf.to_string(),
            direction: "from-adf".to_string(),
            compact: None,
            validate: None,
            strip_local_ids: Some(true),
        };
        let out = run_convert(&params).unwrap();
        assert!(out.contains("Body"));
    }

    #[test]
    fn from_adf_invalid_json_errors() {
        let params = AtlassianConvertParams {
            content: "not json".to_string(),
            direction: "from-adf".to_string(),
            compact: None,
            validate: None,
            strip_local_ids: None,
        };
        assert!(run_convert(&params).is_err());
    }

    #[test]
    fn unknown_direction_errors() {
        let params = AtlassianConvertParams {
            content: "x".to_string(),
            direction: "sideways".to_string(),
            compact: None,
            validate: None,
            strip_local_ids: None,
        };
        let err = run_convert(&params).unwrap_err();
        assert!(err.to_string().contains("direction"));
    }

    /// Nested blockquotes: converts, but violates the ADF content model.
    const NESTED_QUOTE: &str = "> > nested\n";

    fn to_adf(content: &str, validate: Option<bool>) -> Result<String> {
        run_convert(&AtlassianConvertParams {
            content: content.to_string(),
            direction: "to-adf".to_string(),
            compact: Some(true),
            validate,
            strip_local_ids: None,
        })
    }

    #[test]
    fn to_adf_validates_by_default_like_the_convert_command() {
        let err = to_adf(NESTED_QUOTE, None).unwrap_err().to_string();
        assert!(err.contains("invalid ADF nesting"), "{err}");
        assert!(
            err.contains("`blockquote` cannot be a child of `blockquote`"),
            "{err}"
        );
        assert!(err.contains("at line 1, column 5"), "{err}");
        // The same error, word for word, as `jiraiya convert to-adf`.
        let cli = jfm_to_adf_json(NESTED_QUOTE, true, true).unwrap_err();
        assert_eq!(err, cli.to_string());
        assert_eq!(
            to_adf(NESTED_QUOTE, Some(true)).unwrap_err().to_string(),
            err
        );
    }

    #[test]
    fn to_adf_validates_the_body_of_a_whole_document() {
        let document = "---\ntype: jira\nkey: PROJ-1\n---\n\n> > nested\n";
        let err = to_adf(document, None).unwrap_err().to_string();
        assert!(
            err.contains("`blockquote` cannot be a child of `blockquote`"),
            "{err}"
        );
        // Locations count from the body (the line after the closing `---`),
        // as for every surface that drops frontmatter (`body_to_validated_adf`).
        assert!(err.contains("at line 2, column 5"), "{err}");
    }

    #[test]
    fn to_adf_validate_false_returns_the_unchecked_adf() {
        let out = to_adf(NESTED_QUOTE, Some(false)).unwrap();
        assert_eq!(out.matches(r#""type":"blockquote""#).count(), 2, "{out}");
        assert_eq!(out, jfm_to_adf_json(NESTED_QUOTE, true, false).unwrap());
    }

    #[test]
    fn to_adf_accepts_what_the_validator_allows() {
        // `code` on heading text is valid ADF (#119); validation must not
        // reject it.
        let out = to_adf("## Run `cargo build`\n", None).unwrap();
        assert!(out.contains(r#""type":"heading""#), "{out}");
        assert!(out.contains(r#""type":"code""#), "{out}");
    }

    #[test]
    fn from_adf_ignores_validate() {
        // `validate` is a to-adf option: from-adf renders as before.
        let adf = r#"{"version":1,"type":"doc","content":[{"type":"blockquote","content":[{"type":"blockquote","content":[{"type":"paragraph","content":[{"type":"text","text":"nested"}]}]}]}]}"#;
        let out = run_convert(&AtlassianConvertParams {
            content: adf.to_string(),
            direction: "from-adf".to_string(),
            compact: None,
            validate: Some(true),
            strip_local_ids: None,
        })
        .unwrap();
        assert!(out.contains("nested"), "{out}");
    }

    #[test]
    fn tool_router_registers_atlassian_convert() {
        let router = JiraiyaServer::atlassian_tool_router();
        assert!(router.has_route("atlassian_convert"));
    }

    // ── Tool handler bodies ────────────────────────────────────────

    use rmcp::handler::server::wrapper::Parameters;

    #[tokio::test(flavor = "current_thread")]
    async fn atlassian_convert_handler_to_adf_success() {
        let server = JiraiyaServer::new();
        let result = server
            .atlassian_convert(Parameters(AtlassianConvertParams {
                content: "# Title\n\nBody.".to_string(),
                direction: "to-adf".to_string(),
                compact: None,
                validate: None,
                strip_local_ids: None,
            }))
            .await
            .unwrap();
        assert!(!result.is_error.unwrap_or(false));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn atlassian_convert_handler_invalid_adf_returns_tool_error() {
        let server = JiraiyaServer::new();
        let err = server
            .atlassian_convert(Parameters(AtlassianConvertParams {
                content: NESTED_QUOTE.to_string(),
                direction: "to-adf".to_string(),
                compact: None,
                validate: None,
                strip_local_ids: None,
            }))
            .await
            .unwrap_err();
        assert!(
            err.message.contains("invalid ADF nesting"),
            "{}",
            err.message
        );
        assert!(
            err.message.contains("at line 1, column 5"),
            "{}",
            err.message
        );
    }

    #[tokio::test(flavor = "current_thread")]
    async fn atlassian_convert_handler_invalid_direction_returns_tool_error() {
        let server = JiraiyaServer::new();
        let result = server
            .atlassian_convert(Parameters(AtlassianConvertParams {
                content: "x".to_string(),
                direction: "sideways".to_string(),
                compact: None,
                validate: None,
                strip_local_ids: None,
            }))
            .await;
        let err = result.unwrap_err();
        assert!(err.message.contains("direction"));
    }
}
