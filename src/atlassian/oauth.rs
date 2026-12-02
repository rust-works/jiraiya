//! OAuth 2.0 (3LO) sign-in to Atlassian Cloud (rust-works/jiraiya#606).
//!
//! `jiraiya login` runs the authorization-code flow in the user's browser, with
//! an OAuth app the user registered themselves: a loopback listener receives the
//! redirect ([`listener`]), the code is exchanged at Atlassian's authorization
//! server ([`server`]), the site is found through `accessible-resources`, and
//! the tokens are saved where the other credentials live ([`store`]). Later
//! requests send the access token to Atlassian's API gateway instead of the site
//! ([`gateway`]), and refresh it when it expires ([`session`]).
//!
//! What this module does not know, because Atlassian's documentation does not
//! say and no OAuth app was available to try, is listed in `docs/oauth.md`.
//!
//! # Where tokens go
//!
//! A token is sent only to the authorization server and the API gateway. The
//! authorization server's address and the gateway's are values of
//! [`OAuthEndpoints`], which tests replace with mock servers; nothing in the
//! environment can redirect them.

pub mod flow;
pub mod gateway;
pub mod listener;
pub mod server;
pub mod session;
pub mod store;

use std::path::PathBuf;

use anyhow::Result;

use crate::utils::env::{EnvSource, SnapshotEnv};
use crate::utils::secret::Secret;
use crate::utils::secret_env::{secret_var, spellings, COMMAND_TIMEOUT_VAR, COMMAND_TTL_VAR};

/// The OAuth access token, as saved in a profile's `env` map.
pub const ATLASSIAN_OAUTH_ACCESS_TOKEN: &str = "ATLASSIAN_OAUTH_ACCESS_TOKEN";

/// The OAuth refresh token, as saved in a profile's `env` map.
pub const ATLASSIAN_OAUTH_REFRESH_TOKEN: &str = "ATLASSIAN_OAUTH_REFRESH_TOKEN";

/// When the access token expires, in seconds since the Unix epoch.
pub const ATLASSIAN_OAUTH_EXPIRES_AT: &str = "ATLASSIAN_OAUTH_EXPIRES_AT";

/// The cloud ID of the site the tokens are for.
pub const ATLASSIAN_OAUTH_CLOUD_ID: &str = "ATLASSIAN_OAUTH_CLOUD_ID";

/// The scopes the grant covers, separated by spaces.
pub const ATLASSIAN_OAUTH_SCOPES: &str = "ATLASSIAN_OAUTH_SCOPES";

/// The client ID of the user's OAuth app.
pub const JIRAIYA_OAUTH_CLIENT_ID: &str = "JIRAIYA_OAUTH_CLIENT_ID";

/// The client secret of the user's OAuth app (a registered secret: it also
/// has `_FILE`, `_COMMAND` and `_ENV` forms).
pub const JIRAIYA_OAUTH_CLIENT_SECRET: &str = "JIRAIYA_OAUTH_CLIENT_SECRET";

/// The port of the loopback callback, as an alternative to `--port`.
pub const JIRAIYA_OAUTH_REDIRECT_PORT: &str = "JIRAIYA_OAUTH_REDIRECT_PORT";

/// The loopback port the callback listens on unless told otherwise. The
/// callback URL registered in the developer console must name it exactly.
pub const DEFAULT_REDIRECT_PORT: u16 = 8976;

/// The path of the callback URL.
pub const CALLBACK_PATH: &str = "/callback";

/// The scope that makes the authorization server issue a refresh token.
pub const OFFLINE_ACCESS: &str = "offline_access";

/// The classic Jira scopes requested by default.
pub const JIRA_SCOPES: [&str; 5] = [
    "read:jira-work",
    "write:jira-work",
    "read:jira-user",
    "manage:jira-project",
    "manage:jira-configuration",
];

/// The classic Confluence scopes requested by default.
pub const CONFLUENCE_SCOPES: [&str; 12] = [
    "read:confluence-content.all",
    "read:confluence-content.summary",
    "write:confluence-content",
    "read:confluence-space.summary",
    "write:confluence-space",
    "write:confluence-file",
    "read:confluence-props",
    "write:confluence-props",
    "search:confluence",
    "read:confluence-user",
    "read:confluence-groups",
    "readonly:content.attachment:confluence",
];

/// The scopes `jiraiya login` requests without `--scope`: the Jira and
/// Confluence lists and [`OFFLINE_ACCESS`].
#[must_use]
pub fn default_scopes() -> Vec<String> {
    JIRA_SCOPES
        .iter()
        .chain(CONFLUENCE_SCOPES.iter())
        .chain(std::iter::once(&OFFLINE_ACCESS))
        .map(|scope| (*scope).to_string())
        .collect()
}

/// The scopes a login asks for given `--scope` values.
///
/// Each value may be a list separated by spaces or commas. The result is
/// those scopes, or the defaults when there are none, each once and with
/// [`OFFLINE_ACCESS`] added, since without it no refresh token is issued and
/// the login would last an hour.
///
/// # Errors
///
/// A scope with a character a scope cannot have.
pub fn requested_scopes(given: &[String]) -> Result<Vec<String>> {
    let mut scopes: Vec<String> = Vec::new();
    for scope in given
        .iter()
        .flat_map(|value| value.split([' ', ',']))
        .filter(|scope| !scope.is_empty())
    {
        let valid = scope
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ':' | '.' | '-' | '_'));
        if !valid {
            anyhow::bail!(
                "`{}` is not a scope: scopes are letters, digits and `:.-_`, such as \
                 read:jira-work",
                crate::utils::terminal::line(scope)
            );
        }
        if !scopes.iter().any(|s| s == scope) {
            scopes.push(scope.to_string());
        }
    }
    if scopes.is_empty() {
        return Ok(default_scopes());
    }
    if !scopes.iter().any(|s| s == OFFLINE_ACCESS) {
        scopes.push(OFFLINE_ACCESS.to_string());
    }
    Ok(scopes)
}

/// The addresses of Atlassian's authorization server and API gateway.
///
/// A value, not configuration: only tests construct anything but the default,
/// so a token can never be sent to an address the environment chose.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthEndpoints {
    /// Where the browser is sent to sign in.
    pub authorize: String,
    /// Where codes and refresh tokens are exchanged, as JSON.
    pub token: String,
    /// Where a token is revoked. Atlassian's documentation does not list one.
    pub revoke: String,
    /// Where the sites a token covers are listed.
    pub resources: String,
    /// The API gateway's origin, to which `/ex/jira/{cloudId}/...` and
    /// `/ex/confluence/{cloudId}/...` are appended.
    pub gateway: String,
}

impl Default for OAuthEndpoints {
    fn default() -> Self {
        Self {
            authorize: "https://auth.atlassian.com/authorize".to_string(),
            token: "https://auth.atlassian.com/oauth/token".to_string(),
            revoke: "https://auth.atlassian.com/oauth/revoke".to_string(),
            resources: "https://api.atlassian.com/oauth/token/accessible-resources".to_string(),
            gateway: "https://api.atlassian.com".to_string(),
        }
    }
}

/// What the authorization server issued: the tokens and when the access token
/// stops working.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TokenSet {
    /// The access token.
    pub access_token: Secret,
    /// The refresh token, when `offline_access` was granted.
    pub refresh_token: Option<Secret>,
    /// When the access token expires, in seconds since the Unix epoch.
    pub expires_at: i64,
    /// The scopes granted, when the server said.
    pub scopes: Vec<String>,
}

/// Where tokens that rotate are written back to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenStore {
    /// The `env` map of the profile (the base map when `None`) in the
    /// settings file at `path`.
    Settings {
        /// The settings file.
        path: PathBuf,
        /// The profile whose `env` map holds the tokens.
        profile: Option<String>,
    },
    /// The tokens cannot be rewritten, for the reason given: they come from
    /// the process environment or a `_FILE`, `_COMMAND` or `_ENV` source, or
    /// the credentials were not loaded from a settings file.
    ReadOnly(String),
}

/// OAuth credentials: the tokens, the site they are for, and what a refresh
/// needs. Secrets are redacted in `Debug`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCredentials {
    /// The access token.
    pub access_token: Secret,
    /// The refresh token, if there is one.
    pub refresh_token: Option<Secret>,
    /// When the access token expires, in seconds since the Unix epoch; `None`
    /// when unknown (then it is used until the site answers 401).
    pub expires_at: Option<i64>,
    /// The cloud ID of the site, which the gateway addresses it by.
    pub cloud_id: String,
    /// The scopes the grant covers.
    pub scopes: Vec<String>,
    /// The user's OAuth app, which a refresh authenticates as.
    pub app: ClientApp,
    /// Where a rotated refresh token is saved.
    pub store: TokenStore,
    /// The authorization server and gateway.
    pub endpoints: OAuthEndpoints,
}

impl OAuthCredentials {
    /// Checks the fields a request depends on, without printing them.
    ///
    /// # Errors
    ///
    /// A blank token, a control character in a token, or a cloud ID that is
    /// not made of letters, digits and dashes (it becomes a path segment).
    pub fn validate(&self) -> Result<()> {
        let token = self.access_token.expose_secret();
        if token.trim().is_empty() {
            anyhow::bail!("Atlassian token must not be blank");
        }
        if token.chars().any(char::is_control) {
            anyhow::bail!("Atlassian token contains invalid control characters");
        }
        check_cloud_id(&self.cloud_id)
    }
}

/// Refuses a cloud ID that is not letters, digits and dashes, since the
/// gateway address is built from it.
///
/// # Errors
///
/// An empty or malformed cloud ID.
pub fn check_cloud_id(cloud_id: &str) -> Result<()> {
    let valid = !cloud_id.is_empty()
        && cloud_id.len() <= 64
        && cloud_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-');
    if valid {
        Ok(())
    } else {
        anyhow::bail!(
            "{ATLASSIAN_OAUTH_CLOUD_ID} must be the site's cloud ID (letters, digits and dashes); \
             run `jiraiya login` again"
        )
    }
}

/// The user's OAuth app: its client ID and the four spellings of its secret,
/// copied from where they were configured, unresolved.
///
/// Resolved only when a refresh needs them ([`ClientApp::resolve`]), so that a
/// `_COMMAND` helper does not run for a command that refreshes nothing.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClientApp(SnapshotEnv);

/// A client ID and secret, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedApp {
    /// The client ID.
    pub client_id: String,
    /// The client secret.
    pub client_secret: Secret,
}

impl ClientApp {
    /// Copies the app's configuration from `env`.
    pub fn from_env(env: &impl EnvSource) -> Self {
        let keys = secret_keys();
        let spellings = env.var_sources(&crate::utils::env::SecretKeys {
            value: JIRAIYA_OAUTH_CLIENT_SECRET,
            file: &keys[1],
            command: &keys[2],
            env: &keys[3],
        });
        let mut snapshot = SnapshotEnv::of(env, &[JIRAIYA_OAUTH_CLIENT_ID]);
        for (key, value) in keys.iter().zip([
            spellings.value,
            spellings.file,
            spellings.command,
            spellings.env.clone(),
        ]) {
            if let Some(value) = value.filter(|v| !v.is_empty()) {
                snapshot.insert(key, &value);
            }
        }
        // What the spellings read later: the variable `_ENV` names, and the
        // helper's limits.
        if let Some(target) = spellings.env.filter(|v| !v.is_empty()) {
            if let Some(value) = env.process_var(&target) {
                snapshot.insert(&target, &value);
            }
        }
        for key in [COMMAND_TIMEOUT_VAR, COMMAND_TTL_VAR] {
            if let Some(value) = env.var(key) {
                snapshot.insert(key, &value);
            }
        }
        Self(snapshot)
    }

    /// The client ID, if one is configured.
    #[must_use]
    pub fn client_id(&self) -> Option<String> {
        self.0
            .var(JIRAIYA_OAUTH_CLIENT_ID)
            .filter(|v| !v.is_empty())
    }

    /// The configuration to save next to the tokens, as it was given: the
    /// client ID and whichever of the secret's spellings was set.
    #[must_use]
    pub fn saved_settings(&self) -> Vec<(String, String)> {
        let keys = secret_keys();
        std::iter::once(JIRAIYA_OAUTH_CLIENT_ID.to_string())
            .chain(keys)
            .filter_map(|key| self.0.var(&key).map(|value| (key, value)))
            .collect()
    }

    /// Whether the client secret is configured in any spelling.
    #[must_use]
    pub fn has_secret(&self) -> bool {
        secret_keys()
            .iter()
            .any(|key| self.0.var(key).is_some_and(|v| !v.is_empty()))
    }

    /// Resolves the client ID and secret.
    ///
    /// # Errors
    ///
    /// The ID or the secret is not configured, or the secret's source cannot
    /// be read.
    pub fn resolve(&self) -> Result<ResolvedApp> {
        let client_id = self.client_id().ok_or_else(|| {
            anyhow::anyhow!(
                "{JIRAIYA_OAUTH_CLIENT_ID} is not set: it is the client ID of your OAuth app \
                 (see docs/oauth.md)"
            )
        })?;
        let client_secret = secret_var(&self.0, JIRAIYA_OAUTH_CLIENT_SECRET)?.ok_or_else(|| {
            anyhow::anyhow!(
                "{JIRAIYA_OAUTH_CLIENT_SECRET} is not set (or {}, {} or {}): it is the secret \
                 of your OAuth app (see docs/oauth.md)",
                secret_keys()[1],
                secret_keys()[2],
                secret_keys()[3]
            )
        })?;
        Ok(ResolvedApp {
            client_id,
            client_secret,
        })
    }
}

/// `JIRAIYA_OAUTH_CLIENT_SECRET` and its three companions.
fn secret_keys() -> [String; 4] {
    spellings(JIRAIYA_OAUTH_CLIENT_SECRET)
}

/// Why an OAuth request could not be made or was refused.
#[derive(Debug, thiserror::Error)]
pub enum OAuthError {
    /// The authorization server refused a request.
    #[error(
        "Atlassian's authorization server refused the request: HTTP {status}{}",
        detail(error, description)
    )]
    Rejected {
        /// The HTTP status.
        status: u16,
        /// The `error` code, if the body had one.
        error: Option<String>,
        /// The `error_description`, if the body had one.
        description: Option<String>,
    },

    /// The refresh token is no longer usable: it expired from inactivity, was
    /// revoked, or was already used.
    #[error(
        "the refresh token was refused (invalid_grant): it has expired, been revoked or already \
         been replaced. Run `jiraiya login` again"
    )]
    InvalidGrant,

    /// A request would have sent the token somewhere but the gateway.
    #[error("{0}")]
    Unsupported(String),

    /// The credentials cannot be refreshed.
    #[error("{0}")]
    CannotRefresh(String),
}

/// `: <error> (<description>)` for a refusal, as one line of printable text.
fn detail(error: &Option<String>, description: &Option<String>) -> String {
    let clean = |text: &str| -> String {
        crate::utils::terminal::line(text)
            .chars()
            .take(200)
            .collect()
    };
    match (error, description) {
        (Some(error), Some(description)) => {
            format!(": {} ({})", clean(error), clean(description))
        }
        (Some(error), None) => format!(": {}", clean(error)),
        (None, Some(description)) => format!(": {}", clean(description)),
        (None, None) => String::new(),
    }
}

/// The current time in seconds since the Unix epoch.
#[must_use]
pub fn unix_now() -> i64 {
    jiff::Timestamp::now().as_second()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::fixtures::{app_env, CLIENT_ID, CLIENT_SECRET};
    use super::*;
    use crate::test_support::env::MapEnv;

    #[test]
    fn the_default_scopes_are_the_jira_and_confluence_lists_and_offline_access() {
        let scopes = default_scopes();
        assert_eq!(
            scopes.len(),
            JIRA_SCOPES.len() + CONFLUENCE_SCOPES.len() + 1
        );
        assert!(scopes.contains(&"read:jira-work".to_string()));
        assert!(scopes.contains(&"search:confluence".to_string()));
        assert_eq!(scopes.last().unwrap(), OFFLINE_ACCESS);
        assert_eq!(requested_scopes(&[]).unwrap(), scopes);
    }

    #[test]
    fn requested_scopes_replace_the_defaults_and_always_ask_for_a_refresh_token() {
        let given = vec![
            "read:jira-work, write:jira-work".to_string(),
            "read:jira-work read:confluence-content.all".to_string(),
        ];
        assert_eq!(
            requested_scopes(&given).unwrap(),
            [
                "read:jira-work",
                "write:jira-work",
                "read:confluence-content.all",
                "offline_access"
            ]
        );
        let explicit = vec!["offline_access".to_string(), "read:jira-work".to_string()];
        assert_eq!(
            requested_scopes(&explicit).unwrap(),
            ["offline_access", "read:jira-work"]
        );
        assert_eq!(
            requested_scopes(&[" , ".to_string()]).unwrap(),
            default_scopes()
        );
    }

    #[test]
    fn a_scope_with_odd_characters_is_refused_without_echoing_control_characters() {
        for bad in ["read jira&x=1", "a/b", "scope\u{1b}[0m", "scope=1", "é"] {
            let error = requested_scopes(&[bad.to_string()])
                .unwrap_err()
                .to_string();
            assert!(error.contains("is not a scope"), "{bad:?}: {error}");
            assert!(!error.contains('\u{1b}'));
        }
    }

    #[test]
    fn the_cloud_id_must_be_safe_in_a_path() {
        check_cloud_id("11111111-2222-3333-4444-555555555555").unwrap();
        for bad in ["", "a/b", "..", "a b", "x?y", &"a".repeat(65)] {
            assert!(check_cloud_id(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn credentials_are_validated_without_showing_them() {
        let mut credentials = fixtures::credentials(
            TokenStore::ReadOnly("x".into()),
            OAuthEndpoints::default(),
            None,
        );
        credentials.validate().unwrap();
        credentials.access_token = Secret::new("  ");
        assert!(credentials
            .validate()
            .unwrap_err()
            .to_string()
            .contains("blank"));
        credentials.access_token = Secret::new("a\nb");
        let error = credentials.validate().unwrap_err().to_string();
        assert!(error.contains("control characters") && !error.contains('b'));
        credentials.access_token = Secret::new("ok");
        credentials.cloud_id = "a/b".to_string();
        assert!(credentials.validate().is_err());
    }

    #[test]
    fn debug_shows_no_token_and_no_client_secret() {
        let credentials = fixtures::credentials(
            TokenStore::ReadOnly("x".into()),
            OAuthEndpoints::default(),
            Some(1),
        );
        let shown = format!("{credentials:?}");
        for secret in ["access-1", "refresh-1", CLIENT_SECRET] {
            assert!(!shown.contains(secret), "{shown}");
        }
        assert!(shown.contains("<redacted>"));
        assert!(
            shown.contains("JIRAIYA_OAUTH_CLIENT_SECRET"),
            "names the keys only: {shown}"
        );
    }

    #[test]
    fn the_app_resolves_from_its_spellings() {
        let resolved = ClientApp::from_env(&app_env()).resolve().unwrap();
        assert_eq!(resolved.client_id, CLIENT_ID);
        assert_eq!(resolved.client_secret.expose_secret(), CLIENT_SECRET);
        assert!(ClientApp::from_env(&app_env()).has_secret());
    }

    #[test]
    fn the_app_is_a_copy_that_runs_no_helper_until_resolved() {
        let env = MapEnv::new().with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID).with(
            "JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND",
            "definitely-not-a-program --x",
        );
        let app = ClientApp::from_env(&env);
        assert!(app.has_secret());
        let error = app.resolve().unwrap_err().to_string();
        assert!(error.contains("definitely-not-a-program"), "{error}");
        assert!(
            error.contains("JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND"),
            "{error}"
        );
    }

    #[test]
    fn the_app_reads_a_secret_file_and_a_named_variable() {
        let (_dir, file) = crate::test_support::env::secret_file("from-file\n");
        let env = MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID)
            .with("JIRAIYA_OAUTH_CLIENT_SECRET_FILE", &file);
        let resolved = ClientApp::from_env(&env).resolve().unwrap();
        assert_eq!(resolved.client_secret.expose_secret(), "from-file");

        let env = MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID)
            .with("JIRAIYA_OAUTH_CLIENT_SECRET_ENV", "MY_APP_SECRET")
            .with("MY_APP_SECRET", "from-variable");
        let app = ClientApp::from_env(&env);
        // The copy no longer needs the source it came from.
        drop(env);
        assert_eq!(
            app.resolve().unwrap().client_secret.expose_secret(),
            "from-variable"
        );
    }

    #[test]
    fn a_missing_id_or_secret_is_named() {
        let error = ClientApp::default().resolve().unwrap_err().to_string();
        assert!(error.contains("JIRAIYA_OAUTH_CLIENT_ID"), "{error}");
        let only_id = MapEnv::new().with(JIRAIYA_OAUTH_CLIENT_ID, "x");
        let error = ClientApp::from_env(&only_id)
            .resolve()
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND"),
            "{error}"
        );
        assert!(!ClientApp::from_env(&only_id).has_secret());
        assert_eq!(ClientApp::from_env(&MapEnv::new()).client_id(), None);
    }

    #[test]
    fn the_helpers_limits_and_an_unset_env_target_are_copied() {
        let env = MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID)
            .with("JIRAIYA_OAUTH_CLIENT_SECRET_ENV", "NOT_SET_ANYWHERE")
            .with(crate::utils::secret_env::COMMAND_TIMEOUT_VAR, "5");
        let app = ClientApp::from_env(&env);
        let error = app.resolve().unwrap_err().to_string();
        assert!(error.contains("NOT_SET_ANYWHERE"), "{error}");
        assert!(format!("{app:?}").contains(crate::utils::secret_env::COMMAND_TIMEOUT_VAR));
    }

    #[test]
    fn what_is_saved_of_the_app_is_what_was_given() {
        let env = MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID)
            .with("JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND", "op read x")
            .with("UNRELATED", "y");
        let saved = ClientApp::from_env(&env).saved_settings();
        assert_eq!(
            saved,
            [
                (JIRAIYA_OAUTH_CLIENT_ID.to_string(), CLIENT_ID.to_string()),
                (
                    "JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND".to_string(),
                    "op read x".to_string()
                ),
            ]
        );
    }

    #[test]
    fn an_empty_value_does_not_count_as_set() {
        let env = MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, "")
            .with(JIRAIYA_OAUTH_CLIENT_SECRET, "");
        let app = ClientApp::from_env(&env);
        assert_eq!(app.client_id(), None);
        assert!(!app.has_secret());
    }

    #[test]
    fn a_refusal_is_one_printable_line() {
        let error = OAuthError::Rejected {
            status: 403,
            error: Some("a".repeat(500)),
            description: Some("x\ny\u{1b}[0m".to_string()),
        }
        .to_string();
        assert!(!error.contains('\n') && !error.contains('\u{1b}'));
        assert!(error.len() < 500);
        assert_eq!(
            OAuthError::Rejected {
                status: 500,
                error: None,
                description: None
            }
            .to_string(),
            "Atlassian's authorization server refused the request: HTTP 500"
        );
        assert!(OAuthError::Rejected {
            status: 1,
            error: None,
            description: Some("d".into())
        }
        .to_string()
        .ends_with(": d"));
        assert!(OAuthError::Rejected {
            status: 1,
            error: Some("e".into()),
            description: None
        }
        .to_string()
        .ends_with(": e"));
    }

    #[test]
    fn the_clock_reads_the_time() {
        assert!(unix_now() > 1_700_000_000);
    }
}

/// Fixtures for the tests of this module and of the code that uses it.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod fixtures {
    use super::*;
    use crate::test_support::env::MapEnv;

    /// A fixed "now" for sessions under test.
    pub(crate) const NOW: i64 = 2_000_000_000;

    /// The clock sessions under test read.
    pub(crate) fn now() -> i64 {
        NOW
    }

    pub(crate) const SITE: &str = "https://example.atlassian.net";
    pub(crate) const CLOUD_ID: &str = "11111111-2222-3333-4444-555555555555";
    pub(crate) const CLIENT_ID: &str = "client-id-1";
    pub(crate) const CLIENT_SECRET: &str = "client-secret-1";

    /// Endpoints that all point at `server`, whose gateway is its root.
    pub(crate) fn endpoints(server: &wiremock::MockServer) -> OAuthEndpoints {
        let uri = server.uri();
        OAuthEndpoints {
            authorize: format!("{uri}/authorize"),
            token: format!("{uri}/oauth/token"),
            revoke: format!("{uri}/oauth/revoke"),
            resources: format!("{uri}/oauth/token/accessible-resources"),
            gateway: uri,
        }
    }

    /// An environment configuring the user's OAuth app.
    pub(crate) fn app_env() -> MapEnv {
        MapEnv::new()
            .with(JIRAIYA_OAUTH_CLIENT_ID, CLIENT_ID)
            .with(JIRAIYA_OAUTH_CLIENT_SECRET, CLIENT_SECRET)
    }

    /// Credentials with the tokens `access-1` and `refresh-1`, expiring at
    /// `expires_at`, saved where `store` says.
    pub(crate) fn credentials(
        store: TokenStore,
        endpoints: OAuthEndpoints,
        expires_at: Option<i64>,
    ) -> OAuthCredentials {
        OAuthCredentials {
            access_token: Secret::new("access-1"),
            refresh_token: Some(Secret::new("refresh-1")),
            expires_at,
            cloud_id: CLOUD_ID.to_string(),
            scopes: vec!["read:jira-work".to_string()],
            app: ClientApp::from_env(&app_env()),
            store,
            endpoints,
        }
    }

    /// A settings file in `dir` holding the tokens of [`credentials`], and
    /// the store naming it.
    pub(crate) fn settings_store(dir: &std::path::Path, expires_at: i64) -> TokenStore {
        let path = dir.join("settings.json");
        let tokens = TokenSet {
            access_token: Secret::new("access-1"),
            refresh_token: Some(Secret::new("refresh-1")),
            expires_at,
            scopes: vec!["read:jira-work".to_string()],
        };
        store::write_tokens(&path, None, &tokens).unwrap();
        TokenStore::Settings {
            path,
            profile: None,
        }
    }

    /// The settings file a store from [`settings_store`] names.
    pub(crate) fn path_of(store: &TokenStore) -> std::path::PathBuf {
        match store {
            TokenStore::Settings { path, .. } => path.clone(),
            TokenStore::ReadOnly(_) => panic!("a settings store was expected"), // patchcov: coverage ignore-line reason="runs only if a test hands a read-only store to a helper for settings stores"
        }
    }

    /// The token endpoint's answer for a refresh or an exchange.
    pub(crate) fn token_body(access: &str, refresh: &str) -> serde_json::Value {
        serde_json::json!({
            "access_token": access,
            "refresh_token": refresh,
            "expires_in": 3600,
            "scope": "read:jira-work offline_access",
            "token_type": "Bearer",
        })
    }
}
