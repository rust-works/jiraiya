//! CLI commands for Atlassian credential management.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::auth::{self, AtlassianAuth, AtlassianCredentials, AuthMode};
use crate::atlassian::client::{AtlassianClient, AuthService};
use crate::atlassian::oauth::session::refresh_lock_wait;
use crate::atlassian::oauth::token::{AppCredentials, AuthServer};
use crate::atlassian::oauth::{self, store as oauth_store, Endpoints, OAuthCredentials};
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret::Secret;
use crate::utils::secret_env::secret_vars_set;
use crate::utils::settings::{active_profile_from, profile_suffix, Settings};
use crate::utils::terminal::{self, safe_print, safe_println, safe_writeln};

#[cfg(any(unix, windows))]
mod hidden_input;

/// Manages Atlassian credentials.
#[derive(Parser)]
pub struct AuthCommand {
    /// The auth subcommand to execute.
    #[command(subcommand)]
    pub command: AuthSubcommands,
}

/// Auth subcommands.
#[derive(Subcommand)]
pub enum AuthSubcommands {
    /// Configures Atlassian credentials interactively.
    Login(LoginCommand),
    /// Removes Atlassian credentials from settings.json, revoking an OAuth login.
    Logout(LogoutCommand),
    /// Shows the current authentication status (mirrors the `atlassian_auth_status` MCP tool).
    ///
    /// Also lists the names of the profiles configured in settings.json, marking
    /// the one that `--profile` or `JIRAIYA_PROFILE` selects. The list is shown
    /// when the credentials are missing or refused too.
    Status(StatusCommand),
}

impl AuthCommand {
    /// Executes the auth command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            AuthSubcommands::Login(cmd) => cmd.execute().await,
            AuthSubcommands::Logout(cmd) => cmd.run().await,
            AuthSubcommands::Status(cmd) => cmd.execute().await,
        }
    }
}

/// Configures Atlassian credentials.
#[derive(Parser)]
pub struct LoginCommand {
    /// Authentication: basic for Cloud, bearer for Server/Data Center PATs.
    #[arg(long, value_enum, default_value = "basic")]
    pub auth_mode: AuthMode,
}

impl LoginCommand {
    /// Prompts the user for credentials and saves them, revoking an OAuth
    /// login they replace.
    // patchcov: coverage ignore reason="process-bound: reads stdin and the real settings and environment, and contacts Atlassian; save_login_to is the tested seam"
    pub async fn execute(self) -> Result<()> {
        println!("Configure Atlassian credentials\n");
        let instance_url = prompt("Instance URL (e.g., https://myorg.atlassian.net): ")?;
        let path = Settings::get_settings_path()?;
        let profile = active_profile_from(&SystemEnv);
        // Refuse a bad URL before asking for the token.
        let instance_url =
            auth::check_instance_url_to_save(&path, profile.as_deref(), &instance_url)?;
        let credentials = match self.auth_mode {
            AuthMode::Basic => AtlassianAuth::Basic {
                email: prompt("Email: ")?,
                api_token: prompt_secret("API token: ")?.into(),
            },
            AuthMode::Bearer => AtlassianAuth::Bearer {
                token: prompt_secret("Personal Access Token: ")?.into(),
            },
            AuthMode::OAuth => anyhow::bail!("an OAuth login is made with `jiraiya login`"),
        };
        check_login_sources_for(
            &path,
            profile.as_deref(),
            &credentials,
            auth::profile_selected(),
            &SystemEnv,
        )?;
        save_login_to(
            &path,
            profile.as_deref(),
            &instance_url,
            credentials,
            &SystemEnv,
            &Endpoints::default(),
            &mut io::stderr(),
        )
        .await
    } // patchcov: coverage end
}

/// [`check_login_sources`] for a login whose profile `--profile` selected
/// (`profile_flag`) or not. Under `--profile` the process environment is not
/// read for credentials (rust-works/jiraiya#405), so an exported token
/// shadows nothing the login saves and is not refused.
fn check_login_sources_for(
    path: &std::path::Path,
    profile: Option<&str>,
    auth: &AtlassianAuth,
    profile_flag: bool,
    raw: &impl crate::utils::env::EnvSource,
) -> Result<()> {
    if profile_flag {
        check_login_sources(path, profile, auth, &crate::utils::settings::NoProcessEnv)
    } else {
        check_login_sources(path, profile, auth, raw)
    }
}

/// Refuses process sources that would shadow or conflict with the saved mode.
fn check_login_sources(
    path: &std::path::Path,
    profile: Option<&str>,
    auth: &AtlassianAuth,
    raw: &impl crate::utils::env::EnvSource,
) -> Result<()> {
    // A token of another kind in the process environment would conflict with
    // the one saved, so each kind is named, the OAuth login's included.
    let oauth_tokens = [
        crate::atlassian::oauth::ACCESS_TOKEN_VAR,
        crate::atlassian::oauth::REFRESH_TOKEN_VAR,
    ];
    let (selected, opposite) = match auth {
        AtlassianAuth::Basic { .. } => (auth::ATLASSIAN_API_TOKEN, auth::ATLASSIAN_PAT),
        AtlassianAuth::Bearer { .. } => (auth::ATLASSIAN_PAT, auth::ATLASSIAN_API_TOKEN),
        AtlassianAuth::OAuth(_) => anyhow::bail!("an OAuth login is made with `jiraiya login`"),
    };
    Settings::ensure_secrets_replaceable(path, profile, &[selected], raw)?;
    for key in [selected, opposite].into_iter().chain(oauth_tokens) {
        if crate::utils::secret_env::secret_var_is_set(raw, key) {
            anyhow::bail!(
                "{key} has a process environment source; unset it before saving credentials"
            );
        }
    }
    Ok(())
}

/// Validates and saves credentials through the same path used by interactive
/// login. An OAuth login they replaced is then revoked, and how that went goes
/// to `err`; the OAuth app's credentials are read through `raw`.
async fn save_login_to(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    instance_url: &str,
    auth: AtlassianAuth,
    raw: &(dyn EnvSource + Sync),
    endpoints: &Endpoints,
    err: &mut (dyn Write + Send),
) -> Result<()> {
    let credentials = AtlassianCredentials {
        instance_url: auth::check_instance_url_to_save(settings_path, profile, instance_url)?,
        auth,
    };
    // Before anything is printed to standard output: if that fails, a later
    // login cannot do this, the replaced tokens being gone.
    if let Some(before) = auth::save_credentials_to(settings_path, profile, &credentials)? {
        revoke_replaced_login(
            Replacement::OtherCredential,
            &before,
            profile,
            || app_credentials_in(&before, profile, raw),
            endpoints,
            REVOKE_TIMEOUT,
            err,
        )
        .await?;
    }
    safe_println!(
        "\nCredentials saved to ~/.jiraiya/settings.json{}",
        profile_suffix(profile)
    );
    safe_println!("  Instance: {}", credentials.instance_url);
    safe_println!("  Authentication: {:?}", credentials.auth.mode());
    if let AtlassianAuth::Basic { email, .. } = &credentials.auth {
        safe_println!("  Email: {email}");
    }
    println!("\nRun `jiraiya auth status` to verify.");
    Ok(())
}

/// Removes Atlassian credentials, and revokes an OAuth login at Atlassian.
#[derive(Parser)]
pub struct LogoutCommand;

impl LogoutCommand {
    /// Signs out: revokes an OAuth login at Atlassian, as far as that works,
    /// then removes the credentials from settings.json, under its lock
    /// throughout.
    // patchcov: coverage ignore reason="process-bound: reads the real settings and environment and contacts Atlassian; logout, revoke_login and run_logout are the tested seams"
    pub async fn run(self) -> Result<()> {
        let path = Settings::get_settings_path()?;
        let profile = active_profile_from(&SystemEnv);
        logout(
            &path,
            profile.as_deref(),
            &SystemEnv,
            &Endpoints::default(),
            &mut io::stderr(),
        )
        .await
    } // patchcov: coverage end

    /// Removes Atlassian credential keys from settings.json — from the active
    /// profile's `env` map when a profile is selected (issue #1116).
    pub fn execute(self) -> Result<()> {
        run_logout(
            &Settings::get_settings_path()?,
            active_profile_from(&SystemEnv).as_deref(),
        )
    }
}

/// [`LogoutCommand::run`] over an explicit settings file, environment and
/// servers.
///
/// The settings lock is held from reading the tokens until they are removed,
/// so that a refresh beside the logout cannot rotate them in between: the
/// token revoked is the one removed. The hold is bounded: the revocation
/// request is given up after [`REVOKE_TIMEOUT`], and a secret command that
/// supplies the app's client secret has its own limit.
async fn logout(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    raw: &(dyn EnvSource + Sync),
    endpoints: &Endpoints,
    err: &mut (dyn Write + Send),
) -> Result<()> {
    // With no file there is nothing to lock, and no directory to make.
    if !settings_path.exists() && !settings_path.is_symlink() {
        return run_logout(settings_path, profile);
    }
    let path = settings_path.to_path_buf();
    let wait = refresh_lock_wait();
    let lock = tokio::task::spawn_blocking(move || Settings::lock_for(&path, wait))
        .await
        .context("waiting for the settings.json lock was interrupted")??;
    revoke_login(settings_path, profile, raw, endpoints, REVOKE_TIMEOUT, err).await;
    report_logout(
        auth::remove_credentials_locked(&lock, settings_path, profile)?,
        profile,
    );
    Ok(())
}

/// The longest a logout or a login waits for the revocation request, retries
/// included. A logout holds the settings lock meanwhile.
pub(super) const REVOKE_TIMEOUT: Duration = Duration::from_secs(30);

/// Asks Atlassian to revoke the OAuth login the profile holds in
/// `settings.json`, and says how it went. Never fails: the credentials are
/// removed either way.
///
/// The refresh token is the one revoked (the access token only lives an
/// hour). Atlassian's 3LO guide does not describe revocation by an app, so a
/// refusal only means the login has to be removed in the account's app
/// settings. The same is said when a token the logout removes cannot be read
/// here: from a file that does not load, or through a `_FILE`, `_COMMAND` or
/// `_ENV` form.
async fn revoke_login(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    raw: &(dyn EnvSource + Sync),
    endpoints: &Endpoints,
    timeout: Duration,
    err: &mut (dyn Write + Send),
) {
    let settings = match Settings::load_from_path(settings_path) {
        Ok(settings) => settings,
        Err(error) => {
            // The removal reads the file as plain JSON, so it may well work.
            let removes_a_token = std::fs::read_to_string(settings_path)
                .is_ok_and(|text| oauth_store::sets_a_token_untyped(&text, profile));
            if removes_a_token {
                report_revocation(Err(format!("{error:#}")), err);
            }
            return;
        }
    };
    let token = match revocable_token(&settings, profile, raw) {
        Ok(Some(token)) => token,
        Ok(None) => return,
        Err(reason) => {
            report_revocation(Err(reason), err);
            return;
        }
    };
    let app = app_credentials_in(&settings, profile, raw);
    report_revocation(
        request_revocation(app, &token, endpoints, timeout).await,
        err,
    );
}

/// The OAuth app `profile` is configured with: its own `env` map under a
/// profile, else the process environment over the base map.
fn app_credentials_in(
    settings: &Settings,
    profile: Option<&str>,
    raw: &(dyn EnvSource + Sync),
) -> Result<AppCredentials> {
    match profile {
        Some(name) => oauth_store::app_credentials(&settings.profile_env_source_with(&raw, name)),
        None => oauth_store::app_credentials(&settings.env_source_with(&raw)),
    }
}

/// Asks Atlassian to revoke `token`, giving up after `timeout`. The error says
/// why it was not done.
async fn request_revocation(
    app: Result<AppCredentials>,
    token: &Secret,
    endpoints: &Endpoints,
    timeout: Duration,
) -> std::result::Result<(), String> {
    let app = app.map_err(|error| format!("{error:#}"))?;
    let server = AuthServer::new(endpoints.clone()).map_err(|error| format!("{error:#}"))?;
    match tokio::time::timeout(timeout, server.revoke(&app, token)).await {
        Ok(answer) => answer.map_err(|error| error.to_string()),
        Err(_) => Err(format!(
            "no answer to the revocation within {} seconds",
            timeout.as_secs()
        )),
    }
}

/// The token a logout revokes: the refresh token, or the access token of a
/// login that has no refresh token. `Ok(None)` when there is no OAuth login.
///
/// The error says why there is a login whose revocation cannot be attempted:
/// the refresh token (or, with none, the access token) is somewhere the logout
/// does not read. Revoking the access token alone while a refresh token exists
/// would leave the login usable.
fn revocable_token(
    settings: &Settings,
    profile: Option<&str>,
    raw: &(dyn EnvSource + Sync),
) -> std::result::Result<Option<Secret>, String> {
    let tokens = oauth_store::stored_tokens(settings, profile);
    if let Some(refresh) = tokens.refresh {
        return Ok(Some(refresh));
    }
    let outside = |forms: &[String]| {
        format!(
            "{} names a token kept outside settings.json, which logout does not read",
            forms.join(", ")
        )
    };
    let forms = oauth_store::indirect_forms(settings, profile, true);
    if !forms.is_empty() {
        return Err(outside(&forms));
    }
    let access_forms = oauth_store::indirect_forms(settings, profile, false);
    if tokens.access.is_none() && access_forms.is_empty() {
        return Ok(None);
    }
    // A profile does not read the process environment.
    if profile.is_none() {
        let exported = secret_vars_set(&raw, oauth::REFRESH_TOKEN_VAR);
        if !exported.is_empty() {
            return Err(format!(
                "the refresh token is {} in the process environment, which logout does not read",
                exported.join(", ")
            ));
        }
    }
    match tokens.access {
        Some(access) => Ok(Some(access)),
        None => Err(outside(&access_forms)),
    }
}

/// Says how a revocation went.
fn report_revocation(revoked: std::result::Result<(), String>, err: &mut (dyn Write + Send)) {
    let _ = match revoked {
        Ok(()) => safe_writeln!(err, "Revoked the OAuth login at Atlassian."),
        Err(reason) => safe_writeln!(
            err,
            "Could not revoke the OAuth login at Atlassian ({}); it is removed from \
             settings.json, and its tokens stay good until they expire. To revoke it now, remove \
             the app's access at https://id.atlassian.com/manage-profile/apps",
            terminal::line(&reason)
        ),
    };
}

/// What was saved over an OAuth login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Replacement {
    /// Another OAuth login, by `jiraiya login`.
    OAuthLogin,
    /// An API token or a PAT, by `auth login`.
    OtherCredential,
}

/// Revokes the OAuth login that has just been saved over, as far as that
/// works, and says how it went. Before asking, it says that it is about to:
/// the old token is out of `settings.json` by now, so an interrupted wait
/// would otherwise leave it valid with nothing said. `before` is
/// `settings.json` as it was, and
/// `app` gives the OAuth app's credentials, asked only when there is a token to
/// revoke. A revocation that is not done never fails the login, which is saved
/// by now.
///
/// Only a refresh token read from `settings.json` is revoked. Against a real
/// app, that ended the one login it belonged to and left another of the same
/// account and app, the new one here, working (rust-works/jiraiya#613). What
/// revoking an access token reaches is not known, so a login with no refresh
/// token is left to expire.
pub(super) async fn revoke_replaced_login(
    replacement: Replacement,
    before: &Settings,
    profile: Option<&str>,
    app: impl FnOnce() -> Result<AppCredentials> + Send,
    endpoints: &Endpoints,
    timeout: Duration,
    err: &mut (dyn Write + Send),
) -> io::Result<()> {
    let reason = if let Some(refresh) = oauth_store::stored_tokens(before, profile).refresh {
        // A standard error that takes nothing does not stop the revocation.
        let _ = report_revoking(replacement, timeout, err);
        match request_revocation(app(), &refresh, endpoints, timeout).await {
            Ok(()) => return safe_writeln!(err, "Revoked the OAuth login that was replaced."),
            Err(reason) => reason,
        }
    } else {
        let forms = oauth_store::indirect_forms(before, profile, true);
        if forms.is_empty() {
            "settings.json held no refresh token for it".to_string()
        } else {
            format!(
                "{} names a token kept outside settings.json, which login does not read",
                forms.join(", ")
            )
        }
    };
    report_replaced_login(replacement, &reason, err)
}

/// Says that the replaced login is about to be revoked, and what to do if the
/// wait is interrupted.
fn report_revoking(
    replacement: Replacement,
    timeout: Duration,
    err: &mut dyn Write,
) -> io::Result<()> {
    let reach = match replacement {
        Replacement::OAuthLogin => ", the new one too if it is one of them",
        Replacement::OtherCredential => "",
    };
    safe_writeln!(
        err,
        "The new credentials are saved. Revoking the OAuth login that was replaced (waiting up \
         to {} seconds for Atlassian). If you interrupt this, that login may still work: to end \
         it, remove the app's access at https://id.atlassian.com/manage-profile/apps, which ends \
         every login that account made with that app{reach}.",
        timeout.as_secs()
    )
}

/// Says that the OAuth login just replaced in `settings.json` could not be
/// revoked, and why, so may still be good at Atlassian, and how the user can
/// end it. jiraiya cannot tell whether it is: the user may have removed the
/// app's access already, as the note itself advises, and the dead tokens are
/// then what is replaced.
///
/// The remedy reaches further than the revocation would have: Atlassian keeps
/// one grant per app and account, so removing the app's access ends every login
/// made with it, which the note says.
fn report_replaced_login(
    replacement: Replacement,
    reason: &str,
    err: &mut dyn Write,
) -> io::Result<()> {
    let consequence = match replacement {
        Replacement::OAuthLogin => "if the new login is one of them, run `jiraiya login` again",
        Replacement::OtherCredential => "the credentials just saved do not depend on it",
    };
    safe_writeln!(
        err,
        "Note: jiraiya could not revoke the OAuth login that was replaced ({}). Unless you have \
         removed the app's access since that login was made, a copy of its tokens (in an old \
         backup, say) may still work, and a refresh token is renewed each time it is used. To end \
         them, remove the app's access at https://id.atlassian.com/manage-profile/apps, signed in \
         to that login's account. This ends every login that account made with that app, in other \
         profiles and on other machines too; {consequence}.",
        terminal::line(reason)
    )
}

/// Removes Atlassian credential keys from an explicit settings-file path and
/// profile so tests inject both instead of mutating `HOME` /
/// `JIRAIYA_PROFILE` (issue #1030).
fn run_logout(settings_path: &std::path::Path, profile: Option<&str>) -> Result<()> {
    report_logout(
        auth::remove_credentials_at(settings_path, profile)?,
        profile,
    );
    Ok(())
}

/// Says whether there were credentials to remove.
fn report_logout(removed: bool, profile: Option<&str>) {
    if removed {
        safe_println!(
            "Atlassian credentials removed from ~/.jiraiya/settings.json{}",
            profile_suffix(profile)
        );
    } else {
        println!("No Atlassian credentials were configured.");
    }
}

/// Shows the current authentication status.
#[derive(Parser)]
pub struct StatusCommand {
    /// `--instance` override for the tenant being checked.
    #[command(flatten)]
    pub instance: super::InstanceArg,
    /// Service whose current-user endpoint verifies the credentials.
    #[arg(long, value_enum, default_value = "jira")]
    pub service: AuthService,
}

impl StatusCommand {
    /// Verifies the credentials and lists the configured profiles, whether or
    /// not the verification succeeds.
    pub async fn execute(self) -> Result<()> {
        self.instance.apply();
        let mut printed = false;
        let verified = self.verify(&mut printed).await;
        // A file that does not load has been warned about and lists nothing.
        list_profiles_after(
            verified,
            &Settings::load_or_warn_default(),
            active_profile_from(&SystemEnv).as_deref(),
            printed,
            &mut io::stdout().lock(),
        )
    }

    /// Verifies credentials by calling the current-user endpoint, setting
    /// `printed` once something is on standard output.
    async fn verify(&self, printed: &mut bool) -> Result<()> {
        let credentials = auth::load_credentials()?;
        let client = AtlassianClient::from_credentials(&credentials)?;
        safe_println!("Authentication: {:?}", credentials.auth.mode());
        *printed = true;
        if let AtlassianAuth::OAuth(login) = &credentials.auth {
            describe_oauth(login, &credentials.instance_url, &mut io::stdout().lock())?;
        }
        run_auth_status(&client, &credentials.instance_url, self.service).await
    }
}

/// Lists the profiles after a verification that ended with `verified`, whose
/// error wins over one writing the list. A reader that has gone away by then,
/// as `grep -q` does on its match, does not fail a successful verification.
fn list_profiles_after(
    verified: Result<()>,
    settings: &Settings,
    selected: Option<&str>,
    separate: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let listed = describe_profiles(settings, selected, separate, out);
    verified?;
    match listed {
        Err(e)
            if e.downcast_ref::<io::Error>()
                .is_some_and(|e| e.kind() == io::ErrorKind::BrokenPipe) =>
        {
            Ok(())
        }
        other => other,
    }
}

/// The names of the profiles in `settings`, marking the `selected` one, and
/// how to select one, after a blank line when `separate`; nothing when there
/// are none. Never a value from a profile's `env` map.
fn describe_profiles(
    settings: &Settings,
    selected: Option<&str>,
    separate: bool,
    out: &mut dyn Write,
) -> Result<()> {
    let names = settings.profile_names();
    if names.is_empty() {
        return Ok(());
    }
    if separate {
        writeln!(out)?;
    }
    safe_writeln!(
        out,
        "Profiles in settings.json (select one with --profile <NAME> or JIRAIYA_PROFILE):"
    )?;
    for name in names {
        let mark = if selected == Some(name) {
            " (selected)"
        } else {
            ""
        };
        safe_writeln!(out, "  {}{mark}", terminal::line(name))?;
    }
    Ok(())
}

/// What an OAuth login is: its site, scopes and expiry, and whether it can be
/// refreshed. Never a token.
fn describe_oauth(login: &OAuthCredentials, instance_url: &str, out: &mut dyn Write) -> Result<()> {
    safe_writeln!(out, "Site: {instance_url} (cloud ID {})", login.cloud_id)?;
    if login.scopes.is_empty() {
        safe_writeln!(out, "Scopes: not recorded")?;
    } else {
        safe_writeln!(out, "Scopes: {}", login.scopes.join(" "))?;
    }
    match login.expires_at {
        Some(at) => {
            let left = at - oauth::now_unix();
            let when = oauth::format_expiry(at);
            if left > 0 {
                safe_writeln!(
                    out,
                    "Access token expires: {when} (in {} minutes)",
                    left / 60
                )?;
            } else {
                safe_writeln!(out, "Access token expired: {when}")?;
            }
        }
        None => safe_writeln!(out, "Access token expires: unknown")?,
    }
    let refresh = match (&login.home.read_only, &login.refresh_token) {
        (_, None) => "none: run `jiraiya login` when the access token expires".to_string(),
        (Some(reason), Some(_)) => format!("not refreshed here, it is read-only ({reason})"),
        (None, Some(_)) => "refreshed automatically".to_string(),
    };
    safe_writeln!(out, "Refresh token: {refresh}")?;
    Ok(())
}

/// Verifies authentication and displays the current user.
async fn run_auth_status(
    client: &AtlassianClient,
    instance_url: &str,
    service: AuthService,
) -> Result<()> {
    safe_println!("Checking authentication to {instance_url}...");

    let user = client.auth_identity(service).await?;

    safe_println!("Authenticated as: {}", terminal::line(&user.display_name));
    for (label, value) in [
        ("Email", user.email_address),
        ("Account ID", user.account_id),
        ("Username", user.username),
        ("User key", user.key),
    ] {
        if let Some(value) = value {
            safe_println!("{label}: {}", terminal::line(&value));
        }
    }
    safe_println!("Instance: {instance_url}");

    Ok(())
}

/// Prompts the user for input on a single line.
fn prompt(message: &str) -> Result<String> {
    Ok(prompt_line(message)?.trim().to_string())
}

/// Prompts for a line, preserving credential bytes except its line terminator.
fn prompt_line(message: &str) -> Result<String> {
    safe_print!("{message}");
    io::stdout().flush().context("Failed to flush stdout")?;

    read_prompt_input(&mut io::stdin().lock())
}

/// Prompts for a secret, preserving its bytes except its line terminator, and
/// does not show it as it is typed when standard input is a terminal.
fn prompt_secret(message: &str) -> Result<String> {
    safe_print!("{message}");
    io::stdout().flush().context("Failed to flush stdout")?;

    #[cfg(any(unix, windows))]
    let _hidden = hidden_input::hide_stdin();
    read_prompt_input(&mut io::stdin().lock())
}

/// Reads one input line; the injected reader allows the secret boundary to be tested.
fn read_prompt_input(reader: &mut impl io::BufRead) -> Result<String> {
    let mut input = String::new();
    reader
        .read_line(&mut input)
        .context("Failed to read user input")?;
    if input.ends_with('\n') {
        input.pop();
        if input.ends_with('\r') {
            input.pop();
        }
    }
    Ok(input)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn auth_command_login_dispatch() {
        let cmd = AuthCommand {
            command: AuthSubcommands::Login(LoginCommand {
                auth_mode: AuthMode::Basic,
            }),
        };
        assert!(matches!(cmd.command, AuthSubcommands::Login(_)));
    }

    #[test]
    fn auth_command_logout_dispatch() {
        let cmd = AuthCommand {
            command: AuthSubcommands::Logout(LogoutCommand),
        };
        assert!(matches!(cmd.command, AuthSubcommands::Logout(_)));
    }

    #[test]
    fn auth_command_status_dispatch() {
        let cmd = AuthCommand {
            command: AuthSubcommands::Status(StatusCommand {
                instance: crate::cli::atlassian::InstanceArg::default(),
                service: AuthService::Jira,
            }),
        };
        assert!(matches!(cmd.command, AuthSubcommands::Status(_)));
    }

    fn basic_auth(email: &str, token: &str) -> AtlassianAuth {
        AtlassianAuth::Basic {
            email: email.to_string(),
            api_token: token.into(),
        }
    }

    #[test]
    fn secret_prompt_preserves_bytes_and_only_removes_line_terminator() {
        for (input, expected) in [
            (" token \n", " token "),
            (" token \r\n", " token "),
            ("token\r", "token\r"),
            ("token", "token"),
        ] {
            assert_eq!(
                read_prompt_input(&mut io::Cursor::new(input)).unwrap(),
                expected
            );
        }
    }

    // ── run_login ──────────────────────────────────────────────────

    /// [`save_login_to`] with an empty process environment and no server to
    /// reach, for the saves that revoke nothing.
    async fn save_offline(
        path: &std::path::Path,
        profile: Option<&str>,
        instance_url: &str,
        auth: AtlassianAuth,
        err: &mut (dyn Write + Send),
    ) -> Result<()> {
        let nowhere = Endpoints {
            auth_base: "http://127.0.0.1:9".to_string(),
            api_base: "http://127.0.0.1:9".to_string(),
        };
        let env = crate::test_support::env::MapEnv::new();
        save_login_to(path, profile, instance_url, auth, &env, &nowhere, err).await
    }

    fn temp_settings() -> (tempfile::TempDir, std::path::PathBuf) {
        std::fs::create_dir_all("tmp").ok();
        let dir = tempfile::TempDir::new_in("tmp").unwrap();
        let path = dir.path().join(".jiraiya").join("settings.json");
        (dir, path)
    }

    #[tokio::test]
    async fn run_login_rejects_empty_instance_url() {
        let (_dir, path) = temp_settings();
        let err = save_offline(
            &path,
            None,
            "",
            basic_auth("me@test.com", "tok"),
            &mut io::sink(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Instance URL"));
    }

    #[tokio::test]
    async fn run_login_rejects_an_invalid_instance_url_before_saving() {
        let (_dir, path) = temp_settings();
        for (url, expected) in [
            (
                "example.atlassian.net",
                "use `https://example.atlassian.net`",
            ),
            (
                "https://example.atlassian.net/jira/software/projects/PROJ/boards/1",
                "Atlassian Cloud sites have none",
            ),
            ("http://example.atlassian.net", "unencrypted"),
        ] {
            let err = save_offline(
                &path,
                None,
                url,
                basic_auth("me@test.com", "tok"),
                &mut io::sink(),
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains(expected), "{url}: {err}");
        }
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn run_login_saves_the_trimmed_instance_url() {
        let (_dir, path) = temp_settings();
        save_offline(
            &path,
            None,
            "https://org.atlassian.net/",
            basic_auth("me@test.com", "tok"),
            &mut io::sink(),
        )
        .await
        .unwrap();
        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            val["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://org.atlassian.net"
        );
    }

    #[tokio::test]
    async fn run_login_rejects_empty_email() {
        let (_dir, path) = temp_settings();
        let err = save_offline(
            &path,
            None,
            "https://org.atlassian.net",
            basic_auth("", "tok"),
            &mut io::sink(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("ATLASSIAN_EMAIL"));
    }

    #[tokio::test]
    async fn run_login_rejects_empty_api_token() {
        let (_dir, path) = temp_settings();
        let err = save_offline(
            &path,
            None,
            "https://org.atlassian.net",
            basic_auth("me@test.com", ""),
            &mut io::sink(),
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("token"));
    }

    #[tokio::test]
    async fn run_login_to_persists_credentials() {
        let (_dir, settings_path) = temp_settings();

        save_offline(
            &settings_path,
            None,
            "https://org.atlassian.net",
            basic_auth("me@test.com", "tok-1"),
            &mut io::sink(),
        )
        .await
        .unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            val["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://org.atlassian.net"
        );
        assert_eq!(val["env"]["ATLASSIAN_EMAIL"], "me@test.com");
        assert_eq!(val["env"]["ATLASSIAN_API_TOKEN"], "tok-1");
    }

    #[tokio::test]
    async fn run_login_to_with_profile_persists_under_profile() {
        let (_dir, settings_path) = temp_settings();

        save_offline(
            &settings_path,
            Some("work"),
            "https://work.atlassian.net",
            basic_auth("me@work.com", "tok-w"),
            &mut io::sink(),
        )
        .await
        .unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            val["profiles"]["work"]["env"]["ATLASSIAN_EMAIL"],
            "me@work.com"
        );
        assert!(val["env"].get("ATLASSIAN_EMAIL").is_none());
    }

    /// What `auth login` notes about an OAuth login when it saves over
    /// `settings` in the `env` map `profile` selects.
    async fn note_of_saving_over(settings: &str, profile: Option<&str>) -> String {
        let (dir, path) = temp_settings();
        std::fs::create_dir_all(dir.path().join(".jiraiya")).unwrap();
        std::fs::write(&path, settings).unwrap();
        let mut err = Vec::new();
        save_offline(
            &path,
            profile,
            "https://org.atlassian.net",
            basic_auth("me@test.com", "new-api-token"),
            &mut err,
        )
        .await
        .unwrap();
        String::from_utf8(err).unwrap()
    }

    #[tokio::test]
    async fn run_login_over_an_oauth_login_it_cannot_revoke_says_so() {
        for (settings, profile, reason) in [
            (
                r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "old-access",
                            "ATLASSIAN_OAUTH_REFRESH_TOKEN": "old-refresh",
                            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1"}}"#,
                None,
                "JIRAIYA_OAUTH_CLIENT_ID and JIRAIYA_OAUTH_CLIENT_SECRET are not set",
            ),
            (
                r#"{"profiles": {"work": {"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "old-access"}}}}"#,
                Some("work"),
                "settings.json held no refresh token for it",
            ),
            (
                r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE": "/does/not/exist"}}"#,
                None,
                "ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE names a token kept outside settings.json",
            ),
        ] {
            let note = note_of_saving_over(settings, profile).await;
            for expected in [
                "jiraiya could not revoke the OAuth login that was replaced",
                reason,
                "Unless you have removed the app's access since that login was made",
                "https://id.atlassian.com/manage-profile/apps",
                "every login that account made with that app",
                "the credentials just saved do not depend on it",
            ] {
                assert!(note.contains(expected), "{settings}: {note}");
            }
            assert!(!note.contains("jiraiya login"), "{note}");
            assert!(!note.contains("old-"), "{note}");
        }
    }

    #[tokio::test]
    async fn run_login_says_nothing_of_revocation_without_an_oauth_login_to_replace() {
        for (settings, profile) in [
            ("{}", None),
            (r#"{"env": {"ATLASSIAN_API_TOKEN": "old"}}"#, None),
            (
                r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN": "",
                            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1"}}"#,
                None,
            ),
            // The login of another map stays where it is.
            (
                r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN": "base"},
                    "profiles": {"work": {"env": {}}}}"#,
                Some("work"),
            ),
        ] {
            let note = note_of_saving_over(settings, profile).await;
            assert_eq!(note, "", "{settings}");
        }
    }

    // ── run_logout ─────────────────────────────────────────────────

    #[test]
    fn run_logout_removes_credentials_when_present() {
        use crate::atlassian::auth::{
            ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL,
        };
        let (dir, settings_path) = temp_settings();
        std::fs::create_dir_all(dir.path().join(".jiraiya")).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"env": {
                "ATLASSIAN_INSTANCE_URL": "https://org.atlassian.net",
                "ATLASSIAN_EMAIL": "me@test.com",
                "ATLASSIAN_API_TOKEN": "tok",
                "OTHER": "keep"
            }}"#,
        )
        .unwrap();

        run_logout(&settings_path, None).unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["env"].get(ATLASSIAN_INSTANCE_URL).is_none());
        assert!(val["env"].get(ATLASSIAN_EMAIL).is_none());
        assert!(val["env"].get(ATLASSIAN_API_TOKEN).is_none());
        assert_eq!(val["env"]["OTHER"], "keep");
    }

    #[test]
    fn run_logout_is_idempotent_when_no_credentials() {
        let (_dir, settings_path) = temp_settings();
        run_logout(&settings_path, None).unwrap();
    }

    #[test]
    fn run_logout_with_profile_removes_profile_credentials_and_keeps_base() {
        use crate::atlassian::auth::ATLASSIAN_EMAIL;
        let (dir, settings_path) = temp_settings();
        std::fs::create_dir_all(dir.path().join(".jiraiya")).unwrap();
        std::fs::write(
            &settings_path,
            r#"{
                "env": {"ATLASSIAN_EMAIL": "base@test.com"},
                "profiles": {"work": {"env": {"ATLASSIAN_EMAIL": "work@test.com"}}}
            }"#,
        )
        .unwrap();

        run_logout(&settings_path, Some("work")).unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["profiles"]["work"]["env"]
            .get(ATLASSIAN_EMAIL)
            .is_none());
        assert_eq!(val["env"]["ATLASSIAN_EMAIL"], "base@test.com");
    }

    /// Drives the `Logout` arm of `AuthCommand::execute` (the dispatch match),
    /// not just `LogoutCommand::execute` directly.
    #[tokio::test]
    async fn auth_command_execute_logout_arm() {
        use crate::atlassian::auth::ATLASSIAN_EMAIL;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let dir = guard.clear_credentials();
        let omni_dir = dir.path().join(".jiraiya");
        std::fs::create_dir_all(&omni_dir).unwrap();
        let settings_path = omni_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"env": {"ATLASSIAN_EMAIL": "me@test.com"}}"#,
        )
        .unwrap();

        AuthCommand {
            command: AuthSubcommands::Logout(LogoutCommand),
        }
        .execute()
        .await
        .unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["env"].get(ATLASSIAN_EMAIL).is_none());
    }

    /// `LogoutCommand::execute` resolves the settings path from `HOME` and the
    /// profile from `JIRAIYA_PROFILE`, so this one test redirects both under
    /// the shared [`crate::atlassian::auth::test_util::EnvGuard`]; every other
    /// logout test injects them into `run_logout` (issue #1030).
    #[test]
    fn logout_command_execute_resolves_default_settings_path() {
        use crate::atlassian::auth::ATLASSIAN_EMAIL;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let dir = guard.clear_credentials();
        let omni_dir = dir.path().join(".jiraiya");
        std::fs::create_dir_all(&omni_dir).unwrap();
        let settings_path = omni_dir.join("settings.json");
        std::fs::write(
            &settings_path,
            r#"{"env": {"ATLASSIAN_EMAIL": "me@test.com"}}"#,
        )
        .unwrap();

        LogoutCommand.execute().unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["env"].get(ATLASSIAN_EMAIL).is_none());
    }

    // ── describe_profiles ──────────────────────────────────────────

    fn described_profiles(json: &str, selected: Option<&str>) -> String {
        let settings: Settings = serde_json::from_str(json).unwrap();
        let mut out = Vec::new();
        describe_profiles(&settings, selected, false, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    }

    #[test]
    fn profiles_are_listed_by_name_with_the_selected_one_marked() {
        let json = r#"{"profiles": {
            "work": {"env": {"ATLASSIAN_API_TOKEN": "never-print",
                             "ATLASSIAN_PAT_COMMAND": "never-print"}},
            "oss": {}
        }}"#;
        let header = "Profiles in settings.json \
                      (select one with --profile <NAME> or JIRAIYA_PROFILE):\n";
        assert_eq!(
            described_profiles(json, Some("work")),
            format!("{header}  oss\n  work (selected)\n")
        );
        assert_eq!(
            described_profiles(json, None),
            format!("{header}  oss\n  work\n")
        );
    }

    #[test]
    fn no_profiles_print_nothing() {
        assert_eq!(described_profiles("{}", None), "");
    }

    #[test]
    fn a_profile_name_cannot_control_the_terminal_or_add_lines() {
        let out = described_profiles(r#"{"profiles": {"a\u001b[2J\n\u202eb": {}}}"#, None);
        assert!(out.ends_with(":\n  a[2J b\n"), "{out:?}");
    }

    /// Standard output that fails every write with the given kind of error.
    struct Failing(io::ErrorKind);

    impl Write for Failing {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(self.0.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn list_into_failing(verified: Result<()>, kind: io::ErrorKind) -> Result<()> {
        let settings: Settings = serde_json::from_str(r#"{"profiles": {"a": {}}}"#).unwrap();
        list_profiles_after(verified, &settings, None, true, &mut Failing(kind))
    }

    #[test]
    fn a_failed_verification_wins_over_a_failed_listing() {
        for kind in [io::ErrorKind::BrokenPipe, io::ErrorKind::StorageFull] {
            let err = list_into_failing(Err(anyhow::anyhow!("HTTP 401")), kind).unwrap_err();
            assert_eq!(err.to_string(), "HTTP 401");
        }
    }

    #[test]
    fn only_a_closed_pipe_is_ignored_after_a_successful_verification() {
        assert!(list_into_failing(Ok(()), io::ErrorKind::BrokenPipe).is_ok());
        assert!(list_into_failing(Ok(()), io::ErrorKind::StorageFull).is_err());
    }

    // ── run_auth_status ────────────────────────────────────────────

    fn mock_client(base_url: &str) -> AtlassianClient {
        AtlassianClient::new(base_url, "user@test.com", "token").unwrap()
    }

    #[tokio::test]
    async fn run_auth_status_success() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "abc123",
                    "displayName": "Alice",
                    "emailAddress": "alice@test.com"
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_auth_status(&client, &server.uri(), AuthService::Jira)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_auth_status_no_email() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "accountId": "abc123",
                    "displayName": "Alice"
                })),
            )
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        assert!(run_auth_status(&client, &server.uri(), AuthService::Jira)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn run_auth_status_api_error() {
        let server = wiremock::MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path("/rest/api/3/myself"))
            .respond_with(wiremock::ResponseTemplate::new(401).set_body_string("Unauthorized"))
            .mount(&server)
            .await;

        let client = mock_client(&server.uri());
        let err = run_auth_status(&client, &server.uri(), AuthService::Jira)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("401"));
    }
    #[test]
    fn auth_flags_parse_defaults_and_explicit_modes() {
        let cmd = AuthCommand::try_parse_from(["auth", "login"]).unwrap();
        assert!(matches!(
            cmd.command,
            AuthSubcommands::Login(LoginCommand {
                auth_mode: AuthMode::Basic
            })
        ));
        let cmd = AuthCommand::try_parse_from(["auth", "login", "--auth-mode", "bearer"]).unwrap();
        assert!(matches!(
            cmd.command,
            AuthSubcommands::Login(LoginCommand {
                auth_mode: AuthMode::Bearer
            })
        ));
        let cmd =
            AuthCommand::try_parse_from(["auth", "status", "--service", "confluence"]).unwrap();
        assert!(matches!(
            cmd.command,
            AuthSubcommands::Status(StatusCommand {
                service: AuthService::Confluence,
                ..
            })
        ));
        assert!(AuthCommand::try_parse_from(["auth", "login", "--auth-mode", "oauth"]).is_err());
    }

    #[tokio::test]
    async fn bearer_login_persists_without_email_and_rejects_blank() {
        let (_dir, path) = temp_settings();
        save_offline(
            &path,
            None,
            "https://self.example",
            AtlassianAuth::Bearer {
                token: "pat".into(),
            },
            &mut io::sink(),
        )
        .await
        .unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["env"][auth::ATLASSIAN_PAT], "pat");
        assert!(saved["env"].get(auth::ATLASSIAN_EMAIL).is_none());
        assert!(save_offline(
            &path,
            None,
            "https://self.example",
            AtlassianAuth::Bearer { token: " ".into() },
            &mut io::sink()
        )
        .await
        .is_err());
    }

    #[test]
    fn login_refuses_process_sources_and_selected_helper() {
        use crate::test_support::env::MapEnv;
        let (_dir, path) = temp_settings();
        let credentials = AtlassianAuth::Bearer {
            token: "pat".into(),
        };
        for key in [
            auth::ATLASSIAN_PAT,
            "ATLASSIAN_PAT_FILE",
            "ATLASSIAN_PAT_COMMAND",
            "ATLASSIAN_PAT_ENV",
            auth::ATLASSIAN_API_TOKEN,
            "ATLASSIAN_API_TOKEN_FILE",
            "ATLASSIAN_API_TOKEN_COMMAND",
            "ATLASSIAN_API_TOKEN_ENV",
        ] {
            assert!(check_login_sources(
                &path,
                None,
                &credentials,
                &MapEnv::new().with(key, "source")
            )
            .is_err());
            assert!(!path.exists());
        }
        assert!(check_login_sources(&path, None, &credentials, &MapEnv::new()).is_ok());
    }

    /// rust-works/jiraiya#405: `--profile` ignores an exported token, so its
    /// login is not refused for one; `JIRAIYA_PROFILE` alone still is. The
    /// profile's own map is still checked.
    #[test]
    fn a_profile_flag_login_ignores_exported_tokens() {
        use crate::test_support::env::MapEnv;
        let (_dir, path) = temp_settings();
        let credentials = AtlassianAuth::Basic {
            email: "u@example.com".to_string(),
            api_token: "t".into(),
        };
        let exported = MapEnv::new()
            .with("ATLASSIAN_API_TOKEN_COMMAND", "helper")
            .with(auth::ATLASSIAN_PAT, "pat");
        assert!(check_login_sources_for(&path, Some("p"), &credentials, true, &exported).is_ok());
        let msg = check_login_sources_for(&path, Some("p"), &credentials, false, &exported)
            .unwrap_err()
            .to_string();
        assert!(msg.contains("set in the environment"), "{msg}");

        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            r#"{"profiles": {"p": {"env": {"ATLASSIAN_API_TOKEN_COMMAND": "helper"}}}}"#,
        )
        .unwrap();
        assert!(
            check_login_sources_for(&path, Some("p"), &credentials, true, &MapEnv::new()).is_err()
        );
    }

    // ---- OAuth logins (issue #606) ----

    mod oauth_logins {
        use super::*;
        use crate::atlassian::oauth::{now_unix, OAuthRuntime, TokenHome};
        use crate::test_support::env::MapEnv;
        use crate::utils::secret::Secret;
        use wiremock::matchers::{body_partial_json, method, path, path as path_matcher};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        const REFRESH: &str = "refresh-secret-value";
        const SECRET: &str = "client-secret-value";

        fn endpoints(server: &MockServer) -> Endpoints {
            Endpoints {
                auth_base: server.uri(),
                api_base: server.uri(),
            }
        }

        fn settings_file(contents: &serde_json::Value) -> (tempfile::TempDir, std::path::PathBuf) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            std::fs::write(&path, contents.to_string()).unwrap();
            (dir, path)
        }

        fn logged_in(env: &serde_json::Value) -> serde_json::Value {
            let mut map = serde_json::json!({
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "access-secret-value",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": REFRESH,
                "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
            });
            map.as_object_mut()
                .unwrap()
                .extend(env.as_object().unwrap().clone());
            map
        }

        async fn revoke(
            path: &std::path::Path,
            profile: Option<&str>,
            server: &MockServer,
        ) -> String {
            let mut err = Vec::new();
            revoke_login(
                path,
                profile,
                &MapEnv::new(),
                &endpoints(server),
                REVOKE_TIMEOUT,
                &mut err,
            )
            .await;
            let text = String::from_utf8(err).unwrap();
            for secret in [REFRESH, SECRET, "access-secret-value"] {
                assert!(!text.contains(secret), "{text}");
            }
            text
        }

        /// Mounts a revocation endpoint that answers with `status`.
        async fn mount_revocation(server: &MockServer, status: u16) {
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(ResponseTemplate::new(status))
                .mount(server)
                .await;
        }

        /// The tokens the server was asked to revoke.
        async fn revoked_tokens(server: &MockServer) -> Vec<String> {
            server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|request| request.url.path() == "/oauth/revoke")
                .map(|request| {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    body["token"].as_str().unwrap().to_string()
                })
                .collect()
        }

        /// What `auth login` says when it saves an API token over `path`.
        async fn log_in_over(
            path: &std::path::Path,
            profile: Option<&str>,
            raw: &MapEnv,
            server: &MockServer,
        ) -> String {
            let mut err = Vec::new();
            save_login_to(
                path,
                profile,
                "https://org.atlassian.net",
                basic_auth("me@test.com", "new-api-token"),
                raw,
                &endpoints(server),
                &mut err,
            )
            .await
            .unwrap();
            let text = String::from_utf8(err).unwrap();
            for secret in [REFRESH, SECRET, "access-secret-value", "new-api-token"] {
                assert!(!text.contains(secret), "{text}");
            }
            let saved = Settings::load_from_path(path).unwrap();
            let map = oauth_store::env_map(&saved, profile).unwrap();
            assert_eq!(map["ATLASSIAN_API_TOKEN"], "new-api-token");
            assert!(!map.contains_key("ATLASSIAN_OAUTH_REFRESH_TOKEN"));
            text
        }

        #[tokio::test]
        async fn logging_in_over_an_oauth_login_revokes_its_refresh_token() {
            let server = MockServer::start().await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            // By the time the old token is revoked, the new credentials are
            // saved and the settings lock is free.
            let at_request = path.clone();
            Mock::given(method("POST"))
                .and(path_matcher("/oauth/revoke"))
                .and(body_partial_json(serde_json::json!({
                    "token": REFRESH,
                    "client_id": "client-1",
                })))
                .respond_with(move |_: &wiremock::Request| {
                    let saved = std::fs::read_to_string(&at_request).unwrap();
                    let free = Settings::lock_for(&at_request, Duration::ZERO).is_ok();
                    let saved_first = saved.contains("new-api-token") && !saved.contains(REFRESH);
                    ResponseTemplate::new(if free && saved_first { 200 } else { 500 })
                })
                .expect(1)
                .mount(&server)
                .await;
            let text = log_in_over(&path, None, &MapEnv::new(), &server).await;
            let (revoking, outcome) = text.split_once('\n').unwrap();
            for expected in [
                "The new credentials are saved. Revoking",
                "waiting up to 30 seconds",
                "If you interrupt this",
                "https://id.atlassian.com/manage-profile/apps",
            ] {
                assert!(revoking.contains(expected), "{text}");
            }
            assert!(!revoking.contains("the new one too"), "{text}");
            assert_eq!(outcome, "Revoked the OAuth login that was replaced.\n");
        }

        #[tokio::test]
        async fn logging_in_in_a_profile_revokes_only_that_profiles_login() {
            let server = MockServer::start().await;
            mount_revocation(&server, 200).await;
            let (_dir, path) = settings_file(&serde_json::json!({
                "env": logged_in(&serde_json::json!({})),
                "profiles": {"work": {"env": logged_in(&serde_json::json!({
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "work-refresh"
                }))}},
            }));
            // The process environment is not the profile's app.
            let raw = MapEnv::new().with("JIRAIYA_OAUTH_CLIENT_ID", "another-client");
            let text = log_in_over(&path, Some("work"), &raw, &server).await;
            assert!(text.contains("Revoked"), "{text}");
            assert_eq!(revoked_tokens(&server).await, ["work-refresh"]);
            let sent = server.received_requests().await.unwrap();
            let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
            assert_eq!(body["client_id"], "client-1");
        }

        #[tokio::test]
        async fn logging_in_revokes_with_an_app_from_the_process_environment() {
            let server = MockServer::start().await;
            mount_revocation(&server, 200).await;
            let (_dir, path) = settings_file(&serde_json::json!({"env": {
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": REFRESH,
            }}));
            let raw = MapEnv::new()
                .with("JIRAIYA_OAUTH_CLIENT_ID", "client-1")
                .with("JIRAIYA_OAUTH_CLIENT_SECRET", SECRET);
            let text = log_in_over(&path, None, &raw, &server).await;
            assert!(text.contains("Revoked"), "{text}");
            assert_eq!(revoked_tokens(&server).await, [REFRESH]);
        }

        #[tokio::test]
        async fn logging_in_saves_the_credentials_when_the_revocation_is_refused() {
            let server = MockServer::start().await;
            mount_revocation(&server, 403).await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            let text = log_in_over(&path, None, &MapEnv::new(), &server).await;
            for expected in [
                "could not revoke the OAuth login that was replaced",
                "refused the revocation (HTTP 403)",
                "https://id.atlassian.com/manage-profile/apps",
                "the credentials just saved do not depend on it",
            ] {
                assert!(text.contains(expected), "{text}");
            }
            assert!(!text.contains("Revoked"), "{text}");
        }

        #[tokio::test]
        async fn logging_in_over_a_login_with_no_refresh_token_to_read_asks_nothing() {
            for login in [
                serde_json::json!({"ATLASSIAN_OAUTH_ACCESS_TOKEN": "access-secret-value"}),
                serde_json::json!({
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "access-secret-value",
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN_ENV": "SOMEWHERE_ELSE",
                }),
            ] {
                let server = MockServer::start().await;
                let mut map = serde_json::json!({
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
                });
                map.as_object_mut()
                    .unwrap()
                    .extend(login.as_object().unwrap().clone());
                let (_dir, path) = settings_file(&serde_json::json!({"env": map}));
                let text = log_in_over(&path, None, &MapEnv::new(), &server).await;
                assert!(text.contains("could not revoke"), "{login}: {text}");
                // Nothing to wait for, so nothing is said of a wait.
                assert!(!text.contains("Revoking"), "{login}: {text}");
                assert!(server.received_requests().await.unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn a_replaced_login_is_revoked_even_if_nothing_can_be_said_of_it() {
            let server = MockServer::start().await;
            mount_revocation(&server, 200).await;
            let before: Settings = serde_json::from_value(
                serde_json::json!({"env": logged_in(&serde_json::json!({}))}),
            )
            .unwrap();
            let raw = MapEnv::new();
            // A standard error that takes nothing, as a closed pipe does.
            let mut closed: &mut [u8] = &mut [];
            revoke_replaced_login(
                Replacement::OtherCredential,
                &before,
                None,
                || app_credentials_in(&before, None, &raw),
                &endpoints(&server),
                REVOKE_TIMEOUT,
                &mut closed,
            )
            .await
            .unwrap_err();
            assert_eq!(revoked_tokens(&server).await, [REFRESH]);
        }

        #[tokio::test]
        async fn a_replaced_logins_revocation_that_does_not_answer_is_given_up() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(20)))
                .mount(&server)
                .await;
            let before: Settings = serde_json::from_value(
                serde_json::json!({"env": logged_in(&serde_json::json!({}))}),
            )
            .unwrap();
            let raw = MapEnv::new();
            let mut err = Vec::new();
            revoke_replaced_login(
                Replacement::OAuthLogin,
                &before,
                None,
                || app_credentials_in(&before, None, &raw),
                &endpoints(&server),
                Duration::from_millis(100),
                &mut err,
            )
            .await
            .unwrap();
            let text = String::from_utf8(err).unwrap();
            assert!(
                text.contains("could not revoke") && text.contains("no answer"),
                "{text}"
            );
            assert!(text.contains("run `jiraiya login` again"), "{text}");
        }

        #[tokio::test]
        async fn logging_out_revokes_the_refresh_token() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .and(body_partial_json(serde_json::json!({
                    "token": REFRESH,
                    "client_id": "client-1",
                })))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            assert_eq!(
                revoke(&path, None, &server).await,
                "Revoked the OAuth login at Atlassian.\n"
            );
        }

        #[tokio::test]
        async fn a_refused_revocation_is_reported_and_does_not_stop_the_logout() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            let text = revoke(&path, None, &server).await;
            assert!(text.contains("Could not revoke"), "{text}");
            assert!(
                text.contains("https://id.atlassian.com/manage-profile/apps"),
                "{text}"
            );
            // The credentials are removed from the machine regardless.
            assert!(run_logout(&path, None).is_ok());
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            // The app is the user's own configuration: the logout keeps it.
            assert_eq!(
                saved["env"],
                serde_json::json!({
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": "client-secret-value",
                })
            );
        }

        #[tokio::test]
        async fn a_login_whose_app_is_gone_is_removed_without_a_revocation() {
            let server = MockServer::start().await;
            let (_dir, path) = settings_file(&serde_json::json!({"env": {
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "access-secret-value",
            }}));
            let text = revoke(&path, None, &server).await;
            assert!(text.contains("Could not revoke"), "{text}");
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn no_oauth_login_means_nothing_to_revoke_and_nothing_said() {
            let server = MockServer::start().await;
            let (_dir, path) = settings_file(&serde_json::json!({"env": {
                "ATLASSIAN_API_TOKEN": "t",
            }}));
            assert_eq!(revoke(&path, None, &server).await, "");
            // No file at all, or one that is not JSON, is nothing to revoke either.
            let dir = tempfile::tempdir().unwrap();
            assert_eq!(
                revoke(&dir.path().join("none.json"), None, &server).await,
                ""
            );
            std::fs::write(dir.path().join("bad.json"), "{").unwrap();
            assert_eq!(
                revoke(&dir.path().join("bad.json"), None, &server).await,
                ""
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn a_profile_revokes_its_own_login() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .and(body_partial_json(
                    serde_json::json!({"token": "work-refresh"}),
                ))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            let (_dir, path) = settings_file(&serde_json::json!({
                "env": logged_in(&serde_json::json!({})),
                "profiles": {"work": {"env": logged_in(&serde_json::json!({
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "work-refresh"
                }))}},
            }));
            let text = revoke(&path, Some("work"), &server).await;
            assert!(text.contains("Revoked"), "{text}");
        }

        #[tokio::test]
        async fn an_access_token_alone_is_revoked_in_place_of_a_refresh_token() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .and(body_partial_json(
                    serde_json::json!({"token": "only-access"}),
                ))
                .respond_with(ResponseTemplate::new(200))
                .expect(1)
                .mount(&server)
                .await;
            let (_dir, path) = settings_file(&serde_json::json!({"env": {
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "only-access",
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
            }}));
            let mut err = Vec::new();
            revoke_login(
                &path,
                None,
                &MapEnv::new(),
                &endpoints(&server),
                REVOKE_TIMEOUT,
                &mut err,
            )
            .await;
            assert!(String::from_utf8(err).unwrap().contains("Revoked"));
        }

        #[tokio::test]
        async fn a_refresh_token_logout_cannot_read_is_reported_and_nothing_claims_revoked() {
            for key in [
                "ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN_COMMAND",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN_ENV",
                "ATLASSIAN_OAUTH_ACCESS_TOKEN_FILE",
            ] {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/oauth/revoke"))
                    .respond_with(ResponseTemplate::new(200))
                    .mount(&server)
                    .await;
                let mut map = serde_json::json!({
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
                });
                map[key] = "/somewhere".into();
                // A plain access token beside an indirect refresh token.
                if key.starts_with("ATLASSIAN_OAUTH_REFRESH") {
                    map["ATLASSIAN_OAUTH_ACCESS_TOKEN"] = "access-secret-value".into();
                }
                let (_dir, path) = settings_file(&serde_json::json!({"env": map}));
                let text = revoke(&path, None, &server).await;
                assert!(text.contains("Could not revoke"), "{key}: {text}");
                assert!(!text.contains("Revoked"), "{key}: {text}");
                assert!(text.contains(key), "{key}: {text}");
                assert!(
                    text.contains("https://id.atlassian.com/manage-profile/apps"),
                    "{text}"
                );
                assert!(server.received_requests().await.unwrap().is_empty());
            }
        }

        #[tokio::test]
        async fn a_settings_file_that_does_not_load_still_warns_of_the_tokens_removed() {
            let server = MockServer::start().await;
            let (_dir, path) = settings_file(&serde_json::json!({
                "env": logged_in(&serde_json::json!({})),
                "profiles": 5,
            }));
            assert!(Settings::load_from_path(&path).is_err());
            let text = revoke(&path, None, &server).await;
            assert!(text.contains("Could not revoke"), "{text}");
            assert!(
                text.contains("https://id.atlassian.com/manage-profile/apps"),
                "{text}"
            );
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn logging_out_beside_a_refresh_revokes_the_token_the_refresh_saved() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            // A refresh holds the lock, and saves the rotated token before it
            // lets go.
            let held = Settings::lock(&path).unwrap();
            let (env, endpoints) = (MapEnv::new(), endpoints(&server));
            let mut err = Vec::new();
            let refresh = async {
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let rotated = logged_in(&serde_json::json!({
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "rotated-refresh"
                }));
                std::fs::write(&path, serde_json::json!({"env": rotated}).to_string()).unwrap();
                drop(held);
            };
            let (done, ()) = tokio::join!(logout(&path, None, &env, &endpoints, &mut err), refresh);
            let sent = server.received_requests().await.unwrap();
            assert_eq!(sent.len(), 1);
            let body: serde_json::Value = serde_json::from_slice(&sent[0].body).unwrap();
            assert_eq!(body["token"], "rotated-refresh");
            done.unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            assert_eq!(saved["env"].get("ATLASSIAN_OAUTH_REFRESH_TOKEN"), None);
        }

        #[tokio::test]
        async fn a_revocation_that_does_not_answer_is_given_up() {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/oauth/revoke"))
                .respond_with(
                    ResponseTemplate::new(200).set_delay(std::time::Duration::from_secs(20)),
                )
                .mount(&server)
                .await;
            let (_dir, path) =
                settings_file(&serde_json::json!({"env": logged_in(&serde_json::json!({}))}));
            let mut err = Vec::new();
            revoke_login(
                &path,
                None,
                &MapEnv::new(),
                &endpoints(&server),
                std::time::Duration::from_millis(100),
                &mut err,
            )
            .await;
            let text = String::from_utf8(err).unwrap();
            assert!(text.contains("Could not revoke"), "{text}");
            assert!(text.contains("no answer"), "{text}");
        }

        #[tokio::test]
        async fn an_access_token_is_not_revoked_alone_while_a_refresh_token_is_exported() {
            let server = MockServer::start().await;
            let (_dir, path) = settings_file(&serde_json::json!({"env": {
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "access-secret-value",
                "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                "JIRAIYA_OAUTH_CLIENT_SECRET": SECRET,
            }}));
            let raw = MapEnv::new().with("ATLASSIAN_OAUTH_REFRESH_TOKEN", REFRESH);
            let mut err = Vec::new();
            revoke_login(
                &path,
                None,
                &raw,
                &endpoints(&server),
                REVOKE_TIMEOUT,
                &mut err,
            )
            .await;
            let text = String::from_utf8(err).unwrap();
            assert!(text.contains("Could not revoke"), "{text}");
            assert!(!text.contains(REFRESH), "{text}");
            assert!(server.received_requests().await.unwrap().is_empty());
        }

        #[tokio::test]
        async fn logging_out_without_a_settings_file_creates_nothing() {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("sub").join("settings.json");
            let mut err = Vec::new();
            logout(&path, None, &MapEnv::new(), &endpoints(&server), &mut err)
                .await
                .unwrap();
            assert!(err.is_empty());
            assert!(!dir.path().join("sub").exists());
        }

        fn login(
            read_only: Option<&str>,
            refresh: bool,
            expires_in: Option<i64>,
        ) -> OAuthCredentials {
            OAuthCredentials {
                access_token: Some(Secret::new("access-secret-value")),
                refresh_token: refresh.then(|| Secret::new(REFRESH)),
                expires_at: expires_in.map(|seconds| now_unix() + seconds),
                cloud_id: "cloud-1".to_string(),
                scopes: vec!["read:jira-work".to_string(), "offline_access".to_string()],
                account_id: None,
                home: TokenHome {
                    settings_path: None,
                    profile: None,
                    read_only: read_only.map(str::to_string),
                },
                runtime: OAuthRuntime::default(),
            }
        }

        fn described(login: &OAuthCredentials) -> String {
            let mut out = Vec::new();
            describe_oauth(login, "https://example.atlassian.net", &mut out).unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(
                !text.contains(REFRESH) && !text.contains("access-secret-value"),
                "{text}"
            );
            text
        }

        #[test]
        fn the_status_describes_the_site_the_scopes_and_the_expiry() {
            let text = described(&login(None, true, Some(3600)));
            assert!(
                text.contains("Site: https://example.atlassian.net (cloud ID cloud-1)"),
                "{text}"
            );
            assert!(
                text.contains("Scopes: read:jira-work offline_access"),
                "{text}"
            );
            assert!(text.contains("Access token expires: "), "{text}");
            assert!(text.contains("minutes)"), "{text}");
            assert!(
                text.contains("Refresh token: refreshed automatically"),
                "{text}"
            );
        }

        #[test]
        fn the_status_says_what_it_does_not_know_or_cannot_do() {
            let mut unknown = login(None, false, None);
            unknown.scopes.clear();
            let text = described(&unknown);
            assert!(text.contains("Scopes: not recorded"), "{text}");
            assert!(text.contains("Access token expires: unknown"), "{text}");
            assert!(
                text.contains("Refresh token: none: run `jiraiya login`"),
                "{text}"
            );

            let text = described(&login(None, true, Some(-30)));
            assert!(text.contains("Access token expired: "), "{text}");

            let text = described(&login(
                Some("it comes from the environment"),
                true,
                Some(60),
            ));
            assert!(
                text.contains(
                    "not refreshed here, it is read-only (it comes from the environment)"
                ),
                "{text}"
            );
        }

        #[test]
        fn an_api_token_login_refuses_an_exported_oauth_token_and_an_oauth_login_is_not_its_to_save(
        ) {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            let basic = AtlassianAuth::Basic {
                email: "me@example.com".to_string(),
                api_token: "t".into(),
            };
            let exported = MapEnv::new().with("ATLASSIAN_OAUTH_REFRESH_TOKEN", "x");
            let error = check_login_sources(&path, None, &basic, &exported).unwrap_err();
            assert!(
                error.to_string().contains("ATLASSIAN_OAUTH_REFRESH_TOKEN"),
                "{error:#}"
            );
            let error = check_login_sources(
                &path,
                None,
                &AtlassianAuth::OAuth(Box::new(login(None, true, None))),
                &MapEnv::new(),
            )
            .unwrap_err();
            assert!(error.to_string().contains("`jiraiya login`"), "{error:#}");
        }
    }
}
