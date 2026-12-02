//! `jiraiya login`: sign in to Atlassian Cloud with OAuth 2.0 (3LO) in the
//! browser (rust-works/jiraiya#606), and the OAuth half of `logout` and
//! `auth status`.
//!
//! The command resolves the user's OAuth app, runs the flow of
//! [`crate::atlassian::oauth::flow`] and saves the result. Everything it needs
//! from the outside (the browser, the prompt, the endpoints, the environment
//! and the settings file) is a parameter of `run_login`, which the tests
//! drive against mock servers.

use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::Parser;

use super::web::{has_display, Opener, Os, SystemOpener};
use crate::atlassian::auth;
use crate::atlassian::oauth::flow::{self, LoginRequest};
use crate::atlassian::oauth::server::{AuthServer, Resource};
use crate::atlassian::oauth::{
    self, store, ClientApp, OAuthCredentials, OAuthEndpoints, ATLASSIAN_OAUTH_ACCESS_TOKEN,
    ATLASSIAN_OAUTH_REFRESH_TOKEN, DEFAULT_REDIRECT_PORT, JIRAIYA_OAUTH_REDIRECT_PORT,
};
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret_env::secret_var_is_set;
use crate::utils::settings::{active_profile_from, profile_suffix, NoProcessEnv, Settings};
use crate::utils::terminal::{self, safe_write, safe_writeln};

/// The seconds a login waits for the browser by default.
const DEFAULT_TIMEOUT_SECS: u64 = 300;

/// Signs in to Atlassian Cloud with OAuth 2.0 in the browser, with your own
/// OAuth app.
///
/// Prints the sign-in URL, opens it in the browser, waits for the redirect to
/// `http://localhost:<port>/callback`, and saves the tokens and the site to
/// the active profile in `~/.jiraiya/settings.json`. Later commands refresh
/// the access token on their own.
///
/// The app is the one you registered in the Atlassian developer console, with
/// that callback URL and the Jira and Confluence scopes; give jiraiya its
/// client ID in `JIRAIYA_OAUTH_CLIENT_ID` and its secret in
/// `JIRAIYA_OAUTH_CLIENT_SECRET` (or `_FILE`, `_COMMAND` or `_ENV` of it).
/// See docs/oauth.md.
#[derive(Parser)]
pub struct OAuthLoginCommand {
    /// The site to sign in to when the sign-in covers several: its URL or its
    /// name. Without it, a prompt on a terminal, and an error otherwise.
    #[arg(long, value_name = "URL_OR_NAME")]
    pub site: Option<String>,

    /// A scope to request, instead of the Jira and Confluence scopes jiraiya
    /// asks for by default; repeat it, or separate scopes with spaces or
    /// commas. `offline_access`, which makes Atlassian issue a refresh token,
    /// is always added. Each scope must also be added to the app in the
    /// developer console.
    #[arg(long, value_name = "SCOPE")]
    pub scope: Vec<String>,

    /// The loopback port the redirect is received on; the callback URL
    /// registered in the app must be `http://localhost:<port>/callback`.
    /// Defaults to `JIRAIYA_OAUTH_REDIRECT_PORT`, then to 8976.
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// Seconds to wait for the browser to return from Atlassian.
    #[arg(long, value_name = "SECONDS", default_value_t = DEFAULT_TIMEOUT_SECS)]
    pub timeout: u64,

    /// Print the sign-in URL and open nothing, for a machine without a
    /// browser (open the URL on one that has, which must reach this machine's
    /// loopback port, such as through `ssh -L`).
    #[arg(long)]
    pub no_browser: bool,

    /// Send a PKCE challenge with the sign-in. Atlassian's documentation does
    /// not mention PKCE, so it is off unless asked for.
    #[arg(long)]
    pub pkce: bool,
}

impl OAuthLoginCommand {
    /// Signs in and saves the result.
    pub async fn execute(self) -> Result<()> {
        // patchcov: coverage ignore reason="process-bound: reads the real settings file, stdin, the display and the process environment, and opens a real network connection; run_login is the tested seam"
        let path = Settings::get_settings_path()?;
        let profile = active_profile_from(&SystemEnv);
        let io = LoginIo {
            display: has_display(Os::current(), &SystemEnv),
            opener: &SystemOpener,
            choose: &|resources| choose_interactively(resources, &mut io::stdin().lock()),
        };
        run_login(
            &self,
            &path,
            profile.as_deref(),
            auth::profile_selected(),
            &SystemEnv,
            &OAuthEndpoints::default(),
            &io,
            &mut io::stdout(),
        )
        .await
    } // patchcov: coverage end
}

/// What a login borrows from the outside.
pub(crate) struct LoginIo<'a> {
    /// Whether a browser opened here would show on the user's screen.
    pub display: bool,
    /// What opens the browser.
    pub opener: &'a (dyn Opener + Sync),
    /// Chooses among several sites; answers with an index.
    pub choose: &'a (dyn Fn(&[Resource]) -> Result<usize> + Sync),
}

/// Runs a login against the settings file at `path` and writes what it says
/// to `out`.
///
/// `profile_flag` is whether `--profile` selected `profile` (then the process
/// environment is not read for credentials, as for `auth login`); `raw` is the
/// process environment.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_login(
    command: &OAuthLoginCommand,
    path: &Path,
    profile: Option<&str>,
    profile_flag: bool,
    raw: &(impl EnvSource + Sync),
    endpoints: &OAuthEndpoints,
    io: &LoginIo<'_>,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let scopes = oauth::requested_scopes(&command.scope)?;
    let port = redirect_port(command.port, raw)?;
    let settings = Settings::load_from_path(path)?;
    let app = ClientApp::from_env(&settings.env_source_with(raw));
    // Everything that can be refused is refused before the browser opens.
    let resolved = app.resolve()?;
    if profile_flag {
        check_sources(path, profile, &NoProcessEnv)?;
    } else {
        check_sources(path, profile, raw)?;
    }
    let request = LoginRequest {
        app: resolved,
        scopes: scopes.clone(),
        port,
        pkce: command.pkce,
        timeout: Duration::from_secs(command.timeout),
        endpoints: endpoints.clone(),
    };
    let granted = flow::authorize(&request, |url| {
        present(url, command.no_browser, io, &mut *out)
    })
    .await?;
    let site = flow::choose_site(&granted.resources, command.site.as_deref(), io.choose)?;
    let site_url = auth::check_instance_url_to_save(path, profile, &site.url)?;
    oauth::check_cloud_id(&site.id)?;
    {
        let _lock = store::lock(path).await?;
        store::save_login(
            path,
            profile,
            &store::LoginSave {
                site_url: &site_url,
                cloud_id: &site.id,
                tokens: &granted.tokens,
                app: &app,
            },
        )?;
    }
    let app_keys: Vec<String> = app
        .saved_settings()
        .into_iter()
        .map(|(key, _)| key)
        .collect();
    report(
        out,
        profile,
        &site_url,
        site,
        &granted.tokens,
        &scopes,
        &app_keys,
    )
}

/// The loopback port: the flag, else `JIRAIYA_OAUTH_REDIRECT_PORT`, else the
/// default.
fn redirect_port(flag: Option<u16>, raw: &impl EnvSource) -> Result<u16> {
    if let Some(port) = flag {
        return Ok(port);
    }
    match raw
        .var(JIRAIYA_OAUTH_REDIRECT_PORT)
        .filter(|v| !v.trim().is_empty())
    {
        Some(value) => value.trim().parse().with_context(|| {
            format!("{JIRAIYA_OAUTH_REDIRECT_PORT} must be a port number (1-65535)")
        }),
        None => Ok(DEFAULT_REDIRECT_PORT),
    }
}

/// Refuses sources outside `settings.json` that would shadow or conflict with
/// the OAuth credentials a login saves, before a browser flow is spent.
fn check_sources(path: &Path, profile: Option<&str>, raw: &impl EnvSource) -> Result<()> {
    Settings::ensure_secrets_replaceable(
        path,
        profile,
        &[ATLASSIAN_OAUTH_ACCESS_TOKEN, ATLASSIAN_OAUTH_REFRESH_TOKEN],
        raw,
    )?;
    for key in [
        ATLASSIAN_OAUTH_ACCESS_TOKEN,
        ATLASSIAN_OAUTH_REFRESH_TOKEN,
        auth::ATLASSIAN_API_TOKEN,
        auth::ATLASSIAN_PAT,
    ] {
        if secret_var_is_set(raw, key) {
            anyhow::bail!(
                "{key} has a process environment source; unset it before signing in, or it \
                 would shadow or conflict with what the login saves"
            );
        }
    }
    Ok(())
}

/// Prints the sign-in URL and, unless told not to or there is no display,
/// opens it in the browser.
fn present(
    url: &str,
    no_browser: bool,
    io: &LoginIo<'_>,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    safe_writeln!(out, "Sign in to Atlassian at this URL:\n\n  {url}\n")?;
    if no_browser || !io.display {
        safe_writeln!(out, "Waiting for the browser to return here...")?;
        return Ok(());
    }
    match io.opener.open(url) {
        Ok(()) => safe_writeln!(
            out,
            "Opened it in your browser. Waiting for it to return here..."
        ),
        Err(error) => safe_writeln!(
            out,
            "warning: could not open a browser ({error:#}); open the URL above yourself. \
             Waiting for it to return here..."
        ),
    }?;
    Ok(())
}

/// Prints what a login saved.
fn report(
    out: &mut dyn Write,
    profile: Option<&str>,
    site_url: &str,
    site: &Resource,
    tokens: &oauth::TokenSet,
    requested: &[String],
    app_keys: &[String],
) -> Result<()> {
    safe_writeln!(
        out,
        "Signed in. Credentials saved to ~/.jiraiya/settings.json{}",
        profile_suffix(profile)
    )?;
    safe_writeln!(out, "  Site: {} ({site_url})", terminal::line(&site.name))?;
    safe_writeln!(out, "  Authentication: OAuth")?;
    safe_writeln!(out, "  Scopes: {}", tokens.scopes.join(" "))?;
    safe_writeln!(
        out,
        "  Your OAuth app, saved too so that tokens can be refreshed without your shell's \
         environment: {}",
        app_keys.join(", ")
    )?;
    let missing: Vec<&str> = requested
        .iter()
        .map(String::as_str)
        .filter(|scope| !tokens.scopes.is_empty() && !tokens.scopes.iter().any(|s| s == scope))
        .collect();
    if !missing.is_empty() {
        safe_writeln!(
            out,
            "  warning: Atlassian did not grant {}; add them to your app in the developer \
             console and sign in again if you need them",
            missing.join(" ")
        )?;
    }
    if tokens.refresh_token.is_none() {
        safe_writeln!(
            out,
            "  warning: no refresh token was issued (is offline_access added to your app?), so \
             this sign-in lasts about an hour"
        )?;
    }
    safe_writeln!(out, "\nRun `jiraiya auth status` to verify.")?;
    Ok(())
}

/// Offers `resources` as a numbered list and reads the answer from `input`;
/// an error when standard input is not a terminal, because nobody can answer.
pub(crate) fn choose_interactively(
    resources: &[Resource],
    input: &mut impl BufRead,
) -> Result<usize> {
    if !io::stdin().is_terminal() {
        anyhow::bail!(
            "The sign-in covers several sites and there is no terminal to ask which: pass \
             `--site` with one of {}",
            flow::site_list(resources)
        );
    }
    choose_from(resources, input, &mut io::stderr())
}

/// The prompt itself: lists `resources` on `out` and reads an answer from
/// `input` (a number from the list).
pub(crate) fn choose_from(
    resources: &[Resource],
    input: &mut impl BufRead,
    out: &mut dyn Write,
) -> Result<usize> {
    safe_writeln!(out, "The sign-in covers several sites:")?;
    for (index, site) in resources.iter().enumerate() {
        safe_writeln!(
            out,
            "  {}) {} ({})",
            index + 1,
            terminal::line(&site.name),
            terminal::line(&site.url)
        )?;
    }
    safe_write!(out, "Which one? [1-{}]: ", resources.len())?;
    out.flush().context("Failed to flush the prompt")?;
    let mut answer = String::new();
    input
        .read_line(&mut answer)
        .context("Failed to read the answer")?;
    let number: usize = answer
        .trim()
        .parse()
        .ok()
        .filter(|n| (1..=resources.len()).contains(n))
        .with_context(|| {
            format!(
                "`{}` is not a number from 1 to {}",
                terminal::line(answer.trim()),
                resources.len()
            )
        })?;
    Ok(number - 1)
}

/// What a logout holds on to to ask for revocation after the tokens are
/// removed.
pub(crate) struct HeldTokens {
    refresh: Option<crate::utils::secret::Secret>,
    access: crate::utils::secret::Secret,
    app: ClientApp,
}

/// Reads the OAuth tokens saved for `profile` and the app that revokes them,
/// before a logout removes them. `None` when there are none.
pub(crate) fn hold_tokens(
    path: &Path,
    profile: Option<&str>,
    raw: &impl EnvSource,
) -> Result<Option<HeldTokens>> {
    let Some(tokens) = store::read_tokens(path, profile)? else {
        return Ok(None);
    };
    let settings = Settings::load_from_path(path)?;
    Ok(Some(HeldTokens {
        refresh: tokens.refresh_token,
        access: tokens.access_token,
        app: ClientApp::from_env(&settings.env_source_with(raw)),
    }))
}

/// Asks Atlassian to revoke the tokens `held` after a logout, and says how it
/// went. Atlassian's documentation lists no revocation endpoint, so a failure
/// is a warning, never an error: the tokens are already gone from this
/// machine.
pub(crate) async fn revoke_held(
    held: HeldTokens,
    endpoints: &OAuthEndpoints,
    out: &mut (dyn Write + Send),
) -> Result<()> {
    let outcome = async {
        let app = held.app.resolve()?;
        let server = AuthServer::new(endpoints.clone())?;
        let token = held.refresh.as_ref().unwrap_or(&held.access);
        server.revoke(&app, token).await
    }
    .await;
    match outcome {
        Ok(()) => safe_writeln!(out, "Asked Atlassian to revoke the OAuth tokens.")?,
        Err(error) => safe_writeln!(
            out,
            "warning: could not ask Atlassian to revoke the OAuth tokens ({error:#}). They are \
             removed from this machine; to revoke them, remove the app under the connected \
             apps of your Atlassian account."
        )?,
    }
    Ok(())
}

/// The lines `auth status` adds for OAuth credentials: the site, the scopes
/// and when the access token expires, at `now`. Never a token.
pub(crate) fn status_lines(credentials: &OAuthCredentials, now: i64) -> Vec<String> {
    let mut lines = vec![format!(
        "Scopes: {}",
        if credentials.scopes.is_empty() {
            "(not recorded)".to_string()
        } else {
            credentials.scopes.join(" ")
        }
    )];
    lines.push(match credentials.expires_at {
        Some(at) => {
            let stamp = jiff::Timestamp::from_second(at)
                .map_or_else(|_| at.to_string(), crate::utils::time::rfc3339_secs);
            if at <= now {
                format!("Access token: expired {stamp}; refreshed on the next request")
            } else {
                format!(
                    "Access token: expires {stamp}, in {}",
                    duration_text(at - now)
                )
            }
        }
        None => "Access token: expiry not recorded".to_string(),
    });
    lines.push(match (&credentials.refresh_token, &credentials.store) {
        (None, _) => "Refresh: no refresh token (sign in again when it expires)".to_string(),
        (Some(_), oauth::TokenStore::Settings { .. }) => {
            "Refresh: automatic, tokens saved to settings.json".to_string()
        }
        (Some(_), oauth::TokenStore::ReadOnly(reason)) => {
            format!("Refresh: unavailable ({reason})")
        }
    });
    lines
}

/// `seconds` as `2h 5m`, `5m`, or `40s`.
fn duration_text(seconds: i64) -> String {
    let (hours, minutes) = (seconds / 3600, seconds % 3600 / 60);
    match (hours, minutes) {
        (0, 0) => format!("{seconds}s"),
        (0, m) => format!("{m}m"),
        (h, 0) => format!("{h}h"),
        (h, m) => format!("{h}h {m}m"),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::{Arc, Mutex};

    use clap::CommandFactory;
    use serde_json::json;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::oauth::fixtures::{
        app_env, endpoints, token_body, CLIENT_ID, CLIENT_SECRET, SITE,
    };
    use crate::atlassian::oauth::listener::CallbackListener;
    use crate::cli::Cli;
    use crate::test_support::env::MapEnv;

    /// A writer the test can read while the command still holds it.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    /// GETs `target` of the loopback listener as a browser would.
    async fn browser(port: u16, target: String) {
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
    }

    /// The `state` in the sign-in URL.
    fn state_of(url: &str) -> String {
        url::Url::parse(url)
            .unwrap()
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into_owned()
    }

    /// An opener that plays the browser against the listener.
    struct PlayingBrowser {
        port: u16,
        query: String,
        fail: bool,
        opened: Mutex<Vec<String>>,
    }

    impl PlayingBrowser {
        fn new(port: u16, query: &str) -> Self {
            Self {
                port,
                query: query.to_string(),
                fail: false,
                opened: Mutex::new(Vec::new()),
            }
        }
    }

    impl Opener for PlayingBrowser {
        fn open(&self, url: &str) -> Result<()> {
            self.opened.lock().unwrap().push(url.to_string());
            let target = format!("/callback?{}&state={}", self.query, state_of(url));
            tokio::spawn(browser(self.port, target));
            if self.fail {
                anyhow::bail!("no opener here");
            }
            Ok(())
        }
    }

    /// An opener that must not be asked to open anything.
    struct NoBrowser;

    impl Opener for NoBrowser {
        fn open(&self, _url: &str) -> Result<()> {
            panic!("no browser may be opened"); // patchcov: coverage ignore-line reason="runs only if a login opens a browser it was told not to"
        }
    }

    fn command(port: u16) -> OAuthLoginCommand {
        OAuthLoginCommand {
            site: None,
            scope: Vec::new(),
            port: Some(port),
            timeout: 10,
            no_browser: false,
            pkce: false,
        }
    }

    async fn free_port() -> u16 {
        CallbackListener::bind(0).await.unwrap().port()
    }

    async fn grant(server: &MockServer, sites: serde_json::Value, body: serde_json::Value) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sites))
            .mount(server)
            .await;
    }

    fn one_site() -> serde_json::Value {
        json!([{"id": "cloud-1", "name": "Example", "url": SITE, "scopes": []}])
    }

    fn two_sites() -> serde_json::Value {
        json!([
            {"id": "cloud-1", "name": "Example", "url": SITE, "scopes": []},
            {"id": "cloud-2", "name": "Other", "url": "https://other.atlassian.net", "scopes": []}
        ])
    }

    fn settings_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    async fn login(
        command: &OAuthLoginCommand,
        path: &Path,
        profile: Option<&str>,
        profile_flag: bool,
        raw: &MapEnv,
        server: &MockServer,
        opener: &(dyn Opener + Sync),
        out: &mut (dyn Write + Send),
    ) -> Result<()> {
        let io = LoginIo {
            display: true,
            opener,
            choose: &|_| anyhow::bail!("no terminal"),
        };
        run_login(
            command,
            path,
            profile,
            profile_flag,
            raw,
            &endpoints(server),
            &io,
            out,
        )
        .await
    }

    #[tokio::test]
    async fn a_login_opens_the_browser_and_saves_the_tokens_and_the_site() {
        let server = MockServer::start().await;
        grant(&server, one_site(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let opener = PlayingBrowser::new(port, "code=the-code");
        let mut out = Shared::default();

        login(
            &command(port),
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &opener,
            &mut out,
        )
        .await
        .unwrap();

        let env = &settings_json(&settings)["env"];
        assert_eq!(env["ATLASSIAN_INSTANCE_URL"], SITE);
        assert_eq!(env["ATLASSIAN_OAUTH_CLOUD_ID"], "cloud-1");
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], "access-1");
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "refresh-1");
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], CLIENT_ID);
        assert_eq!(opener.opened.lock().unwrap().len(), 1);
        let shown = out.text();
        assert!(
            shown.contains("Sign in to Atlassian at this URL"),
            "{shown}"
        );
        assert!(shown.contains(&opener.opened.lock().unwrap()[0]), "{shown}");
        assert!(shown.contains("Opened it in your browser"), "{shown}");
        assert!(shown.contains("Signed in. Credentials saved"), "{shown}");
        assert!(
            shown.contains("Site: Example (https://example.atlassian.net)"),
            "{shown}"
        );
        assert!(
            shown.contains("Scopes: read:jira-work offline_access"),
            "{shown}"
        );
        assert!(
            shown.contains("saved too so that tokens can be refreshed")
                && shown.contains("JIRAIYA_OAUTH_CLIENT_ID, JIRAIYA_OAUTH_CLIENT_SECRET"),
            "{shown}"
        );
        for secret in ["access-1", "refresh-1", CLIENT_SECRET, "the-code"] {
            assert!(!shown.contains(secret), "printed {secret}: {shown}");
        }
    }

    #[tokio::test]
    async fn without_a_browser_the_url_is_printed_and_nothing_is_opened() {
        let server = MockServer::start().await;
        grant(&server, one_site(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let mut flagged = command(port);
        flagged.no_browser = true;
        let out = Shared::default();
        // The user opens the URL elsewhere: this plays them.
        let watcher = tokio::spawn({
            let out = out.clone();
            async move {
                loop {
                    let shown = out.text();
                    if let Some(url) = shown.lines().find(|l| {
                        l.trim().starts_with("https://") || l.trim().starts_with("http://")
                    }) {
                        let target = format!("/callback?code=c&state={}", state_of(url.trim()));
                        browser(port, target).await;
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await; // patchcov: coverage ignore-line reason="only if the URL is not printed yet, which depends on timing"
                }
            }
        });
        let mut writer = out.clone();

        login(
            &flagged,
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &NoBrowser,
            &mut writer,
        )
        .await
        .unwrap();
        watcher.await.unwrap();

        assert!(out
            .text()
            .contains("Waiting for the browser to return here"));
        assert_eq!(
            settings_json(&settings)["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"],
            "access-1"
        );
    }

    #[tokio::test]
    async fn an_opener_that_fails_leaves_the_url_to_open_by_hand() {
        let server = MockServer::start().await;
        grant(&server, one_site(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let mut opener = PlayingBrowser::new(port, "code=c");
        opener.fail = true;
        let mut out = Shared::default();
        login(
            &command(port),
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &opener,
            &mut out,
        )
        .await
        .unwrap();
        assert!(
            out.text()
                .contains("could not open a browser (no opener here)"),
            "{}",
            out.text()
        );
    }

    #[tokio::test]
    async fn without_a_display_nothing_is_opened() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let mut flagged = command(port);
        flagged.timeout = 1;
        let io = LoginIo {
            display: false,
            opener: &NoBrowser,
            choose: &|_| Ok(0), // patchcov: coverage ignore-line reason="a login with no display never asks which site"
        };
        let mut out = Vec::new();
        let error = run_login(
            &flagged,
            &settings,
            None,
            false,
            &app_env(),
            &endpoints(&server),
            &io,
            &mut out,
        )
        .await
        .unwrap_err();
        assert!(error.to_string().contains("Timed out"), "{error}");
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("Sign in to Atlassian"));
        assert!(
            !settings.exists(),
            "a login that did not finish saves nothing"
        );
    }

    #[tokio::test]
    async fn the_site_flag_picks_among_several_and_a_prompt_when_it_is_absent() {
        let server = MockServer::start().await;
        grant(&server, two_sites(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let mut flagged = command(port);
        flagged.site = Some("other".to_string());
        login(
            &flagged,
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            settings_json(&settings)["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://other.atlassian.net"
        );
        assert_eq!(
            settings_json(&settings)["env"]["ATLASSIAN_OAUTH_CLOUD_ID"],
            "cloud-2"
        );

        // Without the flag and without a terminal, the sites are listed.
        let other = dir.path().join("other.json");
        let error = login(
            &command(port),
            &other,
            None,
            false,
            &app_env(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert_eq!(error, "no terminal");
        assert!(!other.exists());
    }

    #[tokio::test]
    async fn a_profile_login_saves_to_the_profile_and_ignores_the_process_tokens() {
        let server = MockServer::start().await;
        grant(&server, one_site(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(&settings, r#"{"profiles": {"work": {"env": {}}}}"#).unwrap();
        let port = free_port().await;
        let raw = app_env().with("ATLASSIAN_API_TOKEN", "exported-token");
        login(
            &command(port),
            &settings,
            Some("work"),
            true,
            &raw,
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        let saved = settings_json(&settings);
        assert_eq!(
            saved["profiles"]["work"]["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"],
            "access-1"
        );
        assert!(
            saved.get("env").is_none()
                || saved["env"].get("ATLASSIAN_OAUTH_ACCESS_TOKEN").is_none()
        );
    }

    #[tokio::test]
    async fn what_would_conflict_is_refused_before_the_browser_opens() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        for key in [
            "ATLASSIAN_API_TOKEN",
            "ATLASSIAN_PAT",
            "ATLASSIAN_OAUTH_ACCESS_TOKEN",
            "ATLASSIAN_OAUTH_REFRESH_TOKEN",
        ] {
            let raw = app_env().with(key, "exported");
            let error = login(
                &command(port),
                &settings,
                None,
                false,
                &raw,
                &server,
                &NoBrowser,
                &mut Vec::new(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(
                error.contains(key) && error.contains("process environment source"),
                "{error}"
            );
        }
        let raw = app_env().with("ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND", "op read x");
        let error = login(
            &command(port),
            &settings,
            None,
            false,
            &raw,
            &server,
            &NoBrowser,
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(
            error.contains("ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND"),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_app_that_is_not_configured_is_named_before_anything_else() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let error = login(
            &command(free_port().await),
            &dir.path().join("settings.json"),
            None,
            false,
            &MapEnv::new(),
            &server,
            &NoBrowser,
            &mut Vec::new(),
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(error.contains("JIRAIYA_OAUTH_CLIENT_ID"), "{error}");
    }

    #[tokio::test]
    async fn the_app_comes_from_settings_when_the_environment_has_none() {
        let server = MockServer::start().await;
        grant(&server, one_site(), token_body("access-1", "refresh-1")).await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        std::fs::write(
            &settings,
            json!({"env": {"JIRAIYA_OAUTH_CLIENT_ID": CLIENT_ID,
                            "JIRAIYA_OAUTH_CLIENT_SECRET": CLIENT_SECRET}})
            .to_string(),
        )
        .unwrap();
        let port = free_port().await;
        login(
            &command(port),
            &settings,
            None,
            false,
            &MapEnv::new(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap();
        assert_eq!(
            settings_json(&settings)["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"],
            "access-1"
        );
    }

    #[tokio::test]
    async fn a_site_that_cannot_be_used_is_not_saved() {
        let server = MockServer::start().await;
        grant(
            &server,
            json!([{"id": "cloud-1", "name": "x", "url": "http://insecure.example", "scopes": []}]),
            token_body("access-1", "refresh-1"),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let error = login(
            &command(port),
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(!format!("{error:#}").contains("access-1"));
        assert!(!settings.exists());
        // A cloud ID that is not safe in a path is refused too.
        let server = MockServer::start().await;
        grant(
            &server,
            json!([{"id": "../x", "name": "x", "url": SITE, "scopes": []}]),
            token_body("access-1", "refresh-1"),
        )
        .await;
        let port = free_port().await;
        login(
            &command(port),
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut Vec::new(),
        )
        .await
        .unwrap_err();
        assert!(!settings.exists());
    }

    #[tokio::test]
    async fn a_login_that_grants_less_or_no_refresh_token_says_so() {
        let server = MockServer::start().await;
        grant(
            &server,
            one_site(),
            json!({"access_token": "access-1", "expires_in": 3600, "scope": "read:jira-work"}),
        )
        .await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let port = free_port().await;
        let mut out = Vec::new();
        login(
            &command(port),
            &settings,
            None,
            false,
            &app_env(),
            &server,
            &PlayingBrowser::new(port, "code=c"),
            &mut out,
        )
        .await
        .unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("warning: Atlassian did not grant"),
            "{shown}"
        );
        assert!(shown.contains("offline_access"), "{shown}");
        assert!(shown.contains("no refresh token was issued"), "{shown}");
        assert!(settings_json(&settings)["env"]
            .get("ATLASSIAN_OAUTH_REFRESH_TOKEN")
            .is_none());
    }

    #[test]
    fn the_port_comes_from_the_flag_then_the_environment_then_the_default() {
        let none = MapEnv::new();
        assert_eq!(redirect_port(Some(9000), &none).unwrap(), 9000);
        assert_eq!(redirect_port(None, &none).unwrap(), DEFAULT_REDIRECT_PORT);
        let env = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", " 9100 ");
        assert_eq!(redirect_port(None, &env).unwrap(), 9100);
        assert_eq!(redirect_port(Some(9000), &env).unwrap(), 9000);
        let bad = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", "http");
        assert!(redirect_port(None, &bad)
            .unwrap_err()
            .to_string()
            .contains("port number"));
        let blank = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", " ");
        assert_eq!(redirect_port(None, &blank).unwrap(), DEFAULT_REDIRECT_PORT);
    }

    #[test]
    fn the_prompt_lists_the_sites_and_takes_a_number() {
        let sites = [
            Resource {
                id: "1".into(),
                name: "One\u{1b}[31m".into(),
                url: "https://one.atlassian.net".into(),
                scopes: vec![],
            },
            Resource {
                id: "2".into(),
                name: "Two".into(),
                url: "https://two.atlassian.net".into(),
                scopes: vec![],
            },
        ];
        let mut out = Vec::new();
        let index = choose_from(&sites, &mut &b"2\n"[..], &mut out).unwrap();
        assert_eq!(index, 1);
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("1) One[31m (https://one.atlassian.net)"),
            "{shown}"
        );
        assert!(shown.contains("Which one? [1-2]: "), "{shown}");
        assert!(!shown.contains('\u{1b}'));
        for answer in ["0\n", "3\n", "x\n", "\n", ""] {
            let error = choose_from(&sites, &mut answer.as_bytes(), &mut Vec::new())
                .unwrap_err()
                .to_string();
            assert!(
                error.contains("is not a number from 1 to 2"),
                "{answer:?}: {error}"
            );
        }
    }

    #[test]
    fn without_a_terminal_the_prompt_is_not_shown() {
        // Test processes have no terminal on standard input.
        if io::stdin().is_terminal() {
            return; // patchcov: coverage ignore-line reason="a test process with a terminal on stdin; CI has none"
        }
        let sites = [Resource {
            id: "1".into(),
            name: "One".into(),
            url: "https://one.atlassian.net".into(),
            scopes: vec![],
        }];
        let error = choose_interactively(&sites, &mut &b"1\n"[..])
            .unwrap_err()
            .to_string();
        assert!(error.contains("--site"), "{error}");
        assert!(error.contains("One (https://one.atlassian.net)"), "{error}");
    }

    fn credentials(
        expires_at: Option<i64>,
        refresh: bool,
        store: oauth::TokenStore,
    ) -> OAuthCredentials {
        let mut credentials = crate::atlassian::oauth::fixtures::credentials(
            store,
            OAuthEndpoints::default(),
            expires_at,
        );
        if !refresh {
            credentials.refresh_token = None;
        }
        credentials
    }

    #[test]
    fn status_shows_scopes_expiry_and_refresh_but_never_a_token() {
        let writable = oauth::TokenStore::Settings {
            path: "/tmp/settings.json".into(),
            profile: None,
        };
        let lines = status_lines(&credentials(Some(1_000 + 3_900), true, writable), 1_000);
        assert_eq!(lines[0], "Scopes: read:jira-work");
        assert_eq!(
            lines[1],
            "Access token: expires 1970-01-01T01:21:40Z, in 1h 5m"
        );
        assert_eq!(
            lines[2],
            "Refresh: automatic, tokens saved to settings.json"
        );
        let shown = lines.join("\n");
        assert!(!shown.contains("access-1") && !shown.contains("refresh-1"));

        let read_only = oauth::TokenStore::ReadOnly("it is in the environment".into());
        let lines = status_lines(&credentials(Some(900), true, read_only.clone()), 1_000);
        assert!(
            lines[1].starts_with("Access token: expired 1970-01-01T00:15:00Z"),
            "{lines:?}"
        );
        assert_eq!(lines[2], "Refresh: unavailable (it is in the environment)");

        let lines = status_lines(&credentials(None, false, read_only), 0);
        assert_eq!(lines[1], "Access token: expiry not recorded");
        assert!(lines[2].starts_with("Refresh: no refresh token"));

        let mut bare = credentials(Some(5), true, oauth::TokenStore::ReadOnly("x".into()));
        bare.scopes.clear();
        assert_eq!(status_lines(&bare, 0)[0], "Scopes: (not recorded)");
    }

    #[test]
    fn durations_read_as_hours_minutes_and_seconds() {
        assert_eq!(duration_text(40), "40s");
        assert_eq!(duration_text(300), "5m");
        assert_eq!(duration_text(7200), "2h");
        assert_eq!(duration_text(7500), "2h 5m");
    }

    #[tokio::test]
    async fn a_logout_asks_atlassian_to_revoke_what_it_removed() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .respond_with(ResponseTemplate::new(200))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let _ = crate::atlassian::oauth::fixtures::settings_store(dir.path(), 5);
        let mut env = settings_json(&settings);
        env["env"]["JIRAIYA_OAUTH_CLIENT_ID"] = CLIENT_ID.into();
        env["env"]["JIRAIYA_OAUTH_CLIENT_SECRET"] = CLIENT_SECRET.into();
        std::fs::write(&settings, env.to_string()).unwrap();

        let held = hold_tokens(&settings, None, &MapEnv::new())
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        revoke_held(held, &endpoints(&server), &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("Asked Atlassian to revoke"));
        let body: serde_json::Value =
            serde_json::from_slice(&server.received_requests().await.unwrap()[0].body).unwrap();
        assert_eq!(
            body["token"], "refresh-1",
            "the refresh token is the one revoked"
        );
    }

    #[tokio::test]
    async fn a_revocation_that_fails_is_a_warning_with_the_way_out() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let _ = crate::atlassian::oauth::fixtures::settings_store(dir.path(), 5);
        let held = hold_tokens(&settings, None, &app_env()).unwrap().unwrap();
        let mut out = Vec::new();
        revoke_held(held, &endpoints(&server), &mut out)
            .await
            .unwrap();
        let shown = String::from_utf8(out).unwrap();
        assert!(
            shown.contains("warning: could not ask Atlassian to revoke"),
            "{shown}"
        );
        assert!(shown.contains("connected apps"), "{shown}");
        assert!(!shown.contains("refresh-1") && !shown.contains(CLIENT_SECRET));

        // Without the app configured, nothing is sent.
        let held = hold_tokens(&settings, None, &MapEnv::new())
            .unwrap()
            .unwrap();
        let mut out = Vec::new();
        revoke_held(held, &endpoints(&server), &mut out)
            .await
            .unwrap();
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("JIRAIYA_OAUTH_CLIENT_ID"));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[test]
    fn nothing_is_held_when_nothing_is_saved() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        assert!(hold_tokens(&settings, None, &MapEnv::new())
            .unwrap()
            .is_none());
    }

    #[test]
    fn the_commands_parse_with_their_flags() {
        let parsed = Cli::command()
            .try_get_matches_from([
                "jiraiya",
                "login",
                "--site",
                "example",
                "--scope",
                "read:jira-work",
                "--scope",
                "write:jira-work",
                "--port",
                "9000",
                "--timeout",
                "60",
                "--no-browser",
                "--pkce",
            ])
            .unwrap();
        let login = parsed.subcommand_matches("login").unwrap();
        assert_eq!(login.get_one::<String>("site").unwrap(), "example");
        assert_eq!(login.get_many::<String>("scope").unwrap().count(), 2);
        assert_eq!(*login.get_one::<u16>("port").unwrap(), 9000);
        assert!(login.get_flag("no_browser") && login.get_flag("pkce"));
        assert!(Cli::command()
            .try_get_matches_from(["jiraiya", "logout"])
            .is_ok());
        // Flags belong to the narrowest command: `login` takes no `--instance`.
        assert!(Cli::command()
            .try_get_matches_from(["jiraiya", "login", "--instance", "x"])
            .is_err());
        assert!(Cli::command()
            .try_get_matches_from(["jiraiya", "--profile", "p", "login"])
            .is_ok());
    }

    /// An opener that opens nothing and fails when told to.
    struct Quiet(bool);

    impl Opener for Quiet {
        fn open(&self, _url: &str) -> Result<()> {
            if self.0 {
                anyhow::bail!("no opener here");
            }
            Ok(())
        }
    }

    #[test]
    fn every_write_failure_of_the_login_output_reaches_the_caller() {
        use crate::test_support::failing_io::assert_every_write_failure_propagates;
        for (display, fail) in [(true, false), (true, true), (false, false)] {
            let opener = Quiet(fail);
            let io = LoginIo {
                display,
                opener: &opener,
                choose: &|_| Ok(0),
            };
            assert_every_write_failure_propagates(|out| {
                present("https://x.example/a?state=s", false, &io, out)
            });
        }
        let site = Resource {
            id: "1".into(),
            name: "One".into(),
            url: SITE.into(),
            scopes: vec![],
        };
        let tokens = oauth::TokenSet {
            access_token: "a".into(),
            refresh_token: None,
            expires_at: 1,
            scopes: vec!["read:jira-work".into()],
        };
        assert_every_write_failure_propagates(|out| {
            report(
                out,
                Some("work"),
                SITE,
                &site,
                &tokens,
                &["read:jira-work".into(), "write:jira-work".into()],
                &["JIRAIYA_OAUTH_CLIENT_ID".into()],
            )
        });
        let sites = [site.clone(), site];
        assert_every_write_failure_propagates(|out| {
            choose_from(&sites, &mut &b"1\n"[..], out).map(|_| ())
        });
    }

    #[tokio::test]
    async fn every_write_failure_of_a_logout_reaches_the_caller() {
        use crate::test_support::failing_io::FailingAfter;
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join("settings.json");
        let _ = crate::atlassian::oauth::fixtures::settings_store(dir.path(), 5);
        for ok in [true, false] {
            let held = hold_tokens(&settings, None, &app_env()).unwrap().unwrap();
            let endpoints = if ok {
                endpoints(&server)
            } else {
                OAuthEndpoints {
                    revoke: "http://127.0.0.1:1/revoke".to_string(),
                    ..endpoints(&server)
                }
            };
            let error = revoke_held(held, &endpoints, &mut FailingAfter { remaining: 0 })
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains("simulated write failure"));
        }
    }

    #[test]
    fn the_shared_test_writer_flushes() {
        Shared::default().flush().unwrap();
    }
}
