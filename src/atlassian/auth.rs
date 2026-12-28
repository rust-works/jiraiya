//! Atlassian credential management.
//!
//! Loads and saves Atlassian Basic and Bearer credentials from/to the
//! `~/.jiraiya/settings.json` file — the active profile's `env` map when a
//! profile is selected, the base `env` map otherwise (issue #1116).

use anyhow::Result;
use serde::Serialize;

use crate::atlassian::error::AtlassianError;
use crate::atlassian::instance_url::{
    allow_insecure_http, is_cloud_url, validate_instance_url, ALLOW_INSECURE_HTTP_ENV,
};
use crate::atlassian::oauth::{self, store as oauth_store, OAuthCredentials};
use crate::atlassian::pasted_url;
use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret::Secret;
use crate::utils::secret_env::{secret_var, secret_var_is_set, secret_vars_set};
use crate::utils::settings::{
    active_profile_from, EnvValueSource, Settings, SettingsEnv, SettingsLock, PROFILE_ENV_VAR,
};
use crate::utils::terminal;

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
    /// Cloud OAuth 2.0 (3LO) login made with `jiraiya login`.
    OAuth(Box<OAuthCredentials>),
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
    /// An OAuth 2.0 login. Not a choice of `auth login --auth-mode`: it is made
    /// with `jiraiya login`.
    #[value(skip)]
    #[serde(rename = "oauth")]
    OAuth,
}

impl AuthMode {
    /// The deployment the mode is for: a Cloud site for an API token and for
    /// an OAuth login (which Atlassian offers for Cloud only), Server or Data
    /// Center for a personal access token.
    #[must_use]
    pub const fn deployment(self) -> Self {
        match self {
            Self::Basic | Self::OAuth => Self::Basic,
            Self::Bearer => Self::Bearer,
        }
    }
}

impl AtlassianAuth {
    /// Returns the authentication mode without exposing credentials.
    #[must_use]
    pub const fn mode(&self) -> AuthMode {
        match self {
            Self::Basic { .. } => AuthMode::Basic,
            Self::Bearer { .. } => AuthMode::Bearer,
            Self::OAuth(_) => AuthMode::OAuth,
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
            Self::OAuth(credentials) => return validate_oauth(credentials),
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

/// [`AtlassianAuth::validate`] for an OAuth login: a site to use it on, a
/// token, and no token with characters a header cannot carry.
fn validate_oauth(credentials: &OAuthCredentials) -> Result<()> {
    if !credentials.is_usable() {
        anyhow::bail!(
            "an OAuth login needs a site ({}) and an access token or a refresh token",
            oauth::CLOUD_ID_VAR
        );
    }
    for token in [&credentials.access_token, &credentials.refresh_token]
        .into_iter()
        .flatten()
    {
        let token = token.expose_secret();
        if token.trim().is_empty() {
            anyhow::bail!("Atlassian token must not be blank");
        }
        if token.chars().any(char::is_control) {
            anyhow::bail!("Atlassian token contains invalid control characters");
        }
    }
    Ok(())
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
///
/// Inside [`with_call_target`] (an MCP tool call that chose a `profile` or
/// `instance`, issue rust-works/jiraiya#176, or a CLI invocation with
/// `--profile` or `JIRAIYA_PROFILE`, rust-works/jiraiya#405 and
/// rust-works/jiraiya#415), that selection is used instead. So is a profile
/// `JIRAIYA_PROFILE` selects outside one, as the MCP server's own selection:
/// it reads its credentials from its own `env` map alone, and
/// `JIRAIYA_INSTANCE` must be a site of them. See
/// `load_credentials_for_target`.
///
/// A key or ID the command or tool call was given as a URL must be on the
/// site the credentials are for (rust-works/jiraiya#440): one on another
/// site is refused here, before any request, by
/// [`pasted_url::check_pasted_urls`].
pub fn load_credentials() -> Result<AtlassianCredentials> {
    let target = current_call_target().unwrap_or_default();
    let credentials = if target.is_empty() && active_profile_from(&SystemEnv).is_none() {
        load_credentials_with_instance(instance_override().as_deref())?
    } else {
        locate_tokens(with_loaded_settings(|settings| {
            load_credentials_for_target(settings, &SystemEnv, &target)
        })?)
    };
    pasted_url::check_pasted_urls(&credentials.instance_url)?;
    Ok(credentials)
}

/// The site and credentials one MCP tool call selects with its `profile` and
/// `instance` parameters (issue rust-works/jiraiya#176). Neither is a secret.
///
/// A CLI invocation with `--profile` makes one too, with its `--instance`
/// (rust-works/jiraiya#405).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallTarget {
    /// A profile in `settings.json` to take the credentials from.
    pub profile: Option<String>,
    /// The instance URL to send requests to.
    pub instance: Option<String>,
    /// What set `instance`, to name it as the source in a status. It plays
    /// no part in which credentials go where.
    pub instance_origin: InstanceOrigin,
}

/// What set a [`CallTarget`]'s instance (rust-works/jiraiya#421).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum InstanceOrigin {
    /// An MCP tool call's `instance` parameter.
    #[default]
    ToolCall,
    /// The CLI's `--instance` flag.
    CliFlag,
}

impl InstanceOrigin {
    /// The name of what set the instance, as a status reports its source.
    #[must_use]
    pub fn source(self) -> &'static str {
        match self {
            Self::ToolCall => "the tool call's `instance` parameter",
            Self::CliFlag => "`--instance`",
        }
    }
}

impl CallTarget {
    /// Whether the call selected nothing, so the server's own selection
    /// (`JIRAIYA_PROFILE`, `JIRAIYA_INSTANCE`) applies.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.profile.is_none() && self.instance.is_none()
    }

    /// The selection that applies, with the process environment `raw`:
    /// this one if it names a profile; otherwise, when `JIRAIYA_PROFILE`
    /// selects a profile (as the MCP server's own selection), that profile,
    /// with this selection's instance or else the process `JIRAIYA_INSTANCE`
    /// (rust-works/jiraiya#415); otherwise this one.
    ///
    /// So the server's own credentials, when a profile supplies them, are
    /// read and paired with a site exactly as a call selecting that profile.
    fn effective(&self, raw: &impl EnvSource) -> Self {
        if self.profile.is_some() {
            return self.clone();
        }
        match active_profile_from(raw) {
            Some(profile) => Self {
                profile: Some(profile),
                instance: self.instance.clone().or_else(|| {
                    raw.var(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
                        .filter(|url| !url.trim().is_empty())
                }),
                instance_origin: self.instance_origin,
            },
            None => self.clone(),
        }
    }
}

/// A [`CallTarget`] that [`check_call_target`] accepted, with the instance
/// URL its requests go to, for reporting.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CheckedCallTarget {
    /// The selected profile.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// The instance requests go to, validated; absent when the selection
    /// does not name one (a profile without `ATLASSIAN_INSTANCE_URL`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub instance_url: Option<String>,
}

tokio::task_local! {
    /// The selection of the MCP tool call (or `--profile` CLI invocation)
    /// running on this task.
    static CALL_TARGET: CallTarget;
}

/// Runs `future` with `target` as the selection that [`load_credentials`]
/// and [`status`] honour. A task the future spawns does not inherit it, so
/// a client must be built before work fans out to other tasks.
pub async fn with_call_target<F: std::future::Future>(target: CallTarget, future: F) -> F::Output {
    CALL_TARGET.scope(target, future).await
}

/// The selection of the current MCP tool call or `--profile` CLI invocation,
/// if this task runs one.
#[must_use]
pub fn current_call_target() -> Option<CallTarget> {
    CALL_TARGET.try_with(Clone::clone).ok()
}

/// The `profile` and `instance` that this tool call or invocation selected,
/// for a message that tells the caller what to run next: the current
/// selection's, or else the `JIRAIYA_INSTANCE` that `--instance` sets in
/// `env`.
#[must_use]
pub(crate) fn selected_target(env: &impl EnvSource) -> (Option<String>, Option<String>) {
    match current_call_target() {
        Some(target) => (target.profile, target.instance),
        None => (
            None,
            env.var(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
                .filter(|url| !url.trim().is_empty()),
        ),
    }
}

/// Whether the current selection names a profile, so the process
/// environment is not read for credentials (rust-works/jiraiya#405).
#[must_use]
pub fn profile_selected() -> bool {
    current_call_target().is_some_and(|target| target.profile.is_some())
}

/// Loads the credentials a tool call's `target` selects, or a CLI
/// invocation's `--profile` or `JIRAIYA_PROFILE` (whose `--instance` is
/// exported as `JIRAIYA_INSTANCE`, so it counts as configured and only the
/// pairing rule of [`check_call_target`] applies to it), or the server's own
/// `JIRAIYA_PROFILE` (see [`CallTarget::effective`]).
///
/// A profile reads the credentials from that profile's `env` map alone
/// ([`Settings::profile_env_source`]), not from the process environment. A
/// selection naming the profile ignores the process `JIRAIYA_INSTANCE` too;
/// only the server's own `JIRAIYA_PROFILE` takes it, checked like an
/// `instance`. The server's environment configures its default site, and
/// mixing it in would send one site's credentials to another. Without a
/// profile, the server's own credentials are used, as `--instance` uses
/// them. Either way an `instance` must pass [`check_call_target`] first.
///
/// When the profile is the one the whole process selects (`--profile` or
/// `JIRAIYA_PROFILE`), the credential variables the process environment sets
/// and the profile ignores are named: in the error when one would have
/// supplied a missing value, and otherwise in a warning, logged once. A
/// tool call's own `profile` names none, since there the server's
/// environment rightly holds another site's credentials.
pub(crate) fn load_credentials_for_target(
    settings: &Settings,
    raw: &impl EnvSource,
    call: &CallTarget,
) -> Result<AtlassianCredentials> {
    check_call_target_with(settings, raw, call)?;
    let target = call.effective(raw);
    let instance = target.instance.as_deref();
    let Some(profile) = target.profile.as_deref() else {
        let env = settings.env_source_with(raw);
        return load_credentials_from(&env, None, instance)
            .map(|credentials| attach_tokens_home(credentials, settings, raw, None));
    };
    let process_wide = active_profile_from(raw).as_deref() == Some(profile);
    let ignored = if process_wide {
        // The process `JIRAIYA_INSTANCE` is ignored when the selection
        // names the profile and no instance of its own.
        let instance_ignored = call.profile.is_some() && call.instance.is_none();
        ignored_process_credentials(raw, instance_ignored)
    } else {
        Vec::new()
    };
    let loaded = load_credentials_from(
        &settings.profile_env_source_with(raw, profile),
        Some(profile),
        instance,
    );
    match loaded {
        Ok(credentials) => {
            if let Some(warning) = ignored_credentials_warning(&ignored, profile) {
                warn_once(&IGNORED_WARNINGS, warning);
            }
            Ok(attach_tokens_home(
                credentials,
                settings,
                raw,
                Some(profile),
            ))
        }
        Err(mut e) => {
            // Name what the process environment sets for a missing value:
            // the profile ignored it.
            if let Some(AtlassianError::CredentialsNotFound {
                missing,
                ignored: named,
                ..
            }) = e.downcast_mut()
            {
                *named = ignored
                    .into_iter()
                    .filter(|(base, _)| missing.iter().any(|m| m.contains(base)))
                    .map(|(_, name)| name)
                    .collect();
            }
            Err(e)
        }
    }
}

/// The credential variables the process environment `raw` sets (non-empty)
/// that a selected profile ignores, each with the variable it supplies: the
/// instance URL, the email, each token with its `_FILE`, `_COMMAND` and
/// `_ENV` forms, the `http://` opt-in, and, when `instance_ignored`,
/// `JIRAIYA_INSTANCE`. Names only; nothing is read or run.
fn ignored_process_credentials(
    raw: &impl EnvSource,
    instance_ignored: bool,
) -> Vec<(&'static str, String)> {
    let instance = instance_ignored.then_some(ATLASSIAN_INSTANCE_OVERRIDE_ENV);
    let plain = [ATLASSIAN_INSTANCE_URL, ATLASSIAN_EMAIL]
        .into_iter()
        .chain(instance)
        .chain([ALLOW_INSECURE_HTTP_ENV])
        .filter(|key| raw.var(key).is_some_and(|v| !v.trim().is_empty()))
        .map(|key| (key, key.to_string()));
    let secrets = [
        ATLASSIAN_API_TOKEN,
        ATLASSIAN_PAT,
        oauth::ACCESS_TOKEN_VAR,
        oauth::REFRESH_TOKEN_VAR,
    ]
    .into_iter()
    .flat_map(|key| {
        secret_vars_set(raw, key)
            .into_iter()
            .map(move |name| (key, name))
    });
    plain.chain(secrets).collect()
}

/// A warning naming the `ignored` process-environment variables of the
/// selected `profile`; `None` when there are none.
///
/// So an exported token that was meant to override the profile is not
/// silently dropped (rust-works/jiraiya#415).
fn ignored_credentials_warning(
    ignored: &[(&'static str, String)],
    profile: &str,
) -> Option<String> {
    if ignored.is_empty() {
        return None;
    }
    let names: Vec<&str> = ignored.iter().map(|(_, name)| name.as_str()).collect();
    Some(format!(
        "profile '{}' is selected, so it reads its credentials from its own env map \
         in $HOME/.jiraiya/settings.json alone; ignoring {} set in the process environment",
        terminal::line(profile),
        names.join(", ")
    ))
}

/// The ignored-credential warnings already logged by this process.
static IGNORED_WARNINGS: std::sync::Mutex<std::collections::BTreeSet<String>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Logs `warning` unless `seen` already holds it; returns whether it did.
/// A process that loads credentials many times (the MCP server, a command
/// that fans out) says it once.
fn warn_once(seen: &std::sync::Mutex<std::collections::BTreeSet<String>>, warning: String) -> bool {
    let fresh = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(warning.clone());
    if fresh {
        tracing::warn!("{warning}");
    }
    fresh
}

/// Problems with the MCP server's own selection, for logging at startup.
///
/// That is the refusal of a `JIRAIYA_PROFILE` or of a `JIRAIYA_INSTANCE`
/// that is not a site of its credentials, which every call without a
/// `profile` would otherwise only report when it runs
/// (rust-works/jiraiya#415). The credential variables the profile ignores
/// are named when credentials are first loaded.
#[must_use]
pub fn server_selection_problems(settings: &Settings, raw: &impl EnvSource) -> Vec<String> {
    match check_call_target_with(settings, raw, &CallTarget::default()) {
        Ok(_) => Vec::new(),
        Err(e) => vec![format!(
            "every call that does not select a profile will be refused: {e:#}"
        )],
    }
}

/// Checks a tool call's `target` before anything runs: the profile must
/// exist in `settings.json`, and the instance must pass
/// [`validate_instance_url`] and be one that is already configured.
///
/// The model chooses the arguments, and the content it reads can steer it,
/// so an instance that is not configured could receive the credentials of a
/// configured one. Returns the selection with the instance its requests go
/// to; reads no secret.
pub fn check_call_target(target: &CallTarget) -> Result<CheckedCallTarget> {
    with_loaded_settings(|settings| check_call_target_with(settings, &SystemEnv, target))
}

/// Runs `load` over the settings, the defaults when `settings.json` cannot be
/// loaded. Its error then says so, because the profile, instance or
/// credentials it misses may be in that file (rust-works/jiraiya#522).
fn with_loaded_settings<T>(load: impl FnOnce(&Settings) -> Result<T>) -> Result<T> {
    let (settings, failure) = Settings::load_or_warn_default_with_failure();
    load(&settings).map_err(|e| match failure {
        Some(failure) => e.context(format!("settings.json is ignored ({failure})")),
        None => e,
    })
}

/// [`check_call_target`] over injected settings and process environment.
pub(crate) fn check_call_target_with(
    settings: &Settings,
    raw: &impl EnvSource,
    call: &CallTarget,
) -> Result<CheckedCallTarget> {
    let target = &call.effective(raw);
    if let Some(profile) = target.profile.as_deref() {
        settings.validate_profile(profile)?;
    }
    let allow_insecure_http = match target.profile.as_deref() {
        Some(profile) => allow_insecure_http(&settings.profile_env_source_with(raw, profile)),
        None => allow_insecure_http(&settings.env_source_with(raw)),
    };
    let own_instance = match target.profile.as_deref() {
        Some(profile) => settings
            .profile_env_source_with(raw, profile)
            .var(ATLASSIAN_INSTANCE_URL)
            .filter(|url| !url.trim().is_empty())
            .map(|url| validate_instance_url(&url, allow_insecure_http))
            .transpose()?,
        None => None,
    };
    let instance_url = match target.instance.as_deref() {
        Some(instance) => {
            let wanted = validate_instance_url(instance, allow_insecure_http)?;
            let configured = configured_instance_urls(settings, raw);
            if !configured.contains(&wanted) {
                let known = if configured.is_empty() {
                    "(none)".to_string()
                } else {
                    configured.join(", ")
                };
                anyhow::bail!(
                    "instance `{wanted}` is not a configured site; a tool call may only \
                     select an instance already set as {ATLASSIAN_INSTANCE_URL} (in the \
                     environment, settings.json or one of its profiles) or \
                     {ATLASSIAN_INSTANCE_OVERRIDE_ENV}; configured: {known}"
                );
            }
            let (own, has_pat, has_oauth) = if let Some(profile) = target.profile.as_deref() {
                let env = settings.profile_env_source_with(raw, profile);
                (
                    own_instance.iter().cloned().collect(),
                    secret_var_is_set(&env, ATLASSIAN_PAT),
                    has_oauth_tokens(&env),
                )
            } else {
                let env = settings.env_source_with(raw);
                (
                    server_instance_urls(settings, raw),
                    secret_var_is_set(&env, ATLASSIAN_PAT),
                    has_oauth_tokens(&env),
                )
            };
            // An Atlassian account's API token works on every Cloud site it
            // belongs to, and Atlassian runs them all; any other pairing would
            // hand one party's credentials to another. An OAuth login is for
            // the one site it was made on.
            let cloud_to_cloud = !has_pat
                && !has_oauth
                && is_cloud_url(&wanted)
                && !own.is_empty()
                && own.iter().all(|url| is_cloud_url(url));
            if !own.contains(&wanted) && !cloud_to_cloud {
                let whose = match (call.profile.as_deref(), target.profile.as_deref()) {
                    (None, Some(p)) => {
                        format!(
                            "the site of profile '{}', which {PROFILE_ENV_VAR} selects",
                            terminal::line(p)
                        )
                    }
                    (_, Some(p)) => format!("the site of profile '{}'", terminal::line(p)),
                    (_, None) => "the server's own site".to_string(),
                };
                anyhow::bail!(
                    "instance `{wanted}` is not {whose}, so those credentials are not sent \
                     there (only Cloud API-token credentials may go to another Cloud site); \
                     select the profile configured for that site instead"
                );
            }
            Some(wanted)
        }
        None => own_instance,
    };
    Ok(CheckedCallTarget {
        profile: target.profile.clone(),
        instance_url,
    })
}

/// The instance URLs the server's own credentials are configured with, when
/// no profile supplies them: the `ATLASSIAN_INSTANCE_URL` of the layer that
/// supplies it (the process environment, or else the base `env`), and the
/// process `JIRAIYA_INSTANCE`, normalised as in [`configured_instance_urls`].
///
/// A base `env` URL the process environment shadows is not one of them: the
/// server's requests never go there with these credentials
/// (rust-works/jiraiya#415). With `JIRAIYA_PROFILE`, the profile supplies
/// the credentials and its own site is used instead (see
/// [`CallTarget::effective`]).
fn server_instance_urls(settings: &Settings, raw: &impl EnvSource) -> Vec<String> {
    let configured = settings
        .resolve_with_source(raw, None, ATLASSIAN_INSTANCE_URL)
        .map(|(url, _)| url);
    let mut urls: Vec<String> = configured
        .into_iter()
        .chain(raw.var(ATLASSIAN_INSTANCE_OVERRIDE_ENV))
        .filter_map(|url| validate_instance_url(&url, true).ok())
        .collect();
    urls.sort_unstable();
    urls.dedup();
    urls
}

/// Every instance URL configured anywhere, as [`validate_instance_url`]
/// normalises it (lowercase scheme and host, no default port, no trailing
/// slash), sorted and without duplicates: the process
/// `ATLASSIAN_INSTANCE_URL` and `JIRAIYA_INSTANCE`, the base `env` and each
/// profile. A URL validation refuses is left out. `http://` is let through
/// here, so a site configured with the opt-in can match; the instance asked
/// for has already been checked against the opt-in that applies to it.
fn configured_instance_urls(settings: &Settings, raw: &impl EnvSource) -> Vec<String> {
    let process = [ATLASSIAN_INSTANCE_URL, ATLASSIAN_INSTANCE_OVERRIDE_ENV]
        .into_iter()
        .filter_map(|key| raw.var(key));
    let mut urls: Vec<String> = process
        .chain(
            settings
                .values_of(ATLASSIAN_INSTANCE_URL)
                .into_iter()
                .map(str::to_owned),
        )
        .filter_map(|url| validate_instance_url(&url, true).ok())
        .collect();
    urls.sort_unstable();
    urls.dedup();
    urls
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
    with_loaded_settings(|settings| {
        if active_profile_from(&SystemEnv).is_some() {
            // A profile reads its credentials alone and pairs the instance
            // with them (rust-works/jiraiya#415); an unknown one is named as
            // such.
            let target = CallTarget {
                profile: None,
                instance: instance_override.map(str::to_owned),
                ..CallTarget::default()
            };
            return load_credentials_for_target(settings, &SystemEnv, &target);
        }
        let env = settings.env_source();
        load_credentials_from(&env, None, instance_override)
            .map(|credentials| attach_tokens_home(credentials, settings, &SystemEnv, None))
            .map(locate_tokens)
    })
}

/// Where an OAuth login's tokens live, so that a refresh can write them back:
/// the profile and whether they are read-only (see [`oauth_store::home_for`]).
fn attach_tokens_home(
    mut credentials: AtlassianCredentials,
    settings: &Settings,
    raw: &impl EnvSource,
    profile: Option<&str>,
) -> AtlassianCredentials {
    if let AtlassianAuth::OAuth(login) = &mut credentials.auth {
        login.home = oauth_store::home_for(settings, raw, profile);
        // Tokens supplied from elsewhere have no saved account.
        login.account_id = if login.home.read_only.is_none() {
            oauth_store::account_of(
                settings,
                profile,
                login.access_token.as_ref(),
                login.refresh_token.as_ref(),
            )
        } else {
            None
        };
    }
    credentials
}

/// Completes an OAuth login's home with the settings file the credentials were
/// loaded from, the default one. Credentials of any other kind pass unchanged.
fn locate_tokens(mut credentials: AtlassianCredentials) -> AtlassianCredentials {
    if let AtlassianAuth::OAuth(login) = &mut credentials.auth {
        login.home = oauth_store::with_path(
            std::mem::take(&mut login.home),
            Settings::get_settings_path().ok(),
        );
    }
    credentials
}

/// Whether `env` sets an OAuth token, in any of its forms.
fn has_oauth_tokens(env: &impl EnvSource) -> bool {
    secret_var_is_set(env, oauth::ACCESS_TOKEN_VAR)
        || secret_var_is_set(env, oauth::REFRESH_TOKEN_VAR)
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
        if scope.has_oauth {
            anyhow::bail!(
                "an OAuth login ({}) conflicts with {ATLASSIAN_API_TOKEN} or {ATLASSIAN_PAT}; \
                 configure only one: `jiraiya login` replaces an API token or a PAT, and \
                 `jiraiya auth login` replaces an OAuth login",
                oauth::ACCESS_TOKEN_VAR
            );
        }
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
    let Some(instance_url) = instance_url.filter(|_| missing.is_empty()) else {
        return Err(AtlassianError::CredentialsNotFound {
            nothing_set: scope.configuration_state == ConfigurationState::Missing
                && instance_override.is_none(),
            missing,
            profile: profile.map(str::to_owned),
            ignored: Vec::new(),
        }
        .into());
    };
    if scope.has_oauth {
        let login = oauth_store::credentials_from(env)?
            .ok_or_else(|| anyhow::anyhow!("the OAuth login is not set"))?;
        if login.cloud_id.is_empty() {
            return Err(AtlassianError::CredentialsNotFound {
                nothing_set: false,
                missing: vec![oauth::CLOUD_ID_VAR.to_string()],
                profile: profile.map(str::to_owned),
                ignored: Vec::new(),
            }
            .into());
        }
        // The login's cloud ID is the site it was made on: requests for
        // another site would be sent to this one. So the site is the one
        // recorded beside the cloud ID, never one from another layer.
        let Some(site) = oauth_site(env) else {
            anyhow::bail!(
                "the OAuth login records no site for its cloud ID: {ATLASSIAN_INSTANCE_URL} is \
                 not set where {} is (both in the process environment, or both in the same env \
                 map of settings.json); set them together, unset an exported {}, or run \
                 `jiraiya login`",
                oauth::CLOUD_ID_VAR,
                oauth::CLOUD_ID_VAR
            );
        };
        let site = validate_instance_url(&site, allow_insecure_http)?;
        if site != instance_url {
            anyhow::bail!(
                "{instance_url} is not the site of the OAuth login ({site}); a login is for one \
                 site, so log in to the other with `jiraiya login --site`, in its own profile if \
                 both are needed"
            );
        }
        let auth = AtlassianAuth::OAuth(Box::new(login));
        auth.validate()?;
        return Ok(AtlassianCredentials { instance_url, auth });
    }
    // Every value checked above is set, and a set secret source resolves to
    // a value or an error; the blank fallbacks are only a guard, which
    // `validate` refuses.
    let auth = if scope.has_pat {
        AtlassianAuth::Bearer {
            token: secret_var(env, ATLASSIAN_PAT)?.unwrap_or(Secret::from("")),
        }
    } else {
        AtlassianAuth::Basic {
            email: env.var(ATLASSIAN_EMAIL).unwrap_or_default(),
            api_token: secret_var(env, ATLASSIAN_API_TOKEN)?.unwrap_or(Secret::from("")),
        }
    };
    auth.validate()?;
    Ok(AtlassianCredentials { instance_url, auth })
}

/// The site an OAuth login is for: [`ATLASSIAN_INSTANCE_URL`] as set where the
/// login's cloud ID is, as written; `None` when that layer names none.
fn oauth_site(env: &impl EnvSource) -> Option<String> {
    env.var_beside(oauth::CLOUD_ID_VAR, ATLASSIAN_INSTANCE_URL)
        .filter(|url| !url.trim().is_empty())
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
        _ if scope.has_oauth => {}
        (true, ..) | (false, true, true) => {}
        // Named, not built with the resolver's helpers: only the resolver
        // may spell out a `_COMMAND` companion in code (ADR-0010).
        (false, true, false) => missing.push(format!(
            "{ATLASSIAN_API_TOKEN} (or {ATLASSIAN_API_TOKEN}_FILE, {ATLASSIAN_API_TOKEN}_COMMAND \
             or {ATLASSIAN_API_TOKEN}_ENV)"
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
    /// Scope name: `"default"` for the selection requests use, the profile
    /// name in [`AuthStatus::profiles`].
    pub name: String,
    /// The `settings.json` profile the scope reads, if any.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile: Option<String>,
    /// Whether [`ATLASSIAN_EMAIL`] is present.
    pub has_email: bool,
    /// Whether [`ATLASSIAN_API_TOKEN`] is present. Token value is never exposed.
    pub has_token: bool,
    /// Whether a PAT source is present, without resolving it.
    pub has_pat: bool,
    /// Whether an OAuth login's token is present, in any form, without
    /// resolving it. Omitted when there is none.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub has_oauth: bool,
    /// What the OAuth login is, when there is one; never a token.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub oauth: Option<OAuthStatus>,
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

/// What an OAuth login is, for a status: the site, what it may do and when
/// the access token expires. Never a token.
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct OAuthStatus {
    /// The cloud ID of the site the login is for.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cloud_id: Option<String>,
    /// The scopes the token was issued with, if recorded.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub scopes: Vec<String>,
    /// When the access token expires, as an RFC 3339 time, if known.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub access_token_expires: Option<String>,
    /// Whether a refresh token is present, so the login can be kept alive.
    pub has_refresh_token: bool,
    /// Whether a site is recorded where the cloud ID is, without which the
    /// login cannot be loaded.
    #[serde(skip)]
    site_recorded: bool,
    /// Why the tokens cannot be refreshed and written back, when they cannot:
    /// they come from the environment, or from a file, command or `_ENV`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub read_only: Option<String>,
}

impl OAuthStatus {
    /// Whether the login has a cloud ID and a site recorded with it.
    fn has_site(&self) -> bool {
        self.cloud_id.is_some() && self.site_recorded
    }
}

/// Aggregate credential status across every known Atlassian scope.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct AuthStatus {
    /// Why `settings.json` cannot be loaded, so that it is ignored: the file
    /// and where the problem is, never its contents. Absent when it loads, or
    /// when there is none (rust-works/jiraiya#522).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub settings_error: Option<String>,
    /// One entry per scope. Currently a single default scope, the one
    /// requests use; kept as a list so future multi-instance support does not
    /// require a schema change.
    pub scopes: Vec<AtlassianScopeStatus>,
    /// Every profile in `settings.json`, as a tool call selecting it with
    /// `profile` would read it (issue rust-works/jiraiya#176).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub profiles: Vec<AtlassianScopeStatus>,
}

/// Builds an [`AuthStatus`] from the current settings / environment.
///
/// Reports credential presence without leaking any secret values.
/// [`AtlassianScopeStatus::instance_url`] is returned verbatim when set —
/// URLs are explicitly non-secret; tokens and emails are flagged as booleans
/// only. Safe to call with no credentials configured (returns a scope with
/// every flag `false`).
pub fn status() -> AuthStatus {
    let (settings, settings_error) = Settings::load_or_warn_default_with_failure();
    let target = current_call_target().unwrap_or_default();
    AuthStatus {
        settings_error,
        ..status_with(&settings, &SystemEnv, &target)
    }
}

/// [`status`] over injected settings and process environment `raw`, for the
/// selection `target` makes (an empty one for the server's own).
///
/// The first scope is the one requests use, as [`load_credentials`] would
/// choose it; `profiles` reports every profile in `settings.json` the way a
/// tool call selecting it would read it.
pub(crate) fn status_with(
    settings: &Settings,
    raw: &impl EnvSource,
    call: &CallTarget,
) -> AuthStatus {
    // The server's own `JIRAIYA_PROFILE` is reported as a call selecting it
    // is (rust-works/jiraiya#415), its instance named by what set it.
    let target = &call.effective(raw);
    let call_instance = target.instance.as_deref().map(|url| {
        let source = if call.instance.is_some() {
            call.instance_origin.source()
        } else {
            ATLASSIAN_INSTANCE_OVERRIDE_ENV
        };
        (url, source)
    });
    let scope = if let Some(profile) = target.profile.as_deref() {
        let mut scope = profile_scope_status(settings, raw, profile);
        scope.name = "default".to_string();
        let allow_insecure_http =
            allow_insecure_http(&settings.profile_env_source_with(raw, profile));
        let configured_source = EnvValueSource::SettingsProfile(profile.to_string());
        apply_effective_instance(
            &mut scope,
            call_instance,
            Some(&configured_source),
            allow_insecure_http,
        );
        scope
    } else {
        let configured_source = settings
            .resolve_with_source(raw, None, ATLASSIAN_INSTANCE_URL)
            .map(|(_, source)| source);
        let env = settings.env_source_with(raw);
        let allow_insecure_http = allow_insecure_http(&env);
        let mut scope = scope_status_with(&env, allow_insecure_http);
        let env_instance = raw
            .var(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
            .filter(|s| !s.trim().is_empty());
        let instance_override = call_instance.or_else(|| {
            env_instance
                .as_deref()
                .map(|url| (url, ATLASSIAN_INSTANCE_OVERRIDE_ENV))
        });
        apply_effective_instance(
            &mut scope,
            instance_override,
            configured_source.as_ref(),
            allow_insecure_http,
        );
        scope
    };
    let mut scope = scope;
    note_read_only(&mut scope, settings, raw, target.profile.as_deref());
    let profiles = settings
        .profile_names()
        .into_iter()
        .map(|name| {
            let mut scope = profile_scope_status(settings, raw, name);
            note_read_only(&mut scope, settings, raw, Some(name));
            if scope.instance_url.is_some() {
                scope.instance_source = Some(format!(
                    "{ATLASSIAN_INSTANCE_URL} from {}",
                    EnvValueSource::SettingsProfile(name.to_string())
                ));
            }
            scope
        })
        .collect();
    AuthStatus {
        settings_error: None,
        scopes: vec![scope],
        profiles,
    }
}

/// Records on an OAuth login's status why its tokens cannot be refreshed, when
/// they cannot: they are read from the environment or a file, command or
/// `_ENV` form.
fn note_read_only(
    scope: &mut AtlassianScopeStatus,
    settings: &Settings,
    raw: &impl EnvSource,
    profile: Option<&str>,
) {
    if let Some(oauth) = &mut scope.oauth {
        oauth.read_only = oauth_store::read_only_reason(settings, raw, profile);
    }
}

/// The presence status of `profile`'s own `env` map, as a tool call that
/// selects it reads it: no process environment for the credentials (`raw`
/// answers only the other variables), no secret resolved.
fn profile_scope_status(
    settings: &Settings,
    raw: &impl EnvSource,
    profile: &str,
) -> AtlassianScopeStatus {
    let env = settings.profile_env_source_with(raw, profile);
    let mut scope = scope_status_with(&env, allow_insecure_http(&env));
    scope.name = profile.to_string();
    scope.profile = Some(profile.to_string());
    scope
}

/// Replaces a scope's configured instance with the one requests go to, as
/// [`load_credentials`] chooses it, and says where it comes from.
///
/// `instance_override` is an overriding URL with the name of what set it.
fn apply_effective_instance(
    scope: &mut AtlassianScopeStatus,
    instance_override: Option<(&str, &str)>,
    configured_source: Option<&EnvValueSource>,
    allow_insecure_http: bool,
) {
    if let Some((url, source)) = instance_override {
        let (url, error) = checked_instance_url(url, allow_insecure_http);
        scope.instance_url = Some(url);
        scope.instance_source = Some(source.to_string());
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
        has_oauth,
        ..
    } = *scope;
    let has_instance = scope.instance_url.is_some();
    if usize::from(has_token) + usize::from(has_pat) + usize::from(has_oauth) > 1 {
        ConfigurationState::Conflict
    } else if has_oauth && !scope.oauth.as_ref().is_some_and(OAuthStatus::has_site) {
        // No cloud ID, or none with a site: it cannot be loaded.
        ConfigurationState::Incomplete
    } else if (has_pat || has_oauth || (has_token && has_email)) && has_instance {
        ConfigurationState::Configured
    } else if !has_email && !has_token && !has_pat && !has_oauth && !has_instance {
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
        settings_error: None,
        scopes: vec![scope_status_from(env)],
        profiles: Vec::new(),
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
    let has_oauth = has_oauth_tokens(env);
    let auth_mode = match (has_token, has_pat, has_oauth) {
        (true, false, false) => Some(AuthMode::Basic),
        (false, true, false) => Some(AuthMode::Bearer),
        (false, false, true) => Some(AuthMode::OAuth),
        _ => None,
    };
    let mut scope = AtlassianScopeStatus {
        name: "default".to_string(),
        profile: None,
        has_email,
        has_token,
        has_pat,
        has_oauth,
        oauth: has_oauth.then(|| oauth_status(env)),
        auth_mode,
        configuration_state: ConfigurationState::Missing,
        instance_url,
        instance_source: None,
        instance_url_error,
    };
    scope.configuration_state = configuration_state(&scope);
    scope
}

/// The OAuth login `env` holds, without resolving any token source.
fn oauth_status(env: &impl EnvSource) -> OAuthStatus {
    OAuthStatus {
        cloud_id: env
            .var(oauth::CLOUD_ID_VAR)
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty()),
        scopes: env
            .var(oauth::SCOPES_VAR)
            .map(|scopes| scopes.split_whitespace().map(str::to_string).collect())
            .unwrap_or_default(),
        access_token_expires: env
            .var(oauth::EXPIRES_AT_VAR)
            .and_then(|value| value.trim().parse().ok())
            .map(oauth::format_expiry),
        has_refresh_token: secret_var_is_set(env, oauth::REFRESH_TOKEN_VAR),
        site_recorded: oauth_site(env).is_some(),
        read_only: None,
    }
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
    .map(drop)
}

/// [`save_credentials`], writing to an explicit settings-file path and env
/// map (`profiles.<name>.env` when `profile` is `Some`, base `env` otherwise).
///
/// Tests inject a tempdir path and an explicit profile instead of mutating
/// `HOME` / `JIRAIYA_PROFILE` (issue #1030).
///
/// If the credentials replaced an OAuth login in that map, returns the
/// settings as they were. This does not revoke that login at Atlassian.
pub(crate) fn save_credentials_to(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    credentials: &AtlassianCredentials,
) -> Result<Option<Settings>> {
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
            [vec![ATLASSIAN_PAT], oauth_login_keys()].concat()
        }
        AtlassianAuth::Bearer { token } => {
            vars.push((ATLASSIAN_PAT, token.expose_secret()));
            [
                vec![ATLASSIAN_EMAIL, ATLASSIAN_API_TOKEN],
                oauth_login_keys(),
            ]
            .concat()
        }
        AtlassianAuth::OAuth(_) => {
            anyhow::bail!("an OAuth login is saved by `jiraiya login`, not by `auth login`")
        }
    };
    oauth_store::replace_login(settings_path, profile, &vars, &remove)
}

/// The keys of an OAuth login's tokens and site, which a Basic or PAT login
/// replaces: two credentials in one map would conflict.
fn oauth_login_keys() -> Vec<&'static str> {
    oauth_store::LOGIN_KEYS.to_vec()
}

/// Checks an instance URL about to be saved to `settings_path` with
/// [`validate_instance_url`], reading the `http://` opt-in from the layers
/// the saved URL will later be loaded with: that file's `profile` `env` map
/// alone (rust-works/jiraiya#415), or the process environment and the base
/// `env` map.
pub(crate) fn check_instance_url_to_save(
    settings_path: &std::path::Path,
    profile: Option<&str>,
    instance_url: &str,
) -> Result<String> {
    let settings = Settings::load_from_path(settings_path)?;
    let Some(profile) = profile else {
        let env = SettingsEnv::from_settings(settings, None);
        return validate_instance_url(instance_url, allow_insecure_http(&env));
    };
    let allow = allow_insecure_http(&settings.profile_env_source(profile));
    validate_instance_url(instance_url, allow).map_err(|e| {
        if allow_insecure_http(&SystemEnv) {
            e.context(format!(
                "{ALLOW_INSECURE_HTTP_ENV} is set in the process environment but ignored, \
                 because profile '{}' is selected: set it in that profile's env map",
                terminal::line(profile)
            ))
        } else {
            e
        }
    })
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
    Settings::remove_env_vars_in(settings_path, profile, &credential_keys())
}

/// [`remove_credentials_at`] for a caller that holds the settings lock.
pub(crate) fn remove_credentials_locked(
    lock: &SettingsLock,
    settings_path: &std::path::Path,
    profile: Option<&str>,
) -> Result<bool> {
    Settings::remove_env_vars_locked(lock, settings_path, profile, &credential_keys())
}

/// Every key a logout removes.
fn credential_keys() -> Vec<&'static str> {
    [
        &[
            ATLASSIAN_INSTANCE_URL,
            ATLASSIAN_EMAIL,
            ATLASSIAN_API_TOKEN,
            ATLASSIAN_PAT,
        ][..],
        &oauth_store::LOGIN_KEYS,
    ]
    .concat()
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

    /// The `_FILE`, `_COMMAND` and `_ENV` forms of the token variables, which count as
    /// a token just as the plain variables do, so a guard clears them too: a
    /// developer's exported helper must neither run nor complete a test's
    /// credentials.
    const SECRET_COMPANIONS: [&str; 6] = [
        "ATLASSIAN_API_TOKEN_FILE",
        "ATLASSIAN_API_TOKEN_COMMAND",
        "ATLASSIAN_API_TOKEN_ENV",
        "ATLASSIAN_PAT_FILE",
        "ATLASSIAN_PAT_COMMAND",
        "ATLASSIAN_PAT_ENV",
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
    pub(crate) static AUTH_ENV_MUTEX: &crate::test_support::EnvMutex =
        &crate::test_support::HOME_ENV_MUTEX;

    /// RAII guard: snapshots `HOME`, `JIRAIYA_PROFILE`, and every Atlassian
    /// credential env var on construction and restores them on drop.
    /// Concentrating the save/restore branches into one place (here) instead
    /// of inlining them in each test keeps coverage high — every test
    /// exercises the same guard drop path.
    pub(crate) struct EnvGuard {
        _lock: crate::test_support::EnvLock,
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
        /// variables' `_FILE`, `_COMMAND` and `_ENV` forms) plus `JIRAIYA_PROFILE`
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
            crate::test_support::note_isolated_home(Some(dir.path()));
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
        /// machine does not bleed in, and a `JIRAIYA_PROFILE` or
        /// `JIRAIYA_INSTANCE` exported in the developer's shell is cleared,
        /// so neither selects another profile or site
        /// (rust-works/jiraiya#429).
        pub(crate) fn set_credentials(&self, instance_url: &str) -> tempfile::TempDir {
            let dir = {
                std::fs::create_dir_all("tmp").ok();
                tempfile::TempDir::new_in("tmp").unwrap()
            };
            std::env::set_var("HOME", dir.path());
            crate::test_support::note_isolated_home(Some(dir.path()));
            std::env::set_var(ATLASSIAN_INSTANCE_URL, instance_url);
            std::env::set_var(ATLASSIAN_EMAIL, "test@example.com");
            std::env::set_var(ATLASSIAN_API_TOKEN, "test-token");
            for key in [
                PROFILE_ENV_VAR,
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                ATLASSIAN_PAT,
            ]
            .into_iter()
            .chain(SECRET_COMPANIONS)
            {
                std::env::remove_var(key);
            }
            dir
        }
    }

    impl Drop for EnvGuard {
        fn drop(&mut self) {
            crate::test_support::note_isolated_home(None);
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

        apply_effective_instance(
            &mut scope,
            Some(("https://flag.example", ATLASSIAN_INSTANCE_OVERRIDE_ENV)),
            None,
            false,
        );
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
        fn var_sources(
            &self,
            keys: &crate::utils::env::SecretKeys<'_>,
        ) -> crate::utils::env::SecretSources {
            self.settings
                .resolve_sources_with(&self.raw, self.profile, keys)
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
        apply_effective_instance(
            &mut scope,
            Some((
                "https://flag.atlassian.net",
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            )),
            None,
            false,
        );
        assert_eq!(scope.instance_url_error, None);
        apply_effective_instance(
            &mut scope,
            Some(("http://jira.internal", ATLASSIAN_INSTANCE_OVERRIDE_ENV)),
            None,
            false,
        );
        assert!(scope.instance_url_error.unwrap().contains("unencrypted"));
        let mut scope = scope_status_from(&basic_env("https://example.atlassian.net"));
        apply_effective_instance(
            &mut scope,
            Some(("http://jira.internal", ATLASSIAN_INSTANCE_OVERRIDE_ENV)),
            None,
            true,
        );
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
        // The process opt-in reaches the base map, but not a profile, which
        // reads it from its own map alone (rust-works/jiraiya#415).
        std::env::set_var(ALLOW_INSECURE_HTTP_ENV, "1");
        fs::write(&path, r#"{"profiles":{"cloud":{"env":{}}}}"#).unwrap();
        assert!(save_credentials_to(&path, Some("cloud"), &creds).is_err());
        save_credentials_to(&path, None, &creds).unwrap();
        drop(guard);
    }

    // ── Missing credentials (#159) ──

    const TOKEN_MISSING: &str = "ATLASSIAN_API_TOKEN (or ATLASSIAN_API_TOKEN_FILE, \
                                 ATLASSIAN_API_TOKEN_COMMAND or ATLASSIAN_API_TOKEN_ENV)";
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
                 profile 'work' env map in $HOME/.jiraiya/settings.json only (a selected \
                 profile reads its credentials from nothing else). Run \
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

        // Credentials in the process environment do not stand in for it: a
        // selected profile reads only its own (rust-works/jiraiya#415).
        std::env::set_var(ATLASSIAN_INSTANCE_URL, "https://example.atlassian.net");
        std::env::set_var(ATLASSIAN_PAT, "pat");
        let msg = load_credentials().unwrap_err().to_string();
        assert_eq!(msg, "unknown profile 'wrok'; known profiles: work");
        drop(guard);
    }

    // ── Issue rust-works/jiraiya#176: the profile or instance of one MCP tool call ──────

    fn settings(json: &str) -> Settings {
        serde_json::from_str(json).unwrap()
    }

    /// Two profiles on two sites; `work` is complete, `oss` uses a PAT.
    const TWO_PROFILES: &str = r#"{
        "env": {"ATLASSIAN_INSTANCE_URL": "https://base.atlassian.net"},
        "profiles": {
            "work": {"env": {
                "ATLASSIAN_INSTANCE_URL": "https://Work.atlassian.net/",
                "ATLASSIAN_EMAIL": "work@example.com",
                "ATLASSIAN_API_TOKEN": "work-token"}},
            "oss": {"env": {
                "ATLASSIAN_INSTANCE_URL": "https://jira.oss.example/jira",
                "ATLASSIAN_PAT": "oss-pat"}}
        }
    }"#;

    fn target(profile: Option<&str>, instance: Option<&str>) -> CallTarget {
        CallTarget {
            profile: profile.map(str::to_owned),
            instance: instance.map(str::to_owned),
            ..CallTarget::default()
        }
    }

    fn check_error(settings: &Settings, raw: &MapEnv, target: &CallTarget) -> String {
        format!(
            "{:#}",
            check_call_target_with(settings, raw, target).unwrap_err()
        )
    }

    #[test]
    fn a_call_may_only_select_a_profile_that_exists() {
        let settings = settings(TWO_PROFILES);
        let msg = check_error(&settings, &MapEnv::new(), &target(Some("wrok"), None));
        assert_eq!(msg, "unknown profile 'wrok'; known profiles: oss, work");
        let msg = check_error(
            &Settings::default(),
            &MapEnv::new(),
            &target(Some("x"), None),
        );
        assert_eq!(msg, "unknown profile 'x'; known profiles: (none)");
    }

    #[test]
    fn a_profile_reports_its_own_instance() {
        let settings = settings(TWO_PROFILES);
        let checked =
            check_call_target_with(&settings, &MapEnv::new(), &target(Some("work"), None)).unwrap();
        assert_eq!(checked.profile.as_deref(), Some("work"));
        assert_eq!(
            checked.instance_url.as_deref(),
            Some("https://work.atlassian.net")
        );
        // A profile without an instance names none; a call without either
        // checks nothing.
        let bare = settings_with_profile_env(r#"{"ATLASSIAN_PAT": "p"}"#);
        let checked =
            check_call_target_with(&bare, &MapEnv::new(), &target(Some("p"), None)).unwrap();
        assert_eq!(checked.instance_url, None);
        assert_eq!(
            check_call_target_with(&bare, &MapEnv::new(), &CallTarget::default()).unwrap(),
            CheckedCallTarget::default()
        );
    }

    fn settings_with_profile_env(env: &str) -> Settings {
        settings(&format!(r#"{{"profiles": {{"p": {{"env": {env}}}}}}}"#))
    }

    #[test]
    fn an_instance_must_be_one_that_is_configured() {
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://env.atlassian.net")
            .with(
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                "https://flag.atlassian.net",
            );
        // Every source counts, compared as validation normalises the URL:
        // lowercase host, no default port, no trailing slash.
        for (asked, expected) in [
            (
                "https://WORK.atlassian.net:443/",
                "https://work.atlassian.net",
            ),
            ("https://base.atlassian.net", "https://base.atlassian.net"),
            ("https://env.atlassian.net", "https://env.atlassian.net"),
            ("https://flag.atlassian.net", "https://flag.atlassian.net"),
        ] {
            let checked =
                check_call_target_with(&settings, &raw, &target(None, Some(asked))).unwrap();
            assert_eq!(checked.instance_url.as_deref(), Some(expected), "{asked}");
        }
        let checked = check_call_target_with(
            &settings,
            &raw,
            &target(Some("oss"), Some("https://jira.oss.example/jira/")),
        )
        .unwrap();
        assert_eq!(
            checked.instance_url.as_deref(),
            Some("https://jira.oss.example/jira")
        );
        // Whole origins are compared, never prefixes.
        for asked in [
            "https://work.atlassian.net.evil.example",
            "https://evil.example",
            "https://jira.oss.example",
            "https://jira.oss.example/jira/other",
            "https://work.atlassian.net:8443",
        ] {
            let msg = check_error(&settings, &raw, &target(None, Some(asked)));
            assert!(msg.contains("is not a configured site"), "{asked}: {msg}");
            assert!(
                msg.ends_with(
                    "configured: https://base.atlassian.net, https://env.atlassian.net, \
                     https://flag.atlassian.net, https://jira.oss.example/jira, \
                     https://work.atlassian.net"
                ),
                "{msg}"
            );
        }
        let msg = check_error(
            &Settings::default(),
            &MapEnv::new(),
            &target(None, Some("https://a.example")),
        );
        assert!(msg.ends_with("configured: (none)"), "{msg}");
    }

    /// What the seams make of `settings` and the injected environments,
    /// for comparing with and without a process environment: the checks of
    /// a few selections, the status of three, the credentials loaded for
    /// four, and the server's selection problems.
    type SeamResults = (
        Vec<Result<CheckedCallTarget, String>>,
        Vec<AuthStatus>,
        Vec<Result<(String, AtlassianAuth), String>>,
        Vec<String>,
    );

    fn seam_results(settings: &Settings, raw: &MapEnv, with_profile: &MapEnv) -> SeamResults {
        let checks = [
            target(None, Some("https://WORK.atlassian.net:443/")),
            target(None, Some("https://jira.oss.example/jira")),
            target(None, None),
            target(Some("oss"), Some("https://jira.oss.example/jira/")),
            target(Some("work"), Some("https://base.atlassian.net")),
            target(Some("oss"), Some("https://work.atlassian.net")),
        ]
        .iter()
        .map(|t| check_call_target_with(settings, raw, t).map_err(|e| format!("{e:#}")))
        .collect();
        let statuses = [target(None, None), target(Some("oss"), None)]
            .iter()
            .map(|t| status_with(settings, raw, t))
            .chain([status_with(settings, with_profile, &target(None, None))])
            .collect();
        let loads = [
            (raw, target(None, Some("https://work.atlassian.net"))),
            (raw, target(Some("oss"), None)),
            (with_profile, target(None, None)),
            (raw, target(Some("oss"), Some("https://work.atlassian.net"))),
        ]
        .into_iter()
        .map(|(env, t)| {
            load_credentials_for_target(settings, env, &t)
                .map(|c| (c.instance_url, c.auth))
                .map_err(|e| format!("{e:#}"))
        })
        .collect();
        let problems = server_selection_problems(settings, with_profile)
            .into_iter()
            .chain(server_selection_problems(settings, raw))
            .collect();
        (checks, statuses, loads, problems)
    }

    /// rust-works/jiraiya#429: the seams read only the environment they are
    /// handed. Every variable the process could set to change their answer
    /// is set, under the guard, to a value that would: a PAT (which would
    /// end the Cloud-to-Cloud exception), a token, another site, a
    /// `JIRAIYA_PROFILE` naming the profile with a PAT, and the `http://`
    /// opt-in. The answers do not change.
    #[test]
    fn the_seams_ignore_a_conflicting_process_environment() {
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://env.atlassian.net")
            .with(ATLASSIAN_EMAIL, "env@example.com")
            .with(ATLASSIAN_API_TOKEN, "env-token")
            .with(
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                "https://flag.atlassian.net",
            );
        let with_profile = MapEnv::new().with(PROFILE_ENV_VAR, "work");

        let guard = EnvGuard::take();
        let _home = guard.clear_credentials();
        std::env::remove_var(ALLOW_INSECURE_HTTP_ENV);
        let expected = seam_results(&settings, &raw, &with_profile);

        for (key, value) in [
            (ATLASSIAN_PAT, "process-pat"),
            (ATLASSIAN_API_TOKEN, "process-token"),
            (ATLASSIAN_EMAIL, "process@example.com"),
            (ATLASSIAN_INSTANCE_URL, "http://process.example"),
            (ATLASSIAN_INSTANCE_OVERRIDE_ENV, "http://process.example"),
            (PROFILE_ENV_VAR, "oss"),
            (ALLOW_INSECURE_HTTP_ENV, "1"),
        ] {
            std::env::set_var(key, value);
        }
        let actual = seam_results(&settings, &raw, &with_profile);
        drop(guard);

        assert_eq!(actual, expected);
        // The issue's failure: a process PAT no longer refuses the server's
        // Cloud token another Cloud site.
        let (checks, statuses, loads, problems) = actual;
        assert_eq!(
            checks[0].as_ref().unwrap().instance_url.as_deref(),
            Some("https://work.atlassian.net")
        );
        assert!(checks[1].is_err() && checks[5].is_err(), "{checks:?}");
        assert!(!statuses[0].scopes[0].has_pat, "{statuses:?}");
        assert_eq!(statuses[2].scopes[0].profile.as_deref(), Some("work"));
        assert_eq!(
            loads[0].as_ref().unwrap().1,
            AtlassianAuth::Basic {
                email: "env@example.com".to_string(),
                api_token: Secret::from("env-token"),
            }
        );
        assert_eq!(loads[1].as_ref().unwrap().1.mode(), AuthMode::Bearer);
        assert_eq!(loads[2].as_ref().unwrap().0, "https://work.atlassian.net");
        assert!(
            loads[3]
                .as_ref()
                .unwrap_err()
                .contains("is not the site of profile 'oss'"),
            "{loads:?}"
        );
        assert!(problems.is_empty(), "{problems:?}");
    }

    #[test]
    fn an_instance_must_pass_url_validation_first() {
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new();
        let msg = check_error(
            &settings,
            &raw,
            &target(None, Some("https://work.atlassian.net@evil.example")),
        );
        assert!(
            msg.contains("must not contain a user name or password"),
            "{msg}"
        );
        assert!(!msg.contains("evil.example"), "{msg}");
        let msg = check_error(
            &settings,
            &raw,
            &target(None, Some("http://work.atlassian.net")),
        );
        assert!(msg.contains("unencrypted"), "{msg}");
        let msg = check_error(
            &settings,
            &raw,
            &target(Some("work"), Some("work.atlassian.net")),
        );
        assert!(msg.contains("does not start with https://"), "{msg}");
    }

    #[test]
    fn a_profiles_insecure_http_opt_in_is_its_own() {
        let settings = settings(
            r#"{"profiles": {
                "dc": {"env": {"ATLASSIAN_INSTANCE_URL": "http://jira.internal",
                               "JIRAIYA_ALLOW_INSECURE_HTTP": "1"}},
                "strict": {"env": {}}
            }}"#,
        );
        let raw = MapEnv::new();
        let asked = Some("http://jira.internal");
        assert!(check_call_target_with(&settings, &raw, &target(Some("dc"), asked)).is_ok());
        let msg = check_error(&settings, &raw, &target(Some("strict"), asked));
        assert!(msg.contains("unencrypted"), "{msg}");
        // A profile's own invalid instance is refused when it is selected.
        let bad = settings_with_profile_env(r#"{"ATLASSIAN_INSTANCE_URL": "bad.example"}"#);
        let msg = check_error(&bad, &raw, &target(Some("p"), None));
        assert!(msg.contains("does not start with https://"), "{msg}");
    }

    #[test]
    fn a_selected_profile_reads_only_its_own_credentials() {
        let guard = EnvGuard::take();
        // The process environment holds another site's credentials, and the
        // server-level instance override is set: neither may leak into a
        // call that selected a profile.
        let _home = guard.set_credentials("https://process.atlassian.net");
        std::env::set_var(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://flag.atlassian.net",
        );
        let settings = settings(TWO_PROFILES);

        let creds = load_credentials_for_target(&settings, &SystemEnv, &target(Some("work"), None))
            .unwrap();
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(
            creds.auth,
            AtlassianAuth::Basic {
                email: "work@example.com".to_string(),
                api_token: Secret::from("work-token"),
            }
        );
        let creds =
            load_credentials_for_target(&settings, &SystemEnv, &target(Some("oss"), None)).unwrap();
        assert_eq!(creds.instance_url, "https://jira.oss.example/jira");
        assert_eq!(creds.auth.mode(), AuthMode::Bearer);

        // A profile with no credentials of its own does not borrow them.
        let empty =
            settings_with_profile_env(r#"{"ATLASSIAN_INSTANCE_URL": "https://p.atlassian.net"}"#);
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&empty, &SystemEnv, &target(Some("p"), None)).unwrap_err()
        );
        assert!(msg.contains("profile 'p'"), "{msg}");
        drop(guard);
    }

    #[test]
    fn an_instance_alone_keeps_the_servers_credentials() {
        let guard = EnvGuard::take();
        let _home = guard.set_credentials("https://process.atlassian.net");
        let settings = settings(TWO_PROFILES);
        let creds = load_credentials_for_target(
            &settings,
            &SystemEnv,
            &target(None, Some("https://work.atlassian.net")),
        )
        .unwrap();
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(
            creds.auth,
            AtlassianAuth::Basic {
                email: "test@example.com".to_string(),
                api_token: Secret::from("test-token"),
            }
        );
        // A Cloud profile's API token may go to another configured Cloud
        // site: Atlassian runs both, and the token works on every site of
        // the account.
        let creds = load_credentials_for_target(
            &settings,
            &SystemEnv,
            &target(Some("work"), Some("https://base.atlassian.net")),
        )
        .unwrap();
        assert_eq!(creds.instance_url, "https://base.atlassian.net");
        assert_eq!(creds.auth.mode(), AuthMode::Basic);
        drop(guard);
    }

    #[test]
    fn credentials_never_go_to_a_site_run_by_someone_else() {
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new();
        // A PAT never leaves its own site, not even for a Cloud one.
        let msg = check_error(
            &settings,
            &raw,
            &target(Some("oss"), Some("https://work.atlassian.net")),
        );
        assert_eq!(
            msg,
            "instance `https://work.atlassian.net` is not the site of profile 'oss', so \
             those credentials are not sent there (only Cloud API-token credentials may go \
             to another Cloud site); select the profile configured for that site instead"
        );
        // Cloud credentials never go to a self-hosted site.
        let msg = check_error(
            &settings,
            &raw,
            &target(Some("work"), Some("https://jira.oss.example/jira")),
        );
        assert!(msg.contains("is not the site of profile 'work'"), "{msg}");
        // Nor do the server's own, which here are for a Cloud site.
        let msg = check_error(
            &settings,
            &raw,
            &target(None, Some("https://jira.oss.example/jira")),
        );
        assert!(msg.contains("is not the server's own site"), "{msg}");
        // A profile with no site of its own lends its credentials nowhere,
        // and the server's own site follows `JIRAIYA_PROFILE`.
        let settings = settings_with_profile_env(r#"{"ATLASSIAN_API_TOKEN": "t"}"#);
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://env.atlassian.net")
            .with(crate::utils::settings::PROFILE_ENV_VAR, "p");
        let msg = check_error(
            &settings,
            &raw,
            &target(Some("p"), Some("https://env.atlassian.net")),
        );
        assert!(msg.contains("is not the site of profile 'p'"), "{msg}");
        assert_eq!(
            server_instance_urls(&settings, &raw),
            ["https://env.atlassian.net"]
        );
    }

    #[test]
    fn other_errors_of_a_selected_profile_pass_through() {
        // Only a missing credential is reworded; a token conflict in the
        // profile's own map is reported as it is.
        let settings = settings_with_profile_env(
            r#"{"ATLASSIAN_INSTANCE_URL": "https://p.atlassian.net",
                "ATLASSIAN_EMAIL": "p@example.com",
                "ATLASSIAN_API_TOKEN": "t", "ATLASSIAN_PAT": "pat"}"#,
        );
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&settings, &MapEnv::new(), &target(Some("p"), None))
                .unwrap_err()
        );
        assert!(msg.contains("conflict"), "{msg}");
    }

    // ── rust-works/jiraiya#415: the server's sites and credentials come from one layer ──

    use crate::utils::settings::PROFILE_ENV_VAR;

    /// A self-hosted profile `dc`, as in the issue's repro.
    const DC_PROFILE: &str = r#"{"profiles": {"dc": {"env": {
        "ATLASSIAN_INSTANCE_URL": "https://jira.dc.example",
        "ATLASSIAN_PAT": "dc-pat"}}}}"#;

    #[test]
    fn an_instance_override_never_pairs_the_process_token_with_a_profiles_site() {
        // The issue's repro: the server process holds a Cloud URL, email and
        // token, `JIRAIYA_PROFILE=dc` names a self-hosted profile, and a call
        // asks for that profile's site without selecting the profile.
        let guard = EnvGuard::take();
        let _home = guard.set_credentials("https://cloud.atlassian.net");
        std::env::set_var(PROFILE_ENV_VAR, "dc");
        let dc_site = target(None, Some("https://jira.dc.example"));

        // The site gets the profile's own credentials, never the process token.
        let creds =
            load_credentials_for_target(&settings(DC_PROFILE), &SystemEnv, &dc_site).unwrap();
        assert_eq!(creds.instance_url, "https://jira.dc.example");
        assert_eq!(
            creds.auth,
            AtlassianAuth::Bearer {
                token: Secret::from("dc-pat")
            }
        );

        // A profile without credentials of its own borrows none.
        let bare = settings(
            r#"{"profiles": {"dc": {"env": {"ATLASSIAN_INSTANCE_URL": "https://jira.dc.example"}}}}"#,
        );
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&bare, &SystemEnv, &dc_site).unwrap_err()
        );
        assert!(msg.contains("profile 'dc'"), "{msg}");
        assert!(!msg.contains("test-token"), "{msg}");

        // Nor does the process URL count as a site of the profile's credentials.
        let msg = format!(
            "{:#}",
            load_credentials_for_target(
                &settings(DC_PROFILE),
                &SystemEnv,
                &target(None, Some("https://cloud.atlassian.net"))
            )
            .unwrap_err()
        );
        assert!(msg.contains("is not the site of profile 'dc'"), "{msg}");
        drop(guard);
    }

    #[test]
    fn a_shadowed_settings_url_is_not_one_of_the_servers_sites() {
        // No profile: the process URL shadows the base `env` one, so the
        // server's credentials are configured for the process site alone.
        let settings =
            settings(r#"{"env": {"ATLASSIAN_INSTANCE_URL": "https://jira.base.example"}}"#);
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://cloud.atlassian.net")
            .with(ATLASSIAN_EMAIL, "me@example.com")
            .with(ATLASSIAN_API_TOKEN, "process-token");
        assert_eq!(
            server_instance_urls(&settings, &raw),
            ["https://cloud.atlassian.net"]
        );
        let msg = check_error(
            &settings,
            &raw,
            &target(None, Some("https://jira.base.example")),
        );
        assert!(msg.contains("is not the server's own site"), "{msg}");

        // Unshadowed, the base `env` URL is the server's site; with
        // `JIRAIYA_INSTANCE`, both are.
        let raw = MapEnv::new().with(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://jira.other.example",
        );
        assert_eq!(
            server_instance_urls(&settings, &raw),
            ["https://jira.base.example", "https://jira.other.example"]
        );
    }

    #[test]
    fn the_servers_instance_must_be_a_site_of_its_profile() {
        let settings = settings(DC_PROFILE);
        let raw = MapEnv::new().with(PROFILE_ENV_VAR, "dc").with(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://cloud.atlassian.net",
        );
        let msg = check_error(&settings, &raw, &CallTarget::default());
        assert!(
            msg.contains(
                "instance `https://cloud.atlassian.net` is not the site of profile 'dc', \
                 which JIRAIYA_PROFILE selects"
            ),
            "{msg}"
        );
        // Its own site, restated, is accepted.
        let raw = MapEnv::new()
            .with(PROFILE_ENV_VAR, "dc")
            .with(ATLASSIAN_INSTANCE_OVERRIDE_ENV, "https://JIRA.dc.example/");
        assert_eq!(
            check_call_target_with(&settings, &raw, &CallTarget::default())
                .unwrap()
                .instance_url
                .as_deref(),
            Some("https://jira.dc.example")
        );
        // The status reports that selection, its instance named by what set it.
        let status = status_with(&settings, &raw, &CallTarget::default());
        let scope = &status.scopes[0];
        assert_eq!(scope.profile.as_deref(), Some("dc"));
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://jira.dc.example")
        );
        assert_eq!(
            scope.instance_source.as_deref(),
            Some(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
        );
        // An empty `JIRAIYA_PROFILE` selects nothing.
        let raw = MapEnv::new().with(PROFILE_ENV_VAR, "");
        assert_eq!(
            check_call_target_with(&settings, &raw, &CallTarget::default()).unwrap(),
            CheckedCallTarget::default()
        );
    }

    #[test]
    fn the_ignored_process_variables_are_named_once() {
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://cloud.atlassian.net")
            .with(ATLASSIAN_EMAIL, "")
            .with(
                ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                "https://cloud.atlassian.net",
            )
            .with(ALLOW_INSECURE_HTTP_ENV, "1")
            .with("ATLASSIAN_API_TOKEN_FILE", "/definitely/not/there")
            .with(ATLASSIAN_PAT, "pat");
        let warning = |instance_ignored| {
            ignored_credentials_warning(&ignored_process_credentials(&raw, instance_ignored), "dc")
        };
        assert_eq!(
            warning(true).as_deref(),
            Some(
                "profile 'dc' is selected, so it reads its credentials from its own env map \
                 in $HOME/.jiraiya/settings.json alone; ignoring ATLASSIAN_INSTANCE_URL, \
                 JIRAIYA_INSTANCE, JIRAIYA_ALLOW_INSECURE_HTTP, ATLASSIAN_API_TOKEN_FILE, \
                 ATLASSIAN_PAT set in the process environment"
            )
        );
        assert!(!warning(false).unwrap().contains("JIRAIYA_INSTANCE"));
        assert_eq!(ignored_credentials_warning(&[], "dc"), None);

        let seen = std::sync::Mutex::new(std::collections::BTreeSet::new());
        assert!(warn_once(&seen, "w".to_string()));
        assert!(!warn_once(&seen, "w".to_string()));
        assert!(warn_once(&seen, "other".to_string()));
    }

    #[test]
    fn the_servers_selection_is_checked_at_startup() {
        let settings = settings(DC_PROFILE);
        let raw = MapEnv::new().with(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://cloud.atlassian.net",
        );
        assert!(server_selection_problems(&settings, &raw).is_empty());
        let raw = raw.with(PROFILE_ENV_VAR, "dc");
        assert_eq!(
            server_selection_problems(&settings, &raw),
            [
                "every call that does not select a profile will be refused: instance \
              `https://cloud.atlassian.net` is not the site of profile 'dc', which \
              JIRAIYA_PROFILE selects, so those credentials are not sent there (only Cloud \
              API-token credentials may go to another Cloud site); select the profile \
              configured for that site instead"
            ]
        );
        let unknown = MapEnv::new().with(PROFILE_ENV_VAR, "nope");
        assert_eq!(
            server_selection_problems(&settings, &unknown),
            [
                "every call that does not select a profile will be refused: unknown profile \
              'nope'; known profiles: dc"
            ]
        );
        // A blank `JIRAIYA_PROFILE` selects nothing.
        let blank = MapEnv::new().with(PROFILE_ENV_VAR, "  ");
        assert!(server_selection_problems(&settings, &blank).is_empty());
    }

    #[test]
    fn a_calls_own_profile_does_not_name_the_servers_credentials() {
        // The server's environment holds its own site's credentials; a call
        // selecting another, incomplete profile must not be told to copy them
        // there.
        let settings = settings(
            r#"{"profiles": {"dc": {"env": {"ATLASSIAN_INSTANCE_URL": "https://jira.dc.example"}}}}"#,
        );
        let raw = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, "https://cloud.atlassian.net")
            .with(ATLASSIAN_EMAIL, "me@example.com")
            .with(ATLASSIAN_API_TOKEN, "cloud-token");
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&settings, &raw, &target(Some("dc"), None)).unwrap_err()
        );
        assert!(msg.contains("profile 'dc'"), "{msg}");
        assert!(!msg.contains("ignored"), "{msg}");
        // The same profile selected for the whole process does name them.
        let raw = raw.with(PROFILE_ENV_VAR, "dc");
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&settings, &raw, &target(Some("dc"), None)).unwrap_err()
        );
        assert!(
            msg.contains("ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN are set in the process"),
            "{msg}"
        );
    }

    #[test]
    fn saving_to_a_profile_names_an_ignored_insecure_http_opt_in() {
        let guard = EnvGuard::take();
        std::env::set_var(ALLOW_INSECURE_HTTP_ENV, "1");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"profiles":{"dc":{"env":{}}}}"#).unwrap();
        let msg = format!(
            "{:#}",
            check_instance_url_to_save(&path, Some("dc"), "http://jira.internal").unwrap_err()
        );
        assert!(
            msg.starts_with(
                "JIRAIYA_ALLOW_INSECURE_HTTP is set in the process environment but ignored, \
                 because profile 'dc' is selected: set it in that profile's env map: "
            ),
            "{msg}"
        );
        std::env::remove_var(ALLOW_INSECURE_HTTP_ENV);
        let msg = format!(
            "{:#}",
            check_instance_url_to_save(&path, Some("dc"), "http://jira.internal").unwrap_err()
        );
        assert!(!msg.contains("ignored"), "{msg}");
        drop(guard);
    }

    #[test]
    fn a_missing_value_names_only_the_ignored_variables_that_would_supply_it() {
        let settings = settings(
            r#"{"profiles": {"p": {"env": {
                "ATLASSIAN_INSTANCE_URL": "https://p.atlassian.net",
                "ATLASSIAN_EMAIL": "p@example.com"}}}}"#,
        );
        let raw = MapEnv::new()
            .with(PROFILE_ENV_VAR, "p")
            .with(ATLASSIAN_INSTANCE_URL, "https://cloud.atlassian.net")
            .with(ATLASSIAN_EMAIL, "me@example.com")
            .with("ATLASSIAN_API_TOKEN_COMMAND", "/definitely/not/there");
        let msg = format!(
            "{:#}",
            load_credentials_for_target(&settings, &raw, &target(Some("p"), None)).unwrap_err()
        );
        assert!(
            msg.contains(
                " ATLASSIAN_API_TOKEN_COMMAND is set in the process environment but ignored, \
                 because profile 'p' is selected"
            ),
            "{msg}"
        );
        assert!(!msg.contains("ATLASSIAN_EMAIL is set"), "{msg}");
    }

    #[tokio::test(flavor = "current_thread")]
    async fn jiraiya_profile_reads_the_credentials_from_the_profile_alone() {
        let guard = EnvGuard::take();
        let dir = guard.set_credentials("https://process.atlassian.net");
        let jiraiya_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&jiraiya_dir).unwrap();
        fs::write(jiraiya_dir.join("settings.json"), TWO_PROFILES).unwrap();
        std::env::set_var(PROFILE_ENV_VAR, "work");

        // The server's own selection: no call target in scope.
        let creds = load_credentials().unwrap();
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(
            creds.auth,
            AtlassianAuth::Basic {
                email: "work@example.com".to_string(),
                api_token: Secret::from("work-token"),
            }
        );
        let status = status();
        assert_eq!(status.scopes[0].profile.as_deref(), Some("work"));
        assert_eq!(
            status.scopes[0].instance_url.as_deref(),
            Some("https://work.atlassian.net")
        );

        // So does a caller's explicit instance, paired with the profile.
        let creds = load_credentials_with_instance(Some("https://WORK.atlassian.net/")).unwrap();
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(creds.auth.mode(), AuthMode::Basic);
        let msg = format!(
            "{:#}",
            load_credentials_with_instance(Some("https://jira.oss.example/jira")).unwrap_err()
        );
        assert!(msg.contains("is not the site of profile 'work'"), "{msg}");

        // The server's `JIRAIYA_INSTANCE` is checked against the profile.
        std::env::set_var(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://jira.oss.example/jira",
        );
        let msg = format!("{:#}", load_credentials().unwrap_err());
        assert!(msg.contains("is not the site of profile 'work'"), "{msg}");
        drop(guard);
    }

    /// rust-works/jiraiya#421: a profile's `ATLASSIAN_API_TOKEN_ENV` takes
    /// the token from a variable the process environment holds, while the
    /// exported `ATLASSIAN_API_TOKEN` stays ignored.
    #[test]
    fn a_profiles_env_companion_takes_the_token_from_the_process() {
        const WORK_TOKEN: &str = "JIRAIYA_TEST_I421_WORK_TOKEN";
        let guard = EnvGuard::take();
        let dir = guard.set_credentials("https://process.atlassian.net");
        let jiraiya_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&jiraiya_dir).unwrap();
        fs::write(
            jiraiya_dir.join("settings.json"),
            r#"{"profiles": {"work": {"env": {
                "ATLASSIAN_INSTANCE_URL": "https://work.atlassian.net",
                "ATLASSIAN_EMAIL": "work@example.com",
                "ATLASSIAN_API_TOKEN_ENV": "JIRAIYA_TEST_I421_WORK_TOKEN"}}}}"#,
        )
        .unwrap();
        std::env::set_var(PROFILE_ENV_VAR, "work");
        std::env::set_var(WORK_TOKEN, "injected-work-token");

        let creds = load_credentials();
        let status = status();
        std::env::remove_var(WORK_TOKEN);
        let unset = format!("{:#}", load_credentials().unwrap_err());
        drop(guard);

        let creds = creds.unwrap();
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(
            creds.auth,
            AtlassianAuth::Basic {
                email: "work@example.com".to_string(),
                api_token: Secret::from("injected-work-token"),
            }
        );
        // Reported as configured without reading the variable.
        assert!(status.scopes[0].has_token);
        assert!(
            unset.contains(
                "ATLASSIAN_API_TOKEN_ENV names JIRAIYA_TEST_I421_WORK_TOKEN, which is not set"
            ),
            "{unset}"
        );
    }

    #[tokio::test]
    async fn only_a_selection_with_a_profile_counts_as_profile_selected() {
        assert!(!profile_selected());
        assert!(
            !with_call_target(target(None, Some("https://a.example")), async {
                profile_selected()
            })
            .await
        );
        assert!(with_call_target(target(Some("p"), None), async { profile_selected() }).await);
    }

    #[test]
    fn a_refused_selection_runs_no_secret_helper() {
        let settings = settings_with_profile_env(
            r#"{"ATLASSIAN_INSTANCE_URL": "https://p.atlassian.net",
                "ATLASSIAN_PAT_COMMAND": "/does/not/exist"}"#,
        );
        let msg = format!(
            "{:#}",
            load_credentials_for_target(
                &settings,
                &MapEnv::new(),
                &target(Some("p"), Some("https://other.atlassian.net"))
            )
            .unwrap_err()
        );
        assert!(msg.contains("is not a configured site"), "{msg}");
        assert!(!msg.contains("/does/not/exist"), "{msg}");
    }

    #[tokio::test]
    async fn load_credentials_and_status_honour_the_call_target() {
        let guard = EnvGuard::take();
        let dir = guard.set_credentials("https://process.atlassian.net");
        let jiraiya_dir = dir.path().join(".jiraiya");
        fs::create_dir_all(&jiraiya_dir).unwrap();
        fs::write(jiraiya_dir.join("settings.json"), TWO_PROFILES).unwrap();

        assert_eq!(current_call_target(), None);
        let creds = load_credentials().unwrap();
        assert_eq!(creds.instance_url, "https://process.atlassian.net");

        let (creds, status, checked) = with_call_target(target(Some("work"), None), async {
            (
                load_credentials().unwrap(),
                status(),
                check_call_target(&current_call_target().unwrap()).unwrap(),
            )
        })
        .await;
        assert_eq!(creds.instance_url, "https://work.atlassian.net");
        assert_eq!(status.scopes[0].profile.as_deref(), Some("work"));
        assert_eq!(checked.profile.as_deref(), Some("work"));

        // An empty selection is the server's own.
        let creds =
            with_call_target(CallTarget::default(), async { load_credentials().unwrap() }).await;
        assert_eq!(creds.instance_url, "https://process.atlassian.net");
        drop(guard);
    }

    #[test]
    fn status_lists_every_profile_without_resolving_secrets() {
        let marker = tempfile::tempdir().unwrap();
        let ran = marker.path().join("ran");
        // Built as JSON, so a Windows path's backslashes are escaped.
        let settings = settings(
            &serde_json::json!({"profiles": {
                "work": {"env": {"ATLASSIAN_INSTANCE_URL": "https://work.atlassian.net",
                                 "ATLASSIAN_EMAIL": "work@example.com",
                                 "ATLASSIAN_API_TOKEN_COMMAND": format!("touch {}", ran.display())}},
                "half": {"env": {"ATLASSIAN_EMAIL": "half@example.com"}}
            }})
            .to_string(),
        );
        let status = status_with(&settings, &MapEnv::new(), &CallTarget::default());
        assert!(!ran.exists(), "listing ran a secret command");
        let names: Vec<_> = status.profiles.iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["half", "work"]);
        let work = &status.profiles[1];
        assert_eq!(work.profile.as_deref(), Some("work"));
        assert!(work.has_email && work.has_token && !work.has_pat);
        assert_eq!(work.configuration_state, ConfigurationState::Configured);
        assert_eq!(
            work.instance_source.as_deref(),
            Some(
                "ATLASSIAN_INSTANCE_URL from the profile 'work' env map in \
                 $HOME/.jiraiya/settings.json"
            )
        );
        let half = &status.profiles[0];
        assert_eq!(half.configuration_state, ConfigurationState::Incomplete);
        assert_eq!(half.instance_source, None);
        let yaml = serde_norway::to_string(&status).unwrap();
        assert!(!yaml.contains("touch"), "{yaml}");
        assert!(!yaml.contains("@example.com"), "{yaml}");
    }

    #[test]
    fn the_instance_is_named_by_what_set_it() {
        // A CLI `--instance` under a profile is `--instance`, not a tool
        // call's parameter (rust-works/jiraiya#421); a tool call's is as before.
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new();
        let cli = |instance: &str| CallTarget {
            profile: Some("work".to_string()),
            instance: Some(instance.to_string()),
            instance_origin: InstanceOrigin::CliFlag,
        };
        let other_cloud = "https://other.atlassian.net";
        let status = status_with(&settings, &raw, &cli(other_cloud));
        assert_eq!(
            status.scopes[0].instance_source.as_deref(),
            Some("`--instance`")
        );
        let status = status_with(&settings, &raw, &target(Some("work"), Some(other_cloud)));
        assert_eq!(
            status.scopes[0].instance_source.as_deref(),
            Some("the tool call's `instance` parameter")
        );

        // The server's own `JIRAIYA_PROFILE` keeps the origin of the call.
        let raw = MapEnv::new().with(crate::utils::settings::PROFILE_ENV_VAR, "work");
        let call = CallTarget {
            instance: Some(other_cloud.to_string()),
            instance_origin: InstanceOrigin::CliFlag,
            ..CallTarget::default()
        };
        assert_eq!(
            call.effective(&raw).instance_origin,
            InstanceOrigin::CliFlag
        );
    }

    #[test]
    fn status_reports_the_selection_a_call_makes() {
        let settings = settings(TWO_PROFILES);
        let raw = MapEnv::new();
        let status = status_with(&settings, &raw, &target(Some("work"), None));
        let scope = &status.scopes[0];
        assert_eq!(scope.name, "default");
        assert_eq!(scope.profile.as_deref(), Some("work"));
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://work.atlassian.net")
        );
        assert_eq!(
            scope.instance_source.as_deref(),
            Some(
                "ATLASSIAN_INSTANCE_URL from the profile 'work' env map in \
                 $HOME/.jiraiya/settings.json"
            )
        );

        let status = status_with(
            &settings,
            &raw,
            &target(Some("work"), Some("https://jira.oss.example/jira")),
        );
        let scope = &status.scopes[0];
        assert_eq!(
            scope.instance_url.as_deref(),
            Some("https://jira.oss.example/jira")
        );
        assert_eq!(
            scope.instance_source.as_deref(),
            Some(InstanceOrigin::ToolCall.source())
        );

        // Without a profile: the server's own, with the call's instance in
        // front of the server-level override.
        let raw = MapEnv::new().with(
            ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            "https://flag.atlassian.net",
        );
        let status = status_with(&settings, &raw, &CallTarget::default());
        assert_eq!(
            status.scopes[0].instance_source.as_deref(),
            Some(ATLASSIAN_INSTANCE_OVERRIDE_ENV)
        );
        assert_eq!(status.scopes[0].profile, None);
        let status = status_with(
            &settings,
            &raw,
            &target(None, Some("https://work.atlassian.net")),
        );
        assert_eq!(
            status.scopes[0].instance_url.as_deref(),
            Some("https://work.atlassian.net")
        );
        assert_eq!(
            status.scopes[0].instance_source.as_deref(),
            Some(InstanceOrigin::ToolCall.source())
        );
        let raw = MapEnv::new().with(crate::utils::settings::PROFILE_ENV_VAR, "oss");
        let status = status_with(&settings, &raw, &CallTarget::default());
        assert_eq!(status.scopes[0].profile.as_deref(), Some("oss"));
    }

    // ---- OAuth 2.0 logins (issue #606) ----

    const OAUTH_SITE: &str = "https://example.atlassian.net";
    const OAUTH_ACCESS: &str = "oauth-access-secret";
    const OAUTH_REFRESH: &str = "oauth-refresh-secret";

    /// The environment a `jiraiya login` leaves in `settings.json`.
    fn oauth_env() -> MapEnv {
        MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", OAUTH_ACCESS)
            .with("ATLASSIAN_OAUTH_REFRESH_TOKEN", OAUTH_REFRESH)
            .with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-1")
            .with("ATLASSIAN_OAUTH_SCOPES", "read:jira-work offline_access")
            .with("ATLASSIAN_OAUTH_EXPIRES_AT", "1800000000")
    }

    fn oauth_login(credentials: &AtlassianCredentials) -> &OAuthCredentials {
        match &credentials.auth {
            AtlassianAuth::OAuth(login) => login,
            other => panic!("not an OAuth login: {other:?}"),
        }
    }

    #[test]
    fn an_oauth_login_is_loaded_from_the_environment() {
        let credentials = load_credentials_from(&oauth_env(), None, None).unwrap();
        assert_eq!(credentials.instance_url, OAUTH_SITE);
        assert_eq!(credentials.auth.mode(), AuthMode::OAuth);
        // The deployment is Cloud, as for an API token.
        assert_eq!(credentials.auth.mode().deployment(), AuthMode::Basic);
        assert_eq!(AuthMode::Bearer.deployment(), AuthMode::Bearer);
        let login = oauth_login(&credentials);
        assert_eq!(login.cloud_id, "cloud-1");
        assert_eq!(login.scopes, ["read:jira-work", "offline_access"]);
        assert_eq!(login.expires_at, Some(1_800_000_000));
        assert_eq!(
            login.access_token.as_ref().unwrap().expose_secret(),
            OAUTH_ACCESS
        );
        credentials.auth.validate().unwrap();
        let shown = format!("{credentials:?}");
        assert!(
            !shown.contains(OAUTH_ACCESS) && !shown.contains(OAUTH_REFRESH),
            "{shown}"
        );
    }

    #[test]
    fn an_oauth_login_with_only_a_refresh_token_is_usable() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_REFRESH_TOKEN", OAUTH_REFRESH)
            .with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-1");
        let credentials = load_credentials_from(&env, None, None).unwrap();
        assert!(oauth_login(&credentials).access_token.is_none());
    }

    #[test]
    fn an_oauth_login_without_a_site_id_is_incomplete() {
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", OAUTH_ACCESS);
        let error = load_credentials_from(&env, None, None).unwrap_err();
        assert!(
            format!("{error:#}").contains("ATLASSIAN_OAUTH_CLOUD_ID"),
            "{error:#}"
        );
        assert!(!format!("{error:#}").contains(OAUTH_ACCESS));
    }

    #[test]
    fn an_oauth_login_and_an_api_token_conflict() {
        for (key, value) in [(ATLASSIAN_API_TOKEN, "api"), (ATLASSIAN_PAT, "pat")] {
            let env = oauth_env()
                .with(ATLASSIAN_EMAIL, "me@example.com")
                .with(key, value);
            let message = format!("{:#}", load_credentials_from(&env, None, None).unwrap_err());
            assert!(message.contains("an OAuth login"), "{message}");
            assert!(message.contains("`jiraiya login`"), "{message}");
            assert!(
                !message.contains(OAUTH_ACCESS) && !message.contains(value),
                "{message}"
            );
            let status = scope_status_from(&env);
            assert_eq!(status.configuration_state, ConfigurationState::Conflict);
            assert_eq!(status.auth_mode, None);
        }
    }

    #[test]
    fn an_oauth_login_is_for_the_site_it_was_made_on() {
        let env = oauth_env();
        let same =
            load_credentials_from(&env, None, Some("https://example.atlassian.net/")).unwrap();
        assert_eq!(same.instance_url, OAUTH_SITE);
        let error =
            load_credentials_from(&env, None, Some("https://other.atlassian.net")).unwrap_err();
        let message = format!("{error:#}");
        assert!(
            message.contains("is not the site of the OAuth login"),
            "{message}"
        );
        assert!(message.contains(OAUTH_SITE), "{message}");
    }

    #[test]
    fn an_oauth_login_with_a_bad_token_is_refused() {
        let blank = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-1")
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "   ");
        assert!(load_credentials_from(&blank, None, None).is_err());
        let control = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-1")
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "a\nb");
        let message = format!(
            "{:#}",
            load_credentials_from(&control, None, None).unwrap_err()
        );
        assert!(message.contains("control characters"), "{message}");

        let nothing = AtlassianAuth::OAuth(Box::new(OAuthCredentials {
            access_token: None,
            refresh_token: None,
            expires_at: None,
            cloud_id: String::new(),
            scopes: Vec::new(),
            account_id: None,
            home: oauth::TokenHome::default(),
            runtime: oauth::OAuthRuntime::default(),
        }));
        assert!(nothing.validate().is_err());
    }

    #[test]
    fn the_status_of_an_oauth_login_names_the_site_and_never_a_token() {
        let status = scope_status_from(&oauth_env());
        assert!(status.has_oauth && !status.has_token && !status.has_pat);
        assert_eq!(status.auth_mode, Some(AuthMode::OAuth));
        assert_eq!(status.configuration_state, ConfigurationState::Configured);
        let oauth = status.oauth.as_ref().unwrap();
        assert_eq!(oauth.cloud_id.as_deref(), Some("cloud-1"));
        assert_eq!(oauth.scopes, ["read:jira-work", "offline_access"]);
        assert!(oauth.has_refresh_token);
        assert_eq!(
            oauth.access_token_expires.as_deref(),
            Some("2027-01-15T08:00:00Z")
        );
        let yaml = serde_norway::to_string(&status).unwrap();
        let json = serde_json::to_string(&status).unwrap();
        for shown in [yaml, json] {
            assert!(
                !shown.contains(OAUTH_ACCESS) && !shown.contains(OAUTH_REFRESH),
                "{shown}"
            );
            assert!(shown.contains("oauth"), "{shown}");
        }
        // A status without a login says nothing about one.
        let none = serde_json::to_string(&scope_status_from(&MapEnv::new())).unwrap();
        assert!(!none.contains("oauth"), "{none}");
    }

    #[test]
    fn an_oauth_login_with_no_site_is_incomplete_and_one_with_no_token_is_not_oauth() {
        let env = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN", OAUTH_ACCESS);
        assert_eq!(
            scope_status_from(&env).configuration_state,
            ConfigurationState::Incomplete
        );
        let env = MapEnv::new().with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE);
        let status = scope_status_from(&env);
        assert!(!status.has_oauth);
        assert!(status.oauth.is_none());
    }

    #[test]
    fn the_status_says_when_an_oauth_login_cannot_be_refreshed() {
        let stored = settings(&format!(
            r#"{{"env": {{"ATLASSIAN_INSTANCE_URL": "{OAUTH_SITE}",
                         "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}",
                         "ATLASSIAN_OAUTH_REFRESH_TOKEN_COMMAND": "/does/not/run"}},
               "profiles": {{"p": {{"env": {{"ATLASSIAN_INSTANCE_URL": "{OAUTH_SITE}",
                         "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}"}}}}}}}}"#
        ));
        let status = status_with(&stored, &MapEnv::new(), &CallTarget::default());
        let oauth = status.scopes[0].oauth.as_ref().unwrap();
        assert!(oauth
            .read_only
            .as_deref()
            .unwrap()
            .contains("ATLASSIAN_OAUTH_REFRESH_TOKEN_COMMAND"));
        // The profile's tokens are in the file: they can be written back.
        let profile = status.profiles[0].oauth.as_ref().unwrap();
        assert_eq!(profile.read_only, None);

        let exported = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "from-the-process");
        let status = status_with(&stored, &exported, &CallTarget::default());
        let reason = status.scopes[0]
            .oauth
            .as_ref()
            .unwrap()
            .read_only
            .clone()
            .unwrap();
        assert!(reason.contains("process environment"), "{reason}");
        assert!(!reason.contains("from-the-process"));
    }

    #[test]
    fn a_profile_keeps_an_oauth_login_apart_and_ignores_exported_tokens() {
        let stored = settings(&format!(
            r#"{{"profiles": {{"p": {{"env": {{"ATLASSIAN_INSTANCE_URL": "{OAUTH_SITE}",
                         "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}"}}}}}}}}"#
        ));
        let exported = MapEnv::new().with("ATLASSIAN_OAUTH_REFRESH_TOKEN", "exported");
        let credentials =
            load_credentials_for_target(&stored, &exported, &target(Some("p"), None)).unwrap();
        let login = oauth_login(&credentials);
        assert_eq!(login.home.profile.as_deref(), Some("p"));
        assert!(login.refresh_token.is_none());
        assert_eq!(login.home.read_only, None);
        // The exported token is named as ignored.
        let ignored = ignored_process_credentials(&exported, false);
        assert_eq!(
            ignored,
            [(
                "ATLASSIAN_OAUTH_REFRESH_TOKEN",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN".to_string()
            )]
        );
    }

    #[test]
    fn without_a_profile_the_login_knows_what_made_it_read_only() {
        let stored = settings(r#"{"env": {}}"#);
        let raw = oauth_env();
        let credentials =
            load_credentials_for_target(&stored, &raw, &CallTarget::default()).unwrap();
        let login = oauth_login(&credentials);
        assert!(login
            .home
            .read_only
            .as_deref()
            .unwrap()
            .contains("process environment"));
        assert_eq!(login.home.settings_path, None);
        // With the settings location attached, it can be refreshed only when it
        // is writable.
        let located = locate_tokens(credentials);
        assert!(
            oauth_login(&located).home.settings_path.is_some()
                || Settings::get_settings_path().is_err()
        );
    }

    #[test]
    fn an_oauth_login_reaches_only_its_own_site_across_a_call_target() {
        let stored = settings(&format!(
            r#"{{"env": {{"ATLASSIAN_INSTANCE_URL": "{OAUTH_SITE}",
                         "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}"}}}}"#
        ));
        let other = "https://other.atlassian.net";
        // An API token reaches every Cloud site of its account; an OAuth login
        // is for one.
        let message = check_error(&stored, &MapEnv::new(), &target(None, Some(other)));
        assert!(message.contains("is not a configured site"), "{message}");
        assert!(
            check_call_target_with(&stored, &MapEnv::new(), &target(None, Some(OAUTH_SITE)))
                .is_ok()
        );
    }

    /// A login as `jiraiya login` saves it: the site and the cloud ID together.
    fn stored_login(site: &str) -> Settings {
        settings(&format!(
            r#"{{"env": {{"ATLASSIAN_INSTANCE_URL": "{site}",
                         "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}"}}}}"#
        ))
    }

    fn load_error_of(stored: &Settings, raw: &MapEnv, call: &CallTarget) -> String {
        format!(
            "{:#}",
            load_credentials_for_target(stored, raw, call).unwrap_err()
        )
    }

    #[test]
    fn an_exported_site_cannot_be_paired_with_a_stored_logins_cloud_id() {
        let raw = MapEnv::new().with(ATLASSIAN_INSTANCE_URL, "https://other.atlassian.net");
        let message = load_error_of(&stored_login(OAUTH_SITE), &raw, &CallTarget::default());
        assert!(
            message.contains("is not the site of the OAuth login"),
            "{message}"
        );
    }

    #[test]
    fn an_exported_cloud_id_cannot_be_paired_with_a_stored_site() {
        let raw = MapEnv::new().with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-2");
        let message = load_error_of(&stored_login(OAUTH_SITE), &raw, &CallTarget::default());
        assert!(message.contains("records no site"), "{message}");
        assert!(message.contains("ATLASSIAN_OAUTH_CLOUD_ID"), "{message}");
    }

    #[test]
    fn an_oauth_login_with_no_recorded_site_takes_no_other() {
        let stored = settings(&format!(
            r#"{{"env": {{"ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                         "ATLASSIAN_OAUTH_ACCESS_TOKEN": "{OAUTH_ACCESS}"}}}}"#
        ));
        let error = load_credentials_from(
            &stored.env_source_with(&MapEnv::new()),
            None,
            Some("https://other.atlassian.net"),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains("records no site"),
            "{error:#}"
        );
    }

    #[test]
    fn a_login_exported_whole_or_a_token_beside_a_stored_site_still_loads() {
        // Everything from the process environment.
        let credentials =
            load_credentials_for_target(&Settings::default(), &oauth_env(), &CallTarget::default())
                .unwrap();
        assert_eq!(oauth_login(&credentials).cloud_id, "cloud-1");
        // An exported token beside the site and cloud ID the file holds.
        let raw = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "exported");
        let credentials =
            load_credentials_for_target(&stored_login(OAUTH_SITE), &raw, &CallTarget::default())
                .unwrap();
        assert_eq!(credentials.instance_url, OAUTH_SITE);
        // An exported site that names the same one changes nothing.
        let raw = MapEnv::new().with(ATLASSIAN_INSTANCE_URL, "https://Example.atlassian.net:443/");
        load_credentials_for_target(&stored_login(OAUTH_SITE), &raw, &CallTarget::default())
            .unwrap();
    }

    #[test]
    fn an_oauth_site_that_is_not_normalised_is_the_same_site() {
        for written in [
            "https://Example.Atlassian.net",
            "https://example.atlassian.net:443",
            "  https://example.atlassian.net/  ",
            "HTTPS://EXAMPLE.ATLASSIAN.NET:443/",
        ] {
            let credentials = load_credentials_for_target(
                &stored_login(written),
                &MapEnv::new(),
                &CallTarget::default(),
            )
            .unwrap_or_else(|error| panic!("{written}: {error:#}"));
            assert_eq!(credentials.instance_url, OAUTH_SITE, "{written}");
            load_credentials_from(
                &stored_login(written).env_source_with(&MapEnv::new()),
                None,
                Some(OAUTH_SITE),
            )
            .unwrap_or_else(|error| panic!("{written}: {error:#}"));
        }
    }

    #[test]
    fn the_status_of_an_oauth_login_that_cannot_be_loaded_is_incomplete() {
        // No cloud ID.
        let env = MapEnv::new()
            .with(ATLASSIAN_INSTANCE_URL, OAUTH_SITE)
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", OAUTH_ACCESS);
        assert_eq!(
            scope_status_from(&env).configuration_state,
            ConfigurationState::Incomplete
        );
        // A cloud ID exported without the site it is for.
        let raw = MapEnv::new().with("ATLASSIAN_OAUTH_CLOUD_ID", "cloud-2");
        let status = status_with(&stored_login(OAUTH_SITE), &raw, &CallTarget::default());
        assert_eq!(
            status.scopes[0].configuration_state,
            ConfigurationState::Incomplete
        );
        let status = status_with(
            &stored_login(OAUTH_SITE),
            &MapEnv::new(),
            &CallTarget::default(),
        );
        assert_eq!(
            status.scopes[0].configuration_state,
            ConfigurationState::Configured
        );
    }

    #[test]
    fn saving_an_api_token_or_a_pat_removes_an_oauth_login() {
        for (auth, key) in [
            (
                AtlassianAuth::Basic {
                    email: "me@example.com".to_string(),
                    api_token: "t".into(),
                },
                "ATLASSIAN_API_TOKEN",
            ),
            (AtlassianAuth::Bearer { token: "p".into() }, "ATLASSIAN_PAT"),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("settings.json");
            fs::write(
                &path,
                r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "a", "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r",
                    "ATLASSIAN_OAUTH_CLOUD_ID": "c", "ATLASSIAN_OAUTH_SCOPES": "s",
                    "ATLASSIAN_OAUTH_EXPIRES_AT": "1", "JIRAIYA_OAUTH_CLIENT_ID": "id"}}"#,
            )
            .unwrap();
            let credentials = AtlassianCredentials {
                instance_url: OAUTH_SITE.to_string(),
                auth,
            };
            save_credentials_to(&path, None, &credentials).unwrap();
            let saved: serde_json::Value =
                serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
            let env = saved["env"].as_object().unwrap();
            assert!(env.contains_key(key));
            assert!(
                !env.keys().any(|k| k.starts_with("ATLASSIAN_OAUTH_")),
                "{env:?}"
            );
            // The app stays, so the next `jiraiya login` still works.
            assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], "id");
        }
    }

    #[test]
    fn an_oauth_login_is_not_saved_by_auth_login() {
        let dir = tempfile::tempdir().unwrap();
        let credentials = load_credentials_from(&oauth_env(), None, None).unwrap();
        let error =
            save_credentials_to(&dir.path().join("settings.json"), None, &credentials).unwrap_err();
        assert!(format!("{error:#}").contains("`jiraiya login`"));
    }

    #[test]
    fn logging_out_removes_the_oauth_login_but_leaves_the_users_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_INSTANCE_URL": "u", "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a",
                "ATLASSIAN_OAUTH_CLOUD_ID": "c", "JIRAIYA_OAUTH_CLIENT_ID": "id",
                "JIRAIYA_OAUTH_CLIENT_SECRET": "s", "KEEP": "me"}}"#,
        )
        .unwrap();
        assert!(remove_credentials_at(&path, None).unwrap());
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            saved["env"],
            serde_json::json!({
                "JIRAIYA_OAUTH_CLIENT_ID": "id",
                "JIRAIYA_OAUTH_CLIENT_SECRET": "s",
                "KEEP": "me",
            })
        );
    }

    #[test]
    fn the_oauth_mode_is_named_oauth_and_is_not_a_choice_of_auth_login() {
        assert_eq!(
            serde_json::to_string(&AuthMode::OAuth).unwrap(),
            "\"oauth\""
        );
        assert!(<AuthMode as clap::ValueEnum>::value_variants()
            .iter()
            .all(|mode| *mode != AuthMode::OAuth));
    }

    #[test]
    fn a_saved_account_is_loaded_only_with_the_tokens_it_is_of() {
        let pairs = oauth_store::account_pairs(
            "acct-1",
            Some(&Secret::new(OAUTH_ACCESS)),
            Some(&Secret::new(OAUTH_REFRESH)),
        );
        let mut env = serde_json::json!({
            "ATLASSIAN_INSTANCE_URL": OAUTH_SITE,
            "ATLASSIAN_OAUTH_ACCESS_TOKEN": OAUTH_ACCESS,
            "ATLASSIAN_OAUTH_REFRESH_TOKEN": OAUTH_REFRESH,
            "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
        });
        for (key, value) in pairs {
            env[key] = value.into();
        }
        let saved = settings(
            &serde_json::json!({"env": env, "profiles": {"work": {"env": env}}}).to_string(),
        );
        let account = |raw: &MapEnv, profile: Option<&str>| {
            let call = target(profile, None);
            let loaded = load_credentials_for_target(&saved, raw, &call).unwrap();
            oauth_login(&loaded).account_id.clone()
        };
        assert_eq!(account(&MapEnv::new(), None).as_deref(), Some("acct-1"));
        assert_eq!(
            account(&MapEnv::new(), Some("work")).as_deref(),
            Some("acct-1")
        );
        // Tokens from the environment, another's or even the same.
        for value in ["another-token", OAUTH_ACCESS] {
            let raw = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN", value);
            assert_eq!(account(&raw, None), None, "{value}");
            // A profile does not read the process environment.
            assert_eq!(account(&raw, Some("work")).as_deref(), Some("acct-1"));
        }
        // An account named in the environment is never read.
        let raw = MapEnv::new().with("ATLASSIAN_OAUTH_ACCOUNT_ID", "from-env");
        assert_eq!(account(&raw, None).as_deref(), Some("acct-1"));

        // A `_FILE` form beside the saved tokens.
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("token");
        crate::utils::fs::write_atomic_0600(&file, OAUTH_REFRESH.as_bytes()).unwrap();
        let mut from_file = env.clone();
        from_file
            .as_object_mut()
            .unwrap()
            .remove("ATLASSIAN_OAUTH_REFRESH_TOKEN");
        from_file["ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE"] = file.to_str().unwrap().into();
        let from_file = settings(&serde_json::json!({"env": from_file}).to_string());
        let loaded =
            load_credentials_for_target(&from_file, &MapEnv::new(), &target(None, None)).unwrap();
        assert_eq!(oauth_login(&loaded).account_id, None);
    }

    #[test]
    fn a_logout_removes_the_saved_account() {
        for key in [
            "ATLASSIAN_OAUTH_ACCOUNT_ID",
            "ATLASSIAN_OAUTH_ACCOUNT_TOKENS",
        ] {
            assert!(credential_keys().contains(&key));
            assert!(oauth_login_keys().contains(&key));
        }
    }
}
