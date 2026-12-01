//! The authorization-code flow of `jiraiya login`, up to the tokens and the
//! site: the loopback listener, the authorization URL, the exchange of the
//! code and the choice of site.
//!
//! Saving, printing and prompting belong to the command
//! (`crate::cli::atlassian::login`); the browser and the prompt come in as
//! parameters, so that tests play the browser against mock servers.

use std::time::Duration;

use anyhow::{Context, Result};
use base64::Engine;
use sha2::{Digest, Sha256};
use url::Url;

use super::listener::{Callback, CallbackListener};
use super::server::{AuthServer, Resource};
use super::{OAuthEndpoints, ResolvedApp, TokenSet};
use crate::utils::secret::Secret;
use crate::utils::terminal;

/// What a login asks for.
#[derive(Debug, Clone)]
pub struct LoginRequest {
    /// The user's OAuth app.
    pub app: ResolvedApp,
    /// The scopes to request, `offline_access` included.
    pub scopes: Vec<String>,
    /// The loopback port; the callback URL registered in the app names it.
    pub port: u16,
    /// Whether to send a PKCE challenge, which Atlassian's documentation does
    /// not mention.
    pub pkce: bool,
    /// How long to wait for the browser to come back.
    pub timeout: Duration,
    /// The authorization server and gateway.
    pub endpoints: OAuthEndpoints,
}

/// What a login obtained.
#[derive(Debug)]
pub struct Granted {
    /// The tokens issued.
    pub tokens: TokenSet,
    /// The sites the tokens cover.
    pub resources: Vec<Resource>,
}

/// A random URL-safe string of `bytes` bytes of entropy.
fn random_token(bytes: usize) -> String {
    let raw: Vec<u8> = (0..bytes).map(|_| rand::random::<u8>()).collect();
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw)
}

/// The PKCE challenge of `verifier`: the unpadded URL-safe base64 of its
/// SHA-256 (RFC 7636, `S256`).
#[must_use]
pub fn pkce_challenge(verifier: &str) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// The address the browser is sent to.
///
/// # Errors
///
/// The authorization endpoint is not a URL.
pub fn authorize_url(
    endpoints: &OAuthEndpoints,
    client_id: &str,
    redirect_uri: &str,
    scopes: &[String],
    state: &str,
    challenge: Option<&str>,
) -> Result<String> {
    let mut url = Url::parse(&endpoints.authorize)
        .context("The authorization endpoint is not a valid URL")?;
    {
        let mut query = url.query_pairs_mut();
        query
            .append_pair("audience", "api.atlassian.com")
            .append_pair("client_id", client_id)
            .append_pair("scope", &scopes.join(" "))
            .append_pair("redirect_uri", redirect_uri)
            .append_pair("state", state)
            .append_pair("response_type", "code")
            .append_pair("prompt", "consent");
        if let Some(challenge) = challenge {
            query
                .append_pair("code_challenge", challenge)
                .append_pair("code_challenge_method", "S256");
        }
    }
    Ok(url.into())
}

/// Runs the flow: listens, calls `present` with the authorization URL (to
/// print it and open a browser), waits for the redirect, exchanges the code
/// and lists the sites.
///
/// The listener is bound before `present` is called, so the redirect cannot
/// arrive before something is listening, and a port in use fails before the
/// user is sent anywhere.
///
/// # Errors
///
/// The port is in use, the user refused or the wait timed out, or the
/// authorization server refused the code.
pub async fn authorize(
    request: &LoginRequest,
    present: impl FnOnce(&str) -> Result<()> + Send,
) -> Result<Granted> {
    let listener = CallbackListener::bind(request.port).await?;
    let redirect_uri = listener.redirect_uri();
    let state = random_token(32);
    let verifier = request.pkce.then(|| random_token(32));
    let challenge = verifier.as_deref().map(pkce_challenge);
    let url = authorize_url(
        &request.endpoints,
        &request.app.client_id,
        &redirect_uri,
        &request.scopes,
        &state,
        challenge.as_deref(),
    )?;
    present(&url)?;
    let code = match listener.wait(&state, request.timeout).await? {
        Callback::Code(code) => code,
        Callback::Failed { error, description } => {
            return Err(denied(&error, description.as_deref(), &request.scopes))
        }
    };
    let server = AuthServer::new(request.endpoints.clone())?;
    let verifier = verifier.map(Secret::new);
    let tokens = server
        .exchange_code(&request.app, &code, &redirect_uri, verifier.as_ref())
        .await
        .context(
            "Atlassian did not accept the authorization code. Check that the client ID and \
             secret belong to the app whose callback URL is the one printed above",
        )?;
    let resources = server.resources(&tokens.access_token).await?;
    Ok(Granted { tokens, resources })
}

/// The error for an authorization server that sent the user back with
/// `error`, in words that say what to do.
fn denied(error: &str, description: Option<&str>, scopes: &[String]) -> anyhow::Error {
    let said = description.map_or_else(String::new, |d| {
        format!(
            ": {}",
            terminal::line(d).chars().take(200).collect::<String>()
        )
    });
    let error = terminal::line(error);
    match error.as_str() {
        "access_denied" => anyhow::anyhow!(
            "Sign-in was cancelled: consent was refused at Atlassian{said}, so nothing was saved"
        ),
        "invalid_scope" => anyhow::anyhow!(
            "Atlassian refused the scopes requested ({}){said}. Add each of them to your app in \
             the developer console (Permissions), or request fewer with `--scope`",
            scopes.join(" ")
        ),
        _ => anyhow::anyhow!(
            "Atlassian sent you back with an error: {}{said}",
            error.chars().take(100).collect::<String>()
        ),
    }
}

/// Picks the site to save from those the grant covers.
///
/// `wanted` is `--site`: a site URL or a name. Without it, one site is taken;
/// several are offered to `choose` (a prompt on a terminal), which answers
/// with an index into `resources`.
///
/// # Errors
///
/// No site, no site matching `wanted`, or several with nobody to choose.
pub fn choose_site<'a>(
    resources: &'a [Resource],
    wanted: Option<&str>,
    choose: impl FnOnce(&[Resource]) -> Result<usize>,
) -> Result<&'a Resource> {
    if resources.is_empty() {
        anyhow::bail!(
            "The grant covers no site. Jira and Confluence scopes must be added to your app in \
             the developer console, and the account must have access to a site"
        );
    }
    if let Some(wanted) = wanted {
        let wanted = wanted.trim();
        let normalised = wanted.trim_end_matches('/').to_ascii_lowercase();
        let matching: Vec<&Resource> = resources
            .iter()
            .filter(|r| {
                r.url.trim_end_matches('/').to_ascii_lowercase() == normalised
                    || r.name.eq_ignore_ascii_case(wanted)
            })
            .collect();
        return match matching.as_slice() {
            [one] => Ok(one),
            [] => Err(anyhow::anyhow!(
                "No site named or addressed `{}` is covered by the grant; it covers: {}",
                terminal::line(wanted),
                site_list(resources)
            )),
            several => Err(anyhow::anyhow!(
                "`{}` matches {} sites: {}; give the URL of the one you mean",
                terminal::line(wanted),
                several.len(),
                site_list_of(several)
            )),
        };
    }
    match resources {
        [only] => Ok(only),
        several => {
            let index = choose(several)?;
            several
                .get(index)
                .context("That is not one of the sites offered")
        }
    }
}

/// The sites as one line, for messages.
#[must_use]
pub fn site_list(resources: &[Resource]) -> String {
    site_list_of(&resources.iter().collect::<Vec<_>>())
}

/// [`site_list`] of some of the sites.
fn site_list_of(resources: &[&Resource]) -> String {
    resources
        .iter()
        .map(|r| format!("{} ({})", terminal::line(&r.name), terminal::line(&r.url)))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Mutex;

    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::oauth::fixtures::{endpoints, token_body, CLIENT_ID, CLIENT_SECRET};

    fn request(server: &MockServer, port: u16) -> LoginRequest {
        LoginRequest {
            app: ResolvedApp {
                client_id: CLIENT_ID.to_string(),
                client_secret: Secret::new(CLIENT_SECRET),
            },
            scopes: vec!["read:jira-work".to_string(), "offline_access".to_string()],
            port,
            pkce: false,
            timeout: Duration::from_secs(10),
            endpoints: endpoints(server),
        }
    }

    /// Plays the browser: GETs `target` of the loopback listener, as a browser
    /// redirected from Atlassian would.
    async fn browser(port: u16, target: String) -> String {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    fn query(url: &str) -> std::collections::HashMap<String, String> {
        Url::parse(url)
            .unwrap()
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect()
    }

    /// A free port, found by binding and releasing one.
    async fn free_port() -> u16 {
        CallbackListener::bind(0).await.unwrap().port()
    }

    async fn mock_token_and_sites(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(token_body("access-1", "refresh-1")),
            )
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .and(header("Authorization", "Bearer access-1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([
                {"id": "cloud-1", "name": "example", "url": "https://example.atlassian.net", "scopes": []}
            ])))
            .mount(server)
            .await;
    }

    #[test]
    fn the_pkce_challenge_matches_the_rfc_example() {
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn the_authorization_url_carries_what_atlassian_documents() {
        let endpoints = OAuthEndpoints::default();
        let url = authorize_url(
            &endpoints,
            "id",
            "http://localhost:8976/callback",
            &["read:jira-work".to_string(), "offline_access".to_string()],
            "st",
            None,
        )
        .unwrap();
        assert!(url.starts_with("https://auth.atlassian.com/authorize?"));
        let query = query(&url);
        assert_eq!(query["audience"], "api.atlassian.com");
        assert_eq!(query["client_id"], "id");
        assert_eq!(query["scope"], "read:jira-work offline_access");
        assert_eq!(query["redirect_uri"], "http://localhost:8976/callback");
        assert_eq!(query["state"], "st");
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["prompt"], "consent");
        assert!(!query.contains_key("code_challenge"));
        assert!(!url.contains("client_secret"));

        let with = authorize_url(&endpoints, "id", "r", &[], "st", Some("chal")).unwrap();
        let with = self::query(&with);
        assert_eq!(with["code_challenge"], "chal");
        assert_eq!(with["code_challenge_method"], "S256");

        let bad = OAuthEndpoints {
            authorize: "not a url".to_string(),
            ..endpoints
        };
        assert!(authorize_url(&bad, "id", "r", &[], "s", None).is_err());
    }

    #[test]
    fn random_tokens_are_long_and_differ() {
        let (a, b) = (random_token(32), random_token(32));
        assert_ne!(a, b);
        assert_eq!(a.len(), 43);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    #[tokio::test]
    async fn a_login_runs_from_the_url_to_the_tokens_and_the_sites() {
        let server = MockServer::start().await;
        mock_token_and_sites(&server).await;
        let port = free_port().await;
        let shown = Mutex::new(String::new());
        let page = Mutex::new(None);

        let granted = authorize(&request(&server, port), |url| {
            *shown.lock().unwrap() = url.to_string();
            let query = query(url);
            let target = format!("/callback?code=the-code&state={}", query["state"]);
            *page.lock().unwrap() = Some(tokio::spawn(browser(port, target)));
            Ok(())
        })
        .await
        .unwrap();

        let query = query(&shown.lock().unwrap());
        assert_eq!(
            query["redirect_uri"],
            format!("http://localhost:{port}/callback")
        );
        assert_eq!(query["scope"], "read:jira-work offline_access");
        assert!(query["state"].len() >= 43);
        assert!(!query.contains_key("code_challenge"), "PKCE is opt-in");
        let handle = page.lock().unwrap().take().unwrap();
        let answer = handle.await.unwrap();
        assert!(answer.contains("Signed in"), "{answer}");
        assert_eq!(granted.tokens.access_token.expose_secret(), "access-1");
        assert_eq!(granted.resources.len(), 1);
        assert_eq!(granted.resources[0].id, "cloud-1");

        let exchange = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.url.path() == "/oauth/token")
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&exchange.body).unwrap();
        assert_eq!(body["grant_type"], "authorization_code");
        assert_eq!(body["code"], "the-code");
        assert_eq!(
            body["redirect_uri"],
            format!("http://localhost:{port}/callback")
        );
        assert_eq!(body["client_secret"], CLIENT_SECRET);
        assert!(body.get("code_verifier").is_none());
    }

    #[tokio::test]
    async fn pkce_sends_a_challenge_and_the_matching_verifier() {
        let server = MockServer::start().await;
        mock_token_and_sites(&server).await;
        let port = free_port().await;
        let mut login = request(&server, port);
        login.pkce = true;
        let challenge = Mutex::new(String::new());

        authorize(&login, |url| {
            let query = query(url);
            assert_eq!(query["code_challenge_method"], "S256");
            *challenge.lock().unwrap() = query["code_challenge"].clone();
            let target = format!("/callback?code=c&state={}", query["state"]);
            tokio::spawn(browser(port, target));
            Ok(())
        })
        .await
        .unwrap();

        let exchange = server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .find(|r| r.url.path() == "/oauth/token")
            .unwrap();
        let body: serde_json::Value = serde_json::from_slice(&exchange.body).unwrap();
        let verifier = body["code_verifier"].as_str().unwrap();
        assert_eq!(pkce_challenge(verifier), *challenge.lock().unwrap());
    }

    #[tokio::test]
    async fn refusing_consent_ends_the_login_before_any_token_request() {
        let server = MockServer::start().await;
        let port = free_port().await;
        let error = authorize(&request(&server, port), |url| {
            let target = format!(
                "/callback?error=access_denied&error_description=nope&state={}",
                query(url)["state"]
            );
            tokio::spawn(browser(port, target));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("Sign-in was cancelled"), "{error}");
        assert!(error.contains("nothing was saved"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_scope_the_app_lacks_says_what_to_add() {
        let server = MockServer::start().await;
        let port = free_port().await;
        let error = authorize(&request(&server, port), |url| {
            let target = format!(
                "/callback?error=invalid_scope&error_description=Bad+scope&state={}",
                query(url)["state"]
            );
            tokio::spawn(browser(port, target));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("read:jira-work offline_access"), "{error}");
        assert!(error.contains("developer console"), "{error}");
        assert!(error.contains("Bad scope"), "{error}");
    }

    #[tokio::test]
    async fn another_error_is_shown_as_one_clean_line() {
        let error = denied("weird\u{1b}[2J\nerror", Some("a\nb"), &[]).to_string();
        assert!(
            !error.contains('\u{1b}') && !error.contains('\n'),
            "{error:?}"
        );
        assert!(error.contains("weird"), "{error}");
        assert!(error.contains("Atlassian sent you back with an error"));
    }

    #[tokio::test]
    async fn a_code_atlassian_refuses_is_explained() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(400).set_body_json(json!({"error": "invalid_client"})),
            )
            .mount(&server)
            .await;
        let port = free_port().await;
        let error = authorize(&request(&server, port), |url| {
            let target = format!("/callback?code=c&state={}", query(url)["state"]);
            tokio::spawn(browser(port, target));
            Ok(())
        })
        .await
        .unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("did not accept the authorization code"),
            "{text}"
        );
        assert!(text.contains("invalid_client"), "{text}");
        assert!(!text.contains(CLIENT_SECRET));
    }

    #[tokio::test]
    async fn a_port_in_use_fails_before_the_browser_is_sent_anywhere() {
        let server = MockServer::start().await;
        let held = CallbackListener::bind(0).await.unwrap();
        let called = Mutex::new(false);
        let error = authorize(&request(&server, held.port()), |_| {
            *called.lock().unwrap() = true;
            Ok(())
        })
        .await
        .unwrap_err();
        assert!(!*called.lock().unwrap());
        assert!(format!("{error:#}").contains("--port"));
    }

    #[tokio::test]
    async fn a_login_nobody_completes_times_out() {
        let server = MockServer::start().await;
        let mut login = request(&server, free_port().await);
        login.timeout = Duration::from_millis(50);
        let error = authorize(&login, |_| Ok(())).await.unwrap_err().to_string();
        assert!(error.contains("Timed out"), "{error}");
    }

    #[tokio::test]
    async fn a_failure_to_present_the_url_ends_the_login() {
        let server = MockServer::start().await;
        let error = authorize(&request(&server, free_port().await), |_| {
            anyhow::bail!("no way to show it")
        })
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(error, "no way to show it");
    }

    fn site(id: &str, name: &str, url: &str) -> Resource {
        Resource {
            id: id.to_string(),
            name: name.to_string(),
            url: url.to_string(),
            scopes: Vec::new(),
        }
    }

    #[test]
    fn one_site_is_taken_without_asking() {
        let sites = [site("1", "one", "https://one.atlassian.net")];
        let chosen = choose_site(&sites, None, |_| panic!("not asked")).unwrap();
        assert_eq!(chosen.id, "1");
    }

    #[test]
    fn several_sites_are_offered_and_the_answer_picked() {
        let sites = [
            site("1", "one", "https://one.atlassian.net"),
            site("2", "two", "https://two.atlassian.net"),
        ];
        assert_eq!(choose_site(&sites, None, |_| Ok(1)).unwrap().id, "2");
        let error = choose_site(&sites, None, |_| Ok(5))
            .unwrap_err()
            .to_string();
        assert!(error.contains("not one of the sites offered"));
        let error = choose_site(&sites, None, |_| anyhow::bail!("no terminal"))
            .unwrap_err()
            .to_string();
        assert_eq!(error, "no terminal");
    }

    #[test]
    fn a_wanted_site_is_found_by_url_or_name_and_never_asked_about() {
        let sites = [
            site("1", "One", "https://one.atlassian.net"),
            site("2", "Two", "https://two.atlassian.net"),
        ];
        for wanted in [
            "https://two.atlassian.net",
            "HTTPS://Two.atlassian.net/",
            "two",
            " TWO ",
        ] {
            assert_eq!(
                choose_site(&sites, Some(wanted), |_| panic!("not asked"))
                    .unwrap()
                    .id,
                "2",
                "{wanted}"
            );
        }
        let error = choose_site(&sites, Some("three\u{1b}[0m"), |_| Ok(0))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("No site named or addressed `three[0m`"),
            "{error}"
        );
        assert!(error.contains("One (https://one.atlassian.net)"), "{error}");
        assert!(!error.contains('\u{1b}'));
    }

    #[test]
    fn a_name_that_two_sites_share_is_not_guessed() {
        let sites = [
            site("1", "Acme", "https://acme-one.atlassian.net"),
            site("2", "Acme", "https://acme-two.atlassian.net"),
        ];
        let error = choose_site(&sites, Some("acme"), |_| Ok(0))
            .unwrap_err()
            .to_string();
        assert!(error.contains("matches 2 sites"), "{error}");
        assert!(error.contains("acme-two.atlassian.net"), "{error}");
        // The URL tells them apart.
        let chosen =
            choose_site(&sites, Some("https://acme-two.atlassian.net"), |_| Ok(0)).unwrap();
        assert_eq!(chosen.id, "2");
    }

    #[test]
    fn no_site_at_all_says_what_to_check() {
        let error = choose_site(&[], None, |_| Ok(0)).unwrap_err().to_string();
        assert!(error.contains("covers no site"));
        assert!(error.contains("scopes"));
    }
}
