//! Signing in to Atlassian Cloud with OAuth 2.0 (3LO) in the browser
//! (issue #606).
//!
//! Each user brings their own OAuth app: Atlassian's token exchange needs the
//! app's client secret, so jiraiya ships none (`docs/oauth.md` registers one).
//! `jiraiya login` ([`crate::cli::atlassian::login`]) opens the authorization URL, waits for the
//! redirect on a loopback port ([`listener`]), exchanges the code (`token`),
//! finds the site (`token::AuthServer::accessible_resources`) and saves the
//! tokens in the profile's `env` map of `settings.json` (`store`).
//!
//! Later requests use the access token. The client ([`crate::atlassian::client`])
//! asks the `session::Session` for it, which refreshes it before it expires
//! and once more after a 401, writing the rotated refresh token to
//! `settings.json` before the new access token is used. Every Jira and
//! Confluence request goes through the Atlassian API gateway
//! (`https://api.atlassian.com/ex/{jira,confluence}/{cloud ID}`), which OAuth
//! tokens require in place of the site URL (`gateway`); the token is sent to
//! nothing else but the authorization server's token endpoint.
//!
//! The scopes asked for, and the hint when Atlassian refuses an operation for
//! lack of one, come from one table (`scopes`).

use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use crate::utils::env::{EnvSource, SystemEnv};
use crate::utils::secret::Secret;

pub(crate) mod gateway;
pub mod listener;
pub(crate) mod scopes;
pub(crate) mod session;
pub(crate) mod store;
pub(crate) mod token;
pub(crate) mod transport;

/// The authorization server: where the user signs in and the token endpoint is.
pub const AUTH_BASE: &str = "https://auth.atlassian.com";

/// The API gateway: where the tokens' sites are listed and every request goes.
pub const API_BASE: &str = "https://api.atlassian.com";

/// The port `jiraiya login` listens on for the redirect.
///
/// `--port` or [`REDIRECT_PORT_VAR`] says otherwise. The callback URL must be
/// registered with the app exactly, so the port is fixed rather than chosen at
/// random.
pub const DEFAULT_REDIRECT_PORT: u16 = 8976;

/// Variable (and `settings.json` key) for the OAuth app's client ID.
pub const CLIENT_ID_VAR: &str = "JIRAIYA_OAUTH_CLIENT_ID";

/// Variable (and `settings.json` key) for the OAuth app's client secret, a
/// registered secret: it has `_FILE`, `_COMMAND` and `_ENV` forms too.
pub const CLIENT_SECRET_VAR: &str = "JIRAIYA_OAUTH_CLIENT_SECRET";

/// Variable naming the loopback port of the redirect.
pub const REDIRECT_PORT_VAR: &str = "JIRAIYA_OAUTH_REDIRECT_PORT";

/// `settings.json` key of the access token, a registered secret.
pub const ACCESS_TOKEN_VAR: &str = "ATLASSIAN_OAUTH_ACCESS_TOKEN";

/// `settings.json` key of the refresh token, a registered secret.
pub const REFRESH_TOKEN_VAR: &str = "ATLASSIAN_OAUTH_REFRESH_TOKEN";

/// `settings.json` key of when the access token expires, in Unix seconds.
pub const EXPIRES_AT_VAR: &str = "ATLASSIAN_OAUTH_EXPIRES_AT";

/// `settings.json` key of the cloud ID of the site, which the gateway needs.
pub const CLOUD_ID_VAR: &str = "ATLASSIAN_OAUTH_CLOUD_ID";

/// `settings.json` key of the scopes the token was issued with, separated by
/// spaces.
pub const SCOPES_VAR: &str = "ATLASSIAN_OAUTH_SCOPES";

/// `settings.json` key of the account ID of the login, looked up with its
/// tokens. Read only beside [`ACCOUNT_TOKENS_VAR`].
pub const ACCOUNT_ID_VAR: &str = "ATLASSIAN_OAUTH_ACCOUNT_ID";

/// `settings.json` key of a digest of the tokens [`ACCOUNT_ID_VAR`] is of: with
/// other tokens, the account ID is not used.
pub const ACCOUNT_TOKENS_VAR: &str = "ATLASSIAN_OAUTH_ACCOUNT_TOKENS";

/// Where the two servers are. Production uses [`Endpoints::default`]; tests
/// point both at mock servers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Endpoints {
    /// The authorization server: `/authorize` and `/oauth/token`.
    pub auth_base: String,
    /// The API gateway: `/oauth/token/accessible-resources` and `/ex/...`.
    pub api_base: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            auth_base: AUTH_BASE.to_string(),
            api_base: API_BASE.to_string(),
        }
    }
}

/// Where a login's tokens live, so that a refresh can write them back.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TokenHome {
    /// The settings file the tokens were read from. `None` when its location
    /// is not known (no home directory).
    pub settings_path: Option<PathBuf>,
    /// The profile whose `env` map holds them; the base `env` when `None`.
    pub profile: Option<String>,
    /// Why they cannot be written back, when they come from the process
    /// environment or a `_FILE`, `_COMMAND` or `_ENV` source: a refresh would
    /// spend the refresh token and have nowhere to put its successor.
    pub read_only: Option<String>,
}

/// What a session needs besides the tokens: where the servers are, and the
/// environment the app's client ID and secret are read from at refresh time.
/// Both are injected by tests (STYLE-0028).
#[derive(Clone)]
pub struct OAuthRuntime {
    /// Where the servers are.
    pub endpoints: Endpoints,
    /// The process environment, in front of `settings.json`.
    pub env: Arc<dyn EnvSource + Send + Sync>,
}

impl Default for OAuthRuntime {
    fn default() -> Self {
        Self {
            endpoints: Endpoints::default(),
            env: Arc::new(SystemEnv),
        }
    }
}

impl fmt::Debug for OAuthRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OAuthRuntime")
            .field("endpoints", &self.endpoints)
            .finish_non_exhaustive()
    }
}

/// The runtime is how a session reaches the world, not what it holds, so two
/// credentials are equal when their data is.
impl PartialEq for OAuthRuntime {
    fn eq(&self, _other: &Self) -> bool {
        true
    }
}

impl Eq for OAuthRuntime {}

/// A login's credentials: the tokens, the site's cloud ID and what they may do.
/// Secret values are redacted in `Debug` output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OAuthCredentials {
    /// The access token. Absent when only a refresh token was found, which is
    /// then exchanged for one on the first request.
    pub access_token: Option<Secret>,
    /// The refresh token, which rotates with every refresh. Absent when the
    /// login was made without `offline_access`.
    pub refresh_token: Option<Secret>,
    /// When the access token expires, in Unix seconds, if known.
    pub expires_at: Option<i64>,
    /// The cloud ID of the site, which the gateway addresses it by.
    pub cloud_id: String,
    /// The scopes the token was issued with, if recorded.
    pub scopes: Vec<String>,
    /// The account ID saved for exactly these tokens, when they are the ones
    /// `settings.json` holds (see `store::account_of`).
    pub account_id: Option<String>,
    /// Where the tokens live.
    pub home: TokenHome,
    /// Where the servers are, and the environment to refresh in.
    pub runtime: OAuthRuntime,
}

impl OAuthCredentials {
    /// Whether the credentials hold a token at all, and a site to use it on.
    pub(crate) fn is_usable(&self) -> bool {
        !self.cloud_id.trim().is_empty()
            && (self.access_token.is_some() || self.refresh_token.is_some())
    }
}

/// The current time in Unix seconds.
pub(crate) fn now_unix() -> i64 {
    jiff::Timestamp::now().as_second()
}

/// An expiry in Unix seconds as `2026-12-03T10:15:00Z`.
pub(crate) fn format_expiry(unix_seconds: i64) -> String {
    jiff::Timestamp::from_second(unix_seconds)
        .map_or_else(|_| unix_seconds.to_string(), |t| t.to_string())
}
