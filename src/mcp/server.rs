//! MCP server setup: tool router composition and protocol capabilities.

use std::collections::BTreeMap;
use std::sync::Arc;

use rmcp::{
    handler::server::router::tool::ToolRouter,
    model::{
        CallToolResponse, CallToolResult, ContentBlock as Content, GetPromptRequestParams,
        GetPromptResponse, Implementation, ListPromptsResult, ListResourceTemplatesResult,
        ListResourcesResult, PaginatedRequestParams, ProtocolVersion, ReadResourceRequestParams,
        ReadResourceResponse, ServerCapabilities, ServerConfig,
    },
    service::RequestContext,
    tool_handler, ErrorData as McpError, RoleServer, ServerHandler,
};

use super::call_target;
use super::cancel;
use super::catalogue_cache::CatalogueCache;
use super::params_check;
use super::pasted_url;
use super::prompts;
use super::resources;
use super::toolsets::{ToolAccess, ToolSelection};
use super::warnings_yaml::{notes_block, warnings_block};
use crate::atlassian::{auth, warnings};
use crate::request_log;

/// The jiraiya MCP server.
///
/// All tool handlers are defined on this struct via `#[tool_router]` in
/// submodules under `src/mcp/`. Routers are combined in [`Self::new`].
#[derive(Clone)]
pub struct JiraiyaServer {
    /// Combined tool router.
    pub tool_router: ToolRouter<Self>,
    /// Shared TTL-bounded cache for near-static JIRA catalogue API responses.
    /// Wrapped in `Arc` so cloning the server stays cheap (rmcp clones the
    /// handler per request).
    pub catalogue_cache: Arc<CatalogueCache>,
    /// The tool selection the server was built with and the tools it hides
    /// (rust-works/jiraiya#441); empty for [`Self::new`].
    pub tool_access: Arc<ToolAccess>,
}

impl Default for JiraiyaServer {
    fn default() -> Self {
        Self::new()
    }
}

impl JiraiyaServer {
    /// Constructs a new server with all tool routers combined.
    pub fn new() -> Self {
        let mut tool_router = Self::jira_tool_router()
            + Self::jira_core_tool_router()
            + Self::jira_board_tool_router()
            + Self::jira_bulk_tool_router()
            + Self::jira_clone_tool_router()
            + Self::jira_dashboard_tool_router()
            + Self::jira_epic_tool_router()
            + Self::jira_field_tool_router()
            + Self::jira_filter_tool_router()
            + Self::jira_filter_share_tool_router()
            + Self::jira_group_role_tool_router()
            + Self::jira_jql_tool_router()
            + Self::jira_project_tool_router()
            + Self::jira_archive_tool_router()
            + Self::jira_property_tool_router()
            + Self::jira_scheme_tool_router()
            + Self::jira_screen_tool_router()
            + Self::jira_form_tool_router()
            + Self::jira_sprint_report_tool_router()
            + Self::jira_time_in_status_tool_router()
            + Self::jira_timesheet_tool_router()
            + Self::jira_workflow_screen_tool_router()
            + Self::jira_workflow_write_tool_router()
            + Self::jira_workflow_scheme_write_tool_router()
            + Self::confluence_tool_router()
            + Self::confluence_analytics_tool_router()
            + Self::confluence_blog_tool_router()
            + Self::confluence_property_tool_router()
            + Self::confluence_space_tool_router()
            + Self::confluence_state_tool_router()
            + Self::confluence_bulk_tool_router()
            + Self::confluence_content_item_tool_router()
            + Self::confluence_push_tool_router()
            + Self::confluence_template_tool_router()
            + Self::patch_tool_router()
            + Self::atlassian_tool_router()
            + Self::atlassian_search_tool_router()
            + Self::atlassian_activity_tool_router()
            + Self::config_tool_router()
            + Self::log_tool_router();
        // Every Jira and Confluence tool takes `profile` and `instance`
        // (rust-works/jiraiya#176), and every tool refuses arguments it does not take (#153);
        // say both in the advertised schema, which `call_tool` then checks
        // against. The parameters go in first, so the closed schema has them.
        for route in tool_router.map.values_mut() {
            let schema = Arc::make_mut(&mut route.attr.input_schema);
            if call_target::takes_target(&route.attr.name) {
                call_target::add_target_parameters(schema);
            }
            // Keys and IDs also take a URL (rust-works/jiraiya#440).
            pasted_url::describe_parameters(&route.attr.name, schema);
            params_check::close_input_schema(schema);
        }

        let total = tool_router.map.len();
        Self {
            tool_router,
            catalogue_cache: Arc::new(CatalogueCache::default()),
            tool_access: Arc::new(ToolAccess {
                total,
                ..ToolAccess::default()
            }),
        }
    }

    /// Constructs a server exposing only the tools `selection` selects
    /// (rust-works/jiraiya#441). The tools it hides are removed from the
    /// router, so they are neither listed nor dispatched, and a call to one is
    /// refused with the reason (see [`ToolAccess::refusal`]).
    ///
    /// # Errors
    ///
    /// When `selection` names a toolset or tool that does not exist.
    pub fn with_tool_selection(selection: &ToolSelection) -> anyhow::Result<Self> {
        let mut server = Self::new();
        let tools: Vec<(String, bool)> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| {
                let read_only = tool
                    .annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
                    == Some(true);
                (tool.name.into_owned(), read_only)
            })
            .collect();
        let hidden = selection.hidden_tools(&tools)?;
        for name in hidden.keys() {
            server.tool_router.remove_route(name);
        }
        server.tool_access = Arc::new(ToolAccess {
            selection: selection.clone(),
            hidden,
            total: tools.len(),
        });
        Ok(server)
    }
}

// `ServerHandler`'s methods are `async fn` in the trait (rmcp, an external
// crate), so an impl can't drop `async` even where a given method never
// awaits — that also covers the `#[tool_handler]` macro's own generated
// method, which this lint can't see into.
#[allow(clippy::unused_async_trait_impl)]
#[tool_handler(router = self.tool_router)]
impl ServerHandler for JiraiyaServer {
    /// Routes an MCP tool call, scoping a task-local request-log context
    /// (`source = mcp`, the tool name) around the dispatch so any HTTP the tool
    /// issues correlates to it, and appending one invocation record per call.
    ///
    /// The warnings the call reports about content it drops (see
    /// [`warnings`]) are returned in band, after the tool's own content: the client
    /// cannot see the server's stderr.
    ///
    /// Mirrors the dispatch the `#[tool_handler]` macro would otherwise
    /// generate; defining it here makes the macro skip its own `call_tool`.
    ///
    /// An argument the tool's input schema does not declare is refused before
    /// the tool runs (#153), as a tool error like rmcp's own argument errors,
    /// so a misspelled option such as `dryRun` cannot be silently dropped.
    ///
    /// A tool that fails while it runs is answered the same way, with a
    /// result marked `isError` (#152; see `tool_failure_as_result`), so the
    /// model can read the error and correct itself. Only a call to a tool
    /// that does not exist, or a cancelled one, is a JSON-RPC error.
    ///
    /// A Jira or Confluence tool's `profile` and `instance` arguments (rust-works/jiraiya#176)
    /// are taken out of the call and checked first; the tool then runs with
    /// the selection they make, and its result names it in a last content
    /// block (see [`call_target`]).
    ///
    /// A tool the server's tool selection hides (rust-works/jiraiya#441) is
    /// refused the same way, with the reason, before anything else.
    ///
    /// A call that changes nothing on the site is dropped as soon as the
    /// client cancels it (rust-works/jiraiya#506; see
    /// `cancel::changes_nothing_on_site`). Any other call runs on, and
    /// stops only where its tool chooses to.
    async fn call_tool(
        &self,
        mut request: rmcp::model::CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let tool = request.name.to_string();
        // Capture the arguments as received, before pasted-URL resolution
        // rewrites keys/IDs or target extraction removes `profile`/`instance`,
        // so both normal and refused calls log what the caller asked for.
        let raw_arguments: BTreeMap<String, serde_json::Value> = request
            .arguments
            .as_ref()
            .map(|args| args.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
            .unwrap_or_default();
        let registered = self.tool_router.get(&tool);
        let rejection = self.tool_access.refusal(&tool).or_else(|| {
            registered.and_then(|attr| {
                params_check::unknown_arguments_error(
                    &tool,
                    &attr.input_schema,
                    request.arguments.as_ref(),
                )
            })
        });
        // Keys and IDs given as URLs become the bare values the tool takes
        // (rust-works/jiraiya#440); the URLs are checked against the site
        // once the call's credentials are loaded.
        let (rejection, pasted) = match (rejection, registered) {
            (None, Some(attr)) => match pasted_url::resolve_arguments(
                &tool,
                &attr.input_schema,
                request.arguments.as_mut(),
            ) {
                Ok(pasted) => (None, pasted),
                Err(message) => (Some(message), Vec::new()),
            },
            (rejection, _) => (rejection, Vec::new()),
        };
        // Settled before the arguments move into the dispatch
        // (rust-works/jiraiya#506).
        let droppable = registered
            .is_some_and(|attr| cancel::changes_nothing_on_site(attr, request.arguments.as_ref()));
        let registered = registered.is_some();
        let target = if registered && call_target::takes_target(&tool) {
            call_target::take_target(request.arguments.as_mut())
        } else {
            Ok(auth::CallTarget::default())
        };
        let ctx = request_log::RequestLogContext::mcp(tool.clone());
        let cancelled = context.ct.clone();
        let task_call = cancel::TaskCall::new(&context);
        let noted = task_call.clone();
        request_log::CTX
            .scope(ctx, async move {
                let started = std::time::Instant::now();
                let target = target.and_then(|target| {
                    let checked = if target.is_empty() || rejection.is_some() {
                        None
                    } else {
                        Some(call_target::check(&target)?)
                    };
                    Ok((target, checked))
                });
                let (result, reported, noted_done, checked) = match (rejection, target) {
                    (Some(message), _) | (None, Err(message)) => {
                        let result = CallToolResult::error(vec![Content::text(message)]);
                        (Ok(result.into()), Vec::new(), Vec::new(), None)
                    }
                    (None, Ok((target, checked))) => {
                        let tcc = rmcp::handler::server::tool::ToolCallContext::new(
                            self, request, context,
                        );
                        let stop = task_call.clone();
                        let dispatch = self.tool_router.call(tcc);
                        let dispatch = async move {
                            if !droppable {
                                return dispatch.await;
                            }
                            // Dropped once cancelled, so no further page is
                            // asked for.
                            stop.unless_cancelled(dispatch).await.unwrap_or_else(|| {
                                Err(cancel::cancelled_error_with(cancel::READ_STOPPED))
                            })
                        };
                        let call = auth::with_call_target(
                            target,
                            cancel::with_task_call(
                                task_call,
                                // Boxed: the scope would make this
                                // future too large to keep inline.
                                Box::pin(crate::atlassian::pasted_url::with_pasted_urls(
                                    pasted, dispatch,
                                )),
                            ),
                        );
                        let (result, reported, noted_done) =
                            warnings::collect_with_notes(call).await;
                        (
                            tool_failure_as_result(result, registered),
                            reported,
                            noted_done,
                            checked,
                        )
                    }
                };
                // rmcp drops a cancelled call's response, so the record is
                // where what it did (a task's ID, how far a download got) is
                // kept (rust-works/jiraiya#417).
                let (exit_code, error) = if cancelled.is_cancelled() {
                    (
                        CANCELLED_EXIT_CODE,
                        Some(cancelled_invocation_error(&result, noted.note())),
                    )
                } else {
                    let error = invocation_error(&result);
                    (i32::from(error.is_some()), error)
                };
                request_log::record_invocation(request_log::InvocationOutcome {
                    command: vec![tool],
                    command_line: Vec::new(),
                    mcp_arguments: raw_arguments,
                    exit_code,
                    error,
                    duration: started.elapsed(),
                    context: checked
                        .as_ref()
                        .map(call_target::log_context)
                        .unwrap_or_default(),
                });
                let result = match &checked {
                    Some(checked) => with_target(result, checked),
                    None => result,
                };
                with_notes(with_warnings(result, &reported), &noted_done)
            })
            .await
    }

    fn get_info(&self) -> ServerConfig {
        let mut instructions = String::from(
            "jiraiya MCP server. Provides tools to read, search and write Jira \
             issues and Confluence pages as JFM (JIRA-Flavoured Markdown), \
             and to search the local request log. Resources expose \
             URI-addressable content via `jira://`, `confluence://`, and \
             `jiraiya://` (e.g. `jiraiya://specs/jfm` for the \
             JIRA-Flavoured Markdown reference — fetch before writing JIRA or \
             Confluence content). Read `jiraiya://specs/ai-workflow` before \
             the first change.",
        );
        if let Some(selection) = self.tool_access.instructions() {
            instructions.push(' ');
            instructions.push_str(&selection);
        }
        ServerConfig::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .enable_prompts()
                .build(),
        )
        .with_server_info(Implementation::new(
            "jiraiya-mcp",
            env!("CARGO_PKG_VERSION"),
        ))
        // A preference, not a ceiling: rmcp answers `initialize` with the
        // version the client asked for when it can, and otherwise with this
        // one. `LATEST` has no `initialize` handshake, so rmcp falls back to
        // the newest supported version that has one, rather than the oldest.
        .with_protocol_version(ProtocolVersion::LATEST)
        .with_instructions(instructions)
    }

    /// The prompts whose tools the server's tool selection exposes
    /// (rust-works/jiraiya#455).
    async fn list_prompts(
        &self,
        _request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListPromptsResult, McpError> {
        Ok(prompts::list_prompts_result(&self.tool_access))
    }

    async fn get_prompt(
        &self,
        request: GetPromptRequestParams,
        _: RequestContext<RoleServer>,
    ) -> Result<GetPromptResponse, McpError> {
        prompts::get_prompt_result(&self.tool_access, &request.name, request.arguments.as_ref())
            .map(Into::into)
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, McpError> {
        let mut result = resources::list_resources_result();
        result
            .resources
            .retain(|resource| self.tool_access.resource_refusal(&resource.uri).is_none());
        Ok(result)
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        let mut result = resources::list_resource_templates_result();
        result.resource_templates.retain(|template| {
            self.tool_access
                .resource_refusal(&template.uri_template)
                .is_none()
        });
        Ok(result)
    }

    /// Reads a `jira://`, `confluence://` or `jiraiya://` resource. A
    /// `jira://` or `confluence://` resource is refused when the server's tool
    /// selection hides the read tool it stands in for
    /// (rust-works/jiraiya#441). A cancelled read sends no further request
    /// (rust-works/jiraiya#506).
    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        if let Some(refusal) = self.tool_access.resource_refusal(&uri) {
            return Err(resources::not_found(&uri, refusal));
        }
        let parsed =
            resources::ResourceUri::parse(&uri).map_err(|err| resources::not_found(&uri, err))?;
        cancel::cancellable(&context.ct, async {
            resources::read_resource(&parsed, &uri)
                .await
                .map(Into::into)
                .map_err(|err| resources::read_error(&uri, err))
        })
        .await
    }
}

/// Turns a tool's failure into a tool error result (`isError: true`) whose
/// text is the error's message (with its `data`, if any), as the MCP
/// specification asks of a tool execution error (#152).
///
/// For a `registered` tool the router only fails when the tool's handler or
/// one of its argument extractors did, so every such error is the tool's.
/// The router's error for a tool that is not registered (`tool not found`)
/// is a protocol error and is returned as it is, and so is the error of a
/// cancelled request ([`cancel::is_cancelled_error`]), which is about the
/// request rather than the tool.
fn tool_failure_as_result(
    result: Result<CallToolResponse, McpError>,
    registered: bool,
) -> Result<CallToolResponse, McpError> {
    match result {
        Err(err) if registered && !cancel::is_cancelled_error(&err) => {
            let mut text = err.message.into_owned();
            match err.data {
                Some(serde_json::Value::String(data)) => {
                    text = format!("{}\n\n{data}", text.trim_end());
                }
                Some(data) => text = format!("{}\n\n{data:#}", text.trim_end()),
                None => {}
            }
            Ok(CallToolResult::error(vec![Content::text(text)]).into())
        }
        other => other,
    }
}

/// Adds the `warnings` a tool call reported to its result: a last content
/// block holding a YAML `warnings:` list, after the tool's own content (or
/// error message, for a tool error result), which is left as it is. A call
/// answered with a protocol error carries them at the end of its message.
fn with_warnings(
    result: Result<CallToolResponse, McpError>,
    warnings: &[String],
) -> Result<CallToolResponse, McpError> {
    if warnings.is_empty() {
        return result;
    }
    let block = warnings_block(warnings);
    match result {
        Ok(CallToolResponse::Complete(mut done)) => {
            done.content.push(Content::text(block));
            Ok(CallToolResponse::Complete(done))
        }
        // This server's tools complete their calls; the warnings are logged.
        Ok(other) => Ok(other),
        Err(mut err) => {
            err.message = format!("{}\n\n{block}", err.message.trim_end()).into();
            Err(err)
        }
    }
}

/// Adds the `notes` of what a tool call did, such as its uploads, to its
/// result: a last content block holding a YAML `notes:` list, after any
/// `warnings`. A failed call carries them too, as what it did stays done.
fn with_notes(
    result: Result<CallToolResponse, McpError>,
    notes: &[String],
) -> Result<CallToolResponse, McpError> {
    if notes.is_empty() {
        return result;
    }
    let block = notes_block(notes);
    match result {
        Ok(CallToolResponse::Complete(mut done)) => {
            done.content.push(Content::text(block));
            Ok(CallToolResponse::Complete(done))
        }
        // This server's tools complete their calls; the notes are logged.
        Ok(other) => Ok(other),
        Err(mut err) => {
            err.message = format!("{}\n\n{block}", err.message.trim_end()).into();
            Err(err)
        }
    }
}

/// Names the profile and site a call selected (rust-works/jiraiya#176) in its result: a last
/// content block holding a YAML `target:` mapping, after the tool's own
/// content (or error message, for a tool error result), which is left as it
/// is. A call answered with a protocol error carries it at the end of its
/// message.
fn with_target(
    result: Result<CallToolResponse, McpError>,
    target: &auth::CheckedCallTarget,
) -> Result<CallToolResponse, McpError> {
    let block = call_target::target_block(target);
    match result {
        Ok(CallToolResponse::Complete(mut done)) => {
            done.content.push(Content::text(block));
            Ok(CallToolResponse::Complete(done))
        }
        Ok(other) => Ok(other),
        Err(mut err) => {
            err.message = format!("{}\n\n{block}", err.message.trim_end()).into();
            Err(err)
        }
    }
}

/// The exit code an invocation record gives a tool call the client
/// cancelled: 130, as for a command stopped by Ctrl-C (SIGINT), so that
/// `exit_code:130` finds cancelled calls and `exit_code:1` real failures.
pub const CANCELLED_EXIT_CODE: i32 = 130;

/// The invocation record's error for a call the client cancelled: the
/// cancellation error the call ended with, or `request cancelled` with the
/// call's error, or else with the `note` of what the cancellation left
/// running ([`cancel::TaskCall::note`]). A result is not recorded: it can
/// be large, and is the content the call read.
fn cancelled_invocation_error(
    result: &Result<CallToolResponse, McpError>,
    note: Option<String>,
) -> String {
    if let Err(err) = result {
        if cancel::is_cancelled_error(err) {
            return err.to_string();
        }
    }
    match invocation_error(result).or(note) {
        Some(detail) => format!("request cancelled: {detail}"),
        None => "request cancelled".to_string(),
    }
}

/// The error a tool call is logged with: a protocol error, or a tool error
/// result (`isError`), as rmcp returns an argument the tool refused,
/// [`params_check`] an argument it does not take and
/// [`tool_failure_as_result`] a tool that failed. `None` when the call
/// succeeded.
fn invocation_error(result: &Result<CallToolResponse, McpError>) -> Option<String> {
    match result {
        Err(err) => Some(err.to_string()),
        Ok(CallToolResponse::Complete(result)) if result.is_error == Some(true) => Some(
            result
                .content
                .iter()
                .filter_map(|block| block.as_text().map(|text| text.text.as_str()))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        Ok(_) => None,
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    /// The text of each content block of a completed call; none for a call
    /// that did not complete.
    fn texts(response: &CallToolResponse) -> Vec<String> {
        let CallToolResponse::Complete(done) = response else {
            return Vec::new();
        };
        done.content
            .iter()
            .map(|block| block.as_text().unwrap().text.clone())
            .collect()
    }

    /// Whether `response` is a completed call marked `isError`.
    fn is_error_result(response: &CallToolResponse) -> bool {
        matches!(response, CallToolResponse::Complete(done) if done.is_error == Some(true))
    }

    #[test]
    fn a_call_that_did_not_complete_is_passed_through() {
        let pending = Ok(CallToolResponse::InputRequired(
            rmcp::model::InputRequiredResult::new(None, Some("state".to_string())),
        ));
        let response = with_warnings(pending, &["dropped x".to_string()]).unwrap();
        assert!(matches!(response, CallToolResponse::InputRequired(_)));
        assert!(texts(&response).is_empty());
    }

    #[test]
    fn warnings_follow_the_tools_own_content() {
        let result: Result<CallToolResponse, McpError> = Ok(CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![Content::text("{\"a\": 1}")]),
        ));
        let warnings = ["An image has no title, so \"t\" is dropped".to_string()];
        let texts = texts(&with_warnings(result, &warnings).unwrap());
        assert_eq!(texts[0], "{\"a\": 1}");
        let parsed: serde_norway::Value = serde_norway::from_str(&texts[1]).unwrap();
        assert_eq!(
            parsed["warnings"][0].as_str(),
            Some("An image has no title, so \"t\" is dropped")
        );
        assert_eq!(texts.len(), 2);
    }

    #[test]
    fn a_failed_call_carries_its_warnings_in_the_message() {
        let result = Err(McpError::internal_error("validation failed\n", None));
        let err = with_warnings(result, &["dropped x".to_string()]).unwrap_err();
        assert_eq!(
            err.message,
            "validation failed\n\nwarnings:\n- \"dropped x\"\n"
        );
    }

    /// rust-works/jiraiya#176: the selection a call made is named after its
    /// result, or at the end of a protocol error's message; a call that did
    /// not complete is passed through.
    #[test]
    fn the_target_follows_the_result_or_the_error() {
        let target = auth::CheckedCallTarget {
            profile: Some("work".to_string()),
            instance_url: None,
        };
        let done: Result<CallToolResponse, McpError> = Ok(CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![Content::text("{\"a\": 1}")]),
        ));
        let response = with_target(done, &target).unwrap();
        assert_eq!(
            texts(&response),
            ["{\"a\": 1}", "target:\n  profile: work\n"]
        );

        let failed = Err(McpError::internal_error("it failed\n", None));
        let err = with_target(failed, &target).unwrap_err();
        assert_eq!(err.message, "it failed\n\ntarget:\n  profile: work\n");

        let pending = Ok(CallToolResponse::InputRequired(
            rmcp::model::InputRequiredResult::new(None, Some("state".to_string())),
        ));
        let response = with_target(pending, &target).unwrap();
        assert!(matches!(response, CallToolResponse::InputRequired(_)));
    }

    /// Issue #152: a failure while a tool runs is a tool error result, with
    /// the message (and any `data`) as its text, not a JSON-RPC error.
    #[test]
    fn a_registered_tools_failure_becomes_a_tool_error_result() {
        let failed = Err(McpError::internal_error(
            "Invalid direction\n  Caused by: x",
            None,
        ));
        let response = tool_failure_as_result(failed, true).unwrap();
        assert!(is_error_result(&response), "{response:?}");
        assert_eq!(texts(&response), ["Invalid direction\n  Caused by: x"]);

        let with_data = Err(McpError::invalid_params(
            "bad input\n",
            Some(serde_json::json!({"field": "x"})),
        ));
        let response = tool_failure_as_result(with_data, true).unwrap();
        assert_eq!(texts(&response), ["bad input\n\n{\n  \"field\": \"x\"\n}"]);

        let with_text = Err(McpError::invalid_params(
            "bad input",
            Some(serde_json::json!("line 1\nline 2")),
        ));
        let response = tool_failure_as_result(with_text, true).unwrap();
        assert_eq!(texts(&response), ["bad input\n\nline 1\nline 2"]);

        // Only the cancellation error itself is passed through: the same
        // message under another code is the tool's.
        let other = Err(McpError::invalid_params("request cancelled", None));
        let response = tool_failure_as_result(other, true).unwrap();
        assert_eq!(texts(&response), ["request cancelled"]);
    }

    /// Issue #152: an unknown tool and a cancelled call stay JSON-RPC
    /// errors, and a result is passed through as it is.
    #[test]
    fn protocol_errors_and_results_are_passed_through() {
        let not_found = || Err(McpError::invalid_params("tool not found", None));
        let err = tool_failure_as_result(not_found(), false).unwrap_err();
        assert_eq!(err.message, "tool not found");
        let cancelled = Err(cancel::cancelled_error());
        let err = tool_failure_as_result(cancelled, true).unwrap_err();
        assert_eq!(err.message, "request cancelled");
        let ok: Result<CallToolResponse, McpError> =
            Ok(CallToolResult::success(vec![Content::text("done")]).into());
        assert_eq!(texts(&tool_failure_as_result(ok, true).unwrap()), ["done"]);
    }

    /// Issue #152: a tool error result carries the warnings after its
    /// message, as a successful one does after its content.
    #[test]
    fn a_tool_error_result_carries_its_warnings_after_the_message() {
        let failed = Err(McpError::internal_error("validation failed", None));
        let result = tool_failure_as_result(failed, true);
        let response = with_warnings(result, &["dropped x".to_string()]).unwrap();
        assert!(is_error_result(&response), "{response:?}");
        assert_eq!(
            texts(&response),
            ["validation failed", "warnings:\n- \"dropped x\"\n"]
        );
    }

    #[test]
    fn notes_follow_the_warnings_and_are_not_warnings() {
        let ok: Result<CallToolResponse, McpError> = Ok(CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![Content::text("done")]),
        ));
        let response = with_warnings(ok, &["w".to_string()]);
        let response = with_notes(response, &["uploaded".to_string()]).unwrap();
        assert!(!is_error_result(&response), "{response:?}");
        assert_eq!(
            texts(&response),
            ["done", "warnings:\n- \"w\"\n", "notes:\n- \"uploaded\"\n"]
        );

        let failed = Err(McpError::internal_error("refused", None));
        let err = with_notes(failed, &["uploaded".to_string()]).unwrap_err();
        assert_eq!(err.message, "refused\n\nnotes:\n- \"uploaded\"\n");
    }

    #[test]
    fn without_warnings_a_result_is_unchanged() {
        let ok: Result<CallToolResponse, McpError> = Ok(CallToolResponse::Complete(
            rmcp::model::CallToolResult::success(vec![Content::text("x")]),
        ));
        assert_eq!(texts(&with_warnings(ok, &[]).unwrap()), ["x"]);
        let err = with_warnings(Err(McpError::internal_error("e", None)), &[]).unwrap_err();
        assert_eq!(err.message, "e");
    }

    #[test]
    fn server_info_advertises_tools_and_resources_capability() {
        let server = JiraiyaServer::new();
        let info = server.get_info();
        assert!(info.capabilities.tools.is_some());
        assert!(info.capabilities.resources.is_some());
        assert!(info.capabilities.prompts.is_some());
        assert_eq!(info.server_info.name, "jiraiya-mcp");
        assert_eq!(info.server_info.version, env!("CARGO_PKG_VERSION"));
        // Issue #88: the instructions still described omni-dev's git tools.
        let instructions = info.instructions.unwrap();
        assert!(instructions.contains("Confluence"), "{instructions}");
        assert!(!instructions.contains("git"), "{instructions}");
        assert!(!instructions.contains("commit"), "{instructions}");
    }

    /// Issue #221: the server pinned 2024-11-05, which rmcp also uses as the
    /// `initialize` fallback, so a client asking for a newer revision with no
    /// handshake was answered with the oldest one.
    #[test]
    fn initialize_without_a_handshake_version_falls_back_to_the_newest() {
        let server = JiraiyaServer::new();
        for requested in [
            ProtocolVersion::V_2026_07_28,
            serde_json::from_value(serde_json::json!("2099-01-01")).unwrap(),
        ] {
            let request = rmcp::model::InitializeRequestParams::new(
                rmcp::model::ClientCapabilities::default(),
                Implementation::new("test", "0.0.0"),
            )
            .with_protocol_version(requested.clone());
            let result = server.negotiate_initialize(&request).unwrap();
            assert_eq!(
                result.protocol_version,
                ProtocolVersion::LATEST_WITH_INITIALIZE,
                "requested {requested}"
            );
        }
    }

    /// Every tool that deletes, removes or revokes takes an optional `confirm`
    /// boolean that defaults to `false`, and says so in its description
    /// (ADR-0007). Each can be previewed with `dry_run` too, and says that as
    /// well (rust-works/jiraiya#541).
    #[test]
    fn every_destructive_tool_requires_confirm() {
        let server = JiraiyaServer::new();
        let destructive: Vec<_> = server
            .tool_router
            .list_all()
            .into_iter()
            .filter(|tool| {
                tool.name
                    .split('_')
                    .any(|word| matches!(word, "delete" | "remove" | "revoke" | "purge"))
            })
            .collect();
        // Guard against the filter silently matching nothing.
        assert!(destructive.len() >= 17, "found {}", destructive.len());

        for tool in destructive {
            let schema = serde_json::to_value(&*tool.input_schema).unwrap();
            assert_eq!(
                schema["properties"]["confirm"]["type"], "boolean",
                "{} has no boolean `confirm` parameter",
                tool.name
            );
            // rust-works/jiraiya#489: a required `confirm` failed a dry run,
            // and a call without it, with serde's "missing field" error
            // instead of the refusal, so it is optional and defaults to
            // `false`.
            let required = schema["required"]
                .as_array()
                .is_some_and(|required| required.iter().any(|name| name == "confirm"));
            assert!(
                !required && schema["properties"]["confirm"]["default"] == false,
                "{}'s `confirm` must be optional and default to `false`",
                tool.name
            );
            assert!(
                tool.description
                    .as_deref()
                    .is_some_and(|description| description.contains("confirm: true")),
                "{} does not mention `confirm: true` in its description",
                tool.name
            );
            assert_eq!(
                schema["properties"]["dry_run"]["type"], "boolean",
                "{} has no boolean `dry_run` parameter",
                tool.name
            );
            assert!(
                schema["properties"]["dry_run"]["default"] == false
                    && tool
                        .description
                        .as_deref()
                        .is_some_and(|description| description.contains("dry_run: true")),
                "{}'s `dry_run` must default to `false` and be in its description",
                tool.name
            );
        }
    }

    /// Collects every `description` in a schema, nested properties and
    /// definitions included, with the path to it.
    fn collect_descriptions(
        path: &str,
        schema: &serde_json::Value,
        out: &mut Vec<(String, String)>,
    ) {
        match schema {
            serde_json::Value::Object(map) => {
                for (key, value) in map {
                    match (key.as_str(), value) {
                        ("description", serde_json::Value::String(text)) => {
                            out.push((path.to_string(), text.clone()));
                        }
                        _ => collect_descriptions(&format!("{path}/{key}"), value, out),
                    }
                }
            }
            serde_json::Value::Array(items) => {
                for (index, value) in items.iter().enumerate() {
                    collect_descriptions(&format!("{path}/{index}"), value, out);
                }
            }
            _ => {}
        }
    }

    /// rust-works/jiraiya#556: a parameter's description is its doc comment, so
    /// one that began mid-sentence ("return the would-be request ...") reached
    /// the agent without its opening words. Every tool description and every
    /// description in a tool's input schema starts with a capital letter, a
    /// digit or a backtick (a quoted name or value). Resource and prompt
    /// descriptions are not tool schemas and are not walked here.
    #[test]
    fn every_description_starts_a_sentence() {
        let server = JiraiyaServer::new();
        let tools = server.tool_router.list_all();
        let mut descriptions = Vec::new();
        for tool in &tools {
            let name = tool.name.as_ref();
            descriptions.extend(
                tool.description
                    .as_deref()
                    .map(|text| (name.to_string(), text.to_string())),
            );
            let schema = serde_json::Value::Object((*tool.input_schema).clone());
            collect_descriptions(name, &schema, &mut descriptions);
        }
        // Guard against the walk silently finding nothing: every tool has a
        // description, and its parameters have more.
        assert!(
            descriptions.len() > 2 * tools.len(),
            "found {} descriptions for {} tools",
            descriptions.len(),
            tools.len()
        );

        let bad: Vec<_> = descriptions
            .iter()
            .filter(|(_, text)| {
                !text
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_uppercase() || c.is_ascii_digit() || c == '`')
            })
            .collect();
        assert!(
            bad.is_empty(),
            "descriptions that do not start with a capital letter, a digit or a backtick \
             (a doc comment that begins mid-sentence loses its opening words): {bad:#?}"
        );
    }

    /// The tools that never leave the machine, so the only ones whose
    /// `openWorldHint` is `false`.
    const OFFLINE_TOOLS: [&str; 3] = ["atlassian_convert", "atlassian_auth_status", "log_search"];

    /// Every tool carries all five MCP annotations, and they agree with what
    /// its name and parameters say it does (#177): a new tool cannot ship
    /// without them, nor a delete or a `confirm` tool without
    /// `destructiveHint`.
    #[test]
    fn every_tool_is_annotated() {
        let server = JiraiyaServer::new();
        let tools = server.tool_router.list_all();
        let mut titles = std::collections::HashSet::new();
        let (mut read_only, mut destructive) = (0, 0);

        for tool in &tools {
            let name = tool.name.as_ref();
            // A tool without annotations fails the title check below.
            let annotations = tool.annotations.clone().unwrap_or_default();
            let title = annotations.title.as_deref().unwrap_or_default();
            assert!(!title.trim().is_empty(), "{name} has no title");
            assert!(
                titles.insert(title.to_owned()),
                "{name} repeats the title {title:?}"
            );
            let hint = |value: Option<bool>, field: &str| {
                value.unwrap_or_else(|| panic!("{name} does not set {field}"))
            };
            let is_read_only = hint(annotations.read_only_hint, "readOnlyHint");
            let is_destructive = hint(annotations.destructive_hint, "destructiveHint");
            let is_idempotent = hint(annotations.idempotent_hint, "idempotentHint");
            let is_open_world = hint(annotations.open_world_hint, "openWorldHint");

            if is_read_only {
                read_only += 1;
                assert!(
                    !is_destructive && is_idempotent,
                    "{name} is read-only, so it is neither destructive nor non-idempotent"
                );
            }
            if is_destructive {
                destructive += 1;
            }

            let words: Vec<&str> = name.split('_').collect();
            let deletes = words
                .iter()
                .any(|word| matches!(*word, "delete" | "remove" | "revoke" | "purge" | "discard"));
            let schema = serde_json::to_value(&*tool.input_schema).unwrap();
            let takes_confirm = schema["properties"].get("confirm").is_some();
            assert!(
                !(deletes || takes_confirm) || (is_destructive && !is_read_only),
                "{name} deletes or takes `confirm`, so it is destructive and not read-only"
            );
            // A tool that can write a local file changes the machine it runs
            // on, and can replace a file there, whatever its name says.
            let writes_locally = ["output_file", "output_dir", "output_path", "overwrite"]
                .iter()
                .any(|param| schema["properties"].get(param).is_some());
            assert!(
                !writes_locally || (is_destructive && !is_read_only),
                "{name} can write local files, so it is destructive and not read-only"
            );
            assert!(
                writes_locally
                    || !matches!(
                        words.last().copied(),
                        Some("list" | "get" | "read" | "search" | "status")
                    )
                    || is_read_only,
                "{name} reads by its name, so it is read-only"
            );
            assert_eq!(
                is_open_world,
                !OFFLINE_TOOLS.contains(&name),
                "{name} has the wrong openWorldHint"
            );
        }
        // Guard against the counts silently collapsing.
        assert!(read_only >= 55, "{read_only} read-only tools");
        assert!(destructive >= 30, "{destructive} destructive tools");
    }

    /// rust-works/jiraiya#441: every tool belongs to a toolset, so a new
    /// tool cannot ship outside one, and every tool a toolset names exists, so
    /// a renamed one cannot leave a stale entry.
    #[test]
    fn every_tool_is_in_a_toolset() {
        use super::super::toolsets::{toolset_tools, TOOLSETS, UMBRELLAS};
        let server = JiraiyaServer::new();
        let names: std::collections::BTreeSet<String> = server
            .tool_router
            .list_all()
            .into_iter()
            .map(|tool| tool.name.into_owned())
            .collect();
        let mut grouped = std::collections::BTreeSet::new();
        for toolset in TOOLSETS {
            for tool in toolset.tools {
                assert!(
                    names.contains(*tool),
                    "toolset {} names {tool}, which is not a tool",
                    toolset.name
                );
                grouped.insert((*tool).to_string());
            }
        }
        let ungrouped: Vec<_> = names.difference(&grouped).collect();
        assert!(
            ungrouped.is_empty(),
            "not in any toolset in src/mcp/toolsets.rs: {ungrouped:?}"
        );
        // Each family's umbrella holds exactly that family's tools.
        for (umbrella, _) in UMBRELLAS {
            let prefix = format!("{umbrella}_");
            let mut family: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|name| name.starts_with(&prefix))
                .collect();
            let mut members = toolset_tools(umbrella).unwrap();
            family.sort_unstable();
            members.sort_unstable();
            assert_eq!(members, family, "{umbrella}");
        }
    }

    /// rust-works/jiraiya#441: read-only mode leaves exactly the tools
    /// annotated read-only, and the server reports the selection.
    #[test]
    fn read_only_mode_keeps_exactly_the_read_only_tools() {
        let all = JiraiyaServer::new().tool_router.list_all();
        let server = JiraiyaServer::with_tool_selection(&ToolSelection {
            read_only: true,
            ..ToolSelection::default()
        })
        .unwrap();
        let mut expected: Vec<String> = all
            .iter()
            .filter(|tool| {
                tool.annotations
                    .as_ref()
                    .and_then(|annotations| annotations.read_only_hint)
                    == Some(true)
            })
            .map(|tool| tool.name.to_string())
            .collect();
        let mut listed: Vec<String> = server
            .tool_router
            .list_all()
            .iter()
            .map(|tool| tool.name.to_string())
            .collect();
        expected.sort();
        listed.sort();
        assert_eq!(listed, expected);
        assert!(listed.len() >= 55, "{}", listed.len());
        assert_eq!(server.tool_access.total, all.len());
        assert_eq!(server.tool_access.hidden.len(), all.len() - listed.len());
        assert!(server
            .tool_access
            .refusal("jira_read_to_file")
            .unwrap()
            .contains("read-only mode"));
        let instructions = server.get_info().instructions.unwrap();
        assert!(
            instructions.ends_with(&format!(
                "This server exposes {} of its {} tools (read-only mode); a call to any \
                 other is refused.",
                listed.len(),
                all.len()
            )),
            "{instructions}"
        );
    }

    /// rust-works/jiraiya#441: with nothing configured, the server is the
    /// one [`JiraiyaServer::new`] builds, instructions included.
    #[test]
    fn the_default_selection_hides_nothing() {
        let server = JiraiyaServer::with_tool_selection(&ToolSelection::default()).unwrap();
        let new = JiraiyaServer::new();
        assert_eq!(
            server.tool_router.list_all().len(),
            new.tool_router.list_all().len()
        );
        assert!(server.tool_access.hidden.is_empty());
        assert_eq!(server.get_info().instructions, new.get_info().instructions);
        let err = JiraiyaServer::with_tool_selection(&ToolSelection {
            disabled_tools: vec!["jira_raed".to_string()],
            ..ToolSelection::default()
        })
        .err()
        .unwrap();
        assert!(err.to_string().contains("jira_raed"), "{err}");
    }

    /// Each document read stays read-only, and its `*_to_file` sibling,
    /// which writes the document to a local file, is named in its
    /// description (#177).
    #[test]
    fn each_read_tool_names_its_to_file_sibling() {
        let server = JiraiyaServer::new();
        for read in ["jira_read", "confluence_read", "confluence_blog_read"] {
            let sibling = format!("{read}_to_file");
            let tool = server.tool_router.get(read).unwrap();
            let to_file = server.tool_router.get(&sibling).unwrap();
            assert_eq!(
                tool.annotations.as_ref().unwrap().read_only_hint,
                Some(true),
                "{read}"
            );
            assert_eq!(
                to_file.annotations.as_ref().unwrap().read_only_hint,
                Some(false),
                "{sibling}"
            );
            assert!(
                tool.description.as_deref().unwrap().contains(&sibling),
                "{read} does not name {sibling}"
            );
        }
    }

    /// The annotations reach `tools/list` under the protocol's camelCase
    /// names.
    #[test]
    fn annotations_serialise_with_the_protocols_names() {
        let server = JiraiyaServer::new();
        let tool =
            |name: &str| serde_json::to_value(server.tool_router.get(name).unwrap()).unwrap();

        let search = tool("jira_search");
        assert_eq!(
            search["annotations"],
            serde_json::json!({
                "title": "Search Jira issues",
                "readOnlyHint": true,
                "destructiveHint": false,
                "idempotentHint": true,
                "openWorldHint": true,
            })
        );
        let delete = tool("confluence_delete");
        assert_eq!(delete["annotations"]["readOnlyHint"], false);
        assert_eq!(delete["annotations"]["destructiveHint"], true);
        assert_eq!(tool("log_search")["annotations"]["openWorldHint"], false);
    }

    #[test]
    fn tool_router_registers_confluence_tools() {
        let server = JiraiyaServer::new();
        for name in [
            "confluence_children",
            "confluence_copy",
            "confluence_long_task_status",
            "confluence_comment_list",
            "confluence_comment_add",
            "confluence_comment_reply",
            "confluence_comment_audit",
            "confluence_comment_reanchor",
            "confluence_comment_edit",
            "confluence_comment_delete",
            "confluence_comment_resolve",
            "confluence_comment_reopen",
            "confluence_label_list",
            "confluence_label_add",
            "confluence_label_remove",
            "confluence_user_search",
            "confluence_user_get",
            "confluence_group_search",
            "confluence_watcher_list",
            "confluence_watcher_status",
            "confluence_watcher_add",
            "confluence_watcher_remove",
            "confluence_status_get",
            "confluence_status_list",
            "confluence_status_set",
            "confluence_status_clear",
            "confluence_archive",
            "confluence_restriction_get",
            "confluence_restriction_grant",
            "confluence_restriction_revoke",
            "confluence_access_get",
            "confluence_access_set",
            "confluence_access_grant",
            "confluence_access_revoke",
            "confluence_permissions",
            "confluence_attachment_upload",
            "confluence_attachment_update",
            "confluence_attachment_list",
            "confluence_attachment_download",
            "confluence_attachment_delete",
            "confluence_attachment_restore",
            "confluence_space_list",
            "confluence_space_get",
            "confluence_space_create",
            "confluence_space_update",
            "confluence_space_delete",
            "confluence_task_list",
            "confluence_task_get",
            "confluence_task_update",
            "confluence_folder_create",
            "confluence_folder_get",
            "confluence_folder_delete",
            "confluence_folder_restore",
            "confluence_whiteboard_create",
            "confluence_whiteboard_get",
            "confluence_whiteboard_delete",
            "confluence_database_create",
            "confluence_database_get",
            "confluence_database_delete",
            "confluence_smart_link_create",
            "confluence_smart_link_get",
            "confluence_smart_link_delete",
        ] {
            assert!(
                server.tool_router.has_route(name),
                "expected router to register {name}"
            );
        }
    }

    /// Keeps the embedded AI workflow guide from naming a tool or a parameter
    /// that no longer exists (rust-works/jiraiya#998).
    #[test]
    fn ai_workflow_guide_names_real_tools_and_parameters() {
        let guide = crate::resources::SPEC_AI_WORKFLOW;
        let tools = JiraiyaServer::new().tool_router.list_all();
        let tool = |name: &str| tools.iter().find(|tool| tool.name == name);

        let named: Vec<&str> = guide
            .split('`')
            .skip(1)
            .step_by(2)
            .filter(|span| {
                ["jira_", "confluence_", "atlassian_"]
                    .iter()
                    .any(|prefix| span.starts_with(prefix))
            })
            .collect();
        assert!(named.contains(&"confluence_write"), "{named:?}");
        for name in named {
            assert!(tool(name).is_some(), "the guide names no such tool: {name}");
        }

        for (name, parameter) in [
            ("jira_read", "all_fields"),
            ("jira_read", "section"),
            ("jira_read", "profile"),
            ("jira_read_to_file", "output_file"),
            ("jira_write", "content"),
            ("jira_write", "content_path"),
            ("jira_write", "dry_run"),
            ("jira_patch", "content"),
            ("jira_patch", "section"),
            ("jira_changelog", "limit"),
            ("jira_comment", "action"),
            ("jira_patch", "overwrite_changed_section"),
            ("confluence_write", "ignore_version"),
            ("confluence_write", "detach_comments"),
            ("confluence_write", "overwrite_editor_draft"),
            ("confluence_write", "unlink_media"),
            ("confluence_write", "allow_mismatch"),
            ("confluence_read", "section"),
            ("confluence_read_to_file", "output_file"),
            ("confluence_write", "content"),
            ("confluence_write", "content_path"),
            ("confluence_write", "dry_run"),
            ("confluence_write", "version_message"),
            ("confluence_patch", "content"),
            ("confluence_patch", "section"),
            ("confluence_delete", "confirm"),
        ] {
            let Some(found) = tool(name) else {
                panic!("no such tool: {name}");
            };
            let schema = &found.input_schema;
            assert!(
                schema["properties"].get(parameter).is_some(),
                "{name} has no parameter {parameter}"
            );
        }
    }

    #[test]
    fn tool_router_lists_all_registered_tools() {
        let server = JiraiyaServer::new();
        let tools = server.tool_router.list_all();
        let names: Vec<&str> = tools.iter().map(|t| t.name.as_ref()).collect();
        for expected in [
            "jira_read",
            "confluence_children",
            "atlassian_convert",
            "atlassian_search",
            "atlassian_activity",
            "atlassian_auth_status",
            "log_search",
        ] {
            assert!(
                names.contains(&expected),
                "missing tool {expected}; got {names:?}"
            );
        }
    }

    #[test]
    fn tool_router_registers_all_jira_extension_tools() {
        let server = JiraiyaServer::new();
        let expected = [
            "jira_attachment_list",
            "jira_attachment_download",
            "jira_attachment_images",
            "jira_attachment_upload",
            "jira_attachment_delete",
            "jira_board_list",
            "jira_board_issues",
            "jira_board_backlog",
            "jira_board_config",
            "jira_board_compare",
            "jira_board_epics",
            "jira_board_add",
            "jira_board_create",
            "jira_board_delete",
            "jira_board_quick_filters",
            "jira_board_versions",
            "jira_board_projects",
            "jira_backlog_add",
            "jira_issue_rank",
            "jira_sprint_read",
            "jira_changelog",
            "jira_changelog_many",
            "jira_delete",
            "jira_field_list",
            "jira_field_options",
            "jira_link_list",
            "jira_link_types",
            "jira_link_remove",
            "jira_link_remote_list",
            "jira_link_remote_create",
            "jira_link_remote_delete",
            "jira_link_confluence",
            "jira_link_create",
            "jira_link_parent",
            "jira_label_list",
            "jira_label_add",
            "jira_label_remove",
            "jira_pick",
            "jira_project_list",
            "jira_project_read",
            "jira_project_issue_types",
            "jira_project_statuses",
            "jira_project_create_meta",
            "jira_priority_list",
            "jira_resolution_list",
            "jira_jql_check",
            "jira_jql_fields",
            "jira_jql_functions",
            "jira_jql_suggest",
            "jira_sprint_list",
            "jira_sprint_issues",
            "jira_sprint_add",
            "jira_sprint_create",
            "jira_sprint_update",
            "jira_sprint_delete",
            "jira_sprint_close",
            "jira_sprint_swap",
            "jira_sprint_report",
            "jira_watcher_list",
            "jira_watcher_add",
            "jira_watcher_remove",
            "jira_vote_list",
            "jira_vote_add",
            "jira_vote_remove",
            "jira_notify",
            "jira_assign",
            "jira_worklog_list",
            "jira_worklog_timesheet",
            "jira_worklog_add",
            "jira_worklog_update",
            "jira_worklog_delete",
            "jira_version_list",
            "jira_version_create",
            "jira_version_release",
            "jira_version_archive",
            "jira_version_rename",
            "jira_version_merge",
            "jira_version_delete",
            "jira_version_get",
            "jira_version_related_work",
            "jira_version_release_notes",
            "jira_version_edit",
            "jira_version_unrelease",
            "jira_version_unarchive",
            "jira_component_list",
            "jira_component_create",
            "jira_component_update",
            "jira_component_delete",
            "jira_filter_list",
            "jira_filter_get",
            "jira_filter_create",
            "jira_filter_update",
            "jira_filter_delete",
            "jira_filter_favourite",
            "jira_filter_share_list",
            "jira_filter_share_add",
            "jira_filter_share_remove",
            "jira_filter_share_default",
            "jira_dashboard_list",
            "jira_dashboard_get",
            "jira_dashboard_gadgets",
            "jira_project_create",
            "jira_project_update",
            "jira_project_delete",
            "jira_project_restore",
            "jira_project_archive",
            "jira_archive",
            "jira_unarchive",
            "jira_archive_status",
            "jira_export_archived",
        ];
        for name in expected {
            assert!(server.tool_router.has_route(name), "missing route: {name}");
        }
    }

    #[test]
    fn tool_router_registers_all_confluence_and_atlassian_tools() {
        let server = JiraiyaServer::new();
        for name in [
            "confluence_read",
            "confluence_read_to_file",
            "confluence_search",
            "confluence_create",
            "confluence_write",
            "confluence_patch",
            "confluence_delete",
            "confluence_publish",
            "confluence_set_owner",
            "confluence_restore",
            "confluence_move",
            "confluence_download",
            "confluence_push",
            "confluence_blog_list",
            "confluence_blog_read",
            "confluence_blog_read_to_file",
            "confluence_blog_create",
            "confluence_blog_write",
            "confluence_blog_patch",
            "confluence_blog_delete",
            "confluence_blog_publish",
            "confluence_blog_restore",
            "confluence_template_list",
            "confluence_template_read",
            "confluence_template_create",
            "confluence_template_update",
            "confluence_template_delete",
            "confluence_views",
            "confluence_likes",
            "confluence_stale_pages",
            "atlassian_convert",
            "atlassian_search",
            "atlassian_activity",
        ] {
            assert!(server.tool_router.has_route(name), "missing: {name}");
        }
    }

    #[test]
    fn tool_router_registers_config_and_log_tools() {
        let server = JiraiyaServer::new();
        for name in ["atlassian_auth_status", "log_search"] {
            assert!(
                server.tool_router.has_route(name),
                "router missing route {name}"
            );
        }
    }

    /// The tools of the jiraiya subsystems that stayed behind when the
    /// Atlassian code was extracted must not reappear here.
    #[test]
    fn tool_router_registers_no_jiraiya_only_tools() {
        let server = JiraiyaServer::new();
        for tool in server.tool_router.list_all() {
            let name = tool.name.as_ref();
            assert!(
                ["jira_", "confluence_", "atlassian_", "log_"]
                    .iter()
                    .any(|prefix| name.starts_with(prefix)),
                "unexpected route: {name}"
            );
        }
    }

    #[test]
    fn default_constructs_same_as_new() {
        let from_default = JiraiyaServer::default();
        let from_new = JiraiyaServer::new();
        assert_eq!(
            from_default.tool_router.list_all().len(),
            from_new.tool_router.list_all().len(),
        );
        assert!(from_default.tool_router.has_route("jira_read"));
        assert!(from_default.tool_router.has_route("confluence_children"));
    }

    #[test]
    fn tool_router_registers_all_jira_tools() {
        let server = JiraiyaServer::new();
        for name in [
            "jira_read",
            "jira_read_to_file",
            "jira_read_many",
            "jira_search",
            "jira_create",
            "jira_clone",
            "jira_write",
            "jira_patch",
            "jira_edit",
            "jira_edit_meta",
            "jira_permissions",
            "jira_transition",
            "jira_transition_list",
            "jira_comment",
            "jira_comment_read",
            "jira_comment_edit",
            "jira_comment_patch",
            "jira_comment_delete",
            "jira_dev",
            "jira_user_search",
            "jira_user_get",
            "jira_user_assignable",
            "jira_move",
            "jira_bulk_transition",
            "jira_bulk_transition_list",
            "jira_bulk_edit",
            "jira_bulk_fields",
            "jira_bulk_delete",
            "jira_bulk_watch",
            "jira_bulk_unwatch",
            "jira_bulk_status",
        ] {
            assert!(server.tool_router.has_route(name), "missing tool: {name}");
        }
    }

    /// Issue #153: every tool's advertised schema is closed to arguments it
    /// does not declare, and the check `call_tool` runs refuses a bogus one
    /// while accepting every declared parameter. Walks the whole router so a
    /// new tool cannot slip through.
    #[test]
    fn every_tool_refuses_unknown_arguments() {
        let server = JiraiyaServer::new();
        let tools = server.tool_router.list_all();
        assert!(tools.len() >= 90, "found {}", tools.len());

        let bogus = serde_json::json!({"bogus_parameter_153": true});
        let bogus = bogus.as_object().unwrap();
        for tool in &tools {
            let name = tool.name.as_ref();
            let schema = &*tool.input_schema;
            let properties = schema
                .get("properties")
                .and_then(serde_json::Value::as_object);
            assert!(
                properties.is_some(),
                "{name}: schema has no object `properties`"
            );
            let properties = properties.unwrap();
            assert_eq!(
                schema.get("additionalProperties"),
                Some(&serde_json::Value::Bool(false)),
                "{name}: schema is not closed"
            );

            let message = params_check::unknown_arguments_error(name, schema, Some(bogus));
            assert!(message.is_some(), "{name}: accepted an unknown parameter");
            let message = message.unwrap();
            assert!(
                message.contains("unknown parameter \"bogus_parameter_153\""),
                "{name}: {message}"
            );

            let known: rmcp::model::JsonObject = properties
                .keys()
                .map(|key| (key.clone(), serde_json::Value::Null))
                .collect();
            assert_eq!(
                params_check::unknown_arguments_error(name, schema, Some(&known)),
                None,
                "{name}: refused a declared parameter"
            );
        }
    }

    /// rust-works/jiraiya#417: a cancelled call is recorded with its error,
    /// or with what the cancellation left running, but not its result.
    #[test]
    fn a_cancelled_call_is_recorded_with_its_error_or_note() {
        let note = || Some("stopped waiting for task 7".to_string());
        let cancelled: Result<CallToolResponse, McpError> =
            Err(cancel::cancelled_error_with("3 pages done"));
        assert_eq!(
            cancelled_invocation_error(&cancelled, None),
            "-32603: request cancelled(\"3 pages done\")"
        );
        let failed: Result<CallToolResponse, McpError> =
            Err(McpError::internal_error("boom", None));
        assert_eq!(
            cancelled_invocation_error(&failed, note()),
            "request cancelled: -32603: boom"
        );
        let done: Result<CallToolResponse, McpError> =
            Ok(CallToolResult::success(vec![Content::text("a page body")]).into());
        assert_eq!(
            cancelled_invocation_error(&done, note()),
            "request cancelled: stopped waiting for task 7"
        );
        assert_eq!(cancelled_invocation_error(&done, None), "request cancelled");
    }

    /// Issue #153: the request log records a refused argument as a failed
    /// call, whether rmcp or the unknown-argument check refused it.
    #[test]
    fn invocation_error_counts_tool_errors_as_failures() {
        let refused: Result<CallToolResponse, McpError> =
            Ok(CallToolResult::error(vec![Content::text("unknown parameter")]).into());
        assert_eq!(
            invocation_error(&refused).as_deref(),
            Some("unknown parameter")
        );
        let failed: Result<CallToolResponse, McpError> =
            Err(McpError::internal_error("boom", None));
        assert!(invocation_error(&failed).unwrap().contains("boom"));
        let ok: Result<CallToolResponse, McpError> =
            Ok(CallToolResult::success(vec![Content::text("done")]).into());
        assert_eq!(invocation_error(&ok), None);
    }

    /// Issue #153: map-valued parameters stay open; only the top-level
    /// argument names are closed.
    #[test]
    fn map_parameters_stay_open() {
        let server = JiraiyaServer::new();
        let tool = server.tool_router.get("jira_bulk_edit").unwrap();
        let set_fields = &tool.input_schema["properties"]["set_fields"];
        assert_eq!(set_fields["type"], "object", "{set_fields}");
        assert_ne!(set_fields["additionalProperties"], false, "{set_fields}");
    }

    /// Issue #153: typed nested objects refuse a misspelled key too, rather
    /// than dropping it.
    #[test]
    fn nested_parameter_objects_deny_unknown_fields() {
        use crate::atlassian::jira_bulk::{BulkIssueSpec, BulkLinkSpec};
        use crate::mcp::jira_core_tools::JiraVisibilityParam;

        let err = serde_json::from_value::<JiraVisibilityParam>(
            serde_json::json!({"type": "group", "vaule": "staff"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `vaule`"), "{err}");
        let err = serde_json::from_value::<BulkIssueSpec>(
            serde_json::json!({"project": "PROJ", "summary": "s", "issuetype": "Bug"}),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("unknown field `issuetype`"),
            "{err}"
        );
        let err = serde_json::from_value::<BulkLinkSpec>(
            serde_json::json!({"link_type": "Blocks", "inward": "a", "outward": "b", "type": "x"}),
        )
        .unwrap_err();
        assert!(err.to_string().contains("unknown field `type`"), "{err}");
    }

    /// Minimal rmcp client for driving [`JiraiyaServer::call_tool`] over an
    /// in-memory duplex transport in invocation-logging tests.
    #[derive(Clone, Default)]
    struct LogTestClient;

    impl rmcp::ClientHandler for LogTestClient {}

    async fn connect_server(
        server: JiraiyaServer,
    ) -> (
        rmcp::service::RunningService<rmcp::RoleClient, LogTestClient>,
        rmcp::service::RunningService<rmcp::RoleServer, JiraiyaServer>,
    ) {
        use rmcp::service::ServiceExt;

        let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
        let (server_service, client_service) = tokio::join!(
            server.serve(server_transport),
            LogTestClient.serve(client_transport),
        );
        (client_service.unwrap(), server_service.unwrap())
    }

    fn call_params(tool: &str, arguments: serde_json::Value) -> rmcp::model::CallToolRequestParams {
        rmcp::model::CallToolRequestParams::new(tool.to_string())
            .with_arguments(arguments.as_object().unwrap().clone())
    }

    /// rust-works/jiraiya#863: MCP invocation records capture scrubbed tool
    /// arguments on successful calls (omitting body content by default) and on
    /// refused calls (unknown arguments, missing `confirm`, invalid target,
    /// hidden tool, and pasted URLs before resolution/extraction).
    #[allow(clippy::await_holding_lock)]
    #[tokio::test]
    async fn call_tool_records_scrubbed_mcp_arguments_on_normal_and_refused_calls() {
        use crate::request_log::{test_sink, RecordKind};

        // `atlassian_auth_status` and the `profile` call read the
        // environment and the settings file: the test's own, holding nothing.
        let env = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = env.clear_credentials();

        let (client, _server) = Box::pin(connect_server(JiraiyaServer::new())).await;

        // 1. Successful offline call: keeps non-content flags, omits `content`.
        let res = client
            .call_tool(call_params(
                "atlassian_convert",
                serde_json::json!({
                    "direction": "to-adf",
                    "content": "# Secret Page 863-OK\nDo not copy to log",
                    "compact": true,
                }),
            ))
            .await
            .unwrap();
        assert_ne!(res.is_error, Some(true), "{res:?}");
        let ok_records = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("atlassian_convert")
                && r.mcp_arguments.get("compact") == Some(&serde_json::json!(true))
                && r.mcp_arguments.get("content") == Some(&serde_json::json!("<39 bytes, omitted>"))
        });
        assert!(
            !ok_records.is_empty(),
            "expected atlassian_convert invocation record"
        );
        let ok_rec = ok_records.last().unwrap();
        assert_eq!(ok_rec.exit_code, Some(0));
        assert_eq!(ok_rec.mcp_arguments["direction"], "to-adf");
        assert!(
            !serde_json::to_string(ok_rec)
                .unwrap()
                .contains("Secret Page 863-OK"),
            "content body must not leak into invocation record"
        );

        // 2. Refused call (unknown argument + secret + secret-bearing URL).
        let res = client
            .call_tool(call_params(
                "jira_read",
                serde_json::json!({
                    "key": "https://user:s3cret-863u@example.invalid/browse/PROJ-8631?token=s3cret-863q",
                    "dryRun": true,
                    "api_token": "s3cret-863t",
                }),
            ))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
        let refused_unknown = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("jira_read")
                && r.mcp_arguments.get("dryRun") == Some(&serde_json::json!(true))
        });
        assert_eq!(refused_unknown.len(), 1, "{refused_unknown:?}");
        let rec = &refused_unknown[0];
        assert_eq!(rec.exit_code, Some(1));
        assert_eq!(
            rec.mcp_arguments["key"],
            "https://user:REDACTED@example.invalid/browse/PROJ-8631?token=REDACTED"
        );
        assert_eq!(rec.mcp_arguments["api_token"], "REDACTED");
        assert!(!serde_json::to_string(rec).unwrap().contains("s3cret-863"));

        // 3. Refused call (missing `confirm` on a destructive tool, no HTTP sent).
        let res = client
            .call_tool(call_params(
                "jira_delete",
                serde_json::json!({"key": "PROJ-8632", "confirm": false}),
            ))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
        let refused_confirm = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("jira_delete")
                && r.mcp_arguments.get("key") == Some(&serde_json::json!("PROJ-8632"))
        });
        assert_eq!(refused_confirm.len(), 1, "{refused_confirm:?}");
        assert_eq!(refused_confirm[0].exit_code, Some(1));
        assert_eq!(refused_confirm[0].mcp_arguments["confirm"], false);

        // 4. Refused call (invalid target parameter type — captured before take_target strips it).
        let res = client
            .call_tool(call_params(
                "jira_read",
                serde_json::json!({"key": "PROJ-8633", "instance": 7}),
            ))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
        let refused_target = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("jira_read")
                && r.mcp_arguments.get("key") == Some(&serde_json::json!("PROJ-8633"))
        });
        assert_eq!(refused_target.len(), 1, "{refused_target:?}");
        assert_eq!(refused_target[0].exit_code, Some(1));
        assert_eq!(refused_target[0].mcp_arguments["instance"], 7);

        // 5. Pasted URL + profile: recorded as received before resolution/extraction.
        let pasted = "https://example.invalid/browse/PROJ-8634?access_token=s3cret-863p";
        let res = client
            .call_tool(call_params(
                "jira_read",
                serde_json::json!({"key": pasted, "profile": "missing-profile-8634"}),
            ))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
        let pasted_recs = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("jira_read")
                && r.mcp_arguments.get("profile")
                    == Some(&serde_json::json!("missing-profile-8634"))
        });
        assert_eq!(pasted_recs.len(), 1, "{pasted_recs:?}");
        assert_eq!(
            pasted_recs[0].mcp_arguments["key"],
            "https://example.invalid/browse/PROJ-8634?access_token=REDACTED"
        );
        assert!(!serde_json::to_string(&pasted_recs[0])
            .unwrap()
            .contains("s3cret-863p"));

        // 6. Empty arguments omit `mcp_arguments` on the wire.
        let before_ids: std::collections::BTreeSet<String> = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("atlassian_auth_status")
                && r.mcp_arguments.is_empty()
        })
        .into_iter()
        .map(|r| r.id)
        .collect();
        let _ = client
            .call_tool(rmcp::model::CallToolRequestParams::new(
                "atlassian_auth_status".to_string(),
            ))
            .await
            .unwrap();
        let after: Vec<_> = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("atlassian_auth_status")
                && r.mcp_arguments.is_empty()
                && !before_ids.contains(&r.id)
        });
        assert_eq!(after.len(), 1, "{after:?}");
        assert!(!serde_json::to_string(&after[0])
            .unwrap()
            .contains("mcp_arguments"));

        // 7. Unknown tool (protocol error) still records its scrubbed arguments.
        let err = client
            .call_tool(call_params(
                "nonexistent_tool_863",
                serde_json::json!({
                    "key": "PROJ-8636",
                    "api_token": "s3cret-863u2",
                    "content": "Unknown tool body",
                }),
            ))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("tool not found"), "{err}");
        let unknown_tool_recs = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("nonexistent_tool_863")
        });
        assert_eq!(unknown_tool_recs.len(), 1, "{unknown_tool_recs:?}");
        assert_eq!(unknown_tool_recs[0].exit_code, Some(1));
        assert_eq!(unknown_tool_recs[0].mcp_arguments["key"], "PROJ-8636");
        assert_eq!(unknown_tool_recs[0].mcp_arguments["api_token"], "REDACTED");
        assert_eq!(
            unknown_tool_recs[0].mcp_arguments["content"],
            "<17 bytes, omitted>"
        );
        assert!(!serde_json::to_string(&unknown_tool_recs[0])
            .unwrap()
            .contains("s3cret-863u2"));

        // 8. Hidden tool (read-only server) still records the refused arguments.
        let ro_server = JiraiyaServer::with_tool_selection(&ToolSelection {
            read_only: true,
            ..ToolSelection::default()
        })
        .unwrap();
        let (ro_client, _ro_server) = Box::pin(connect_server(ro_server)).await;
        let res = ro_client
            .call_tool(call_params(
                "jira_delete",
                serde_json::json!({"key": "PROJ-8635", "confirm": true}),
            ))
            .await
            .unwrap();
        assert_eq!(res.is_error, Some(true));
        let refused_hidden = test_sink::records_matching(|r| {
            r.kind == RecordKind::Invocation
                && r.mcp_tool.as_deref() == Some("jira_delete")
                && r.mcp_arguments.get("key") == Some(&serde_json::json!("PROJ-8635"))
        });
        assert_eq!(refused_hidden.len(), 1, "{refused_hidden:?}");
        assert_eq!(refused_hidden[0].exit_code, Some(1));
        assert_eq!(refused_hidden[0].mcp_arguments["confirm"], true);
    }
}
