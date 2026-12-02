//! CLI commands for Atlassian credential management.

use std::io::{self, Write};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};

use crate::atlassian::auth::{self, AtlassianAuth, AtlassianCredentials, AuthMode};
use crate::atlassian::client::{AtlassianClient, AuthService};
use crate::utils::env::SystemEnv;
use crate::utils::settings::{active_profile_from, profile_suffix, Settings};
use crate::utils::terminal::{self, safe_print, safe_println};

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
    /// Removes Atlassian credentials (API token, PAT or OAuth) from settings.json.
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
            // Hidden from `--auth-mode`; `jiraiya login` is the way in.
            AuthMode::OAuth => anyhow::bail!("Sign in with OAuth using `jiraiya login`"), // patchcov: coverage ignore-line reason="process-bound: only the interactive prompt flow reaches it, and clap never offers oauth to --auth-mode"
        };
        check_login_sources_for(
            &path,
            profile.as_deref(),
            &credentials,
            auth::profile_selected(),
            &SystemEnv,
        )?;
        save_login_to(&path, profile.as_deref(), &instance_url, credentials)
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
    let (selected, opposite) = match auth {
        AtlassianAuth::Basic { .. } => (auth::ATLASSIAN_API_TOKEN, auth::ATLASSIAN_PAT),
        AtlassianAuth::Bearer { .. } => (auth::ATLASSIAN_PAT, auth::ATLASSIAN_API_TOKEN),
        AtlassianAuth::OAuth(_) => (
            crate::atlassian::oauth::ATLASSIAN_OAUTH_ACCESS_TOKEN,
            auth::ATLASSIAN_API_TOKEN,
        ),
    };
    Settings::ensure_secrets_replaceable(path, profile, &[selected], raw)?;
    for key in [selected, opposite] {
        if crate::utils::secret_env::secret_var_is_set(raw, key) {
            anyhow::bail!(
                "{key} has a process environment source; unset it before saving credentials"
            );
        }
    }
    Ok(())
}

/// Validates and saves credentials through the same path used by interactive login.
fn save_login_to(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    instance_url: &str,
    auth: AtlassianAuth,
) -> Result<()> {
    let credentials = AtlassianCredentials {
        instance_url: auth::check_instance_url_to_save(settings_path, profile, instance_url)?,
        auth,
    };
    auth::save_credentials_to(settings_path, profile, &credentials)?;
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

/// Removes Atlassian credentials: an API token or PAT, or the OAuth tokens
/// of `jiraiya login`, which it also asks Atlassian to revoke.
#[derive(Parser)]
pub struct LogoutCommand;

impl LogoutCommand {
    /// Removes Atlassian credential keys from settings.json — from the active
    /// profile's `env` map when a profile is selected (issue #1116). OAuth
    /// tokens are removed with them; [`Self::run`] also revokes those.
    pub fn execute(self) -> Result<()> {
        run_logout(
            &Settings::get_settings_path()?,
            active_profile_from(&SystemEnv).as_deref(),
        )
    }

    /// [`Self::execute`], then, when OAuth tokens were removed, asks Atlassian
    /// to revoke them, best effort (rust-works/jiraiya#606).
    pub async fn run(self) -> Result<()> {
        // patchcov: coverage ignore reason="process-bound: reads the real settings file and the process environment and opens a real network connection; hold_tokens, revoke_held and status_lines are the tested seams"
        let path = Settings::get_settings_path()?;
        let profile = active_profile_from(&SystemEnv);
        let held = super::login::hold_tokens(&path, profile.as_deref(), &SystemEnv)?;
        self.execute()?;
        match held {
            Some(held) => {
                super::login::revoke_held(
                    held,
                    &crate::atlassian::oauth::OAuthEndpoints::default(),
                    &mut io::stdout(),
                )
                .await
            }
            None => Ok(()),
        }
    } // patchcov: coverage end
}

/// Removes Atlassian credential keys from an explicit settings-file path and
/// profile so tests inject both instead of mutating `HOME` /
/// `JIRAIYA_PROFILE` (issue #1030).
fn run_logout(settings_path: &std::path::Path, profile: Option<&str>) -> Result<()> {
    let removed = auth::remove_credentials_at(settings_path, profile)?;
    if removed {
        safe_println!(
            "Atlassian credentials removed from ~/.jiraiya/settings.json{}",
            profile_suffix(profile)
        );
    } else {
        println!("No Atlassian credentials were configured.");
    }
    Ok(())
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
        // patchcov: coverage ignore reason="process-bound: reads the real settings file and the process environment and opens a real network connection; hold_tokens, revoke_held and status_lines are the tested seams"
        if let AtlassianAuth::OAuth(oauth) = &credentials.auth {
            for line in super::login::status_lines(oauth, crate::atlassian::oauth::unix_now()) {
                safe_println!("{line}");
            }
        } // patchcov: coverage end
        run_auth_status(&client, &credentials.instance_url, self.service).await
    }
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
        let err = save_login_to(&path, None, "", basic_auth("me@test.com", "tok")).unwrap_err();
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
            let err = save_login_to(&path, None, url, basic_auth("me@test.com", "tok"))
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
            AtlassianAuth::Bearer { token: " ".into() }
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

    /// rust-works/jiraiya#606: the same refusal for an OAuth login's tokens.
    #[test]
    fn check_login_sources_refuses_an_exported_oauth_token() {
        use crate::test_support::env::MapEnv;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let credentials =
            AtlassianAuth::OAuth(Box::new(crate::atlassian::oauth::fixtures::credentials(
                crate::atlassian::oauth::TokenStore::ReadOnly("x".into()),
                crate::atlassian::oauth::OAuthEndpoints::default(),
                None,
            )));
        for key in [
            crate::atlassian::oauth::ATLASSIAN_OAUTH_ACCESS_TOKEN,
            auth::ATLASSIAN_API_TOKEN,
        ] {
            assert!(check_login_sources(
                &path,
                None,
                &credentials,
                &MapEnv::new().with(key, "source")
            )
            .is_err());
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
}
