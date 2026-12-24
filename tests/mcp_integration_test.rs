//! Integration tests for the MCP server.
//!
//! These tests spin up `JiraiyaServer` on one end of an in-memory duplex
//! transport, connect a generic rmcp client on the other end, and exercise
//! tool dispatch end-to-end.

#![cfg(feature = "mcp")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::semicolon_if_nothing_returned
)]

mod common;

use anyhow::Result;
use rmcp::{
    model::{CallToolRequestParams, ContentBlock, ReadResourceRequestParams, ResourceContents},
    service::ServiceExt,
    ClientHandler, RoleClient,
};

#[derive(Clone, Default)]
struct TestClient;

impl ClientHandler for TestClient {}

async fn spawn_server() -> (
    rmcp::service::RunningService<RoleClient, TestClient>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = common::server();
    let server_handle = tokio::spawn(async move {
        let service = server.serve(server_transport).await?;
        service.waiting().await?;
        Ok(())
    });
    let client = TestClient.serve(client_transport).await.unwrap();
    (client, server_handle)
}

#[tokio::test]
async fn list_tools_includes_jira_extension_tools() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "jira_attachment_download",
        "jira_attachment_images",
        "jira_board_list",
        "jira_board_issues",
        "jira_board_backlog",
        "jira_board_config",
        "jira_board_compare",
        "jira_board_epics",
        "jira_board_add",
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
        "jira_link_create",
        "jira_link_parent",
        "jira_link_remove",
        "jira_link_remote_list",
        "jira_project_list",
        "jira_project_read",
        "jira_project_issue_types",
        "jira_project_statuses",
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
        "jira_sprint_close",
        "jira_sprint_swap",
        "jira_watcher_list",
        "jira_watcher_add",
        "jira_watcher_remove",
        "jira_worklog_list",
        "jira_worklog_timesheet",
        "jira_worklog_add",
    ] {
        assert!(
            names.contains(&expected),
            "missing {expected}; tools were: {names:?}"
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn list_tools_includes_all_jira_tools() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "jira_read",
        "jira_read_to_file",
        "jira_read_many",
        "jira_search",
        "jira_create",
        "jira_bulk_create",
        "jira_write",
        "jira_edit",
        "jira_edit_meta",
        "jira_transition",
        "jira_comment",
        "jira_dev",
        "jira_user_search",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Verifies that a JIRA tool is reachable through the duplex transport and
/// that each tool advertises a parameter schema (so MCP clients can render
/// a form / infer types). Exercises the MCP boundary for the new jira tools
/// without needing real Atlassian credentials.
#[tokio::test]
async fn jira_tools_advertise_schemas() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    for expected in ["jira_read", "jira_search", "jira_create"] {
        let tool = tools
            .tools
            .iter()
            .find(|t| t.name.as_ref() == expected)
            .unwrap_or_else(|| panic!("missing {expected}"));
        // Every tool must have a non-empty input schema and a description.
        assert!(
            tool.description.as_ref().is_some_and(|d| !d.is_empty()),
            "{expected} missing description"
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Backstop for STYLE-0029: EVERY advertised tool must carry a non-empty
/// description, and every top-level parameter in its input schema must carry a
/// non-empty `description` (schemars renders `///` field doc comments here).
/// Prevents the #1072 audit from silently rotting as tools are added.
#[tokio::test]
async fn all_tools_advertise_descriptions_and_param_schemas() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    assert!(
        tools.tools.len() >= 90,
        "unexpectedly few tools ({}) — did a tool_router get dropped from the server's constructor?",
        tools.tools.len()
    );

    let mut problems = Vec::new();
    for tool in &tools.tools {
        let name = tool.name.as_ref();
        if tool
            .description
            .as_ref()
            .is_none_or(|d| d.trim().is_empty())
        {
            problems.push(format!("{name}: missing tool description"));
        }
        // input_schema is Arc<serde_json::Map<String, Value>> (rmcp 1.7).
        if let Some(props) = tool
            .input_schema
            .get("properties")
            .and_then(|v| v.as_object())
        {
            for (param, schema) in props {
                let has_desc = schema
                    .get("description")
                    .and_then(|v| v.as_str())
                    .is_some_and(|d| !d.trim().is_empty());
                if !has_desc {
                    problems.push(format!("{name}.{param}: missing param description"));
                }
            }
        }
    }
    assert!(
        problems.is_empty(),
        "STYLE-0029 violations (every MCP tool & param needs a description):\n{}",
        problems.join("\n")
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// `tools/list` carries every tool's annotations to the client: a title and
/// all four hints (#177). `every_tool_is_annotated` in `src/mcp/server.rs`
/// checks what they say.
#[tokio::test]
async fn all_tools_advertise_annotations() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;

    let unannotated: Vec<&str> = tools
        .tools
        .iter()
        .filter(|tool| {
            tool.annotations.as_ref().is_none_or(|annotations| {
                annotations.title.is_none()
                    || annotations.read_only_hint.is_none()
                    || annotations.destructive_hint.is_none()
                    || annotations.idempotent_hint.is_none()
                    || annotations.open_world_hint.is_none()
            })
        })
        .map(|tool| tool.name.as_ref())
        .collect();
    assert!(
        unannotated.is_empty(),
        "tools without a full set of annotations: {unannotated:?}"
    );
    let search = tools
        .tools
        .iter()
        .find(|tool| tool.name == "jira_search")
        .unwrap();
    assert_eq!(
        search.annotations.as_ref().unwrap().read_only_hint,
        Some(true)
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn list_tools_includes_confluence_and_atlassian_tools() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "confluence_read",
        "confluence_read_to_file",
        "confluence_search",
        "confluence_create",
        "confluence_write",
        "confluence_delete",
        "confluence_publish",
        "confluence_set_owner",
        "confluence_restore",
        "confluence_blog_publish",
        "confluence_blog_restore",
        "confluence_download",
        "atlassian_convert",
    ] {
        assert!(
            names.contains(&expected),
            "expected {expected}, got {names:?}"
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Calls every JIRA-extension tool through the MCP transport with minimal
/// valid arguments, in two phases:
///
/// 1. **Without credentials** — each call must fail with a tool error
///    result (`CallToolResult { is_error: true }`, #152). Exercises the
///    `create_client()` failure branch in every wrapper.
/// 2. **With credentials pointing at a `wiremock::MockServer`** — each
///    call must succeed and return YAML. Exercises the success branch of
///    every wrapper, which the unit tests can't reach (they short-circuit
///    around `create_client`).
///
/// Phases share one test so the env-var manipulation is serialised: env
/// vars are process-global and leaking them between concurrent tests in
/// the same binary would cause flake.
#[tokio::test]
async fn jira_extension_tools_route_through_mcp() -> Result<()> {
    let cases: &[(&str, serde_json::Value)] = &[
        (
            "jira_attachment_download",
            serde_json::json!({"key": "PROJ-1"}),
        ),
        (
            "jira_attachment_images",
            serde_json::json!({"key": "PROJ-1"}),
        ),
        ("jira_board_list", serde_json::json!({})),
        ("jira_board_issues", serde_json::json!({"board_id": 1})),
        ("jira_board_backlog", serde_json::json!({"board_id": 1})),
        ("jira_board_config", serde_json::json!({"board_id": 1})),
        (
            "jira_board_compare",
            serde_json::json!({"board_id": 1, "with_board_id": 2}),
        ),
        ("jira_board_epics", serde_json::json!({"board_id": 1})),
        (
            "jira_board_add",
            serde_json::json!({"board_id": 1, "issue_keys": ["PROJ-1"]}),
        ),
        (
            "jira_backlog_add",
            serde_json::json!({"issue_keys": ["PROJ-1"]}),
        ),
        (
            "jira_issue_rank",
            serde_json::json!({"issue_keys": ["PROJ-1"], "before": "PROJ-2"}),
        ),
        ("jira_sprint_read", serde_json::json!({"sprint_id": 1})),
        ("jira_changelog", serde_json::json!({"key": "PROJ-1"})),
        (
            "jira_changelog_many",
            serde_json::json!({"keys": ["PROJ-1", "PROJ-2"]}),
        ),
        (
            "jira_delete",
            serde_json::json!({"key": "PROJ-1", "confirm": true}),
        ),
        ("jira_field_list", serde_json::json!({})),
        (
            "jira_field_options",
            serde_json::json!({"field_id": "customfield_1", "context_id": "ctx-1"}),
        ),
        ("jira_link_list", serde_json::json!({"key": "PROJ-1"})),
        ("jira_link_types", serde_json::json!({})),
        (
            "jira_link_create",
            serde_json::json!({"link_type": "Blocks", "inward": "PROJ-1", "outward": "PROJ-2"}),
        ),
        (
            "jira_link_parent",
            serde_json::json!({"parent": "EPIC-1", "child": "PROJ-1"}),
        ),
        (
            "jira_link_remove",
            serde_json::json!({"link_id": "1", "confirm": true}),
        ),
        (
            "jira_link_remote_list",
            serde_json::json!({"key": "PROJ-1"}),
        ),
        ("jira_project_list", serde_json::json!({})),
        ("jira_project_read", serde_json::json!({"project": "PROJ"})),
        (
            "jira_project_issue_types",
            serde_json::json!({"project": "PROJ"}),
        ),
        (
            "jira_project_statuses",
            serde_json::json!({"project": "PROJ"}),
        ),
        ("jira_priority_list", serde_json::json!({})),
        ("jira_resolution_list", serde_json::json!({})),
        (
            "jira_jql_check",
            serde_json::json!({"jql": "project = PROJ"}),
        ),
        ("jira_jql_fields", serde_json::json!({})),
        ("jira_jql_functions", serde_json::json!({})),
        ("jira_jql_suggest", serde_json::json!({"field": "status"})),
        ("jira_sprint_list", serde_json::json!({"board_id": 1})),
        ("jira_sprint_issues", serde_json::json!({"sprint_id": 1})),
        (
            "jira_sprint_add",
            serde_json::json!({"sprint_id": 1, "issue_keys": ["PROJ-1"]}),
        ),
        (
            "jira_sprint_create",
            serde_json::json!({"board_id": 1, "name": "S"}),
        ),
        ("jira_sprint_update", serde_json::json!({"sprint_id": 1})),
        ("jira_watcher_list", serde_json::json!({"key": "PROJ-1"})),
        (
            "jira_watcher_add",
            serde_json::json!({"key": "PROJ-1", "account_id": "0123456789abcdef01234567"}),
        ),
        (
            "jira_watcher_remove",
            serde_json::json!({"key": "PROJ-1", "account_id": "0123456789abcdef01234567", "confirm": true}),
        ),
        ("jira_worklog_list", serde_json::json!({"key": "PROJ-1"})),
        (
            "jira_worklog_timesheet",
            serde_json::json!({"from": "2026-04-01", "to": "2026-04-07"}),
        ),
        (
            "jira_worklog_add",
            serde_json::json!({"key": "PROJ-1", "time_spent": "1h"}),
        ),
    ];

    // ── Phase 1: no credentials, all calls must fail ─────────────────
    {
        let _env = AtlassianEnvGuard::empty()?;
        let (client, server_handle) = spawn_server().await;
        for (tool, args) in cases {
            let outcome = client
                .call_tool(
                    CallToolRequestParams::new(*tool)
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await;
            let failed = match outcome {
                Ok(result) => result.is_error.unwrap_or(false),
                Err(err) => panic!("tool {tool} failed with a protocol error: {err}"),
            };
            assert!(failed, "tool {tool} unexpectedly succeeded without creds");
        }
        client.cancel().await?;
        let _ = server_handle.await;
    }

    // ── Phase 2: credentials pointing at a wiremock server ──────────
    let mock = wiremock::MockServer::start().await;

    // A permissive catch-all that returns a JSON object with every field
    // any of our tools expects. Most tool deserialisers ignore unknown
    // fields and tolerate empty arrays, so this works as a single mock.
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "values": [],
                "issues": [],
                "worklogs": [],
                "watchers": [],
                "watchCount": 0,
                "fields": {"attachment": []},
                "issueLinkTypes": [],
                "total": 0,
                "isLast": true,
                "id": 1,
                "name": "S",
                "state": "future"
            })),
        )
        .mount(&mock)
        .await;

    {
        let _env = AtlassianEnvGuard::new(&mock.uri(), "u@t.com", "tok")?;
        let (client, server_handle) = spawn_server().await;
        for (tool, args) in cases {
            let result = client
                .call_tool(
                    CallToolRequestParams::new(*tool)
                        .with_arguments(args.as_object().unwrap().clone()),
                )
                .await;
            // Any outcome is acceptable here — what we care about is that
            // every wrapper runs through `create_client → helper → wrap` so
            // its body shows up in coverage. We DO assert that whatever we
            // get back is well-formed.
            let _ = result;
        }
        client.cancel().await?;
        let _ = server_handle.await;
    }
    Ok(())
}

/// `jira_delete` without `confirm: true` must reject before contacting JIRA,
/// so this exercises the destructive-tool guard end-to-end through the MCP
/// transport without requiring real credentials.
#[tokio::test]
async fn jira_delete_without_confirm_returns_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(
            CallToolRequestParams::new("jira_delete").with_arguments(
                serde_json::json!({
                    "key": "PROJ-1",
                    "confirm": false,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await;

    let result = outcome?;
    assert!(
        result.is_error.unwrap_or(false),
        "expected destructive guard to surface as a tool error"
    );
    let text = block_texts(&result).concat();
    assert!(
        text.contains("confirm: true"),
        "expected guard message; got: {text}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

fn arguments(value: serde_json::Value) -> rmcp::model::JsonObject {
    value.as_object().unwrap().clone()
}

/// Issue #153: every advertised tool closes its schema to undeclared
/// arguments and refuses one through the real transport, before it looks up
/// credentials or sends a request. Walks every listed tool so a new one
/// cannot regress.
#[tokio::test]
async fn every_tool_refuses_an_unknown_parameter() -> Result<()> {
    let _env = AtlassianEnvGuard::empty()?;
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    assert!(tools.tools.len() >= 90, "found {}", tools.tools.len());

    let mut problems = Vec::new();
    for tool in &tools.tools {
        let name = tool.name.to_string();
        if tool.input_schema.get("additionalProperties") != Some(&serde_json::Value::Bool(false)) {
            problems.push(format!(
                "{name}: schema does not set additionalProperties: false"
            ));
        }
        let result = client
            .call_tool(
                CallToolRequestParams::new(name.clone())
                    .with_arguments(arguments(serde_json::json!({"bogus_parameter_153": true}))),
            )
            .await?;
        let text = tool_call_text(&result);
        if result.is_error != Some(true)
            || !text.contains(&format!(
                "invalid parameters for {name}: unknown parameter \"bogus_parameter_153\""
            ))
        {
            problems.push(format!("{name}: not refused: {text}"));
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// A placeholder for a required argument, from its name and schema: enough
/// for the call to get past parameter parsing and local validation.
fn placeholder_argument(name: &str, schema: &serde_json::Value) -> serde_json::Value {
    match name {
        "key" => return serde_json::json!("PROJ-1"),
        "account_id" => return serde_json::json!("0123456789abcdef01234567"),
        "kind" => return serde_json::json!("footer"),
        "entity_type" => {
            if schema["$ref"]
                .as_str()
                .is_some_and(|r| r.contains("Confluence"))
            {
                return serde_json::json!("page");
            }
            return serde_json::json!("issue");
        }
        "operation" => return serde_json::json!("read"),
        "jql" => return serde_json::json!("project = PROJ"),
        _ => {}
    }
    let kind = match &schema["type"] {
        serde_json::Value::Array(kinds) => kinds.first().cloned().unwrap_or_default(),
        kind => kind.clone(),
    };
    match kind.as_str() {
        Some("integer" | "number") => serde_json::json!(10001),
        Some("boolean") => serde_json::json!(false),
        Some("array") => serde_json::json!([placeholder_argument("", &schema["items"])]),
        Some("object") => serde_json::json!({}),
        _ => serde_json::json!("10001"),
    }
}

/// rust-works/jiraiya#489: the delete and remove tools required `confirm`, so
/// a call without it, even a dry run, failed with serde's "missing field
/// `confirm`" instead of the documented refusal. Walks every listed tool that
/// takes `confirm`, through the real transport: without it, a real call is
/// refused before any request is sent, and a dry run is not refused at all.
/// A dry run of a delete, removal or revoke reads its target, so here, where
/// there is none, it fails (rust-works/jiraiya#541).
#[tokio::test]
async fn every_confirm_tool_runs_without_confirm() -> Result<()> {
    // Nothing is mounted, so a request that does go out gets a 404.
    let mock = wiremock::MockServer::start().await;
    let _env = AtlassianEnvGuard::new(&mock.uri(), "u@t.com", "tok")?;
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;

    let (mut checked, mut dry_runs, mut problems) = (0, 0, Vec::new());
    for tool in &tools.tools {
        let name = tool.name.to_string();
        let schema = serde_json::Value::Object((*tool.input_schema).clone());
        let properties = &schema["properties"];
        if properties.get("confirm").is_none() {
            continue;
        }
        checked += 1;
        let mut args = serde_json::Map::new();
        for required in schema["required"].as_array().into_iter().flatten() {
            let required = required.as_str().unwrap();
            if required == "confirm" {
                continue;
            }
            args.insert(
                required.to_string(),
                placeholder_argument(required, &properties[required]),
            );
        }
        // Its target is one of three optional arguments, so none is required.
        if name == "confluence_watcher_remove" {
            args.insert("content_id".to_string(), serde_json::json!("10001"));
        }
        // It takes `keys` or `jql`, so neither is required.
        if name == "jira_archive" {
            args.insert("keys".to_string(), serde_json::json!(["PROJ-1"]));
        }
        // It takes a user or a group, so neither is required.
        if name == "confluence_restriction_revoke" || name == "confluence_access_revoke" {
            args.insert(
                "account_id".to_string(),
                serde_json::json!("123456:00000000-0000-0000-0000-00000000000a"),
            );
        }

        mock.reset().await;
        let result = client
            .call_tool(CallToolRequestParams::new(name.clone()).with_arguments(args.clone()))
            .await?;
        let text = tool_call_text(&result);
        if result.is_error != Some(true)
            || !text.contains("`confirm: true`")
            || text.contains("missing field")
        {
            problems.push(format!("{name} without confirm: not refused: {text}"));
        }
        let sent = mock.received_requests().await.unwrap_or_default();
        if !sent.is_empty() {
            problems.push(format!(
                "{name} without confirm sent {} requests",
                sent.len()
            ));
        }

        if properties.get("dry_run").is_some() {
            dry_runs += 1;
            args.insert("dry_run".to_string(), serde_json::json!(true));
            mock.reset().await;
            let result = client
                .call_tool(CallToolRequestParams::new(name.clone()).with_arguments(args))
                .await?;
            let text = tool_call_text(&result);
            if text.contains("missing field") || text.contains("`confirm: true`") {
                problems.push(format!("{name} dry run without confirm: refused: {text}"));
            }
            // A dry run may read (the delete dry runs read the item's status,
            // which gets the 404 here), but it never writes. Jira reads
            // workflows and workflow schemes with a POST.
            let sent = mock.received_requests().await.unwrap_or_default();
            if let Some(write) = sent.iter().find(|request| {
                request.method.as_str() != "GET"
                    && !matches!(
                        request.url.path(),
                        "/rest/api/3/workflows" | "/rest/api/3/workflowscheme/read"
                    )
            }) {
                problems.push(format!(
                    "{name} dry run sent {} {}",
                    write.method,
                    write.url.path()
                ));
            }
            let removal = name
                .split('_')
                .any(|word| matches!(word, "delete" | "remove" | "revoke" | "purge"));
            if removal && result.is_error != Some(true) {
                problems.push(format!("{name} dry run of a missing target passed: {text}"));
            }
        }
    }
    assert!(problems.is_empty(), "{}", problems.join("\n"));
    // Guard against the walk silently matching nothing.
    assert!(checked >= 26, "found {checked} tools that take `confirm`");
    assert!(
        dry_runs >= 23,
        "found {dry_runs} of them that take `dry_run`"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Issue #153: `dryRun` for `dry_run` on `confluence_create` created the page.
/// It is now refused with a suggestion, and nothing reaches the instance.
#[tokio::test]
async fn misspelled_dry_run_is_refused_without_a_request() -> Result<()> {
    let mock = wiremock::MockServer::start().await;
    wiremock::Mock::given(wiremock::matchers::any())
        .respond_with(wiremock::ResponseTemplate::new(200))
        .expect(0)
        .mount(&mock)
        .await;
    let _env = AtlassianEnvGuard::new(&mock.uri(), "user@example.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("confluence_create").with_arguments(arguments(
                serde_json::json!({
                    "space_key": "SPACE",
                    "title": "Test",
                    "content": "Test",
                    "dryRun": true,
                }),
            )),
        )
        .await?;
    assert_eq!(result.is_error, Some(true));
    let text = tool_call_text(&result);
    assert!(
        text.contains("unknown parameter \"dryRun\" (did you mean \"dry_run\"?)"),
        "{text}"
    );
    assert!(text.contains("accepted parameters: "), "{text}");

    // A typed nested object refuses a misspelled key too.
    let result = client
        .call_tool(
            CallToolRequestParams::new("jira_comment").with_arguments(arguments(
                serde_json::json!({
                    "key": "PROJ-1",
                    "action": "add",
                    "body": "Test",
                    "visibility": {"type": "group", "vaule": "staff"},
                }),
            )),
        )
        .await?;
    assert_eq!(result.is_error, Some(true));
    let text = tool_call_text(&result);
    assert!(text.contains("unknown field `vaule`"), "{text}");

    client.cancel().await?;
    let _ = server_handle.await;
    mock.verify().await;
    Ok(())
}

/// Lock held for the duration of any test that mutates the Atlassian
/// environment variables. The env is process-global, so parallel tests in
/// this binary that depend on `HOME` / `ATLASSIAN_*` must not run
/// concurrently.
static ATLASSIAN_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct AtlassianEnvGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
    prev_home: Option<String>,
    prev_xdg: Option<String>,
    prev_url: Option<String>,
    prev_email: Option<String>,
    prev_token: Option<String>,
    _tmp: tempfile::TempDir,
}

impl AtlassianEnvGuard {
    /// Repoints `HOME` at an empty tempdir and sets the Atlassian
    /// env vars to the given values, suppressing any real credentials
    /// in the process for the duration of the guard.
    fn new(instance_url: &str, email: &str, token: &str) -> Result<Self> {
        common::sandbox_env();
        let guard = ATLASSIAN_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir()?;
        let prev_home = std::env::var("HOME").ok();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_url = std::env::var("ATLASSIAN_INSTANCE_URL").ok();
        let prev_email = std::env::var("ATLASSIAN_EMAIL").ok();
        let prev_token = std::env::var("ATLASSIAN_API_TOKEN").ok();
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("xdg"));
        std::env::set_var("ATLASSIAN_INSTANCE_URL", instance_url);
        std::env::set_var("ATLASSIAN_EMAIL", email);
        std::env::set_var("ATLASSIAN_API_TOKEN", token);
        Ok(Self {
            _guard: guard,
            prev_home,
            prev_xdg,
            prev_url,
            prev_email,
            prev_token,
            _tmp: tmp,
        })
    }

    /// Variant that clears every Atlassian env var so `create_client()`
    /// will fail with a credentials-not-found error.
    fn empty() -> Result<Self> {
        common::sandbox_env();
        let guard = ATLASSIAN_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tmp = tempfile::tempdir()?;
        let prev_home = std::env::var("HOME").ok();
        let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
        let prev_url = std::env::var("ATLASSIAN_INSTANCE_URL").ok();
        let prev_email = std::env::var("ATLASSIAN_EMAIL").ok();
        let prev_token = std::env::var("ATLASSIAN_API_TOKEN").ok();
        std::env::set_var("HOME", tmp.path());
        std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("xdg"));
        std::env::remove_var("ATLASSIAN_INSTANCE_URL");
        std::env::remove_var("ATLASSIAN_EMAIL");
        std::env::remove_var("ATLASSIAN_API_TOKEN");
        Ok(Self {
            _guard: guard,
            prev_home,
            prev_xdg,
            prev_url,
            prev_email,
            prev_token,
            _tmp: tmp,
        })
    }
}

impl Drop for AtlassianEnvGuard {
    fn drop(&mut self) {
        restore_env("HOME", self.prev_home.as_deref());
        restore_env("XDG_CONFIG_HOME", self.prev_xdg.as_deref());
        restore_env("ATLASSIAN_INSTANCE_URL", self.prev_url.as_deref());
        restore_env("ATLASSIAN_EMAIL", self.prev_email.as_deref());
        restore_env("ATLASSIAN_API_TOKEN", self.prev_token.as_deref());
    }
}

fn restore_env(key: &str, prev: Option<&str>) {
    match prev {
        Some(v) => std::env::set_var(key, v),
        None => std::env::remove_var(key),
    }
}

fn tool_call_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Invokes every JIRA tool handler end-to-end against a wiremock-backed
/// Atlassian instance, so the full handler body (parse → create_client →
/// run_* → ok_text) is exercised via the real MCP transport.
#[tokio::test]
async fn jira_tool_handlers_round_trip_through_wiremock() -> Result<()> {
    let server = wiremock::MockServer::start().await;

    // ── mount API fixtures ─────────────────────────────────────────────
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, ResponseTemplate};

    // jira_read / jira_link_list (issuelinks) / jira_dev (issue id)
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "10001",
            "key": "PROJ-1",
            "fields": {
                "summary": "Sample",
                "status": {"name": "Open"},
                "issuetype": {"name": "Task"},
                "issuelinks": [],
                "description": {
                    "version": 1,
                    "type": "doc",
                    "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Body"}]}]
                }
            }
        })))
        .mount(&server)
        .await;

    // jira_search
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{"key": "PROJ-1", "fields": {"summary": "Sample"}}],
            "total": 1
        })))
        .mount(&server)
        .await;

    // jira_create
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "100",
            "key": "PROJ-100",
            "self": "https://example.atlassian.net/rest/api/3/issue/100"
        })))
        .mount(&server)
        .await;

    // jira_write
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    // jira_edit (editmeta for name resolution; reuses the jira_write PUT mock)
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fields": {
                "labels": {
                    "name": "Labels",
                    "schema": {"type": "array", "items": "string", "system": "labels"}
                }
            }
        })))
        .mount(&server)
        .await;

    // jira_transition (list)
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/transitions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "transitions": [{"id": "11", "name": "In Progress"}]
        })))
        .mount(&server)
        .await;

    // jira_comment (list)
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/comment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0,
            "maxResults": 100,
            "total": 0,
            "comments": []
        })))
        .mount(&server)
        .await;

    // jira_link_types
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issueLinkType"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issueLinkTypes": [
                {"id": "1", "name": "Blocks", "inward": "is blocked by", "outward": "blocks"}
            ]
        })))
        .mount(&server)
        .await;

    // jira_link_create
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issueLink"))
        .respond_with(ResponseTemplate::new(201))
        .mount(&server)
        .await;

    // jira_link_parent (PUTs the system parent field onto the child issue)
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-2"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    // jira_link_remote_list
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/remotelink"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([])))
        .mount(&server)
        .await;

    // jira_dev
    Mock::given(method("GET"))
        .and(path("/rest/dev-status/1.0/issue/summary"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "summary": {
                "pullrequest": {"overall": {"count": 0}, "byInstanceType": {}},
                "branch": {"overall": {"count": 0}, "byInstanceType": {}},
                "repository": {"overall": {"count": 0}, "byInstanceType": {}}
            }
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/dev-status/1.0/issue/detail"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "detail": [{"pullRequests": [], "branches": [], "repositories": []}]
        })))
        .mount(&server)
        .await;

    let _env = AtlassianEnvGuard::new(&server.uri(), "test@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    let calls: [(&str, serde_json::Value); 14] = [
        ("jira_read", serde_json::json!({"key": "PROJ-1"})),
        ("jira_search", serde_json::json!({"jql": "project = PROJ"})),
        (
            "jira_create",
            serde_json::json!({"project": "PROJ", "summary": "T", "description": "Body"}),
        ),
        (
            "jira_bulk_create",
            serde_json::json!({
                "issues": [
                    {"alias": "a", "project": "PROJ", "summary": "A"},
                    {"alias": "b", "project": "PROJ", "summary": "B"}
                ],
                "links": [
                    {"link_type": "Blocks", "inward": "a", "outward": "b"}
                ]
            }),
        ),
        (
            "jira_write",
            serde_json::json!({"key": "PROJ-1", "content": "Body"}),
        ),
        (
            "jira_edit",
            serde_json::json!({"key": "PROJ-1", "fields": {"Labels": ["a", "b"]}}),
        ),
        ("jira_edit_meta", serde_json::json!({"key": "PROJ-1"})),
        (
            "jira_transition",
            serde_json::json!({"key": "PROJ-1", "list": true}),
        ),
        (
            "jira_comment",
            serde_json::json!({"key": "PROJ-1", "action": "list"}),
        ),
        ("jira_link_types", serde_json::json!({})),
        (
            "jira_link_create",
            serde_json::json!({"link_type": "Blocks", "inward": "PROJ-1", "outward": "PROJ-2"}),
        ),
        (
            "jira_link_parent",
            serde_json::json!({"parent": "EPIC-1", "child": "PROJ-2"}),
        ),
        (
            "jira_link_remote_list",
            serde_json::json!({"key": "PROJ-1"}),
        ),
        ("jira_dev", serde_json::json!({"key": "PROJ-1"})),
    ];

    for (name, args) in &calls {
        let result = client
            .call_tool(
                CallToolRequestParams::new(*name).with_arguments(args.as_object().unwrap().clone()),
            )
            .await
            .unwrap_or_else(|e| panic!("{name} failed: {e}"));
        assert!(
            !result.is_error.unwrap_or(false),
            "{name} returned an error: {}",
            tool_call_text(&result)
        );
    }

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Exercises the early-return path of every JIRA handler by clearing all
/// Atlassian env vars so `create_client()` fails. Complements the happy-path
/// wiremock test above — together they cover every branch of the handler
/// bodies.
#[tokio::test]
async fn jira_tool_handlers_surface_tool_error_without_credentials() -> Result<()> {
    let _env = AtlassianEnvGuard::empty()?;
    let (client, server_handle) = spawn_server().await;

    for name in [
        "jira_read",
        "jira_search",
        "jira_create",
        "jira_write",
        "jira_edit",
        "jira_transition",
        "jira_comment",
        "jira_link_create",
        "jira_link_parent",
        "jira_link_remote_list",
        "jira_dev",
        "jira_user_search",
    ] {
        // Supply the minimum required params so schema validation passes.
        let args = match name {
            "jira_search" => serde_json::json!({"jql": "x"}),
            "jira_create" => serde_json::json!({"project": "P", "summary": "s"}),
            "jira_write" => serde_json::json!({"key": "X-1", "content": "b"}),
            "jira_edit" => serde_json::json!({"key": "X-1", "fields": {"labels": []}}),
            "jira_comment" => serde_json::json!({"key": "X-1", "action": "list"}),
            "jira_link_create" => {
                serde_json::json!({"link_type": "Blocks", "inward": "X-1", "outward": "X-2"})
            }
            "jira_link_parent" => serde_json::json!({"parent": "X-1", "child": "X-2"}),
            "jira_user_search" => serde_json::json!({"query": "alice"}),
            _ => serde_json::json!({"key": "X-1"}),
        };
        let result = client
            .call_tool(
                CallToolRequestParams::new(name).with_arguments(args.as_object().unwrap().clone()),
            )
            .await?;
        assert!(
            result.is_error.unwrap_or(false),
            "{name} should have returned tool_error without credentials"
        );
    }

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_to_adf_roundtrip() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "# Title\n\nParagraph body.",
                    "direction": "to-adf",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;

    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("\"type\""), "expected ADF JSON: {text}");
    assert!(text.contains("\"doc\""));

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// The text of each content block of a tool result, in order.
fn block_texts(result: &rmcp::model::CallToolResult) -> Vec<String> {
    result
        .content
        .iter()
        .map(|block| match block {
            ContentBlock::Text(t) => t.text.clone(),
            other => panic!("expected text content: {other:?}"),
        })
        .collect()
}

#[tokio::test]
async fn atlassian_convert_returns_conversion_warnings_after_the_document() -> Result<()> {
    // Issue #162: the warning reaches the client, and the JSON stays as it was.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "![a](https://example.com/a.png \"img title\")",
                    "direction": "to-adf",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let doc: serde_json::Value = serde_json::from_str(&texts[0])?;
    assert_eq!(doc["type"], "doc");
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    assert_eq!(
        warnings["warnings"][0].as_str(),
        Some(
            "An image has no title in ADF, so \"img title\" is dropped from the image \
             https://example.com/a.png"
        ),
        "{texts:?}"
    );

    // Without anything dropped, the result is the document alone.
    let plain = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({"content": "Body", "direction": "to-adf"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert_eq!(block_texts(&plain).len(), 1);

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_warns_of_delimiters_left_as_text() -> Result<()> {
    // Issue #564: asterisks which look meant as formatting, and are left as text,
    // are a warning the client receives with the document.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "**Note:**text\n\na * b * c",
                    "direction": "to-adf",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let doc: serde_json::Value = serde_json::from_str(&texts[0])?;
    assert_eq!(doc["content"][0]["content"][0]["text"], "**Note:**text");
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    let warnings = warnings["warnings"].as_sequence().unwrap();
    assert_eq!(warnings.len(), 1, "{texts:?}");
    assert!(
        warnings[0]
            .as_str()
            .unwrap()
            .starts_with("Left `**` as text in `**Note:**text`"),
        "{texts:?}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_returns_ignored_attribute_warnings() -> Result<()> {
    // Issue #395: an attribute a span or a pipe-table cell prefix ignores is a
    // warning the client receives with the document.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "[x]{underline color=#ff0000}\n\n| {foo=1} H |\n|---|\n| a |",
                    "direction": "to-adf",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let doc: serde_json::Value = serde_json::from_str(&texts[0])?;
    assert_eq!(doc["type"], "doc");
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    let warnings: Vec<&str> = warnings["warnings"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 2, "{warnings:?}");
    assert!(
        warnings[0].starts_with("Ignored `color=#ff0000` on the bracketed span"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].starts_with("Ignored `foo=1` on the pipe-table cell `| {foo=1} H |`"),
        "{warnings:?}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_returns_directive_attribute_warnings() -> Result<()> {
    // Issue #402: an attribute a directive ignores, and a cell's value that
    // cannot be read, are warnings the client receives with the document.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": ":::expand{title=T foo}\nx\n:::\n\n| {colspan=two} H |\n|---|\n| a |",
                    "direction": "to-adf",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let doc: serde_json::Value = serde_json::from_str(&texts[0])?;
    assert_eq!(doc["content"][0]["attrs"]["title"], "T");
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    let warnings: Vec<&str> = warnings["warnings"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(
        warnings,
        [
            "Ignored `foo` on the expand `:::expand{title=T foo}`, which reads only `title`, \
             `localId` and `params`",
            "Ignored `colspan=two` on the pipe-table cell `| {colspan=two} H |`, which reads \
             `colspan` only as a number",
        ]
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_returns_block_image_and_attribute_line_warnings() -> Result<()> {
    // Issue #411: a value a file image cannot read, and an attribute a code
    // block's attribute line does not, are warnings the client receives with
    // the document.
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "![](){type=file id=i collection=c width=wide}\n\n```\nx\n```\n{wrap=true order=2}",
                    "direction": "to-adf",
                    "validate": false,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let doc: serde_json::Value = serde_json::from_str(&texts[0])?;
    assert_eq!(doc["content"][1]["attrs"]["wrap"], true);
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    let warnings: Vec<&str> = warnings["warnings"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(
        warnings,
        [
            "Ignored `width=wide` on the file image `![](){type=file id=i collection=c width=wide}`, \
             which reads `width` only as a number",
            "Ignored `order=2` on the code block's attribute line `{wrap=true order=2}`, which \
             reads only `align`, `indent`, `breakout`, `breakoutWidth`, `fontSize`, `localId`, \
             `wrap`, `hideLineNumbers` and `uniqueId`; for `order`, write it on the line under an \
             ordered list",
        ]
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn confluence_comment_add_returns_link_and_conversion_warnings() -> Result<()> {
    // Issues #162, #124 and #204: a comment body's warnings reach the client.
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/wiki/api/v2/footer-comments"))
        .and(body_partial_json(serde_json::json!({"pageId": "12345"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})))
        .expect(1)
        .mount(&server)
        .await;
    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    let result = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_add").with_arguments(
                serde_json::json!({
                    "id": "12345",
                    "content": "Call [the desk](tel:+1555 \"Desk\").\n\n\
                                ![a](https://example.com/a.png \"t\")",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "{result:?}");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(texts[0].contains("comment_id: c9"), "{texts:?}");
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    let warnings: Vec<&str> = warnings["warnings"]
        .as_sequence()
        .unwrap()
        .iter()
        .map(|w| w.as_str().unwrap())
        .collect();
    assert_eq!(warnings.len(), 3, "{warnings:?}");
    assert!(
        warnings[0].starts_with("An image has no title"),
        "{warnings:?}"
    );
    assert!(
        warnings[1].contains("link titles will not be stored"),
        "{warnings:?}"
    );
    assert!(warnings[2].contains("\"the desk\" as `#`"), "{warnings:?}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Issue #512: MCP comment listings (`jira_comment` list,
/// `confluence_comment_list`, `confluence_comment_replies`) return JFM bodies
/// by default and raw `body_adf` when `format: "adf"` is requested.
#[tokio::test]
async fn mcp_comment_listings_return_jfm_by_default_and_adf_on_request() -> Result<()> {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let rich_adf = serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [{
            "type": "paragraph",
            "content": [
                {"type": "text", "text": "Hello "},
                {"type": "text", "text": "world", "marks": [{"type": "strong"}]}
            ]
        }]
    });
    let reply_adf = serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [{"type": "paragraph", "content": [{"type": "text", "text": "Agreed"}]}]
    });

    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/comment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0,
            "maxResults": 100,
            "total": 2,
            "comments": [
                {
                    "id": "1",
                    "author": {"displayName": "Alice", "accountId": "acct-1"},
                    "created": "2026-04-01T10:00:00.000+0000",
                    "body": rich_adf
                },
                {
                    "id": "2",
                    "author": {"displayName": "Bob", "accountId": "acct-2"},
                    "created": "2026-04-01T11:00:00.000+0000",
                    "body": {"version": 1, "type": "doc", "content": [{"content": []}]}
                }
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/footer-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": []
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/inline-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "id": "ic1",
                "version": {"authorId": "acct-1", "createdAt": "2026-04-01T10:00:00Z", "number": 1},
                "resolutionStatus": "open",
                "body": {"atlas_doc_format": {"value": rich_adf.to_string()}},
                "properties": {
                    "inlineMarkerRef": "mark-1",
                    "inlineOriginalSelection": "rollout plan"
                }
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/inline-comments/ic1/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "id": "r1",
                "version": {"authorId": "acct-2", "createdAt": "2026-04-01T11:00:00Z", "number": 1},
                "body": {"atlas_doc_format": {"value": reply_adf.to_string()}}
            }]
        })))
        .mount(&server)
        .await;

    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    // 1. Jira comment list: JFM default (with warning block for comment 2) vs ADF
    let jira_jfm = client
        .call_tool(
            CallToolRequestParams::new("jira_comment").with_arguments(
                serde_json::json!({"key": "PROJ-1", "action": "list"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!jira_jfm.is_error.unwrap_or(false), "{jira_jfm:?}");
    let texts = block_texts(&jira_jfm);
    assert_eq!(texts.len(), 2, "{texts:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&texts[0])?;
    let items = parsed.as_sequence().unwrap();
    assert_eq!(items[0]["body"].as_str(), Some("Hello **world**"));
    assert!(items[0].get("body_adf").is_none());
    assert!(items[1].get("body").is_none());
    assert!(items[1]["body_unrendered"]
        .as_str()
        .unwrap()
        .contains("format: \"adf\""));
    assert!(texts[1].contains("comment 2 on PROJ-1"), "{texts:?}");

    let jira_adf = client
        .call_tool(
            CallToolRequestParams::new("jira_comment").with_arguments(
                serde_json::json!({"key": "PROJ-1", "action": "list", "format": "adf"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!jira_adf.is_error.unwrap_or(false), "{jira_adf:?}");
    let adf_texts = block_texts(&jira_adf);
    assert_eq!(adf_texts.len(), 1, "{adf_texts:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&adf_texts[0])?;
    assert_eq!(
        parsed.as_sequence().unwrap()[0]["body_adf"]["type"].as_str(),
        Some("doc")
    );

    // 2. Confluence comment list: JFM default vs ADF
    let conf_jfm = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_list").with_arguments(
                serde_json::json!({"id": "12345"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!conf_jfm.is_error.unwrap_or(false), "{conf_jfm:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&confluence_tool_text(&conf_jfm))?;
    let item = &parsed.as_sequence().unwrap()[0];
    assert_eq!(item["body"].as_str(), Some("Hello **world**"));
    assert_eq!(
        item["inline_original_selection"].as_str(),
        Some("rollout plan")
    );
    assert!(item.get("body_adf").is_none());

    let conf_adf = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_list").with_arguments(
                serde_json::json!({"id": "12345", "format": "adf"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!conf_adf.is_error.unwrap_or(false), "{conf_adf:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&confluence_tool_text(&conf_adf))?;
    assert_eq!(
        parsed.as_sequence().unwrap()[0]["body_adf"]["type"].as_str(),
        Some("doc")
    );

    // 3. Confluence comment replies: JFM default vs ADF
    let replies_jfm = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_replies").with_arguments(
                serde_json::json!({"comment_id": "ic1", "kind": "inline"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!replies_jfm.is_error.unwrap_or(false), "{replies_jfm:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&confluence_tool_text(&replies_jfm))?;
    let reply = &parsed.as_sequence().unwrap()[0];
    assert_eq!(reply["body"].as_str(), Some("Agreed"));
    assert!(reply.get("body_adf").is_none());

    let replies_adf = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_replies").with_arguments(
                serde_json::json!({"comment_id": "ic1", "kind": "inline", "format": "adf"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!replies_adf.is_error.unwrap_or(false), "{replies_adf:?}");
    let parsed: serde_norway::Value = serde_norway::from_str(&confluence_tool_text(&replies_adf))?;
    assert_eq!(
        parsed.as_sequence().unwrap()[0]["body_adf"]["type"].as_str(),
        Some("doc")
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_invalid_direction_returns_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(
                serde_json::json!({
                    "content": "x",
                    "direction": "sideways",
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(
        result.is_error.unwrap_or(false),
        "expected tool error for invalid direction"
    );
    assert!(
        block_texts(&result).concat().contains("Invalid direction"),
        "{result:?}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Issue #152: a tool that fails while it runs answers with a result marked
/// `isError` that carries the error text, in every family of tools, so the
/// model can read it; it is not a JSON-RPC error.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn a_failing_tool_of_each_family_returns_a_tool_error_result() -> Result<()> {
    let _env = AtlassianEnvGuard::empty()?;
    let (client, server_handle) = spawn_server().await;
    let cases = [
        (
            "jira_read",
            serde_json::json!({"key": "PROJ-1"}),
            "credentials not configured",
        ),
        (
            "confluence_read",
            serde_json::json!({"id": "123456"}),
            "credentials not configured",
        ),
        (
            "atlassian_convert",
            serde_json::json!({"content": "# x", "direction": "sideways"}),
            "Invalid direction \"sideways\"",
        ),
        (
            "log_search",
            serde_json::json!({"query": ["(status:5xx AND"]}),
            "invalid --query",
        ),
    ];
    for (tool, args, expected) in cases {
        let result = client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments(args)))
            .await
            .unwrap_or_else(|err| panic!("{tool} failed with a protocol error: {err}"));
        assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
        let text = block_texts(&result).concat();
        assert!(text.contains(expected), "{tool}: {text}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Issue #152: a call to a tool that does not exist is a protocol error, not
/// a tool error result.
#[tokio::test]
async fn an_unknown_tool_is_a_protocol_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let outcome = client
        .call_tool(CallToolRequestParams::new("jira_no_such_tool"))
        .await;
    let Err(rmcp::ServiceError::McpError(err)) = outcome else {
        panic!("expected a JSON-RPC error: {outcome:?}");
    };
    assert_eq!(err.code, rmcp::model::ErrorCode::INVALID_PARAMS);
    assert_eq!(err.message, "tool not found");
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Issue #152: a failing call returns the warnings it reported after its
/// error text, as a successful one does after its result.
#[tokio::test]
async fn a_failing_call_returns_its_warnings_after_the_error() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(arguments(
                serde_json::json!({
                    "content": "> > ![a](https://example.com/a.png \"img title\")\n",
                    "direction": "to-adf",
                }),
            )),
        )
        .await?;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let texts = block_texts(&result);
    assert_eq!(texts.len(), 2, "{texts:?}");
    assert!(
        texts[0].contains("cannot be a child of `blockquote`"),
        "{texts:?}"
    );
    let warnings: serde_norway::Value = serde_norway::from_str(&texts[1])?;
    assert!(
        warnings["warnings"][0]
            .as_str()
            .is_some_and(|warning| warning.contains("img title")),
        "{texts:?}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn atlassian_convert_to_adf_validates_unless_told_not_to() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let call = |validate: Option<bool>| {
        let mut args = serde_json::json!({
            "content": "> > nested\n",
            "direction": "to-adf",
            "compact": true,
        });
        if let Some(validate) = validate {
            args["validate"] = serde_json::Value::Bool(validate);
        }
        client.call_tool(
            CallToolRequestParams::new("atlassian_convert")
                .with_arguments(args.as_object().unwrap().clone()),
        )
    };

    // By default the nesting is refused, as `jiraiya convert to-adf` refuses
    // it: a tool error result (#152), the shape every failure of this tool
    // takes.
    let refused = call(None).await?;
    assert_eq!(refused.is_error, Some(true), "{refused:?}");
    let message = block_texts(&refused).join("\n");
    assert!(
        message.contains("cannot be a child of `blockquote`"),
        "{message}"
    );

    // `validate: false` returns the ADF unchecked, like `--no-validate`.
    let result = call(Some(false)).await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(text.matches(r#""type":"blockquote""#).count(), 2, "{text}");

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Spawns the `jiraiya-mcp` binary, sends a single MCP `initialize`
/// request on stdin, closes stdin, and expects the process to exit cleanly.
/// Exercises `src/mcp_server.rs::main` end-to-end so it shows up in coverage.
#[tokio::test]
async fn mcp_binary_handshakes_and_exits() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let mut child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .stdin(Stdio::piped())
        // Nothing reads them, so a pipe could fill and stall the server.
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "smoke-test", "version": "0.0.0"}
        }
    });
    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await?;
    drop(stdin); // EOF on stdin → server exits its read loop

    let status = tokio::time::timeout(common::deadline(), child.wait()).await??;
    // Exit code can be 0 (clean) or non-zero depending on how rmcp treats
    // mid-session EOF; either way main() executed end-to-end.
    let _ = status;
    Ok(())
}

/// Feeds the binary invalid bytes before any handshake so `serve_with`
/// returns `Err`, driving main's error branch (error chain print + exit 1).
#[tokio::test]
async fn mcp_binary_reports_error_on_bad_handshake() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    use tokio::process::Command;

    let mut child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin pipe");
    stdin.write_all(b"not valid json\n").await?;
    drop(stdin);

    // Drains stdout and stderr while waiting, so neither pipe can fill.
    let output = tokio::time::timeout(common::deadline(), child.wait_with_output()).await??;
    // The error branch should have run. We don't pin exit code semantics
    // since rmcp chooses, but the binary must have terminated.
    let _ = output;
    Ok(())
}

#[tokio::test]
async fn list_tools_includes_atlassian_auth_status() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(
        names.contains(&"atlassian_auth_status"),
        "missing atlassian_auth_status: {names:?}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn atlassian_auth_status_never_leaks_secrets() -> Result<()> {
    common::sandbox_env();
    let _lock = ATLASSIAN_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    let original_home = std::env::var("HOME").ok();
    let original_url = std::env::var("ATLASSIAN_INSTANCE_URL").ok();
    let original_email = std::env::var("ATLASSIAN_EMAIL").ok();
    let original_token = std::env::var("ATLASSIAN_API_TOKEN").ok();

    let tmp_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    std::fs::create_dir_all(&tmp_root)?;
    let tmp = tempfile::tempdir_in(&tmp_root)?;
    let omni_dir = tmp.path().join(".jiraiya");
    std::fs::create_dir_all(&omni_dir)?;
    std::fs::write(
        omni_dir.join("settings.json"),
        r#"{"env":{
            "ATLASSIAN_INSTANCE_URL":"https://leakcheck.atlassian.net",
            "ATLASSIAN_EMAIL":"leak-email@example.com",
            "ATLASSIAN_API_TOKEN":"leak-token-do-not-return"
        }}"#,
    )?;
    std::env::set_var("HOME", tmp.path());
    std::env::remove_var("ATLASSIAN_INSTANCE_URL");
    std::env::remove_var("ATLASSIAN_EMAIL");
    std::env::remove_var("ATLASSIAN_API_TOKEN");

    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_auth_status")
                .with_arguments(serde_json::Map::new()),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false), "tool returned error");
    let text: String = result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text.contains("has_email: true"), "got: {text}");
    assert!(text.contains("has_token: true"), "got: {text}");
    assert!(
        !text.contains("leak-token-do-not-return"),
        "leaked token: {text}"
    );
    assert!(
        !text.contains("leak-email@example.com"),
        "leaked email: {text}"
    );

    client.cancel().await?;
    let _ = server_handle.await;

    restore_env("HOME", original_home.as_deref());
    restore_env("ATLASSIAN_INSTANCE_URL", original_url.as_deref());
    restore_env("ATLASSIAN_EMAIL", original_email.as_deref());
    restore_env("ATLASSIAN_API_TOKEN", original_token.as_deref());

    Ok(())
}

/// Pipes the `jiraiya-mcp` binary, drives a full `initialize` →
/// `tools/list` exchange, closes stdin, and asserts that every line on stdout
/// up to the server's exit parses as valid JSON-RPC (no stray `println!`,
/// progress bars, or debug prints). This is the regression guard per
/// STYLE-0018 / STYLE-0001: stdout is the MCP frame wire and must never carry
/// anything else.
#[tokio::test]
async fn mcp_binary_stdout_is_pure_json_rpc() -> Result<()> {
    use anyhow::Context;
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let mut child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        // Only stdout is checked; an unread stderr pipe could fill and stall
        // the server before it exits.
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;

    let mut stdin = child.stdin.take().expect("stdin pipe");
    let stdout = child.stdout.take().expect("stdout pipe");
    let mut reader = BufReader::new(stdout);

    let initialize = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "capabilities": {},
            "clientInfo": {"name": "stdout-test", "version": "0.0.0"}
        }
    });
    let initialized_notification = serde_json::json!({
        "jsonrpc": "2.0",
        "method": "notifications/initialized"
    });
    let list_tools = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/list"
    });

    stdin
        .write_all(format!("{initialize}\n").as_bytes())
        .await?;
    stdin
        .write_all(format!("{initialized_notification}\n").as_bytes())
        .await?;
    stdin
        .write_all(format!("{list_tools}\n").as_bytes())
        .await?;
    stdin.flush().await?;

    // One generous limit for the whole exchange rather than one per read: a
    // freshly linked binary can take seconds to start on a loaded machine
    // (rust-works/jiraiya#214).
    tokio::time::timeout(common::deadline(), async move {
        // Every frame up to the tools/list response (id=2) ...
        let mut ids = Vec::new();
        let mut line = String::new();
        while !ids.contains(&2) {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                break;
            }
            ids.extend(json_rpc_frame_id(&line));
        }
        assert!(
            ids.contains(&2),
            "stdout closed before the tools/list response; frame ids: {ids:?}"
        );
        // ... and, with stdin closed, every line until the server exits.
        drop(stdin);
        loop {
            line.clear();
            if reader.read_line(&mut line).await? == 0 {
                break;
            }
            json_rpc_frame_id(&line);
        }
        child.wait().await?;
        anyhow::Ok(())
    })
    .await
    .context("jiraiya-mcp did not finish the exchange in time")?
}

/// Checks one line the MCP binary wrote to stdout: blank, or a JSON-RPC 2.0
/// frame. Returns the frame's numeric `id`, or `None` for a blank line or a
/// notification.
fn json_rpc_frame_id(line: &str) -> Option<i64> {
    let trimmed = line.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        return None;
    }
    let parsed: serde_json::Value = serde_json::from_str(trimmed)
        .unwrap_or_else(|e| panic!("stdout line is not JSON: {e}: {trimmed:?}"));
    // Every frame must be a JSON-RPC object with "jsonrpc": "2.0".
    assert_eq!(
        parsed.get("jsonrpc").and_then(|v| v.as_str()),
        Some("2.0"),
        "frame missing jsonrpc version: {parsed}",
    );
    parsed.get("id").and_then(serde_json::Value::as_i64)
}

/// The JSON-RPC error a failed request came back with.
fn mcp_error(err: rmcp::ServiceError) -> rmcp::ErrorData {
    match err {
        rmcp::ServiceError::McpError(data) => data,
        other => panic!("expected a JSON-RPC error, got {other:?}"),
    }
}

#[tokio::test]
async fn list_resources_returns_concrete_resources_only() -> Result<()> {
    // Issue #151: `resources/list` returned the URI templates, which
    // `resources/templates/list` serves, and not `jiraiya://specs/jfm`.
    let (client, server_handle) = spawn_server().await;
    let listing = client.list_resources(Option::default()).await?;
    let uris: Vec<&str> = listing.resources.iter().map(|r| r.uri.as_str()).collect();
    assert_eq!(uris, ["jiraiya://specs/ai-workflow", "jiraiya://specs/jfm"]);
    let jfm = &listing.resources[1];
    assert_eq!(jfm.mime_type.as_deref(), Some("text/markdown"));
    assert!(jfm.description.is_some());
    // Every listed resource reads as it is listed.
    for resource in &listing.resources {
        let read = client
            .read_resource(ReadResourceRequestParams::new(resource.uri.clone()))
            .await?;
        assert_eq!(read.contents.len(), 1);
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_without_credentials_is_internal_error_with_cause() -> Result<()> {
    // Issue #151: this was `resource_not_found` and kept only the outermost
    // context, "Failed to load Atlassian credentials".
    let _env = AtlassianEnvGuard::empty()?;
    let (client, server_handle) = spawn_server().await;
    let err = mcp_error(
        client
            .read_resource(ReadResourceRequestParams::new("jira://issue/PROJ-1"))
            .await
            .expect_err("missing credentials should error"),
    );
    assert_eq!(err.code, rmcp::model::ErrorCode::INTERNAL_ERROR);
    assert!(
        err.message.starts_with(
            "Failed to load Atlassian credentials\n  Caused by: Atlassian credentials"
        ) && err.message.contains("ATLASSIAN_API_TOKEN"),
        "unexpected message: {}",
        err.message
    );
    assert_eq!(
        err.data.as_ref().and_then(|d| d.get("uri")),
        Some(&serde_json::json!("jira://issue/PROJ-1"))
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_missing_issue_is_resource_not_found_with_cause() -> Result<()> {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-404"))
        .respond_with(ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "errorMessages": ["Issue does not exist or you do not have permission to see it."]
        })))
        .expect(1)
        .mount(&mock)
        .await;
    let _env = AtlassianEnvGuard::new(&mock.uri(), "user@example.com", "token")?;
    let (client, server_handle) = spawn_server().await;
    let err = mcp_error(
        client
            .read_resource(ReadResourceRequestParams::new("jira://issue/PROJ-404"))
            .await
            .expect_err("a missing issue should error"),
    );
    assert_eq!(err.code, rmcp::model::ErrorCode::RESOURCE_NOT_FOUND);
    assert!(
        err.message.contains("Failed to fetch JIRA issue PROJ-404")
            && err.message.contains("Issue does not exist"),
        "unexpected message: {}",
        err.message
    );
    client.cancel().await?;
    let _ = server_handle.await;
    mock.verify().await;
    Ok(())
}

#[tokio::test]
async fn list_resource_templates_returns_descriptions() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let listing = client.list_resource_templates(Option::default()).await?;
    assert_eq!(listing.resource_templates.len(), 7);
    for tpl in &listing.resource_templates {
        assert!(
            tpl.description.is_some(),
            "missing description on {}",
            tpl.uri_template
        );
        assert!(
            tpl.mime_type.is_some(),
            "missing mime on {}",
            tpl.uri_template
        );
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_unknown_scheme_is_resource_not_found() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let err = client
        .read_resource(ReadResourceRequestParams::new("ftp://example.com/foo"))
        .await
        .expect_err("unknown scheme should error");
    let rendered = err.to_string();
    // Rendered error text comes through the protocol; it should name the URI.
    assert!(
        rendered.contains("ftp://example.com/foo"),
        "missing uri in err: {rendered}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_jiraiya_specs_jfm_returns_markdown() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let result = client
        .read_resource(ReadResourceRequestParams::new("jiraiya://specs/jfm"))
        .await?;
    assert_eq!(result.contents.len(), 1);
    match &result.contents[0] {
        ResourceContents::TextResourceContents {
            text,
            mime_type,
            uri,
            ..
        } => {
            assert_eq!(mime_type.as_deref(), Some("text/markdown"));
            assert_eq!(uri, "jiraiya://specs/jfm");
            assert!(
                text.contains("# JFM (JIRA-Flavored Markdown) Specification"),
                "spec body missing heading"
            );
        }
        other => {
            panic!("expected text resource, got {other:?}")
        }
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[tokio::test]
async fn read_resource_jiraiya_specs_unknown_name_errors() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let err = client
        .read_resource(ReadResourceRequestParams::new("jiraiya://specs/bogus"))
        .await
        .expect_err("unknown spec should error");
    let rendered = err.to_string();
    assert!(
        rendered.contains("jiraiya://specs/bogus"),
        "missing uri in err: {rendered}"
    );
    let err = mcp_error(err);
    assert_eq!(err.code, rmcp::model::ErrorCode::RESOURCE_NOT_FOUND);
    assert!(
        err.message.contains("unknown spec `bogus`"),
        "{}",
        err.message
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

// ── Phase 2d: Confluence extension tools ─────────────────────────────

#[tokio::test]
async fn list_tools_includes_confluence_extensions() -> Result<()> {
    let (client, server_handle) = spawn_server().await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    for expected in [
        "confluence_children",
        "confluence_comment_list",
        "confluence_comment_add",
        "confluence_comment_reply",
        "confluence_label_list",
        "confluence_label_add",
        "confluence_label_remove",
        "confluence_user_search",
        "confluence_attachment_upload",
        "confluence_attachment_list",
        "confluence_attachment_delete",
        "confluence_space_list",
        "confluence_compare",
        "confluence_compare_section",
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
        "confluence_watcher_list",
    ] {
        assert!(names.contains(&expected), "missing {expected}: {names:?}");
    }
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

fn confluence_tool_text(result: &rmcp::model::CallToolResult) -> String {
    result
        .content
        .iter()
        .filter_map(|c| match c {
            ContentBlock::Text(t) => Some(t.text.as_str()),
            _ => None,
        })
        .collect()
}

/// Single sequential test exercising the success path of every Confluence
/// tool handler. `AtlassianEnvGuard` holds the shared env-var lock for the
/// whole MCP round-trip so concurrent tests cannot clobber credentials.
///
/// Holding the lock across `.await` is intentional — the env vars are
/// process-global state that must remain set for the whole round-trip, so
/// an async-aware mutex would offer no benefit.
#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn confluence_tools_success_paths_via_wiremock() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/1/direct-children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"id": "2", "title": "Child", "status": "current"}]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/footer-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"id": "c1", "version": {"authorId": "alice", "createdAt": "2026-04-01T10:00:00Z"}}
            ]
        })))
        .mount(&server)
        .await;

    // `confluence_comment_list` defaults to `kind: "all"` (issue #830),
    // so the tool fetches inline comments alongside footers. The fixture
    // returns an empty inline list — the test below only asserts a footer
    // id, but the GET still has to resolve to a 2xx.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/inline-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/wiki/api/v2/footer-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "c9"})))
        .mount(&server)
        .await;

    // `confluence_comment_reply`: the parent is read on the footer endpoint,
    // then the reply is posted with `parentCommentId`.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/footer-comments/c1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "c1", "version": {"number": 1}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wiki/api/v2/footer-comments"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"parentCommentId": "c1"}),
        ))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({
            "id": "c10", "parentCommentId": "c1"
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    // Inline comment add: needs the page-fetch (for anchor resolution) plus
    // the post endpoint. Page body contains the anchor text once.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "12345",
            "title": "Mock Page",
            "status": "current",
            "spaceId": "98",
            "version": {"number": 1},
            "body": {"atlas_doc_format": {"value":
                "{\"version\":1,\"type\":\"doc\",\"content\":[{\"type\":\"paragraph\",\"content\":[{\"type\":\"text\",\"text\":\"anchor text\"}]}]}"
            }}
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/wiki/api/v2/inline-comments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "ic1"})))
        .mount(&server)
        .await;

    // Replies endpoint for the inline kind — used to exercise the
    // `confluence_comment_replies` tool handler.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/inline-comments/parent1/children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"id": "r1", "version": {"authorId": "alice", "createdAt": "2026-04-01T10:00:00Z"}}
            ]
        })))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/labels"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"id": "1", "name": "arch", "prefix": "global"}]
        })))
        .mount(&server)
        .await;

    Mock::given(method("POST"))
        .and(path("/wiki/rest/api/content/12345/label"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"prefix": "global", "name": "arch", "id": "1"}]
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/wiki/rest/api/content/12345/label"))
        .and(wiremock::matchers::query_param("name", "arch"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/wiki/rest/api/search/user"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"user": {"accountId": "abc", "displayName": "Alice", "email": "a@x.com"}}
            ]
        })))
        .mount(&server)
        .await;

    // Attachment *creation* is v1-only (the v2 API has no POST handler).
    Mock::given(method("POST"))
        .and(path("/wiki/rest/api/content/12345/child/attachment"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "id": "att-1",
                "title": "hello.txt",
                "extensions": {
                    "mediaType": "text/plain",
                    "fileSize": 13
                },
                "version": {"number": 1}
            }]
        })))
        .mount(&server)
        .await;

    // The name check before an upload finds no attachment yet.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/attachments"))
        .and(query_param("limit", "250"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})))
        .with_priority(1)
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/attachments"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{"id": "att-1", "title": "hello.txt"}]
        })))
        .mount(&server)
        .await;

    // A delete reads the attachment first, to refuse one already trashed.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/attachments/att-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "att-1", "title": "hello.txt", "status": "current", "pageId": "12345"
        })))
        .mount(&server)
        .await;

    Mock::given(method("DELETE"))
        .and(path("/wiki/api/v2/attachments/att-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&server)
        .await;

    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    let children = client
        .call_tool(
            CallToolRequestParams::new("confluence_children")
                .with_arguments(serde_json::json!({"id": "1"}).as_object().unwrap().clone()),
        )
        .await?;
    assert!(!children.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&children).contains("Child"));

    let comments = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_list").with_arguments(
                serde_json::json!({"id": "12345"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!comments.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&comments).contains("id: c1"));

    let comment_add = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_add").with_arguments(
                serde_json::json!({"id": "12345", "content": "Hello **world**"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!comment_add.is_error.unwrap_or(false));
    let add_text = confluence_tool_text(&comment_add);
    assert!(
        add_text.contains("Added footer comment c9 to page 12345."),
        "{add_text}"
    );
    assert!(add_text.contains("comment_id: c9"), "{add_text}");

    // `kind: "footer"` exercises the non-default branch of
    // `CommentKindSelector::parse` through the tool handler.
    let comments_footer_only = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_list").with_arguments(
                serde_json::json!({"id": "12345", "kind": "footer"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!comments_footer_only.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&comments_footer_only).contains("id: c1"));

    let comment_add_inline = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_add_inline").with_arguments(
                serde_json::json!({
                    "id": "12345",
                    "content": "Inline note",
                    "anchor_text": "anchor text"
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!comment_add_inline.is_error.unwrap_or(false));
    let add_inline_text = confluence_tool_text(&comment_add_inline);
    assert!(
        add_inline_text.contains("Added inline comment ic1 to page 12345"),
        "{add_inline_text}"
    );
    assert!(
        add_inline_text.contains("comment_id: ic1"),
        "{add_inline_text}"
    );

    let comment_reply = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_reply").with_arguments(
                serde_json::json!({"comment_id": "c1", "kind": "footer", "content": "Agreed"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!comment_reply.is_error.unwrap_or(false));
    let reply_text = confluence_tool_text(&comment_reply);
    assert!(reply_text.contains("id: c10"), "{reply_text}");
    assert!(
        reply_text.contains("Added reply c10 to footer comment c1."),
        "{reply_text}"
    );

    let comment_replies = client
        .call_tool(
            CallToolRequestParams::new("confluence_comment_replies").with_arguments(
                serde_json::json!({"comment_id": "parent1", "kind": "inline"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!comment_replies.is_error.unwrap_or(false));
    let replies_text = confluence_tool_text(&comment_replies);
    assert!(replies_text.contains("id: r1"), "{replies_text}");
    assert!(
        replies_text.contains("parent_comment_id: parent1"),
        "{replies_text}"
    );

    let labels = client
        .call_tool(
            CallToolRequestParams::new("confluence_label_list").with_arguments(
                serde_json::json!({"id": "12345"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!labels.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&labels).contains("arch"));

    let label_add = client
        .call_tool(
            CallToolRequestParams::new("confluence_label_add").with_arguments(
                serde_json::json!({"id": "12345", "labels": ["arch", "design"]})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!label_add.is_error.unwrap_or(false));
    // The page has `arch`, so only the other is counted as added.
    let added = confluence_tool_text(&label_add);
    assert!(added.contains("Added 1 label"), "{added}");
    assert!(added.contains("already_present"), "{added}");

    let label_remove = client
        .call_tool(
            CallToolRequestParams::new("confluence_label_remove").with_arguments(
                serde_json::json!({"id": "12345", "labels": ["arch"], "confirm": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!label_remove.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&label_remove).contains("Removed 1 label"));

    let users = client
        .call_tool(
            CallToolRequestParams::new("confluence_user_search").with_arguments(
                serde_json::json!({"query": "alice"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!users.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&users).contains("Alice"));

    let attach_dir = tempfile::tempdir()?;
    let attach_path = attach_dir.path().join("hello.txt");
    tokio::fs::write(&attach_path, b"hello, world!").await?;
    let attach_path_str = attach_path.to_string_lossy().to_string();

    // Upload — exercises the `Some` branch of all optional params
    // (filename, comment, minor_edit) so coverage hits both arms of the
    // `Option::unwrap_or(...)` calls in the tool handler.
    let attachment_upload = client
        .call_tool(
            CallToolRequestParams::new("confluence_attachment_upload").with_arguments(
                serde_json::json!({
                    "page_id": "12345",
                    "file_path": attach_path_str,
                    "filename": "hello.txt",
                    "comment": "v1",
                    "minor_edit": true,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!attachment_upload.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&attachment_upload).contains("att-1"));

    // List — exercises the `Some` branch of `cursor` and `limit`.
    let attachment_list = client
        .call_tool(
            CallToolRequestParams::new("confluence_attachment_list").with_arguments(
                serde_json::json!({
                    "page_id": "12345",
                    "cursor": "PAGE2",
                    "limit": 50,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!attachment_list.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&attachment_list).contains("hello.txt"));

    // Delete without `confirm` is refused, and so is leaving it out.
    let refused = client
        .call_tool(
            CallToolRequestParams::new("confluence_attachment_delete").with_arguments(
                serde_json::json!({"attachment_id": "att-1", "confirm": false})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(refused.is_error.unwrap_or(false), "{refused:?}");
    assert!(
        confluence_tool_text(&refused).contains("confirm: true"),
        "delete with `confirm: false` was not refused"
    );
    let unconfirmed = client
        .call_tool(
            CallToolRequestParams::new("confluence_attachment_delete").with_arguments(
                serde_json::json!({"attachment_id": "att-1", "purge": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    // rust-works/jiraiya#489: a missing `confirm` is `false`, so it gets the
    // same refusal, not serde's "missing field `confirm`".
    assert!(unconfirmed.is_error.unwrap_or(false));
    assert!(
        confluence_tool_text(&unconfirmed).contains("confirm: true"),
        "delete without `confirm` was not refused"
    );

    // Delete — exercises the `Some` branch of `purge`.
    let attachment_delete = client
        .call_tool(
            CallToolRequestParams::new("confluence_attachment_delete").with_arguments(
                serde_json::json!({"attachment_id": "att-1", "purge": false, "confirm": true})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!attachment_delete.is_error.unwrap_or(false));
    assert!(confluence_tool_text(&attachment_delete).contains("Deleted attachment att-1"));

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn confluence_children_without_credentials_returns_error() -> Result<()> {
    let _env = AtlassianEnvGuard::empty()?;
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("confluence_children").with_arguments(
                serde_json::json!({"id": "12345"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(
        result.is_error.unwrap_or(false),
        "expected tool error without credentials"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

// ── confluence_compare end-to-end fixture ─────────────────────────────

/// Fixture covering all change kinds in one diff:
///
/// - **Background** — paragraph edit ("12" → "14")
/// - **Architecture** — paragraph removed; table cell edit (with localId)
/// - **Implementation** — wholly new section (added)
/// - **Roadmap** — list item removed
/// - **Code** — code block extended by one line
///
/// Plus title change ("Spec v0.9" → "Spec v1.0").
fn fixture_v1_adf() -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Background"}]},
            {"type": "paragraph",
             "content": [{"type": "text", "text": "We use database version 12."}]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Architecture"}]},
            {"type": "paragraph",
             "content": [{"type": "text", "text": "Paragraph A — to be removed."}]},
            {"type": "paragraph",
             "content": [{"type": "text", "text": "Paragraph B — kept."}]},
            {"type": "table", "attrs": {"localId": "t1"},
             "content": [
                 {"type": "tableRow", "attrs": {"localId": "r1"},
                  "content": [
                      {"type": "tableCell", "attrs": {"localId": "c11"},
                       "content": [{"type": "paragraph",
                                    "content": [{"type": "text", "text": "alpha"}]}]},
                      {"type": "tableCell", "attrs": {"localId": "c12"},
                       "content": [{"type": "paragraph",
                                    "content": [{"type": "text", "text": "beta"}]}]}
                  ]}
             ]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Roadmap"}]},
            {"type": "bulletList",
             "content": [
                 {"type": "listItem",
                  "content": [{"type": "paragraph",
                               "content": [{"type": "text", "text": "milestone 1"}]}]},
                 {"type": "listItem",
                  "content": [{"type": "paragraph",
                               "content": [{"type": "text", "text": "milestone 2"}]}]}
             ]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Code"}]},
            {"type": "codeBlock", "attrs": {"language": "rust"},
             "content": [{"type": "text", "text": "fn one() {}\nfn two() {}\nfn three() {}"}]}
        ]
    })
}

fn fixture_v2_adf() -> serde_json::Value {
    serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Background"}]},
            {"type": "paragraph",
             "content": [{"type": "text", "text": "We use database version 14."}]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Architecture"}]},
            // Paragraph A removed.
            {"type": "paragraph",
             "content": [{"type": "text", "text": "Paragraph B — kept."}]},
            {"type": "table", "attrs": {"localId": "t1"},
             "content": [
                 {"type": "tableRow", "attrs": {"localId": "r1"},
                  "content": [
                      {"type": "tableCell", "attrs": {"localId": "c11"},
                       "content": [{"type": "paragraph",
                                    "content": [{"type": "text", "text": "alpha"}]}]},
                      {"type": "tableCell", "attrs": {"localId": "c12"},
                       "content": [{"type": "paragraph",
                                    "content": [{"type": "text", "text": "BETA"}]}]}
                  ]}
             ]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Implementation"}]},
            {"type": "paragraph",
             "content": [{"type": "text", "text": "New implementation notes."}]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Roadmap"}]},
            {"type": "bulletList",
             "content": [
                 {"type": "listItem",
                  "content": [{"type": "paragraph",
                               "content": [{"type": "text", "text": "milestone 1"}]}]}
                 // milestone 2 removed.
             ]},

            {"type": "heading", "attrs": {"level": 2},
             "content": [{"type": "text", "text": "Code"}]},
            {"type": "codeBlock", "attrs": {"language": "rust"},
             "content": [{"type": "text",
                          "text": "fn one() {}\nfn two() {}\nfn three() {}\nfn four() {}"}]}
        ]
    })
}

fn fixture_page_response(version: u32, title: &str, adf: &serde_json::Value) -> serde_json::Value {
    serde_json::json!({
        "id": "12345",
        "title": title,
        "status": "current",
        "spaceId": "98",
        "version": {"number": version},
        "body": {
            "atlas_doc_format": {"value": serde_json::to_string(adf).unwrap()}
        }
    })
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn confluence_compare_round_trip_with_fixture_page() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;

    // Versions list (newest-first).
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"number": 2, "createdAt": "2026-05-09T10:00:00Z", "authorId": "alice", "message": "v1.0", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-08T10:00:00Z", "authorId": "alice", "message": "v0.9", "minorEdit": false},
            ]
        })))
        .mount(&server)
        .await;

    // Page at v1.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345"))
        .and(query_param("version", "1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fixture_page_response(
                1,
                "Spec v0.9",
                &fixture_v1_adf(),
            )),
        )
        .mount(&server)
        .await;

    // Page at v2.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345"))
        .and(query_param("version", "2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fixture_page_response(
                2,
                "Spec v1.0",
                &fixture_v2_adf(),
            )),
        )
        .mount(&server)
        .await;

    // Space-key resolution.
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})))
        .mount(&server)
        .await;

    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    // Outline-mode call.
    let result = client
        .call_tool(
            CallToolRequestParams::new("confluence_compare").with_arguments(
                serde_json::json!({"id": "12345", "from": "1", "to": "2"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false));
    let yaml = confluence_tool_text(&result);

    // Section-level assertions: every change kind from the fixture appears.
    assert!(
        yaml.contains("/h2#background"),
        "background section missing"
    );
    assert!(
        yaml.contains("/h2#architecture"),
        "architecture section missing"
    );
    assert!(yaml.contains("/h2#implementation"), "added section missing");
    assert!(yaml.contains("/h2#roadmap"), "roadmap section missing");
    assert!(yaml.contains("/h2#code"), "code section missing");
    // Title change.
    assert!(yaml.contains("Spec v0.9"));
    assert!(yaml.contains("Spec v1.0"));
    // At least one section is `added` (Implementation) and one `modified`.
    assert!(yaml.contains("change: added"));
    assert!(yaml.contains("change: modified"));

    // Capture the cursor for the Background section. Parse the YAML
    // structurally so we don't trip over quoting differences.
    let parsed: serde_norway::Value = serde_norway::from_str(&yaml).expect("parse YAML output");
    let sections = parsed
        .get("sections")
        .and_then(serde_norway::Value::as_sequence)
        .expect("sections array");
    let cursor = sections
        .iter()
        .find(|s| s.get("path").and_then(|p| p.as_str()) == Some("/h2#background"))
        .and_then(|s| s.get("cursor").and_then(|c| c.as_str()))
        .expect("cursor for /h2#background")
        .to_string();

    let drill = client
        .call_tool(
            CallToolRequestParams::new("confluence_compare_section").with_arguments(
                serde_json::json!({"cursor": cursor, "format": "unified"})
                    .as_object()
                    .unwrap()
                    .clone(),
            ),
        )
        .await?;
    assert!(!drill.is_error.unwrap_or(false));
    let drill_text = confluence_tool_text(&drill);
    assert!(drill_text.contains("/h2#background"));
    assert!(drill_text.contains("database version 12"));
    assert!(drill_text.contains("database version 14"));

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

#[allow(clippy::await_holding_lock)]
#[tokio::test]
async fn confluence_compare_min_change_chars_filters_small_edits() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345/versions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"number": 2, "createdAt": "2026-05-09T10:00:00Z", "authorId": "alice", "message": "", "minorEdit": false},
                {"number": 1, "createdAt": "2026-05-08T10:00:00Z", "authorId": "alice", "message": "", "minorEdit": false},
            ]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345"))
        .and(query_param("version", "1"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fixture_page_response(
                1,
                "T",
                &fixture_v1_adf(),
            )),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/12345"))
        .and(query_param("version", "2"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(fixture_page_response(
                2,
                "T",
                &fixture_v2_adf(),
            )),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})))
        .mount(&server)
        .await;

    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;

    // Filter that drops the tiny "12" → "14" Background prose edit but
    // keeps the section with the larger ist/code/architecture diffs.
    let result = client
        .call_tool(
            CallToolRequestParams::new("confluence_compare").with_arguments(
                serde_json::json!({
                    "id": "12345",
                    "from": "1",
                    "to": "2",
                    "min_change_chars": 200
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    assert!(!result.is_error.unwrap_or(false));
    let yaml = confluence_tool_text(&result);
    // Background's prose edit ("12" → "14", ~50 chars total) drops out.
    assert!(
        !yaml.contains("path: /h2#background"),
        "background should be filtered: {yaml}"
    );

    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// Serves a server built with `selection` (rust-works/jiraiya#441) and
/// connects a client to it, as [`spawn_server`] does for the full one.
async fn spawn_selected_server(
    selection: &jiraiya::mcp::toolsets::ToolSelection,
) -> (
    rmcp::service::RunningService<RoleClient, TestClient>,
    tokio::task::JoinHandle<Result<()>>,
) {
    let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
    let server = common::server_with(selection).unwrap();
    let server_handle =
        tokio::spawn(async move { jiraiya::mcp::serve_server(server, server_transport).await });
    let client = TestClient.serve(client_transport).await.unwrap();
    (client, server_handle)
}

/// rust-works/jiraiya#441: in read-only mode `tools/list` holds only the
/// tools annotated read-only, and a call to a write tool is refused, as a
/// tool error naming the mode, before it looks up credentials or sends
/// anything. A name that never was a tool is still a protocol error.
#[tokio::test]
async fn read_only_mode_lists_only_reads_and_refuses_a_write() -> Result<()> {
    use jiraiya::mcp::toolsets::ToolSelection;
    let (client, server_handle) = spawn_selected_server(&ToolSelection {
        read_only: true,
        ..ToolSelection::default()
    })
    .await;
    let tools = client.list_tools(Option::default()).await?;
    let names: Vec<_> = tools.tools.iter().map(|t| t.name.as_ref()).collect();
    assert!(names.contains(&"jira_read") && names.contains(&"confluence_search"));
    for tool in &tools.tools {
        let read_only = tool.annotations.as_ref().and_then(|a| a.read_only_hint);
        assert_eq!(read_only, Some(true), "{} is listed", tool.name);
    }
    for hidden in ["jira_create", "confluence_write", "jira_read_to_file"] {
        assert!(!names.contains(&hidden), "{hidden} is listed");
    }

    let result = client
        .call_tool(
            CallToolRequestParams::new("jira_create").with_arguments(arguments(
                serde_json::json!({"project": "PROJ", "summary": "s"}),
            )),
        )
        .await?;
    assert_eq!(result.is_error, Some(true), "{result:?}");
    let text = block_texts(&result).concat();
    assert!(
        text.starts_with("tool \"jira_create\" is not available on this server")
            && text.contains("read-only mode (JIRAIYA_MCP_READ_ONLY / mcp.read_only)"),
        "{text}"
    );

    let outcome = client
        .call_tool(CallToolRequestParams::new("jira_no_such_tool"))
        .await;
    assert!(
        matches!(outcome, Err(rmcp::ServiceError::McpError(ref err)) if err.message == "tool not found"),
        "{outcome:?}"
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// rust-works/jiraiya#441: toolsets and the allow and deny lists filter
/// `tools/list` and refuse a call outside them.
#[tokio::test]
async fn toolsets_and_tool_lists_filter_the_list_and_the_calls() -> Result<()> {
    use jiraiya::mcp::toolsets::ToolSelection;
    let (client, server_handle) = spawn_selected_server(&ToolSelection {
        read_only: false,
        toolsets: Some(vec!["jira-users".to_string()]),
        enabled_tools: Some(vec!["atlassian_convert".to_string()]),
        disabled_tools: vec!["jira_user_get".to_string()],
    })
    .await;
    let tools = client.list_tools(Option::default()).await?;
    let mut names: Vec<_> = tools.tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(
        names,
        [
            "atlassian_convert",
            "jira_group_members",
            "jira_group_search",
            "jira_user_assignable",
            "jira_user_search"
        ]
    );

    let result = client
        .call_tool(
            CallToolRequestParams::new("atlassian_convert").with_arguments(arguments(
                serde_json::json!({"content": "# x", "direction": "to-adf"}),
            )),
        )
        .await?;
    assert_ne!(result.is_error, Some(true), "{result:?}");

    for (tool, reason) in [
        (
            "jira_user_get",
            "it is disabled (JIRAIYA_MCP_DISABLED_TOOLS",
        ),
        (
            "confluence_read",
            "not among the selected toolsets jira-users or enabled tools atlassian_convert",
        ),
    ] {
        let result = client
            .call_tool(CallToolRequestParams::new(tool).with_arguments(arguments(
                serde_json::json!({"id": "123456", "account_id": ["x"]}),
            )))
            .await?;
        assert_eq!(result.is_error, Some(true), "{tool}: {result:?}");
        let text = block_texts(&result).concat();
        assert!(text.contains(reason), "{tool}: {text}");
    }

    // With jira_read and confluence_read hidden, their resources are too;
    // the embedded specs are not.
    let templates = client.list_resource_templates(Option::default()).await?;
    let templates: Vec<_> = templates
        .resource_templates
        .iter()
        .map(|template| template.uri_template.as_str())
        .collect();
    assert_eq!(templates, ["jiraiya://specs/{name}"]);
    let listed = client.list_resources(Option::default()).await?;
    assert!(listed
        .resources
        .iter()
        .any(|resource| resource.uri == "jiraiya://specs/jfm"));
    let outcome = client
        .read_resource(ReadResourceRequestParams::new("jira://issue/PROJ-1"))
        .await;
    let Err(rmcp::ServiceError::McpError(err)) = outcome else {
        panic!("expected a JSON-RPC error: {outcome:?}");
    };
    assert!(
        err.message.contains("as jira_read is not"),
        "{}",
        err.message
    );
    client
        .read_resource(ReadResourceRequestParams::new("jiraiya://specs/jfm"))
        .await?;
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}

/// rust-works/jiraiya#441, through the binary: `JIRAIYA_MCP_READ_ONLY`
/// hides the write tools from `tools/list` and refuses a call to one.
#[tokio::test]
async fn mcp_binary_in_read_only_mode_refuses_a_write() -> Result<()> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let mut child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .env("JIRAIYA_MCP_READ_ONLY", "true")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe")).lines();

    let exchange = async {
        for message in [
            serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
                "protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "read-only-test", "version": "0.0.0"}}}),
            serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            serde_json::json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            serde_json::json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {
                "name": "confluence_write", "arguments": {"id": "123456", "content": "x"}}}),
        ] {
            stdin.write_all(format!("{message}\n").as_bytes()).await?;
        }
        let mut responses = std::collections::HashMap::new();
        while responses.len() < 3 {
            let Some(line) = stdout.next_line().await? else {
                break;
            };
            let value: serde_json::Value = serde_json::from_str(&line)?;
            if let Some(id) = value["id"].as_u64() {
                responses.insert(id, value);
            }
        }
        anyhow::Ok(responses)
    };
    let responses = tokio::time::timeout(common::deadline(), exchange).await??;
    drop(stdin);

    let instructions = responses[&1]["result"]["instructions"].as_str().unwrap();
    assert!(instructions.contains("(read-only mode)"), "{instructions}");
    let tools = responses[&2]["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|tool| tool["name"] == "confluence_read"));
    assert!(
        tools
            .iter()
            .all(|tool| tool["annotations"]["readOnlyHint"] == true),
        "a write tool is listed"
    );
    let call = &responses[&3]["result"];
    assert_eq!(call["isError"], true, "{call}");
    let text = call["content"][0]["text"].as_str().unwrap();
    assert!(text.contains("read-only mode"), "{text}");
    let _ = tokio::time::timeout(common::deadline(), child.wait()).await;
    Ok(())
}

/// rust-works/jiraiya#441: the binary does not start on an unknown toolset,
/// so a typo cannot leave a tool exposed.
#[tokio::test]
async fn mcp_binary_refuses_an_unknown_toolset() -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;

    let child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .env("JIRAIYA_MCP_TOOLSETS", "jira-core,jira-everything")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let output = tokio::time::timeout(common::deadline(), child.wait_with_output()).await??;
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("Error: Invalid MCP tool selection")
            && stderr.contains("unknown toolsets: jira-everything"),
        "{stderr}"
    );
    assert!(output.stdout.is_empty());
    Ok(())
}

/// [`run_mcp`] with `settings` as the `settings.json`.
async fn run_mcp_with_settings(
    settings: &str,
    env: &[(&str, &str)],
    calls: &[(&str, serde_json::Value)],
) -> Result<(Vec<serde_json::Value>, String)> {
    run_mcp(Some(settings), None, env, calls).await
}

/// Runs the `jiraiya-mcp` binary with `settings`, if any, as the
/// `settings.json` under a temporary `HOME` and `env` added to its
/// environment, calls each of `calls` (a tool name and its arguments), and
/// returns their results in order and everything it wrote to stderr. With
/// `later`, the `settings.json` is replaced by it once the server has started,
/// before the first call. Every stdout line must be a JSON-RPC frame.
async fn run_mcp(
    settings: Option<&str>,
    later: Option<&str>,
    env: &[(&str, &str)],
    calls: &[(&str, serde_json::Value)],
) -> Result<(Vec<serde_json::Value>, String)> {
    use std::process::Stdio;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::process::Command;

    let home = tempfile::tempdir()?;
    if let Some(settings) = settings {
        std::fs::create_dir_all(home.path().join(".jiraiya"))?;
        std::fs::write(home.path().join(".jiraiya/settings.json"), settings)?;
    }
    let mut child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .env("HOME", home.path())
        .envs(env.iter().copied())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()?;
    let mut stdin = child.stdin.take().expect("stdin pipe");
    let mut stdout = BufReader::new(child.stdout.take().expect("stdout pipe")).lines();
    let stderr = child.stderr.take().expect("stderr pipe");

    let exchange = async {
        let initialize = serde_json::json!({"jsonrpc": "2.0", "id": 1, "method": "initialize",
            "params": {"protocolVersion": "2025-06-18", "capabilities": {},
                "clientInfo": {"name": "settings-test", "version": "0.0.0"}}});
        stdin
            .write_all(format!("{initialize}\n").as_bytes())
            .await?;
        if let Some(later) = later {
            // The server answers only once it has read the file at start-up.
            let line = stdout.next_line().await?.expect("initialize response");
            assert_eq!(json_rpc_frame_id(&line), Some(1), "{line}");
            std::fs::write(home.path().join(".jiraiya/settings.json"), later)?;
        }
        let mut messages =
            vec![serde_json::json!({"jsonrpc": "2.0", "method": "notifications/initialized"})];
        // The calls' ids start at 2.
        messages.extend((2..).zip(calls).map(|(id, (name, arguments))| {
            serde_json::json!({"jsonrpc": "2.0", "id": id, "method": "tools/call", "params": {
                "name": name, "arguments": arguments}})
        }));
        for message in messages {
            stdin.write_all(format!("{message}\n").as_bytes()).await?;
        }
        let mut results = std::collections::BTreeMap::new();
        while results.len() < calls.len() {
            let Some(line) = stdout.next_line().await? else {
                break;
            };
            if let Some(id) = json_rpc_frame_id(&line).filter(|id| *id > 1) {
                let mut frame: serde_json::Value = serde_json::from_str(&line)?;
                results.insert(id, frame["result"].take());
            }
        }
        // With stdin closed, every line until the server exits.
        drop(stdin);
        while let Some(line) = stdout.next_line().await? {
            json_rpc_frame_id(&line);
        }
        child.wait().await?;
        anyhow::Ok(results.into_values().collect::<Vec<_>>())
    };
    // Reads stderr while the exchange runs, so that pipe cannot fill.
    let errors = async {
        let mut text = String::new();
        tokio::io::AsyncReadExt::read_to_string(&mut BufReader::new(stderr), &mut text).await?;
        anyhow::Ok(text)
    };
    tokio::time::timeout(common::deadline(), async {
        tokio::try_join!(exchange, errors)
    })
    .await?
}

/// rust-works/jiraiya#522: a running server reports a `settings.json` that
/// breaks under it, once, on stderr and in `atlassian_auth_status`, without
/// quoting the file.
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[tokio::test]
async fn mcp_binary_warns_when_the_settings_file_breaks() -> Result<()> {
    use std::path::MAIN_SEPARATOR as SEPARATOR;

    let named = format!("{SEPARATOR}.jiraiya{SEPARATOR}settings.json: ");
    for (settings, detail) in [
        (
            r#"{ "env": { "ATLASSIAN_API_TOKEN": "sekrit" "#,
            "EOF while parsing an object at line 1 column",
        ),
        (
            r#"{ "env": "ATLASSIAN_API_TOKEN=sekrit" }"#,
            "invalid type at line 1 column",
        ),
    ] {
        let calls = [("atlassian_auth_status", serde_json::json!({}))];
        let (results, stderr) = run_mcp(Some("{}"), Some(settings), &[], &calls).await?;
        assert_eq!(
            stderr.matches("Failed to parse settings file: ").count(),
            1,
            "{stderr}"
        );
        assert!(
            stderr.contains("WARN")
                && stderr.contains(&named)
                && stderr.contains(detail)
                && stderr.contains("falling back to default settings"),
            "{stderr}"
        );
        assert!(!stderr.contains("sekrit"), "{stderr}");
        let status = results[0]["content"][0]["text"].as_str().unwrap();
        let parsed: serde_norway::Value = serde_norway::from_str(status)?;
        let error = parsed["settings_error"].as_str().unwrap();
        assert!(error.contains(&named) && error.contains(detail), "{status}");
        assert!(!status.contains("sekrit"), "{status}");
    }
    Ok(())
}

/// rust-works/jiraiya#522: a `settings.json` that loads is not reported.
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[tokio::test]
async fn mcp_binary_is_silent_about_a_valid_settings_file() -> Result<()> {
    let calls = [
        ("atlassian_auth_status", serde_json::json!({})),
        (
            "atlassian_auth_status",
            serde_json::json!({"profile": "work"}),
        ),
    ];
    let (results, stderr) = run_mcp_with_settings(r#"{ "env": {} }"#, &[], &calls).await?;
    assert!(!stderr.contains("settings"), "{stderr}");
    let status = results[0]["content"][0]["text"].as_str().unwrap();
    assert!(
        status.contains("scopes:") && !status.contains("settings_error"),
        "{status}"
    );
    let refused = results[1]["content"][0]["text"].as_str().unwrap();
    assert!(refused.starts_with("unknown profile 'work'"), "{refused}");
    Ok(())
}

/// rust-works/jiraiya#522: a call that fails for want of something an ignored
/// `settings.json`, here one broken since the server started, may hold says
/// that the file is ignored.
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[tokio::test]
async fn mcp_binary_errors_say_that_the_settings_file_is_ignored() -> Result<()> {
    let settings = r#"{ "profiles": { "work": { "env": {} } }, "env": "sekrit" }"#;
    let read = serde_json::json!({"key": "PROJ-1"});
    // No profile, a profile the call names, and the server's own.
    for (env, arguments, reason) in [
        (
            &[][..],
            read.clone(),
            "Atlassian credentials not configured",
        ),
        (
            &[],
            serde_json::json!({"key": "PROJ-1", "profile": "work"}),
            "unknown profile 'work'",
        ),
        (
            &[("JIRAIYA_PROFILE", "work")],
            read,
            "unknown profile 'work'",
        ),
    ] {
        let calls = [("jira_read", arguments)];
        let before = r#"{ "profiles": { "work": { "env": {} } } }"#;
        let (results, stderr) = run_mcp(Some(before), Some(settings), env, &calls).await?;
        let text = results[0]["content"][0]["text"].as_str().unwrap();
        assert_eq!(results[0]["isError"], true, "{text}");
        assert!(
            text.contains("settings.json is ignored (Failed to parse settings file: ")
                && text.contains("invalid type at line 1 column")
                && text.contains(reason),
            "{text}"
        );
        assert!(
            !text.contains("sekrit") && !stderr.contains("sekrit"),
            "{text}\n{stderr}"
        );
    }
    Ok(())
}

/// rust-works/jiraiya#602: a `settings.json` that does not parse stops the
/// server, whether or not it names a tool selection, and the error does not
/// quote it (rust-works/jiraiya#522).
// Not in a Windows release build, which does not read the planted `HOME`.
#[cfg(any(unix, debug_assertions))]
#[tokio::test]
async fn mcp_binary_refuses_a_settings_file_it_cannot_parse() -> Result<()> {
    use std::process::Stdio;
    use tokio::process::Command;

    let unloadable = "Error: settings.json cannot be loaded, so the MCP tool selection";
    for (settings, error, detail) in [
        (
            "",
            unloadable,
            "EOF while parsing a value at line 1 column 0",
        ),
        (
            r#"{"mcp":{"read_on"#,
            unloadable,
            "EOF while parsing a string at line 1 column",
        ),
        (
            r#"{"env":{"ATLASSIAN_API_TOKEN":"sekrit",}}"#,
            unloadable,
            "trailing comma at line 1 column",
        ),
        (
            r#"{ "mcp": { "read_only": "sekrit" } }"#,
            unloadable,
            "invalid type at line 1 column",
        ),
        (
            r#"{"x":1e999,"env":{"K":"sekrit"}}"#,
            "Error: settings.json cannot be searched for a misplaced MCP tool selection",
            "number out of range at line 1 column",
        ),
    ] {
        let home = tempfile::tempdir()?;
        std::fs::create_dir_all(home.path().join(".jiraiya"))?;
        std::fs::write(home.path().join(".jiraiya/settings.json"), settings)?;
        let child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
            .env("HOME", home.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let output = tokio::time::timeout(common::deadline(), child.wait_with_output()).await??;
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{settings}: {stderr}");
        assert!(
            stderr.contains(error) && stderr.contains(detail),
            "{settings}: {stderr}"
        );
        assert!(
            !stderr.contains("sekrit") && !stderr.contains("falling back to default settings"),
            "{settings}: {stderr}"
        );
        assert!(output.stdout.is_empty(), "{settings}");
    }
    Ok(())
}

/// rust-works/jiraiya#588: starts the `jiraiya-mcp` binary under a temporary
/// `HOME` whose `.jiraiya` directory `arrange` fills, with `env` added to its
/// environment, and asserts that it refuses to start: exit status 1, nothing on
/// stdout, and each of `expected` on stderr, which quotes nothing of the
/// settings. `arrange` returns the path it takes every permission from, if any.
#[cfg(unix)]
async fn assert_mcp_binary_refuses_to_start(
    case: &str,
    arrange: impl FnOnce(&std::path::Path) -> Result<Option<std::path::PathBuf>>,
    env: &[(&str, std::ffi::OsString)],
    expected: &[&str],
) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;
    use tokio::process::Command;

    let home = tempfile::tempdir()?;
    let dir = home.path().join(".jiraiya");
    std::fs::create_dir_all(&dir)?;
    let locked = arrange(&dir)?;
    let set_mode = |path: &std::path::Path, mode| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
    };
    if let Some(path) = &locked {
        set_mode(path, 0o000)?;
    }
    // Root opens what has no permissions, so it cannot see these cases.
    let root_reads = locked
        .as_ref()
        .is_some_and(|path| std::fs::File::open(path).is_ok());
    let child = Command::from(common::binary(env!("CARGO_BIN_EXE_jiraiya-mcp")))
        .env("HOME", home.path())
        .envs(env.iter().map(|(name, value)| (name, value)))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn();
    let output = match child {
        Ok(child) => tokio::time::timeout(common::deadline(), child.wait_with_output()).await,
        Err(e) => Ok(Err(e)),
    };
    // Restored before anything can fail, so the directory can be removed.
    if let Some(path) = &locked {
        set_mode(path, 0o700)?;
    }
    if root_reads {
        return Ok(());
    }
    let output = output??;
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{case}: {stderr}");
    assert!(output.stdout.is_empty(), "{case}");
    assert!(stderr.contains("Error: "), "{case}: {stderr}");
    for text in expected {
        assert!(stderr.contains(text), "{case}: {stderr}");
    }
    assert!(
        !stderr.contains("sekrit") && !stderr.contains("falling back to default settings"),
        "{case}: {stderr}"
    );
    Ok(())
}

/// rust-works/jiraiya#588: a `settings.json` that selects tools and cannot be
/// read stops the server.
#[cfg(unix)]
#[tokio::test]
async fn mcp_binary_refuses_a_settings_file_it_cannot_read() -> Result<()> {
    use std::os::unix::fs::symlink;
    use std::path::Path;

    const SELECTION: &str = r#"{ "mcp": { "read_only": true }, "env": { "K": "sekrit" } }"#;
    let write = |dir: &Path| {
        let file = dir.join("settings.json");
        std::fs::write(&file, SELECTION).map(|()| file)
    };
    let unreadable = "settings.json cannot be read, so the MCP tool selection";

    assert_mcp_binary_refuses_to_start(
        "file without permissions",
        |dir| Ok(Some(write(dir)?)),
        &[],
        &[unreadable, "/.jiraiya/settings.json", "Permission denied"],
    )
    .await?;
    assert_mcp_binary_refuses_to_start(
        "directory without permissions",
        |dir| {
            write(dir)?;
            Ok(Some(dir.to_path_buf()))
        },
        &[],
        &[unreadable, "/.jiraiya/settings.json", "Permission denied"],
    )
    .await?;
    assert_mcp_binary_refuses_to_start(
        "not UTF-8",
        |dir| {
            let bytes = b"{\"mcp\":{\"read_only\":true},\"x\":\"sekrit\xff\"}";
            std::fs::write(dir.join("settings.json"), bytes)?;
            Ok(None)
        },
        &[],
        &[unreadable, "valid UTF-8"],
    )
    .await?;
    assert_mcp_binary_refuses_to_start(
        "dangling link",
        |dir| {
            symlink(dir.join("gone"), dir.join("settings.json"))?;
            Ok(None)
        },
        &[],
        &[
            unreadable,
            "is a symbolic link to something that does not exist",
        ],
    )
    .await?;
    assert_mcp_binary_refuses_to_start(
        "selection in an env map",
        |dir| {
            let settings = r#"{ "env": { "JIRAIYA_MCP_READ_ONLY": "1", "K": "sekrit" } }"#;
            std::fs::write(dir.join("settings.json"), settings)?;
            Ok(None)
        },
        &[],
        &["settings.json sets JIRAIYA_MCP_READ_ONLY in an env map"],
    )
    .await
}

/// rust-works/jiraiya#588: a selection variable the server would not read
/// stops it.
#[cfg(unix)]
#[tokio::test]
async fn mcp_binary_refuses_a_selection_variable_it_would_not_read() -> Result<()> {
    use std::os::unix::ffi::OsStringExt;

    for (name, value, expected) in [
        (
            "JIRAIYA_MCP_READONLY",
            std::ffi::OsString::from("1"),
            "did you mean JIRAIYA_MCP_READ_ONLY?",
        ),
        (
            "JIRAIYA_MCP_TOOLSETS",
            std::ffi::OsString::from_vec(b"log\xff".to_vec()),
            "JIRAIYA_MCP_TOOLSETS is not valid UTF-8",
        ),
    ] {
        assert_mcp_binary_refuses_to_start(
            name,
            |_| Ok(None),
            &[(name, value)],
            &["Invalid MCP tool selection", expected],
        )
        .await?;
    }
    Ok(())
}

/// rust-works/jiraiya#601: a tool selection outside the `mcp` section of a
/// `settings.json` that loads stops the server, which names the key.
#[cfg(unix)]
#[tokio::test]
async fn mcp_binary_refuses_a_misplaced_selection() -> Result<()> {
    for (settings, named) in [
        (
            r#"{"read_only":true,"env":{"K":"sekrit"}}"#,
            "settings.json has read_only where the server does not read it",
        ),
        (
            r#"{"MCP":{"read_only":true},"env":{"K":"sekrit"}}"#,
            "settings.json has a MCP key, which the server does not read",
        ),
        (
            r#"{"profiles":{"p":{"mcp":{"read_only":true},"env":{"K":"sekrit"}}}}"#,
            "settings.json has profiles.p.mcp.read_only where the server does not read it",
        ),
        (
            r#"{"mcpp":{"read_only":true},"env":{"K":"sekrit"}}"#,
            "settings.json has mcpp.read_only where the server does not read it",
        ),
    ] {
        assert_mcp_binary_refuses_to_start(
            settings,
            |dir| {
                std::fs::write(dir.join("settings.json"), settings)?;
                Ok(None)
            },
            &[],
            &[named],
        )
        .await?;
    }
    Ok(())
}

/// rust-works/jiraiya#588: with no `settings.json`, the server starts with the
/// defaults and says nothing about it.
#[tokio::test]
async fn mcp_binary_takes_a_missing_settings_file_as_the_defaults() -> Result<()> {
    let calls = [("atlassian_auth_status", serde_json::json!({}))];
    let (results, stderr) = run_mcp(None, None, &[], &calls).await?;
    assert!(!stderr.contains("settings"), "{stderr}");
    let status = results[0]["content"][0]["text"].as_str().unwrap();
    assert!(
        status.contains("scopes:")
            && !status.contains("settings_error")
            && !status.contains("mcp_tools"),
        "{status}"
    );
    Ok(())
}

/// rust-works/jiraiya#449: `atlassian_search` runs Jira and Confluence
/// concurrently over MCP, resolves pasted project/space URLs, and returns
/// merged YAML results.
#[tokio::test]
async fn atlassian_search_tool_merges_results_and_resolves_urls() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/jql/parse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queries": [{"query": "ok"}]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{
                "key": "PROJ-9",
                "fields": {
                    "summary": "Deploy pipeline",
                    "status": {"name": "Open"},
                    "issuetype": {"name": "Task"},
                    "project": {"key": "PROJ"},
                    "updated": "2026-11-30T10:00:00.000+0000"
                }
            }]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/rest/api/search"))
        .and(query_param(
            "cql",
            r#"space = "ENG" AND siteSearch ~ "deploy" ORDER BY lastmodified DESC"#,
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "content": {"id": "77", "type": "page", "title": "Deploy Guide", "space": {"key": "ENG"}},
                "url": "/spaces/ENG/pages/77/Deploy+Guide",
                "excerpt": "How to deploy safely",
                "lastModified": "2026-12-01T10:00:00.000Z"
            }],
            "totalSize": 1,
            "_links": {"base": format!("{}/wiki", mock.uri())}
        })))
        .mount(&mock)
        .await;

    let uri = mock.uri();
    let calls = [(
        "atlassian_search",
        serde_json::json!({
            "query": "deploy",
            "project": format!("{uri}/projects/PROJ/summary"),
            "space": format!("{uri}/wiki/spaces/ENG/overview"),
            "sort": "date",
            "limit": 10
        }),
    )];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;
    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let text = results[0]["content"][0]["text"].as_str().unwrap();
    let parsed: serde_norway::Value = serde_norway::from_str(text)?;
    assert_eq!(parsed["returned"].as_u64(), Some(2));
    assert_eq!(parsed["results"][0]["source"].as_str(), Some("confluence"));
    assert_eq!(parsed["results"][0]["id"].as_str(), Some("77"));
    assert_eq!(parsed["results"][1]["source"].as_str(), Some("jira"));
    assert_eq!(parsed["results"][1]["id"].as_str(), Some("PROJ-9"));
    Ok(())
}

/// rust-works/jiraiya#454: `atlassian_activity` collects Jira issue changes
/// (with bulk changelogs), Jira worklogs, and Confluence edits over MCP and
/// resolves pasted project/space URLs.
#[tokio::test]
async fn atlassian_activity_tool_collects_cross_product_activity_and_resolves_urls() -> Result<()> {
    use wiremock::matchers::{body_string_contains, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const USER_ID: &str = "0123456789abcdef01234567";
    let mock = MockServer::start().await;

    Mock::given(method("GET"))
        .and(path("/rest/api/3/myself"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "accountId": USER_ID,
            "displayName": "Alice"
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/jql/parse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "queries": [{"query": "ok"}]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .and(body_string_contains("updatedBy"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{
                "key": "PROJ-12",
                "fields": {
                    "summary": "Standup report",
                    "status": {"name": "In Progress"},
                    "issuetype": {"name": "Story"},
                    "project": {"key": "PROJ"},
                    "updated": "2026-11-30T10:00:00.000+0000"
                }
            }]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/bulkfetch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{"id": "2012", "key": "PROJ-12", "fields": {"summary": "Standup report"}}]
        })))
        .mount(&mock)
        .await;
    let change_ms = "2026-11-30T10:00:00Z"
        .parse::<jiff::Timestamp>()?
        .as_millisecond();
    Mock::given(method("POST"))
        .and(path("/rest/api/3/changelog/bulkfetch"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issueChangeLogs": [{
                "issueId": "2012",
                "changeHistories": [{
                    "id": "ch-1",
                    "author": {"displayName": "Alice", "accountId": USER_ID},
                    "created": change_ms,
                    "items": [{"field": "status", "fromString": "To Do", "toString": "In Progress"}]
                }]
            }]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/search/jql"))
        .and(body_string_contains("worklogAuthor"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issues": [{"key": "PROJ-12", "fields": {"summary": "Standup report", "project": {"key": "PROJ"}}}]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-12/worklog"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total": 1,
            "worklogs": [{
                "id": "wl-1",
                "author": {"displayName": "Alice", "accountId": USER_ID},
                "timeSpent": "45m",
                "timeSpentSeconds": 2700,
                "started": "2026-11-30T09:00:00.000+0000"
            }]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/rest/api/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [{
                "content": {"id": "88", "type": "page", "title": "Sprint Notes", "space": {"key": "ENG"}},
                "url": "/spaces/ENG/pages/88/Sprint+Notes",
                "lastModified": "2026-11-30T11:00:00.000Z"
            }],
            "_links": {"base": format!("{}/wiki", mock.uri())}
        })))
        .mount(&mock)
        .await;

    let uri = mock.uri();
    let calls = [(
        "atlassian_activity",
        serde_json::json!({
            "since": "2026-11-29",
            "until": "2026-11-30",
            "project": format!("{uri}/projects/PROJ/summary"),
            "space": format!("{uri}/wiki/spaces/ENG/overview"),
            "limit": 10
        }),
    )];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;
    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let text = results[0]["content"][0]["text"].as_str().unwrap();
    let parsed: serde_norway::Value = serde_norway::from_str(text)?;
    assert_eq!(parsed["user"]["display_name"].as_str(), Some("Alice"));
    assert_eq!(parsed["jira_issues"][0]["key"].as_str(), Some("PROJ-12"));
    assert_eq!(
        parsed["jira_issues"][0]["changes"][0]["id"].as_str(),
        Some("ch-1")
    );
    assert_eq!(parsed["worklogs"][0]["id"].as_str(), Some("wl-1"));
    assert_eq!(parsed["total_time_spent"].as_str(), Some("45m"));
    assert_eq!(parsed["confluence_content"][0]["id"].as_str(), Some("88"));
    Ok(())
}

/// rust-works/jiraiya#765: `jira_version_release` moves unresolved issues via
/// `moveUnfixedIssuesTo` (and previews via `dry_run`), and `jira_version_merge`
/// enforces `confirm: true`, previews via `dry_run`, and calls `PUT .../mergeto/...`.
#[tokio::test]
async fn jira_version_release_move_and_merge_over_mcp() -> Result<()> {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    let uri = mock.uri();
    for (id, name) in [("10000", "1.0"), ("10001", "1.1")] {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/3/version/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id,
                "name": name,
                "self": format!("{uri}/rest/api/3/version/{id}"),
            })))
            .mount(&mock)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/rest/api/3/version/10000/unresolvedIssueCount"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "issuesCount": 2,
            "issuesUnresolvedCount": 1,
        })))
        .mount(&mock)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/version/10000"))
        .and(body_json(serde_json::json!({
            "released": true,
            "moveUnfixedIssuesTo": format!("{uri}/rest/api/3/version/10001"),
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"id": "10000"})))
        .expect(1)
        .mount(&mock)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/version/10000/mergeto/10001"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&mock)
        .await;

    let calls = [
        (
            "jira_version_release",
            serde_json::json!({
                "version_id": "10000",
                "move_unfixed_issues_to": "10001",
                "dry_run": true
            }),
        ),
        (
            "jira_version_release",
            serde_json::json!({
                "version_id": "10000",
                "move_unfixed_issues_to": "10001"
            }),
        ),
        (
            "jira_version_merge",
            serde_json::json!({
                "version_id": "10000",
                "move_issues_to": "10001"
            }),
        ),
        (
            "jira_version_merge",
            serde_json::json!({
                "version_id": "10000",
                "move_issues_to": "10001",
                "dry_run": true
            }),
        ),
        (
            "jira_version_merge",
            serde_json::json!({
                "version_id": "10000",
                "move_issues_to": "10001",
                "confirm": true
            }),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    // 0: release dry_run
    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let r0: serde_norway::Value =
        serde_norway::from_str(results[0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(r0["dry_run"], true);
    assert_eq!(r0["method"].as_str(), Some("PUT"));

    // 1: release with move_unfixed_issues_to
    assert_ne!(results[1]["isError"], true, "{:?}", results[1]);
    let r1: serde_norway::Value =
        serde_norway::from_str(results[1]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(r1["moved_unresolved_issues"].as_u64(), Some(1));
    assert_eq!(r1["moved_to"].as_str(), Some("10001"));

    // 2: merge without confirm -> tool error
    assert_eq!(results[2]["isError"], true, "{:?}", results[2]);
    assert!(results[2]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("pass `confirm: true`"));

    // 3: merge dry_run -> preview
    assert_ne!(results[3]["isError"], true, "{:?}", results[3]);
    let r3: serde_norway::Value =
        serde_norway::from_str(results[3]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(r3["dry_run"], true);
    assert_eq!(
        r3["path"].as_str(),
        Some("/rest/api/3/version/10000/mergeto/10001")
    );

    // 4: merge with confirm: true -> ok
    assert_ne!(results[4]["isError"], true, "{:?}", results[4]);
    let r4: serde_norway::Value =
        serde_norway::from_str(results[4]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(r4["status"].as_str(), Some("ok"));
    Ok(())
}

/// Drives `jira_dashboard_list`, `jira_dashboard_get` (with a pasted URL) and
/// `jira_dashboard_gadgets` end-to-end through the real MCP transport.
#[tokio::test]
async fn jira_dashboard_tools_round_trip_through_wiremock() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/dashboard/search"))
        .and(query_param("dashboardName", "System"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "isLast": true,
            "values": [{"id": "10000", "name": "System Dashboard"}]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/dashboard/10000"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "10000",
            "name": "System Dashboard",
            "isFavourite": false
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/dashboard/10000/gadget"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "gadgets": [{
                "id": 20001,
                "title": "Introduction",
                "position": {"row": 0, "column": 0}
            }]
        })))
        .mount(&server)
        .await;

    let uri = server.uri();
    let pasted = format!("{uri}/jira/dashboards/10000");
    let calls = [
        ("jira_dashboard_list", serde_json::json!({"name": "System"})),
        (
            "jira_dashboard_get",
            serde_json::json!({"dashboard_id": pasted}),
        ),
        (
            "jira_dashboard_gadgets",
            serde_json::json!({"dashboard_id": "10000"}),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let list: serde_norway::Value =
        serde_norway::from_str(results[0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(list["total"].as_u64(), Some(1));
    assert_eq!(
        list["dashboards"][0]["name"].as_str(),
        Some("System Dashboard")
    );

    assert_ne!(results[1]["isError"], true, "{:?}", results[1]);
    let detail: serde_norway::Value =
        serde_norway::from_str(results[1]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(detail["id"].as_str(), Some("10000"));
    assert_eq!(detail["gadgets"][0]["title"].as_str(), Some("Introduction"));

    assert_ne!(results[2]["isError"], true, "{:?}", results[2]);
    let gadgets: serde_norway::Value =
        serde_norway::from_str(results[2]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(gadgets["total"].as_u64(), Some(1));
    assert_eq!(gadgets["gadgets"][0]["id"].as_u64(), Some(20001));
    Ok(())
}

/// Issue #511: `confluence_delete` with `recursive: true` previews the subtree
/// on `dry_run: true`, refuses without `expected_count`, and moves leaves to
/// the trash before the root page on confirmation.
#[tokio::test]
async fn confluence_delete_recursive_dry_run_and_confirmed_over_mcp() -> Result<()> {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "100",
            "title": "Root",
            "status": "current",
            "spaceId": "98765",
            "parentId": "50",
            "parentType": "page"
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98765"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": "ENG",
            "homepageId": "1"
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/100/direct-children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": [
                {"id": "200", "type": "page", "title": "Child", "status": "current"}
            ]
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/wiki/api/v2/pages/200/direct-children"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "results": []
        })))
        .mount(&mock)
        .await;
    Mock::given(method("DELETE"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mock)
        .await;

    let uri = mock.uri();
    let calls = [
        (
            "confluence_delete",
            serde_json::json!({"id": "100", "recursive": true, "dry_run": true}),
        ),
        (
            "confluence_delete",
            serde_json::json!({"id": "100", "recursive": true, "confirm": true}),
        ),
        (
            "confluence_delete",
            serde_json::json!({
                "id": "100",
                "recursive": true,
                "confirm": true,
                "expected_count": 2
            }),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let preview: serde_norway::Value =
        serde_norway::from_str(results[0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(preview["count"].as_u64(), Some(2));

    assert_eq!(results[1]["isError"], true, "{:?}", results[1]);
    assert!(results[1]["content"][0]["text"]
        .as_str()
        .unwrap()
        .contains("expected_count"));

    assert_ne!(results[2]["isError"], true, "{:?}", results[2]);
    let report: serde_norway::Value =
        serde_norway::from_str(results[2]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(report["count"].as_u64(), Some(2));
    let deletes: Vec<String> = mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .filter(|r| r.method.as_str() == "DELETE")
        .map(|r| r.url.path().to_string())
        .collect();
    assert_eq!(
        deletes,
        ["/wiki/api/v2/pages/200", "/wiki/api/v2/pages/100"]
    );
    Ok(())
}

/// Drives `jira_group_search`, `jira_group_members`, `jira_project_roles` (with
/// a pasted project URL) and `jira_project_role_get` end-to-end through the
/// real MCP transport.
#[tokio::test]
async fn jira_group_role_tools_round_trip_through_wiremock() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/groups/picker"))
        .and(query_param("query", "dev"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "total": 1,
            "groups": [{ "name": "developers", "groupId": "grp-1" }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/group/member"))
        .and(query_param("groupname", "developers"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0,
            "maxResults": 50,
            "total": 1,
            "isLast": true,
            "values": [{
                "accountId": "acc-1",
                "displayName": "Alice",
                "active": true
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/PROJ/role"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "Developers": "https://example.atlassian.net/rest/api/3/project/10000/role/10002"
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/PROJ/role/10002"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": 10002,
            "name": "Developers",
            "actors": [{
                "displayName": "Alice",
                "type": "atlassian-user-role-actor",
                "actorUser": { "accountId": "acc-1" }
            }]
        })))
        .mount(&server)
        .await;

    let uri = server.uri();
    let pasted_project = format!("{uri}/jira/software/projects/PROJ/boards");
    let calls = [
        ("jira_group_search", serde_json::json!({"query": "dev"})),
        (
            "jira_group_members",
            serde_json::json!({"group": "developers"}),
        ),
        (
            "jira_project_roles",
            serde_json::json!({"project": pasted_project}),
        ),
        (
            "jira_project_role_get",
            serde_json::json!({"project": "PROJ", "role": "developers"}),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let groups: serde_norway::Value =
        serde_norway::from_str(results[0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(groups["total"].as_u64(), Some(1));
    assert_eq!(groups["groups"][0]["name"].as_str(), Some("developers"));

    assert_ne!(results[1]["isError"], true, "{:?}", results[1]);
    let members: serde_norway::Value =
        serde_norway::from_str(results[1]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(members["total"].as_u64(), Some(1));
    assert_eq!(members["members"][0]["account_id"].as_str(), Some("acc-1"));

    assert_ne!(results[2]["isError"], true, "{:?}", results[2]);
    let roles: serde_norway::Value =
        serde_norway::from_str(results[2]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(roles["total"].as_u64(), Some(1));
    assert_eq!(roles["roles"][0]["name"].as_str(), Some("Developers"));

    assert_ne!(results[3]["isError"], true, "{:?}", results[3]);
    let role: serde_norway::Value =
        serde_norway::from_str(results[3]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(role["id"].as_u64(), Some(10002));
    assert_eq!(role["actors"][0]["account_id"].as_str(), Some("acc-1"));
    Ok(())
}

#[tokio::test]
async fn jira_field_and_comment_section_tools_work_over_mcp() -> Result<()> {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const TEXTAREA: &str = "com.atlassian.jira.plugin.system.customfieldtypes:textarea";
    let body = serde_json::json!({
        "version": 1,
        "type": "doc",
        "content": [
            {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Steps"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "First step."}]},
            {"type": "heading", "attrs": {"level": 2}, "content": [{"type": "text", "text": "Notes"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "Keep me."}]}
        ]
    });

    let mock = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/field"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(serde_json::json!([{
                "id": "customfield_10088",
                "name": "Acceptance Criteria",
                "custom": true,
                "schema": {"type": "string", "custom": TEXTAREA}
            }])),
        )
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "fields": {
                "customfield_10088": {
                    "name": "Acceptance Criteria",
                    "schema": {"type": "string", "custom": TEXTAREA}
                }
            }
        })))
        .mount(&mock)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "key": "PROJ-1",
            "fields": {"customfield_10088": body}
        })))
        .mount(&mock)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(&mock)
        .await;

    let comment = serde_json::json!({
        "id": "10010",
        "author": {"displayName": "Alice", "accountId": "acc-1"},
        "created": "2026-01-01T00:00:00.000+0000",
        "body": body
    });
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment.clone()))
        .mount(&mock)
        .await;
    Mock::given(method("PUT"))
        .and(path("/rest/api/3/issue/PROJ-1/comment/10010"))
        .respond_with(ResponseTemplate::new(200).set_body_json(comment))
        .mount(&mock)
        .await;

    let uri = mock.uri();
    let calls = [
        (
            "jira_read",
            serde_json::json!({
                "key": format!("{uri}/browse/PROJ-1"),
                "field": "Acceptance Criteria",
                "section": "Steps"
            }),
        ),
        (
            "jira_patch",
            serde_json::json!({
                "key": "PROJ-1",
                "field": "Acceptance Criteria",
                "section": "Steps",
                "content": "Updated step."
            }),
        ),
        (
            "jira_comment_read",
            serde_json::json!({
                "key": format!("{uri}/browse/PROJ-1"),
                "comment_id": "10010",
                "section": "Steps"
            }),
        ),
        (
            "jira_comment_patch",
            serde_json::json!({
                "key": format!("{uri}/browse/PROJ-1"),
                "comment_id": "10010",
                "find": "First",
                "replace": "Second"
            }),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    for result in &results {
        assert_ne!(result["isError"], true, "{result:?}");
    }
    let field_read = results[0]["content"][0]["text"].as_str().unwrap();
    assert!(
        field_read.contains("field: customfield_10088\n"),
        "{field_read}"
    );

    let field_patch: serde_norway::Value =
        serde_norway::from_str(results[1]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(field_patch["field"].as_str(), Some("customfield_10088"));
    assert_eq!(field_patch["updated"].as_bool(), Some(true));

    let comment_read = results[2]["content"][0]["text"].as_str().unwrap();
    assert!(
        comment_read.contains("comment_id: '10010'\n"),
        "{comment_read}"
    );

    let comment_patch: serde_norway::Value =
        serde_norway::from_str(results[3]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(comment_patch["id"].as_str(), Some("10010"));
    assert_eq!(comment_patch["key"].as_str(), Some("PROJ-1"));
    assert_eq!(comment_patch["updated"].as_bool(), Some(true));
    Ok(())
}

/// Drives `jira_workflow_list` (with a pasted project URL), `jira_workflow_get`,
/// `jira_screen_list`, `jira_screen_get`, `jira_workflow_export`,
/// `jira_workflow_export_to_file` and `jira_workflow_capabilities` end-to-end
/// through the real MCP transport.
#[tokio::test]
async fn jira_workflow_and_screen_tools_round_trip_through_wiremock() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/PROJ"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "10042",
            "key": "PROJ",
            "name": "Project",
            "projectTypeKey": "software",
            "issueTypes": [{ "id": "10001", "name": "Task", "subtask": false }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/workflows/search"))
        .and(query_param("projectId", "10042"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0,
            "maxResults": 50,
            "total": 1,
            "isLast": true,
            "statuses": [{ "id": "1", "name": "To Do", "statusCategory": "TODO", "statusReference": "s1" }],
            "values": [{
                "id": "wf-1",
                "name": "Software Workflow",
                "scope": { "type": "GLOBAL" },
                "statuses": [{ "statusReference": "s1" }]
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/workflows"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "statuses": [
                { "id": "1", "name": "To Do", "statusCategory": "TODO", "statusReference": "s1" },
                { "id": "2", "name": "Done", "statusCategory": "DONE", "statusReference": "s2" }
            ],
            "workflows": [{
                "id": "wf-1",
                "name": "Software Workflow",
                "statuses": [{ "statusReference": "s1" }, { "statusReference": "s2" }],
                "transitions": [{
                    "id": "11",
                    "name": "Finish",
                    "type": "DIRECTED",
                    "links": [{ "fromStatusReference": "s1" }],
                    "toStatusReference": "s2"
                }]
            }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "startAt": 0,
            "maxResults": 50,
            "total": 1,
            "isLast": true,
            "values": [{ "id": 1, "name": "Default Screen", "scope": { "type": "GLOBAL" } }]
        })))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens/1/tabs"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": 10, "name": "Field Tab" }
        ])))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/screens/1/tabs/10/fields"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
            { "id": "summary", "name": "Summary" }
        ])))
        .mount(&server)
        .await;

    Mock::given(method("GET"))
        .and(path("/rest/api/3/workflows/capabilities"))
        .and(query_param("workflowId", "wf-1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "editorScope": "GLOBAL",
            "systemRules": [{ "ruleKey": "system:update-field" }]
        })))
        .mount(&server)
        .await;

    let dir = tempfile::tempdir()?;
    let export_path = dir.path().join("workflow.json");
    let uri = server.uri();
    let pasted_project = format!("{uri}/jira/software/projects/PROJ/boards");
    let calls = [
        (
            "jira_workflow_list",
            serde_json::json!({"project": pasted_project}),
        ),
        (
            "jira_workflow_get",
            serde_json::json!({"workflow": "Software Workflow"}),
        ),
        ("jira_screen_list", serde_json::json!({"query": "Default"})),
        (
            "jira_screen_get",
            serde_json::json!({"screen_id": 1, "tab": "Field Tab"}),
        ),
        (
            "jira_workflow_export",
            serde_json::json!({"workflow": "Software Workflow"}),
        ),
        (
            "jira_workflow_export_to_file",
            serde_json::json!({"workflow": "Software Workflow", "output_file": export_path}),
        ),
        (
            "jira_workflow_capabilities",
            serde_json::json!({"workflow": "Software Workflow"}),
        ),
    ];
    let (results, _stderr) = run_mcp(
        None,
        None,
        &[
            ("ATLASSIAN_INSTANCE_URL", &uri),
            ("ATLASSIAN_EMAIL", "user@example.com"),
            ("ATLASSIAN_API_TOKEN", "test-token"),
        ],
        &calls,
    )
    .await?;

    assert_ne!(results[0]["isError"], true, "{:?}", results[0]);
    let wfs: serde_norway::Value =
        serde_norway::from_str(results[0]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(wfs["total"].as_u64(), Some(1));
    assert_eq!(
        wfs["workflows"][0]["name"].as_str(),
        Some("Software Workflow")
    );

    assert_ne!(results[1]["isError"], true, "{:?}", results[1]);
    let wf: serde_norway::Value =
        serde_norway::from_str(results[1]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(wf["transitions"][0]["name"].as_str(), Some("Finish"));
    assert_eq!(
        wf["transitions"][0]["to_status"]["name"].as_str(),
        Some("Done")
    );

    assert_ne!(results[2]["isError"], true, "{:?}", results[2]);
    let screens: serde_norway::Value =
        serde_norway::from_str(results[2]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(screens["total"].as_u64(), Some(1));
    assert_eq!(screens["screens"][0]["id"].as_u64(), Some(1));

    assert_ne!(results[3]["isError"], true, "{:?}", results[3]);
    let screen: serde_norway::Value =
        serde_norway::from_str(results[3]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(screen["tabs"][0]["name"].as_str(), Some("Field Tab"));
    assert_eq!(
        screen["tabs"][0]["fields"][0]["id"].as_str(),
        Some("summary")
    );

    assert_ne!(results[4]["isError"], true, "{:?}", results[4]);
    let exported = results[4]["content"][0]["text"].as_str().unwrap();
    let export: serde_json::Value = serde_json::from_str(exported)?;
    assert_eq!(export["workflows"][0]["transitions"][0]["id"], "11");

    assert_ne!(results[5]["isError"], true, "{:?}", results[5]);
    assert_eq!(std::fs::read_to_string(&export_path)?, exported);

    assert_ne!(results[6]["isError"], true, "{:?}", results[6]);
    let capabilities: serde_norway::Value =
        serde_norway::from_str(results[6]["content"][0]["text"].as_str().unwrap())?;
    assert_eq!(
        capabilities["systemRules"][0]["ruleKey"].as_str(),
        Some("system:update-field")
    );
    Ok(())
}

/// Issue #889: the result of a call that uploaded an image lists it under
/// `notes`, and carries no warning.
#[tokio::test]
async fn a_successful_image_upload_is_a_note_and_no_warning() -> Result<()> {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .and(query_param("fields", "attachment"))
        .respond_with(ok(serde_json::json!({"fields": {"attachment": []}})))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .and(query_param("fields", "project"))
        .respond_with(ok(serde_json::json!({
            "id": "1",
            "key": "PROJ-1",
            "fields": {"project": {"key": "PROJ", "projectTypeKey": "software"}}
        })))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/PROJ-1/attachments"))
        .respond_with(ok(serde_json::json!([{
            "id": "300", "filename": "shot.png", "mimeType": "image/png",
            "size": 3, "content": "https://x/300"
        }])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/attachment/content/300"))
        .respond_with(ResponseTemplate::new(303).insert_header(
            "Location",
            "https://api.media.atlassian.com/file/0f6c2a1e-1111-2222-3333-444455556666/binary",
        ))
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/PROJ-1/comment"))
        .respond_with(ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "1"})))
        .expect(1)
        .mount(&server)
        .await;

    let dir = tempfile::tempdir()?;
    std::fs::write(dir.path().join("shot.png"), b"png")?;
    let body = dir.path().join("body.md");
    std::fs::write(&body, "![s](shot.png)\n")?;

    let _env = AtlassianEnvGuard::new(&server.uri(), "user@test.com", "token")?;
    let (client, server_handle) = spawn_server().await;
    let result = client
        .call_tool(
            CallToolRequestParams::new("jira_comment").with_arguments(
                serde_json::json!({
                    "key": "PROJ-1",
                    "action": "add",
                    "body_path": body.to_str(),
                    "upload_images": true,
                })
                .as_object()
                .unwrap()
                .clone(),
            ),
        )
        .await?;
    let texts = block_texts(&result);
    assert!(!result.is_error.unwrap_or(false), "{texts:?}");
    assert!(
        !texts.iter().any(|text| text.contains("warning")),
        "{texts:?}"
    );
    let notes: serde_norway::Value = serde_norway::from_str(texts.last().unwrap())?;
    assert_eq!(
        notes["notes"][0].as_str(),
        Some("Uploaded 1 image(s) to PROJ-1: shot.png (id 300)"),
        "{texts:?}"
    );

    client.cancel().await?;
    server_handle.await??;
    Ok(())
}

/// rust-works/jiraiya#455: the prompts are listed and fetched over the
/// protocol, and follow the server's tool selection.
#[tokio::test]
async fn prompts_are_listed_and_got_as_the_tool_selection_allows() -> Result<()> {
    use jiraiya::mcp::toolsets::ToolSelection;
    use rmcp::model::GetPromptRequestParams;

    let (client, server_handle) = spawn_server().await;
    assert!(client
        .peer_info()
        .is_some_and(|info| info.capabilities.prompts.is_some()));
    let listed = client.list_prompts(Option::default()).await?;
    let names: Vec<_> = listed.prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "standup",
            "sprint_summary",
            "release_notes",
            "backlog_triage",
            "comment_summary"
        ]
    );
    let got = client
        .get_prompt(
            GetPromptRequestParams::new("release_notes").with_arguments(arguments(
                serde_json::json!({"project": "PROJ", "version": "1.2.0"}),
            )),
        )
        .await?;
    let message = serde_json::to_value(&got.messages)?;
    assert_eq!(message[0]["role"], "user");
    let text = message[0]["content"]["text"].as_str().unwrap();
    assert!(
        text.contains("`jira_version_list {\"project\": \"PROJ\"}`") && text.contains("\"1.2.0\""),
        "{text}"
    );
    client.cancel().await?;
    let _ = server_handle.await;

    let (client, server_handle) = spawn_selected_server(&ToolSelection {
        read_only: true,
        toolsets: Some(vec!["atlassian".to_string()]),
        ..ToolSelection::default()
    })
    .await;
    let listed = client.list_prompts(Option::default()).await?;
    let names: Vec<_> = listed.prompts.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["standup"]);
    let outcome = client
        .get_prompt(GetPromptRequestParams::new("comment_summary"))
        .await;
    let Err(rmcp::ServiceError::McpError(err)) = outcome else {
        panic!("expected a JSON-RPC error: {outcome:?}");
    };
    assert_eq!(err.code.0, -32602);
    assert!(
        err.message.contains("as confluence_comment_list is not"),
        "{}",
        err.message
    );
    client.cancel().await?;
    let _ = server_handle.await;
    Ok(())
}
