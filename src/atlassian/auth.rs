//! Atlassian credential management.
//!
//! Loads and saves Atlassian Basic and Bearer credentials from/to the
//! `~/.jiraiya/settings.json` file — the active profile's `env` map when a
//! profile is selected, the base `env` map otherwise (issue #1116).

use anyhow::Result;
use serde::Serialize;

use crate::atlassian::error::AtlassianError;
use crate::atlassian::instance_url::{allow_insecure_http, validate_instance_url};
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret::Secret;
use crate::utils::secret_env::{secret_var, secret_var_is_set};
use crate::utils::settings::{active_profile_from, EnvValueSource, Settings, SettingsEnv};

/// Environment variable / settings key for the Atlassian instance URL.
pub const ATLASSIAN_INSTANCE_URL: &str = "ATLASSIAN_INSTANCE_URL";

/// Environment variable / settings key for the Atlassian user email.
pub const ATLASSIAN_EMAIL: &str = "ATLASSIAN_EMAIL";

/// Environment variable / settings key for the Atlassian API token.
pub const ATLASSIAN_API_TOKEN: &str = "ATLASSIAN_API_TOKEN";

/// Environment variable that overrides the Atlassian instance URL.
///
/// Applies to **every** JIRA/Confluence command. Set by the `--instance` flag
/// via [`crate::cli::atlassian::InstanceArg::apply`]; takes precedence
/// over `ATLASSIAN_INSTANCE_URL` / settings.json. A caller-supplied override
/// (e.g. via [`load_credentials_with_instance`]) still wins over it.
pub const ATLASSIAN_INSTANCE_OVERRIDE_ENV: &str = "JIRAIYA_INSTANCE";

/// Environment variable / settings key for a Server/Data Center PAT.
pub const ATLASSIAN_PAT: &str = "ATLASSIAN_PAT";

/// Authentication credentials; secret values are redacted in Debug output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AtlassianAuth {
    /// Cloud Basic authentication.
    Basic {
        /// Account email.
        email: String,
        /// Cloud API token.
        api_token: Secret,
    },
    /// Server/Data Center Personal Access Token authentication.
    Bearer {
        /// Personal Access Token.
        token: Secret,
    },
}

/// Non-secret authentication mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, clap::ValueEnum, Default)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// Email and API token.
    #[default]
    Basic,
    /// Personal Access Token without email.
    Bearer,
}

impl AtlassianAuth {
    /// Returns the authentication mode without exposing credentials.
    #[must_use]
    pub const fn mode(&self) -> AuthMode {
        match self {
            Self::Basic { .. } => AuthMode::Basic,
            Self::Bearer { .. } => AuthMode::Bearer,
        }
    }

    /// Validates required fields without printing their contents.
    pub(crate) fn validate(&self) -> Result<()> {
        let token = match self {
            Self::Basic { email, api_token } => {
                if email.trim().is_empty() {
                    anyhow::bail!("ATLASSIAN_EMAIL is required for Basic authentication");
                }
                api_token.expose_secret()
            }
            Self::Bearer { token } => token.expose_secret(),
        };
        if token.trim().is_empty() {
            anyhow::bail!("Atlassian token must not be blank");
        }
        if token.chars().any(char::is_control) {
            anyhow::bail!("Atlassian token contains invalid control characters");
        }
        Ok(())
    }
}

/// Atlassian credentials for one instance.
#[derive(Debug, Clone)]
pub struct AtlassianCredentials {
    /// Base URL, including any self-hosted context path.
    pub instance_url: String,
    /// Selected authentication credentials.
    pub auth: AtlassianAuth,
}

/// Loads Atlassian credentials from environment variables or settings.json.
///
/// Checks environment variables first, then falls back to the settings file.
/// The `--instance` flag (propagated to [`ATLASSIAN_INSTANCE_OVERRIDE_ENV`])
/// overrides the configured instance URL for every command; a blank value is
/// ignored. Callers that carry their own explicit override should call
/// [`load_credentials_with_instance`] directly.
pub fn load_credentials() -> Result<AtlassianCredentials> {
    load_credentials_with_instance(instance_override().as_deref())
}

/// The [`ATLASSIAN_INSTANCE_OVERRIDE_ENV`] value; a blank one is ignored.
fn instance_override() -> Option<String> {
    std::env::var(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
        .ok()
        .filter(|s| !s.trim().is_empty())
}

/// Loads Atlassian credentials, optionally overriding the instance URL.
///
/// When `instance_override` is `Some`, that URL is used (after the checks of
/// [`validate_instance_url`]) and the `ATLASSIAN_INSTANCE_URL` env /
/// settings lookup is skipped — so a caller-supplied instance (e.g.
/// `jira create --instance`) works even when no instance is configured in the
/// environment. Authentication requires either email/API token or a PAT.
/// When `None`, behaves exactly like [`load_credentials`].
pub fn load_credentials_with_instance(
    instance_override: Option<&str>,
) -> Result<AtlassianCredentials> {
    let settings = Settings::load_or_warn_default();
    let env = settings.env_source();

    let loaded = load_credentials_from(&env, env.active_profile(), instance_override);
    // The CLI refuses an unknown profile before any command runs, but the MCP
    // server does not: rather than suggest a login that would create a
    // misspelt profile, say that it does not exist.
    if let (Err(e), Some(profile)) = (&loaded, env.active_profile()) {
        if matches!(
            e.downcast_ref(),
            Some(AtlassianError::CredentialsNotFound { .. })
        ) {
            settings.validate_profile(profile)?;
        }
    }
    loaded
}

/// Resolves credentials through an injected layered environment source.
///
/// `profile` is the active profile `env` reads from, named in the error when
/// a credential is missing.
pub(crate) fn load_credentials_from(
    env: &impl EnvSource,
    profile: Option<&str>,
    instance_override: Option<&str>,
) -> Result<AtlassianCredentials> {
    let allow_insecure_http = allow_insecure_http(env);
    let scope = scope_status_with(env, allow_insecure_http);
    if scope.configuration_state == ConfigurationState::Conflict {
        anyhow::bail!(
            "ATLASSIAN_PAT and ATLASSIAN_API_TOKEN conflict; configure only one token source"
        );
    }
    let instance_url = instance_override
        .map(str::to_owned)
        .or_else(|| scope.instance_url.clone())
        .filter(|v| !v.trim().is_empty())
        // Before the secrets are resolved, so a refused URL runs no helper.
        .map(|url| validate_instance_url(&url, allow_insecure_http))
        .transpose()?;
    let missing = missing_credentials(&scope, instance_url.is_some());
    let not_found = |missing: Vec<String>| AtlassianError::CredentialsNotFound {
        nothing_set: scope.configuration_state == ConfigurationState::Missing
            && instance_override.is_none(),
        missing,
        profile: profile.map(str::to_owned),
    };
    let Some(instance_url) = instance_url.filter(|_| missing.is_empty()) else {
        return Err(not_found(missing).into());
    };
    // A source that is set always resolves to a value or an error, so the
    // `None` arms below are only a guard.
    let auth = if scope.has_pat {
        AtlassianAuth::Bearer {
            token: secret_var(env, ATLASSIAN_PAT)?
                .ok_or_else(|| not_found(vec![ATLASSIAN_PAT.to_string()]))?,
        }
    } else {
        AtlassianAuth::Basic {
            email: env.var(ATLASSIAN_EMAIL).unwrap_or_default(),
            api_token: secret_var(env, ATLASSIAN_API_TOKEN)?
                .ok_or_else(|| not_found(vec![ATLASSIAN_API_TOKEN.to_string()]))?,
        }
    };
    auth.validate()?;
    Ok(AtlassianCredentials { instance_url, auth })
}

/// Names what [`load_credentials_from`] needs and `scope` lacks, each entry
/// by the variables that would supply it; empty when nothing is missing.
///
/// A token conflict is reported before this is consulted.
fn missing_credentials(scope: &AtlassianScopeStatus, has_instance: bool) -> Vec<String> {
    let mut missing = Vec::new();
    if !has_instance {
        missing.push(ATLASSIAN_INSTANCE_URL.to_string());
    }
    match (scope.has_pat, scope.has_email, scope.has_token) {
        (true, ..) | (false, true, true) => {}
        // Named, not built with the resolver's helpers: only the resolver
        // may spell out a `_COMMAND` companion in code (ADR-0090).
        (false, true, false) => missing.push(format!(
            "{ATLASSIAN_API_TOKEN} (or {ATLASSIAN_API_TOKEN}_FILE or {ATLASSIAN_API_TOKEN}_COMMAND)"
        )),
        (false, false, true) => missing.push(ATLASSIAN_EMAIL.to_string()),
        (false, false, false) => missing.push(format!(
            "{ATLASSIAN_EMAIL} and {ATLASSIAN_API_TOKEN} (Cloud), or {ATLASSIAN_PAT} \
             (Server and Data Center)"
        )),
    }
    missing
}

/// Configuration presence, without resolving or authenticating secrets.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ConfigurationState {
    /// No authentication keys are present.
    Missing,
    /// Required configuration is absent.
    Incomplete,
    /// Required configuration is present; not remotely validated.
    Configured,
    /// Both authentication token sources are configured.
    Conflict,
}

/// Summary of a single Atlassian credential scope.
///
/// Reports which credential keys are present without exposing their values.
/// Safe to serialize and return over the MCP surface.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AtlassianScopeStatus {
    /// Scope name (currently always `"default"`; forward-compatible for
    /// per-instance scopes).
    pub name: String,
    /// Whether [`ATLASSIAN_EMAIL`] is present.
    pub has_email: bool,
    /// Whether [`ATLASSIAN_API_TOKEN`] is present. Token value is never exposed.
    pub has_token: bool,
    /// Whether a PAT source is present, without resolving it.
    pub has_pat: bool,
    /// Unambiguous selected authentication mode, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auth_mode: Option<AuthMode>,
    /// Presence classification; never a claim of authentication success.
    pub configuration_state: ConfigurationState,
    /// The instance requests go to: [`ATLASSIAN_INSTANCE_OVERRIDE_ENV`] when
    /// set, else [`ATLASSIAN_INSTANCE_URL`]. The URL is considered
    /// non-secret; returning it helps the assistant surface which instance
    /// a scope targets without exposing credentials.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_url: Option<String>,
    /// The variable `instance_url` was taken from, and where that was set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_source: Option<String>,
    /// Why `instance_url` would be refused when credentials are loaded (no
    /// scheme, a path on a Cloud site, `http://`, ...); absent when it is
    /// valid or not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_url_error: Option<String>,
}

/// Aggregate credential status across every known Atlassian scope.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuthStatus {
    /// One entry per scope. Currently a single default scope; kept as a list
    /// so future multi-instance support does not require a schema change.
    pub scopes: Vec<AtlassianScopeStatus>,
}

/// Builds an [`AuthStatus`] from the current settings / environment.
///
/// Reports credential presence without leaking any secret values.
/// [`AtlassianScopeStatus::instance_url`] is returned verbatim when set —
/// URLs are explicitly non-secret; tokens and emails are flagged as booleans
/// only. Safe to call with no credentials configured (returns a scope with
/// every flag `false`).
pub fn status() -> AuthStatus {
    let settings = Settings::load_or_warn_default();
    let configured_source = settings
        .resolve_with_source(
            &SystemEnv,
            active_profile_from(&SystemEnv).as_deref(),
            ATLASSIAN_INSTANCE_URL,
        )
        .map(|(_, source)| source);

    let env = settings.env_source();
    let allow_insecure_http = allow_insecure_http(&env);
    let mut scope = scope_status_with(&env, allow_insecure_http);
    apply_effective_instance(
        &mut scope,
        instance_override().as_deref(),
        configured_source.as_ref(),
        allow_insecure_http,
    );
    AuthStatus {
        scopes: vec![scope],
    }
}

/// Replaces a scope's configured instance with the one requests go to, as
/// [`load_credentials`] chooses it, and says where it comes from.
fn apply_effective_instance(
    scope: &mut AtlassianScopeStatus,
    instance_override: Option<&str>,
    configured_source: Option<&EnvValueSource>,
    allow_insecure_http: bool,
) {
    if let Some(url) = instance_override {
        let (url, error) = checked_instance_url(url, allow_insecure_http);
        scope.instance_url = Some(url);
        scope.instance_source = Some(ATLASSIAN_INSTANCE_OVERRIDE_ENV.to_string());
        scope.instance_url_error = error;
        scope.configuration_state = configuration_state(scope);
    } else if scope.instance_url.is_some() {
        scope.instance_source =
            configured_source.map(|source| format!("{ATLASSIAN_INSTANCE_URL} from {source}"));
    }
}

/// `url` as requests would use it, or, when [`validate_instance_url`]
/// refuses it, as given (trimmed) with the reason.
fn checked_instance_url(url: &str, allow_insecure_http: bool) -> (String, Option<String>) {
    match validate_instance_url(url, allow_insecure_http) {
        Ok(url) => (url, None),
        Err(e) => (
            url.trim().trim_end_matches('/').to_string(),
            Some(e.to_string()),
        ),
    }
}

/// Classifies which of a scope's credential keys are present.
fn configuration_state(scope: &AtlassianScopeStatus) -> ConfigurationState {
    let AtlassianScopeStatus {
        has_email,
        has_token,
        has_pat,
        ..
    } = *scope;
    let has_instance = scope.instance_url.is_some();
    if has_token && has_pat {
        ConfigurationState::Conflict
    } else if (has_pat || (has_token && has_email)) && has_instance {
        ConfigurationState::Configured
    } else if !has_email && !has_token && !has_pat && !has_instance {
        ConfigurationState::Missing
    } else {
        ConfigurationState::Incomplete
    }
}

/// Reports presence through an injected source, without resolving secrets.
/// Only the MCP server's tests use it.
#[cfg(all(test, feature = "mcp"))]
pub(crate) fn status_from(env: &impl EnvSource) -> AuthStatus {
    AuthStatus {
        scopes: vec![scope_status_from(env)],
    }
}

/// Classifies credential presence without reading files or executing helpers.
#[cfg(test)]
fn scope_status_from(env: &impl EnvSource) -> AtlassianScopeStatus {
    scope_status_with(env, allow_insecure_http(env))
}

/// Classifies credential presence without reading files or executing helpers,
/// with the [`ALLOW_INSECURE_HTTP_ENV`] opt-in already read, so its warning
/// about an unrecognised value is logged once.
///
/// [`ALLOW_INSECURE_HTTP_ENV`]: crate::atlassian::instance_url::ALLOW_INSECURE_HTTP_ENV
fn scope_status_with(env: &impl EnvSource, allow_insecure_http: bool) -> AtlassianScopeStatus {
    let (instance_url, instance_url_error) = env
        .var(ATLASSIAN_INSTANCE_URL)
        .filter(|v| !v.trim().is_empty())
        .map(|v| checked_instance_url(&v, allow_insecure_http))
        .unzip();
    let instance_url_error = instance_url_error.flatten();
    let has_email = env
        .var(ATLASSIAN_EMAIL)
        .is_some_and(|v| !v.trim().is_empty());
    let has_token = secret_var_is_set(env, ATLASSIAN_API_TOKEN);
    let has_pat = secret_var_is_set(env, ATLASSIAN_PAT);
    let auth_mode = match (has_token, has_pat) {
        (true, false) => Some(AuthMode::Basic),
        (false, true) => Some(AuthMode::Bearer),
        _ => None,
    };
    let mut scope = AtlassianScopeStatus {
        name: "default".to_string(),
        has_email,
        has_token,
        has_pat,
        auth_mode,
        configuration_state: ConfigurationState::Missing,
        instance_url,
        instance_source: None,
        instance_url_error,
    };
    scope.configuration_state = configuration_state(&scope);
    scope
}

/// Saves Atlassian credentials to `~/.jiraiya/settings.json`.
///
/// Reads the existing settings file, merges the new credential keys into
/// the active profile's `env` map (the base `env` when no profile is active
/// — issue #1116), and writes back. Preserves all other settings.
pub fn save_credentials(credentials: &AtlassianCredentials) -> Result<()> {
    save_credentials_to(
        &Settings::get_settings_path()?,
        active_profile_from(&SystemEnv).as_deref(),
        credentials,
    )
}

/// [`save_credentials`], writing to an explicit settings-file path and env
/// map (`profiles.<name>.env` when `profile` is `Some`, base `env` otherwise).
///
/// Tests inject a tempdir path and an explicit profile instead of mutating
/// `HOME` / `JIRAIYA_PROFILE` (issue #1030).
pub(crate) fn save_credentials_to(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    credentials: &AtlassianCredentials,
) -> Result<()> {
    credentials.auth.validate()?;
    if credentials.instance_url.trim().is_empty() {
        anyhow::bail!("Instance URL is required");
    }
    let instance_url =
        check_instance_url_to_save(settings_path, profile, &credentials.instance_url)?;
    let mut vars = vec![(ATLASSIAN_INSTANCE_URL, instance_url.as_str())];
    let remove = match &credentials.auth {
        AtlassianAuth::Basic { email, api_token } => {
            vars.extend([
                (ATLASSIAN_EMAIL, email.as_str()),
                (ATLASSIAN_API_TOKEN, api_token.expose_secret()),
            ]);
            vec![ATLASSIAN_PAT]
        }
        AtlassianAuth::Bearer { token } => {
            vars.push((ATLASSIAN_PAT, token.expose_secret()));
            vec![ATLASSIAN_EMAIL, ATLASSIAN_API_TOKEN]
        }
    };
    Settings::replace_env_vars_in(settings_path, profile, &vars, &remove)
}

/// Checks an instance URL about to be saved to `settings_path` with
/// [`validate_instance_url`], reading the `http://` opt-in from the process
/// environment and that file's `profile` (or base) `env` map, the same layers
/// the saved URL will later be loaded with.
pub(crate) fn check_instance_url_to_save(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    instance_url: &str,
) -> Result<String> {
    let settings = Settings::load_from_path(settings_path)?;
    let env = SettingsEnv::from_settings(settings, profile);
    validate_instance_url(instance_url, allow_insecure_http(&env))
}

/// Removes Atlassian credential keys from `~/.jiraiya/settings.json` — from
/// the active profile's `env` map when a profile is active, the base `env`
/// otherwise (issue #1116).
///
/// Leaves all other settings intact. Returns `true` if any Atlassian key was
/// present and removed, `false` when the targeted map was already free of
/// them (or the file did not exist).
pub fn remove_credentials() -> Result<bool> {
    remove_credentials_at(
        &Settings::get_settings_path()?,
        active_profile_from(&SystemEnv).as_deref(),
    )
}

/// [`remove_credentials`], operating on an explicit settings-file path and
/// env map (`profiles.<name>.env` when `profile` is `Some`, base `env`
/// otherwise).
///
/// Tests inject a tempdir path and an explicit profile instead of mutating
/// `HOME` / `JIRAIYA_PROFILE` (issue #1030).
pub(crate) fn remove_credentials_at(
    settings_path: &std::path::Path,
    profile: Option<&str>,
) -> Result<bool> {
    Settings::remove_env_vars_in(
        settings_path,
        profile,
        &[
            ATLASSIAN_INSTANCE_URL,
            ATLASSIAN_EMAIL,
            ATLASSIAN_API_TOKEN,
            ATLASSIAN_PAT,
        ],
    )
}

/// Crate-internal test utilities for code that calls [`load_credentials`] /
/// [`crate::cli::atlassian::helpers::create_client`]. Lives here because it
/// needs the credential constants and shares process-wide env state with
/// auth.rs's own tests — every consumer must serialise on
/// [`AUTH_ENV_MUTEX`] to avoid racing.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_util {
    use super::{
        ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_OVERRIDE_ENV,
        ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT,
    };
    use crate::atlassian::instance_url::ALLOW_INSECURE_HTTP_ENV;
    use crate::utils::settings::PROFILE_ENV_VAR;

    /// The `_FILE` and `_COMMAND` forms of the token variables, which count as
    /// a token just as the plain variables do, so a guard clears them too: a
    /// developer's exported helper must neither run nor complete a test's
    /// credentials.
    const SECRET_COMPANIONS: [&str; 4] = [
        "ATLASSIAN_API_TOKEN_FILE",
        "ATLASSIAN_API_TOKEN_COMMAND",
        "ATLASSIAN_PAT_FILE",
        "ATLASSIAN_PAT_COMMAND",
    ];

    /// Mutex shared by every test that mutates `HOME`, `JIRAIYA_PROFILE`, or
    /// the Atlassian credential env vars. Serialises those tests against each
    /// other so parallel execution doesn't race on process-wide env state.
    ///
    /// Aliases the crate-wide [`crate::test_support::HOME_ENV_MUTEX`] rather
    /// than declaring its own `Mutex<()>`, so Atlassian's HOME mutation also
    /// serialises against every other module's (the settings, CLI and MCP
    /// tests, …) — see that static's doc comment for why an independent mutex
    /// here provides no real exclusion.
    pub(crate) static AUTH_ENV_MUTEX: &std::sync::Mutex<()> = &crate::test_support::HOME_ENV_MUTEX;

    /// RAII guard: snapshots `HOME`, `JIRAIYA_PROFILE`, and every Atlassian
    /// credential env var on construction and restores them on drop.
    /// Concentrating the save/restore branches into one place (here) instead
    /// of inlining them in each test keeps coverage high — every test
    /// exercises the same guard drop path.
    pub(crate) struct EnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        snapshot: Vec<(&'static str, Option<String>)>,
    }

    impl EnvGuard {
        pub(crate) fn take() -> Self {
            let lock = AUTH_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let keys = [
                "HOME",
                PROFILE_ENV_VAR,
                ATLASSIAN_INSTANCE_URL,
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                ATLASSIAN_EMAIL,
                ATLASSIAN_API_TOKEN,
                ATLASSIAN_PAT,
                ALLOW_INSECURE_HTTP_ENV,
            ];
            let snapshot = keys
                .into_iter()
                .chain(SECRET_COMPANIONS)
                .map(|k| (k, std::env::var(k).ok()))
                .collect();
            Self {
                _lock: lock,
                snapshot,
            }
        }

        /// Clears the Atlassian credential env vars (with the token
        /// variables' `_FILE` and `_COMMAND` forms) plus `JIRAIYA_PROFILE`
        /// and points `HOME` at a fresh empty tempdir so `load_credentials()`
        /// returns `CredentialsNotFound` and settings writes target the base
        /// `env` map. Useful for testing the Err propagation path of code that
        /// calls `create_client()` and the `HOME`-resolving credential-write
        /// wrappers.
        pub(crate) fn clear_credentials(&self) -> tempfile::TempDir {
            let dir = {
                std::fs::create_dir_all("tmp").ok();
                tempfile::TempDir::new_in("tmp").unwrap()
            };
            std::env::set_var("HOME", dir.path());
            for key in [
                PROFILE_ENV_VAR,
                ATLASSIAN_INSTANCE_URL,
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                ATLASSIAN_EMAIL,
                ATLASSIAN_API_TOKEN,
                ATLASSIAN_PAT,
            ]
            .into_iter()
            .chain(SECRET_COMPANIONS)
            {
                std::env::remove_var(key);
            }
            dir
        }

        /// Sets the three Atlassian credential env vars to point at a wiremock
        /// (or any HTTP) endpoint. The matching `HOME` is replaced with a
        /// fresh tempdir so any `~/.jiraiya/settings.json` on the developer's
        /// machine does not bleed in.
        pub(crate) fn set_credentials(&self, instance_url: &str) -> tempfile::TempDir {
            let dir = {
                std::fs::create_dir_all("tmp").ok();
                tempfile::TempDir::new_in("tmp").unwrap()
            };
            std::env::set_var("HOME", dir.path());
            std::env::set_var(ATLASSIAN_INSTANCE_URL, instance_url);
            std::env::set_var(ATLASSIAN_EMAIL, "test@example.com");
            std::env::set_var(ATLASSIAN_API_TOKEN, "test-token");
            std::env::remove_var(ATLASSIAN_PAT);
            for key in SECRET_COMPANIONS {
                std::env::remove_var(key);
            }
            dir
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            for (k, v) in &self.snapshot {
                match v {
                    Some(val) => std::env::set_var(k, val),
                    None => std::env::remove_var(k),
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::fs;

    use super::*;

    #[test]
    fn save_and_read_credentials() {
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            tempfile::TempDir::new_in("tmp").unwrap()
        };
        let settings_path = temp_dir.path().join("settings.json");

        // Start with existing settings
        let existing = r#"{"env": {"SOME_KEY": "value"}}"#;
        fs::write(&settings_path, existing).unwrap();

        // Read it back as a value, add credentials, write
        let content = fs::read_to_string(&settings_path).unwrap();
        let mut val: serde_json::Value = serde_json::from_str(&content).unwrap();
        val["env"]["ATLASSIAN_INSTANCE_URL"] =
            serde_json::Value::String("https://test.atlassian.net".to_string());
        val["env"]["ATLASSIAN_EMAIL"] = serde_json::Value::String("user@example.com".to_string());
        val["env"]["ATLASSIAN_API_TOKEN"] = serde_json::Value::String("secret-token".to_string());
        let formatted = serde_json::to_string_pretty(&val).unwrap();
        fs::write(&settings_path, formatted).unwrap();

        // Verify existing keys are preserved
        let content = fs::read_to_string(&settings_path).unwrap();
        let val: serde_json::Value = serde_json::from_str(&content).unwrap();
        assert_eq!(val["env"]["SOME_KEY"], "value");
        assert_eq!(
            val["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://test.atlassian.net"
        );
        assert_eq!(val["env"]["ATLASSIAN_EMAIL"], "user@example.com");
        assert_eq!(val["env"]["ATLASSIAN_API_TOKEN"], "secret-token");
    }

    #[test]
    fn load_credentials_normalizes_trailing_slash() {
        // Test the trailing-slash normalization logic directly
        let url = "https://env.atlassian.net/";
        let normalized = url.trim_end_matches('/').to_string();
        assert_eq!(normalized, "https://env.atlassian.net");
    }

    #[test]
    fn constant_key_names() {
        assert_eq!(ATLASSIAN_INSTANCE_URL, "ATLASSIAN_INSTANCE_URL");
        assert_eq!(ATLASSIAN_EMAIL, "ATLASSIAN_EMAIL");
        assert_eq!(ATLASSIAN_API_TOKEN, "ATLASSIAN_API_TOKEN");
    }

    #[test]
    fn credentials_struct_clone_and_debug() {
        let creds = AtlassianCredentials {
            instance_url: "https://org.atlassian.net".to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "user@test.com".to_string(),
                api_token: "super-sekret-api-token-value".into(),
            },
        };
        let cloned = creds.clone();
        assert_eq!(cloned.instance_url, creds.instance_url);
        assert_eq!(cloned.auth, creds.auth);
        // Debug must never print the token value (#1131).
        let debug = format!("{creds:?}");
        assert!(debug.contains("AtlassianCredentials"));
        assert!(
            !debug.contains("super-sekret-api-token-value"),
            "leaked token: {debug}"
        );
        assert!(debug.contains("api_token: <redacted>"));
    }

    use super::test_util::EnvGuard;

    fn with_empty_home(guard: &EnvGuard) -> tempfile::TempDir {
        guard.clear_credentials()
    }

    #[test]
    fn status_reports_all_false_when_nothing_configured() {
        let guard = EnvGuard::take();
        let _dir = with_empty_home(&guard);

        let status = status();
        assert_eq!(status.scopes.len(), 1);
        let scope = &status.scopes[0];
        assert_eq!(scope.name, "default");
        assert!(!scope.has_email);
        assert!(!scope.has_token);
        assert_eq!(scope.instance_url, None);
    }

    #[test]
    fn status_reports_presence_flags_from_settings_without_leaking_secrets() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);
        let omni_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&omni_dir).unwrap();
        fs::write(
            omni_dir.join("settings.json"),
            r#"{"env":{
                "ATLASSIAN_INSTANCE_URL":"https://status.atlassian.net/",
                "ATLASSIAN_EMAIL":"person@example.com",
                "ATLASSIAN_API_TOKEN":"sekret-do-not-leak"
            }}"#,
        )
        .unwrap();

        let status = status();
        assert_eq!(status.scopes.len(), 1);
        let scope = &status.scopes[0];
        assert!(scope.has_email);
        assert!(scope.has_token);
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://status.atlassian.net")
        );

        let yaml = serde_norway::to_string(&status).unwrap();
        assert!(!yaml.contains("sekret-do-not-leak"), "leaked token: {yaml}");
        assert!(!yaml.contains("person@example.com"), "leaked email: {yaml}");
    }

    #[test]
    fn status_returns_instance_url_from_env_without_trailing_slash() {
        let guard = EnvGuard::take();
        let _dir = with_empty_home(&guard);
        std::env::set_var(ATLASSIAN_INSTANCE_URL, "https://env.atlassian.net/");

        let status = status();
        let scope = &status.scopes[0];
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://env.atlassian.net")
        );
        assert!(!scope.has_email);
        assert!(!scope.has_token);
    }

    /// The production wrapper resolves `~/.jiraiya/settings.json` from
    /// `HOME`, which `dirs::home_dir()` reads internally — so this one test
    /// must redirect `HOME` (under the shared [`EnvGuard`]). Every other save
    /// test injects a path into `save_credentials_to` instead (issue #1030).
    #[test]
    fn save_credentials_resolves_default_settings_path() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);

        let creds = AtlassianCredentials {
            instance_url: "https://wrapper.atlassian.net".to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "wrapper@example.com".to_string(),
                api_token: "wrapper-token".into(),
            },
        };
        save_credentials(&creds).unwrap();

        let settings_path = dir.path().join(".jiraiya").join("settings.json");
        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(val["env"]["ATLASSIAN_EMAIL"], "wrapper@example.com");
    }

    /// The `remove_credentials()` wrapper resolves the settings path from
    /// `HOME` and the profile from the environment; every other removal test
    /// injects both into `remove_credentials_at` (issue #1030).
    #[test]
    fn remove_credentials_resolves_default_settings_path() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);

        let creds = AtlassianCredentials {
            instance_url: "https://wrapper.atlassian.net".to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "wrapper@example.com".to_string(),
                api_token: "wrapper-token".into(),
            },
        };
        save_credentials(&creds).unwrap();

        // Present → removed.
        assert!(remove_credentials().unwrap());

        let settings_path = dir.path().join(".jiraiya").join("settings.json");
        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert!(val["env"].get(ATLASSIAN_EMAIL).is_none());
        assert!(val["env"].get(ATLASSIAN_API_TOKEN).is_none());

        // Idempotent: nothing left to remove.
        assert!(!remove_credentials().unwrap());
    }

    /// Save against injected settings-file paths — no `HOME` mutation, so the
    /// test needs no lock (issue #1030). Covers fresh-file creation and
    /// merge-with-existing.
    #[test]
    fn save_credentials_creates_and_preserves() {
        // ── Part 1: creates file from scratch ──────────────────────
        {
            let temp_dir = {
                std::fs::create_dir_all("tmp").ok();
                tempfile::TempDir::new_in("tmp").unwrap()
            };
            let settings_path = temp_dir.path().join(".jiraiya").join("settings.json");

            let creds = AtlassianCredentials {
                instance_url: "https://save.atlassian.net".to_string(),
                auth: crate::atlassian::auth::AtlassianAuth::Basic {
                    email: "save@example.com".to_string(),
                    api_token: "save-token".into(),
                },
            };
            save_credentials_to(&settings_path, None, &creds).unwrap();

            assert!(settings_path.exists());
            let content = fs::read_to_string(&settings_path).unwrap();
            let val: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert_eq!(
                val["env"]["ATLASSIAN_INSTANCE_URL"],
                "https://save.atlassian.net"
            );
            assert_eq!(val["env"]["ATLASSIAN_EMAIL"], "save@example.com");
            assert_eq!(val["env"]["ATLASSIAN_API_TOKEN"], "save-token");

            // The credential store is created owner-only (issue #1128).
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(&settings_path).unwrap().permissions().mode();
                assert_eq!(mode & 0o777, 0o600);
            }
        }

        // ── Part 2: preserves existing keys ────────────────────────
        {
            let temp_dir = {
                std::fs::create_dir_all("tmp").ok();
                tempfile::TempDir::new_in("tmp").unwrap()
            };
            let omni_dir = temp_dir.path().join(".jiraiya");
            fs::create_dir_all(&omni_dir).unwrap();
            let settings_path = omni_dir.join("settings.json");
            fs::write(
                &settings_path,
                r#"{"env": {"OTHER_KEY": "keep_me"}, "extra": true}"#,
            )
            .unwrap();

            let creds = AtlassianCredentials {
                instance_url: "https://org.atlassian.net".to_string(),
                auth: crate::atlassian::auth::AtlassianAuth::Basic {
                    email: "user@test.com".to_string(),
                    api_token: "token".into(),
                },
            };
            save_credentials_to(&settings_path, None, &creds).unwrap();

            let content = fs::read_to_string(&settings_path).unwrap();
            let val: serde_json::Value = serde_json::from_str(&content).unwrap();
            assert_eq!(val["env"]["OTHER_KEY"], "keep_me");
            assert_eq!(val["extra"], true);
            assert_eq!(
                val["env"]["ATLASSIAN_INSTANCE_URL"],
                "https://org.atlassian.net"
            );
        }
    }

    /// A profile-targeted save lands under `profiles.<name>.env` — where the
    /// profile-aware read side will find it — and leaves the base `env`
    /// untouched (issue #1116).
    #[test]
    fn save_credentials_to_profile_writes_into_profile_env() {
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            tempfile::TempDir::new_in("tmp").unwrap()
        };
        let omni_dir = temp_dir.path().join(".jiraiya");
        fs::create_dir_all(&omni_dir).unwrap();
        let settings_path = omni_dir.join("settings.json");
        fs::write(&settings_path, r#"{"env": {"OTHER_KEY": "keep_me"}}"#).unwrap();

        let creds = AtlassianCredentials {
            instance_url: "https://work.atlassian.net".to_string(),
            auth: crate::atlassian::auth::AtlassianAuth::Basic {
                email: "work@example.com".to_string(),
                api_token: "work-token".into(),
            },
        };
        save_credentials_to(&settings_path, Some("work"), &creds).unwrap();

        let val: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(
            val["profiles"]["work"]["env"]["ATLASSIAN_EMAIL"],
            "work@example.com"
        );
        assert_eq!(
            val["profiles"]["work"]["env"]["ATLASSIAN_INSTANCE_URL"],
            "https://work.atlassian.net"
        );
        assert!(val["env"].get("ATLASSIAN_EMAIL").is_none());
        assert_eq!(val["env"]["OTHER_KEY"], "keep_me");
    }

    #[test]
    fn load_credentials_with_instance_override_supplies_instance_url() {
        // The override lets a caller (e.g. `jira create --instance`) target an
        // instance even when ATLASSIAN_INSTANCE_URL is unset, as long as email
        // and token are present. The trailing slash is normalized.
        let guard = EnvGuard::take();
        let _dir = with_empty_home(&guard);
        std::env::set_var(ATLASSIAN_EMAIL, "person@example.com");
        std::env::set_var(ATLASSIAN_API_TOKEN, "token");

        let creds =
            load_credentials_with_instance(Some("https://override.atlassian.net/")).unwrap();
        assert_eq!(creds.instance_url, "https://override.atlassian.net");
        assert!(
            matches!(&creds.auth, AtlassianAuth::Basic { email, .. } if email == "person@example.com")
        );
        assert!(
            matches!(&creds.auth, AtlassianAuth::Basic { api_token, .. } if api_token.expose_secret() == "token")
        );
    }

    #[test]
    fn load_credentials_with_instance_none_requires_env_instance() {
        // Without an override and without ATLASSIAN_INSTANCE_URL configured,
        // resolution fails just like load_credentials() does today.
        let guard = EnvGuard::take();
        let _dir = with_empty_home(&guard);
        std::env::set_var(ATLASSIAN_EMAIL, "person@example.com");
        std::env::set_var(ATLASSIAN_API_TOKEN, "token");

        assert!(load_credentials_with_instance(None).is_err());
    }

    #[test]
    fn status_reports_the_instance_requests_go_to_and_its_source() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);
        let settings = dir.path().join(".jiraiya");
        std::fs::create_dir_all(&settings).unwrap();
        std::fs::write(
            settings.join("settings.json"),
            r#"{"env":{"ATLASSIAN_INSTANCE_URL":"https://saved.atlassian.net/",
                       "ATLASSIAN_EMAIL":"person@example.com",
                       "ATLASSIAN_API_TOKEN":"token"}}"#,
        )
        .unwrap();
        let reported = || {
            let scope = status().scopes.remove(0);
            (
                scope.instance_url.unwrap(),
                scope.instance_source.unwrap(),
                scope.configuration_state,
            )
        };

        let (url, source, _) = reported();
        assert_eq!(url, "https://saved.atlassian.net");
        assert_eq!(
            source,
            "ATLASSIAN_INSTANCE_URL from the env map in $HOME/.jiraiya/settings.json"
        );

        std::env::set_var(ATLASSIAN_INSTANCE_URL, "https://shell.atlassian.net");
        let (url, source, _) = reported();
        assert_eq!(url, "https://shell.atlassian.net");
        assert!(
            source.starts_with("ATLASSIAN_INSTANCE_URL from process environment"),
            "{source}"
        );

        // A blank override is ignored, as it is when credentials are loaded.
        std::env::set_var(ATLASSIAN_INSTANCE_OVERRIDE_ENV, " ");
        assert_eq!(reported().0, "https://shell.atlassian.net");

        std::env::set_var(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://flag.atlassian.net/",
        );
        let (url, source, state) = reported();
        assert_eq!(url, "https://flag.atlassian.net");
        assert_eq!(url, load_credentials().unwrap().instance_url);
        assert_eq!(source, "JIRAIYA_INSTANCE");
        assert_eq!(state, ConfigurationState::Configured);
    }

    #[test]
    fn an_instance_override_completes_a_configuration_that_has_no_instance() {
        let env = MapEnv::new().with(ATLASSIAN_PAT, "pat");
        let mut scope = scope_status_from(&env);
        assert_eq!(scope.configuration_state, ConfigurationState::Incomplete);
        assert_eq!(scope.instance_source, None);

        apply_effective_instance(&mut scope, None, None, false);
        assert_eq!(scope.instance_url, None);
        assert_eq!(scope.instance_source, None);

        apply_effective_instance(&mut scope, Some("https://flag.example"), None, false);
        assert_eq!(scope.configuration_state, ConfigurationState::Configured);
    }

    #[test]
    fn load_credentials_honours_instance_override_env() {
        // The global `--instance` flag (exported as JIRAIYA_INSTANCE)
        // overrides the instance for every command, even with no configured
        // ATLASSIAN_INSTANCE_URL (#1117). A blank value is ignored.
        let guard = EnvGuard::take();
        let _dir = with_empty_home(&guard);
        std::env::set_var(ATLASSIAN_EMAIL, "person@example.com");
        std::env::set_var(ATLASSIAN_API_TOKEN, "token");

        // Blank → ignored → falls back to the (absent) configured instance.
        std::env::set_var(ATLASSIAN_INSTANCE_OVERRIDE_ENV, "  ");
        assert!(load_credentials().is_err());

        // Set → used verbatim (trailing slash normalized).
        std::env::set_var(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://flag.atlassian.net/",
        );
        let creds = load_credentials().unwrap();
        assert_eq!(creds.instance_url, "https://flag.atlassian.net");
        assert!(
            matches!(&creds.auth, AtlassianAuth::Basic { email, .. } if email == "person@example.com")
        );
    }
    use crate::test_support::env::{secret_file, MapEnv};

    fn pat_env() -> MapEnv {
        MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://self.example/jira/")
            .with(ATLASSIAN_PAT, "private-pat")
    }

    #[test]
    fn pat_loads_without_email_and_is_redacted() {
        let creds = load_credentials_from(&pat_env(), None, None).unwrap();
        assert_eq!(creds.instance_url, "https://self.example/jira");
        assert_eq!(creds.auth.mode(), AuthMode::Bearer);
        assert!(!format!("{creds:?}").contains("private-pat"));
        let scope = scope_status_from(&pat_env().with(ATLASSIAN_EMAIL, "leftover@example.com"));
        assert_eq!(scope.configuration_state, ConfigurationState::Configured);
        assert_eq!(scope.auth_mode, Some(AuthMode::Bearer));
        let yaml = serde_norway::to_string(&scope).unwrap();
        assert!(yaml.contains("has_pat: true"));
        assert!(!yaml.contains("private-pat"));
        assert!(!yaml.contains("leftover@example.com"));
    }

    #[test]
    fn token_conflict_precedes_secret_resolution() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://self.example")
            .with("ATLASSIAN_PAT_COMMAND", "/does/not/exist")
            .with("ATLASSIAN_API_TOKEN_FILE", "/does/not/exist");
        let scope = scope_status_from(&env);
        assert_eq!(scope.configuration_state, ConfigurationState::Conflict);
        assert_eq!(scope.auth_mode, None);
        let err = load_credentials_from(&env, None, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("conflict"));
        assert!(!err.contains("/does/not/exist"));
    }

    #[test]
    fn presence_status_does_not_resolve_sources() {
        for key in ["ATLASSIAN_PAT_FILE", "ATLASSIAN_PAT_COMMAND"] {
            let env = MapEnv::new()
                .with(ATLASSIAN_INSTANCE_URL, "https://self.example")
                .with(key, "/does/not/exist");
            assert_eq!(
                scope_status_from(&env).configuration_state,
                ConfigurationState::Configured
            );
        }
        assert_eq!(
            scope_status_from(&MapEnv::new()).configuration_state,
            ConfigurationState::Missing
        );
        assert_eq!(
            scope_status_from(&MapEnv::new().with(ATLASSIAN_PAT, "pat")).configuration_state,
            ConfigurationState::Incomplete
        );
    }

    #[test]
    fn pat_file_and_helper_use_secret_resolver() {
        let (_dir, path) = secret_file("file-pat\n");
        let env = MapEnv::new().with("ATLASSIAN_PAT_FILE", &path);
        let creds =
            load_credentials_from(&env, None, Some("https://self.example/confluence/")).unwrap();
        assert!(
            matches!(creds.auth, AtlassianAuth::Bearer { token } if token.expose_secret() == "file-pat")
        );
        // The printf helper is Unix-specific; the file-source case above is portable.
        #[cfg(unix)]
        {
            let env = MapEnv::new().with("ATLASSIAN_PAT_COMMAND", "/usr/bin/printf helper-pat");
            let creds = load_credentials_from(&env, None, Some("https://self.example")).unwrap();
            assert!(
                matches!(creds.auth, AtlassianAuth::Bearer { token } if token.expose_secret() == "helper-pat")
            );
        }
    }

    #[test]
    fn invalid_and_missing_credentials_do_not_fall_back() {
        for token in [" ", "pat\r\nInjected: yes"] {
            let env = MapEnv::new().with(ATLASSIAN_PAT, token);
            let err = load_credentials_from(&env, None, Some("https://self.example")).unwrap_err();
            if !token.trim().is_empty() {
                assert!(!err.to_string().contains(token));
            }
        }
        let env = MapEnv::new().with(ATLASSIAN_API_TOKEN, "cloud-token");
        assert!(load_credentials_from(&env, None, Some("https://self.example")).is_err());
        assert!(load_credentials_from(&MapEnv::new(), None, Some("https://self.example")).is_err());
        assert!(load_credentials_from(&pat_env(), None, Some(" ")).is_err());
        let env = MapEnv::new()
            .with(ATLASSIAN_PAT, "pat")
            .with("ATLASSIAN_PAT_FILE", "/missing");
        assert!(load_credentials_from(&env, None, Some("https://self.example")).is_err());
    }

    struct Layered<'a> {
        settings: &'a Settings,
        raw: MapEnv,
        profile: Option<&'a str>,
    }
    impl EnvSource for Layered<'_> {
        fn var(&self, key: &str) -> Option<String> {
            self.settings.resolve_with(&self.raw, self.profile, key)
        }
        fn var_triple(
            &self,
            key: &str,
            file: &str,
            command: &str,
        ) -> crate::utils::env::SecretTriple {
            self.settings
                .resolve_triple_with(&self.raw, self.profile, key, file, command)
        }
    }

    #[test]
    fn pat_profiles_are_isolated_and_process_source_wins() {
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "env": {"ATLASSIAN_EMAIL": "base@example.com", "ATLASSIAN_API_TOKEN": "base-token"},
            "profiles": {"work": {"env": {"ATLASSIAN_PAT": "profile-pat"}}}
        }))
        .unwrap();
        let source = Layered {
            settings: &settings,
            raw: MapEnv::new(),
            profile: Some("work"),
        };
        let creds = load_credentials_from(&source, None, Some("https://self.example")).unwrap();
        assert!(
            matches!(creds.auth, AtlassianAuth::Bearer { token } if token.expose_secret() == "profile-pat")
        );
        let source = Layered {
            raw: MapEnv::new().with(ATLASSIAN_PAT, "process-pat"),
            ..source
        };
        let creds = load_credentials_from(&source, None, Some("https://self.example")).unwrap();
        assert!(
            matches!(creds.auth, AtlassianAuth::Bearer { token } if token.expose_secret() == "process-pat")
        );
    }

    #[test]
    fn mode_switch_and_logout_remove_obsolete_sources_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let initial = serde_json::json!({"unknown": true, "env": {"KEEP": "base"}, "profiles": {
            "work": {"env": {"KEEP": "work", "ATLASSIAN_EMAIL": "old@example.com",
                "ATLASSIAN_API_TOKEN_FILE": "/old-file", "ATLASSIAN_API_TOKEN_COMMAND": "old-helper"}},
            "other": {"env": {"ATLASSIAN_PAT": "other-pat"}}
        }});
        fs::write(&path, initial.to_string()).unwrap();
        let creds = AtlassianCredentials {
            instance_url: "https://self.example".into(),
            auth: AtlassianAuth::Bearer {
                token: "new-pat".into(),
            },
        };
        save_credentials_to(&path, Some("work"), &creds).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let env = &saved["profiles"]["work"]["env"];
        assert_eq!(env[ATLASSIAN_PAT], "new-pat");
        for key in [
            ATLASSIAN_EMAIL,
            ATLASSIAN_API_TOKEN,
            "ATLASSIAN_API_TOKEN_FILE",
            "ATLASSIAN_API_TOKEN_COMMAND",
        ] {
            assert!(env.get(key).is_none());
        }
        assert_eq!(saved["env"], initial["env"]);
        assert_eq!(saved["profiles"]["other"], initial["profiles"]["other"]);
        assert_eq!(saved["unknown"], true);
        let creds = AtlassianCredentials {
            instance_url: "https://cloud.example".into(),
            auth: AtlassianAuth::Basic {
                email: "me@example.com".into(),
                api_token: "cloud-token".into(),
            },
        };
        save_credentials_to(&path, Some("work"), &creds).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(saved["profiles"]["work"]["env"]
            .get(ATLASSIAN_PAT)
            .is_none());
        assert!(remove_credentials_at(&path, Some("work")).unwrap());
        assert!(!remove_credentials_at(&path, Some("work")).unwrap());
    }

    #[test]
    fn selected_helper_refusal_leaves_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let initial = r#"{"env":{"ATLASSIAN_PAT_COMMAND":"helper","ATLASSIAN_API_TOKEN":"old"}}"#;
        fs::write(&path, initial).unwrap();
        let creds = AtlassianCredentials {
            instance_url: "https://self.example".into(),
            auth: AtlassianAuth::Bearer {
                token: "new-pat".into(),
            },
        };
        assert!(save_credentials_to(&path, None, &creds).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), initial);
    }

    // ── Instance URL validation (#154) ──

    use crate::atlassian::instance_url::ALLOW_INSECURE_HTTP_ENV;

    fn basic_env(instance_url: &str) -> MapEnv {
        MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, instance_url)
            .with(ATLASSIAN_EMAIL, "me@example.com")
            .with(ATLASSIAN_API_TOKEN, "token")
    }

    fn load_error(env: &MapEnv, instance_override: Option<&str>) -> String {
        load_credentials_from(env, None, instance_override)
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn loading_refuses_an_instance_url_from_any_source() {
        // Configured (environment or settings) URL.
        let msg = load_error(&basic_env("example.atlassian.net"), None);
        assert!(msg.contains("use `https://example.atlassian.net`"), "{msg}");
        let msg = load_error(
            &basic_env("https://example.atlassian.net/jira/software/projects"),
            None,
        );
        assert!(
            msg.contains("has a path (`/jira/software/projects`)"),
            "{msg}"
        );
        // `--instance` / JIRAIYA_INSTANCE override.
        let msg = load_error(
            &basic_env("https://example.atlassian.net"),
            Some("http://jira.internal"),
        );
        assert!(msg.contains("unencrypted"), "{msg}");
        // Never a credential in the message.
        assert!(!msg.contains("me@example.com"), "{msg}");
    }

    #[test]
    fn a_refused_instance_url_runs_no_secret_helper() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "example.atlassian.net")
            .with("ATLASSIAN_PAT_COMMAND", "/does/not/exist");
        let msg = load_error(&env, None);
        assert!(msg.contains("does not start with https://"), "{msg}");
        assert!(!msg.contains("/does/not/exist"), "{msg}");
    }

    #[test]
    fn status_shows_the_instance_url_requests_use() {
        let scope = scope_status_from(&basic_env(" https://Org.atlassian.net/ "));
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://org.atlassian.net")
        );
        assert_eq!(scope.instance_url_error, None);
        // A refused one is shown as given, trimmed.
        let scope = scope_status_from(&basic_env(" example.atlassian.net/ "));
        assert_eq!(scope.instance_url.as_deref(), Some("example.atlassian.net"));
        assert!(scope.instance_url_error.is_some());
    }

    #[test]
    fn loading_honours_the_insecure_http_opt_in_from_the_env_source() {
        let env = pat_env()
            .with(ATLASSIAN_INSTANCE_URL, "http://jira.internal:8080/jira/")
            .with(ALLOW_INSECURE_HTTP_ENV, "1");
        let creds = load_credentials_from(&env, None, None).unwrap();
        assert_eq!(creds.instance_url, "http://jira.internal:8080/jira");
        // Never for Atlassian Cloud.
        let env = env.with(ATLASSIAN_INSTANCE_URL, "http://example.atlassian.net");
        assert!(load_error(&env, None).contains("unencrypted"));
        // A loopback mock server needs no opt-in.
        let creds =
            load_credentials_from(&basic_env("http://127.0.0.1:4321/"), None, None).unwrap();
        assert_eq!(creds.instance_url, "http://127.0.0.1:4321");
    }

    #[test]
    fn status_reports_an_invalid_instance_url_without_failing() {
        let scope = scope_status_from(&basic_env("example.atlassian.net"));
        assert_eq!(scope.configuration_state, ConfigurationState::Configured);
        let error = scope.instance_url_error.clone().unwrap();
        assert!(error.contains("does not start with https://"), "{error}");
        let json = serde_json::to_value(&scope).unwrap();
        assert_eq!(json["instance_url_error"], error.as_str());

        let scope = scope_status_from(&basic_env("https://example.atlassian.net"));
        assert_eq!(scope.instance_url_error, None);
        let json = serde_json::to_value(&scope).unwrap();
        assert!(json.get("instance_url_error").is_none());

        // An override replaces the configured URL's verdict with its own.
        let mut scope = scope_status_from(&basic_env("example.atlassian.net"));
        apply_effective_instance(&mut scope, Some("https://flag.atlassian.net"), None, false);
        assert_eq!(scope.instance_url_error, None);
        apply_effective_instance(&mut scope, Some("http://jira.internal"), None, false);
        assert!(scope.instance_url_error.unwrap().contains("unencrypted"));
        let mut scope = scope_status_from(&basic_env("https://example.atlassian.net"));
        apply_effective_instance(&mut scope, Some("http://jira.internal"), None, true);
        assert_eq!(scope.instance_url_error, None);
    }

    #[test]
    fn saving_refuses_an_invalid_instance_url_and_writes_nothing() {
        let guard = EnvGuard::take();
        std::env::remove_var(ALLOW_INSECURE_HTTP_ENV);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let initial = r#"{"env":{"OTHER":"kept"}}"#;
        fs::write(&path, initial).unwrap();
        for url in [
            "example.atlassian.net",
            "https://example.atlassian.net/wiki/spaces/ENG",
            "http://example.atlassian.net",
            "http://jira.internal",
        ] {
            let creds = AtlassianCredentials {
                instance_url: url.into(),
                auth: AtlassianAuth::Bearer {
                    token: "new-pat".into(),
                },
            };
            assert!(save_credentials_to(&path, None, &creds).is_err(), "{url}");
            assert_eq!(fs::read_to_string(&path).unwrap(), initial, "{url}");
        }
        drop(guard);
    }

    #[test]
    fn saving_honours_the_opt_in_of_the_target_profile_and_trims_the_url() {
        let guard = EnvGuard::take();
        std::env::remove_var(ALLOW_INSECURE_HTTP_ENV);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"profiles":{"dc":{"env":{"JIRAIYA_ALLOW_INSECURE_HTTP":"1"}}}}"#,
        )
        .unwrap();
        let creds = AtlassianCredentials {
            instance_url: " http://jira.internal/jira/ ".into(),
            auth: AtlassianAuth::Bearer {
                token: "new-pat".into(),
            },
        };
        // The opt-in is in profile `dc` only.
        assert!(save_credentials_to(&path, None, &creds).is_err());
        save_credentials_to(&path, Some("dc"), &creds).unwrap();
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["profiles"]["dc"]["env"][ATLASSIAN_INSTANCE_URL],
            "http://jira.internal/jira"
        );
        drop(guard);
    }

    // ── Missing credentials (#159) ──

    const TOKEN_MISSING: &str = "ATLASSIAN_API_TOKEN (or ATLASSIAN_API_TOKEN_FILE or \
                                 ATLASSIAN_API_TOKEN_COMMAND)";
    const AUTH_MISSING: &str = "ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN (Cloud), or \
                                ATLASSIAN_PAT (Server and Data Center)";

    /// The `Missing:` list of the error `load_credentials_from` returns.
    fn missing_in(env: &MapEnv, instance_override: Option<&str>) -> String {
        let msg = load_credentials_from(env, None, instance_override)
            .unwrap_err()
            .to_string();
        let start = msg.find("Missing: ").expect(&msg) + "Missing: ".len();
        let end = msg.find(". Looked in").expect(&msg);
        msg[start..end].to_string()
    }

    #[test]
    fn a_missing_credential_is_named_by_its_variables() {
        let url = "https://example.atlassian.net";
        let instance = MapEnv::new().with(ATLASSIAN_INSTANCE_URL, url);
        let cases = [
            (
                MapEnv::new(),
                None,
                format!("ATLASSIAN_INSTANCE_URL; {AUTH_MISSING}"),
            ),
            (instance.clone(), None, AUTH_MISSING.to_string()),
            (
                instance.clone().with(ATLASSIAN_EMAIL, "me@example.com"),
                None,
                TOKEN_MISSING.to_string(),
            ),
            (
                instance.clone().with(ATLASSIAN_API_TOKEN, "token"),
                None,
                "ATLASSIAN_EMAIL".to_string(),
            ),
            (
                // A token from a file counts as set without being read.
                instance.with("ATLASSIAN_API_TOKEN_FILE", "/does/not/exist"),
                None,
                "ATLASSIAN_EMAIL".to_string(),
            ),
            (
                MapEnv::new()
                    .with(ATLASSIAN_EMAIL, "me@example.com")
                    .with(ATLASSIAN_API_TOKEN, "token"),
                None,
                "ATLASSIAN_INSTANCE_URL".to_string(),
            ),
            (
                MapEnv::new().with(ATLASSIAN_PAT, "pat"),
                None,
                "ATLASSIAN_INSTANCE_URL".to_string(),
            ),
            (
                MapEnv::new().with(ATLASSIAN_EMAIL, "me@example.com"),
                Some(url),
                TOKEN_MISSING.to_string(),
            ),
        ];
        for (env, instance_override, expected) in cases {
            assert_eq!(missing_in(&env, instance_override), expected, "{env:?}");
        }
    }

    #[test]
    fn the_missing_credentials_error_says_whether_anything_was_set() {
        let msg = load_error(&MapEnv::new(), None);
        assert!(
            msg.starts_with("Atlassian credentials not configured. Missing:"),
            "{msg}"
        );
        // An instance from `--instance` is something.
        let msg = load_error(&MapEnv::new(), Some("https://example.atlassian.net"));
        assert!(
            msg.starts_with("Atlassian credentials are incomplete. Missing:"),
            "{msg}"
        );
    }

    #[test]
    fn the_missing_credentials_error_never_shows_a_value() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://secret-site.atlassian.net")
            .with("ATLASSIAN_API_TOKEN_COMMAND", "/opt/helper --vault work");
        let msg = load_error(&env, None);
        assert!(msg.contains("Missing: ATLASSIAN_EMAIL."), "{msg}");
        assert!(!msg.contains("secret-site"), "{msg}");
        assert!(!msg.contains("/opt/helper"), "{msg}");
    }

    #[test]
    fn the_missing_credentials_error_names_the_profile_map_and_its_login() {
        // The issue's first reproduction: profile `work` has the instance URL
        // and email but no token; the base map's token is not read.
        let settings: Settings = serde_json::from_value(serde_json::json!({
            "env": {"ATLASSIAN_API_TOKEN": "base-token"},
            "profiles": {"work": {"env": {
                "ATLASSIAN_INSTANCE_URL": "https://example.atlassian.net",
                "ATLASSIAN_EMAIL": "me@example.com"
            }}}
        }))
        .unwrap();
        let source = Layered {
            settings: &settings,
            raw: MapEnv::new(),
            profile: Some("work"),
        };
        let msg = load_credentials_from(&source, Some("work"), None)
            .unwrap_err()
            .to_string();
        assert_eq!(
            msg,
            format!(
                "Atlassian credentials are incomplete. Missing: {TOKEN_MISSING}. Looked in the \
                 process environment and the profile 'work' env map in \
                 $HOME/.jiraiya/settings.json (a profile does not read the base env map). Run \
                 `jiraiya --profile work auth login`"
            )
        );
        assert!(!msg.contains("base-token"), "{msg}");
    }

    #[test]
    fn a_refused_instance_url_is_reported_before_a_missing_credential() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "example.atlassian.net")
            .with(ATLASSIAN_EMAIL, "me@example.com");
        let msg = load_error(&env, None);
        assert!(msg.contains("does not start with https://"), "{msg}");
        assert!(!msg.contains("Missing:"), "{msg}");
    }

    /// The whole path the CLI and MCP server take, with `--profile work`
    /// (exported as `JIRAIYA_PROFILE`) and a temporary `HOME`.
    #[test]
    fn load_credentials_names_the_active_profile_from_the_environment() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);
        let jiraiya_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&jiraiya_dir).unwrap();
        fs::write(
            jiraiya_dir.join("settings.json"),
            r#"{"profiles":{"work":{"env":{
                "ATLASSIAN_INSTANCE_URL":"https://example.atlassian.net",
                "ATLASSIAN_EMAIL":"me@example.com"}}}}"#,
        )
        .unwrap();
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "work");

        let msg = load_credentials().unwrap_err().to_string();
        assert!(msg.contains(&format!("Missing: {TOKEN_MISSING}.")), "{msg}");
        assert!(msg.contains("the profile 'work' env map"), "{msg}");
        assert!(
            msg.ends_with("Run `jiraiya --profile work auth login`"),
            "{msg}"
        );

        // The issue's second reproduction: no profile, the instance URL and
        // email exported, nothing in settings.json.
        std::env::remove_var(crate::utils::settings::PROFILE_ENV_VAR);
        std::env::set_var(ATLASSIAN_INSTANCE_URL, "https://example.atlassian.net");
        std::env::set_var(ATLASSIAN_EMAIL, "me@example.com");
        let msg = load_credentials().unwrap_err().to_string();
        assert_eq!(
            msg,
            format!(
                "Atlassian credentials are incomplete. Missing: {TOKEN_MISSING}. Looked in the \
                 process environment and the env map in $HOME/.jiraiya/settings.json. Run \
                 `jiraiya auth login`"
            )
        );
        drop(guard);
    }

    #[test]
    fn an_unknown_profile_is_named_instead_of_a_login_for_it() {
        let guard = EnvGuard::take();
        let dir = with_empty_home(&guard);
        let jiraiya_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&jiraiya_dir).unwrap();
        fs::write(
            jiraiya_dir.join("settings.json"),
            r#"{"profiles":{"work":{"env":{}}}}"#,
        )
        .unwrap();
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "wrok");
        let msg = load_credentials().unwrap_err().to_string();
        assert_eq!(msg, "unknown profile 'wrok'; known profiles: work");

        // Credentials from the process environment still load: only the
        // missing-credentials error consults the profile list.
        std::env::set_var(ATLASSIAN_INSTANCE_URL, "https://example.atlassian.net");
        std::env::set_var(ATLASSIAN_PAT, "pat");
        assert!(load_credentials().is_ok());
        drop(guard);
    }
}
