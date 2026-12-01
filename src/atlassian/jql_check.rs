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

use anyhow::{bail, Result};
use serde::Deserialize;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;

/// The response of `POST /rest/api/3/jql/parse`: one entry per query sent.
#[derive(Debug, Deserialize)]
struct ParsedJqlQueries {
    #[serde(default)]
    queries: Vec<ParsedJqlQuery>,
}

/// One parsed query. `errors` is absent when the query is valid.
#[derive(Debug, Deserialize)]
struct ParsedJqlQuery {
    #[serde(default)]
    errors: Vec<String>,
}

impl AtlassianClient {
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
        let url = format!(
            "{}/rest/api/3/jql/parse?validation=strict",
            self.instance_url()
        );
        let response = self
            .post_json(&url, &serde_json::json!({ "queries": [jql] }))
            .await?;
        let parsed: ParsedJqlQueries = Self::parse_json(
            Self::ensure_success(response).await?,
            "Failed to parse JIRA JQL parse response",
        )
        .await?;
        Ok(parsed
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
}
