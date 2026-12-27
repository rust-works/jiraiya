//! The `profile` and `instance` parameters every Jira and Confluence tool
//! takes (issue rust-works/jiraiya#176).
//!
//! They choose, for one call, the `settings.json` profile whose credentials
//! are used and the site requests go to, as `--profile` and `--instance` do
//! on the command line. Rather than a field on each tool's parameter struct,
//! they are handled once, in [`JiraiyaServer`](super::server::JiraiyaServer):
//!
//! - [`add_target_parameters`] adds them to the input schema of every tool
//!   [`takes_target`] names when the router is built, before the schemas are
//!   closed to unknown parameters (#153), so the advertised schema and the
//!   runtime check agree;
//! - [`take_target`] removes them from a call's arguments before the tool's
//!   own parameters are parsed;
//! - the server checks the selection with [`auth::check_call_target`] and runs
//!   the tool inside [`auth::with_call_target`], where
//!   [`auth::load_credentials`] honours it, so every handler's
//!   `create_client()` does without a change;
//! - [`target_block`] names the profile and site in the result.

use rmcp::model::JsonObject;
use serde::Serialize;
use serde_json::Value;

use crate::atlassian::auth::{self, CallTarget, CheckedCallTarget, InstanceOrigin};

/// The parameter that selects a `settings.json` profile.
pub const PROFILE_PARAM: &str = "profile";

/// The parameter that selects the instance URL.
pub const INSTANCE_PARAM: &str = "instance";

/// Tools outside the `jira_` and `confluence_` families that take `profile` and
/// `instance`: credential status, cross-product search and activity reports.
const EXTRA_TARGET_TOOLS: [&str; 3] = [
    "atlassian_auth_status",
    "atlassian_search",
    "atlassian_activity",
];

/// Whether `tool` takes `profile` and `instance`.
///
/// Every tool that talks to Jira or Confluence does, and so do
/// `atlassian_auth_status`, `atlassian_search` and `atlassian_activity`. Tools
/// that never contact a site (`atlassian_convert`, `log_search`) do not, so
/// they refuse them as unknown parameters.
#[must_use]
pub fn takes_target(tool: &str) -> bool {
    tool.starts_with("jira_")
        || tool.starts_with("confluence_")
        || EXTRA_TARGET_TOOLS.contains(&tool)
}

/// Adds the optional `profile` and `instance` string properties to a tool's
/// input schema. The descriptions are short and identical on every tool, as
/// each client receives them once per tool.
pub fn add_target_parameters(schema: &mut JsonObject) {
    let properties = schema
        .entry("properties")
        .or_insert_with(|| Value::Object(JsonObject::new()));
    let Value::Object(properties) = properties else {
        return;
    };
    properties.insert(
        PROFILE_PARAM.to_string(),
        serde_json::json!({
            "type": "string",
            "description": "The settings.json profile to use for this call (see atlassian_auth_status); default: the server's",
        }),
    );
    properties.insert(
        INSTANCE_PARAM.to_string(),
        serde_json::json!({
            "type": "string",
            "description": "Configured site URL to send this call to; default: the profile's or server's",
        }),
    );
}

/// Removes `profile` and `instance` from `arguments` and returns the
/// selection they make. A blank or `null` value selects nothing, as a blank
/// `JIRAIYA_PROFILE` does; any other non-string value is refused.
pub fn take_target(arguments: Option<&mut JsonObject>) -> Result<CallTarget, String> {
    let Some(arguments) = arguments else {
        return Ok(CallTarget::default());
    };
    let mut take = |name: &str| match arguments.remove(name) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(value)) if value.trim().is_empty() => Ok(None),
        Some(Value::String(value)) => Ok(Some(value.trim().to_string())),
        Some(_) => Err(format!("invalid parameter \"{name}\": expected a string")),
    };
    let profile = take(PROFILE_PARAM);
    let instance = take(INSTANCE_PARAM);
    Ok(CallTarget {
        profile: profile?,
        instance: instance?,
        instance_origin: InstanceOrigin::ToolCall,
    })
}

/// Checks a non-empty selection before the tool runs; see
/// [`auth::check_call_target`].
pub fn check(target: &CallTarget) -> Result<CheckedCallTarget, String> {
    auth::check_call_target(target).map_err(|e| format!("{e:#}"))
}

/// The selection a call made, as a YAML document with one key, `target`,
/// for a content block of its own after the tool's result, so a result in
/// JSON or Markdown still parses.
#[must_use]
pub fn target_block(target: &CheckedCallTarget) -> String {
    #[derive(Serialize)]
    struct Block<'a> {
        target: &'a CheckedCallTarget,
    }
    serde_norway::to_string(&Block { target }).unwrap_or_default()
}

/// The request-log correlation tags for a selection: `profile` and
/// `instance`, each when set.
#[must_use]
pub fn log_context(target: &CheckedCallTarget) -> std::collections::BTreeMap<String, String> {
    [
        (PROFILE_PARAM, target.profile.as_ref()),
        (INSTANCE_PARAM, target.instance_url.as_ref()),
    ]
    .into_iter()
    .filter_map(|(key, value)| value.map(|value| (key.to_string(), value.clone())))
    .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    fn object(value: serde_json::Value) -> JsonObject {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn only_the_tools_that_reach_a_site_take_a_target() {
        assert!(takes_target("jira_read"));
        assert!(takes_target("confluence_search"));
        assert!(takes_target("atlassian_auth_status"));
        assert!(takes_target("atlassian_search"));
        assert!(takes_target("atlassian_activity"));
        assert!(!takes_target("atlassian_convert"));
        assert!(!takes_target("log_search"));
    }

    #[test]
    fn the_parameters_are_added_to_a_schema_with_or_without_properties() {
        let mut schema = object(serde_json::json!({"type": "object"}));
        add_target_parameters(&mut schema);
        let properties = schema["properties"].as_object().unwrap();
        assert_eq!(properties["profile"]["type"], "string");
        assert_eq!(properties["instance"]["type"], "string");

        let mut schema = object(serde_json::json!({
            "type": "object", "properties": {"key": {"type": "string"}}, "required": ["key"]
        }));
        add_target_parameters(&mut schema);
        assert_eq!(schema["properties"].as_object().unwrap().len(), 3);
        assert_eq!(schema["required"], serde_json::json!(["key"]));
    }

    #[test]
    fn a_schema_whose_properties_are_not_an_object_is_left_alone() {
        let mut schema = object(serde_json::json!({"properties": true}));
        add_target_parameters(&mut schema);
        assert_eq!(schema["properties"], serde_json::json!(true));
    }

    #[test]
    fn the_target_is_taken_out_of_the_arguments() {
        let mut arguments = object(serde_json::json!({
            "key": "PROJ-1", "profile": " work ", "instance": "https://example.atlassian.net"
        }));
        let target = take_target(Some(&mut arguments)).unwrap();
        assert_eq!(target.profile.as_deref(), Some("work"));
        assert_eq!(
            target.instance.as_deref(),
            Some("https://example.atlassian.net")
        );
        assert_eq!(arguments, object(serde_json::json!({"key": "PROJ-1"})));
    }

    #[test]
    fn blank_null_and_absent_values_select_nothing() {
        let mut arguments = object(serde_json::json!({"profile": "  ", "instance": null}));
        let target = take_target(Some(&mut arguments)).unwrap();
        assert!(target.is_empty());
        assert!(arguments.is_empty());
        assert!(take_target(None).unwrap().is_empty());
    }

    #[test]
    fn a_value_that_is_not_a_string_is_refused() {
        let mut arguments = object(serde_json::json!({"instance": 7}));
        assert_eq!(
            take_target(Some(&mut arguments)).unwrap_err(),
            "invalid parameter \"instance\": expected a string"
        );
    }

    /// The selection is a task-local, which a spawned task or thread does
    /// not inherit: work that fans out must be handed a client built before
    /// it does, or it would load the server's own credentials and could send
    /// them to the wrong site. The same holds for the URLs a call's keys and
    /// IDs were given as (`pasted_url::with_pasted_urls`,
    /// rust-works/jiraiya#440): loading credentials in a spawned task would
    /// skip their site check. Each file below spawns only after the client
    /// is built (`confluence/download.rs` hands its tasks the API), outside a
    /// tool call (the CLI, the server runtime), to run a secret helper whose
    /// credentials are already chosen (`secret_env/command.rs`), to wait on a lock
    /// or a socket without touching credentials (`utils/fs.rs`, `utils/settings.rs`,
    /// `atlassian/oauth/session.rs`, `atlassian/oauth/listener.rs`,
    /// `cli/atlassian/auth.rs`), or in tests.
    /// A new file that spawns must be checked the same way, then added here.
    #[test]
    fn work_that_spawns_does_not_load_credentials_itself() {
        const SPAWNS: [&str; 6] = [
            "tokio::spawn(",
            "spawn_blocking(",
            "JoinSet",
            "thread::spawn(",
            "task::spawn(",
            ".spawn(async",
        ];
        const CHECKED: [&str; 17] = [
            "src/atlassian/adf_schema/drift.rs",
            "src/atlassian/confluence_send.rs",
            "src/atlassian/confluence_sync.rs",
            "src/atlassian/oauth/listener.rs",
            "src/atlassian/oauth/session.rs",
            "src/cli/atlassian/auth.rs",
            "src/cli/atlassian/auth/hidden_input.rs",
            "src/cli/atlassian/confluence/download.rs",
            "src/cli/atlassian/login.rs",
            "src/mcp/cancel.rs",
            "src/mcp/catalogue_cache.rs",
            "src/mcp/runtime.rs",
            "src/utils/env.rs",
            "src/utils/fs.rs",
            "src/utils/http.rs",
            "src/utils/secret_env/command.rs",
            "src/utils/settings.rs",
        ];
        fn visit(dir: &std::path::Path, found: &mut Vec<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    visit(&path, found);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    let text = std::fs::read_to_string(&path).unwrap();
                    if SPAWNS.iter().any(|token| text.contains(token)) {
                        found.push(path.to_string_lossy().replace('\\', "/"));
                    }
                }
            }
        }
        let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut found = Vec::new();
        visit(&root.join("src"), &mut found);
        let unchecked: Vec<_> = found
            .iter()
            .map(|path| path.trim_start_matches(&*root.to_string_lossy().replace('\\', "/")))
            .map(|path| path.trim_start_matches('/'))
            .filter(|path| !CHECKED.contains(path) && !path.starts_with("src/bin/"))
            .filter(|path| *path != "src/mcp/call_target.rs")
            .collect();
        assert!(
            unchecked.is_empty(),
            "these files spawn work; check that none loads credentials inside the spawned \
             task (see this test's comment), then list them in CHECKED: {unchecked:?}"
        );
    }

    #[test]
    fn the_block_and_log_context_name_the_selection() {
        let target = CheckedCallTarget {
            profile: Some("work".to_string()),
            instance_url: Some("https://example.atlassian.net".to_string()),
        };
        assert_eq!(
            target_block(&target),
            "target:\n  profile: work\n  instance_url: https://example.atlassian.net\n"
        );
        let context = log_context(&target);
        assert_eq!(context["profile"], "work");
        assert_eq!(context["instance"], "https://example.atlassian.net");

        let bare = CheckedCallTarget::default();
        assert_eq!(target_block(&bare), "target: {}\n");
        assert!(log_context(&bare).is_empty());
    }
}

/// The parameters end to end, through a real MCP transport, against mock
/// sites: which site each call reaches, with whose credentials, and what the
/// result and errors say.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod server_tests {
    use std::fs;

    use base64::engine::general_purpose::STANDARD;
    use base64::Engine;
    use rmcp::model::{CallToolRequestParams, CallToolResult, ContentBlock};
    use rmcp::service::{RunningService, ServiceExt};
    use rmcp::{ClientHandler, RoleClient};
    use wiremock::matchers::{any, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::auth::test_util::EnvGuard;
    use crate::atlassian::auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV;
    use crate::mcp::JiraiyaServer;

    #[derive(Clone, Default)]
    struct TestClient;

    impl ClientHandler for TestClient {}

    /// Three mock sites: the server's own (`default`, from the process
    /// environment) and one for each of two profiles, `a` and `b`, in a
    /// temporary `settings.json`.
    struct Sites {
        default: MockServer,
        a: MockServer,
        b: MockServer,
        client: RunningService<RoleClient, TestClient>,
        _home: tempfile::TempDir,
        _guard: EnvGuard,
    }

    impl Sites {
        // The fixture holds the process-wide environment lock for the whole
        // test, across its awaits; the test's runtime never moves it.
        #[allow(clippy::future_not_send)]
        async fn start() -> Self {
            let guard = EnvGuard::take();
            let (default, a, b) = (
                MockServer::start().await,
                MockServer::start().await,
                MockServer::start().await,
            );
            let home = guard.set_credentials(&default.uri());
            // The server-level override must not reach a call that selects
            // a profile; it points at the server's own site here.
            std::env::set_var(ATLASSIAN_INSTANCE_OVERRIDE_ENV, default.uri());
            let settings = serde_json::json!({"profiles": {
                "a": {"env": {
                    "ATLASSIAN_INSTANCE_URL": a.uri(),
                    "ATLASSIAN_EMAIL": "a@example.com",
                    "ATLASSIAN_API_TOKEN": "token-a"}},
                "b": {"env": {
                    "ATLASSIAN_INSTANCE_URL": b.uri(),
                    "ATLASSIAN_EMAIL": "b@example.com",
                    "ATLASSIAN_API_TOKEN": "token-b"}},
            }});
            let dir = home.path().join(".jiraiya");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("settings.json"), settings.to_string()).unwrap();

            let (server_transport, client_transport) = tokio::io::duplex(64 * 1024);
            tokio::spawn(async move {
                let service = JiraiyaServer::new().serve(server_transport).await?;
                service.waiting().await?;
                anyhow::Ok(())
            });
            let client = TestClient.serve(client_transport).await.unwrap();
            Self {
                default,
                a,
                b,
                client,
                _home: home,
                _guard: guard,
            }
        }

        async fn call(&self, tool: &str, arguments: serde_json::Value) -> CallToolResult {
            self.client
                .call_tool(
                    CallToolRequestParams::new(tool.to_string())
                        .with_arguments(arguments.as_object().unwrap().clone()),
                )
                .await
                .unwrap()
        }

        /// The `Authorization` header of every request each site received.
        async fn auth_headers(&self) -> [Vec<String>; 3] {
            let mut sites = [Vec::new(), Vec::new(), Vec::new()];
            for (site, server) in sites.iter_mut().zip([&self.default, &self.a, &self.b]) {
                for request in server.received_requests().await.unwrap() {
                    site.push(
                        request
                            .headers
                            .get("authorization")
                            .map(|v| v.to_str().unwrap().to_string())
                            .unwrap_or_default(),
                    );
                }
            }
            sites
        }
    }

    fn texts(result: &CallToolResult) -> Vec<String> {
        result
            .content
            .iter()
            .filter_map(|block| match block {
                ContentBlock::Text(text) => Some(text.text.clone()),
                _ => None,
            })
            .collect()
    }

    async fn mount_issue(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10001", "key": "PROJ-1",
                "fields": {"summary": "Sample", "status": {"name": "Open"},
                           "issuetype": {"name": "Task"}}
            })))
            .mount(server)
            .await;
    }

    /// Mounts a Confluence page `id` with the given children.
    async fn mount_page(server: &MockServer, id: &str, children: &[&str]) {
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/pages/{id}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "title": format!("Page {id}"), "status": "current",
                "spaceId": "98765", "version": {"number": 1},
                "body": {"atlas_doc_format":
                    {"value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"}}
            })))
            .mount(server)
            .await;
        let results: Vec<_> = children
            .iter()
            .map(|child| {
                serde_json::json!({"id": child, "title": format!("Page {child}"),
                                             "type": "page", "status": "current"})
            })
            .collect();
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/pages/{id}/direct-children")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": results})),
            )
            .mount(server)
            .await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_profile_sends_every_request_to_its_site_with_its_credentials() {
        let sites = Sites::start().await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "S"})))
            .mount(&sites.b)
            .await;
        mount_page(&sites.b, "100", &["101", "102"]).await;
        mount_page(&sites.b, "101", &[]).await;
        mount_page(&sites.b, "102", &[]).await;
        let out = tempfile::tempdir().unwrap();

        // The download fans out to several tasks, each sending requests.
        let result = sites
            .call(
                "confluence_download",
                serde_json::json!({
                    "id": "100", "concurrency": 2, "profile": "b",
                    "output_dir": out.path().to_string_lossy(),
                }),
            )
            .await;
        let texts = texts(&result);
        assert_ne!(result.is_error, Some(true), "{texts:?}");
        assert!(texts[0].contains("page_count: 3"), "{texts:?}");
        assert_eq!(
            texts.last().unwrap(),
            &format!("target:\n  profile: b\n  instance_url: {}\n", sites.b.uri())
        );
        let [default, a, b] = sites.auth_headers().await;
        assert!(default.is_empty() && a.is_empty(), "{default:?} {a:?}");
        assert!(b.len() >= 6, "{b:?}");
        let expected = format!("Basic {}", STANDARD.encode("b@example.com:token-b"));
        assert!(b.iter().all(|auth| *auth == expected), "{b:?}");
    }

    /// A key or ID given as a URL (rust-works/jiraiya#440) makes the request
    /// the bare value makes, on the call's site; a URL for another site, even
    /// a configured one, is refused before anything is sent.
    #[tokio::test]
    async fn a_url_names_its_key_on_the_calls_site_and_no_other() {
        let sites = Sites::start().await;
        mount_issue(&sites.a).await;
        mount_issue(&sites.default).await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/sprint/17"))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"id": 17, "name": "Sprint 17", "state": "active"}),
            ))
            .mount(&sites.default)
            .await;

        for arguments in [
            serde_json::json!({"key": format!("{}/browse/PROJ-1", sites.a.uri()), "profile": "a"}),
            serde_json::json!({
                "key": format!("{}/browse/PROJ-1?focusedCommentId=5", sites.default.uri())
            }),
            serde_json::json!({"key": "PROJ-1"}),
        ] {
            let result = sites.call("jira_read", arguments).await;
            let texts = texts(&result);
            assert_ne!(result.is_error, Some(true), "{texts:?}");
            assert!(texts[0].contains("Sample"), "{texts:?}");
        }
        // An integer parameter takes a URL as a string.
        let sprint = format!(
            "{}/jira/software/projects/PROJ/boards/4?sprint=17",
            sites.default.uri()
        );
        let result = sites
            .call("jira_sprint_read", serde_json::json!({"sprint_id": sprint}))
            .await;
        assert_ne!(result.is_error, Some(true), "{:?}", texts(&result));

        let refusals = [
            // Profile a's site, but the call goes to the server's own.
            (
                "jira_read",
                serde_json::json!({"key": format!("{}/browse/PROJ-1", sites.a.uri())}),
                "nothing was sent",
            ),
            (
                "jira_read",
                serde_json::json!({"key": "https://other.atlassian.net/browse/PROJ-1"}),
                "is on https://other.atlassian.net, not on",
            ),
            (
                "confluence_read",
                serde_json::json!({"id": format!("{}/wiki/spaces/S/overview", sites.default.uri())}),
                "invalid parameter \"id\"",
            ),
        ];
        for (tool, arguments, expected) in refusals {
            let result = sites.call(tool, arguments).await;
            let texts = texts(&result);
            assert_eq!(result.is_error, Some(true), "{texts:?}");
            assert!(texts[0].contains(expected), "{texts:?}");
        }

        async fn paths(server: &MockServer) -> Vec<String> {
            let requests = server.received_requests().await.unwrap();
            requests
                .iter()
                .map(|request| request.url.path().to_string())
                .collect()
        }
        assert_eq!(paths(&sites.a).await, ["/rest/api/3/issue/PROJ-1"]);
        assert_eq!(
            paths(&sites.default).await,
            [
                "/rest/api/3/issue/PROJ-1",
                "/rest/api/3/issue/PROJ-1",
                "/rest/agile/1.0/sprint/17"
            ]
        );
        assert!(paths(&sites.b).await.is_empty());
    }

    /// Filter and project URLs (rust-works/jiraiya#524), in a parameter and
    /// in a share target inside a list, make the requests the bare values
    /// make; one for another site is refused before anything is sent.
    #[tokio::test]
    async fn filter_and_project_urls_name_their_values_on_the_calls_site() {
        let sites = Sites::start().await;
        let site = sites.default.uri();
        let filter = format!("{site}/issues/?filter=10000");
        let project = format!("{site}/projects/PROJ/summary");

        let calls = [
            (
                "jira_filter_get",
                serde_json::json!({"filter_id": filter}),
                serde_json::json!({"filter_id": "10000"}),
            ),
            (
                "jira_project_statuses",
                serde_json::json!({"project": project}),
                serde_json::json!({"project": "PROJ"}),
            ),
            (
                "jira_filter_create",
                serde_json::json!({"name": "n", "jql": "q", "share": [{"project": project}]}),
                serde_json::json!({"name": "n", "jql": "q", "share": [{"project": "PROJ"}]}),
            ),
        ];
        let mut seen = 0;
        // The sites have nothing mounted: what is compared is what was sent.
        for (tool, with_url, bare) in calls {
            let mut sent = Vec::new();
            for arguments in [with_url, bare] {
                sites.call(tool, arguments).await;
                let requests = sites.default.received_requests().await.unwrap();
                let new: Vec<_> = requests[seen..]
                    .iter()
                    .map(|r| (r.method.to_string(), r.url.to_string(), r.body.clone()))
                    .collect();
                seen = requests.len();
                assert!(!new.is_empty(), "{tool}");
                sent.push(new);
            }
            assert_eq!(sent[0], sent[1], "{tool}");
        }

        for (tool, arguments) in [
            (
                "jira_filter_get",
                serde_json::json!({
                    "filter_id": "https://other.atlassian.net/issues/?filter=10000"
                }),
            ),
            (
                "jira_filter_create",
                serde_json::json!({"name": "n", "jql": "q", "editors": [
                    {"project": "https://other.atlassian.net/browse/PROJ"}
                ]}),
            ),
        ] {
            let result = sites.call(tool, arguments).await;
            let texts = texts(&result);
            assert_eq!(result.is_error, Some(true), "{texts:?}");
            assert!(texts[0].contains("nothing was sent"), "{texts:?}");
        }
        let [default, a, b] = sites.auth_headers().await;
        assert_eq!(default.len(), seen);
        assert!(a.is_empty() && b.is_empty(), "{a:?} {b:?}");
    }

    /// A dry run that can go on without the site fails, as the call would,
    /// when a key or ID is given as another site's URL
    /// (rust-works/jiraiya#720).
    #[tokio::test]
    async fn a_dry_run_refuses_another_sites_url() {
        let sites = Sites::start().await;
        let other = "https://other.atlassian.net/wiki/spaces/S";
        let page = format!("{other}/pages/123/T");
        let post = format!("{other}/blog/2026/01/31/123/T");
        let document = "---\ntype: confluence\ninstance: https://other.atlassian.net\n\
                        title: T\nspace_key: S\n---\n\nBody\n";

        for (tool, arguments) in [
            (
                "confluence_create",
                serde_json::json!({"space_key": other, "title": "T", "content": "Body"}),
            ),
            (
                "confluence_create",
                serde_json::json!({
                    "space_key": "S", "parent_id": page, "title": "T", "content": "Body"
                }),
            ),
            (
                "confluence_blog_create",
                serde_json::json!({"space_key": other, "title": "T", "content": "Body"}),
            ),
            (
                "confluence_write",
                serde_json::json!({"id": page, "content": document}),
            ),
            (
                "confluence_blog_write",
                serde_json::json!({"id": post, "content": "Body", "format": "jfm"}),
            ),
        ] {
            let mut arguments = arguments;
            arguments["dry_run"] = serde_json::json!(true);
            let result = sites.call(tool, arguments).await;
            let texts = texts(&result);
            assert_eq!(result.is_error, Some(true), "{tool}: {texts:?}");
            assert!(texts[0].contains("nothing was sent"), "{tool}: {texts:?}");
        }
        let [default, a, b] = sites.auth_headers().await;
        assert!(default.is_empty() && a.is_empty() && b.is_empty());
    }

    #[tokio::test]
    async fn an_instance_goes_with_the_credentials_of_its_own_site() {
        let sites = Sites::start().await;
        mount_issue(&sites.a).await;
        mount_issue(&sites.default).await;

        // A profile and its own site, restated.
        let result = sites
            .call(
                "jira_read",
                serde_json::json!({
                    "key": "PROJ-1", "profile": "a", "instance": format!("{}/", sites.a.uri())
                }),
            )
            .await;
        let texts = texts(&result);
        assert_ne!(result.is_error, Some(true), "{texts:?}");
        assert!(texts[0].contains("Sample"), "{texts:?}");
        assert_eq!(
            texts.last().unwrap(),
            &format!("target:\n  profile: a\n  instance_url: {}\n", sites.a.uri())
        );
        let expected = format!("Basic {}", STANDARD.encode("a@example.com:token-a"));
        assert_eq!(sites.auth_headers().await[1], [expected]);

        // The server's credentials are not sent to a profile's site that is
        // not on Atlassian Cloud, nor a profile's to the server's.
        for arguments in [
            serde_json::json!({"key": "PROJ-1", "instance": sites.a.uri()}),
            serde_json::json!({"key": "PROJ-1", "profile": "b", "instance": sites.a.uri()}),
        ] {
            let result = sites.call("jira_read", arguments).await;
            let texts = super::server_tests::texts(&result);
            assert_eq!(result.is_error, Some(true), "{texts:?}");
            assert!(
                texts[0].contains("so those credentials are not sent there"),
                "{texts:?}"
            );
        }

        // The server's own site by `instance`, then without either: no
        // target block on the second.
        let result = sites
            .call(
                "jira_read",
                serde_json::json!({"key": "PROJ-1", "instance": sites.default.uri()}),
            )
            .await;
        let texts = super::server_tests::texts(&result);
        assert_eq!(
            texts.last().unwrap(),
            &format!("target:\n  instance_url: {}\n", sites.default.uri())
        );
        let result = sites
            .call("jira_read", serde_json::json!({"key": "PROJ-1"}))
            .await;
        let plain = super::server_tests::texts(&result);
        assert_eq!(plain.len(), 1, "{plain:?}");
        let [default, a, b] = sites.auth_headers().await;
        assert_eq!((default.len(), a.len(), b.len()), (2, 1, 0));
        assert!(
            default.iter().all(|auth| auth.starts_with("Basic ")),
            "{default:?}"
        );
    }

    /// The repro of rust-works/jiraiya#415: the server's process environment
    /// holds the credentials of its own site, `JIRAIYA_PROFILE` names a
    /// profile on a self-hosted site (the mock's address is not Atlassian
    /// Cloud), and a call names that site with `instance` alone.
    #[tokio::test]
    async fn the_servers_profile_keeps_its_site_and_credentials_together() {
        let sites = Sites::start().await;
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "a");
        mount_issue(&sites.a).await;
        mount_issue(&sites.default).await;

        // The server's `JIRAIYA_INSTANCE` (the default site) is not a site of
        // profile `a`, so a call relying on it is refused before any request.
        let result = sites
            .call("jira_read", serde_json::json!({"key": "PROJ-1"}))
            .await;
        let shown = texts(&result);
        assert_eq!(result.is_error, Some(true), "{shown:?}");
        assert!(
            shown[0].contains("is not the site of profile 'a', which JIRAIYA_PROFILE selects"),
            "{shown:?}"
        );
        std::env::remove_var(ATLASSIAN_INSTANCE_OVERRIDE_ENV);

        // The profile's site gets the profile's credentials, and the process
        // ones go nowhere. The selection names the profile that supplied them.
        for (arguments, target) in [
            (
                serde_json::json!({"key": "PROJ-1", "instance": sites.a.uri()}),
                Some(format!(
                    "target:\n  profile: a\n  instance_url: {}\n",
                    sites.a.uri()
                )),
            ),
            (serde_json::json!({"key": "PROJ-1"}), None),
        ] {
            let result = sites.call("jira_read", arguments).await;
            let shown = texts(&result);
            assert_ne!(result.is_error, Some(true), "{shown:?}");
            assert!(shown[0].contains("Sample"), "{shown:?}");
            assert_eq!(shown.len(), 1 + usize::from(target.is_some()), "{shown:?}");
            if let Some(target) = target {
                assert_eq!(shown.last(), Some(&target), "{shown:?}");
            }
        }
        let result = sites
            .call(
                "jira_read",
                serde_json::json!({"key": "PROJ-1", "instance": sites.default.uri()}),
            )
            .await;
        let shown = texts(&result);
        assert_eq!(result.is_error, Some(true), "{shown:?}");
        assert!(
            shown[0].contains("is not the site of profile 'a'"),
            "{shown:?}"
        );

        let [default, a, b] = sites.auth_headers().await;
        assert!(default.is_empty() && b.is_empty(), "{default:?} {b:?}");
        let expected = format!("Basic {}", STANDARD.encode("a@example.com:token-a"));
        assert_eq!(a, [expected.clone(), expected]);
    }

    #[tokio::test]
    async fn a_refused_selection_sends_no_request() {
        let sites = Sites::start().await;
        for site in [&sites.default, &sites.a, &sites.b] {
            Mock::given(any())
                .respond_with(ResponseTemplate::new(500))
                .expect(0)
                .mount(site)
                .await;
        }
        for (arguments, expected) in [
            (
                serde_json::json!({"key": "PROJ-1", "profile": "c"}),
                "unknown profile 'c'; known profiles: a, b".to_string(),
            ),
            (
                serde_json::json!({"key": "PROJ-1", "instance": "https://evil.example"}),
                "instance `https://evil.example` is not a configured site".to_string(),
            ),
            (
                serde_json::json!({"key": "PROJ-1", "profile": ["a"]}),
                "invalid parameter \"profile\": expected a string".to_string(),
            ),
        ] {
            let result = sites.call("jira_read", arguments).await;
            let texts = texts(&result);
            assert_eq!(result.is_error, Some(true), "{texts:?}");
            assert!(texts[0].contains(&expected), "{texts:?}");
        }
        // An unknown parameter is still refused first.
        let result = sites
            .call(
                "jira_read",
                serde_json::json!({"key": "PROJ-1", "profile": "a", "bogus": 1}),
            )
            .await;
        assert!(texts(&result)[0].contains("unknown parameter \"bogus\""));
    }

    #[tokio::test]
    async fn a_tool_failure_still_names_the_selection() {
        let sites = Sites::start().await;
        Mock::given(any())
            .respond_with(ResponseTemplate::new(404))
            .mount(&sites.a)
            .await;
        let result = sites
            .call(
                "jira_read",
                serde_json::json!({"key": "PROJ-9", "profile": "a"}),
            )
            .await;
        let texts = texts(&result);
        assert_eq!(result.is_error, Some(true), "{texts:?}");
        assert!(
            texts.last().unwrap().starts_with("target:\n  profile: a\n"),
            "{texts:?}"
        );
        let [_, a, _] = sites.auth_headers().await;
        assert!(a.iter().all(|auth| auth.starts_with("Basic ")), "{a:?}");
    }

    #[tokio::test]
    async fn offline_tools_do_not_take_a_target() {
        let sites = Sites::start().await;
        let result = sites
            .call(
                "atlassian_convert",
                serde_json::json!({"content": "x", "direction": "to-adf", "profile": "a"}),
            )
            .await;
        let texts = texts(&result);
        assert_eq!(result.is_error, Some(true), "{texts:?}");
        assert!(
            texts[0].contains("unknown parameter \"profile\""),
            "{texts:?}"
        );

        let tools = sites.client.list_tools(None).await.unwrap().tools;
        let mut problems = Vec::new();
        for tool in &tools {
            let properties = tool.input_schema["properties"].as_object().unwrap();
            let has = |name| properties.contains_key(name);
            let expected = super::takes_target(&tool.name);
            if has("profile") != expected || has("instance") != expected {
                problems.push(tool.name.to_string());
            }
        }
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            tools
                .iter()
                .filter(|t| super::takes_target(&t.name))
                .count()
                > 150
        );
    }

    #[tokio::test]
    async fn auth_status_reports_the_selection_and_every_profile() {
        let sites = Sites::start().await;
        let result = sites
            .call("atlassian_auth_status", serde_json::json!({"profile": "b"}))
            .await;
        let texts = texts(&result);
        let status: serde_json::Value = serde_norway::from_str(&texts[0]).unwrap();
        assert_eq!(status["scopes"][0]["profile"], "b");
        assert_eq!(status["scopes"][0]["auth_mode"], "basic");
        assert_eq!(status["scopes"][0]["instance_url"], sites.b.uri());
        let names: Vec<_> = status["profiles"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| p["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ["a", "b"]);
        let all = texts.join("\n");
        for secret in ["token-b", "token-a", "b@example.com", "test-token"] {
            assert!(!all.contains(secret), "{all}");
        }
    }
}
