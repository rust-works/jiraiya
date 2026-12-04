//! CLI commands for Atlassian credential management.

use std::io::{self, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::auth::{self, AtlassianAuth, AtlassianCredentials, AuthMode};
use crate::atlassian::client::{AtlassianClient, AuthService};
use crate::atlassian::oauth::session::refresh_lock_wait;
use crate::atlassian::oauth::token::AuthServer;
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
    Status(StatusCommand),
}

impl AuthCommand {
    /// Executes the auth command.
    pub async fn execute(self) -> Result<()> {
        match self.command {
            AuthSubcommands::Login(cmd) => cmd.execute(),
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
    /// Prompts the user for credentials and saves them.
    pub fn execute(self) -> Result<()> {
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
            &mut io::stderr(),
        )
    }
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
/// login. A note of an OAuth login they replaced goes to `err`.
fn save_login_to(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    instance_url: &str,
    auth: AtlassianAuth,
    err: &mut dyn Write,
) -> Result<()> {
    let credentials = AtlassianCredentials {
        instance_url: auth::check_instance_url_to_save(settings_path, profile, instance_url)?,
        auth,
    };
    // The note goes out before anything is printed to standard output: if that
    // fails, a later login cannot say it again, the replaced tokens being gone.
    if auth::save_credentials_to(settings_path, profile, &credentials)? {
        report_replaced_login(Replacement::OtherCredential, err)?;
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

/// The longest a logout waits for the revocation request, retries included.
/// The settings lock is held meanwhile.
const REVOKE_TIMEOUT: Duration = Duration::from_secs(30);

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
    let app = match profile {
        Some(name) => oauth_store::app_credentials(&settings.profile_env_source_with(&raw, name)),
        None => oauth_store::app_credentials(&settings.env_source_with(&raw)),
    };
    let revoked = match app {
        Ok(app) => match AuthServer::new(endpoints.clone()) {
            Ok(server) => match tokio::time::timeout(timeout, server.revoke(&app, &token)).await {
                Ok(answer) => answer.map_err(|e| e.to_string()),
                Err(_) => Err(format!(
                    "no answer to the revocation within {} seconds",
                    timeout.as_secs()
                )),
            },
            Err(error) => Err(format!("{error:#}")),
        },
        Err(error) => Err(format!("{error:#}")),
    };
    report_revocation(revoked, err);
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

/// Says that the OAuth login just replaced in `settings.json` was not revoked,
/// so may still be good at Atlassian, and how the user can end it. jiraiya
/// cannot tell whether it is: the user may have removed the app's access
/// already, as the note itself advises, and the dead tokens are then what is
/// replaced.
///
/// Nothing is revoked here. Atlassian keeps one grant per app and account and
/// does not say what revoking a token does to it, so revoking the old token
/// might end the new login, or others the user did not ask to end
/// (rust-works/jiraiya#611). The remedy has the same reach, which the note
/// says.
pub(super) fn report_replaced_login(
    replacement: Replacement,
    err: &mut dyn Write,
) -> io::Result<()> {
    let consequence = match replacement {
        Replacement::OAuthLogin => "if the new login is one of them, run `jiraiya login` again",
        Replacement::OtherCredential => "the credentials just saved do not depend on it",
    };
    safe_writeln!(
        err,
        "Note: jiraiya did not revoke the OAuth login that was replaced. Unless you have removed \
         the app's access since that login was made, a copy of its tokens (in an old backup, say) \
         may still work, and a refresh token is renewed each time it is used. To end them, remove \
         the app's access at https://id.atlassian.com/manage-profile/apps, signed in to that \
         login's account. This ends every login that account made with that app, in other \
         profiles and on other machines too; {consequence}."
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
    /// Verifies credentials by calling the JIRA API.
    pub async fn execute(self) -> Result<()> {
        self.instance.apply();
        let credentials = auth::load_credentials()?;
        let client = AtlassianClient::from_credentials(&credentials)?;
        safe_println!("Authentication: {:?}", credentials.auth.mode());
        if let AtlassianAuth::OAuth(login) = &credentials.auth {
            describe_oauth(login, &credentials.instance_url, &mut io::stdout().lock())?;
        }
        run_auth_status(&client, &credentials.instance_url, self.service).await
    }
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

    fn temp_settings() -> (tempfile::TempDir, std::path::PathBuf) {
        std::fs::create_dir_all("tmp").ok();
        let dir = tempfile::TempDir::new_in("tmp").unwrap();
        let path = dir.path().join(".jiraiya").join("settings.json");
        (dir, path)
    }

    #[test]
    fn run_login_rejects_empty_instance_url() {
        let (_dir, path) = temp_settings();
        let err = save_login_to(
            &path,
            None,
            "",
            basic_auth("me@test.com", "tok"),
            &mut io::sink(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("Instance URL"));
    }

    #[test]
    fn run_login_rejects_an_invalid_instance_url_before_saving() {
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
            let err = save_login_to(
                &path,
                None,
                url,
                basic_auth("me@test.com", "tok"),
                &mut io::sink(),
            )
            .unwrap_err()
            .to_string();
            assert!(err.contains(expected), "{url}: {err}");
        }
        assert!(!path.exists());
    }

    #[test]
    fn run_login_saves_the_trimmed_instance_url() {
        let (_dir, path) = temp_settings();
        save_login_to(
            &path,
            None,
            "https://org.atlassian.net/",
            basic_auth("me@test.com", "tok"),
            &mut io::sink(),
        )
        .unwrap();
        let val: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            val["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://org.atlassian.net"
        );
    }

    #[test]
    fn run_login_rejects_empty_email() {
        let (_dir, path) = temp_settings();
        let err = save_login_to(
            &path,
            None,
            "https://org.atlassian.net",
            basic_auth("", "tok"),
            &mut io::sink(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("ATLASSIAN_EMAIL"));
    }

    #[test]
    fn run_login_rejects_empty_api_token() {
        let (_dir, path) = temp_settings();
        let err = save_login_to(
            &path,
            None,
            "https://org.atlassian.net",
            basic_auth("me@test.com", ""),
            &mut io::sink(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("token"));
    }

    #[test]
    fn run_login_to_persists_credentials() {
        let (_dir, settings_path) = temp_settings();

        save_login_to(
            &settings_path,
            None,
            "https://org.atlassian.net",
            basic_auth("me@test.com", "tok-1"),
            &mut io::sink(),
        )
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

    #[test]
    fn run_login_to_with_profile_persists_under_profile() {
        let (_dir, settings_path) = temp_settings();

        save_login_to(
            &settings_path,
            Some("work"),
            "https://work.atlassian.net",
            basic_auth("me@work.com", "tok-w"),
            &mut io::sink(),
        )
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
    fn note_of_saving_over(settings: &str, profile: Option<&str>) -> String {
        let (dir, path) = temp_settings();
        std::fs::create_dir_all(dir.path().join(".jiraiya")).unwrap();
        std::fs::write(&path, settings).unwrap();
        let mut err = Vec::new();
        save_login_to(
            &path,
            profile,
            "https://org.atlassian.net",
            basic_auth("me@test.com", "new-api-token"),
            &mut err,
        )
        .unwrap();
        String::from_utf8(err).unwrap()
    }

    #[test]
    fn run_login_over_an_oauth_login_says_it_was_not_revoked() {
        for (settings, profile) in [
            (
                r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "old-access",
                            "ATLASSIAN_OAUTH_REFRESH_TOKEN": "old-refresh",
                            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1"}}"#,
                None,
            ),
            (
                r#"{"profiles": {"work": {"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "old-access"}}}}"#,
                Some("work"),
            ),
            (
                r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE": "/does/not/exist"}}"#,
                None,
            ),
        ] {
            let note = note_of_saving_over(settings, profile);
            for expected in [
                "jiraiya did not revoke the OAuth login that was replaced",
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

    #[test]
    fn run_login_says_nothing_of_revocation_without_an_oauth_login_to_replace() {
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
            assert_eq!(note_of_saving_over(settings, profile), "", "{settings}");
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

    #[test]
    fn bearer_login_persists_without_email_and_rejects_blank() {
        let (_dir, path) = temp_settings();
        save_login_to(
            &path,
            None,
            "https://self.example",
            AtlassianAuth::Bearer {
                token: "pat".into(),
            },
            &mut io::sink(),
        )
        .unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(saved["env"][auth::ATLASSIAN_PAT], "pat");
        assert!(saved["env"].get(auth::ATLASSIAN_EMAIL).is_none());
        assert!(save_login_to(
            &path,
            None,
            "https://self.example",
            AtlassianAuth::Bearer { token: " ".into() },
            &mut io::sink()
        )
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
        use wiremock::matchers::{body_partial_json, method, path};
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
