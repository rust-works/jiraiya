//! MCP tool handlers for configuration and credential introspection.

use super::truncate::build_truncated_result;
use rmcp::{
    handler::server::wrapper::Parameters, model::CallToolResult, schemars, tool, tool_router,
    ErrorData as McpError,
};
use serde::Deserialize;

use super::error::tool_error;
use super::server::JiraiyaServer;
use super::toolsets::ToolSelectionStatus;

/// Parameters for `atlassian_auth_status`: none of its own; the server adds
/// `profile` and `instance` (issue rust-works/jiraiya#176, see [`super::call_target`]).
#[derive(Debug, Default, Deserialize, schemars::JsonSchema)]
pub struct AtlassianAuthStatusParams {}

#[allow(missing_docs)] // #[tool_router] generates a pub `config_tool_router` fn.
#[tool_router(router = config_tool_router, vis = "pub")]
impl JiraiyaServer {
    /// Reports which Atlassian credential scopes have credentials configured.
    ///
    /// Boolean presence flags only — never returns secret values.
    #[tool(
        description = "Report which Atlassian credential scopes have credentials configured. \
                       Returns credential presence flags, auth_mode (basic, bearer or oauth), and configuration_state only — NEVER includes the email, API \
                       token, PAT, OAuth tokens, or any other secret. For an OAuth login \
                       (`jiraiya login`) `oauth` gives its scopes, when the access token expires and \
                       whether it has, and, when the tokens cannot be refreshed, why \
                       (refresh_unavailable). The instance URL (non-secret) is the one \
                       requests go to, and instance_source says whether `JIRAIYA_INSTANCE` or \
                       `ATLASSIAN_INSTANCE_URL` supplied it; instance_url_error, when present, says why \
                       that URL would be refused (no scheme, a path on a Cloud site, or http://); \
                       configuration_state reports presence only and does not reflect it. Checks local configuration only; it does NOT call the Atlassian \
                       API, read secret files, or run credential helpers to validate the credentials (unlike `jiraiya auth status`, \
                       which signs in and prints the authenticated user). `profiles` lists every \
                       settings.json profile, any of which the Jira and Confluence tools' `profile` \
                       parameter can select; given `profile` or `instance`, the first scope \
                       reports that selection. `settings_error`, present when settings.json \
                       cannot be loaded and so is ignored (its profiles and settings have no \
                       effect), names the file and where the problem is, never its contents. \
                       `mcp_tools`, present when the server is \
                       configured to expose only some of its tools, gives that configuration \
                       (read_only, toolsets, enabled_tools, disabled_tools) and how many \
                       tools are exposed. Read-only. Output is YAML.",
        annotations(
            title = "Show credential status",
            read_only_hint = true,
            destructive_hint = false,
            idempotent_hint = true,
            open_world_hint = false
        )
    )]
    pub async fn atlassian_auth_status(
        &self,
        Parameters(_params): Parameters<AtlassianAuthStatusParams>,
    ) -> Result<CallToolResult, McpError> {
        let status = crate::atlassian::auth::status();
        auth_status_result(&status, self.tool_access.status().as_ref())
    }
}

/// Formats the presence-only credential report shared with the handler,
/// followed by the server's tool selection when one is configured
/// (rust-works/jiraiya#441).
fn auth_status_result(
    status: &crate::atlassian::auth::AuthStatus,
    tools: Option<&ToolSelectionStatus>,
) -> Result<CallToolResult, McpError> {
    #[derive(serde::Serialize)]
    struct WithTools<'a> {
        #[serde(flatten)]
        status: &'a crate::atlassian::auth::AuthStatus,
        mcp_tools: &'a ToolSelectionStatus,
    }
    let yaml = match tools {
        Some(mcp_tools) => serde_norway::to_string(&WithTools { status, mcp_tools }),
        None => serde_norway::to_string(status),
    }
    .map_err(|e| tool_error(anyhow::anyhow!("Failed to serialize auth status: {e}")))?;
    Ok(build_truncated_result(yaml))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn atlassian_auth_status_params_accepts_empty_object() {
        let _p: AtlassianAuthStatusParams = serde_json::from_str("{}").unwrap();
    }
    #[test]
    fn auth_status_formats_pat_and_conflict_without_resolving_secrets() {
        use crate::atlassian::auth::{
            status_from, ATLASSIAN_API_TOKEN, ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT,
        };
        use crate::test_support::env::MapEnv;
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://self.example")
            .with(ATLASSIAN_PAT, "never-return-pat");
        for (env, expected) in [
            (env.clone(), "configured"),
            (
                env.with(ATLASSIAN_API_TOKEN, "never-return-api-token"),
                "conflict",
            ),
        ] {
            let result = auth_status_result(&status_from(&env), None).unwrap();
            let text = serde_json::to_string(&result).unwrap();
            assert!(text.contains("has_pat: true"));
            assert!(text.contains(expected));
            assert!(!text.contains("never-return"));
            assert!(!text.contains("mcp_tools"));
            assert!(!text.contains("settings_error"));
        }
    }

    /// rust-works/jiraiya#606: an OAuth login is reported without its tokens.
    #[test]
    fn auth_status_reports_an_oauth_login_without_its_tokens() {
        use crate::atlassian::auth::{status_from, ATLASSIAN_INSTANCE_URL};
        use crate::test_support::env::MapEnv;
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://example.atlassian.net")
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "never-return-access")
            .with("ATLASSIAN_OAUTH_REFRESH_TOKEN", "never-return-refresh")
            .with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-1")
            .with("ATLASSIAN_OAUTH_SCOPES", "read:jira-work")
            .with("JIRAIYA_OAUTH_CLIENT_SECRET", "never-return-secret");
        let result = auth_status_result(&status_from(&env), None).unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        let parsed: serde_norway::Value = serde_norway::from_str(&text).unwrap();
        let scope = &parsed["scopes"][0];
        assert_eq!(scope["auth_mode"].as_str(), Some("oauth"));
        assert_eq!(scope["configuration_state"].as_str(), Some("configured"));
        assert_eq!(scope["oauth"]["has_refresh_token"].as_bool(), Some(true));
        assert_eq!(scope["oauth"]["scopes"][0].as_str(), Some("read:jira-work"));
        assert!(!text.contains("never-return"), "{text}");
    }

    /// rust-works/jiraiya#441: a configured tool selection follows the
    /// credential report.
    #[test]
    fn auth_status_reports_the_tool_selection() {
        use crate::atlassian::auth::status_from;
        use crate::mcp::toolsets::ToolSelection;
        use crate::test_support::env::MapEnv;
        let tools = ToolSelectionStatus {
            selection: ToolSelection {
                read_only: true,
                ..ToolSelection::default()
            },
            exposed: 3,
            total: 5,
        };
        let result = auth_status_result(&status_from(&MapEnv::new()), Some(&tools)).unwrap();
        let text = result.content[0].as_text().unwrap().text.clone();
        let parsed: serde_norway::Value = serde_norway::from_str(&text).unwrap();
        assert!(parsed["scopes"].is_sequence(), "{text}");
        assert_eq!(parsed["mcp_tools"]["read_only"].as_bool(), Some(true));
        assert_eq!(parsed["mcp_tools"]["exposed"].as_u64(), Some(3));
        assert_eq!(parsed["mcp_tools"]["total"].as_u64(), Some(5));
    }
}
