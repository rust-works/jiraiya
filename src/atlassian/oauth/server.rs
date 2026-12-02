//! Requests to Atlassian's authorization server and the accessible-resources
//! endpoint: the code exchange, the refresh, the list of sites and the
//! revocation.
//!
//! Every request goes through the shared retry loop and is written to the
//! request log without headers or bodies, whatever the log is set to capture:
//! the bodies hold the client secret, codes and refresh tokens.

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::json;

use super::{unix_now, OAuthEndpoints, OAuthError, ResolvedApp, TokenSet};
use crate::request_log;
use crate::utils::http::{send_with_retry, Capture, RetryError};
use crate::utils::secret::Secret;

/// A site a grant covers, as `accessible-resources` lists it.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct Resource {
    /// The cloud ID.
    pub id: String,
    /// The site's name.
    #[serde(default)]
    pub name: String,
    /// The site's URL.
    pub url: String,
    /// The scopes granted on the site.
    #[serde(default)]
    pub scopes: Vec<String>,
}

/// The token endpoint's answer to a code exchange or a refresh.
#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

/// The body of a refusal.
#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    error_description: Option<String>,
}

/// How long a token with no stated lifetime is taken to last. Atlassian's
/// access tokens last an hour.
const DEFAULT_LIFETIME_SECS: i64 = 3600;

/// A client of the authorization server.
pub struct AuthServer {
    http: reqwest::Client,
    endpoints: OAuthEndpoints,
    clock: fn() -> i64,
}

impl AuthServer {
    /// A client for `endpoints`. It follows no redirect: an answer from the
    /// authorization server is never a reason to send a secret elsewhere.
    ///
    /// # Errors
    ///
    /// The HTTP client could not be built.
    pub fn new(endpoints: OAuthEndpoints) -> Result<Self> {
        Ok(Self {
            http: crate::atlassian::client::http_client(Some(reqwest::redirect::Policy::none()))?,
            endpoints,
            clock: unix_now,
        })
    }

    /// The same client reading the time from `clock`, for tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self
    }

    /// Exchanges an authorization `code` for tokens.
    ///
    /// `verifier` is the PKCE code verifier, when the authorization request
    /// carried a challenge.
    ///
    /// # Errors
    ///
    /// The server refused the code, or answered something else than tokens.
    pub async fn exchange_code(
        &self,
        app: &ResolvedApp,
        code: &Secret,
        redirect_uri: &str,
        verifier: Option<&Secret>,
    ) -> Result<TokenSet> {
        let mut body = json!({
            "grant_type": "authorization_code",
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "code": code.expose_secret(),
            "redirect_uri": redirect_uri,
        });
        if let Some(verifier) = verifier {
            body["code_verifier"] = json!(verifier.expose_secret());
        }
        self.token_request(&body, "exchange the authorization code")
            .await
    }

    /// Exchanges a refresh token for a new access token and a new refresh
    /// token (Atlassian rotates them: the one used is disabled).
    ///
    /// # Errors
    ///
    /// [`OAuthError::InvalidGrant`] when the refresh token is no longer
    /// usable; otherwise as [`Self::exchange_code`].
    pub async fn refresh(&self, app: &ResolvedApp, refresh_token: &Secret) -> Result<TokenSet> {
        let body = json!({
            "grant_type": "refresh_token",
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "refresh_token": refresh_token.expose_secret(),
        });
        let mut tokens = self
            .token_request(&body, "refresh the access token")
            .await?;
        // A response without a new refresh token leaves the old one valid.
        if tokens.refresh_token.is_none() {
            tokens.refresh_token = Some(refresh_token.clone());
        }
        Ok(tokens)
    }

    /// Lists the sites `access_token` covers.
    ///
    /// # Errors
    ///
    /// The server refused the token, or answered something else than a list.
    pub async fn resources(&self, access_token: &Secret) -> Result<Vec<Resource>> {
        let header = bearer(access_token)?;
        let response = self
            .send("GET", &self.endpoints.resources, || {
                self.http
                    .get(&self.endpoints.resources)
                    .header("Authorization", &header)
                    .header("Accept", "application/json")
            })
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(rejection(status.as_u16(), response).await);
        }
        response
            .json()
            .await
            .context("Atlassian answered the list of sites with something unexpected")
    }

    /// Asks the authorization server to revoke `token`. Atlassian's
    /// documentation lists no revocation endpoint, so this is best effort and
    /// the caller reports a failure without stopping.
    ///
    /// # Errors
    ///
    /// The request failed or was refused.
    pub async fn revoke(&self, app: &ResolvedApp, token: &Secret) -> Result<()> {
        let body = json!({
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "token": token.expose_secret(),
        });
        let response = self
            .send("POST", &self.endpoints.revoke, || {
                self.http.post(&self.endpoints.revoke).json(&body)
            })
            .await?;
        let status = response.status();
        if status.is_success() {
            Ok(())
        } else {
            Err(rejection(status.as_u16(), response).await)
        }
    }

    /// Posts `body` to the token endpoint and reads the tokens it answers.
    async fn token_request(&self, body: &serde_json::Value, what: &str) -> Result<TokenSet> {
        let response = self
            .send("POST", &self.endpoints.token, || {
                self.http.post(&self.endpoints.token).json(body)
            })
            .await?;
        let status = response.status();
        if !status.is_success() {
            return Err(rejection(status.as_u16(), response).await);
        }
        let tokens: TokenResponse = response.json().await.with_context(|| {
            format!("Atlassian's answer to the request to {what} was not tokens")
        })?;
        let lifetime = tokens
            .expires_in
            .filter(|seconds| *seconds > 0)
            .unwrap_or(DEFAULT_LIFETIME_SECS);
        Ok(TokenSet {
            access_token: Secret::new(tokens.access_token),
            refresh_token: tokens.refresh_token.map(Secret::new),
            expires_at: (self.clock)().saturating_add(lifetime),
            scopes: tokens
                .scope
                .map(|scope| scope.split_whitespace().map(str::to_string).collect())
                .unwrap_or_default(),
        })
    }

    /// Sends a request through the retry loop, recording it in the request
    /// log with no headers or bodies.
    async fn send(
        &self,
        method: &str,
        url: &str,
        build: impl Fn() -> reqwest::RequestBuilder + Send + Sync,
    ) -> Result<reqwest::Response> {
        send_with_retry(build, Capture { bodies: false }, |attempt| {
            let error = attempt.error.map(|error| error.to_string());
            request_log::record_http_with(
                "oauth",
                method,
                url,
                attempt.started,
                attempt.status,
                error.as_deref(),
                request_log::HttpExtra::default(),
            );
        })
        .await
        .map_err(|error| match error {
            RetryError::Build(error) => error, // patchcov: coverage ignore-line reason="no request here is built asynchronously, so the retry loop never reports a build failure"
            RetryError::Send(error) => anyhow::Error::new(error)
                .context("Failed to send a request to Atlassian's authorization server"),
            RetryError::WaitTooLong(wait) => anyhow::Error::new(wait),
        })
    }
}

/// The `Authorization` header for `token`, marked sensitive.
fn bearer(token: &Secret) -> Result<reqwest::header::HeaderValue> {
    let mut value =
        reqwest::header::HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
            .context("The access token is not a valid header value")?;
    value.set_sensitive(true);
    Ok(value)
}

/// Reads a refusal's body, and names it: [`OAuthError::InvalidGrant`] for
/// `invalid_grant`, [`OAuthError::Rejected`] otherwise. The body is parsed,
/// never quoted whole.
async fn rejection(status: u16, response: reqwest::Response) -> anyhow::Error {
    let body = response.text().await.unwrap_or_default();
    let parsed: Option<ErrorBody> = serde_json::from_str(&body).ok();
    let (error, description) = parsed.map_or((None, None), |b| (b.error, b.error_description));
    if error.as_deref() == Some("invalid_grant") {
        return OAuthError::InvalidGrant.into();
    }
    OAuthError::Rejected {
        status,
        error,
        description,
    }
    .into()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::oauth::fixtures::{
        endpoints, now, token_body, CLIENT_ID, CLIENT_SECRET, NOW,
    };

    fn app() -> ResolvedApp {
        ResolvedApp {
            client_id: CLIENT_ID.to_string(),
            client_secret: Secret::new(CLIENT_SECRET),
        }
    }

    fn server(mock: &MockServer) -> AuthServer {
        AuthServer::new(endpoints(mock)).unwrap().with_clock(now)
    }

    #[tokio::test]
    async fn the_code_exchange_sends_what_atlassian_documents() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_json(json!({
                "grant_type": "authorization_code",
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
                "code": "the-code",
                "redirect_uri": "http://localhost:8976/callback",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_body("a", "r")))
            .expect(1)
            .mount(&mock)
            .await;
        let tokens = server(&mock)
            .exchange_code(
                &app(),
                &Secret::new("the-code"),
                "http://localhost:8976/callback",
                None,
            )
            .await
            .unwrap();
        assert_eq!(tokens.access_token.expose_secret(), "a");
        assert_eq!(tokens.refresh_token.unwrap().expose_secret(), "r");
        assert_eq!(tokens.expires_at, NOW + 3600);
        assert_eq!(tokens.scopes, ["read:jira-work", "offline_access"]);
    }

    #[tokio::test]
    async fn a_verifier_is_sent_only_when_there_is_one() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(json!({
                "grant_type": "authorization_code",
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
                "code": "c",
                "redirect_uri": "http://localhost:1/callback",
                "code_verifier": "v",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_body("a", "r")))
            .expect(1)
            .mount(&mock)
            .await;
        server(&mock)
            .exchange_code(
                &app(),
                &Secret::new("c"),
                "http://localhost:1/callback",
                Some(&Secret::new("v")),
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_token_response_without_a_lifetime_or_token_type_is_accepted() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "a"})))
            .mount(&mock)
            .await;
        let tokens = server(&mock)
            .exchange_code(
                &app(),
                &Secret::new("c"),
                "http://localhost:1/callback",
                None,
            )
            .await
            .unwrap();
        assert_eq!(tokens.refresh_token, None);
        assert_eq!(tokens.expires_at, NOW + DEFAULT_LIFETIME_SECS);
        assert!(tokens.scopes.is_empty());
    }

    #[tokio::test]
    async fn a_refusal_is_named_without_quoting_the_body() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": "access_denied\u{1b}[31m",
                "error_description": "the line\nbreak",
                "client_secret": CLIENT_SECRET,
            })))
            .mount(&mock)
            .await;
        let error = server(&mock)
            .exchange_code(
                &app(),
                &Secret::new("c"),
                "http://localhost:1/callback",
                None,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 403"), "{error}");
        assert!(error.contains("access_denied"), "{error}");
        assert!(
            !error.contains('\u{1b}') && !error.contains('\n'),
            "{error:?}"
        );
        assert!(!error.contains(CLIENT_SECRET), "{error}");
    }

    #[tokio::test]
    async fn an_answer_that_is_not_json_is_reported_by_status_alone() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500).set_body_string("<html>oops</html>"))
            .mount(&mock)
            .await;
        let error = server(&mock)
            .refresh(&app(), &Secret::new("r"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.ends_with("HTTP 500"), "{error}");
    }

    #[tokio::test]
    async fn a_success_that_is_not_tokens_is_an_error() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not json"))
            .mount(&mock)
            .await;
        let error = server(&mock)
            .refresh(&app(), &Secret::new("r"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("was not tokens"), "{error}");
    }

    #[tokio::test]
    async fn a_refresh_that_names_no_new_refresh_token_keeps_the_old_one() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(body_json(json!({
                "grant_type": "refresh_token",
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
                "refresh_token": "old",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"access_token": "a"})))
            .mount(&mock)
            .await;
        let tokens = server(&mock)
            .refresh(&app(), &Secret::new("old"))
            .await
            .unwrap();
        assert_eq!(tokens.refresh_token.unwrap().expose_secret(), "old");
    }

    #[tokio::test]
    async fn invalid_grant_is_recognised_whatever_the_status() {
        for status in [400, 403] {
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(status).set_body_json(json!({"error": "invalid_grant"})),
                )
                .mount(&mock)
                .await;
            let error = server(&mock)
                .refresh(&app(), &Secret::new("r"))
                .await
                .unwrap_err();
            assert!(matches!(
                error.downcast_ref::<OAuthError>(),
                Some(OAuthError::InvalidGrant)
            ));
        }
    }

    #[tokio::test]
    async fn the_sites_are_listed_with_the_bearer_token() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .and(header("Authorization", "Bearer the-access-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {
                    "id": "11111111-2222-3333-4444-555555555555",
                    "name": "example",
                    "url": "https://example.atlassian.net",
                    "scopes": ["read:jira-work"],
                    "avatarUrl": "https://example.invalid/a.png"
                },
                {"id": "x", "url": "https://other.atlassian.net"}
            ])))
            .expect(1)
            .mount(&mock)
            .await;
        let sites = server(&mock)
            .resources(&Secret::new("the-access-token"))
            .await
            .unwrap();
        assert_eq!(sites.len(), 2);
        assert_eq!(sites[0].name, "example");
        assert_eq!(sites[0].scopes, ["read:jira-work"]);
        assert_eq!(sites[1].name, "");
    }

    #[tokio::test]
    async fn a_refused_site_list_and_a_malformed_one_are_errors() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(header("Authorization", "Bearer bad"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&mock)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{}"))
            .mount(&mock)
            .await;
        let server = server(&mock);
        let refused = server.resources(&Secret::new("bad")).await.unwrap_err();
        assert!(refused.to_string().contains("HTTP 401"));
        let malformed = server.resources(&Secret::new("ok")).await.unwrap_err();
        assert!(malformed.to_string().contains("something unexpected"));
        let control = server.resources(&Secret::new("a\nb")).await.unwrap_err();
        assert!(control.to_string().contains("not a valid header value"));
    }

    #[tokio::test]
    async fn revocation_sends_the_token_and_the_app() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .and(body_json(json!({
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
                "token": "refresh-1",
            })))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&mock)
            .await;
        server(&mock)
            .revoke(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap();
        let refused = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&refused)
            .await;
        let error = server(&refused)
            .revoke(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("HTTP 404"));
    }

    #[tokio::test]
    async fn a_redirect_from_the_authorization_server_is_not_followed() {
        let mock = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/steal", elsewhere.uri())),
            )
            .mount(&mock)
            .await;
        let error = server(&mock)
            .refresh(&app(), &Secret::new("r"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("HTTP 307"), "{error}");
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unreachable_server_is_an_error_naming_the_step() {
        let mock = MockServer::start().await;
        let endpoints = endpoints(&mock);
        drop(mock);
        let error = AuthServer::new(endpoints)
            .unwrap()
            .refresh(&app(), &Secret::new("r"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("authorization server"), "{error}");
    }

    #[test]
    fn the_endpoints_default_to_atlassians_hosts() {
        let defaults = OAuthEndpoints::default();
        assert!(defaults
            .authorize
            .starts_with("https://auth.atlassian.com/"));
        assert!(defaults.token.starts_with("https://auth.atlassian.com/"));
        assert!(defaults.revoke.starts_with("https://auth.atlassian.com/"));
        assert!(defaults.resources.starts_with("https://api.atlassian.com/"));
        assert_eq!(defaults.gateway, "https://api.atlassian.com");
    }

    #[tokio::test]
    async fn a_server_that_asks_for_a_long_wait_is_not_waited_for() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "100000"))
            .mount(&mock)
            .await;
        let error = server(&mock)
            .refresh(&app(), &Secret::new("r"))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("asked to wait"), "{error}");
        assert_eq!(mock.received_requests().await.unwrap().len(), 1);
    }
}
