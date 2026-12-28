//! The two calls to Atlassian's authorization server that sign a user in and keep
//! them signed in, and the one that lists the sites a grant reaches.
//!
//! - `GET {auth}/authorize`, which the user opens in a browser ([`authorize_url`]);
//! - `POST {auth}/oauth/token` with `grant_type=authorization_code`
//!   ([`AuthServer::exchange_code`]) and with `grant_type=refresh_token`
//!   ([`AuthServer::refresh`]);
//! - `POST {auth}/oauth/revoke`, which Atlassian's 3LO guide does not describe
//!   ([`AuthServer::revoke`]);
//! - `GET {api}/oauth/token/accessible-resources`
//!   ([`AuthServer::accessible_resources`]).
//!
//! Every request goes through the shared retry loop, which records it in the
//! request log with no header and no body, so no token, code or client secret
//! reaches the log. The HTTP client follows no redirect: the server is told the
//! client secret, and a redirect would hand it to wherever it points.

use std::collections::HashSet;

use reqwest::Client;
use serde::Deserialize;
use thiserror::Error;

use crate::atlassian::oauth::gateway::Gateway;
use crate::atlassian::oauth::Endpoints;
use crate::atlassian::request_url::query_value;
use crate::request_log;
use crate::utils::http::{send_with_retry, Attempt, Capture, RetryError};
use crate::utils::secret::Secret;
use crate::utils::terminal;

/// The `audience` of every authorization request.
const AUDIENCE: &str = "api.atlassian.com";

/// The service the request log records these calls under.
const LOG_SERVICE: &str = "oauth";

/// The most of a remote error description kept in a message.
const MAX_DESCRIPTION_CHARS: usize = 200;

/// The OAuth app a login is made with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AppCredentials {
    /// The app's client ID.
    pub(crate) client_id: String,
    /// The app's client secret.
    pub(crate) client_secret: Secret,
}

/// The tokens the token endpoint issued.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TokenGrant {
    /// The access token.
    pub(crate) access_token: Secret,
    /// The refresh token: issued with `offline_access`, and a new one with every
    /// refresh. Absent when the server sent none.
    pub(crate) refresh_token: Option<Secret>,
    /// Seconds until the access token expires, if the server said.
    pub(crate) expires_in: Option<i64>,
    /// The scopes granted, if the server said.
    pub(crate) scopes: Option<Vec<String>>,
}

/// The token endpoint's JSON, which is deliberately not `Debug`: it holds the
/// tokens as plain strings.
#[derive(Deserialize)]
struct RawGrant {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<i64>,
    #[serde(default)]
    scope: Option<String>,
}

impl From<RawGrant> for TokenGrant {
    fn from(raw: RawGrant) -> Self {
        Self {
            access_token: Secret::new(raw.access_token),
            refresh_token: raw.refresh_token.filter(|t| !t.is_empty()).map(Secret::new),
            expires_in: raw.expires_in,
            scopes: raw
                .scope
                .map(|s| s.split_whitespace().map(str::to_string).collect()),
        }
    }
}

/// A site a grant reaches, from `accessible-resources`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub(crate) struct Resource {
    /// The cloud ID, which the gateway addresses the site by.
    pub(crate) id: String,
    /// The site's name.
    #[serde(default)]
    pub(crate) name: String,
    /// The site's URL, such as `https://example.atlassian.net`.
    pub(crate) url: String,
    /// The scopes the grant has on the site.
    #[serde(default)]
    pub(crate) scopes: Vec<String>,
}

/// Removes the repeats from a list of sites. A grant that spans several
/// products lists a site once per product, with the same ID and URL, and a
/// repeat is not a second site to choose from.
pub(crate) fn dedupe_resources(resources: Vec<Resource>) -> Vec<Resource> {
    let mut seen = HashSet::new();
    resources
        .into_iter()
        .filter(|resource| seen.insert(resource.id.clone()))
        .collect()
}

/// Why a call to the authorization server did not give what was asked.
#[derive(Debug, Error)]
pub(crate) enum TokenError {
    /// The server does not accept the code or refresh token: unknown, expired,
    /// already used or revoked.
    #[error(
        "Atlassian does not accept the {what}: it is unknown, expired, revoked or already used{}",
        if *.refresh { ". A refresh token expires after 90 days without use; run `jiraiya login` to sign in again" } else { "" }
    )]
    InvalidGrant {
        /// `authorization code` or `refresh token`.
        what: &'static str,
        /// Whether it is the refresh token that was refused.
        refresh: bool,
    },

    /// The server refused the request.
    #[error("the Atlassian authorization server refused the {what} (HTTP {status}{reason})")]
    Refused {
        /// What was asked: `code exchange`, `token refresh`, ...
        what: &'static str,
        /// The HTTP status.
        status: u16,
        /// `: <error code>` and its description, when the server gave them, or
        /// empty.
        reason: String,
    },

    /// The server could not be reached, or sent something unusable.
    #[error("the {what} with the Atlassian authorization server failed: {detail}")]
    Failed {
        /// What was being done.
        what: &'static str,
        /// Why not, without any remote text.
        detail: String,
    },
}

/// The authorization URL to open in the browser.
///
/// `scopes` are space-separated in the URL as Atlassian documents it,
/// `prompt=consent` makes the consent screen show every time (so a change of
/// scopes is visible), and `state` comes back unchanged on the redirect.
pub(crate) fn authorize_url(
    endpoints: &Endpoints,
    client_id: &str,
    scopes: &[String],
    redirect_uri: &str,
    state: &str,
) -> String {
    format!(
        "{}/authorize?audience={AUDIENCE}&client_id={}&scope={}&redirect_uri={}&state={}\
         &response_type=code&prompt=consent",
        endpoints.auth_base.trim_end_matches('/'),
        query_value(client_id),
        query_value(&scopes.join(" ")),
        query_value(redirect_uri),
        query_value(state),
    )
}

/// What is read of the current user.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurrentUser {
    account_id: Option<String>,
    #[serde(rename = "type")]
    user_type: Option<String>,
}

/// The authorization server, over an HTTP client that follows no redirect.
pub(crate) struct AuthServer {
    http: Client,
    endpoints: Endpoints,
}

impl AuthServer {
    /// A client of the servers at `endpoints`.
    pub(crate) fn new(endpoints: Endpoints) -> anyhow::Result<Self> {
        Ok(Self {
            http: crate::atlassian::client::http_client(false)?,
            endpoints,
        })
    }

    fn token_url(&self) -> String {
        format!(
            "{}/oauth/token",
            self.endpoints.auth_base.trim_end_matches('/')
        )
    }

    /// Posts `body` as JSON to `url` and returns the status and body text. The
    /// attempt is logged with no headers and no body.
    async fn post(
        &self,
        url: &str,
        body: &serde_json::Value,
        what: &'static str,
    ) -> Result<(u16, String), TokenError> {
        let response = send_with_retry(
            || self.http.post(url).json(body),
            Capture::default(),
            |attempt| log_attempt("POST", url, attempt),
        )
        .await
        .map_err(|error| failed(what, &error))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|_| TokenError::Failed {
            what,
            detail: "the response could not be read".to_string(),
        })?;
        Ok((status, text))
    }

    /// Exchanges the authorization `code` the browser returned for tokens.
    pub(crate) async fn exchange_code(
        &self,
        app: &AppCredentials,
        code: &str,
        redirect_uri: &str,
    ) -> Result<TokenGrant, TokenError> {
        let body = serde_json::json!({
            "grant_type": "authorization_code",
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "code": code,
            "redirect_uri": redirect_uri,
        });
        self.grant(&body, "code exchange", "authorization code", false)
            .await
    }

    /// Exchanges `refresh_token` for a new access token and a new refresh
    /// token; the one sent is disabled.
    pub(crate) async fn refresh(
        &self,
        app: &AppCredentials,
        refresh_token: &Secret,
    ) -> Result<TokenGrant, TokenError> {
        let body = serde_json::json!({
            "grant_type": "refresh_token",
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "refresh_token": refresh_token.expose_secret(),
        });
        self.grant(&body, "token refresh", "refresh token", true)
            .await
    }

    async fn grant(
        &self,
        body: &serde_json::Value,
        what: &'static str,
        credential: &'static str,
        refresh: bool,
    ) -> Result<TokenGrant, TokenError> {
        let (status, text) = self.post(&self.token_url(), body, what).await?;
        if (200..300).contains(&status) {
            return serde_json::from_str::<RawGrant>(&text)
                .map(TokenGrant::from)
                .map_err(|_| TokenError::Failed {
                    what,
                    detail: "the response is not a token response".to_string(),
                });
        }
        let (code, description) = error_fields(&text);
        if is_invalid_grant(status, code.as_deref(), description.as_deref(), refresh) {
            return Err(TokenError::InvalidGrant {
                what: credential,
                refresh,
            });
        }
        Err(TokenError::Refused {
            what,
            status,
            reason: reason_text(code.as_deref(), description.as_deref()),
        })
    }

    /// Asks the server to revoke a token. Atlassian's discovery document names
    /// this endpoint, but its 3LO guide does not say that an app can revoke
    /// anything or how far a revocation reaches (a real app settled that for a
    /// refresh token, rust-works/jiraiya#613), so the answer decides nothing:
    /// the caller only reports it.
    pub(crate) async fn revoke(
        &self,
        app: &AppCredentials,
        token: &Secret,
    ) -> Result<(), TokenError> {
        let body = serde_json::json!({
            "client_id": app.client_id,
            "client_secret": app.client_secret.expose_secret(),
            "token": token.expose_secret(),
            "token_type_hint": "refresh_token",
        });
        let url = format!(
            "{}/oauth/revoke",
            self.endpoints.auth_base.trim_end_matches('/')
        );
        let (status, text) = self.post(&url, &body, "revocation").await?;
        if (200..300).contains(&status) {
            return Ok(());
        }
        let (code, description) = error_fields(&text);
        Err(TokenError::Refused {
            what: "revocation",
            status,
            reason: reason_text(code.as_deref(), description.as_deref()),
        })
    }

    /// The account ID `access_token` is of, asked of Confluence on the site
    /// with cloud ID `cloud_id`, else of Jira: a site may have only one.
    pub(crate) async fn current_account_id(
        &self,
        access_token: &Secret,
        site_url: &str,
        cloud_id: &str,
    ) -> anyhow::Result<String> {
        const WHAT: &str = "account lookup";
        let gateway = Gateway::new(&self.endpoints.api_base, site_url, cloud_id)?;
        let mut refused = anyhow::anyhow!("no account was returned");
        let mut unauthorized = false;
        for path in ["/wiki/rest/api/user/current", "/rest/api/3/myself"] {
            let url = gateway.route(&format!("{}{path}", site_url.trim_end_matches('/')))?;
            let url = url.as_str();
            // A request that gets no answer still leaves Jira to ask.
            let sent = send_with_retry(
                || {
                    self.http
                        .get(url)
                        .bearer_auth(access_token.expose_secret())
                        .header("Accept", "application/json")
                },
                Capture::default(),
                |attempt| log_attempt("GET", url, attempt),
            )
            .await;
            let response = match sent {
                Ok(response) => response,
                Err(error) => {
                    if !unauthorized {
                        refused = failed(WHAT, &error).into();
                    }
                    continue;
                }
            };
            let status = response.status().as_u16();
            let account = response
                .text()
                .await
                .ok()
                .filter(|_| (200..300).contains(&status))
                .and_then(|text| serde_json::from_str::<CurrentUser>(&text).ok())
                .filter(|user| user.user_type.as_deref() != Some("anonymous"))
                .and_then(|user| user.account_id)
                .filter(|id| !id.trim().is_empty());
            match account {
                Some(account) => return Ok(account.trim().to_string()),
                // A 401 is kept over what Jira says after it, since a
                // refreshed token may answer it.
                None if !unauthorized => {
                    unauthorized = status == 401;
                    refused = TokenError::Refused {
                        what: WHAT,
                        status,
                        reason: String::new(),
                    }
                    .into();
                }
                None => {}
            }
        }
        Err(refused)
    }

    /// The sites `access_token` reaches, repeats removed.
    pub(crate) async fn accessible_resources(
        &self,
        access_token: &Secret,
    ) -> Result<Vec<Resource>, TokenError> {
        const WHAT: &str = "site listing";
        let url = format!(
            "{}/oauth/token/accessible-resources",
            self.endpoints.api_base.trim_end_matches('/')
        );
        let response = send_with_retry(
            || {
                self.http
                    .get(&url)
                    .bearer_auth(access_token.expose_secret())
                    .header("Accept", "application/json")
            },
            Capture::default(),
            |attempt| log_attempt("GET", &url, attempt),
        )
        .await
        .map_err(|error| failed(WHAT, &error))?;
        let status = response.status().as_u16();
        let text = response.text().await.map_err(|_| TokenError::Failed {
            what: WHAT,
            detail: "the response could not be read".to_string(),
        })?;
        if !(200..300).contains(&status) {
            return Err(TokenError::Refused {
                what: WHAT,
                status,
                reason: String::new(),
            });
        }
        serde_json::from_str::<Vec<Resource>>(&text)
            .map(dedupe_resources)
            .map_err(|_| TokenError::Failed {
                what: WHAT,
                detail: "the response is not a list of sites".to_string(),
            })
    }
}

/// The failure of a request that could not be sent, as an error that names no
/// remote text.
fn failed(what: &'static str, error: &RetryError) -> TokenError {
    let detail = match error {
        RetryError::Build(_) => "the request could not be built".to_string(),
        RetryError::Send(error) | RetryError::Read { error, .. } if error.is_timeout() => {
            "the request timed out".to_string()
        }
        RetryError::Send(error) if error.is_connect() => "the connection failed".to_string(),
        RetryError::Send(_) | RetryError::Read { .. } => "the request failed".to_string(),
        RetryError::WaitTooLong(wait) => wait.to_string(),
        RetryError::NotResent(not_resent) => not_resent.to_string(),
    };
    TokenError::Failed { what, detail }
}

/// Records one attempt in the request log, with no principal, header or body.
fn log_attempt(method: &str, url: &str, attempt: &Attempt<'_>) {
    let error = attempt.error.map(|error| error.to_string());
    request_log::record_http_with(
        LOG_SERVICE,
        method,
        url,
        attempt.started,
        attempt.status,
        error.as_deref(),
        request_log::HttpExtra::default(),
    );
}

/// The `error` and `error_description` of an OAuth error response, each only
/// when it is fit to show: a code of lower-case letters and underscores, and a
/// description with its control characters removed and its length bounded.
fn error_fields(body: &str) -> (Option<String>, Option<String>) {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(body) else {
        return (None, None);
    };
    let code = value
        .get("error")
        .and_then(serde_json::Value::as_str)
        .filter(|c| {
            !c.is_empty() && c.len() <= 40 && c.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        })
        .map(str::to_string);
    let description = value
        .get("error_description")
        .and_then(serde_json::Value::as_str)
        .map(|d| {
            terminal::line(d)
                .chars()
                .take(MAX_DESCRIPTION_CHARS)
                .collect::<String>()
        })
        .filter(|d| !d.trim().is_empty());
    (code, description)
}

/// `: code: description`, as much of it as there is.
fn reason_text(code: Option<&str>, description: Option<&str>) -> String {
    match (code, description) {
        (Some(code), Some(description)) => format!(": {code}: {description}"),
        (Some(code), None) => format!(": {code}"),
        (None, Some(description)) => format!(": {description}"),
        (None, None) => String::new(),
    }
}

/// Whether a token-endpoint refusal means the code or refresh token is no
/// longer accepted.
///
/// Alongside RFC 6749's `invalid_grant`, Atlassian answers a revoked refresh
/// token with HTTP 403 and `unauthorized_client: refresh_token is invalid`.
/// Requiring all four conditions keeps genuine `unauthorized_client` errors
/// (such as wrong client credentials or an unpermitted grant type) as
/// [`TokenError::Refused`].
fn is_invalid_grant(
    status: u16,
    code: Option<&str>,
    description: Option<&str>,
    refresh: bool,
) -> bool {
    if code == Some("invalid_grant") {
        return true;
    }
    refresh
        && status == 403
        && code == Some("unauthorized_client")
        && description.is_some_and(|d| d.trim().eq_ignore_ascii_case("refresh_token is invalid"))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::interrupt::{self, test_support::cancelled};
    use wiremock::matchers::{body_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn app() -> AppCredentials {
        AppCredentials {
            client_id: "client-1".to_string(),
            client_secret: Secret::new("client-secret-value"),
        }
    }

    async fn server_for(mock: &MockServer) -> AuthServer {
        AuthServer::new(Endpoints {
            auth_base: mock.uri(),
            api_base: mock.uri(),
        })
        .unwrap()
    }

    #[test]
    fn the_authorize_url_carries_every_parameter_encoded() {
        let endpoints = Endpoints::default();
        let url = authorize_url(
            &endpoints,
            "a b&c",
            &["read:jira-work".to_string(), "offline_access".to_string()],
            "http://localhost:8976/callback",
            "st+ate/=",
        );
        assert_eq!(
            url,
            "https://auth.atlassian.com/authorize?audience=api.atlassian.com&client_id=a%20b%26c\
             &scope=read%3Ajira-work%20offline_access\
             &redirect_uri=http%3A%2F%2Flocalhost%3A8976%2Fcallback&state=st%2Bate%2F%3D\
             &response_type=code&prompt=consent"
        );
        let parsed = reqwest::Url::parse(&url).unwrap();
        let scope = parsed.query_pairs().find(|(k, _)| k == "scope").unwrap().1;
        assert_eq!(scope, "read:jira-work offline_access");
    }

    #[test]
    fn the_authorize_url_follows_the_auth_base_without_a_double_slash() {
        let endpoints = Endpoints {
            auth_base: "http://127.0.0.1:1/".to_string(),
            api_base: String::new(),
        };
        let url = authorize_url(&endpoints, "c", &[], "r", "s");
        assert!(url.starts_with("http://127.0.0.1:1/authorize?"), "{url}");
    }

    /// A refusal whose body does not arrive whole says whether it timed out
    /// or the connection was lost.
    #[tokio::test]
    async fn a_refusal_whose_body_is_lost_says_how_the_request_failed() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        for (hang_up, expected) in [(true, "the request failed"), (false, "timed out")] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}", listener.local_addr().unwrap());
            let auth = AuthServer {
                http: reqwest::Client::builder()
                    .timeout(std::time::Duration::from_secs(2))
                    .build()
                    .unwrap(),
                endpoints: Endpoints {
                    auth_base: url.clone(),
                    api_base: url,
                },
            };
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                assert!(socket.read(&mut [0u8; 4096]).await.unwrap() > 0);
                socket
                    .write_all(b"HTTP/1.1 400 X\r\ncontent-length: 100\r\n\r\n{")
                    .await
                    .unwrap();
                // Kept open, the rest of the body never comes.
                (!hang_up).then_some(socket)
            };
            let token = Secret::new("access-1");
            let (_socket, result) = tokio::join!(server, auth.accessible_resources(&token));
            let error = result.unwrap_err().to_string();
            assert!(error.contains(expected), "{error}");
        }
    }

    #[tokio::test]
    async fn a_code_is_exchanged_for_tokens() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_json(serde_json::json!({
                "grant_type": "authorization_code",
                "client_id": "client-1",
                "client_secret": "client-secret-value",
                "code": "the-code",
                "redirect_uri": "http://localhost:8976/callback",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-1",
                "refresh_token": "refresh-1",
                "expires_in": 3600,
                "scope": "read:jira-work offline_access",
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let grant = server_for(&mock)
            .await
            .exchange_code(&app(), "the-code", "http://localhost:8976/callback")
            .await
            .unwrap();
        assert_eq!(grant.access_token.expose_secret(), "access-1");
        assert_eq!(grant.refresh_token.unwrap().expose_secret(), "refresh-1");
        assert_eq!(grant.expires_in, Some(3600));
        assert_eq!(grant.scopes.unwrap(), ["read:jira-work", "offline_access"]);
    }

    #[tokio::test]
    async fn a_response_without_token_type_refresh_token_or_scope_is_accepted() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-1",
                "refresh_token": "",
            })))
            .mount(&mock)
            .await;
        let grant = server_for(&mock)
            .await
            .exchange_code(&app(), "c", "r")
            .await
            .unwrap();
        assert_eq!(grant.refresh_token, None);
        assert_eq!(grant.expires_in, None);
        assert_eq!(grant.scopes, None);
    }

    #[tokio::test]
    async fn a_refresh_sends_the_refresh_token_and_returns_the_rotated_one() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_json(serde_json::json!({
                "grant_type": "refresh_token",
                "client_id": "client-1",
                "client_secret": "client-secret-value",
                "refresh_token": "refresh-1",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "access-2",
                "refresh_token": "refresh-2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&mock)
            .await;
        let grant = server_for(&mock)
            .await
            .refresh(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap();
        assert_eq!(grant.access_token.expose_secret(), "access-2");
        assert_eq!(grant.refresh_token.unwrap().expose_secret(), "refresh-2");
    }

    #[tokio::test]
    async fn invalid_grant_says_to_log_in_again_only_for_a_refresh_token() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "Unknown or invalid refresh token.",
            })))
            .mount(&mock)
            .await;
        let server = server_for(&mock).await;
        let refresh = server
            .refresh(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap_err();
        assert!(matches!(
            refresh,
            TokenError::InvalidGrant { refresh: true, .. }
        ));
        assert!(refresh.to_string().contains("`jiraiya login`"), "{refresh}");
        assert!(refresh.to_string().contains("90 days"), "{refresh}");
        let code = server.exchange_code(&app(), "c", "r").await.unwrap_err();
        assert!(matches!(
            code,
            TokenError::InvalidGrant { refresh: false, .. }
        ));
        assert!(!code.to_string().contains("90 days"), "{code}");
    }

    #[tokio::test]
    async fn unauthorized_client_refresh_token_is_invalid_is_classified_as_invalid_grant() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": "unauthorized_client",
                "error_description": "refresh_token is invalid",
            })))
            .mount(&mock)
            .await;
        let server = server_for(&mock).await;
        let refresh = server
            .refresh(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap_err();
        assert!(matches!(
            refresh,
            TokenError::InvalidGrant {
                what: "refresh token",
                refresh: true
            }
        ));
        assert!(refresh.to_string().contains("`jiraiya login`"), "{refresh}");
        assert!(refresh.to_string().contains("90 days"), "{refresh}");

        // The same response on a code exchange is not a refresh-token refusal.
        let code = server.exchange_code(&app(), "c", "r").await.unwrap_err();
        assert!(
            matches!(
                code,
                TokenError::Refused {
                    what: "code exchange",
                    status: 403,
                    ..
                }
            ),
            "{code}"
        );
    }

    #[tokio::test]
    async fn other_unauthorized_client_refusals_remain_refused() {
        for (status, body) in [
            (
                403,
                serde_json::json!({
                    "error": "unauthorized_client",
                    "error_description": "client is not authorized for this grant type",
                }),
            ),
            (
                403,
                serde_json::json!({
                    "error": "unauthorized_client",
                }),
            ),
            (
                401,
                serde_json::json!({
                    "error": "unauthorized_client",
                    "error_description": "refresh_token is invalid",
                }),
            ),
        ] {
            let mock = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .mount(&mock)
                .await;
            let error = server_for(&mock)
                .await
                .refresh(&app(), &Secret::new("refresh-1"))
                .await
                .unwrap_err();
            assert!(
                matches!(
                    error,
                    TokenError::Refused {
                        what: "token refresh",
                        status: s,
                        ..
                    } if s == status
                ),
                "expected Refused({status}), got {error:?}"
            );
        }
    }

    #[test]
    fn is_invalid_grant_matches_case_insensitively_and_rejects_mismatches() {
        assert!(is_invalid_grant(400, Some("invalid_grant"), None, false));
        assert!(is_invalid_grant(403, Some("invalid_grant"), None, true));
        assert!(is_invalid_grant(
            403,
            Some("unauthorized_client"),
            Some("refresh_token is invalid"),
            true
        ));
        assert!(is_invalid_grant(
            403,
            Some("unauthorized_client"),
            Some("  Refresh_Token Is Invalid  "),
            true
        ));
        assert!(!is_invalid_grant(
            403,
            Some("unauthorized_client"),
            Some("refresh_token is invalid"),
            false
        ));
        assert!(!is_invalid_grant(
            401,
            Some("unauthorized_client"),
            Some("refresh_token is invalid"),
            true
        ));
        assert!(!is_invalid_grant(
            403,
            Some("access_denied"),
            Some("refresh_token is invalid"),
            true
        ));
        assert!(!is_invalid_grant(
            403,
            Some("unauthorized_client"),
            Some("other reason"),
            true
        ));
        assert!(!is_invalid_grant(
            403,
            Some("unauthorized_client"),
            None,
            true
        ));
    }

    #[tokio::test]
    async fn other_refusals_name_the_status_and_a_clean_reason_but_never_a_secret() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "error": "access_denied",
                "error_description": "Unauthorized\u{1b}[31m client-secret-value",
            })))
            .mount(&mock)
            .await;
        let error = server_for(&mock)
            .await
            .exchange_code(&app(), "c", "r")
            .await
            .unwrap_err();
        let text = error.to_string();
        assert!(
            text.contains("HTTP 401: access_denied: Unauthorized"),
            "{text}"
        );
        assert!(!text.contains('\u{1b}'), "{text:?}");
        // The server echoed the secret; that is the server's, not ours to
        // filter, but nothing of ours adds it.
        assert!(!format!("{error:?}").contains("the-code"), "{error:?}");
    }

    #[tokio::test]
    async fn an_unusable_response_or_a_dead_server_is_a_failure_with_no_remote_text() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_string("<html>access_token</html>"))
            .mount(&mock)
            .await;
        let error = server_for(&mock)
            .await
            .exchange_code(&app(), "c", "r")
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "the code exchange with the Atlassian authorization server failed: the response is \
             not a token response"
        );
        let dead = AuthServer::new(Endpoints {
            auth_base: "http://127.0.0.1:1".to_string(),
            api_base: "http://127.0.0.1:1".to_string(),
        })
        .unwrap();
        let error = dead.exchange_code(&app(), "c", "r").await.unwrap_err();
        assert!(
            error.to_string().contains("the connection failed"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_redirect_is_never_followed() {
        let mock = MockServer::start().await;
        let elsewhere = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(307)
                    .insert_header("Location", format!("{}/steal", elsewhere.uri())),
            )
            .mount(&mock)
            .await;
        let error = server_for(&mock)
            .await
            .exchange_code(&app(), "c", "r")
            .await
            .unwrap_err();
        assert!(
            matches!(error, TokenError::Refused { status: 307, .. }),
            "{error}"
        );
        assert!(elsewhere.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn the_sites_are_listed_with_the_bearer_token_and_repeats_removed() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .and(header("authorization", "Bearer access-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"id": "c1", "name": "One", "url": "https://one.atlassian.net",
                 "scopes": ["read:jira-work"], "avatarUrl": "https://x/y.png"},
                {"id": "c1", "name": "One", "url": "https://one.atlassian.net",
                 "scopes": ["search:confluence"]},
                {"id": "c2", "name": "Two", "url": "https://two.atlassian.net"},
            ])))
            .expect(1)
            .mount(&mock)
            .await;
        let sites = server_for(&mock)
            .await
            .accessible_resources(&Secret::new("access-1"))
            .await
            .unwrap();
        assert_eq!(
            sites.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(),
            ["c1", "c2"]
        );
        assert_eq!(sites[0].scopes, ["read:jira-work"]);
        assert!(sites[1].scopes.is_empty());
    }

    #[tokio::test]
    async fn listing_the_sites_fails_on_a_refusal_or_on_something_else() {
        let mock = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .respond_with(ResponseTemplate::new(401))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        let server = server_for(&mock).await;
        let error = server
            .accessible_resources(&Secret::new("a"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, TokenError::Refused { status: 401, .. }),
            "{error}"
        );
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .respond_with(ResponseTemplate::new(200).set_body_string("{\"not\": \"a list\"}"))
            .mount(&mock)
            .await;
        let error = server
            .accessible_resources(&Secret::new("a"))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("not a list of sites"), "{error}");
    }

    #[tokio::test]
    async fn a_token_is_revoked_or_the_refusal_reported() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .and(body_json(serde_json::json!({
                "client_id": "client-1",
                "client_secret": "client-secret-value",
                "token": "refresh-1",
                "token_type_hint": "refresh_token",
            })))
            .respond_with(ResponseTemplate::new(200))
            .up_to_n_times(1)
            .mount(&mock)
            .await;
        let server = server_for(&mock).await;
        server
            .revoke(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap();
        // A second call finds nothing mounted: wiremock answers 404.
        let error = server
            .revoke(&app(), &Secret::new("refresh-1"))
            .await
            .unwrap_err();
        assert!(
            matches!(error, TokenError::Refused { status: 404, .. }),
            "{error}"
        );
    }

    /// rust-works/jiraiya#624: a token request is a POST like any other, so
    /// within cancelled work it is not sent again, and the failure says so.
    /// (A refresh runs in a task of its own, which no cancel reaches.)
    #[tokio::test]
    async fn a_cancelled_token_request_is_not_sent_again() {
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "45"))
            .expect(1)
            .mount(&mock)
            .await;
        let server = server_for(&mock).await;
        let token = Secret::new("refresh-1");
        let app = app();
        let error = interrupt::scope(cancelled(), server.revoke(&app, &token))
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("did not send it again"),
            "{error}"
        );
    }

    #[test]
    fn the_same_site_listed_twice_is_one_site_but_two_ids_are_two() {
        let site = |id: &str, url: &str| Resource {
            id: id.to_string(),
            name: String::new(),
            url: url.to_string(),
            scopes: Vec::new(),
        };
        let deduped = dedupe_resources(vec![
            site("a", "https://x.atlassian.net"),
            site("a", "https://x.atlassian.net"),
            site("b", "https://x.atlassian.net"),
        ]);
        assert_eq!(deduped.len(), 2);
        assert!(dedupe_resources(Vec::new()).is_empty());
    }

    #[test]
    fn error_fields_keep_only_what_is_fit_to_show() {
        assert_eq!(
            error_fields(r#"{"error":"invalid_scope","error_description":"bad\nscope"}"#),
            (
                Some("invalid_scope".to_string()),
                Some("bad scope".to_string())
            )
        );
        for body in [
            r#"{"error":"Has Spaces"}"#,
            r#"{"error":""}"#,
            r#"{"error":7}"#,
            "not json",
            "",
        ] {
            assert_eq!(error_fields(body), (None, None), "{body}");
        }
        let long = format!(r#"{{"error_description":"{}"}}"#, "x".repeat(500));
        assert_eq!(error_fields(&long).1.unwrap().len(), MAX_DESCRIPTION_CHARS);
        assert_eq!(error_fields(r#"{"error_description":"  "}"#), (None, None));
    }

    #[test]
    fn the_reason_reads_as_much_as_there_is() {
        assert_eq!(reason_text(Some("a"), Some("b")), ": a: b");
        assert_eq!(reason_text(Some("a"), None), ": a");
        assert_eq!(reason_text(None, Some("b")), ": b");
        assert_eq!(reason_text(None, None), "");
    }

    #[test]
    fn debug_output_never_shows_a_token() {
        let grant = TokenGrant {
            access_token: Secret::new("access-token-value"),
            refresh_token: Some(Secret::new("refresh-token-value")),
            expires_in: Some(1),
            scopes: None,
        };
        let text = format!("{grant:?} {:?}", app());
        assert!(!text.contains("token-value"), "{text}");
        assert!(!text.contains("client-secret-value"), "{text}");
    }

    /// A request the server hangs up on is not the end of the lookup.
    #[tokio::test]
    async fn jira_is_asked_when_confluence_gives_no_answer() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let serve = async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let read = stream.read(&mut request).await.unwrap();
                if String::from_utf8_lossy(&request[..read]).contains("/ex/jira/") {
                    let body = r#"{"accountId":"acct"}"#;
                    let answer = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    stream.write_all(answer.as_bytes()).await.unwrap();
                }
            }
        };
        let server = AuthServer::new(Endpoints {
            auth_base: base.clone(),
            api_base: base,
        })
        .unwrap();
        let access = Secret::new("a");
        let lookup = server.current_account_id(&access, "https://example.atlassian.net", "cloud-1");
        let account = tokio::select! {
            account = lookup => account.unwrap(),
            () = serve => unreachable!("the server never stops"),
        };
        assert_eq!(account, "acct");
    }
}
