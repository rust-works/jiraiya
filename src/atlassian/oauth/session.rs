//! The tokens of one running client, and how they are kept fresh.
//!
//! A [`Session`] hands the client its access token. It refreshes the token
//! before it expires and, when Atlassian answers 401, once more, and it does so
//! the way a rotating refresh token demands:
//!
//! - every refresh takes the `settings.json` lock, so two processes (a CLI
//!   invocation beside the MCP server, say) never spend the same refresh
//!   token;
//! - under the lock the file is read again, and tokens another process
//!   rotated in the meantime are adopted instead of refreshed again, but only
//!   while the cloud ID and site beside them are still the session's: a login
//!   for another site is an error, never adopted or refreshed;
//! - the new tokens are written to `settings.json` **before** the new access
//!   token is used, so a crash leaves a refresh token that still works. When
//!   they cannot be written, the caller is told, and this process does not
//!   send the spent refresh token again;
//! - tokens that cannot be written back (they come from the process
//!   environment, or from a file, command or `_ENV` form) are never
//!   refreshed, since that would spend the refresh token with nowhere to put
//!   its successor.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::Mutex;

use crate::atlassian::error::AtlassianError;
use crate::atlassian::instance_url::validate_instance_url;
use crate::atlassian::oauth::store::{self, StoredTokens};
use crate::atlassian::oauth::token::{AuthServer, TokenGrant};
use crate::atlassian::oauth::{
    now_unix, OAuthCredentials, OAuthRuntime, TokenHome, ACCOUNT_ID_VAR, ACCOUNT_TOKENS_VAR,
};
use crate::utils::env::EnvSource;
use crate::utils::secret::Secret;
use crate::utils::settings::Settings;

/// A token this close to expiring is refreshed before it is used.
const EXPIRY_MARGIN_SECONDS: i64 = 60;

/// After a refresh failed while the access token still worked, the next
/// attempt waits this long, so that a down authorization server does not add
/// its timeout to every request.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(30);

/// How long a refresh waits for the settings lock. The process that holds it
/// is refreshing too, so it is let finish a request (the read timeout) and a
/// little more before this one gives up; if it still holds the lock, the tokens
/// it saved are used (see `Refresh::run`).
/// A logout waits as long.
pub(crate) fn refresh_lock_wait() -> Duration {
    crate::utils::http::read_timeout() + Duration::from_secs(30)
}

/// The refresh tokens this process spent on a refresh whose result it could
/// not save, each with the settings file and profile that still hold it, and
/// why. A new client reads such a token from the file again; sending it a
/// second time is what rotation forbids.
static UNSAVED: std::sync::Mutex<Vec<Unsaved>> = std::sync::Mutex::new(Vec::new());

struct Unsaved {
    path: PathBuf,
    profile: Option<String>,
    refresh: Secret,
    why: String,
}

/// An access token, with the generation of the session's tokens it belongs
/// to: a 401 for a token of an older generation means someone else has
/// refreshed since, and the request is simply sent again.
pub(crate) struct Token {
    /// The access token.
    pub(crate) secret: Secret,
    /// Which generation of the session's tokens it is.
    pub(crate) generation: u64,
}

struct TokenState {
    access: Option<Secret>,
    refresh: Option<Secret>,
    expires_at: Option<i64>,
    generation: u64,
    failed_at: Option<Instant>,
    /// Why the refresh token is spent with nothing saved in its place, once it
    /// is: there is nothing left to refresh with.
    unsaved: Option<String>,
}

impl TokenState {
    fn expiring(&self) -> bool {
        self.expires_at
            .is_some_and(|at| at <= now_unix() + EXPIRY_MARGIN_SECONDS)
    }

    fn expired(&self) -> bool {
        self.expires_at.is_some_and(|at| at <= now_unix())
    }

    fn token(&self) -> Option<Token> {
        self.access.clone().map(|secret| Token {
            secret,
            generation: self.generation,
        })
    }

    /// The access token while it lasts, once nothing can refresh it because
    /// new tokens were not saved.
    fn token_without_refresh(&self) -> Result<Token> {
        match self.token() {
            Some(token) if !self.expired() => Ok(token),
            _ => Err(
                AtlassianError::OAuthTokensNotSaved(self.unsaved.clone().unwrap_or_default())
                    .into(),
            ),
        }
    }

    fn adopt(&mut self, stored: StoredTokens) {
        self.access = stored.access;
        self.refresh = stored.refresh;
        self.expires_at = stored.expires_at;
        self.generation += 1;
        self.failed_at = None;
    }
}

/// The tokens of one client.
pub(crate) struct Session {
    state: Mutex<TokenState>,
    home: TokenHome,
    /// The cloud ID and site the client sends the tokens to, which a refresh
    /// requires the stored login still to be for.
    cloud_id: String,
    site_url: String,
    runtime: OAuthRuntime,
    /// How long a refresh waits for another process's hold of the settings
    /// lock.
    lock_wait: Duration,
}

impl Session {
    /// A session over `credentials`, for the site at `site_url`.
    pub(crate) fn new(credentials: &OAuthCredentials, site_url: &str) -> Self {
        Self {
            state: Mutex::new(TokenState {
                access: credentials.access_token.clone(),
                refresh: credentials.refresh_token.clone(),
                expires_at: credentials.expires_at,
                generation: 0,
                failed_at: None,
                unsaved: None,
            }),
            home: credentials.home.clone(),
            cloud_id: credentials.cloud_id.clone(),
            site_url: site_url.to_string(),
            runtime: credentials.runtime.clone(),
            lock_wait: refresh_lock_wait(),
        }
    }

    /// The access and refresh tokens as the session holds them now: the ones
    /// the next request is made with.
    pub(crate) async fn tokens(&self) -> (Option<Secret>, Option<Secret>) {
        let state = self.state.lock().await;
        (state.access.clone(), state.refresh.clone())
    }

    /// Whether the session could refresh its tokens at all: it has a refresh
    /// token, and a place to write the next one.
    fn refreshable(&self, state: &TokenState) -> bool {
        self.home.read_only.is_none()
            && self.home.settings_path.is_some()
            && state.refresh.is_some()
    }

    /// Why the session cannot refresh, for an error.
    fn cannot_refresh(&self, state: &TokenState) -> String {
        if let Some(reason) = &self.home.read_only {
            format!(
                "the token cannot be refreshed because it is read-only ({reason}); \
                 {}",
                "set a new token, or run `jiraiya login` to store one that can be refreshed"
            )
        } else if state.refresh.is_none() {
            "there is no refresh token (the login was made without `offline_access`); run \
             `jiraiya login` again"
                .to_string()
        } else {
            "the location of settings.json is not known, so a refreshed token cannot be saved"
                .to_string()
        }
    }

    /// The access token to send, refreshed first when it is about to expire.
    ///
    /// A token that cannot be refreshed is returned as it is, expired or not:
    /// Atlassian's answer says more than a guess.
    ///
    /// # Errors
    ///
    /// When there is no usable token, or it has expired and refreshing it
    /// failed. Whether it has expired or not: when the stored login is now for
    /// another site, and when new tokens could not be saved.
    pub(crate) async fn token(&self) -> Result<Token> {
        let mut state = self.state.lock().await;
        if state.access.is_some() && !state.expiring() {
            return state.token().context("no access token");
        }
        if state.unsaved.is_some() {
            return state.token_without_refresh();
        }
        if !self.refreshable(&state) {
            return state.token().ok_or_else(|| {
                anyhow::anyhow!("no Atlassian access token: {}", self.cannot_refresh(&state))
            });
        }
        let recently_failed = state
            .failed_at
            .is_some_and(|at| at.elapsed() < RETRY_AFTER_FAILURE);
        if state.access.is_some() && !state.expired() && recently_failed {
            return state.token().context("no access token");
        }
        match self.refresh_locked(&mut state).await {
            Ok(()) if state.unsaved.is_some() => state.token_without_refresh(),
            Ok(()) => state.token().context("no access token"),
            Err(error)
                if state.access.is_some() && !state.expired() && !must_be_reported(&error) =>
            {
                tracing::warn!(
                    "could not refresh the Atlassian OAuth token; using the current one until \
                     it expires: {error:#}"
                );
                state.failed_at = Some(Instant::now());
                state.token().context("no access token")
            }
            Err(error) => Err(error),
        }
    }

    /// Refreshes the tokens after Atlassian answered 401 to a request sent
    /// with the token of generation `seen`. Returns whether the request is
    /// worth sending again: another task refreshed already, or this one did.
    ///
    /// # Errors
    ///
    /// When the refresh fails; the error says why, and a refresh token that
    /// Atlassian no longer accepts says to log in again.
    pub(crate) async fn refresh_after_unauthorized(&self, seen: u64) -> Result<bool> {
        let mut state = self.state.lock().await;
        if state.generation != seen {
            return Ok(true);
        }
        if let Some(why) = &state.unsaved {
            return Err(AtlassianError::OAuthTokensNotSaved(why.clone()).into());
        }
        if !self.refreshable(&state) {
            return Ok(false);
        }
        self.refresh_locked(&mut state).await?;
        if let Some(why) = &state.unsaved {
            return Err(AtlassianError::OAuthTokensNotSaved(why.clone()).into());
        }
        Ok(true)
    }

    /// Replaces the tokens with fresh ones, holding the `settings.json` lock.
    ///
    /// The work runs in a task of its own that the caller only waits for, so
    /// that a caller that gives up (the MCP client cancels the call, a timeout
    /// fires) does not drop the request after Atlassian has already spent the
    /// refresh token and before the new one is saved. The task finishes the
    /// save; the session finds the saved tokens on its next use.
    async fn refresh_locked(&self, state: &mut TokenState) -> Result<()> {
        let job = Refresh {
            path: self
                .home
                .settings_path
                .clone()
                .context("the location of settings.json is not known")?,
            profile: self.home.profile.clone(),
            cloud_id: self.cloud_id.clone(),
            site_url: self.site_url.clone(),
            runtime: self.runtime.clone(),
            lock_wait: self.lock_wait,
            refresh: state.refresh.clone(),
        };
        let outcome = tokio::spawn(job.run())
            .await
            .context("the Atlassian token refresh was interrupted")?;
        if let Err(error) = &outcome {
            if let Some(AtlassianError::OAuthTokensNotSaved(why)) = error.downcast_ref() {
                state.unsaved = Some(why.clone());
                state.refresh = None;
            }
        }
        match outcome? {
            Outcome::Adopted(stored) => state.adopt(stored),
            Outcome::Refreshed { grant, previous } => {
                state.access = Some(grant.access_token);
                state.refresh = Some(grant.refresh_token.unwrap_or(previous));
                state.expires_at = grant.expires_in.map(|seconds| now_unix() + seconds);
                state.generation += 1;
                state.failed_at = None;
            }
            Outcome::Spent(why) => {
                state.unsaved = Some(why);
                state.refresh = None;
            }
        }
        Ok(())
    }
}

/// Whether a failed refresh is the caller's to hear of, even while the access
/// token still works.
fn must_be_reported(error: &anyhow::Error) -> bool {
    matches!(
        error.downcast_ref(),
        Some(AtlassianError::OAuthLoginChanged | AtlassianError::OAuthTokensNotSaved(_))
    )
}

/// What a refresh is given: the session's refresh token, and where
/// everything is. Owned, so that it can run in a task of its own.
struct Refresh {
    path: PathBuf,
    profile: Option<String>,
    cloud_id: String,
    site_url: String,
    runtime: OAuthRuntime,
    lock_wait: Duration,
    refresh: Option<Secret>,
}

/// What a refresh came to.
enum Outcome {
    /// Another process rotated the tokens; these are what it saved.
    Adopted(StoredTokens),
    /// Atlassian issued these, now saved; `previous` is the spent refresh
    /// token, kept when the response carries no new one.
    Refreshed { grant: TokenGrant, previous: Secret },
    /// The refresh token was spent earlier on tokens that were not saved, for
    /// the reason given; nothing was sent.
    Spent(String),
}

impl Refresh {
    /// Whether `stored` holds an access token that is good to use.
    fn usable(stored: &StoredTokens) -> bool {
        stored.access.is_some()
            && stored
                .expires_at
                .is_none_or(|at| at > now_unix() + EXPIRY_MARGIN_SECONDS)
    }

    /// Fails unless `stored` is still of the login the session was made with:
    /// the same cloud ID and the same site.
    fn check_same_login(&self, stored: &StoredTokens) -> Result<()> {
        let site = |url: &str| validate_instance_url(url, true).ok();
        let same = stored.cloud_id.as_deref() == Some(self.cloud_id.as_str())
            && stored.site.as_deref().and_then(site) == site(&self.site_url);
        if same {
            Ok(())
        } else {
            Err(AtlassianError::OAuthLoginChanged.into())
        }
    }

    /// Why `refresh` was spent with nothing saved, if this process did that.
    fn spent(&self, refresh: &Secret) -> Option<String> {
        UNSAVED
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .find(|entry| {
                entry.path == self.path
                    && entry.profile == self.profile
                    && entry.refresh == *refresh
            })
            .map(|entry| entry.why.clone())
    }

    async fn run(self) -> Result<Outcome> {
        let profile = self.profile.as_deref();
        let lock_path = self.path.clone();
        let wait = self.lock_wait;
        let lock = tokio::task::spawn_blocking(move || Settings::lock_for(&lock_path, wait))
            .await
            .context("waiting for the settings.json lock was interrupted")?;
        let lock = match lock {
            Ok(lock) => lock,
            Err(error) => {
                // Another jiraiya process holds the lock through a slow
                // refresh of its own: use what it saved, if it is good.
                let settings = Settings::load_from_path(&self.path)?;
                let stored = store::stored_tokens(&settings, profile);
                if stored.refresh.is_some() {
                    self.check_same_login(&stored)?;
                }
                if stored.refresh != self.refresh && Self::usable(&stored) {
                    return Ok(Outcome::Adopted(stored));
                }
                return Err(error);
            }
        };
        let settings = Settings::load_from_path(&self.path)?;

        // Another process may have rotated the tokens while this one waited.
        let stored = store::stored_tokens(&settings, profile);
        let Some(stored_refresh) = stored.refresh.clone() else {
            anyhow::bail!(
                "the Atlassian login is no longer in settings.json (was it logged out?); run \
                 `jiraiya login`"
            );
        };
        self.check_same_login(&stored)?;
        let mut current = self.refresh.clone();
        if Some(&stored_refresh) != current.as_ref() {
            if Self::usable(&stored) {
                return Ok(Outcome::Adopted(stored));
            }
            current = Some(stored_refresh);
        }
        let refresh = current.context("there is no refresh token to refresh with")?;
        if let Some(why) = self.spent(&refresh) {
            return Ok(Outcome::Spent(why));
        }

        let app = {
            let raw: &dyn EnvSource = &*self.runtime.env;
            match profile {
                Some(name) => store::app_credentials(&settings.profile_env_source_with(&raw, name)),
                None => store::app_credentials(&settings.env_source_with(&raw)),
            }
            .map_err(|error| anyhow::anyhow!("cannot refresh the Atlassian token: {error}"))?
        };
        let server = AuthServer::new(self.runtime.endpoints.clone())?;
        // Read before the tokens change: the account saved for the ones being
        // spent is the account of the ones they are exchanged for.
        let account = store::account_of(&settings, profile, stored.access.as_ref(), Some(&refresh));
        let grant = server
            .refresh(&app, &refresh)
            .await
            .map_err(|error| anyhow::anyhow!("could not refresh the Atlassian token: {error}"))?;

        // The old refresh token is spent now. Save the new one before anything
        // uses the new access token.
        if let Err(error) = Self::save(
            &lock,
            &self.path,
            profile,
            &grant,
            &refresh,
            account.as_deref(),
        ) {
            let why = error.to_string();
            UNSAVED
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Unsaved {
                    path: self.path.clone(),
                    profile: self.profile.clone(),
                    refresh,
                    why: why.clone(),
                });
            return Err(AtlassianError::OAuthTokensNotSaved(why).into());
        }
        Ok(Outcome::Refreshed {
            grant,
            previous: refresh,
        })
    }

    fn save(
        lock: &crate::utils::settings::SettingsLock,
        path: &std::path::Path,
        profile: Option<&str>,
        grant: &TokenGrant,
        previous_refresh: &Secret,
        account: Option<&str>,
    ) -> Result<()> {
        let mut pairs = store::grant_pairs(grant, Some(previous_refresh));
        // A saved account that was not of the spent tokens is removed.
        let remove: &[&str] = match account {
            Some(account) => {
                pairs.extend(store::account_pairs(
                    account,
                    Some(&grant.access_token),
                    Some(grant.refresh_token.as_ref().unwrap_or(previous_refresh)),
                ));
                &[]
            }
            None => &[ACCOUNT_ID_VAR, ACCOUNT_TOKENS_VAR],
        };
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Settings::replace_env_vars_locked(lock, path, profile, &borrowed, remove).map_err(|error| {
            anyhow::anyhow!(
                "Atlassian issued new tokens but they could not be saved to {} ({error:#}), and \
                 the previous refresh token no longer works; run `jiraiya login` to sign in again",
                path.display()
            )
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::atlassian::oauth::Endpoints;
    use crate::test_support::env::MapEnv;
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const SITE: &str = "https://example.atlassian.net";

    const APP: [(&str, &str); 2] = [
        ("JIRAIYA_OAUTH_CLIENT_ID", "client-1"),
        ("JIRAIYA_OAUTH_CLIENT_SECRET", "client-secret-value"),
    ];

    struct Fixture {
        dir: tempfile::TempDir,
        server: MockServer,
    }

    impl Fixture {
        async fn new() -> Self {
            Self {
                dir: tempfile::tempdir().unwrap(),
                server: MockServer::start().await,
            }
        }

        fn path(&self) -> std::path::PathBuf {
            self.dir.path().join("settings.json")
        }

        /// Writes settings holding the tokens and the app.
        fn write(&self, access: &str, refresh: &str, expires_at: i64) {
            let mut env = serde_json::Map::new();
            env.insert("ATLASSIAN_OAUTH_ACCESS_TOKEN".into(), access.into());
            env.insert("ATLASSIAN_OAUTH_REFRESH_TOKEN".into(), refresh.into());
            env.insert(
                "ATLASSIAN_OAUTH_EXPIRES_AT".into(),
                expires_at.to_string().into(),
            );
            env.insert("ATLASSIAN_OAUTH_CLOUD_ID".into(), "cloud-1".into());
            env.insert("ATLASSIAN_INSTANCE_URL".into(), SITE.into());
            for (k, v) in APP {
                env.insert(k.into(), v.into());
            }
            std::fs::write(
                self.path(),
                serde_json::json!({"env": env, "keep": {"me": true}}).to_string(),
            )
            .unwrap();
        }

        fn session(&self, access: &str, refresh: Option<&str>, expires_at: Option<i64>) -> Session {
            let credentials = OAuthCredentials {
                access_token: Some(Secret::new(access)),
                refresh_token: refresh.map(Secret::new),
                expires_at,
                cloud_id: "cloud-1".to_string(),
                scopes: Vec::new(),
                account_id: None,
                home: TokenHome {
                    settings_path: Some(self.path()),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: self.server.uri(),
                        api_base: self.server.uri(),
                    },
                    env: Arc::new(MapEnv::new()),
                },
            };
            Session::new(&credentials, SITE)
        }

        fn stored(&self) -> serde_json::Value {
            serde_json::from_str(&std::fs::read_to_string(self.path()).unwrap()).unwrap()
        }

        async fn mount_refresh(&self, from: &str, access: &str, refresh: &str, times: u64) {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .and(body_partial_json(serde_json::json!({
                    "grant_type": "refresh_token",
                    "refresh_token": from,
                    "client_id": "client-1",
                    "client_secret": "client-secret-value",
                })))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "access_token": access,
                    "refresh_token": refresh,
                    "expires_in": 3600,
                    "scope": "read:jira-work offline_access",
                })))
                .expect(times)
                .mount(&self.server)
                .await;
        }
    }

    #[tokio::test]
    async fn a_token_that_is_not_expiring_is_used_without_any_request() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 3600);
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 3600));
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a1");
        assert_eq!(token.generation, 0);
        assert!(fx.server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_token_with_no_known_expiry_is_used_as_it_is() {
        let fx = Fixture::new().await;
        let session = fx.session("a1", Some("r1"), None);
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a1");
        assert!(fx.server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_expiring_token_is_refreshed_and_the_rotated_one_saved_before_use() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 10);
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 10));
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a2");
        assert_eq!(token.generation, 1);

        let env = &fx.stored()["env"];
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], "a2");
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r2");
        assert_eq!(
            env["ATLASSIAN_OAUTH_SCOPES"],
            "read:jira-work offline_access"
        );
        let expires: i64 = env["ATLASSIAN_OAUTH_EXPIRES_AT"]
            .as_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!(expires > now_unix() + 3500);
        // Everything else in the file is untouched.
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], "client-1");
        assert_eq!(fx.stored()["keep"]["me"], true);

        // The next call finds a fresh token and asks for nothing.
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a2");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn the_new_tokens_are_not_used_when_they_cannot_be_saved() {
        use std::os::unix::fs::PermissionsExt;

        let fx = Fixture::new().await;
        // `settings.json` is a link into a directory that refuses new files,
        // which the atomic write needs; the lock file beside the link is fine.
        let real = fx.dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink(real.join("settings.json"), fx.path()).unwrap();
        fx.write("a1", "r1", now_unix() - 5);
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o500)).unwrap();
        if std::fs::File::create(real.join("probe")).is_ok() {
            // Running as root: permissions do not apply, nothing to test.
            return;
        }
        fx.mount_refresh("r1", "new-access-secret", "new-refresh-secret", 1)
            .await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let result = session.token().await.map(|t| t.generation);
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        let text = format!("{:#}", result.unwrap_err());
        assert!(text.contains("could not be saved"), "{text}");
        assert!(text.contains("jiraiya login"), "{text}");
        assert!(
            !text.contains("new-access-secret") && !text.contains("new-refresh-secret"),
            "{text}"
        );
        // The file still holds what it held.
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r1");
    }

    #[tokio::test]
    async fn tokens_another_process_rotated_are_adopted_without_a_request() {
        let fx = Fixture::new().await;
        fx.write("a9", "r9", now_unix() + 3600);
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a9");
        assert_eq!(token.generation, 1);
        assert!(fx.server.received_requests().await.unwrap().is_empty());
    }

    /// Rewrites one key of the fixture's `env` map.
    fn set(fx: &Fixture, key: &str, value: &str) {
        let mut stored = fx.stored();
        stored["env"][key] = value.into();
        std::fs::write(fx.path(), stored.to_string()).unwrap();
    }

    #[tokio::test]
    async fn a_login_for_another_site_is_not_adopted_or_refreshed() {
        for (stored_access, stored_refresh, expires_in) in [
            // Another login's tokens, good to use.
            ("a9", "r9", 3600),
            // Another login's tokens, themselves due for a refresh.
            ("a9", "r9", -5),
            // The same refresh token under another site's cloud ID.
            ("a1", "r1", -5),
        ] {
            let fx = Fixture::new().await;
            fx.write(stored_access, stored_refresh, now_unix() + expires_in);
            set(&fx, "ATLASSIAN_OAUTH_CLOUD_ID", "cloud-2");
            let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
            let result = session.token().await.map(|t| t.generation);
            let text = format!("{:#}", result.unwrap_err());
            assert!(text.contains("login in settings.json changed"), "{text}");
            assert!(fx.server.received_requests().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_changed_login_is_an_error_even_while_the_old_token_still_works() {
        let fx = Fixture::new().await;
        fx.write("a9", "r9", now_unix() + 3600);
        set(&fx, "ATLASSIAN_OAUTH_CLOUD_ID", "cloud-2");
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 30));
        let result = session.token().await.map(|t| t.generation);
        let text = format!("{:#}", result.unwrap_err());
        assert!(text.contains("login in settings.json changed"), "{text}");
    }

    /// A settings file that can be read and locked, but not replaced: a link
    /// into a directory that refuses new files. `None` when permissions do not
    /// apply (running as root).
    #[cfg(unix)]
    fn unwritable(fx: &Fixture, expires_at: i64) -> Option<std::path::PathBuf> {
        use std::os::unix::fs::PermissionsExt;

        let real = fx.dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("settings.json"), "{}").unwrap();
        std::os::unix::fs::symlink(real.join("settings.json"), fx.path()).unwrap();
        fx.write("a1", "r1", expires_at);
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o500)).unwrap();
        std::fs::File::create(real.join("probe"))
            .is_err()
            .then_some(real)
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_save_that_fails_while_the_token_still_works_is_reported_and_not_retried() {
        use std::os::unix::fs::PermissionsExt;

        let fx = Fixture::new().await;
        let Some(real) = unwritable(&fx, now_unix() + 30) else {
            return;
        };
        fx.mount_refresh("r1", "new-access-secret", "new-refresh-secret", 1)
            .await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 30));
        let first = session.token().await.map(|t| t.generation);
        // The same session, and another made from the same file.
        let again = session.token().await.map(|t| t.secret);
        let other = fx.session("a1", Some("r1"), Some(now_unix() + 30));
        let elsewhere = other.token().await.map(|t| t.secret);
        let forced = other.refresh_after_unauthorized(0).await;
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();

        let text = format!("{:#}", first.unwrap_err());
        assert!(text.contains("could not be saved"), "{text}");
        assert!(text.contains("jiraiya login"), "{text}");
        // The access token that still works is used; the spent refresh token is
        // not sent a second time.
        assert_eq!(again.unwrap().expose_secret(), "a1");
        assert_eq!(elsewhere.unwrap().expose_secret(), "a1");
        let text = format!("{:#}", forced.unwrap_err());
        assert!(text.contains("could not be saved"), "{text}");
        assert!(!text.contains("new-refresh-secret"), "{text}");
        assert_eq!(fx.server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn rotated_tokens_that_have_expired_too_are_refreshed_with_the_stored_refresh_token() {
        let fx = Fixture::new().await;
        fx.write("a9", "r9", now_unix() - 5);
        fx.mount_refresh("r9", "a10", "r10", 1).await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a10");
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r10");
    }

    #[tokio::test]
    async fn two_sessions_expiring_together_spend_the_refresh_token_once() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() - 5);
        // Only `r1` is accepted, once: a second use would be the lost update.
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let first = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let second = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let (a, b) = tokio::join!(first.token(), second.token());
        assert_eq!(a.unwrap().secret.expose_secret(), "a2");
        assert_eq!(b.unwrap().secret.expose_secret(), "a2");
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r2");
        assert_eq!(fx.server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn concurrent_requests_of_one_session_refresh_once() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() - 5);
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let session = Arc::new(fx.session("a1", Some("r1"), Some(now_unix() - 5)));
        let tasks: Vec<_> = (0..4)
            .map(|_| {
                let session = Arc::clone(&session);
                tokio::spawn(async move { session.token().await.unwrap().secret })
            })
            .collect();
        for task in tasks {
            assert_eq!(task.await.unwrap().expose_secret(), "a2");
        }
    }

    #[tokio::test]
    async fn a_refresh_token_the_server_refuses_says_to_log_in_again() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() - 5);
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(serde_json::json!({
                "error": "invalid_grant", "error_description": "Unknown or invalid refresh token."
            })))
            .mount(&fx.server)
            .await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let text = format!(
            "{:#}",
            session.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(text.contains("`jiraiya login`"), "{text}");
        assert!(!text.contains("r1"), "{text}");
        // The file still has the (useless) token: nothing was erased.
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r1");
    }

    #[tokio::test]
    async fn a_failed_refresh_of_a_token_that_still_works_uses_it_and_waits_to_retry() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 30);
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&fx.server)
            .await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 30));
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a1");
        // The authorization server is not asked again at once.
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a1");
        assert_eq!(fx.server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn missing_app_settings_fail_the_refresh_without_a_request() {
        let fx = Fixture::new().await;
        std::fs::write(
            fx.path(),
            serde_json::json!({"env": {
                "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a1",
                "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r1",
                "ATLASSIAN_OAUTH_CLOUD_ID": "cloud-1",
                "ATLASSIAN_INSTANCE_URL": SITE,
            }})
            .to_string(),
        )
        .unwrap();
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let text = format!(
            "{:#}",
            session.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(
            text.contains("JIRAIYA_OAUTH_CLIENT_ID and JIRAIYA_OAUTH_CLIENT_SECRET"),
            "{text}"
        );
        assert!(fx.server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_login_removed_from_the_file_is_reported() {
        let fx = Fixture::new().await;
        std::fs::write(fx.path(), "{}").unwrap();
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let text = format!(
            "{:#}",
            session.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(text.contains("no longer in settings.json"), "{text}");
    }

    #[tokio::test]
    async fn read_only_tokens_are_never_refreshed_but_still_sent() {
        let fx = Fixture::new().await;
        let mut credentials = OAuthCredentials {
            access_token: Some(Secret::new("a1")),
            refresh_token: Some(Secret::new("r1")),
            expires_at: Some(now_unix() - 5),
            cloud_id: "c".to_string(),
            scopes: Vec::new(),
            account_id: None,
            home: TokenHome {
                settings_path: Some(fx.path()),
                profile: None,
                read_only: Some(
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN is set in the process environment".into(),
                ),
            },
            runtime: OAuthRuntime {
                endpoints: Endpoints {
                    auth_base: fx.server.uri(),
                    api_base: fx.server.uri(),
                },
                env: Arc::new(MapEnv::new()),
            },
        };
        let session = Session::new(&credentials, SITE);
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a1");
        assert!(!session
            .refresh_after_unauthorized(token.generation)
            .await
            .unwrap());
        assert!(fx.server.received_requests().await.unwrap().is_empty());

        credentials.access_token = None;
        let session = Session::new(&credentials, SITE);
        let text = format!(
            "{:#}",
            session.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(text.contains("read-only"), "{text}");
        assert!(text.contains("process environment"), "{text}");
        assert!(text.contains("jiraiya login"), "{text}");
    }

    #[tokio::test]
    async fn without_a_refresh_token_or_a_settings_path_nothing_can_be_refreshed() {
        let fx = Fixture::new().await;
        let session = fx.session("a1", None, Some(now_unix() - 5));
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a1");
        let credentials = OAuthCredentials {
            access_token: None,
            refresh_token: None,
            expires_at: None,
            cloud_id: "c".to_string(),
            scopes: Vec::new(),
            account_id: None,
            home: TokenHome::default(),
            runtime: OAuthRuntime::default(),
        };
        let none = Session::new(&credentials, SITE);
        let text = format!(
            "{:#}",
            none.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(text.contains("no refresh token"), "{text}");
        let credentials = OAuthCredentials {
            refresh_token: Some(Secret::new("r")),
            ..credentials
        };
        let unlocated = Session::new(&credentials, SITE);
        let text = format!(
            "{:#}",
            unlocated.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(
            text.contains("location of settings.json is not known"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn a_401_refreshes_once_and_a_stale_generation_just_retries() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 3600);
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 3600));
        let first = session.token().await.unwrap();
        assert!(session
            .refresh_after_unauthorized(first.generation)
            .await
            .unwrap());
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a2");
        // A second task whose request used the old token: already refreshed.
        assert!(session
            .refresh_after_unauthorized(first.generation)
            .await
            .unwrap());
        assert_eq!(fx.server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_selected_profile_is_where_tokens_are_read_and_written() {
        let fx = Fixture::new().await;
        std::fs::write(
            fx.path(),
            serde_json::json!({
                "env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN": "base"},
                "profiles": {"work": {"env": {
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a1",
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r1",
                    "ATLASSIAN_OAUTH_CLOUD_ID": "c",
                    "ATLASSIAN_INSTANCE_URL": SITE,
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": "client-secret-value",
                }}}
            })
            .to_string(),
        )
        .unwrap();
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let credentials = OAuthCredentials {
            access_token: Some(Secret::new("a1")),
            refresh_token: Some(Secret::new("r1")),
            expires_at: Some(now_unix() - 5),
            cloud_id: "c".to_string(),
            scopes: Vec::new(),
            account_id: None,
            home: TokenHome {
                settings_path: Some(fx.path()),
                profile: Some("work".to_string()),
                read_only: None,
            },
            runtime: OAuthRuntime {
                endpoints: Endpoints {
                    auth_base: fx.server.uri(),
                    api_base: fx.server.uri(),
                },
                // The process environment does not supply a profile's app.
                env: Arc::new(MapEnv::new().with("JIRAIYA_OAUTH_CLIENT_ID", "other")),
            },
        };
        let session = Session::new(&credentials, SITE);
        assert_eq!(session.token().await.unwrap().secret.expose_secret(), "a2");
        let stored = fx.stored();
        assert_eq!(
            stored["profiles"]["work"]["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"],
            "r2"
        );
        assert_eq!(stored["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "base");
    }

    impl Session {
        fn waiting(mut self, wait: Duration) -> Self {
            self.lock_wait = wait;
            self
        }
    }

    #[tokio::test]
    async fn a_lock_held_too_long_gives_way_to_the_tokens_its_holder_saved() {
        let fx = Fixture::new().await;
        // Another process is refreshing: it holds the lock, and has saved the
        // new tokens already.
        fx.write("a9", "r9", now_unix() + 3600);
        let held = Settings::lock(&fx.path()).unwrap();
        let session = fx
            .session("a1", Some("r1"), Some(now_unix() - 5))
            .waiting(Duration::from_millis(100));
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a9");
        assert!(fx.server.received_requests().await.unwrap().is_empty());
        drop(held);
    }

    #[tokio::test]
    async fn a_lock_held_too_long_with_nothing_new_saved_is_an_error() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() - 5);
        let held = Settings::lock(&fx.path()).unwrap();
        let session = fx
            .session("a1", Some("r1"), Some(now_unix() - 5))
            .waiting(Duration::from_millis(100));
        let error = session.token().await.err().unwrap();
        assert!(format!("{error:#}").contains("lock"), "{error:#}");
        drop(held);
    }

    #[tokio::test]
    async fn the_refresh_waits_as_long_as_a_request_can_take() {
        assert!(refresh_lock_wait() > crate::utils::http::read_timeout());
    }

    /// The server spends the refresh token and answers slowly; the caller
    /// gives up first. The new refresh token is saved all the same.
    #[tokio::test]
    async fn a_caller_that_gives_up_does_not_lose_the_rotated_token() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() - 5);
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(400))
                    .set_body_json(serde_json::json!({
                        "access_token": "a2",
                        "refresh_token": "r2",
                        "expires_in": 3600,
                    })),
            )
            .expect(1)
            .mount(&fx.server)
            .await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        let gave_up = tokio::time::timeout(Duration::from_millis(100), session.token()).await;
        assert!(gave_up.is_err(), "the refresh should still be running");
        drop(session);

        let mut saved = String::new();
        for _ in 0..50 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            saved = fx.stored()["env"]["ATLASSIAN_OAUTH_REFRESH_TOKEN"]
                .as_str()
                .unwrap()
                .to_string();
            if saved != "r1" {
                break;
            }
        }
        assert_eq!(saved, "r2");
        assert_eq!(fx.stored()["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"], "a2");

        // A new session adopts what was saved, with no second request.
        let next = fx.session("a1", Some("r1"), Some(now_unix() - 5));
        assert_eq!(next.token().await.unwrap().secret.expose_secret(), "a2");
    }

    /// Saves `account` for the stored tokens `access` and `refresh`.
    fn save_account(fx: &Fixture, account: &str, access: &str, refresh: &str) {
        let pairs = store::account_pairs(
            account,
            Some(&Secret::new(access)),
            Some(&Secret::new(refresh)),
        );
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Settings::replace_env_vars_in(&fx.path(), None, &borrowed, &[]).unwrap();
    }

    fn stored_account(fx: &Fixture, access: &str, refresh: &str) -> Option<String> {
        store::account_of(
            &Settings::load_from_path(fx.path()).unwrap(),
            None,
            Some(&Secret::new(access)),
            Some(&Secret::new(refresh)),
        )
    }

    #[tokio::test]
    async fn a_refresh_carries_the_saved_account_to_the_new_tokens() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 10);
        save_account(&fx, "acct-1", "a1", "r1");
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 10));
        session.token().await.unwrap();
        assert_eq!(stored_account(&fx, "a2", "r2").as_deref(), Some("acct-1"));
        assert_eq!(stored_account(&fx, "a1", "r1"), None);
        let (access, refresh) = session.tokens().await;
        assert_eq!(access.unwrap().expose_secret(), "a2");
        assert_eq!(refresh.unwrap().expose_secret(), "r2");
    }

    #[tokio::test]
    async fn a_refresh_drops_an_account_saved_for_other_tokens() {
        let fx = Fixture::new().await;
        fx.write("a1", "r1", now_unix() + 10);
        // As after tokens pasted into the file by hand.
        save_account(&fx, "somebody-else", "a0", "r0");
        fx.mount_refresh("r1", "a2", "r2", 1).await;
        let session = fx.session("a1", Some("r1"), Some(now_unix() + 10));
        session.token().await.unwrap();
        let env = &fx.stored()["env"];
        assert!(env.get("ATLASSIAN_OAUTH_ACCOUNT_ID").is_none(), "{env}");
        assert!(env.get("ATLASSIAN_OAUTH_ACCOUNT_TOKENS").is_none(), "{env}");
    }
}
