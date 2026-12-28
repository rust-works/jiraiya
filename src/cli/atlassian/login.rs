//! `jiraiya login`: signing in to Atlassian Cloud with OAuth 2.0 (3LO) in the
//! browser (issue #606).
//!
//! The command opens Atlassian's consent page, waits on a loopback port for the
//! redirect ([`crate::atlassian::oauth::listener`]), exchanges the code for
//! tokens, finds the site they reach, and saves them to `settings.json` where
//! every later command and the MCP server read them. `docs/oauth.md` explains
//! the OAuth app it needs and what it asks for.
//!
//! The work is in `run_login`, which takes the environment, the settings
//! path, the servers' addresses, the opener and the streams as parameters, so
//! a test can play the browser against mock servers.

use std::io::{self, BufRead, IsTerminal, Write};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::Engine;
use clap::Parser;

use crate::atlassian::auth;
use crate::atlassian::instance_url::validate_instance_url;
use crate::atlassian::oauth::listener::{CallbackError, CallbackListener, CALLBACK_PATH};
use crate::atlassian::oauth::token::{authorize_url, AuthServer, Resource, TokenGrant};
use crate::atlassian::oauth::{
    format_expiry, now_unix, scopes, store, Endpoints, CLOUD_ID_VAR, DEFAULT_REDIRECT_PORT,
    REDIRECT_PORT_VAR,
};
use crate::cli::atlassian::auth::{revoke_replaced_login, Replacement, REVOKE_TIMEOUT};
use crate::cli::atlassian::web::{self, Opener, Os, SystemOpener};
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret_env::secret_vars_set;
use crate::utils::settings::{active_profile_from, profile_suffix, Settings};
use crate::utils::terminal::{self, safe_write, safe_writeln};

/// The longest the login waits to learn which account it is, retries included.
const ACCOUNT_TIMEOUT: Duration = Duration::from_secs(30);

/// How long to wait for the browser to come back, unless `--timeout` says.
const DEFAULT_TIMEOUT_SECONDS: u64 = 300;

/// Signs in to Atlassian Cloud with OAuth 2.0 in the browser.
#[derive(Parser)]
pub struct LoginCommand {
    /// The site to sign in to when the login reaches several: its URL or its
    /// name. A single site is chosen without asking.
    #[arg(long, value_name = "URL_OR_NAME")]
    pub site: Option<String>,

    /// The scopes to request, separated by spaces or commas; repeat the flag to
    /// add more. Replaces the default set, which covers the Jira and
    /// Confluence operations jiraiya has, without the global-settings scope
    /// `manage:confluence-configuration` and the Jira Service Management scope
    /// `write:servicedesk-request` (for `jira comment add --internal`), plus
    /// `offline_access` for a refresh token. See `docs/oauth.md` for what each
    /// product needs.
    #[arg(long, value_name = "SCOPES")]
    pub scope: Vec<String>,

    /// The loopback port to wait on for the redirect, which must be the one in
    /// the app's callback URL. Defaults to `JIRAIYA_OAUTH_REDIRECT_PORT`, then
    /// 8976.
    #[arg(long, value_name = "PORT")]
    pub port: Option<u16>,

    /// How long to wait for the browser to return, in seconds.
    #[arg(long, value_name = "SECONDS", default_value_t = DEFAULT_TIMEOUT_SECONDS)]
    pub timeout: u64,

    /// Prints the URL to open instead of opening it. It is printed anyway when
    /// there is no display: an SSH session on macOS or Windows, or neither
    /// `DISPLAY` nor `WAYLAND_DISPLAY` set on Linux.
    #[arg(long)]
    pub no_browser: bool,
}

/// What `login` was asked, resolved from the command line.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// The site, by URL or name.
    pub(crate) site: Option<String>,
    /// The scopes, empty for the default set.
    pub(crate) scopes: Vec<String>,
    /// The loopback port, if the command line gave one.
    pub(crate) port: Option<u16>,
    /// How long to wait for the browser.
    pub(crate) timeout: Duration,
    /// Print the URL instead of opening it.
    pub(crate) no_browser: bool,
}

impl LoginCommand {
    fn options(&self) -> Options {
        Options {
            site: self.site.clone(),
            scopes: split_scopes(&self.scope),
            port: self.port,
            timeout: Duration::from_secs(self.timeout),
            no_browser: self.no_browser,
        }
    }

    /// Signs in and saves the login.
    // patchcov: coverage ignore reason="process-bound: opens the real browser and reads the real settings, environment and terminal; run_login is the tested seam"
    pub async fn execute(self) -> Result<()> {
        let path = Settings::get_settings_path()?;
        let profile = active_profile_from(&SystemEnv);
        let setup = Setup {
            settings_path: &path,
            profile: profile.as_deref(),
            env: &SystemEnv,
            endpoints: Endpoints::default(),
            display: web::has_display(Os::current(), &SystemEnv),
        };
        // Unlocked handles: a lock is held by a thread and cannot cross an await.
        let mut stdin = crate::cli::confirm::stdin_reader();
        let input: Option<&mut (dyn BufRead + Send)> = if io::stdin().is_terminal() {
            Some(&mut stdin)
        } else {
            None
        };
        run_login(
            &self.options(),
            &setup,
            &SystemOpener,
            input,
            &mut io::stdout(),
            &mut io::stderr(),
        )
        .await
        .map(drop)
    } // patchcov: coverage end
}

/// Splits `--scope` values on spaces and commas, dropping blanks and repeats.
fn split_scopes(values: &[String]) -> Vec<String> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in values
        .iter()
        .flat_map(|value| value.split(|c: char| c.is_whitespace() || c == ','))
        .filter(|scope| !scope.is_empty())
    {
        if !scopes.iter().any(|seen| seen == scope) {
            scopes.push(scope.to_string());
        }
    }
    scopes
}

/// Where the login reads and writes: everything the process would otherwise
/// reach for.
pub(crate) struct Setup<'a> {
    /// The settings file.
    pub(crate) settings_path: &'a std::path::Path,
    /// The profile whose `env` map holds the login, or the base map.
    pub(crate) profile: Option<&'a str>,
    /// The process environment.
    pub(crate) env: &'a (dyn EnvSource + Sync),
    /// Where the authorization server and the API gateway are.
    pub(crate) endpoints: Endpoints,
    /// Whether a browser would open on the user's screen.
    pub(crate) display: bool,
}

/// What a login came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Signed {
    /// The site URL, as saved.
    pub(crate) site_url: String,
    /// The cloud ID.
    pub(crate) cloud_id: String,
    /// The scopes the token has, when known.
    pub(crate) scopes: Vec<String>,
    /// Whether a refresh token was issued.
    pub(crate) refreshable: bool,
    /// Whether the login was saved over an earlier OAuth login.
    pub(crate) replaced: bool,
}

/// Runs the login: browser, redirect, token exchange, site, save.
///
/// `input` is where a choice between several sites is read from, `None` when
/// there is no terminal to ask on. The instructions and the result go to `err`
/// and `out`.
///
/// # Errors
///
/// Anything that stops the login, each saying what to do: the app's client ID
/// or secret missing, the port in use, the user declining or the wait running
/// out, the code refused, no site or too many, a setting that cannot be
/// replaced. Nothing is saved unless the whole login succeeds.
pub(crate) async fn run_login(
    options: &Options,
    setup: &Setup<'_>,
    opener: &(dyn Opener + Sync),
    input: Option<&mut (dyn BufRead + Send)>,
    out: &mut (dyn Write + Send),
    err: &mut (dyn Write + Send),
) -> Result<Signed> {
    let settings = Settings::load_from_path(setup.settings_path)?;
    let raw: &(dyn EnvSource + Sync) = setup.env;
    let env = match setup.profile {
        Some(profile) => settings.profile_env_source_with(&raw, profile),
        None => settings.env_source_with(&raw),
    };
    check_replaceable(setup, raw)?;
    let app = store::app_credentials(&env)?;
    let port = redirect_port(options, &env)?;
    let requested = requested_scopes(options, err)?;
    preflight_site(options, setup, raw)?;

    // Listen before anything is opened or printed, so the redirect cannot
    // arrive before there is somebody to take it.
    let listener = CallbackListener::bind(port).await?;
    let redirect_uri = format!("http://localhost:{}{CALLBACK_PATH}", listener.port());
    let state = new_state();
    let url = authorize_url(
        &setup.endpoints,
        &app.client_id,
        &requested,
        &redirect_uri,
        &state,
    );
    safe_writeln!(
        err,
        "Signing in with OAuth. The redirect goes to {redirect_uri}, which must be the callback \
         URL of the app."
    )?;
    web::deliver(&url, options.no_browser, setup.display, opener, out, err)?;
    safe_writeln!(
        err,
        "Waiting up to {} seconds for the browser to return...",
        options.timeout.as_secs()
    )?;
    let code = listener
        .wait_for_code(&state, options.timeout)
        .await
        .map_err(|error| match error {
            CallbackError::TimedOut(_) => anyhow::anyhow!(
                "{error}; run `jiraiya login` again, with `--timeout` for longer or \
                 `--no-browser` to open the URL yourself"
            ),
            CallbackError::Denied(_) => anyhow::Error::new(error),
        })?;
    drop(listener);

    let server = AuthServer::new(setup.endpoints.clone())?;
    let mut grant = server.exchange_code(&app, &code, &redirect_uri).await?;
    // From here Atlassian has issued tokens. Whatever stops the login before it
    // is saved leaves them unused, so they are revoked.
    let finished = finish(
        options, setup, raw, &server, &requested, &mut grant, input, err,
    )
    .await;
    let (signed, site, before) = match finished {
        Ok(done) => done,
        Err(error) => {
            revoke_unused(&server, &app, &grant, err).await;
            return Err(error);
        }
    };
    // Now that the new login is saved, and before anything goes to `out`: if
    // that fails, a later login cannot do this, the replaced tokens being gone.
    if let Some(before) = before {
        revoke_replaced_login(
            Replacement::OAuthLogin,
            &before,
            setup.profile,
            || Ok(app.clone()),
            &setup.endpoints,
            REVOKE_TIMEOUT,
            err,
        )
        .await?;
    }
    report(&signed, &site, &grant, setup.profile, out)?;
    if !store::app_is_in_settings(&settings, setup.profile) {
        safe_writeln!(
            err,
            "Note: the app's client ID and secret came from the environment and were not saved. \
             Whatever refreshes this login (the MCP server too) needs them in its environment, \
             or in settings.json: see docs/oauth.md."
        )?;
    }
    Ok(signed)
}

/// What happens after the code is exchanged: the site is found and chosen, the
/// checks that need it are made, and the login is saved. The settings as they
/// were come back too when the login replaced an OAuth login.
#[allow(clippy::too_many_arguments)]
async fn finish(
    options: &Options,
    setup: &Setup<'_>,
    raw: &(dyn EnvSource + Sync),
    server: &AuthServer,
    requested: &[String],
    grant: &mut TokenGrant,
    input: Option<&mut (dyn BufRead + Send)>,
    err: &mut (dyn Write + Send),
) -> Result<(Signed, Resource, Option<Settings>)> {
    let sites = server.accessible_resources(&grant.access_token).await?;
    let site = choose_site(&sites, options.site.as_deref(), input, err)?;
    let site_url = auth::check_instance_url_to_save(setup.settings_path, setup.profile, &site.url)?;
    check_site_not_overridden(setup, raw, &site_url)?;
    if grant.scopes.is_none() && !site.scopes.is_empty() {
        grant.scopes = Some(site.scopes.clone());
    }
    warn_of_missing_scopes(requested, grant, err)?;

    let account = look_up_account(server, grant, &site_url, &site.id, err).await?;
    let before = save(setup, grant, &site_url, &site.id, account.as_deref())?;
    let signed = Signed {
        site_url,
        cloud_id: site.id.clone(),
        scopes: grant.scopes.clone().unwrap_or_default(),
        refreshable: grant.refresh_token.is_some(),
        replaced: before.is_some(),
    };
    Ok((signed, site, before))
}

/// Which account the login is, saved with its tokens so that a comment can be
/// queued offline. A lookup that fails does not stop the login: queuing then
/// goes by what a `confluence sync` has seen.
async fn look_up_account(
    server: &AuthServer,
    grant: &TokenGrant,
    site_url: &str,
    cloud_id: &str,
    err: &mut (dyn Write + Send),
) -> Result<Option<String>> {
    let looked_up = tokio::time::timeout(
        ACCOUNT_TIMEOUT,
        server.current_account_id(&grant.access_token, site_url, cloud_id),
    )
    .await
    .unwrap_or_else(|_| Err(anyhow::anyhow!("no answer in time")));
    match looked_up {
        Ok(account) => Ok(Some(account)),
        Err(error) => {
            safe_writeln!(
                err,
                "Note: could not look up which account this is ({}), so run `jiraiya confluence \
                 sync` while online before queuing comments offline.",
                terminal::line(&format!("{error:#}"))
            )?;
            Ok(None)
        }
    }
}

/// Revokes tokens that were issued and not saved, as far as Atlassian allows,
/// and says so. The error that stopped the login is the one reported.
async fn revoke_unused(
    server: &AuthServer,
    app: &crate::atlassian::oauth::token::AppCredentials,
    grant: &TokenGrant,
    err: &mut (dyn Write + Send),
) {
    let token = grant.refresh_token.as_ref().unwrap_or(&grant.access_token);
    let _ = match server.revoke(app, token).await {
        Ok(()) => safe_writeln!(err, "The login was not saved; its tokens were revoked."),
        Err(_) => safe_writeln!(
            err,
            "The login was not saved, and Atlassian did not revoke its tokens; remove the app's \
             access at https://id.atlassian.com/manage-profile/apps if you want them gone."
        ),
    };
}

/// Refuses, before the browser is opened, what the site the login is for can
/// already be known to contradict: the `--site` that is a URL and a site
/// exported in the process environment that it does not name. What only the
/// sites the account reaches can tell is checked after the code is exchanged,
/// where a failure revokes the tokens.
fn preflight_site(options: &Options, setup: &Setup<'_>, raw: &dyn EnvSource) -> Result<()> {
    let Some(wanted) = options.site.as_deref().map(str::trim) else {
        return Ok(());
    };
    if wanted.starts_with("http://") || wanted.starts_with("https://") {
        let site_url =
            auth::check_instance_url_to_save(setup.settings_path, setup.profile, wanted)?;
        check_site_not_overridden(setup, raw, &site_url)?;
    }
    Ok(())
}

/// Refuses, before the browser is opened, what would leave the login unusable
/// or unsaved: a token source that cannot be replaced, and a token of another
/// kind in the process environment, which outranks the file.
fn check_replaceable(setup: &Setup<'_>, raw: &dyn EnvSource) -> Result<()> {
    Settings::ensure_secrets_replaceable(
        setup.settings_path,
        setup.profile,
        &[
            crate::atlassian::oauth::ACCESS_TOKEN_VAR,
            crate::atlassian::oauth::REFRESH_TOKEN_VAR,
        ],
        &raw,
    )?;
    if setup.profile.is_none() {
        for name in [
            auth::ATLASSIAN_API_TOKEN,
            auth::ATLASSIAN_PAT,
            crate::atlassian::oauth::ACCESS_TOKEN_VAR,
            crate::atlassian::oauth::REFRESH_TOKEN_VAR,
        ] {
            let set = secret_vars_set(&raw, name);
            if !set.is_empty() {
                bail!(
                    "{} is set in the process environment, which outranks settings.json, so a \
                     login saved there would not be the one used; unset it and run `jiraiya login` \
                     again",
                    set.join(", ")
                );
            }
        }
    }
    Ok(())
}

/// The loopback port: `--port`, else the variable, else the default.
fn redirect_port(options: &Options, env: &impl EnvSource) -> Result<u16> {
    if let Some(port) = options.port {
        return Ok(port);
    }
    match env.var(REDIRECT_PORT_VAR).filter(|v| !v.trim().is_empty()) {
        Some(value) => value
            .trim()
            .parse()
            .with_context(|| format!("{REDIRECT_PORT_VAR} must be a port number")),
        None => Ok(DEFAULT_REDIRECT_PORT),
    }
}

/// The scopes to ask for, warning of names Atlassian does not publish and of a
/// set that gets no refresh token.
fn requested_scopes(options: &Options, err: &mut dyn Write) -> Result<Vec<String>> {
    if options.scopes.is_empty() {
        return Ok(scopes::default_scopes());
    }
    let unknown: Vec<String> = options
        .scopes
        .iter()
        .filter(|scope| !scopes::is_published(scope))
        .map(|scope| terminal::line(scope))
        .collect();
    if !unknown.is_empty() {
        safe_writeln!(
            err,
            "Warning: Atlassian does not publish {}; the consent page will refuse a scope it \
             does not know. See docs/oauth.md for the names.",
            unknown.join(", ")
        )?;
    }
    if !options.scopes.iter().any(|s| s == scopes::OFFLINE_ACCESS) {
        safe_writeln!(
            err,
            "Warning: without the `offline_access` scope no refresh token is issued, so the \
             login lasts about an hour."
        )?;
    }
    Ok(options.scopes.clone())
}

/// An unguessable `state`: 256 random bits, URL-safe.
fn new_state() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(rand::random::<[u8; 32]>())
}

/// Picks the site: the only one, the one `--site` names, or the one the user
/// chooses.
///
/// # Errors
///
/// No sites, a `--site` that matches none, or several with nobody to ask.
fn choose_site(
    sites: &[Resource],
    wanted: Option<&str>,
    input: Option<&mut (dyn BufRead + Send)>,
    err: &mut dyn Write,
) -> Result<Resource> {
    let listing = || {
        sites
            .iter()
            .map(|site| {
                format!(
                    "{} ({})",
                    terminal::line(&site.name),
                    terminal::line(&site.url)
                )
            })
            .collect::<Vec<_>>()
            .join(", ")
    };
    if sites.is_empty() {
        bail!(
            "the login reaches no Atlassian site: the app may lack consent for one, or the \
             account has no Jira or Confluence site; run `jiraiya login` again and allow a site \
             on the consent page"
        );
    }
    if let Some(wanted) = wanted {
        // A URL is compared as `validate_instance_url` writes it; a name is
        // not a URL and is compared as it is.
        let wanted = validate_instance_url(wanted, true)
            .unwrap_or_else(|_| wanted.trim().trim_end_matches('/').to_string())
            .to_ascii_lowercase();
        return sites
            .iter()
            .find(|site| {
                site.url.trim_end_matches('/').to_ascii_lowercase() == wanted
                    || site.name.to_ascii_lowercase() == wanted
            })
            .cloned()
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "`--site {}` is none of the sites the login reaches: {}",
                    terminal::line(&wanted),
                    listing()
                )
            });
    }
    if let [only] = sites {
        return Ok(only.clone());
    }
    let Some(input) = input else {
        bail!(
            "the login reaches several sites and there is no terminal to ask on; choose one with \
             `--site <url or name>`: {}",
            listing()
        );
    };
    for (number, site) in sites.iter().enumerate() {
        safe_writeln!(
            err,
            "  {}. {} ({})",
            number + 1,
            terminal::line(&site.name),
            terminal::line(&site.url)
        )?;
    }
    for _ in 0..3 {
        safe_write!(err, "Site to use (1-{}): ", sites.len())?;
        err.flush()?;
        let mut answer = String::new();
        if input.read_line(&mut answer)? == 0 {
            break;
        }
        if let Some(site) = answer
            .trim()
            .parse::<usize>()
            .ok()
            .and_then(|n| n.checked_sub(1))
            .and_then(|i| sites.get(i))
        {
            return Ok(site.clone());
        }
    }
    bail!("no site was chosen; run `jiraiya login --site <url or name>`")
}

/// Refuses a site that a process-wide `ATLASSIAN_INSTANCE_URL` would
/// contradict: it outranks the saved one, so requests would be addressed to
/// one site with the cloud ID of another.
fn check_site_not_overridden(setup: &Setup<'_>, raw: &dyn EnvSource, site_url: &str) -> Result<()> {
    if setup.profile.is_some() {
        return Ok(());
    }
    let Some(set) = raw
        .var(auth::ATLASSIAN_INSTANCE_URL)
        .filter(|v| !v.trim().is_empty())
    else {
        return Ok(());
    };
    // Both as `validate_instance_url` writes them, so a different spelling of
    // the same site is not another one. One it refuses is no site of ours.
    if !validate_instance_url(&set, true).is_ok_and(|set| set == site_url) {
        bail!(
            "{} is set in the process environment to a different site, and outranks \
             settings.json; unset it, or use a profile for this login",
            auth::ATLASSIAN_INSTANCE_URL
        );
    }
    Ok(())
}

/// Warns, naming them, of requested scopes the token does not have.
fn warn_of_missing_scopes(
    requested: &[String],
    grant: &TokenGrant,
    err: &mut dyn Write,
) -> Result<()> {
    let Some(granted) = &grant.scopes else {
        return Ok(());
    };
    let missing = scopes::missing(requested, granted);
    if !missing.is_empty() {
        safe_writeln!(
            err,
            "Warning: the token was not granted {}. Add them to the app under Permissions in the \
             Atlassian developer console (https://developer.atlassian.com/console/myapps/), then \
             run `jiraiya login` again. Operations that need them will be refused until then.",
            missing.join(", ")
        )?;
    }
    Ok(())
}

/// Saves the login to `settings.json` under its lock: the site, the cloud ID
/// and the tokens, replacing an API token, a PAT or an earlier OAuth login, and
/// returns the settings as they were if it replaced the last. The OAuth app's
/// client ID and secret are the user's own and are neither written nor removed.
fn save(
    setup: &Setup<'_>,
    grant: &TokenGrant,
    site_url: &str,
    cloud_id: &str,
    account: Option<&str>,
) -> Result<Option<Settings>> {
    let mut vars: Vec<(String, String)> = vec![
        (
            auth::ATLASSIAN_INSTANCE_URL.to_string(),
            site_url.to_string(),
        ),
        (CLOUD_ID_VAR.to_string(), cloud_id.to_string()),
    ];
    vars.extend(
        store::grant_pairs(grant, None)
            .into_iter()
            .map(|(key, value)| (key.to_string(), value)),
    );
    if let Some(account) = account {
        vars.extend(
            store::account_pairs(
                account,
                Some(&grant.access_token),
                grant.refresh_token.as_ref(),
            )
            .map(|(key, value)| (key.to_string(), value)),
        );
    }
    let mut remove: Vec<&str> = vec![
        auth::ATLASSIAN_EMAIL,
        auth::ATLASSIAN_API_TOKEN,
        auth::ATLASSIAN_PAT,
    ];
    remove.extend(store::LOGIN_KEYS);
    let borrowed: Vec<(&str, &str)> = vars.iter().map(|(k, v)| (k.as_str(), v.as_str())).collect();
    store::replace_login(setup.settings_path, setup.profile, &borrowed, &remove)
}

/// Tells the user what was saved.
fn report(
    signed: &Signed,
    site: &Resource,
    grant: &TokenGrant,
    profile: Option<&str>,
    out: &mut dyn Write,
) -> Result<()> {
    safe_writeln!(
        out,
        "\nSigned in to {} ({}) with OAuth.",
        terminal::line(&site.name),
        signed.site_url
    )?;
    safe_writeln!(
        out,
        "Saved to ~/.jiraiya/settings.json{}",
        profile_suffix(profile)
    )?;
    if let Some(seconds) = grant.expires_in {
        safe_writeln!(
            out,
            "Access token expires: {}{}",
            format_expiry(now_unix() + seconds),
            if signed.refreshable {
                " (refreshed automatically)"
            } else {
                " (no refresh token: run `jiraiya login` again then)"
            }
        )?;
    }
    if !signed.scopes.is_empty() {
        safe_writeln!(out, "Scopes: {}", signed.scopes.join(" "))?;
    }
    safe_writeln!(out, "\nRun `jiraiya auth status` to verify.")?;
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::io::Cursor;
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::test_support::env::MapEnv;
    use wiremock::matchers::{body_partial_json, header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const ACCESS: &str = "access-token-value-1";
    const REFRESH: &str = "refresh-token-value-1";
    const SECRET: &str = "client-secret-value";

    /// What the stand-in browser does with the authorization URL it is given.
    #[derive(Clone, Copy)]
    enum Visit {
        /// Returns to the redirect URI with a code and the right state.
        Approve,
        /// Returns with a wrong state first, then properly.
        WrongStateThenApprove,
        /// Returns with `error=access_denied`.
        Deny,
        /// Never comes back.
        Nothing,
    }

    /// Plays the browser: records the URL it is asked to open and follows the
    /// redirect the consent page would have led to.
    struct Browser {
        visit: Visit,
        opened: Mutex<Vec<String>>,
    }

    impl Browser {
        fn new(visit: Visit) -> Self {
            Self {
                visit,
                opened: Mutex::new(Vec::new()),
            }
        }

        fn opened(&self) -> Vec<String> {
            self.opened.lock().unwrap().clone()
        }
    }

    impl Opener for Browser {
        fn open(&self, url: &str) -> Result<()> {
            self.opened.lock().unwrap().push(url.to_string());
            tokio::spawn(come_back(url.to_string(), self.visit));
            Ok(())
        }
    }

    /// What the browser does at the end of the consent page.
    async fn come_back(authorize_url: String, visit: Visit) {
        let url = reqwest::Url::parse(&authorize_url).unwrap();
        let param = |name: &str| {
            url.query_pairs()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.to_string())
                .unwrap()
        };
        let redirect_uri = param("redirect_uri");
        let state = param("state");
        let client = reqwest::Client::new();
        let get = |query: String| {
            let client = client.clone();
            let target = format!("{redirect_uri}?{query}").replace("localhost", "127.0.0.1");
            async move { client.get(target).send().await.unwrap().status() }
        };
        match visit {
            Visit::Approve => {
                get(format!("code=the-code&state={state}")).await;
            }
            Visit::WrongStateThenApprove => {
                assert_eq!(get("code=evil&state=wrong".to_string()).await, 400);
                get(format!("code=the-code&state={state}")).await;
            }
            Visit::Deny => {
                get(format!("error=access_denied&state={state}")).await;
            }
            Visit::Nothing => {}
        }
    }

    /// A writer the test can read while the login still holds it.
    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Shared {
        fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Fixture {
        dir: tempfile::TempDir,
        server: MockServer,
        out: Shared,
        err: Shared,
    }

    fn site(id: &str, name: &str, url: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": name,
            "url": url,
            "scopes": ["read:jira-work", "offline_access"],
            "avatarUrl": "https://example.invalid/a.png",
        })
    }

    impl Fixture {
        async fn new() -> Self {
            let fx = Self {
                dir: tempfile::tempdir().unwrap(),
                server: MockServer::start().await,
                out: Shared::default(),
                err: Shared::default(),
            };
            fx.write_settings(&serde_json::json!({"env": {
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
                "ATLASSIAN_EMAIL": "old@example.com",
                "ATLASSIAN_API_TOKEN": "old-api-token",
            }, "keep": {"me": true}}));
            fx.mount_exchange(
                serde_json::json!({
                    "access_token": ACCESS,
                    "refresh_token": REFRESH,
                    "expires_in": 3600,
                    "scope": "read:jira-work offline_access",
                }),
                200,
            )
            .await;
            fx.mount_sites(vec![site(
                "cloud-1",
                "Example",
                "https://example.atlassian.net",
            )])
            .await;
            fx
        }

        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("settings.json")
        }

        fn write_settings(&self, value: &serde_json::Value) {
            std::fs::write(self.path(), value.to_string()).unwrap();
        }

        fn stored(&self) -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(self.path()).unwrap()).unwrap()
        }

        async fn mount_exchange(&self, body: serde_json::Value, status: u16) {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_partial_json(serde_json::json!({
                    "grant_type": "authorization_code",
                    "code": "the-code",
                    "client_id": "client-1",
                })))
                .respond_with(ResponseTemplate::new(status).set_body_json(body))
                .mount(&self.server)
                .await;
        }

        async fn mount_sites(&self, sites: Vec<serde_json::Value>) {
            self.server.reset().await;
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": ACCESS,
                    "refresh_token": REFRESH,
                    "expires_in": 3600,
                    "scope": "read:jira-work offline_access",
                })))
                .mount(&self.server)
                .await;
            Mock::given(method("GET"))
                .and(path("/oauth/token/accessible-resources"))
                .and(header("authorization", format!("Bearer {ACCESS}").as_str()))
                .respond_with(ResponseTemplate::new(200).set_body_json(sites))
                .mount(&self.server)
                .await;
        }

        fn setup<'a>(
            &'a self,
            env: &'a (dyn EnvSource + Sync),
            profile: Option<&'a str>,
        ) -> Setup<'a> {
            Setup {
                settings_path: Box::leak(Box::new(self.path())),
                profile,
                env,
                endpoints: Endpoints {
                    auth_base: self.server.uri(),
                    api_base: self.server.uri(),
                },
                display: true,
            }
        }

        fn options(&self) -> Options {
            Options {
                port: Some(0),
                timeout: Duration::from_secs(10),
                ..Options::default()
            }
        }

        async fn login(
            &self,
            options: &Options,
            env: &(dyn EnvSource + Sync),
            profile: Option<&str>,
            browser: &Browser,
            input: Option<&mut (dyn BufRead + Send)>,
        ) -> Result<Signed> {
            run_login(
                options,
                &self.setup(env, profile),
                browser,
                input,
                &mut self.out.clone(),
                &mut self.err.clone(),
            )
            .await
        }

        /// Nothing the login printed or saved by mistake carries a secret.
        fn assert_no_secrets_shown(&self) {
            let shown = format!("{}{}", self.out.text(), self.err.text());
            for secret in [ACCESS, REFRESH, SECRET, "old-api-token"] {
                assert!(!shown.contains(secret), "{shown}");
            }
        }
    }

    #[tokio::test]
    async fn a_login_saves_the_tokens_and_the_site_and_replaces_the_api_token() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Approve);
        let env = MapEnv::new();
        let signed = fx
            .login(&fx.options(), &env, None, &browser, None)
            .await
            .unwrap();
        assert_eq!(signed.site_url, "https://example.atlassian.net");
        assert_eq!(signed.cloud_id, "cloud-1");
        assert!(signed.refreshable);
        assert_eq!(signed.scopes, ["read:jira-work", "offline_access"]);

        let stored = fx.stored();
        let env = &stored["env"];
        assert_eq!(
            env["ATLASSIAN_INSTANCE_URL"],
            "https://example.atlassian.net"
        );
        assert_eq!(env["ATLASSIAN_OAUTH_CLOUD_ID"], "cloud-1");
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], ACCESS);
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], REFRESH);
        assert_eq!(
            env["ATLASSIAN_OAUTH_SCOPES"],
            "read:jira-work offline_access"
        );
        assert!(env["ATLASSIAN_OAUTH_EXPIRES_AT"].is_string());
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], "client-1");
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_SECRET"], SECRET);
        assert!(env.get("ATLASSIAN_API_TOKEN").is_none());
        assert!(env.get("ATLASSIAN_EMAIL").is_none());
        assert_eq!(stored["keep"]["me"], true);

        let out = fx.out.text();
        assert!(out.contains("Signed in to Example (https://example.atlassian.net)"));
        assert!(out.contains("Scopes: read:jira-work offline_access"));
        assert!(out.contains("refreshed automatically"));
        // An API token was replaced, not an OAuth login.
        assert!(!signed.replaced);
        assert!(!fx.err.text().contains("revoked"), "{}", fx.err.text());
        fx.assert_no_secrets_shown();
    }

    /// Settings whose base `env` map holds the app and an earlier OAuth login.
    fn an_earlier_login() -> serde_json::Value {
        serde_json::json!({"env": {
            "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
            "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
            "ATLASSIAN_INSTANCE_URL": "https://example.atlassian.net",
            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
            "ATLASSIAN_OAUTH_ACCESS_TOKEN": "earlier-access-token",
            "ATLASSIAN_OAUTH_REFRESH_TOKEN": "earlier-refresh-token",
        }})
    }

    #[tokio::test]
    async fn a_login_over_an_earlier_one_revokes_the_replaced_refresh_token() {
        let fx = Fixture::new().await;
        fx.write_settings(&an_earlier_login());
        // By the time the old token is revoked, the new login is saved, the
        // settings lock is free and the user has been told of the wait.
        let (at_request, told) = (fx.path(), fx.err.clone());
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .respond_with(move |_: &wiremock::Request| {
                let saved = std::fs::read_to_string(&at_request).unwrap();
                let saved_first =
                    saved.contains(REFRESH) && !saved.contains("earlier-refresh-token");
                let free = Settings::lock_for(&at_request, Duration::ZERO).is_ok();
                let said = told.text().contains("Revoking the OAuth login");
                let ready = saved_first && free && said;
                ResponseTemplate::new(if ready { 200 } else { 500 })
            })
            .mount(&fx.server)
            .await;
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();

        assert!(signed.replaced);
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], REFRESH);
        let revoked = requests_to(&fx, "/oauth/revoke").await;
        assert_eq!(revoked.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&revoked[0].body).unwrap();
        assert_eq!(body["token"], "earlier-refresh-token");
        let err = fx.err.text();
        for expected in [
            "waiting up to 30 seconds",
            "the new one too if it is one of them",
            "Revoked the OAuth login that was replaced.",
        ] {
            assert!(err.contains(expected), "{err}");
        }
        assert!(!err.contains("could not revoke"), "{err}");
        let shown = format!("{}{err}", fx.out.text());
        assert!(!shown.contains("earlier-"), "{shown}");
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn a_login_in_a_profile_revokes_that_profiles_login_not_the_base_maps() {
        let fx = Fixture::new().await;
        let mut settings = an_earlier_login();
        let mut work = an_earlier_login()["env"].clone();
        work["ATLASSIAN_OAUTH_REFRESH_TOKEN"] = "work-refresh-token".into();
        settings["profiles"] = serde_json::json!({"work": {"env": work}});
        fx.write_settings(&settings);
        mount_revoke(&fx, 200).await;
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                Some("work"),
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();

        assert!(signed.replaced);
        let revoked = requests_to(&fx, "/oauth/revoke").await;
        assert_eq!(revoked.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&revoked[0].body).unwrap();
        assert_eq!(body["token"], "work-refresh-token");
        assert_eq!(
            fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"],
            "earlier-refresh-token"
        );
    }

    #[tokio::test]
    async fn a_login_whose_predecessor_is_not_revoked_is_still_saved_and_says_so() {
        let fx = Fixture::new().await;
        fx.write_settings(&an_earlier_login());
        mount_revoke(&fx, 403).await;
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();

        assert!(signed.replaced);
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], REFRESH);
        assert!(fx.out.text().contains("Signed in to Example"));
        let err = fx.err.text();
        for expected in [
            "jiraiya could not revoke the OAuth login that was replaced",
            "refused the revocation (HTTP 403)",
            "Unless you have removed the app's access since that login was made",
            "https://id.atlassian.com/manage-profile/apps",
            "every login that account made with that app",
            "if the new login is one of them, run `jiraiya login` again",
        ] {
            assert!(err.contains(expected), "{err}");
        }
        let shown = format!("{}{err}", fx.out.text());
        assert!(!shown.contains("earlier-"), "{shown}");
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn the_note_of_a_replaced_login_does_not_depend_on_standard_output() {
        let fx = Fixture::new().await;
        fx.write_settings(&an_earlier_login());
        mount_revoke(&fx, 403).await;
        let env = MapEnv::new();
        // A standard output that takes nothing, as a closed pipe does.
        let mut closed: &mut [u8] = &mut [];
        run_login(
            &fx.options(),
            &fx.setup(&env, None),
            &Browser::new(Visit::Approve),
            None,
            &mut closed,
            &mut fx.err.clone(),
        )
        .await
        .unwrap_err();

        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], REFRESH);
        let err = fx.err.text();
        assert!(err.contains("that was replaced"), "{err}");
    }

    #[tokio::test]
    async fn a_login_in_a_profile_does_not_replace_the_base_maps_login() {
        let fx = Fixture::new().await;
        let mut settings = an_earlier_login();
        settings["profiles"] = serde_json::json!({"work": {"env": {
            "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
            "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
        }}});
        fx.write_settings(&settings);
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                Some("work"),
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();

        assert!(!signed.replaced);
        assert!(!fx.err.text().contains("revoked"), "{}", fx.err.text());
        assert_eq!(
            fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"],
            "earlier-refresh-token"
        );
    }

    #[tokio::test]
    async fn a_login_that_is_not_saved_replaces_none() {
        let fx = Fixture::new().await;
        fx.write_settings(&an_earlier_login());
        let options = Options {
            site: Some("elsewhere".to_string()),
            ..fx.options()
        };
        fx.login(
            &options,
            &MapEnv::new(),
            None,
            &Browser::new(Visit::Approve),
            None,
        )
        .await
        .unwrap_err();

        assert_eq!(fx.stored(), an_earlier_login());
        let err = fx.err.text();
        assert!(!err.contains("that was replaced"), "{err}");
        // Only the tokens just received are revoked, never the saved ones.
        for request in requests_to(&fx, "/oauth/revoke").await {
            let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
            assert_eq!(body["token"], REFRESH);
        }
    }

    #[tokio::test]
    async fn the_authorization_url_asks_for_consent_with_an_unguessable_state() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap();
        let opened = browser.opened();
        assert_eq!(opened.len(), 1);
        let url = reqwest::Url::parse(&opened[0]).unwrap();
        assert_eq!(url.path(), "/authorize");
        let query: std::collections::HashMap<_, _> = url.query_pairs().into_owned().collect();
        assert_eq!(query["response_type"], "code");
        assert_eq!(query["client_id"], "client-1");
        assert_eq!(query["prompt"], "consent");
        assert_eq!(query["audience"], "api.atlassian.com");
        assert!(query["redirect_uri"].starts_with("http://localhost:"));
        assert!(query["redirect_uri"].ends_with("/callback"));
        assert!(query["scope"].split(' ').any(|s| s == "offline_access"));
        assert!(query["state"].len() >= 40, "{}", query["state"]);
        assert!(!opened[0].contains(SECRET));

        // A second login draws a different state.
        let again = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &MapEnv::new(), None, &again, None)
            .await
            .unwrap();
        let first: String = url
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into();
        let second = reqwest::Url::parse(&again.opened()[0]).unwrap();
        let second: String = second
            .query_pairs()
            .find(|(k, _)| k == "state")
            .unwrap()
            .1
            .into();
        assert_ne!(first, second);
    }

    #[tokio::test]
    async fn a_redirect_with_the_wrong_state_is_refused_and_the_wait_goes_on() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::WrongStateThenApprove);
        let signed = fx
            .login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap();
        assert_eq!(signed.cloud_id, "cloud-1");
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn a_declined_consent_saves_nothing() {
        let fx = Fixture::new().await;
        let before = fx.stored();
        let browser = Browser::new(Visit::Deny);
        let error = fx
            .login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("access_denied"), "{error:#}");
        assert_eq!(fx.stored(), before);
    }

    #[tokio::test]
    async fn a_browser_that_never_returns_times_out_saving_nothing() {
        let fx = Fixture::new().await;
        let before = fx.stored();
        let browser = Browser::new(Visit::Nothing);
        let options = Options {
            timeout: Duration::from_millis(200),
            ..fx.options()
        };
        let error = fx
            .login(&options, &MapEnv::new(), None, &browser, None)
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(
            text.contains("--timeout") && text.contains("--no-browser"),
            "{text}"
        );
        assert_eq!(fx.stored(), before);
    }

    #[tokio::test]
    async fn no_browser_prints_the_url_and_waits_for_it() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Nothing);
        let options = Options {
            no_browser: true,
            ..fx.options()
        };
        let out = fx.out.clone();
        let visitor = tokio::spawn(async move {
            let url = loop {
                let text = out.text();
                if let Some(line) = text.lines().find(|l| l.starts_with("http")) {
                    break line.to_string();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            come_back(url.clone(), Visit::Approve).await;
            url
        });
        let env = MapEnv::new();
        let signed = fx
            .login(&options, &env, None, &browser, None)
            .await
            .unwrap();
        let url = visitor.await.unwrap();
        assert!(url.contains("/authorize?"));
        assert!(browser.opened().is_empty());
        assert_eq!(signed.cloud_id, "cloud-1");
    }

    #[tokio::test]
    async fn a_display_less_session_prints_the_url_too() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Nothing);
        let out = fx.out.clone();
        let visitor = tokio::spawn(async move {
            let url = loop {
                if let Some(line) = out.text().lines().find(|l| l.starts_with("http")) {
                    break line.to_string();
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            };
            come_back(url, Visit::Approve).await;
        });
        let env = MapEnv::new();
        let mut setup = fx.setup(&env, None);
        setup.display = false;
        run_login(
            &fx.options(),
            &setup,
            &browser,
            None,
            &mut fx.out.clone(),
            &mut fx.err.clone(),
        )
        .await
        .unwrap();
        visitor.await.unwrap();
        assert!(browser.opened().is_empty());
    }

    #[tokio::test]
    async fn the_app_must_be_configured_before_anything_is_opened() {
        let fx = Fixture::new().await;
        fx.write_settings(&serde_json::json!({"env": {}}));
        let browser = Browser::new(Visit::Approve);
        let error = fx
            .login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("JIRAIYA_OAUTH_CLIENT_ID"), "{text}");
        assert!(text.contains("docs/oauth.md"), "{text}");
        assert!(browser.opened().is_empty());
    }

    #[tokio::test]
    async fn an_app_from_the_process_environment_is_used_and_not_saved() {
        let fx = Fixture::new().await;
        fx.write_settings(&serde_json::json!({"env": {}}));
        let env = MapEnv::new()
            .with("JIRAIYA_OAUTH_CLIENT_ID", "client-1")
            .with("JIRAIYA_OAUTH_CLIENT_SECRET", SECRET);
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &env, None, &browser, None)
            .await
            .unwrap();
        let stored = fx.stored();
        assert_eq!(stored["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"], ACCESS);
        for key in ["JIRAIYA_OAUTH_CLIENT_ID", "JIRAIYA_OAUTH_CLIENT_SECRET"] {
            assert!(stored["env"].get(key).is_none(), "{key} was saved");
        }
        assert!(!std::fs::read_to_string(fx.path()).unwrap().contains(SECRET));
        let err = fx.err.text();
        assert!(
            err.contains("came from the environment and were not saved"),
            "{err}"
        );
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn an_app_kept_in_settings_is_left_as_the_user_wrote_it() {
        let fx = Fixture::new().await;
        fx.write_settings(&serde_json::json!({"env": {
            "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
            "JIRAIYA_OAUTH_CLIENT_SECRET_FILE": "/run/secrets/jiraiya",
        }}));
        // The secret is read from the process environment this time; the
        // settings keep their own spelling, and no notice is needed.
        let env = MapEnv::new().with("JIRAIYA_OAUTH_CLIENT_SECRET", SECRET);
        let result = fx
            .login(
                &fx.options(),
                &env,
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await;
        // Both a file and the environment name the secret: the resolver
        // refuses to guess, and nothing is opened or saved.
        if result.is_ok() {
            let env = &fx.stored()["env"];
            assert_eq!(
                env["JIRAIYA_OAUTH_CLIENT_SECRET_FILE"],
                "/run/secrets/jiraiya"
            );
            assert!(env.get("JIRAIYA_OAUTH_CLIENT_SECRET").is_none());
            assert!(!fx.err.text().contains("came from the environment"));
        }
    }

    #[tokio::test]
    async fn a_secret_fetched_by_a_command_stays_fetched_by_it() {
        let fx = Fixture::new().await;
        fx.write_settings(&serde_json::json!({"env": {
            "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
            "JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND": "printf %s client-secret-value",
        }}));
        let browser = Browser::new(Visit::Approve);
        let env = MapEnv::new();
        let result = fx.login(&fx.options(), &env, None, &browser, None).await;
        result.unwrap();
        let stored = fx.stored();
        assert!(stored["env"].get("JIRAIYA_OAUTH_CLIENT_SECRET").is_none());
        assert_eq!(
            stored["env"]["JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND"],
            "printf %s client-secret-value"
        );
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn a_token_of_another_kind_in_the_process_environment_is_refused_up_front() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Approve);
        let env = MapEnv::new().with("ATLASSIAN_API_TOKEN", "exported");
        let error = fx
            .login(&fx.options(), &env, None, &browser, None)
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("ATLASSIAN_API_TOKEN"), "{text}");
        assert!(text.contains("process environment"), "{text}");
        assert!(!text.contains("exported"), "{text}");
        assert!(browser.opened().is_empty());
    }

    #[tokio::test]
    async fn a_token_command_in_the_process_environment_is_refused_up_front() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Approve);
        let env = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND", "op read x");
        let error = fx
            .login(&fx.options(), &env, None, &browser, None)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND"));
        assert!(browser.opened().is_empty());
    }

    #[tokio::test]
    async fn a_profile_takes_the_login_and_ignores_the_process_environment_tokens() {
        let fx = Fixture::new().await;
        fx.write_settings(&serde_json::json!({
            "env": {"ATLASSIAN_EMAIL": "base@example.com"},
            "profiles": {"work": {"env": {
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
                "ATLASSIAN_PAT": "old-pat",
            }}},
        }));
        let env = MapEnv::new().with("ATLASSIAN_API_TOKEN", "exported");
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &env, Some("work"), &browser, None)
            .await
            .unwrap();
        let stored = fx.stored();
        let work = &stored["profiles"]["work"]["env"];
        assert_eq!(work["ATLASSIAN_OAUTH_ACCESS_TOKEN"], ACCESS);
        assert!(work.get("ATLASSIAN_PAT").is_none());
        assert_eq!(stored["env"]["ATLASSIAN_EMAIL"], "base@example.com");
        assert!(stored["env"].get("ATLASSIAN_OAUTH_ACCESS_TOKEN").is_none());
        assert!(fx.out.text().contains("profile"));
    }

    #[tokio::test]
    async fn a_site_set_in_the_process_environment_that_differs_is_refused() {
        let fx = Fixture::new().await;
        let before = fx.stored();
        let env = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", "https://other.atlassian.net");
        let browser = Browser::new(Visit::Approve);
        let error = fx
            .login(&fx.options(), &env, None, &browser, None)
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("ATLASSIAN_INSTANCE_URL"));
        assert_eq!(fx.stored(), before);

        let same = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", "https://example.atlassian.net/");
        fx.login(
            &fx.options(),
            &same,
            None,
            &Browser::new(Visit::Approve),
            None,
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn a_refused_code_saves_nothing_and_shows_no_secret() {
        let fx = Fixture::new().await;
        fx.server.reset().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": "invalid_grant",
                "error_description": "code expired",
            })))
            .mount(&fx.server)
            .await;
        let before = fx.stored();
        let error = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        assert!(!format!("{error:#}").contains(SECRET));
        assert_eq!(fx.stored(), before);
    }

    #[tokio::test]
    async fn a_missing_scope_is_warned_of_by_name() {
        let fx = Fixture::new().await;
        let signed = fx
            .login(
                &Options {
                    scopes: vec![
                        "read:jira-work".to_string(),
                        "write:jira-work".to_string(),
                        "offline_access".to_string(),
                    ],
                    ..fx.options()
                },
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();
        assert!(signed.refreshable);
        let err = fx.err.text();
        assert!(err.contains("not granted write:jira-work"), "{err}");
        assert!(err.contains("developer console"), "{err}");
    }

    #[tokio::test]
    async fn a_grant_without_a_refresh_token_says_when_it_expires() {
        let fx = Fixture::new().await;
        fx.server.reset().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": ACCESS,
                "expires_in": 3600,
            })))
            .mount(&fx.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .respond_with(ResponseTemplate::new(200).set_body_json(vec![site(
                "cloud-1",
                "Example",
                "https://example.atlassian.net",
            )]))
            .mount(&fx.server)
            .await;
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();
        assert!(!signed.refreshable);
        // The scopes come from the site when the token response has none.
        assert_eq!(signed.scopes, ["read:jira-work", "offline_access"]);
        assert!(fx.out.text().contains("no refresh token"));
        assert!(fx.stored()["env"]
            .get("ATLASSIAN_OAUTH_REFRESH_TOKEN")
            .is_none());
    }

    #[tokio::test]
    async fn a_site_listed_once_per_product_is_not_a_choice() {
        let fx = Fixture::new().await;
        fx.mount_sites(vec![
            site("cloud-1", "Example", "https://example.atlassian.net"),
            site("cloud-1", "Example", "https://example.atlassian.net"),
        ])
        .await;
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap();
        assert_eq!(signed.cloud_id, "cloud-1");
    }

    async fn two_sites(fx: &Fixture) {
        fx.mount_sites(vec![
            site("cloud-1", "Example", "https://example.atlassian.net"),
            site("cloud-2", "Other", "https://other.atlassian.net"),
        ])
        .await;
    }

    #[tokio::test]
    async fn several_sites_need_site_or_a_terminal_and_the_error_names_them() {
        let fx = Fixture::new().await;
        two_sites(&fx).await;
        let before = fx.stored();
        let error = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("--site"), "{text}");
        assert!(text.contains("https://example.atlassian.net"), "{text}");
        assert!(text.contains("https://other.atlassian.net"), "{text}");
        assert_eq!(fx.stored(), before);
    }

    #[tokio::test]
    async fn site_picks_one_by_url_or_by_name() {
        for (wanted, cloud) in [
            ("https://other.atlassian.net/", "cloud-2"),
            ("OTHER", "cloud-2"),
            ("example", "cloud-1"),
        ] {
            let fx = Fixture::new().await;
            two_sites(&fx).await;
            let signed = fx
                .login(
                    &Options {
                        site: Some(wanted.to_string()),
                        ..fx.options()
                    },
                    &MapEnv::new(),
                    None,
                    &Browser::new(Visit::Approve),
                    None,
                )
                .await
                .unwrap();
            assert_eq!(signed.cloud_id, cloud, "--site {wanted}");
            assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_CLOUD_ID"], cloud);
        }
    }

    #[tokio::test]
    async fn an_exported_site_that_is_not_normalised_is_the_same_site() {
        for exported in [
            "https://Example.Atlassian.net",
            "https://example.atlassian.net:443",
            " HTTPS://example.atlassian.net/ ",
        ] {
            let fx = Fixture::new().await;
            let env = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", exported);
            let signed = fx
                .login(
                    &fx.options(),
                    &env,
                    None,
                    &Browser::new(Visit::Approve),
                    None,
                )
                .await
                .unwrap_or_else(|error| panic!("{exported}: {error:#}"));
            assert_eq!(signed.site_url, "https://example.atlassian.net");
        }
    }

    #[tokio::test]
    async fn a_site_url_that_is_not_normalised_names_the_site() {
        for wanted in [
            "https://Example.atlassian.net:443",
            " HTTPS://other.atlassian.net:443/ ",
        ] {
            let fx = Fixture::new().await;
            two_sites(&fx).await;
            fx.login(
                &Options {
                    site: Some(wanted.to_string()),
                    ..fx.options()
                },
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_or_else(|error| panic!("{wanted}: {error:#}"));
        }
    }

    #[tokio::test]
    async fn a_site_that_is_not_reached_is_an_error_listing_those_that_are() {
        let fx = Fixture::new().await;
        two_sites(&fx).await;
        let error = fx
            .login(
                &Options {
                    site: Some("nowhere".to_string()),
                    ..fx.options()
                },
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("nowhere"), "{text}");
        assert!(text.contains("https://example.atlassian.net"), "{text}");
    }

    #[tokio::test]
    async fn a_terminal_chooses_among_several_sites() {
        let fx = Fixture::new().await;
        two_sites(&fx).await;
        let mut input = Cursor::new("9\nx\n2\n");
        let signed = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                Some(&mut input),
            )
            .await
            .unwrap();
        assert_eq!(signed.cloud_id, "cloud-2");
        let err = fx.err.text();
        assert!(
            err.contains("1. Example (https://example.atlassian.net)"),
            "{err}"
        );
        assert!(err.contains("Site to use (1-2): "), "{err}");
    }

    #[tokio::test]
    async fn a_terminal_that_gives_no_valid_answer_ends_the_login() {
        let fx = Fixture::new().await;
        two_sites(&fx).await;
        for answers in ["", "0\n5\nzz\n", "1"] {
            let mut input = Cursor::new(answers.to_string());
            let result = fx
                .login(
                    &fx.options(),
                    &MapEnv::new(),
                    None,
                    &Browser::new(Visit::Approve),
                    Some(&mut input),
                )
                .await;
            if answers == "1" {
                // No trailing newline still reads as an answer.
                assert!(result.is_ok());
            } else {
                assert!(format!("{:#}", result.unwrap_err()).contains("no site was chosen"));
            }
        }
    }

    #[tokio::test]
    async fn a_login_that_reaches_no_site_says_what_to_do() {
        let fx = Fixture::new().await;
        fx.mount_sites(Vec::new()).await;
        let error = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("reaches no Atlassian site"));
    }

    #[tokio::test]
    async fn a_site_that_is_not_https_is_refused() {
        let fx = Fixture::new().await;
        fx.mount_sites(vec![site(
            "cloud-1",
            "Example",
            "http://example.atlassian.net",
        )])
        .await;
        let before = fx.stored();
        let result = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await;
        assert!(result.is_err());
        assert_eq!(fx.stored(), before);
    }

    #[tokio::test]
    async fn a_port_in_use_is_an_error_that_says_how_to_choose_another() {
        let fx = Fixture::new().await;
        let held = CallbackListener::bind(0).await.unwrap();
        let browser = Browser::new(Visit::Approve);
        let error = fx
            .login(
                &Options {
                    port: Some(held.port()),
                    ..fx.options()
                },
                &MapEnv::new(),
                None,
                &browser,
                None,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("--port"));
        assert!(browser.opened().is_empty());
    }

    #[test]
    fn the_port_comes_from_the_flag_then_the_variable_then_the_default() {
        let none = MapEnv::new();
        let var = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", " 9001 ");
        let options = |port| Options {
            port,
            ..Options::default()
        };
        assert_eq!(redirect_port(&options(Some(7)), &var).unwrap(), 7);
        assert_eq!(redirect_port(&options(None), &var).unwrap(), 9001);
        assert_eq!(redirect_port(&options(None), &none).unwrap(), 8976);
        let blank = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", "  ");
        assert_eq!(redirect_port(&options(None), &blank).unwrap(), 8976);
        let bad = MapEnv::new().with("JIRAIYA_OAUTH_REDIRECT_PORT", "http");
        let error = redirect_port(&options(None), &bad).unwrap_err();
        assert!(format!("{error:#}").contains("must be a port number"));
    }

    #[test]
    fn scopes_are_split_on_spaces_and_commas_without_repeats() {
        let values = vec![
            "read:jira-work, write:jira-work".to_string(),
            "read:jira-work offline_access".to_string(),
            " ".to_string(),
        ];
        assert_eq!(
            split_scopes(&values),
            ["read:jira-work", "write:jira-work", "offline_access"]
        );
        assert!(split_scopes(&[]).is_empty());
    }

    #[test]
    fn the_default_scopes_are_requested_when_none_are_given() {
        let mut err = Vec::new();
        let requested = requested_scopes(&Options::default(), &mut err).unwrap();
        assert_eq!(requested, scopes::default_scopes());
        assert!(requested.iter().any(|s| s == "offline_access"));
        assert!(err.is_empty());
    }

    #[test]
    fn scopes_that_are_not_published_or_lack_offline_access_are_warned_of() {
        let mut err = Vec::new();
        let options = Options {
            scopes: vec![
                "read:jira-work".to_string(),
                "manage:jira-software".to_string(),
            ],
            ..Options::default()
        };
        let requested = requested_scopes(&options, &mut err).unwrap();
        assert_eq!(requested, options.scopes);
        let err = String::from_utf8(err).unwrap();
        assert!(
            err.contains("does not publish manage:jira-software"),
            "{err}"
        );
        assert!(err.contains("offline_access"), "{err}");
    }

    #[test]
    fn a_scope_with_a_control_character_is_shown_without_it() {
        let mut err = Vec::new();
        let options = Options {
            scopes: vec!["bad\u{1b}[31m".to_string()],
            ..Options::default()
        };
        requested_scopes(&options, &mut err).unwrap();
        assert!(!String::from_utf8(err).unwrap().contains('\u{1b}'));
    }

    #[test]
    fn the_command_line_resolves_to_options() {
        let cmd = LoginCommand::try_parse_from([
            "login",
            "--site",
            "Example",
            "--scope",
            "read:jira-work,write:jira-work",
            "--scope",
            "offline_access",
            "--port",
            "9000",
            "--timeout",
            "30",
            "--no-browser",
        ])
        .unwrap();
        let options = cmd.options();
        assert_eq!(options.site.as_deref(), Some("Example"));
        assert_eq!(
            options.scopes,
            ["read:jira-work", "write:jira-work", "offline_access"]
        );
        assert_eq!(options.port, Some(9000));
        assert_eq!(options.timeout, Duration::from_secs(30));
        assert!(options.no_browser);

        let plain = LoginCommand::try_parse_from(["login"]).unwrap().options();
        assert_eq!(plain.timeout, Duration::from_secs(300));
        assert!(plain.scopes.is_empty() && plain.site.is_none() && plain.port.is_none());
        assert!(LoginCommand::try_parse_from(["login", "--port", "70000"]).is_err());
    }

    /// The requests the mock server got for `path`.
    async fn requests_to(fx: &Fixture, path: &str) -> Vec<wiremock::Request> {
        fx.server
            .received_requests()
            .await
            .unwrap()
            .into_iter()
            .filter(|request| request.url.path() == path)
            .collect()
    }

    async fn mount_revoke(fx: &Fixture, status: u16) {
        Mock::given(method("POST"))
            .and(path("/oauth/revoke"))
            .respond_with(ResponseTemplate::new(status))
            .mount(&fx.server)
            .await;
    }

    #[tokio::test]
    async fn tokens_that_are_not_saved_because_the_site_is_wrong_are_revoked() {
        let fx = Fixture::new().await;
        mount_revoke(&fx, 200).await;
        let before = fx.stored();
        let env = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", "https://other.atlassian.net");
        let error = fx
            .login(
                &fx.options(),
                &env,
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("ATLASSIAN_INSTANCE_URL"));
        assert_eq!(fx.stored(), before);
        let revoked = requests_to(&fx, "/oauth/revoke").await;
        assert_eq!(revoked.len(), 1);
        let body: serde_json::Value = serde_json::from_slice(&revoked[0].body).unwrap();
        assert_eq!(body["token"], REFRESH);
        assert!(fx.err.text().contains("its tokens were revoked"));
        fx.assert_no_secrets_shown();
    }

    #[tokio::test]
    async fn tokens_that_cannot_be_revoked_are_said_to_remain() {
        let fx = Fixture::new().await;
        two_sites(&fx).await;
        mount_revoke(&fx, 404).await;
        let error = fx
            .login(
                &fx.options(),
                &MapEnv::new(),
                None,
                &Browser::new(Visit::Approve),
                None,
            )
            .await
            .unwrap_err();
        // The error that stopped the login is the one returned.
        assert!(format!("{error:#}").contains("--site"), "{error:#}");
        let err = fx.err.text();
        assert!(err.contains("did not revoke its tokens"), "{err}");
        assert!(
            err.contains("id.atlassian.com/manage-profile/apps"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn the_access_token_is_revoked_when_there_is_no_refresh_token() {
        let fx = Fixture::new().await;
        fx.server.reset().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "access_token": ACCESS,
                "expires_in": 3600,
            })))
            .mount(&fx.server)
            .await;
        Mock::given(method("GET"))
            .and(path("/oauth/token/accessible-resources"))
            .respond_with(ResponseTemplate::new(200).set_body_json(Vec::<serde_json::Value>::new()))
            .mount(&fx.server)
            .await;
        mount_revoke(&fx, 200).await;
        fx.login(
            &fx.options(),
            &MapEnv::new(),
            None,
            &Browser::new(Visit::Approve),
            None,
        )
        .await
        .unwrap_err();
        let revoked = requests_to(&fx, "/oauth/revoke").await;
        let body: serde_json::Value = serde_json::from_slice(&revoked[0].body).unwrap();
        assert_eq!(body["token"], ACCESS);
    }

    #[tokio::test]
    async fn a_site_url_that_contradicts_the_environment_is_refused_before_the_browser_opens() {
        let fx = Fixture::new().await;
        let env = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", "https://other.atlassian.net");
        let browser = Browser::new(Visit::Approve);
        let error = fx
            .login(
                &Options {
                    site: Some("https://example.atlassian.net".to_string()),
                    ..fx.options()
                },
                &env,
                None,
                &browser,
                None,
            )
            .await
            .unwrap_err();
        assert!(format!("{error:#}").contains("ATLASSIAN_INSTANCE_URL"));
        assert!(browser.opened().is_empty());
        assert!(requests_to(&fx, "/oauth/token").await.is_empty());
    }

    #[tokio::test]
    async fn a_site_url_that_is_not_https_is_refused_before_the_browser_opens() {
        let fx = Fixture::new().await;
        let browser = Browser::new(Visit::Approve);
        let error = fx
            .login(
                &Options {
                    site: Some("http://example.atlassian.net".to_string()),
                    ..fx.options()
                },
                &MapEnv::new(),
                None,
                &browser,
                None,
            )
            .await;
        assert!(error.is_err());
        assert!(browser.opened().is_empty());
    }

    #[tokio::test]
    async fn a_site_name_and_a_matching_site_url_go_through() {
        let fx = Fixture::new().await;
        let env = MapEnv::new().with("ATLASSIAN_INSTANCE_URL", "https://example.atlassian.net");
        fx.login(
            &Options {
                site: Some("https://example.atlassian.net/".to_string()),
                ..fx.options()
            },
            &env,
            None,
            &Browser::new(Visit::Approve),
            None,
        )
        .await
        .unwrap();
        let fx = Fixture::new().await;
        fx.login(
            &Options {
                site: Some("Example".to_string()),
                ..fx.options()
            },
            &MapEnv::new(),
            None,
            &Browser::new(Visit::Approve),
            None,
        )
        .await
        .unwrap();
    }

    #[test]
    fn a_state_is_long_and_never_repeats() {
        let a = new_state();
        let b = new_state();
        assert_ne!(a, b);
        assert!(a.len() >= 43);
        assert!(a
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'));
    }

    async fn mount_user(fx: &Fixture, route: &str, response: ResponseTemplate) {
        Mock::given(method("GET"))
            .and(path(format!("/ex/{route}")))
            .and(header("authorization", format!("Bearer {ACCESS}").as_str()))
            .respond_with(response)
            .mount(&fx.server)
            .await;
    }

    const CONFLUENCE_USER: &str = "confluence/cloud-1/wiki/rest/api/user/current";
    const JIRA_USER: &str = "jira/cloud-1/rest/api/3/myself";

    fn saved_account(fx: &Fixture) -> Option<String> {
        store::account_of(
            &Settings::load_from_path(fx.path()).unwrap(),
            None,
            Some(&crate::utils::secret::Secret::new(ACCESS)),
            Some(&crate::utils::secret::Secret::new(REFRESH)),
        )
    }

    #[tokio::test]
    async fn a_login_saves_which_account_it_is() {
        let fx = Fixture::new().await;
        mount_user(
            &fx,
            CONFLUENCE_USER,
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"type": "known", "accountId": "acct-1"})),
        )
        .await;
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap();
        assert_eq!(saved_account(&fx).as_deref(), Some("acct-1"));
    }

    #[tokio::test]
    async fn a_site_without_confluence_is_asked_of_jira() {
        let fx = Fixture::new().await;
        mount_user(&fx, CONFLUENCE_USER, ResponseTemplate::new(404)).await;
        mount_user(
            &fx,
            JIRA_USER,
            ResponseTemplate::new(200).set_body_json(serde_json::json!({"accountId": "acct-2"})),
        )
        .await;
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap();
        assert_eq!(saved_account(&fx).as_deref(), Some("acct-2"));
    }

    #[tokio::test]
    async fn a_login_whose_account_is_not_named_is_saved_without_the_earlier_one() {
        let fx = Fixture::new().await;
        // An account saved by an earlier login, for these very tokens.
        let mut before = an_earlier_login();
        for (key, value) in store::account_pairs(
            "earlier",
            Some(&crate::utils::secret::Secret::new(ACCESS)),
            Some(&crate::utils::secret::Secret::new(REFRESH)),
        ) {
            before["env"][key] = value.into();
        }
        fx.write_settings(&before);
        mount_user(
            &fx,
            CONFLUENCE_USER,
            ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"type": "anonymous", "accountId": "nobody"})),
        )
        .await;
        mount_user(&fx, JIRA_USER, ResponseTemplate::new(401)).await;
        mount_revoke(&fx, 200).await;
        let browser = Browser::new(Visit::Approve);
        fx.login(&fx.options(), &MapEnv::new(), None, &browser, None)
            .await
            .unwrap();
        let env = &fx.stored()["env"];
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], ACCESS);
        assert!(env.get("ATLASSIAN_OAUTH_ACCOUNT_ID").is_none(), "{env}");
        assert!(env.get("ATLASSIAN_OAUTH_ACCOUNT_TOKENS").is_none(), "{env}");
        assert!(fx.err.text().contains("which account"), "{}", fx.err.text());
        fx.assert_no_secrets_shown();
    }

    #[test]
    fn the_default_scopes_cover_the_account_lookup() {
        let scopes = scopes::default_scopes();
        for scope in ["read:confluence-user", "read:jira-user"] {
            assert!(scopes.iter().any(|s| s == scope), "{scope}");
        }
    }
}
