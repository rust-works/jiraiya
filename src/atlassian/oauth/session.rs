//! The tokens of one client, kept fresh.
//!
//! A [`Session`] hands out the `Authorization` header for each request. It
//! refreshes the access token when it is about to expire, and again when the
//! site answers 401 ([`Session::recover`]) unless another task already has.
//!
//! A refresh token rotates: using one disables it, and the answer carries the
//! next. So a refresh
//!
//! 1. takes the settings lock, so that two processes (the CLI, the MCP server)
//!    do not both spend the same token;
//! 2. re-reads the tokens from `settings.json`: if another process has already
//!    rotated them, those are used and nothing is spent;
//! 3. asks for new tokens;
//! 4. **saves them before using them**, so a crash cannot leave the only valid
//!    refresh token unwritten.
//!
//! Tokens that cannot be rewritten (from the environment, a file or a helper)
//! are used until they expire; a refresh then fails with a message saying so,
//! instead of falling back to anything else.

use anyhow::{Context, Result};
use reqwest::header::HeaderValue;
use tokio::sync::Mutex;

use super::server::AuthServer;
use super::{store, unix_now, ClientApp, OAuthCredentials, OAuthError, TokenSet, TokenStore};
use crate::utils::secret::Secret;

/// How long before it expires an access token is refreshed, in seconds.
pub const REFRESH_MARGIN_SECS: i64 = 60;

/// How long, in seconds, after a refresh that failed while the token still
/// worked, requests use the token without trying again.
pub const REFRESH_BACKOFF_SECS: i64 = 30;

/// An `Authorization` header and the generation of the tokens it came from.
#[derive(Debug, Clone)]
pub struct Authorization {
    /// `Bearer <access token>`, marked sensitive.
    pub header: HeaderValue,
    /// Which tokens the header carries: pass it to [`Session::recover`] if
    /// the site rejects it.
    pub generation: u64,
}

/// The tokens in use.
struct State {
    access: Secret,
    refresh: Option<Secret>,
    expires_at: Option<i64>,
    /// Incremented each time the tokens change.
    generation: u64,
    /// No refresh is attempted before this time (seconds since the Unix
    /// epoch), after one failed while the token still worked.
    retry_at: i64,
}

impl State {
    /// Whether the access token expires within the refresh margin at `now`.
    fn expiring(&self, now: i64) -> bool {
        self.expires_at
            .is_some_and(|at| at.saturating_sub(now) <= REFRESH_MARGIN_SECS)
    }

    /// Whether the access token has expired at `now`.
    fn expired(&self, now: i64) -> bool {
        self.expires_at.is_some_and(|at| at <= now)
    }

    /// Replaces the tokens.
    fn replace(&mut self, access: Secret, refresh: Option<Secret>, expires_at: Option<i64>) {
        self.access = access;
        self.refresh = refresh;
        self.expires_at = expires_at;
        self.generation += 1;
    }
}

/// Why a refresh is wanted.
enum Why {
    /// The access token is about to expire.
    Expiring,
    /// The site rejected this access token.
    Rejected(Secret),
}

/// The tokens of one client and what refreshes them.
pub struct Session {
    state: Mutex<State>,
    store: TokenStore,
    app: ClientApp,
    server: AuthServer,
    clock: fn() -> i64,
}

impl std::fmt::Debug for Session {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Session").finish_non_exhaustive()
    }
}

impl Session {
    /// A session for `credentials`.
    ///
    /// # Errors
    ///
    /// The HTTP client could not be built.
    pub fn new(credentials: &OAuthCredentials) -> Result<Self> {
        Ok(Self {
            state: Mutex::new(State {
                access: credentials.access_token.clone(),
                refresh: credentials.refresh_token.clone(),
                expires_at: credentials.expires_at,
                generation: 0,
                retry_at: i64::MIN,
            }),
            store: credentials.store.clone(),
            app: credentials.app.clone(),
            server: AuthServer::new(credentials.endpoints.clone())?,
            clock: unix_now,
        })
    }

    /// The same session reading the time from `clock`, for tests.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_clock(mut self, clock: fn() -> i64) -> Self {
        self.clock = clock;
        self.server = self.server.with_clock(clock);
        self
    }

    /// The header for the next request, after refreshing the tokens if they
    /// are about to expire.
    ///
    /// A token that is about to expire but has not, and cannot be refreshed
    /// (or whose refresh fails for now), is used as it is.
    ///
    /// # Errors
    ///
    /// The token has expired and cannot be refreshed.
    pub async fn authorization(&self) -> Result<Authorization> {
        let mut state = self.state.lock().await;
        let now = (self.clock)();
        if state.expiring(now) && (state.expired(now) || now >= state.retry_at) {
            if let Err(error) = Box::pin(self.refresh(&mut state, &Why::Expiring)).await {
                if state.expired((self.clock)()) {
                    return Err(error);
                }
                // The token still works: carry on with it, and do not try
                // again (nor warn again) for every request that follows.
                state.retry_at = now.saturating_add(REFRESH_BACKOFF_SECS);
                tracing::warn!("could not refresh the OAuth access token yet: {error:#}");
            }
        }
        Ok(Authorization {
            header: bearer(&state.access)?,
            generation: state.generation,
        })
    }

    /// Refreshes the tokens after the site rejected the ones of `generation`,
    /// unless another request already has.
    ///
    /// # Errors
    ///
    /// The tokens cannot be refreshed.
    pub async fn recover(&self, generation: u64) -> Result<()> {
        let mut state = self.state.lock().await;
        if state.generation != generation {
            return Ok(());
        }
        let rejected = state.access.clone();
        Box::pin(self.refresh(&mut state, &Why::Rejected(rejected))).await
    }

    /// Gets new tokens, as the module documents.
    async fn refresh(&self, state: &mut State, why: &Why) -> Result<()> {
        let (path, profile) = match &self.store {
            TokenStore::Settings { path, profile } => (path, profile.as_deref()),
            TokenStore::ReadOnly(reason) => {
                return Err(OAuthError::CannotRefresh(format!(
                    "the OAuth access token has expired or was rejected, and cannot be refreshed: \
                     {reason}. Supply a fresh token, or run `jiraiya login` to store credentials \
                     jiraiya can refresh"
                ))
                .into());
            }
        };
        if state.refresh.is_none() {
            return Err(OAuthError::CannotRefresh(
                "the OAuth access token has expired or was rejected, and there is no refresh \
                 token: run `jiraiya login` again (a login without `offline_access` lasts an \
                 hour)"
                    .to_string(),
            )
            .into());
        }
        let _lock = store::lock(path).await?;
        // Another process may have rotated the tokens since this one read them.
        let on_disk = store::read_tokens(path, profile)?.ok_or_else(|| {
            OAuthError::CannotRefresh(
                "the OAuth credentials are no longer in settings.json (logged out?): run \
                 `jiraiya login`"
                    .to_string(),
            )
        })?;
        if on_disk.refresh_token != state.refresh || on_disk.access_token != state.access {
            state.replace(
                on_disk.access_token.clone(),
                on_disk.refresh_token.clone(),
                on_disk.expires_at,
            );
            let usable = match why {
                Why::Expiring => !state.expiring((self.clock)()),
                Why::Rejected(rejected) => on_disk.access_token != *rejected,
            };
            if usable {
                return Ok(());
            }
        }
        let Some(refresh) = state.refresh.clone() else {
            return Err(OAuthError::CannotRefresh(
                "there is no refresh token in settings.json: run `jiraiya login` again".to_string(),
            )
            .into());
        };
        let app = self.app.resolve().context(
            "A refresh needs your OAuth app's client ID and secret; they are read from the \
             environment, or from settings.json where `jiraiya login` saved them",
        )?;
        let tokens = self.server.refresh(&app, &refresh).await?;
        save(path, profile, &tokens)?;
        state.replace(
            tokens.access_token,
            tokens.refresh_token,
            Some(tokens.expires_at),
        );
        Ok(())
    }
}

/// Saves `tokens`, saying what that means for the tokens when it fails.
fn save(path: &std::path::Path, profile: Option<&str>, tokens: &TokenSet) -> Result<()> {
    store::write_tokens(path, profile, tokens).context(
        "The refreshed OAuth tokens could not be saved, so they were not used: the refresh \
         token that was replaced may still work for a few minutes, after which \
         `jiraiya login` is needed",
    )
}

/// The `Authorization` header for `token`, marked sensitive.
fn bearer(token: &Secret) -> Result<HeaderValue> {
    let mut value = HeaderValue::from_str(&format!("Bearer {}", token.expose_secret()))
        .context("Invalid Atlassian authorization header")?;
    value.set_sensitive(true);
    Ok(value)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::oauth::fixtures::{
        credentials, endpoints, now, path_of, settings_store, token_body, CLIENT_ID, CLIENT_SECRET,
        NOW,
    };

    fn session(server: &MockServer, store: TokenStore, expires_at: Option<i64>) -> Session {
        Session::new(&credentials(store, endpoints(server), expires_at))
            .unwrap()
            .with_clock(now)
    }

    fn text(header: &HeaderValue) -> String {
        header.to_str().unwrap().to_string()
    }

    async fn expect_refresh(server: &MockServer, from: &str, access: &str, refresh: &str) {
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .and(body_json(json!({
                "grant_type": "refresh_token",
                "client_id": CLIENT_ID,
                "client_secret": CLIENT_SECRET,
                "refresh_token": from,
            })))
            .respond_with(ResponseTemplate::new(200).set_body_json(token_body(access, refresh)))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn a_fresh_token_is_used_without_asking_the_server() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 3600);
        let session = session(&server, store, Some(NOW + 3600));
        let authorization = session.authorization().await.unwrap();
        assert_eq!(text(&authorization.header), "Bearer access-1");
        assert!(authorization.header.is_sensitive());
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_token_about_to_expire_is_refreshed_and_saved_before_it_is_used() {
        let server = MockServer::start().await;
        expect_refresh(&server, "refresh-1", "access-2", "refresh-2").await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 30);
        let path = path_of(&store);
        let session = session(&server, store, Some(NOW + 30));

        let authorization = session.authorization().await.unwrap();

        assert_eq!(text(&authorization.header), "Bearer access-2");
        assert_eq!(authorization.generation, 1);
        let saved = store::read_tokens(&path, None).unwrap().unwrap();
        assert_eq!(saved.access_token.expose_secret(), "access-2");
        assert_eq!(saved.refresh_token.unwrap().expose_secret(), "refresh-2");
        assert_eq!(saved.expires_at, Some(NOW + 3600));
        // A second request needs no second refresh.
        assert_eq!(session.authorization().await.unwrap().generation, 1);
    }

    #[tokio::test]
    async fn the_refresh_token_it_used_is_the_one_that_is_replaced() {
        let server = MockServer::start().await;
        // The answer carries no new refresh token: the old one stays valid.
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "access_token": "access-2",
                "expires_in": 3600,
            })))
            .expect(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW - 5);
        let path = path_of(&store);
        session(&server, store, Some(NOW - 5))
            .authorization()
            .await
            .unwrap();
        let saved = store::read_tokens(&path, None).unwrap().unwrap();
        assert_eq!(saved.refresh_token.unwrap().expose_secret(), "refresh-1");
    }

    #[tokio::test]
    async fn a_rejected_token_is_refreshed_once_for_all_the_requests_that_saw_it() {
        let server = MockServer::start().await;
        expect_refresh(&server, "refresh-1", "access-2", "refresh-2").await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 3600);
        let session = session(&server, store, Some(NOW + 3600));

        let first = session.authorization().await.unwrap();
        let second = session.authorization().await.unwrap();
        assert_eq!(first.generation, second.generation);
        session.recover(first.generation).await.unwrap();
        // The other request was rejected too; the tokens are already new.
        session.recover(second.generation).await.unwrap();

        let after = session.authorization().await.unwrap();
        assert_eq!(text(&after.header), "Bearer access-2");
        assert_eq!(after.generation, first.generation + 1);
    }

    #[tokio::test]
    async fn tokens_another_process_rotated_are_adopted_not_spent() {
        let server = MockServer::start().await;
        // Nothing may be asked of the server: the refresh token is already
        // spent, by the other process.
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(json!({"error": "invalid_grant"})),
            )
            .expect(0)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 30);
        let path = path_of(&store);
        let session = session(&server, store, Some(NOW + 30));
        store::write_tokens(
            &path,
            None,
            &TokenSet {
                access_token: Secret::new("access-other"),
                refresh_token: Some(Secret::new("refresh-other")),
                expires_at: NOW + 3600,
                scopes: Vec::new(),
            },
        )
        .unwrap();

        let authorization = session.authorization().await.unwrap();

        assert_eq!(text(&authorization.header), "Bearer access-other");
        // A request that was rejected before the tokens changed finds them new.
        session.recover(0).await.unwrap();
    }

    #[tokio::test]
    async fn two_sessions_refreshing_at_once_spend_the_refresh_token_once() {
        let server = MockServer::start().await;
        // Only the first use of `refresh-1` succeeds; a second is refused, as
        // Atlassian refuses a rotated token.
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(token_body("access-2", "refresh-2")),
            )
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(
                ResponseTemplate::new(403).set_body_json(json!({"error": "invalid_grant"})),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 30);
        let one = session(&server, store.clone(), Some(NOW + 30));
        let two = session(&server, store, Some(NOW + 30));

        let (a, b) = tokio::join!(one.authorization(), two.authorization());

        assert_eq!(text(&a.unwrap().header), "Bearer access-2");
        assert_eq!(text(&b.unwrap().header), "Bearer access-2");
        let asked = server.received_requests().await.unwrap();
        assert_eq!(asked.len(), 1, "the refresh token is spent once");
    }

    #[tokio::test]
    async fn an_expiring_token_that_cannot_be_refreshed_is_used_until_it_expires() {
        let server = MockServer::start().await;
        let store = TokenStore::ReadOnly("it comes from the environment".to_string());

        let still_valid = session(&server, store.clone(), Some(NOW + 30));
        assert_eq!(
            text(&still_valid.authorization().await.unwrap().header),
            "Bearer access-1"
        );

        let expired = session(&server, store, Some(NOW - 1));
        let error = expired.authorization().await.unwrap_err().to_string();
        assert!(error.contains("cannot be refreshed"), "{error}");
        assert!(error.contains("it comes from the environment"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_rejection_with_read_only_tokens_says_why_nothing_was_refreshed() {
        let server = MockServer::start().await;
        let store = TokenStore::ReadOnly("a helper supplies it".to_string());
        let session = session(&server, store, Some(NOW + 3600));
        let authorization = session.authorization().await.unwrap();
        let error = session
            .recover(authorization.generation)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("a helper supplies it"), "{error}");
        assert!(error.contains("jiraiya login"), "{error}");
    }

    #[tokio::test]
    async fn without_a_refresh_token_an_expired_login_asks_for_a_new_one() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut credentials = credentials(
            settings_store(dir.path(), NOW - 1),
            endpoints(&server),
            Some(NOW - 1),
        );
        credentials.refresh_token = None;
        let session = Session::new(&credentials).unwrap().with_clock(now);
        let error = session.authorization().await.unwrap_err().to_string();
        assert!(error.contains("no refresh token"), "{error}");
        assert!(error.contains("offline_access"), "{error}");
    }

    #[tokio::test]
    async fn a_refresh_that_fails_while_the_token_works_is_not_repeated_for_every_request() {
        use std::sync::atomic::{AtomicI64, Ordering};
        static CLOCK: AtomicI64 = AtomicI64::new(NOW);
        fn clock() -> i64 {
            CLOCK.load(Ordering::SeqCst)
        }
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 50);
        let session = Session::new(&credentials(store, endpoints(&server), Some(NOW + 50)))
            .unwrap()
            .with_clock(clock);

        for _ in 0..5 {
            let authorization = session.authorization().await.unwrap();
            assert_eq!(text(&authorization.header), "Bearer access-1");
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 1);

        // After the pause it tries again.
        CLOCK.store(NOW + REFRESH_BACKOFF_SECS, Ordering::SeqCst);
        session.authorization().await.unwrap();
        assert_eq!(server.received_requests().await.unwrap().len(), 2);

        // Once the token has expired every request tries, and fails loudly.
        CLOCK.store(NOW + 51, Ordering::SeqCst);
        session.authorization().await.unwrap_err();
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn an_unknown_expiry_is_used_until_the_site_rejects_it() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW);
        let session = session(&server, store, None);
        let authorization = session.authorization().await.unwrap();
        assert_eq!(text(&authorization.header), "Bearer access-1");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_refused_refresh_token_says_to_log_in_again_and_changes_nothing() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/oauth/token"))
            .respond_with(ResponseTemplate::new(403).set_body_json(json!({
                "error": "invalid_grant",
                "error_description": "Unknown or invalid refresh token."
            })))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW - 1);
        let path = path_of(&store);
        let error = session(&server, store, Some(NOW - 1))
            .authorization()
            .await
            .unwrap_err();
        assert!(error.to_string().contains("jiraiya login"), "{error:#}");
        assert!(matches!(
            error.downcast_ref::<OAuthError>(),
            Some(OAuthError::InvalidGrant)
        ));
        let saved = store::read_tokens(&path, None).unwrap().unwrap();
        assert_eq!(saved.access_token.expose_secret(), "access-1");
    }

    #[tokio::test]
    async fn a_refresh_that_is_refused_early_leaves_the_token_in_use() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(500))
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW + 30);
        // Not yet expired, so the token is used though it could not be
        // refreshed for now.
        let authorization = session(&server, store, Some(NOW + 30))
            .authorization()
            .await
            .unwrap();
        assert_eq!(text(&authorization.header), "Bearer access-1");
    }

    #[tokio::test]
    async fn a_refresh_needs_the_app_and_says_where_it_is_read_from() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let mut credentials = credentials(
            settings_store(dir.path(), NOW - 1),
            endpoints(&server),
            Some(NOW - 1),
        );
        credentials.app = ClientApp::default();
        let session = Session::new(&credentials).unwrap().with_clock(now);
        let error = format!("{:#}", session.authorization().await.unwrap_err());
        assert!(error.contains("JIRAIYA_OAUTH_CLIENT_ID"), "{error}");
        assert!(error.contains("settings.json"), "{error}");
        assert!(!error.contains("access-1") && !error.contains("refresh-1"));
    }

    #[tokio::test]
    async fn logged_out_elsewhere_is_reported_not_refreshed() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW - 1);
        let path = path_of(&store);
        store::remove_login(&path, None).unwrap();
        let error = session(&server, store, Some(NOW - 1))
            .authorization()
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("no longer in settings.json"), "{error}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn tokens_that_cannot_be_saved_are_not_used() {
        use std::os::unix::fs::PermissionsExt;
        let server = MockServer::start().await;
        expect_refresh(&server, "refresh-1", "access-2", "refresh-2").await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW - 1);
        let path = path_of(&store);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        if std::fs::OpenOptions::new().write(true).open(&path).is_ok() {
            // Running as a user that ignores the mode (root): nothing to test.
            return;
        }
        let session = session(&server, store, Some(NOW - 1));

        let error = format!("{:#}", session.authorization().await.unwrap_err());

        assert!(
            error.contains("could not be saved, so they were not used"),
            "{error}"
        );
        assert!(
            !error.contains("access-2") && !error.contains("refresh-2"),
            "{error}"
        );
    }

    #[test]
    fn debug_never_shows_a_token() {
        let session = Session::new(&credentials(
            TokenStore::ReadOnly("x".into()),
            crate::atlassian::oauth::OAuthEndpoints::default(),
            Some(NOW),
        ))
        .unwrap();
        let shown = format!("{session:?}");
        assert!(
            !shown.contains("access-1") && !shown.contains("refresh-1"),
            "{shown}"
        );
        let authorization = Authorization {
            header: bearer(&Secret::new("access-1")).unwrap(),
            generation: 0,
        };
        assert!(!format!("{authorization:?}").contains("access-1"));
    }

    #[tokio::test]
    async fn rotated_tokens_without_a_refresh_token_cannot_be_refreshed_again() {
        let server = MockServer::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = settings_store(dir.path(), NOW - 1);
        let path = path_of(&store);
        let session = session(&server, store, Some(NOW - 1));
        // Another process saved tokens that are already stale and carry no
        // refresh token.
        crate::utils::settings::Settings::remove_env_vars_in(
            &path,
            None,
            &["ATLASSIAN_OAUTH_REFRESH_TOKEN"],
        )
        .unwrap();
        store::write_tokens(
            &path,
            None,
            &TokenSet {
                access_token: Secret::new("access-other"),
                refresh_token: None,
                expires_at: NOW - 1,
                scopes: Vec::new(),
            },
        )
        .unwrap();
        let error = session.authorization().await.unwrap_err().to_string();
        assert!(
            error.contains("no refresh token in settings.json"),
            "{error}"
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }
}
