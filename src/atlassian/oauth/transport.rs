//! How a request is sent when the credentials are an OAuth login.
//!
//! The REST client builds every URL from the site (`https://x.atlassian.net/...`),
//! as it does for an API token. An OAuth token is accepted only by the API
//! gateway, so each URL is mapped to it ([`Gateway::route`]) just before it is
//! sent, and the token is attached to nothing else:
//!
//! - a redirect is followed here, by hand, and the `Authorization` header goes
//!   along only while the target is still the gateway (or this login's own
//!   site, which is mapped back to the gateway); a redirect to any other host,
//!   such as the media host a Jira attachment is stored on, is followed
//!   *without* it, and never regains it;
//! - only a `GET` follows a redirect, and only a few times, unless it is sent
//!   with [`Redirects::Keep`] to read where the redirect points;
//! - a 401 first refreshes the token and sends the request once more
//!   ([`Session::refresh_after_unauthorized`]), and one that says the token's
//!   scopes do not match becomes an error naming the scopes the operation needs;
//! - once a stop is requested ([`interrupt`]), a request that changes the site
//!   is not sent again after that refresh. A first send is not refused here:
//!   a caller whose request must not follow a stop asks at the start of the
//!   function that sends it, which is called once the token is had
//!   (rust-works/jiraiya#710).
//!
//! What goes over the wire, retries and the request log stay with the client:
//! this module is handed a function that sends one hop.

use std::future::Future;

use anyhow::{bail, Result};
use reqwest::header::{HeaderValue, LOCATION};
use reqwest::{Method, Response, StatusCode, Url};

use crate::atlassian::error::AtlassianError;
use crate::atlassian::interrupt;
use crate::atlassian::oauth::gateway::Gateway;
use crate::atlassian::oauth::scopes;
use crate::atlassian::oauth::session::{Session, Token};
use crate::atlassian::oauth::token::{AuthServer, TokenError};
use crate::atlassian::oauth::{Endpoints, OAuthCredentials};
use crate::utils::http::NotResent;
use crate::utils::secret::Secret;

/// Marks a response that was sent with an OAuth login, in its extensions, so
/// that an error made from it can say how an OAuth login is renewed.
#[derive(Debug, Clone, Copy)]
pub(crate) struct OAuthResponse;

/// How many redirects a `GET` follows.
const MAX_REDIRECTS: usize = 5;

/// The OAuth half of an `AtlassianClient`.
pub(crate) struct OAuthTransport {
    gateway: Gateway,
    session: Session,
    granted: Vec<String>,
    /// The site the login is for, and where the servers are: what asking
    /// which account a token is of takes.
    site_url: String,
    cloud_id: String,
    endpoints: Endpoints,
    required: std::sync::Mutex<Option<Required>>,
}

/// The one account requests may be made as.
struct Required {
    account_id: String,
    /// The last access token seen to be that account's.
    verified: Option<Secret>,
}

/// Whether a `GET` follows the redirects it is answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Redirects {
    /// Follow them, as every request does unless it says otherwise.
    Follow,
    /// Return the redirect itself, for a caller that only reads its
    /// `Location` (such as the media ID of a Jira attachment).
    Keep,
}

/// A response, and whether the request that got it was still on the gateway.
struct Followed {
    response: Response,
    on_gateway: bool,
}

impl OAuthTransport {
    /// The scopes the login records it was granted.
    pub(crate) fn granted(&self) -> &[String] {
        &self.granted
    }

    /// The access and refresh tokens requests are being made with.
    pub(crate) async fn tokens(&self) -> (Option<Secret>, Option<Secret>) {
        self.session.tokens().await
    }

    /// The transport for `credentials` on the site at `site_url`.
    ///
    /// # Errors
    ///
    /// When the cloud ID or the gateway address is not usable.
    pub(crate) fn new(credentials: &OAuthCredentials, site_url: &str) -> Result<Self> {
        Ok(Self {
            gateway: Gateway::new(
                &credentials.runtime.endpoints.api_base,
                site_url,
                &credentials.cloud_id,
            )?,
            session: Session::new(credentials, site_url),
            granted: credentials.scopes.clone(),
            site_url: site_url.to_string(),
            cloud_id: credentials.cloud_id.clone(),
            endpoints: credentials.runtime.endpoints.clone(),
            required: std::sync::Mutex::new(None),
        })
    }

    /// From now on, sends a request only with a token of the account
    /// `account_id`. A token is asked about before its first use, whether the
    /// session refreshed it or adopted it from `settings.json`, where another
    /// login may have written it.
    pub(crate) fn require_account(&self, account_id: &str) {
        let mut required = self.required();
        if required
            .as_ref()
            .is_none_or(|held| held.account_id != account_id)
        {
            *required = Some(Required {
                account_id: account_id.to_string(),
                verified: None,
            });
        }
    }

    fn required(&self) -> std::sync::MutexGuard<'_, Option<Required>> {
        self.required
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// The account `token` still has to be shown to be of, if any.
    fn unverified(&self, token: &Token) -> Option<String> {
        let required = self.required();
        let required = required.as_ref()?;
        (required.verified.as_ref() != Some(&token.secret)).then(|| required.account_id.clone())
    }

    /// Asks which account `token` is of, and remembers it when it is
    /// `account_id`.
    async fn verify(&self, token: &Token, account_id: &str) -> Result<()> {
        let account = AuthServer::new(self.endpoints.clone())?
            .current_account_id(&token.secret, &self.site_url, &self.cloud_id)
            .await?;
        if account != account_id {
            bail!("it is another account");
        }
        if let Some(required) = self.required().as_mut() {
            required.verified = Some(token.secret.clone());
        }
        Ok(())
    }

    /// Sends the request for `url` and returns the response.
    ///
    /// `hop` sends one request, to the URL it is given with the header it is
    /// given (none off the gateway), and returns its response, retries and
    /// logging included. It is called once the token is had, after any wait
    /// for a refresh, and an error it returns is returned as it is. A `GET`
    /// follows the redirects it is answered with unless `redirects` is
    /// [`Redirects::Keep`].
    ///
    /// # Errors
    ///
    /// When the URL is not one OAuth may send to, no token can be had, a
    /// refresh fails, or the operation needs a scope the token lacks.
    pub(crate) async fn send<F, Fut>(
        &self,
        method: &Method,
        url: &str,
        redirects: Redirects,
        hop: F,
    ) -> Result<Response>
    where
        F: Fn(Url, Option<HeaderValue>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<Response>> + Send,
    {
        let mut response = self.send_marked(method, url, redirects, hop).await?;
        response.extensions_mut().insert(OAuthResponse);
        Ok(response)
    }

    async fn send_marked<F, Fut>(
        &self,
        method: &Method,
        url: &str,
        redirects: Redirects,
        hop: F,
    ) -> Result<Response>
    where
        F: Fn(Url, Option<HeaderValue>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<Response>> + Send,
    {
        let mut refreshed = false;
        loop {
            let token = self.session.token().await?;
            // With this very token, which is the one sent below.
            if let Some(account_id) = self.unverified(&token) {
                if let Err(error) = self.verify(&token, &account_id).await {
                    let unauthorized = matches!(
                        error.downcast_ref(),
                        Some(TokenError::Refused { status: 401, .. })
                    );
                    if unauthorized
                        && !refreshed
                        && self
                            .session
                            .refresh_after_unauthorized(token.generation)
                            .await?
                    {
                        refreshed = true;
                        continue;
                    }
                    return Err(AtlassianError::OAuthAccountUnverified(format!("{error:#}")).into());
                }
            }
            // A write is not sent again after the refresh a 401 led to once
            // its call is cancelled, as the retry loop does not send it again
            // either. Asked here, past every wait before the resend.
            if refreshed && !method.is_safe() && interrupt::requested() {
                let status = StatusCode::UNAUTHORIZED.as_u16();
                return Err(NotResent { status }.into());
            }
            let followed = self.follow(method, url, &token, redirects, &hop).await?;
            if !followed.on_gateway || followed.response.status() != StatusCode::UNAUTHORIZED {
                return Ok(followed.response);
            }
            // A token that lacks a scope is refused again after a refresh, so
            // the body is read first: that answer is the error, with no
            // refresh behind it.
            let response = self
                .explain_unauthorized(method, url, followed.response)
                .await?;
            if !refreshed
                && self
                    .session
                    .refresh_after_unauthorized(token.generation)
                    .await?
            {
                refreshed = true;
                continue;
            }
            return Ok(response);
        }
    }

    /// Sends the request and follows its redirects.
    async fn follow<F, Fut>(
        &self,
        method: &Method,
        url: &str,
        token: &Token,
        redirects: Redirects,
        hop: &F,
    ) -> Result<Followed>
    where
        F: Fn(Url, Option<HeaderValue>) -> Fut + Send + Sync,
        Fut: Future<Output = Result<Response>> + Send,
    {
        let mut target = self.gateway.route(url)?;
        let mut on_gateway = true;
        let mut followed = 0;
        loop {
            let auth = if on_gateway {
                Some(bearer(token)?)
            } else {
                None
            };
            let response = hop(target.clone(), auth).await?;
            let redirected = redirects == Redirects::Follow
                && matches!(response.status().as_u16(), 301 | 302 | 303 | 307 | 308);
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let (true, true, Some(location)) = (redirected, *method == Method::GET, location)
            else {
                return Ok(Followed {
                    response,
                    on_gateway,
                });
            };
            followed += 1;
            if followed > MAX_REDIRECTS {
                bail!("Atlassian redirected the request more than {MAX_REDIRECTS} times");
            }
            let Ok(next) = target.join(&location) else {
                bail!("Atlassian redirected the request to a location that is not a URL");
            };
            if !matches!(next.scheme(), "http" | "https") {
                bail!(
                    "Atlassian redirected the request to a {} URL",
                    next.scheme()
                );
            }
            if on_gateway && self.gateway.is_ours(&next) {
                target = self.gateway.route(next.as_str())?;
            } else {
                on_gateway = false;
                target = next;
            }
        }
    }

    /// The answer to a 401: an error that names the scopes when the token
    /// lacks one, and the response, rebuilt after its body was read,
    /// otherwise.
    async fn explain_unauthorized(
        &self,
        method: &Method,
        url: &str,
        response: Response,
    ) -> Result<Response> {
        let status = response.status();
        let version = response.version();
        let headers = response.headers().clone();
        let body = response.bytes().await.unwrap_or_default();
        if scopes::is_scope_mismatch(&String::from_utf8_lossy(&body)) {
            let path = Url::parse(url).map_or_else(|_| url.to_string(), |u| u.path().to_string());
            return Err(
                AtlassianError::OAuthScopeMismatch(scopes::scope_mismatch_hint(
                    method.as_str(),
                    &path,
                    &self.granted,
                ))
                .into(),
            );
        }
        let mut rebuilt = http::Response::new(body);
        *rebuilt.status_mut() = status;
        *rebuilt.version_mut() = version;
        *rebuilt.headers_mut() = headers;
        Ok(Response::from(rebuilt))
    }
}

/// The `Authorization` header for `token`, marked sensitive so it is never
/// shown.
fn bearer(token: &Token) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.secret.expose_secret()))
        .map_err(|_| anyhow::anyhow!("the Atlassian OAuth token contains invalid characters"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::atlassian::interrupt::test_support::cancelled;
    use crate::atlassian::oauth::{now_unix, Endpoints, OAuthRuntime, TokenHome};
    use crate::test_support::env::MapEnv;
    use crate::utils::secret::Secret;
    use wiremock::matchers::{body_partial_json, header, header_exists, method, path};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    const CLOUD: &str = "cloud-1";

    /// A gateway server, a second server that stands for any other host, and
    /// a settings file for the tokens. The site is the gateway's own address
    /// under another name (`localhost`), so it is another origin.
    struct Fixture {
        dir: tempfile::TempDir,
        gateway: MockServer,
        other: MockServer,
    }

    impl Fixture {
        async fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                gateway: MockServer::start().await,
                other: MockServer::start().await,
            }
        }

        fn site(&self) -> String {
            let port = self.gateway.address().port();
            format!("http://localhost:{port}")
        }

        fn transport(&self, scopes: &[&str], expires_in: i64) -> OAuthTransport {
            let settings = self.dir.path().join("settings.json");
            std::fs::write(
                &settings,
                serde_json::json!({"env": {
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a1",
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r1",
                    "ATLASSIAN_OAUTH_CLOUD_ID": CLOUD,
                    "ATLASSIAN_INSTANCE_URL": self.site(),
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": "client-secret-value",
                }})
                .to_string(),
            )
            .unwrap();
            let credentials = OAuthCredentials {
                access_token: Some(Secret::new("a1")),
                refresh_token: Some(Secret::new("r1")),
                expires_at: Some(now_unix() + expires_in),
                cloud_id: CLOUD.to_string(),
                scopes: scopes.iter().map(ToString::to_string).collect(),
                account_id: None,
                home: TokenHome {
                    settings_path: Some(settings),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: self.gateway.uri(),
                        api_base: self.gateway.uri(),
                    },
                    env: Arc::new(MapEnv::new()),
                },
            };
            OAuthTransport::new(&credentials, &self.site()).unwrap()
        }
    }

    /// Sends one hop with a client that follows nothing, as the real client does.
    async fn hop(url: Url, auth: Option<HeaderValue>) -> Result<Response> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut request = client.get(url);
        if let Some(auth) = auth {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }
        Ok(request.send().await?)
    }

    async fn post_hop(url: Url, auth: Option<HeaderValue>) -> Result<Response> {
        let client = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();
        let mut request = client.post(url);
        if let Some(auth) = auth {
            request = request.header(reqwest::header::AUTHORIZATION, auth);
        }
        Ok(request.send().await?)
    }

    fn redirect_to(location: &str) -> ResponseTemplate {
        ResponseTemplate::new(302).insert_header("location", location)
    }

    fn has_authorization(request: &Request) -> bool {
        request.headers.contains_key("authorization")
    }

    #[tokio::test]
    async fn a_jira_request_goes_to_the_gateway_with_the_bearer_token() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/myself")))
            .and(header("authorization", "Bearer a1"))
            .respond_with(ResponseTemplate::new(200).set_body_string("me"))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/myself", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "me");
    }

    #[tokio::test]
    async fn a_confluence_request_keeps_its_wiki_prefix_on_the_gateway() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/confluence/{CLOUD}/wiki/api/v2/pages")))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/wiki/api/v2/pages?limit=1", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[tokio::test]
    async fn a_confluence_download_is_refused_before_anything_is_sent() {
        let fx = Fixture::new().await;
        let url = format!("{}/wiki/download/attachments/1/x.txt", fx.site());
        let error = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("does not accept an OAuth token"));
        assert!(fx.gateway.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_url_on_another_host_is_refused_before_anything_is_sent() {
        let fx = Fixture::new().await;
        let url = format!("{}/rest/api/3/myself", fx.other.uri());
        let error = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not the site this login is for"));
        assert!(fx.other.received_requests().await.unwrap().is_empty());
        assert!(fx.gateway.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_to_another_host_is_followed_without_the_token() {
        let fx = Fixture::new().await;
        let media = format!("{}/media/file", fx.other.uri());
        Mock::given(method("GET"))
            .and(path(format!(
                "/ex/jira/{CLOUD}/rest/api/3/attachment/content/1"
            )))
            .and(header_exists("authorization"))
            .respond_with(redirect_to(&media))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(path("/media/file"))
            .respond_with(ResponseTemplate::new(200).set_body_string("bytes"))
            .mount(&fx.other)
            .await;
        let url = format!("{}/rest/api/3/attachment/content/1", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "bytes");
        let seen = fx.other.received_requests().await.unwrap();
        assert_eq!(seen.len(), 1);
        assert!(
            !has_authorization(&seen[0]),
            "the token went to another host"
        );
    }

    #[tokio::test]
    async fn a_host_that_was_left_never_gives_the_token_back() {
        let fx = Fixture::new().await;
        // gateway -> other -> back to the gateway: the header stays off.
        let back = format!("{}/ex/jira/{CLOUD}/rest/api/3/final", fx.gateway.uri());
        let away = format!("{}/away", fx.other.uri());
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/start")))
            .respond_with(redirect_to(&away))
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(path("/away"))
            .respond_with(redirect_to(&back))
            .mount(&fx.other)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/final")))
            .respond_with(ResponseTemplate::new(200))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/start", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let seen = fx.gateway.received_requests().await.unwrap();
        let last = seen.last().unwrap();
        assert!(last.url.path().ends_with("/final"));
        assert!(
            !has_authorization(last),
            "a host that was left got the token back"
        );
    }

    #[tokio::test]
    async fn a_redirect_to_the_logins_own_site_goes_back_through_the_gateway() {
        let fx = Fixture::new().await;
        let site_url = format!("{}/rest/api/3/moved", fx.site());
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/old")))
            .respond_with(redirect_to(&site_url))
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/moved")))
            .and(header("authorization", "Bearer a1"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/old", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[tokio::test]
    async fn a_relative_redirect_stays_on_the_gateway() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/old")))
            .respond_with(redirect_to(&format!("/ex/jira/{CLOUD}/rest/api/3/new")))
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/new")))
            .and(header_exists("authorization"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/old", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[tokio::test]
    async fn too_many_redirects_are_an_error() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(redirect_to(&format!("/ex/jira/{CLOUD}/rest/api/3/loop")))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/loop", fx.site());
        let error = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("more than 5 times"));
        assert_eq!(
            fx.gateway.received_requests().await.unwrap().len(),
            MAX_REDIRECTS + 1
        );
    }

    #[tokio::test]
    async fn a_redirect_to_a_non_web_scheme_is_an_error() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(redirect_to("file:///etc/passwd"))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/x", fx.site());
        let error = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("file URL"));
    }

    #[tokio::test]
    async fn a_redirect_that_is_not_a_url_is_an_error() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(redirect_to("http://["))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/x", fx.site());
        let error = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("not a URL"));
    }

    #[tokio::test]
    async fn only_a_get_follows_a_redirect() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .respond_with(redirect_to(&format!("{}/elsewhere", fx.other.uri())))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/issue", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::POST, &url, Redirects::Follow, post_hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 302);
        assert!(fx.other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_get_that_keeps_redirects_returns_the_redirect_unfollowed() {
        let fx = Fixture::new().await;
        let media = format!("{}/file/abc/binary", fx.other.uri());
        Mock::given(method("GET"))
            .and(path(format!(
                "/ex/jira/{CLOUD}/rest/api/3/attachment/content/1"
            )))
            .and(header_exists("authorization"))
            .respond_with(redirect_to(&media))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/attachment/content/1", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Keep, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 302);
        assert_eq!(
            response.headers().get(LOCATION).unwrap().to_str().unwrap(),
            media
        );
        assert!(fx.other.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_redirect_without_a_location_is_returned_as_it_is() {
        let fx = Fixture::new().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(302))
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/x", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 302);
    }

    #[tokio::test]
    async fn a_401_refreshes_the_token_and_sends_the_request_once_more() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_partial_json(serde_json::json!({
                "grant_type": "refresh_token",
                "refresh_token": "r1",
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer a1"))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer a2"))
            .respond_with(ResponseTemplate::new(200).set_body_string("ok"))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/myself", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.text().await.unwrap(), "ok");
        let stored: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fx.dir.path().join("settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(stored["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r2");
    }

    /// rust-works/jiraiya#624: once its call is cancelled, a write is not
    /// sent again after the refresh a 401 leads to.
    #[tokio::test]
    async fn a_cancelled_write_is_not_sent_again_after_a_refresh() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("POST"))
            .and(path(format!("/ex/jira/{CLOUD}/rest/api/3/issue")))
            .respond_with(ResponseTemplate::new(401))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/issue", fx.site());
        let error = interrupt::scope(
            cancelled(),
            fx.transport(&[], 3600)
                .send(&Method::POST, &url, Redirects::Follow, post_hop),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            "HTTP 401: the request was cancelled, so jiraiya did not send it again"
        );
    }

    #[tokio::test]
    async fn a_401_that_stays_a_401_after_a_refresh_is_returned_unchanged() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .respond_with(
                ResponseTemplate::new(401)
                    .insert_header("x-trace", "t1")
                    .set_body_string("nope"),
            )
            .expect(2)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/myself", fx.site());
        let response = fx
            .transport(&[], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 401);
        assert_eq!(response.headers()["x-trace"], "t1");
        assert_eq!(response.text().await.unwrap(), "nope");
    }

    #[tokio::test]
    async fn a_scope_mismatch_names_the_scopes_to_add() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
            })))
            .expect(0)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401).set_body_json(serde_json::json!({
                "code": 401,
                "message": "Unauthorized; scope does not match"
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/myself", fx.site());
        let error = fx
            .transport(&["read:jira-work"], 3600)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("read:jira-user"), "{text}");
        assert!(text.contains("`jiraiya login` again"), "{text}");
        assert!(matches!(
            error.downcast_ref::<AtlassianError>(),
            Some(AtlassianError::OAuthScopeMismatch(_))
        ));
        assert!(!text.contains("Bearer"), "{text}");
        // One request, and no refresh: the token endpoint was never called.
        let seen = fx.gateway.received_requests().await.unwrap();
        assert_eq!(seen.len(), 1, "{seen:?}");
        assert_eq!(seen[0].method.as_str(), "GET");
    }

    #[tokio::test]
    async fn an_expiring_token_is_refreshed_before_the_request() {
        let fx = Fixture::new().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": "a2",
                "refresh_token": "r2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        Mock::given(method("GET"))
            .and(header("authorization", "Bearer a2"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&fx.gateway)
            .await;
        let url = format!("{}/rest/api/3/myself", fx.site());
        let response = fx
            .transport(&[], 5)
            .send(&Method::GET, &url, Redirects::Follow, hop)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
    }

    #[test]
    fn a_cloud_id_that_is_not_plain_is_refused() {
        let credentials = OAuthCredentials {
            access_token: Some(Secret::new("a1")),
            refresh_token: None,
            expires_at: None,
            cloud_id: "../x".to_string(),
            scopes: Vec::new(),
            account_id: None,
            home: TokenHome::default(),
            runtime: OAuthRuntime::default(),
        };
        assert!(OAuthTransport::new(&credentials, "https://example.atlassian.net").is_err());
    }

    #[test]
    fn a_token_with_a_control_character_is_not_sent() {
        let token = Token {
            secret: Secret::new("bad\ntoken"),
            generation: 0,
        };
        let error = bearer(&token).unwrap_err();
        assert!(!format!("{error:#}").contains("bad"));
    }

    #[test]
    fn the_bearer_header_is_sensitive() {
        let token = Token {
            secret: Secret::new("tok"),
            generation: 0,
        };
        let header = bearer(&token).unwrap();
        assert!(header.is_sensitive());
        assert!(!format!("{header:?}").contains("tok"));
    }
}
