//! A create may have happened although it failed, when its response is lost
//! (rust-works/jiraiya#778) or its answer is a server error that does not
//! show what became of it (rust-works/jiraiya#785), so its failure says so,
//! and how to check.
//!
//! So do some writes that are not creates (rust-works/jiraiya#786): a
//! notification, a Confluence version restore and a bulk operation, which can
//! have an effect again if repeated, and a version delete that moves issues,
//! which finds no version the second time. They are described by a [`Create`]
//! too.
//!
//! A create is not sent again to find out: the retry loop (`utils::http`)
//! sends a `POST` a second time only after an answer that says it was not
//! processed, never after a request that got no answer or a server error.
//!
//! A failure from before the request could reach Atlassian (a request that
//! cannot be built, a connection that is never made, a token that cannot be
//! refreshed) is left as it is, and so is a refusal.

use std::fmt;

use reqwest::StatusCode;

use crate::atlassian::error::AtlassianError;

/// What to say of one create, or other write, when it is not known to have
/// failed.
#[derive(Debug)]
pub(crate) struct Create {
    /// What may have happened, such as `The comment may have been added to
    /// PROJ-1`.
    outcome: String,
    /// What to check, written to follow "check".
    check: String,
}

/// The context of the failure of a create that may have happened.
#[derive(Debug)]
pub(crate) struct Unconfirmed(String);

impl fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The context of a response whose status arrived and whose body then could
/// not be read.
#[derive(Debug)]
pub(crate) struct UnreadBody {
    /// The status that arrived.
    pub(crate) status: u16,
    /// What names the request, such as `POST`.
    pub(crate) request: String,
}

impl fmt::Display for UnreadBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Failed to read the HTTP {} response to the {} request to Atlassian API",
            self.status, self.request
        )
    }
}

/// Whether an answer of `status` leaves open whether the create it answers
/// was carried out. A gateway answers 502 or 504 when it loses touch with a
/// server that may already have done the work, and a 500 says that the server
/// failed, not at which point: after the content was stored, perhaps. A 503
/// says the server could not take the request, and Atlassian Cloud also
/// answers it for an address that serves no site, so it is not among them.
fn leaves_open(status: u16) -> bool {
    matches!(status, 500 | 502 | 504)
}

/// Whether `error` says a create may have happened.
pub(crate) fn is_unconfirmed(error: &anyhow::Error) -> bool {
    error.downcast_ref::<Unconfirmed>().is_some()
}

impl Create {
    /// A create described by `outcome` and checked as `check` says.
    pub(crate) fn new(outcome: impl Into<String>, check: impl Into<String>) -> Self {
        Self {
            outcome: outcome.into(),
            check: check.into(),
        }
    }

    /// `error`, from sending the create, saying that the create may have
    /// happened when the request may have reached Atlassian and no whole
    /// answer to it came back. Any other error is returned as it is.
    pub(crate) fn send_failed(&self, error: anyhow::Error) -> anyhow::Error {
        if let Some(unread) = error.downcast_ref::<UnreadBody>() {
            // A success says the create was taken. Any other status says what
            // it would with its body, so a refusal is still a refusal.
            let status = unread.status;
            return if StatusCode::from_u16(status).is_ok_and(|status| status.is_success()) {
                self.response_unread(error)
            } else {
                self.answered(status, error)
            };
        }
        // A request that was not built or whose connection was never made has
        // not reached Atlassian, and a redirect is an answer that did not
        // take it.
        let unanswered = error.downcast_ref::<reqwest::Error>().is_some_and(|error| {
            !(error.is_builder() || error.is_connect() || error.is_redirect())
        });
        if unanswered {
            self.unconfirmed(error, "the request was sent, but no response came back")
        } else {
            error
        }
    }

    /// `error`, made of an answer of `status` that is no success, saying
    /// that the create may have happened when that status does not show that
    /// it did not ([`leaves_open`]). Any other error is returned as it is,
    /// and so is an [`AtlassianError::CredentialsRejected`], whatever its
    /// status. Creates that build their own error from the body do not all
    /// look for rejected credentials first, and then go by the status alone.
    pub(crate) fn answered(&self, status: u16, error: anyhow::Error) -> anyhow::Error {
        let rejected = matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::CredentialsRejected { .. })
        );
        if leaves_open(status) && !rejected {
            self.unconfirmed(
                error,
                &format!(
                    "the answer was HTTP {status}, which does not show whether the request \
                     was carried out"
                ),
            )
        } else {
            error
        }
    }

    /// `error`, from reading a response whose status said the create
    /// succeeded.
    pub(crate) fn response_unread(&self, error: anyhow::Error) -> anyhow::Error {
        self.unconfirmed(
            error,
            "Atlassian answered with success, but the response could not be read",
        )
    }

    fn unconfirmed(&self, error: anyhow::Error, why: &str) -> anyhow::Error {
        error.context(Unconfirmed(format!(
            "{}: {why}. Before trying again, check {}",
            self.outcome, self.check
        )))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io;
    use std::time::Duration;

    use anyhow::{anyhow, Context as _, Result};
    use clap::Parser as _;
    use serde_json::json;
    use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
    use tokio::net::{TcpListener, TcpStream};
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::ValidatedAdfDocument;
    use crate::atlassian::auth::{with_call_target, CallTarget};
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_api::ConfluenceApi;
    use crate::atlassian::confluence_types::{
        CommentKind, ConfluenceContentType, CopyDestination, CopyOptions, InlineAnchor, NewFolder,
        PageStatus, TitleOptions,
    };
    use crate::atlassian::jira_bulk::{
        delete_request_body, edit_request_body, move_request_body, run_bulk_create,
        transition_request_body, watch_request_body, BulkIssueSpec, BulkLinkSpec, BulkOperation,
        MoveMappings, PlannedTransition,
    };
    use crate::atlassian::jira_notify::{JiraNotification, NotifyRecipients, NotifyRole};
    use crate::atlassian::jira_sprint::{SprintClosePlan, SprintCloseTarget, SprintDestination};
    use crate::atlassian::jira_types::WorklogWriteOptions;

    const NO_RESPONSE: &str = ": the request was sent, but no response came back. Before trying \
                               again, check ";

    /// The statuses that do not show whether a create was carried out.
    const GATEWAY_AND_SERVER_ERRORS: [u16; 3] = [500, 502, 504];

    /// What follows the outcome of a create answered `status`.
    fn answered(status: u16) -> String {
        format!(
            ": the answer was HTTP {status}, which does not show whether the request was \
             carried out. Before trying again, check "
        )
    }

    fn create() -> Create {
        Create::new("The thing may have been created", "with `jira search`")
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token").unwrap()
    }

    fn confluence(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(client(server))
    }

    fn body() -> ValidatedAdfDocument {
        ValidatedAdfDocument::empty()
    }

    /// Mocks a `POST` of `at` that is received, and whose connection is then
    /// dropped with no response. It must be sent once.
    async fn drop_post(server: &MockServer, at: &str) {
        Mock::given(method("POST"))
            .and(path(at))
            .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Checks that `result` failed saying `outcome` may have happened and how
    /// to check, and that each command and tool it names exists.
    fn assert_unconfirmed<T: std::fmt::Debug>(result: Result<T>, outcome: &str, check: &str) {
        let error = result.unwrap_err();
        assert!(is_unconfirmed(&error), "{error:#}");
        let text = error.to_string();
        assert_eq!(text, format!("{outcome}{NO_RESPONSE}{check}"));
        assert!(
            format!("{error:#}").contains("request to Atlassian API: error sending request"),
            "{error:#}"
        );
        assert_commands_parse(&text);
        #[cfg(feature = "mcp")]
        {
            assert_tools_exist(&text);
            let reply = crate::mcp::error::tool_error(error);
            assert!(reply.message.starts_with(&text), "{}", reply.message);
        }
    }

    /// Every `jira …` or `confluence …` command quoted in `text` is one the
    /// CLI takes.
    fn assert_commands_parse(text: &str) {
        for quoted in text.split('`').skip(1).step_by(2) {
            if !(quoted.starts_with("jira ") || quoted.starts_with("confluence ")) {
                continue;
            }
            let mut argv = vec!["jiraiya".to_string()];
            argv.extend(shlex::split(quoted).unwrap());
            crate::cli::Cli::try_parse_from(&argv).expect(quoted);
        }
    }

    /// Every MCP tool quoted in `text` is one the server has, and every
    /// argument quoted with it is one the tool takes.
    #[cfg(feature = "mcp")]
    fn assert_tools_exist(text: &str) {
        let tools = crate::mcp::server::JiraiyaServer::new()
            .tool_router
            .list_all();
        for named in text.split("(MCP: ").skip(1) {
            let named = named.split(')').next().unwrap();
            let mut quoted = named.split('`').skip(1).step_by(2);
            let name = quoted.next().unwrap();
            let tool = tools.iter().find(|tool| tool.name == name).expect(name);
            for argument in quoted {
                let argument = argument.split(':').next().unwrap();
                assert!(
                    tool.input_schema["properties"].get(argument).is_some(),
                    "{name} takes no {argument}"
                );
            }
        }
    }

    // ── what counts as a lost response ──────────────────────────────────

    #[test]
    fn an_error_that_is_no_request_failure_is_left_as_it_is() {
        let error = create().send_failed(anyhow!("the token could not be refreshed"));
        assert!(!is_unconfirmed(&error));
        assert_eq!(format!("{error:#}"), "the token could not be refreshed");
    }

    #[test]
    fn a_success_whose_body_was_lost_says_the_thing_may_exist() {
        for status in [200, 201, 204] {
            let error = anyhow!("reset").context(UnreadBody {
                status,
                request: "POST".to_string(),
            });
            let error = create().send_failed(error);
            assert!(is_unconfirmed(&error), "{status}");
            assert_eq!(
                format!("{error:#}"),
                format!(
                    "The thing may have been created: Atlassian answered with success, but \
                     the response could not be read. Before trying again, check with `jira \
                     search`: Failed to read the HTTP {status} response to the POST request \
                     to Atlassian API: reset"
                )
            );
        }
    }

    #[test]
    fn a_server_error_whose_body_was_lost_says_the_thing_may_exist() {
        for status in GATEWAY_AND_SERVER_ERRORS {
            let error = anyhow!("reset").context(UnreadBody {
                status,
                request: "POST".to_string(),
            });
            let error = create().send_failed(error);
            assert!(is_unconfirmed(&error), "{status}");
            assert_eq!(
                format!("{error:#}"),
                format!(
                    "The thing may have been created{}with `jira search`: Failed to read the \
                     HTTP {status} response to the POST request to Atlassian API: reset",
                    answered(status)
                )
            );
        }
    }

    #[test]
    fn a_refusal_whose_body_was_lost_is_left_as_it_is() {
        for status in [400, 404, 429, 501, 503] {
            let error = anyhow!("reset").context(UnreadBody {
                status,
                request: "POST".to_string(),
            });
            let error = create().send_failed(error);
            assert!(!is_unconfirmed(&error), "{status}");
        }
    }

    #[test]
    fn the_mark_survives_a_caller_adding_context() {
        let error = create().response_unread(anyhow!("bad body"));
        let error = Err::<(), _>(error).context("Failed to clone").unwrap_err();
        assert!(is_unconfirmed(&error));
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_left_as_it_is() {
        let error = reqwest::Client::new()
            .post("not a url")
            .send()
            .await
            .unwrap_err();
        assert!(error.is_builder(), "{error:?}");
        let error = create().send_failed(error.into());
        assert!(!is_unconfirmed(&error), "{error:#}");
    }

    #[tokio::test]
    async fn a_request_that_times_out_waiting_for_the_response_may_have_happened() {
        // Never accepted, but the system completes the connection and takes
        // the request.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let error = reqwest::Client::new()
            .post(format!("http://{}/x", listener.local_addr().unwrap()))
            .timeout(Duration::from_millis(500))
            .body("{}")
            .send()
            .await
            .unwrap_err();
        assert!(error.is_timeout() && !error.is_connect(), "{error:?}");
        let error = create().send_failed(error.into());
        assert!(is_unconfirmed(&error), "{error:#}");
    }

    #[tokio::test]
    async fn a_refused_connection_is_reported_as_it_was() {
        // A port that was just free, so nothing is listening on it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        drop(listener);
        let client = AtlassianClient::new(&url, "user@example.com", "token").unwrap();
        let error = client
            .add_comment("PROJ-1", &body(), None)
            .await
            .unwrap_err();
        assert!(!is_unconfirmed(&error), "{error:#}");
        assert_eq!(
            error.to_string(),
            "Failed to send POST request to Atlassian API"
        );
    }

    #[tokio::test]
    async fn a_failed_tls_handshake_is_reported_as_it_was() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("https://{}", listener.local_addr().unwrap());
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            drop(socket);
        };
        let client = AtlassianClient::new(&url, "user@example.com", "token").unwrap();
        let content = body();
        let ((), result) = tokio::join!(server, client.add_comment("PROJ-1", &content, None));
        let error = result.unwrap_err();
        assert!(!is_unconfirmed(&error), "{error:#}");
    }

    #[tokio::test]
    async fn a_refusal_is_reported_as_it_was_and_not_sent_again() {
        for (status, retry_after) in [
            (400, None),
            (403, None),
            (409, None),
            (429, Some("86400")),
            (501, None),
            (503, None),
            (503, Some("0")),
        ] {
            let server = MockServer::start().await;
            let mut answer = ResponseTemplate::new(status);
            if let Some(seconds) = retry_after {
                answer = answer.insert_header("Retry-After", seconds);
            }
            Mock::given(method("POST"))
                .respond_with(answer)
                .expect(1)
                .mount(&server)
                .await;
            let error = client(&server)
                .add_comment("PROJ-1", &body(), None)
                .await
                .unwrap_err();
            assert!(!is_unconfirmed(&error), "{status}: {error:#}");
        }
    }

    // ── a create answered with a server or gateway error ────────────────

    /// A server with the reads the creates of [`each_create`] make first,
    /// which answers every `POST` with `status`, and hangs up on one without
    /// a status.
    async fn creating_server(status: Option<u16>) -> MockServer {
        let server = MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        crate::test_support::mount_blog_title_lookup(&server, "98765", json!([])).await;
        crate::test_support::mount_attachment_on_page(&server, "att7", "12345", "old.txt").await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/footer-comments/555"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"id": "555", "version": {"number": 1}})),
            )
            .mount(&server)
            .await;
        let post = Mock::given(method("POST"));
        match status {
            // `Retry-After` has a read sent again, and must not a create.
            Some(status) => post.respond_with(
                ResponseTemplate::new(status)
                    .insert_header("Retry-After", "0")
                    .set_body_string("<html><title>Bad gateway</title></html>"),
            ),
            None => {
                post.respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            }
        }
        .mount(&server)
        .await;
        server
    }

    /// The failure of each create that is not safe to repeat, against
    /// `server`, each having sent one `POST`.
    async fn each_create(server: &MockServer) -> Vec<anyhow::Error> {
        let client = client(server);
        let api = confluence(server);
        let content = body();
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        let anchor = InlineAnchor {
            text: "word".to_string(),
            match_count: 1,
            match_index: 0,
        };
        let parent = CopyDestination::ParentPage("100".to_string());
        let new_content = |content_type| {
            api.create_content(
                content_type,
                "ENG",
                "Notes",
                &content,
                None,
                PageStatus::Current,
            )
        };
        let errors = vec![
            client
                .create_issue("PROJ", "Task", "Fix it", None, &[])
                .await
                .unwrap_err(),
            client
                .add_comment("PROJ-1", &content, None)
                .await
                .unwrap_err(),
            client
                .add_worklog("PROJ-1", "1h", None, None, &WorklogWriteOptions::default())
                .await
                .unwrap_err(),
            client
                .create_sprint(7, "Sprint 1", None, None, None)
                .await
                .unwrap_err(),
            client
                .create_project_version("PROJ", "1.0", None, None, None, false, false)
                .await
                .unwrap_err(),
            client
                .create_component("PROJ", "API", None)
                .await
                .unwrap_err(),
            client
                .create_filter("Bugs", "type = Bug", None, false, &[], &[])
                .await
                .unwrap_err(),
            client
                .create_remote_issue_link("PROJ-1", "https://example.com", "t", None, None, None)
                .await
                .unwrap_err(),
            client
                .upload_attachments("PROJ-1", std::slice::from_ref(&file))
                .await
                .unwrap_err(),
            new_content(ConfluenceContentType::Page).await.unwrap_err(),
            new_content(ConfluenceContentType::BlogPost)
                .await
                .unwrap_err(),
            api.create_folder(&folder(None)).await.unwrap_err(),
            api.add_comment_to(ConfluenceContentType::Page, "12345", &content)
                .await
                .unwrap_err(),
            api.add_inline_comment_to(ConfluenceContentType::Page, "12345", &content, &anchor)
                .await
                .unwrap_err(),
            api.add_comment_reply("555", CommentKind::Footer, &content)
                .await
                .unwrap_err(),
            api.copy_page("12345", &parent, "Copy", CopyOptions::default())
                .await
                .unwrap_err(),
            api.copy_page_hierarchy(
                "12345",
                "100",
                CopyOptions::default(),
                &TitleOptions::default(),
            )
            .await
            .unwrap_err(),
            api.upload_attachment("12345", &file, None, None, false)
                .await
                .unwrap_err(),
            api.update_attachment("12345", "att7", &file, None, None, false)
                .await
                .unwrap_err(),
        ];
        let received = server.received_requests().await.unwrap();
        let posts = received.iter().filter(|r| r.method.as_str() == "POST");
        assert_eq!(posts.count(), errors.len(), "{received:?}");
        errors
    }

    #[tokio::test]
    async fn a_create_answered_with_a_server_or_gateway_error_says_what_a_lost_one_does() {
        let lost = each_create(&creating_server(None).await).await;
        for status in GATEWAY_AND_SERVER_ERRORS {
            let errors = each_create(&creating_server(Some(status)).await).await;
            for (error, lost) in errors.into_iter().zip(&lost) {
                assert!(is_unconfirmed(&error), "{status}: {error:#}");
                let lost = lost.to_string();
                assert!(lost.contains(NO_RESPONSE), "{lost}");
                let text = error.to_string();
                assert_eq!(text, lost.replace(NO_RESPONSE, &answered(status)));
                assert!(
                    format!("{error:#}").contains(&format!("HTTP {status}")),
                    "{error:#}"
                );
                assert_commands_parse(&text);
                #[cfg(feature = "mcp")]
                assert!(crate::mcp::error::tool_error(error)
                    .message
                    .starts_with(&text));
            }
        }
    }

    #[tokio::test]
    async fn a_create_answered_with_a_refusal_is_not_said_to_have_happened() {
        for status in [400, 401, 403, 404, 409, 501, 503] {
            for error in each_create(&creating_server(Some(status)).await).await {
                assert!(!is_unconfirmed(&error), "{status}: {error:#}");
            }
        }
    }

    /// As Jira reports them, on a create answered in either way.
    #[tokio::test]
    async fn rejected_jira_credentials_are_a_refusal_whatever_the_status() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(502)
                    .insert_header("X-Seraph-LoginReason", "AUTHENTICATED_FAILED"),
            )
            .mount(&server)
            .await;
        let client = client(&server);
        for error in [
            client
                .add_comment("PROJ-1", &body(), None)
                .await
                .unwrap_err(),
            client
                .create_issue("PROJ", "Task", "S", None, &[])
                .await
                .unwrap_err(),
        ] {
            assert!(!is_unconfirmed(&error), "{error:#}");
            assert!(
                error.to_string().contains("credentials were rejected"),
                "{error:#}"
            );
        }
    }

    #[tokio::test]
    async fn a_draft_upload_answered_with_a_gateway_error_says_the_file_may_be_there() {
        for status in GATEWAY_AND_SERVER_ERRORS {
            let server = MockServer::start().await;
            crate::test_support::mount_page_attachments(&server, "12345", json!([])).await;
            let upload = "/wiki/rest/api/content/12345/child/attachment";
            Mock::given(method("POST"))
                .and(path(upload))
                .and(query_param_is_missing("status"))
                .respond_with(ResponseTemplate::new(404))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/rest/api/content/12345"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"id": "12345", "type": "page", "status": "draft"})),
                )
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path(upload))
                .and(query_param("status", "draft"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, "x").unwrap();
            let error = confluence(&server)
                .upload_attachment("12345", &file, None, None, false)
                .await
                .unwrap_err();
            assert!(is_unconfirmed(&error), "{status}: {error:#}");
        }
    }

    // ── a server that reads the request and hangs up ────────────────────

    /// Reads one request, headers and body, from `socket`.
    async fn read_request(socket: &mut TcpStream) -> String {
        let mut read = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let text = String::from_utf8_lossy(&read).into_owned();
            let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                let length = head
                    .lines()
                    .filter_map(|line| line.split_once(':'))
                    .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                    .map_or(0, |(_, value)| value.trim().parse::<usize>().unwrap());
                body.len() >= length
            });
            if whole {
                return text;
            }
            let count = socket.read(&mut chunk).await.unwrap();
            assert!(count > 0, "the request ended early: {text}");
            read.extend_from_slice(&chunk[..count]);
        }
    }

    #[tokio::test]
    async fn a_create_on_a_reused_connection_that_hangs_up_is_sent_once() {
        let test = async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(read_request(&mut socket).await.starts_with("GET "));
                socket
                    .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n{}")
                    .await
                    .unwrap();
                assert!(read_request(&mut socket).await.starts_with("POST "));
                drop(socket);
            };
            let client = AtlassianClient::new(&url, "user@example.com", "token").unwrap();
            let sent = async {
                let response = client.get_json(&format!("{url}/x")).await.unwrap();
                response.bytes().await.unwrap();
                client.add_comment("PROJ-1", &body(), None).await
            };
            let ((), result) = tokio::join!(server, sent);
            assert!(is_unconfirmed(&result.unwrap_err()));
            // A second send would have opened another connection.
            let again = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
            assert!(again.is_err(), "the create was sent again");
        };
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test timed out");
    }

    /// The error of creating a version against a server that answers
    /// `status` and hangs up part of the way through the body.
    async fn create_with_a_cut_off_response(status: u16) -> anyhow::Error {
        let test = async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_request(&mut socket).await;
                let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 100\r\n\r\n{{");
                socket.write_all(head.as_bytes()).await.unwrap();
            };
            let client = AtlassianClient::new(&url, "user@example.com", "token").unwrap();
            let ((), result) = tokio::join!(server, client.create_component("PROJ", "API", None));
            result.unwrap_err()
        };
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test timed out")
    }

    #[tokio::test]
    async fn a_success_cut_off_part_way_says_the_thing_may_exist() {
        let error = create_with_a_cut_off_response(201).await;
        assert!(is_unconfirmed(&error), "{error:#}");
        assert!(
            error.to_string().starts_with(
                "The component \"API\" may have been created in project PROJ: Atlassian \
                 answered with success, but the response could not be read."
            ),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_gateway_error_cut_off_part_way_says_the_thing_may_exist() {
        let error = create_with_a_cut_off_response(502).await;
        assert!(is_unconfirmed(&error), "{error:#}");
        assert_eq!(
            format!("{error:#}").split(": error").next().unwrap(),
            format!(
                "The component \"API\" may have been created in project PROJ{}with `jira \
                 component list --project PROJ` (MCP: `jira_component_list`): Failed to read \
                 the HTTP 502 response to the POST request to Atlassian API",
                answered(502)
            )
        );
    }

    #[tokio::test]
    async fn a_refusal_cut_off_part_way_is_not_said_to_have_happened() {
        let error = create_with_a_cut_off_response(400).await;
        assert!(!is_unconfirmed(&error), "{error:#}");
        assert_eq!(
            error.to_string(),
            "Failed to read the HTTP 400 response to the POST request to Atlassian API"
        );
    }

    #[tokio::test]
    async fn a_success_that_cannot_be_read_says_the_thing_may_exist() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(201).set_body_string("<html>"))
            .mount(&server)
            .await;
        let client = client(&server);
        let api = confluence(&server);
        for error in [
            client
                .create_issue("PROJ", "Task", "S", None, &[])
                .await
                .unwrap_err(),
            client
                .create_sprint(7, "Sprint 1", None, None, None)
                .await
                .unwrap_err(),
            client
                .create_project_version("PROJ", "1.0", None, None, None, false, false)
                .await
                .unwrap_err(),
            client
                .create_filter("Bugs", "type = Bug", None, false, &[], &[])
                .await
                .unwrap_err(),
            client
                .create_remote_issue_link("PROJ-1", "https://example.com", "t", None, None, None)
                .await
                .unwrap_err(),
            api.create_folder(&folder(None)).await.unwrap_err(),
            api.copy_page(
                "12345",
                &CopyDestination::ParentPage("100".to_string()),
                "Copy",
                CopyOptions::default(),
            )
            .await
            .unwrap_err(),
        ] {
            assert!(is_unconfirmed(&error), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("Atlassian answered with success"),
                "{error:#}"
            );
        }
    }

    // ── each Jira create ────────────────────────────────────────────────

    #[tokio::test]
    async fn a_lost_issue_create_says_how_to_look_for_the_issue() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issue").await;
        assert_unconfirmed(
            client(&server)
                .create_issue("PROJ", "Task", "Fix it", None, &[])
                .await,
            "The issue \"Fix it\" may have been created in project PROJ",
            "with `jira search --jql 'project = \"PROJ\" ORDER BY created DESC'` (MCP: \
             `jira_search` with that `jql`), where a new issue can take a moment to appear",
        );
    }

    #[tokio::test]
    async fn a_lost_comment_or_worklog_says_how_to_list_them() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issue/PROJ-1/comment").await;
        drop_post(&server, "/rest/api/3/issue/PROJ-1/worklog").await;
        let client = client(&server);
        assert_unconfirmed(
            client.add_comment("PROJ-1", &body(), None).await,
            "The comment may have been added to PROJ-1",
            "with `jira comment list PROJ-1` (MCP: `jira_comment` with `action: list`)",
        );
        assert_unconfirmed(
            client
                .add_worklog("PROJ-1", "1h", None, None, &WorklogWriteOptions::default())
                .await,
            "The worklog may have been added to PROJ-1",
            "with `jira worklog list PROJ-1 --limit 0` (MCP: `jira_worklog_list` with \
             `limit: 0`)",
        );
    }

    /// The link itself can be asked for again, but its comment would be added
    /// again (rust-works/jiraiya#766).
    #[tokio::test]
    async fn a_lost_link_with_a_comment_says_how_to_list_the_comments() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issueLink").await;
        assert_unconfirmed(
            client(&server)
                .create_issue_link_with_comment("Blocks", "PROJ-1", "PROJ-2", &body())
                .await,
            "The comment may have been added to PROJ-1, with the link",
            "with `jira comment list PROJ-1` (MCP: `jira_comment` with `action: list`)",
        );
    }

    #[tokio::test]
    async fn a_link_with_a_comment_answered_with_a_server_error_may_have_added_it() {
        for status in GATEWAY_AND_SERVER_ERRORS {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status))
                .expect(1)
                .mount(&server)
                .await;
            let error = client(&server)
                .create_issue_link_with_comment("Blocks", "PROJ-1", "PROJ-2", &body())
                .await
                .unwrap_err();
            assert!(is_unconfirmed(&error), "{status}: {error:#}");
            assert!(
                error.to_string().starts_with(&format!(
                    "The comment may have been added to PROJ-1, with the link{}",
                    answered(status)
                )),
                "{status}: {error}"
            );
        }
    }

    /// Jira was seen to create the link when it refused its comment with
    /// `400`, which is no less true when the body of that answer is lost.
    #[tokio::test]
    async fn a_refused_link_comment_whose_body_was_lost_says_the_link_may_exist() {
        let test = async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                read_request(&mut socket).await;
                socket
                    .write_all(b"HTTP/1.1 400 X\r\ncontent-length: 100\r\n\r\n{")
                    .await
                    .unwrap();
            };
            let client = AtlassianClient::new(&url, "user@example.com", "token").unwrap();
            let content = body();
            let sent =
                client.create_issue_link_with_comment("Blocks", "PROJ-1", "PROJ-2", &content);
            let ((), result) = tokio::join!(server, sent);
            let error = result.unwrap_err();
            assert!(!is_unconfirmed(&error), "{error:#}");
            assert!(
                error
                    .to_string()
                    .starts_with("the comment was not added, but Jira may have created the link"),
                "{error:#}"
            );
        };
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test timed out");
    }

    /// Asking again for a link alone makes no second one, so its failure is
    /// reported as it was.
    #[tokio::test]
    async fn a_lost_link_without_a_comment_is_reported_as_it_was() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issueLink").await;
        let error = client(&server)
            .create_issue_link("Blocks", "PROJ-1", "PROJ-2")
            .await
            .unwrap_err();
        assert!(!is_unconfirmed(&error), "{error:#}");
    }

    /// An internal comment has its own words for a request Jira did not
    /// confirm (rust-works/jiraiya#757), which name the same check.
    #[tokio::test]
    async fn a_lost_internal_comment_says_how_to_list_the_comments() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/servicedeskapi/request/SD-1/comment").await;
        let error = client(&server)
            .add_internal_comment("SD-1", "note")
            .await
            .unwrap_err();
        let text = error.to_string();
        assert_eq!(
            text,
            "Jira did not confirm the internal comment on SD-1: check the issue before adding \
             it again, with `jira comment list SD-1` (MCP: `jira_comment` with `action: list`). \
             No public comment was posted in its place"
        );
        assert_commands_parse(&text);
        #[cfg(feature = "mcp")]
        assert_tools_exist(&text);
    }

    #[tokio::test]
    async fn a_lost_sprint_close_or_swap_says_how_to_check_it() {
        let server = crate::test_support::sprint::closing_site().await;
        drop_post(&server, "/rest/agile/1.0/sprint/1").await;
        drop_post(&server, "/rest/agile/1.0/sprint/1/swap").await;
        let client = client(&server);
        let plan = client
            .plan_sprint_close(1, None, SprintDestination::Next)
            .await
            .unwrap();
        // So that no `JIRAIYA_INSTANCE` another test sets gets into the text.
        let unselected = CallTarget::default;
        assert_unconfirmed(
            with_call_target(unselected(), client.close_sprint(&plan)).await,
            "Sprint 1 may have been closed, and none of its open issues were moved",
            "with `jira sprint read --sprint-id 1` (MCP: `jira_sprint_read` with `sprint_id: \
             1`). If it is closed, its open issues are in the backlog: move them with `jira \
             sprint add --sprint-id 2 --issues P-1` (MCP: `jira_sprint_add` with `sprint_id: 2` \
             and `issue_keys`)",
        );
        assert_unconfirmed(
            with_call_target(unselected(), client.swap_sprints(1, 2)).await,
            "Sprints 1 and 2 may have been swapped",
            "with `jira sprint list --board-id 3 --state active,future --limit 0` (MCP: \
             `jira_sprint_list` with `board_id: 3`, `state: active,future` and `limit: 0`), \
             since swapping them again would put them back",
        );
    }

    #[tokio::test]
    async fn a_lost_move_of_a_closed_sprints_issues_says_they_may_have_moved() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .mount(&server)
            .await;
        drop_post(&server, "/rest/agile/1.0/sprint/2/issue").await;
        // The selection a caller made goes on every command it is told to run.
        let target = CallTarget {
            profile: Some("work".to_string()),
            instance: Some("https://x.atlassian.net".to_string()),
            ..CallTarget::default()
        };
        let plan = SprintClosePlan {
            sprint_id: 1,
            name: "One".to_string(),
            board_id: 3,
            move_to: Some(SprintCloseTarget::Sprint {
                sprint_id: 2,
                name: "Two".to_string(),
            }),
            open_issues: vec!["P-1".to_string()],
            completed_issues: Vec::new(),
            subtasks_moving_with_parent: Vec::new(),
            subtasks_staying: Vec::new(),
        };
        assert_unconfirmed(
            with_call_target(target, client(&server).close_sprint(&plan)).await,
            "Sprint 1 is closed, and some or all of its open issues may have been moved to \
             sprint 2",
            "which of them sprint 2 holds, with `jira sprint issues --sprint-id 2 --limit 0 \
             --instance https://x.atlassian.net --profile work` (MCP: `jira_sprint_issues` with \
             `sprint_id: 2` and `limit: 0`, with the same `instance` and `profile`). The others \
             are in the backlog: move them with `jira sprint add --sprint-id 2 --issues P-1 \
             --instance https://x.atlassian.net --profile work` (MCP: `jira_sprint_add` with \
             `sprint_id: 2` and `issue_keys`, with the same `instance` and `profile`)",
        );
    }

    #[tokio::test]
    async fn a_lost_sprint_version_component_or_filter_says_how_to_list_them() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/agile/1.0/sprint").await;
        drop_post(&server, "/rest/api/3/version").await;
        drop_post(&server, "/rest/api/3/component").await;
        drop_post(&server, "/rest/api/3/filter").await;
        let client = client(&server);
        assert_unconfirmed(
            client.create_sprint(7, "Sprint 1", None, None, None).await,
            "The sprint \"Sprint 1\" may have been created on board 7",
            "with `jira sprint list --board-id 7 --state future --limit 0` (MCP: \
             `jira_sprint_list` with `board_id: 7`, `state: future` and `limit: 0`)",
        );
        assert_unconfirmed(
            client
                .create_project_version("PROJ", "1.0", None, None, None, false, false)
                .await,
            "The version \"1.0\" may have been created in project PROJ",
            "with `jira version list --project PROJ` (MCP: `jira_version_list`)",
        );
        assert_unconfirmed(
            client.create_component("PROJ", "API", None).await,
            "The component \"API\" may have been created in project PROJ",
            "with `jira component list --project PROJ` (MCP: `jira_component_list`)",
        );
        assert_unconfirmed(
            client
                .create_filter("Bugs", "type = Bug", None, false, &[], &[])
                .await,
            "The filter \"Bugs\" may have been created",
            "with `jira filter list --mine --limit 0` (MCP: `jira_filter_list` with \
             `mine: true` and `limit: 0`)",
        );
    }

    #[tokio::test]
    async fn on_server_or_data_center_a_lost_worklog_or_filter_is_looked_for_in_jira() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/2/issue/PROJ-1/worklog").await;
        drop_post(&server, "/rest/api/2/filter").await;
        let client = crate::test_support::pat_client(&server.uri());
        assert_unconfirmed(
            client
                .add_worklog("PROJ-1", "1h", None, None, &WorklogWriteOptions::default())
                .await,
            "The worklog may have been added to PROJ-1",
            "the worklogs of PROJ-1 in Jira, as jiraiya cannot list them on Server/Data Center",
        );
        assert_unconfirmed(
            client
                .create_filter("Bugs", "type = Bug", None, false, &[], &[])
                .await,
            "The filter \"Bugs\" may have been created",
            "your filters in Jira, as jiraiya cannot list them on Server/Data Center",
        );
    }

    #[tokio::test]
    async fn a_lost_remote_link_or_attachment_says_how_to_list_them() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issue/PROJ-1/remotelink").await;
        drop_post(&server, "/rest/api/3/issue/PROJ-1/attachments").await;
        let client = client(&server);
        assert_unconfirmed(
            client
                .create_remote_issue_link("PROJ-1", "https://example.com", "t", None, None, None)
                .await,
            "The remote link to \"https://example.com\" may have been added to PROJ-1",
            "with `jira link remote list PROJ-1` (MCP: `jira_link_remote_list`)",
        );
        let dir = tempfile::tempdir().unwrap();
        let files = [dir.path().join("a.txt"), dir.path().join("b.txt")];
        for file in &files {
            std::fs::write(file, "x").unwrap();
        }
        assert_unconfirmed(
            client.upload_attachments("PROJ-1", &files).await,
            "The attachment(s) \"a.txt\", \"b.txt\" may have been added to PROJ-1",
            "with `jira attachment list PROJ-1` (MCP: `jira_attachment_list`)",
        );
    }

    #[tokio::test]
    async fn a_remote_link_with_a_global_id_can_be_repeated_so_is_reported_as_it_was() {
        for answer in [
            None,
            Some(ResponseTemplate::new(200).set_body_string("<html>")),
            Some(ResponseTemplate::new(502)),
        ] {
            let server = MockServer::start().await;
            let post = Mock::given(method("POST"));
            let mock = match answer {
                Some(answer) => post.respond_with(answer),
                None => post.respond_with_err(|_: &Request| {
                    io::Error::from(io::ErrorKind::ConnectionReset)
                }),
            };
            mock.expect(1).mount(&server).await;
            let error = client(&server)
                .create_remote_issue_link(
                    "PROJ-1",
                    "https://example.com",
                    "t",
                    None,
                    None,
                    Some("id"),
                )
                .await
                .unwrap_err();
            assert!(!is_unconfirmed(&error), "{error:#}");
        }
    }

    #[tokio::test]
    async fn a_bulk_create_marks_an_issue_answered_with_a_gateway_error() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue"))
            .respond_with(ResponseTemplate::new(502))
            .expect(1)
            .mount(&server)
            .await;
        let spec = BulkIssueSpec {
            project: "PROJ".to_string(),
            summary: "One".to_string(),
            description: None,
            issue_type: None,
            alias: None,
        };
        let report = run_bulk_create(&client(&server), &[spec], &[], false).await;
        assert_eq!(report.may_exist(), 1);
    }

    #[tokio::test]
    async fn a_bulk_create_marks_the_issue_that_may_exist() {
        let server = MockServer::start().await;
        drop_post(&server, "/rest/api/3/issue").await;
        let spec = |summary: &str, alias: &str| BulkIssueSpec {
            project: "PROJ".to_string(),
            summary: summary.to_string(),
            description: None,
            issue_type: None,
            alias: Some(alias.to_string()),
        };
        let link = BulkLinkSpec {
            link_type: "Blocks".to_string(),
            inward: "a".to_string(),
            outward: "PROJ-2".to_string(),
        };
        let report = run_bulk_create(&client(&server), &[spec("One", "a")], &[link], false).await;
        assert!(report.issues[0].may_exist);
        assert_eq!(report.may_exist(), 1);
        assert!(report.issues[0]
            .error
            .as_deref()
            .unwrap()
            .starts_with("The issue \"One\" may have been created in project PROJ"));
        assert_eq!(
            report.links[0].error.as_deref(),
            Some("skipped: alias \"a\" may or may not have been created")
        );
        let yaml = serde_norway::to_string(&report).unwrap();
        assert!(yaml.contains("may_exist: true"), "{yaml}");
    }

    // ── each Confluence create ──────────────────────────────────────────

    fn folder(parent: Option<&str>) -> NewFolder {
        NewFolder {
            space_key: "ENG".to_string(),
            space_id: "98765".to_string(),
            title: "Plans".to_string(),
            parent_id: parent.map(str::to_string),
        }
    }

    #[tokio::test]
    async fn a_lost_folder_create_says_where_to_look_for_the_folder() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(NewFolder::PATH))
            .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            .expect(2)
            .mount(&server)
            .await;
        let api = confluence(&server);
        for (parent, check) in [
            (
                Some("100"),
                "with `confluence children 100` (MCP: `confluence_children`)",
            ),
            (
                None,
                "under the space's home page with `confluence children --space ENG --recursive \
                 --max-depth 2` (MCP: `confluence_children` with `recursive: true` and \
                 `max_depth: 2`)",
            ),
        ] {
            let error = api.create_folder(&folder(parent)).await.unwrap_err();
            assert!(
                format!("{error:#}").contains("Failed to send Confluence folder create request"),
                "{error:#}"
            );
            assert_unconfirmed::<()>(
                Err(error),
                "The folder \"Plans\" may have been created in space ENG",
                check,
            );
        }
    }

    #[tokio::test]
    async fn a_lost_page_blog_post_or_draft_create_says_how_to_look_for_it() {
        let server = MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        crate::test_support::mount_blog_title_lookup(&server, "98765", json!([])).await;
        for collection in ["pages", "blogposts"] {
            Mock::given(method("POST"))
                .and(path(format!("/wiki/api/v2/{collection}")))
                .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
                .expect(2)
                .mount(&server)
                .await;
        }
        let api = confluence(&server);
        let drafts = "among your drafts in Confluence, as jiraiya cannot list drafts";
        for (content_type, status, outcome, check) in [
            (
                ConfluenceContentType::Page,
                PageStatus::Current,
                "The page \"Notes\" may have been created in space ENG",
                "with `confluence space pages ENG --sort=-created-date` (MCP: \
                 `confluence_space_pages` with `sort: -created-date`)",
            ),
            (
                ConfluenceContentType::BlogPost,
                PageStatus::Current,
                "The blog post \"Notes\" may have been created in space ENG",
                "with `confluence blog list --space ENG --sort=-created-date` (MCP: \
                 `confluence_blog_list` with `space: ENG` and `sort: -created-date`)",
            ),
            (
                ConfluenceContentType::Page,
                PageStatus::Draft,
                "The draft page \"Notes\" may have been created in space ENG",
                drafts,
            ),
            (
                ConfluenceContentType::BlogPost,
                PageStatus::Draft,
                "The draft blog post \"Notes\" may have been created in space ENG",
                drafts,
            ),
        ] {
            let result = api
                .create_content(content_type, "ENG", "Notes", &body(), None, status)
                .await;
            assert_unconfirmed(result, outcome, check);
        }
    }

    #[tokio::test]
    async fn a_create_whose_check_gets_no_response_is_reported_as_it_was() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            .mount(&server)
            .await;
        let error = confluence(&server)
            .create_content(
                ConfluenceContentType::Page,
                "ENG",
                "Notes",
                &body(),
                None,
                PageStatus::Current,
            )
            .await
            .unwrap_err();
        assert!(!is_unconfirmed(&error), "{error:#}");
    }

    #[tokio::test]
    async fn a_lost_footer_or_inline_comment_says_how_to_list_them() {
        let server = MockServer::start().await;
        for collection in ["footer-comments", "inline-comments"] {
            Mock::given(method("POST"))
                .and(path(format!("/wiki/api/v2/{collection}")))
                .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
                .expect(2)
                .mount(&server)
                .await;
        }
        let api = confluence(&server);
        let anchor = InlineAnchor {
            text: "word".to_string(),
            match_count: 1,
            match_index: 0,
        };
        for (content_type, noun, flag, param) in [
            (ConfluenceContentType::Page, "page", "", ""),
            (
                ConfluenceContentType::BlogPost,
                "blog post",
                " --blog",
                "`blog: true`, ",
            ),
        ] {
            let check = |kind: &str| {
                format!(
                    "with `confluence comment list 12345{flag} --kind {kind} --limit 0` (MCP: \
                     `confluence_comment_list` with {param}`kind: {kind}` and `limit: 0`)"
                )
            };
            assert_unconfirmed(
                api.add_comment_to(content_type, "12345", &body()).await,
                &format!("The footer comment may have been added to {noun} 12345"),
                &check("footer"),
            );
            assert_unconfirmed(
                api.add_inline_comment_to(content_type, "12345", &body(), &anchor)
                    .await,
                &format!("The inline comment may have been added to {noun} 12345"),
                &check("inline"),
            );
        }
    }

    #[tokio::test]
    async fn a_lost_reply_says_how_to_list_the_replies_of_its_thread() {
        let server = MockServer::start().await;
        for (collection, id, parent) in [
            ("footer-comments", "555", None),
            ("inline-comments", "556", Some("500")),
            ("inline-comments", "500", None),
        ] {
            Mock::given(method("GET"))
                .and(path(format!("/wiki/api/v2/{collection}/{id}")))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": id, "version": {"number": 1}, "parentCommentId": parent,
                })))
                .mount(&server)
                .await;
        }
        drop_post(&server, "/wiki/api/v2/footer-comments").await;
        drop_post(&server, "/wiki/api/v2/inline-comments").await;
        let api = confluence(&server);
        for (asked, kind, thread) in [
            ("555", CommentKind::Footer, "555"),
            ("556", CommentKind::Inline, "500"),
        ] {
            assert_unconfirmed(
                api.add_comment_reply(asked, kind, &body()).await,
                &format!("The reply to comment {asked} may have been added"),
                &format!(
                    "with `confluence comment replies {thread} --kind {kind} --limit 0` (MCP: \
                     `confluence_comment_replies` with `kind: {kind}` and `limit: 0`)"
                ),
            );
        }
    }

    #[tokio::test]
    async fn a_lost_page_copy_says_where_to_look_for_the_copy() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/copy"))
            .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            .expect(2)
            .mount(&server)
            .await;
        drop_post(&server, "/wiki/rest/api/content/12345/pagehierarchy/copy").await;
        let api = confluence(&server);
        for (destination, check) in [
            (
                CopyDestination::ParentPage("100".to_string()),
                "with `confluence children 100` (MCP: `confluence_children`)",
            ),
            (
                CopyDestination::Space("ENG".to_string()),
                "with `confluence space pages ENG --sort=-created-date` (MCP: \
                 `confluence_space_pages` with `sort: -created-date`)",
            ),
        ] {
            assert_unconfirmed(
                api.copy_page("12345", &destination, "Copy", CopyOptions::default())
                    .await,
                "The copy \"Copy\" of page 12345 may have been made",
                check,
            );
        }
        assert_unconfirmed(
            api.copy_page_hierarchy(
                "12345",
                "100",
                CopyOptions::default(),
                &TitleOptions::default(),
            )
            .await,
            "The copy of page 12345 and its descendants may have been started",
            "what is under 100 with `confluence children 100 --recursive` (MCP: \
             `confluence_children` with `recursive: true`); Confluence copies in the background, \
             so it may still be adding pages",
        );
    }

    #[tokio::test]
    async fn a_lost_attachment_upload_says_how_to_list_the_attachments() {
        let server = MockServer::start().await;
        crate::test_support::mount_page_attachments(&server, "12345", json!([])).await;
        drop_post(&server, "/wiki/rest/api/content/12345/child/attachment").await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        assert_unconfirmed(
            confluence(&server)
                .upload_attachment("12345", &file, None, None, false)
                .await,
            "The attachment \"a.txt\" may have been uploaded to content 12345",
            "with `confluence attachment list 12345 --limit 0` (MCP: \
             `confluence_attachment_list` with `limit: 0`)",
        );
    }

    #[tokio::test]
    async fn a_lost_upload_to_a_draft_or_an_unread_one_says_the_file_may_be_there() {
        for answer in [None, Some(json!({"results": []})), Some(json!("?"))] {
            let server = MockServer::start().await;
            crate::test_support::mount_page_attachments(&server, "12345", json!([])).await;
            let upload = "/wiki/rest/api/content/12345/child/attachment";
            Mock::given(method("POST"))
                .and(path(upload))
                .and(query_param_is_missing("status"))
                .respond_with(ResponseTemplate::new(404))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/wiki/rest/api/content/12345"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(json!({"id": "12345", "type": "page", "status": "draft"})),
                )
                .mount(&server)
                .await;
            let post = Mock::given(method("POST"))
                .and(path(upload))
                .and(query_param("status", "draft"));
            let mock = match &answer {
                Some(answer) => post.respond_with(ResponseTemplate::new(200).set_body_json(answer)),
                None => post.respond_with_err(|_: &Request| {
                    io::Error::from(io::ErrorKind::ConnectionReset)
                }),
            };
            mock.expect(1).mount(&server).await;
            let dir = tempfile::tempdir().unwrap();
            let file = dir.path().join("a.txt");
            std::fs::write(&file, "x").unwrap();
            let error = confluence(&server)
                .upload_attachment("12345", &file, None, None, false)
                .await
                .unwrap_err();
            assert!(is_unconfirmed(&error), "{error:#}");
        }
    }

    #[tokio::test]
    async fn a_lost_attachment_version_says_how_to_read_the_version() {
        let server = MockServer::start().await;
        crate::test_support::mount_attachment_on_page(&server, "att7", "12345", "a.txt").await;
        drop_post(
            &server,
            "/wiki/rest/api/content/12345/child/attachment/att7/data",
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.txt");
        std::fs::write(&file, "x").unwrap();
        assert_unconfirmed(
            confluence(&server)
                .update_attachment("12345", "att7", &file, None, None, false)
                .await,
            "A new version of attachment att7 on content 12345 may have been uploaded",
            "its version with `confluence attachment list 12345 --limit 0 -o yaml` (MCP: \
             `confluence_attachment_list` with `limit: 0`)",
        );
    }

    #[tokio::test]
    async fn a_lost_space_create_or_delete_says_how_to_check_the_space() {
        let server = MockServer::start().await;
        drop_post(&server, crate::atlassian::confluence_api::CREATE_SPACE_PATH).await;
        Mock::given(method("DELETE"))
            .and(path("/wiki/rest/api/space/ENG"))
            .respond_with_err(|_: &Request| io::Error::from(io::ErrorKind::ConnectionReset))
            .expect(1)
            .mount(&server)
            .await;
        let api = confluence(&server);
        let new = crate::atlassian::confluence_api::NewSpace {
            key: "ENG".to_string(),
            name: "Engineering".to_string(),
            description: None,
            private: false,
        };
        assert_unconfirmed(
            api.create_space(&new).await,
            "The space \"Engineering\" (key ENG) may have been created",
            "with `confluence space get ENG` (MCP: `confluence_space_get` with `space: ENG`)",
        );

        let delete_plan = crate::atlassian::confluence_api::SpaceDeletePlan {
            space: crate::atlassian::confluence_types::SavedSpace {
                space: crate::atlassian::confluence_types::ConfluenceSpace {
                    id: "98".to_string(),
                    key: "ENG".to_string(),
                    name: "Engineering".to_string(),
                    type_: "global".to_string(),
                    status: "current".to_string(),
                    homepage_id: None,
                },
                description: None,
                url: None,
            },
        };
        assert_unconfirmed(
            api.send_space_delete(&delete_plan).await,
            "Deleting space ENG (\"Engineering\") may have been started",
            "whether it is still there with `confluence space get ENG` (MCP: \
             `confluence_space_get` with `space: ENG`); Confluence deletes spaces in the \
             background",
        );
    }

    // ── writes that are not creates (rust-works/jiraiya#786) ────────────

    /// A server with the reads a version restore is planned from, which
    /// answers every `POST` and `DELETE` with `answer`, and hangs up on one
    /// without an answer.
    async fn writing_server(answer: Option<ResponseTemplate>) -> MockServer {
        let server = MockServer::start().await;
        for at in ["/wiki/api/v2/pages/12345", "/wiki/api/v2/blogposts/777"] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "id": at.rsplit('/').next().unwrap(), "title": "Plan", "status": "current",
                    "spaceId": "1", "version": {"number": 4},
                })))
                .mount(&server)
                .await;
        }
        for verb in ["POST", "DELETE"] {
            let write = Mock::given(method(verb));
            match answer.clone() {
                Some(answer) => write.respond_with(answer),
                None => write.respond_with_err(|_: &Request| {
                    io::Error::from(io::ErrorKind::ConnectionReset)
                }),
            }
            .mount(&server)
            .await;
        }
        server
    }

    /// One failed write: its error, what it may have done and what to check.
    struct Failed {
        error: anyhow::Error,
        outcome: String,
        check: String,
    }

    fn notification() -> JiraNotification {
        let to = NotifyRecipients::new(&[NotifyRole::Reporter], &[], &[]);
        JiraNotification::from_jfm("Ready", "Please look.", to).unwrap()
    }

    /// The body of each bulk operation, naming `A-1` and `A-2`.
    fn bulk_submits() -> [(BulkOperation, serde_json::Value); 6] {
        let keys = ["A-1".to_string(), "A-2".to_string()];
        let transition = PlannedTransition {
            transition_id: "31".to_string(),
            transition_name: "Done".to_string(),
            issues: keys.to_vec(),
        };
        [
            (
                BulkOperation::Move,
                move_request_body(&keys, "B", "10001", None, &MoveMappings::default(), true)
                    .unwrap(),
            ),
            (
                BulkOperation::Transition,
                transition_request_body(&[transition], true),
            ),
            (
                BulkOperation::Edit,
                edit_request_body(&keys, &json!({}), &["labels".to_string()], true),
            ),
            (BulkOperation::Delete, delete_request_body(&keys, true)),
            (BulkOperation::Watch, watch_request_body(&keys)),
            (BulkOperation::Unwatch, watch_request_body(&keys)),
        ]
    }

    /// What each bulk operation of [`bulk_submits`] says to check.
    fn bulk_check(operation: BulkOperation) -> String {
        let check = match operation {
            BulkOperation::Move => {
                "where each issue is now, such as with `jira read A-1` (MCP: `jira_read`), \
                 which reads a moved issue by its old key too"
            }
            BulkOperation::Transition => {
                "each issue's status, such as with `jira read A-1` (MCP: `jira_read`)"
            }
            BulkOperation::Edit => {
                "each issue's history, such as with `jira changelog A-1 --limit 0` (MCP: \
                 `jira_changelog` with `limit: 0`)"
            }
            BulkOperation::Delete => {
                "whether each issue is still there, such as with `jira read A-1` (MCP: \
                 `jira_read`)"
            }
            BulkOperation::Watch | BulkOperation::Unwatch => {
                "each issue's watchers, such as with `jira watcher list A-1` (MCP: \
                 `jira_watcher_list`)"
            }
        };
        format!("{check}. Jira runs a bulk operation in the background, so allow it time")
    }

    /// Each write of rust-works/jiraiya#786, failing against `server`.
    async fn each_repeatable_write(server: &MockServer) -> Vec<Failed> {
        let client = client(server);
        let api = confluence(server);
        let mut failed = vec![Failed {
            error: client
                .notify_issue("PROJ-1", &notification())
                .await
                .unwrap_err(),
            outcome: "The notification about PROJ-1 may have been sent".to_string(),
            check: "with one of its recipients whether the email arrived, allowing time for \
                    Jira's mail queue: Jira adds nothing to the issue and leaves you out of \
                    your own notification, so jiraiya cannot look it up"
                .to_string(),
        }];
        for (content_type, id, noun, flag, param) in [
            (ConfluenceContentType::Page, "12345", "page", "", ""),
            (
                ConfluenceContentType::BlogPost,
                "777",
                "blog post",
                " --blog",
                " with `blog: true`",
            ),
        ] {
            let restore = api
                .plan_version_restore_of(content_type, id, 2, None, false, None)
                .await
                .unwrap();
            failed.push(Failed {
                error: api.send_version_restore(&restore).await.unwrap_err(),
                outcome: format!("Version 2 of {noun} {id} may have been restored"),
                check: format!(
                    "with `confluence history {id}{flag}` (MCP: `confluence_history`{param}) \
                     for a version after 4, and its author and message: another edit makes one \
                     too"
                ),
            });
        }
        for (operation, body) in bulk_submits() {
            failed.push(Failed {
                error: client
                    .submit_bulk_operation(operation, &body)
                    .await
                    .unwrap_err(),
                outcome: format!(
                    "The bulk {} of A-1, A-2 may have been submitted",
                    operation.noun()
                ),
                check: bulk_check(operation),
            });
        }
        let field = [("customfield_10010".to_string(), "10001".to_string())];
        for (fix, affected, fields) in [
            (Some("10001"), None, &[][..]),
            (None, Some("10001"), &[][..]),
            (None, None, &field[..]),
        ] {
            failed.push(Failed {
                error: client
                    .delete_project_version("10000", fix, affected, fields)
                    .await
                    .unwrap_err(),
                outcome: DELETED_VERSION.to_string(),
                check: DELETED_VERSION_CHECK.to_string(),
            });
        }
        failed
    }

    const DELETED_VERSION: &str =
        "Version 10000 may have been deleted, with its issues moved as asked";

    const DELETED_VERSION_CHECK: &str = "with `jira version show 10000` (MCP: \
                                         `jira_version_get`), which finds no version once it \
                                         is deleted";

    /// How many `POST`s and `DELETE`s `server` was sent.
    async fn writes_sent(server: &MockServer) -> usize {
        let requests = server.received_requests().await.unwrap();
        requests
            .iter()
            .filter(|request| request.method.as_str() != "GET")
            .count()
    }

    #[tokio::test]
    async fn a_lost_repeatable_write_says_it_may_have_happened_and_is_sent_once() {
        let server = writing_server(None).await;
        let failed = each_repeatable_write(&server).await;
        assert_eq!(writes_sent(&server).await, failed.len());
        for Failed {
            error,
            outcome,
            check,
        } in failed
        {
            assert_unconfirmed::<()>(Err(error), &outcome, &check);
        }
    }

    #[tokio::test]
    async fn a_repeatable_write_answered_with_a_server_error_says_what_a_lost_one_does() {
        for status in GATEWAY_AND_SERVER_ERRORS {
            let answer = ResponseTemplate::new(status).insert_header("Retry-After", "0");
            let server = writing_server(Some(answer)).await;
            let failed = each_repeatable_write(&server).await;
            assert_eq!(writes_sent(&server).await, failed.len(), "{status}");
            for Failed {
                error,
                outcome,
                check,
            } in failed
            {
                assert!(is_unconfirmed(&error), "{error:#}");
                let text = error.to_string();
                assert_eq!(text, format!("{outcome}{}{check}", answered(status)));
                assert_commands_parse(&text);
                #[cfg(feature = "mcp")]
                assert_tools_exist(&text);
            }
        }
    }

    #[tokio::test]
    async fn a_refused_repeatable_write_is_not_said_to_have_happened() {
        for status in [400, 401, 403, 404, 409, 429, 501, 503] {
            let mut answer = ResponseTemplate::new(status);
            if status == 429 {
                // Longer than the longest wait, so it is not sent again.
                answer = answer.insert_header("Retry-After", "86400");
            }
            let server = writing_server(Some(answer)).await;
            for Failed { error, .. } in each_repeatable_write(&server).await {
                assert!(!is_unconfirmed(&error), "{status}: {error:#}");
            }
        }
    }

    #[tokio::test]
    async fn an_unreadable_success_of_a_restore_or_bulk_submit_says_it_may_have_happened() {
        let server =
            writing_server(Some(ResponseTemplate::new(200).set_body_string("<html>"))).await;
        let api = confluence(&server);
        let restore = api
            .plan_version_restore("12345", 2, None, false)
            .await
            .unwrap();
        let mut errors = vec![api.send_version_restore(&restore).await.unwrap_err()];
        let client = client(&server);
        for (operation, body) in bulk_submits() {
            errors.push(
                client
                    .submit_bulk_operation(operation, &body)
                    .await
                    .unwrap_err(),
            );
        }
        for error in errors {
            assert!(is_unconfirmed(&error), "{error:#}");
            assert!(
                error
                    .to_string()
                    .contains("Atlassian answered with success"),
                "{error:#}"
            );
        }
    }

    /// Server and Data Center delete a version with a `DELETE`.
    #[tokio::test]
    async fn on_server_or_data_center_a_lost_version_delete_with_moves_says_so_too() {
        let server = writing_server(None).await;
        assert_unconfirmed(
            crate::test_support::pat_client(&server.uri())
                .delete_project_version("10000", Some("10001"), None, &[])
                .await,
            DELETED_VERSION,
            DELETED_VERSION_CHECK,
        );
    }

    /// A delete that moves nothing only finds no version the second time, so
    /// its failure is reported as it was.
    #[tokio::test]
    async fn a_version_delete_without_moves_is_reported_as_it_was() {
        for answer in [None, Some(ResponseTemplate::new(502))] {
            let server = writing_server(answer).await;
            for client in [
                client(&server),
                crate::test_support::pat_client(&server.uri()),
            ] {
                let error = client
                    .delete_project_version("10000", None, None, &[])
                    .await
                    .unwrap_err();
                assert!(!is_unconfirmed(&error), "{error:#}");
            }
        }
    }
}
