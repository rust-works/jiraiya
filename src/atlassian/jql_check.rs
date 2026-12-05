//! Checks a JQL query with Jira Cloud's parser before it is searched.
//!
//! Jira Cloud's issue search (`POST /rest/api/3/search/jql`) and its count
//! (`POST /rest/api/3/search/approximate-count`) answer a query that names an
//! unknown field, project or value with no issues, not an error; only a syntax
//! error is refused. A query such as `project = PROJ OR bogus = 1` even returns
//! issues, with the unknown clause dropped. `POST /rest/api/3/jql/parse` with
//! `validation=strict` reports each of these as an error, so
//! [`AtlassianClient::search_issues`] and [`AtlassianClient::count_issues`]
//! ask it first (rust-works/jiraiya#488).
//!
//! Server and Data Center have no parse endpoint, and their search validates
//! the query itself (`validateQuery`, on by default), so nothing is sent there.
//!
//! [`AtlassianClient::check_jql`] asks the same parser about a query on its
//! own, for `jira jql check` and the `jira_jql_check` MCP tool
//! (rust-works/jiraiya#452).

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::jira_deployment::ServerDcGap;

/// The response of `POST /rest/api/3/jql/parse`: one entry per query sent.
#[derive(Debug, Deserialize)]
struct ParsedJqlQueries {
    #[serde(default)]
    queries: Vec<ParsedJqlQuery>,
}

/// One parsed query. `errors` and `warnings` are absent when there are none.
#[derive(Debug, Deserialize)]
struct ParsedJqlQuery {
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    warnings: Vec<String>,
}

/// How `POST /rest/api/3/jql/parse` validates a query.
#[derive(Debug, Clone, Copy)]
enum JqlValidation {
    /// Reports every error, as the check before a search does.
    Strict,
    /// Also reports warnings, such as for a user that does not exist.
    Warn,
}

impl JqlValidation {
    /// The value of the `validation` parameter.
    const fn param(self) -> &'static str {
        match self {
            Self::Strict => "strict",
            Self::Warn => "warn",
        }
    }
}

/// What Jira's parser says of one JQL query.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JqlCheck {
    /// The query that was checked, as it was sent.
    pub query: String,
    /// Whether Jira reported no error, so that a search accepts the query.
    pub valid: bool,
    /// Jira's errors: syntax errors, and unknown fields, values or projects.
    pub errors: Vec<String>,
    /// Jira's warnings, which do not stop a search, other than any also
    /// listed in `errors`.
    pub warnings: Vec<String>,
}

impl AtlassianClient {
    /// Asks Jira Cloud's parser what is wrong with `jql`: the errors a search
    /// would refuse it for (`validation=strict`) and the warnings
    /// `validation=warn` adds.
    ///
    /// Unlike [`Self::validate_jql`], a check that cannot be made is an error,
    /// and an invalid query is reported rather than raised.
    ///
    /// # Errors
    ///
    /// For a blank query, under a personal access token (Server and Data
    /// Center have no parse endpoint), or when either request fails or its
    /// response does not describe the query.
    pub async fn check_jql(&self, jql: &str) -> Result<JqlCheck> {
        self.require_jira_cloud("Checking a JQL query", ServerDcGap::CloudOnly)?;
        if jql.trim().is_empty() {
            bail!("The JQL query is empty, so there is nothing to check");
        }
        let (strict, warn) = tokio::try_join!(
            self.parsed_jql(jql, JqlValidation::Strict),
            self.parsed_jql(jql, JqlValidation::Warn),
        )?;
        let errors = strict.errors;
        let mut warnings = warn.warnings;
        warnings.retain(|warning| !errors.contains(warning));
        Ok(JqlCheck {
            query: jql.to_string(),
            valid: errors.is_empty(),
            errors,
            warnings,
        })
    }

    /// What the parser says of the one query `jql`.
    async fn parsed_jql(&self, jql: &str, validation: JqlValidation) -> Result<ParsedJqlQuery> {
        self.parse_jql(jql, validation)
            .await?
            .queries
            .into_iter()
            .next()
            .context("JIRA's JQL parse response does not describe the query")
    }

    /// `POST /rest/api/3/jql/parse?validation=…` for the one query `jql`.
    async fn parse_jql(&self, jql: &str, validation: JqlValidation) -> Result<ParsedJqlQueries> {
        let url = format!(
            "{}/rest/api/3/jql/parse?validation={}",
            self.instance_url(),
            validation.param()
        );
        let response = self
            .post_json(&url, &serde_json::json!({ "queries": [jql] }))
            .await?;
        Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA JQL parse response",
        )
        .await
    }

    /// Fails with Jira's messages when Jira Cloud's JQL parser reports errors
    /// in `jql`: an unknown field, project or value, an issue or sprint that
    /// does not exist, or a syntax error.
    ///
    /// Sends nothing on Server and Data Center, or for a blank query. When
    /// the check itself fails (the request, or a response it cannot read), it
    /// is skipped with a warning and the search runs as it would without it:
    /// only errors Jira reports for the query fail it. Jira's warnings are
    /// ignored.
    ///
    /// # Errors
    ///
    /// When Jira reports one or more errors in the query.
    pub async fn validate_jql(&self, jql: &str) -> Result<()> {
        if self.auth_mode() == AuthMode::Bearer || jql.trim().is_empty() {
            return Ok(());
        }
        match self.jql_errors(jql).await {
            Ok(errors) if errors.is_empty() => Ok(()),
            Ok(errors) => bail!("Jira rejected the JQL query: {}", errors.join("; ")),
            Err(err) => {
                tracing::warn!(
                    "Could not check the JQL query, so an unknown field, project or value in \
                     it is not reported: {err:#}"
                );
                Ok(())
            }
        }
    }

    /// The errors `POST /rest/api/3/jql/parse?validation=strict` reports for
    /// `jql`.
    async fn jql_errors(&self, jql: &str) -> Result<Vec<String>> {
        Ok(self
            .parse_jql(jql, JqlValidation::Strict)
            .await?
            .queries
            .into_iter()
            .flat_map(|query| query.errors)
            .collect())
    }
}

/// Mocks of the parse endpoint for the tests of the commands and tools that
/// search.
#[cfg(test)]
pub(crate) mod test_support {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Answers every parse with `error`, once, as Jira answers a query naming
    /// an unknown field.
    pub(crate) async fn mount_rejected_jql(server: &MockServer, error: &str) {
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .and(query_param("validation", "strict"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "queries": [{ "query": "", "errors": [error] }]
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Answers the strict parse of any query with `errors`, and the warning
    /// one with `warnings` too, each once.
    pub(crate) async fn mount_jql_check(server: &MockServer, errors: &[&str], warnings: &[&str]) {
        for (validation, warnings) in [("strict", &[][..]), ("warn", warnings)] {
            Mock::given(method("POST"))
                .and(path("/rest/api/3/jql/parse"))
                .and(query_param("validation", validation))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "queries": [{ "query": "", "errors": errors, "warnings": warnings }]
                })))
                .expect(1)
                .mount(server)
                .await;
        }
    }

    /// Fails the test if anything POSTs to `endpoint`: the query was
    /// rejected before it.
    pub(crate) async fn refuse(server: &MockServer, endpoint: &str) {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(server)
            .await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_json, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    /// Answers the parse of `jql` with `errors` (none: a valid query).
    async fn mount_parse(server: &MockServer, jql: &str, errors: &[&str]) {
        let mut query = serde_json::json!({ "query": jql });
        if errors.is_empty() {
            query["structure"] = serde_json::json!({ "where": {} });
        } else {
            query["errors"] = serde_json::json!(errors);
        }
        Mock::given(method("POST"))
            .and(path("/rest/api/3/jql/parse"))
            .and(query_param("validation", "strict"))
            .and(body_json(serde_json::json!({ "queries": [jql] })))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "queries": [query] })),
            )
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_valid_query_passes() {
        let server = MockServer::start().await;
        mount_parse(&server, "project = PROJ ORDER BY key", &[]).await;
        cloud(&server)
            .validate_jql("project = PROJ ORDER BY key")
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_unknown_field_project_or_value_fails_with_jiras_message() {
        for (jql, error) in [
            (
                "project = PROJ AND bogus = 1",
                "Field 'bogus' does not exist or you do not have permission to view it.",
            ),
            (
                "project = NOPE",
                "The value 'NOPE' does not exist for the field 'project'.",
            ),
            (
                "status = Nope",
                "The value 'Nope' does not exist for the field 'status'.",
            ),
        ] {
            let server = MockServer::start().await;
            mount_parse(&server, jql, &[error]).await;
            let err = cloud(&server).validate_jql(jql).await.unwrap_err();
            assert_eq!(
                err.to_string(),
                format!("Jira rejected the JQL query: {error}")
            );
        }
    }

    #[tokio::test]
    async fn every_error_is_named() {
        let server = MockServer::start().await;
        mount_parse(&server, "a = 1 AND b = 2", &["No field a.", "No field b."]).await;
        let err = cloud(&server)
            .validate_jql("a = 1 AND b = 2")
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Jira rejected the JQL query: No field a.; No field b."
        );
    }

    /// The check runs on this thread (a current-thread runtime), so the
    /// warning it logs is captured.
    #[test]
    fn a_failed_check_is_skipped_with_a_warning() {
        for (response, cause) in [
            (
                ResponseTemplate::new(500).set_body_string("down"),
                "HTTP 500",
            ),
            (
                ResponseTemplate::new(200).set_body_string("not json"),
                "Failed to parse JIRA JQL parse response",
            ),
        ] {
            let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
                tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap()
                    .block_on(async {
                        let server = MockServer::start().await;
                        Mock::given(method("POST"))
                            .and(path("/rest/api/3/jql/parse"))
                            .respond_with(response)
                            .mount(&server)
                            .await;
                        cloud(&server).validate_jql("project = PROJ").await.unwrap();
                    });
            });
            assert!(
                logs.contains("Could not check the JQL query, so an unknown field"),
                "{logs}"
            );
            assert!(logs.contains(cause), "{logs}");
        }
    }

    #[tokio::test]
    async fn nothing_is_sent_for_a_blank_query_or_on_server_dc() {
        let server = MockServer::start().await;
        cloud(&server).validate_jql("  ").await.unwrap();
        let pat = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        pat.validate_jql("project = PROJ AND bogus = 1")
            .await
            .unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_check_reports_the_strict_errors_and_the_warnings() {
        let server = MockServer::start().await;
        test_support::mount_jql_check(
            &server,
            &["No field bogus."],
            &["No field bogus.", "No user nobody."],
        )
        .await;
        let check = cloud(&server)
            .check_jql("bogus = 1 AND assignee = nobody")
            .await
            .unwrap();
        assert_eq!(
            check,
            JqlCheck {
                query: "bogus = 1 AND assignee = nobody".to_string(),
                valid: false,
                errors: vec!["No field bogus.".to_string()],
                warnings: vec!["No user nobody.".to_string()],
            }
        );
        let requests = server.received_requests().await.unwrap();
        for request in &requests {
            assert_eq!(
                request.body_json::<serde_json::Value>().unwrap(),
                serde_json::json!({ "queries": ["bogus = 1 AND assignee = nobody"] })
            );
        }
        assert_eq!(requests.len(), 2);
    }

    #[tokio::test]
    async fn a_query_with_only_warnings_is_valid() {
        let server = MockServer::start().await;
        test_support::mount_jql_check(&server, &[], &["No user nobody."]).await;
        let check = cloud(&server).check_jql("assignee = nobody").await.unwrap();
        assert!(check.valid);
        assert!(check.errors.is_empty());
        assert_eq!(check.warnings, ["No user nobody."]);
    }

    #[tokio::test]
    async fn a_check_that_cannot_be_made_is_an_error() {
        for (response, cause) in [
            (
                ResponseTemplate::new(500).set_body_string("down"),
                "HTTP 500",
            ),
            (
                ResponseTemplate::new(200).set_body_string("not json"),
                "Failed to parse JIRA JQL parse response",
            ),
            (
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "queries": [] })),
                "does not describe the query",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/jql/parse"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = cloud(&server)
                .check_jql("project = PROJ")
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(cause), "{err:#}");
        }
    }

    #[tokio::test]
    async fn a_check_refuses_a_blank_query_and_server_dc_before_sending() {
        let server = MockServer::start().await;
        let err = cloud(&server).check_jql(" \n").await.unwrap_err();
        assert!(err.to_string().contains("empty"), "{err}");
        let pat = AtlassianClient::with_auth(
            &server.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        let err = pat.check_jql("project = PROJ").await.unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Checking a JQL query is not supported on Jira Server/Data Center"),
            "{err}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
