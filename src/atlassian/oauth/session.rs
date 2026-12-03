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
//!   rotated in the meantime are adopted instead of refreshed again;
//! - the new tokens are written to `settings.json` **before** the new access
//!   token is used, so a crash leaves a refresh token that still works;
//! - tokens that cannot be written back (they come from the process
//!   environment, or from a file, command or `_ENV` form) are never
//!   refreshed, since that would spend the refresh token with nowhere to put
//!   its successor.

use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use tokio::sync::Mutex;

use crate::atlassian::oauth::store::{self, StoredTokens};
use crate::atlassian::oauth::token::{AuthServer, TokenGrant};
use crate::atlassian::oauth::{now_unix, OAuthCredentials, OAuthRuntime, TokenHome};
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
fn refresh_lock_wait() -> Duration {
    crate::utils::http::read_timeout() + Duration::from_secs(30)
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
    runtime: OAuthRuntime,
    /// How long a refresh waits for another process's hold of the settings
    /// lock.
    lock_wait: Duration,
}

impl Session {
    /// A session over `credentials`.
    pub(crate) fn new(credentials: &OAuthCredentials) -> Self {
        Self {
            state: Mutex::new(TokenState {
                access: credentials.access_token.clone(),
                refresh: credentials.refresh_token.clone(),
                expires_at: credentials.expires_at,
                generation: 0,
                failed_at: None,
            }),
            home: credentials.home.clone(),
            runtime: credentials.runtime.clone(),
            lock_wait: refresh_lock_wait(),
        }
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
    /// failed.
    pub(crate) async fn token(&self) -> Result<Token> {
        let mut state = self.state.lock().await;
        if state.access.is_some() && !state.expiring() {
            return state.token().context("no access token");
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
            Ok(()) => state.token().context("no access token"),
            Err(error) if state.access.is_some() && !state.expired() => {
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
        if !self.refreshable(&state) {
            return Ok(false);
        }
        self.refresh_locked(&mut state).await?;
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
            runtime: self.runtime.clone(),
            lock_wait: self.lock_wait,
            refresh: state.refresh.clone(),
        };
        let outcome = tokio::spawn(job.run())
            .await
            .context("the Atlassian token refresh was interrupted")??;
        match outcome {
            Outcome::Adopted(stored) => state.adopt(stored),
            Outcome::Refreshed { grant, previous } => {
                state.access = Some(grant.access_token);
                state.refresh = Some(grant.refresh_token.unwrap_or(previous));
                state.expires_at = grant.expires_in.map(|seconds| now_unix() + seconds);
                state.generation += 1;
                state.failed_at = None;
            }
        }
        Ok(())
    }
}

/// What a refresh is given: the session's refresh token, and where
/// everything is. Owned, so that it can run in a task of its own.
struct Refresh {
    path: std::path::PathBuf,
    profile: Option<String>,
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
}

impl Refresh {
    /// Whether `stored` holds an access token that is good to use.
    fn usable(stored: &StoredTokens) -> bool {
        stored.access.is_some()
            && !stored
                .expires_at
                .is_some_and(|at| at <= now_unix() + EXPIRY_MARGIN_SECONDS)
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
        let mut current = self.refresh.clone();
        if Some(&stored_refresh) != current.as_ref() {
            if Self::usable(&stored) {
                return Ok(Outcome::Adopted(stored));
            }
            current = Some(stored_refresh);
        }
        let refresh = current.context("there is no refresh token to refresh with")?;

        let app = {
            let raw: &dyn EnvSource = &*self.runtime.env;
            match profile {
                Some(name) => store::app_credentials(&settings.profile_env_source_with(&raw, name)),
                None => store::app_credentials(&settings.env_source_with(&raw)),
            }
            .map_err(|error| anyhow::anyhow!("cannot refresh the Atlassian token: {error}"))?
        };
        let server = AuthServer::new(self.runtime.endpoints.clone())?;
        let grant = server
            .refresh(&app, &refresh)
            .await
            .map_err(|error| anyhow::anyhow!("could not refresh the Atlassian token: {error}"))?;

        // The old refresh token is spent now. Save the new one before anything
        // uses the new access token.
        Self::save(&lock, &self.path, profile, &grant, &refresh)?;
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
    ) -> Result<()> {
        let pairs = store::grant_pairs(grant, Some(previous_refresh));
        let borrowed: Vec<(&str, &str)> = pairs.iter().map(|(k, v)| (*k, v.as_str())).collect();
        Settings::replace_env_vars_locked(lock, path, profile, &borrowed, &[]).map_err(|error| {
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
            Session::new(&OAuthCredentials {
                access_token: Some(Secret::new(access)),
                refresh_token: refresh.map(Secret::new),
                expires_at,
                cloud_id: "cloud-1".to_string(),
                scopes: Vec::new(),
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
            })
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
        let session = Session::new(&credentials);
        let token = session.token().await.unwrap();
        assert_eq!(token.secret.expose_secret(), "a1");
        assert!(!session
            .refresh_after_unauthorized(token.generation)
            .await
            .unwrap());
        assert!(fx.server.received_requests().await.unwrap().is_empty());

        credentials.access_token = None;
        let session = Session::new(&credentials);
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
        let none = Session::new(&OAuthCredentials {
            access_token: None,
            refresh_token: None,
            expires_at: None,
            cloud_id: "c".to_string(),
            scopes: Vec::new(),
            home: TokenHome::default(),
            runtime: OAuthRuntime::default(),
        });
        let text = format!(
            "{:#}",
            none.token().await.map(|t| t.generation).unwrap_err()
        );
        assert!(text.contains("no refresh token"), "{text}");
        let unlocated = Session::new(&OAuthCredentials {
            access_token: None,
            refresh_token: Some(Secret::new("r")),
            expires_at: None,
            cloud_id: "c".to_string(),
            scopes: Vec::new(),
            home: TokenHome::default(),
            runtime: OAuthRuntime::default(),
        });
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
        let session = Session::new(&credentials);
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
}
