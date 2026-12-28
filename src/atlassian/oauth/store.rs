//! A login's tokens in `settings.json`: how they are read, what makes them
//! read-only, and the keys a login or a refresh writes.
//!
//! They live in the `env` map of the profile (the base map without one), under
//! the keys named in [`crate::atlassian::oauth`]. The two tokens are registered
//! secrets, so they are read through [`crate::utils::secret_env`] and also
//! accept their `_FILE`, `_COMMAND` and `_ENV` forms. A token that arrives
//! that way, or in the process environment, is read-only: a refresh rotates the
//! refresh token, so one it could not write back would be spent for nothing.

use std::collections::HashMap;
use std::path::Path;

use anyhow::Result;
use base64::engine::general_purpose::URL_SAFE_NO_PAD as BASE64;
use base64::Engine as _;
use sha2::{Digest, Sha256};

use crate::atlassian::auth::ATLASSIAN_INSTANCE_URL;
use crate::atlassian::oauth::token::{AppCredentials, TokenGrant};
use crate::atlassian::oauth::{
    now_unix, OAuthCredentials, OAuthRuntime, TokenHome, ACCESS_TOKEN_VAR, ACCOUNT_ID_VAR,
    ACCOUNT_TOKENS_VAR, CLIENT_ID_VAR, CLIENT_SECRET_VAR, CLOUD_ID_VAR, EXPIRES_AT_VAR,
    REFRESH_TOKEN_VAR, SCOPES_VAR,
};
use crate::utils::env::EnvSource;
use crate::utils::secret::Secret;
use crate::utils::secret_env::{secret_var, secret_vars_set};
use crate::utils::settings::Settings;

/// Every key a login writes, and a logout removes, for the tokens and the
/// site.
pub(crate) const LOGIN_KEYS: [&str; 7] = [
    ACCESS_TOKEN_VAR,
    REFRESH_TOKEN_VAR,
    EXPIRES_AT_VAR,
    CLOUD_ID_VAR,
    SCOPES_VAR,
    ACCOUNT_ID_VAR,
    ACCOUNT_TOKENS_VAR,
];

/// A digest naming exactly this pair of tokens, without revealing either.
pub(crate) fn tokens_digest(access: Option<&Secret>, refresh: Option<&Secret>) -> String {
    let mut hash = Sha256::new();
    for token in [access, refresh] {
        let token = token.map_or("", |secret| secret.expose_secret());
        // Each with its length, so that no two pairs read the same.
        hash.update((token.len() as u64).to_le_bytes());
        hash.update(token.as_bytes());
    }
    BASE64.encode(&hash.finalize()[..16])
}

/// The account ID `settings.json` holds for the tokens `access` and `refresh`
/// in the `env` map `profile` selects. `None` when it holds none, or holds it
/// for other tokens: ones edited by hand, supplied from elsewhere, or rotated
/// by a process that did not carry it over.
///
/// Read from that map alone, never from the process environment or a
/// repository's settings.
pub(crate) fn account_of(
    settings: &Settings,
    profile: Option<&str>,
    access: Option<&Secret>,
    refresh: Option<&Secret>,
) -> Option<String> {
    let map = env_map(settings, profile)?;
    let id = map.get(ACCOUNT_ID_VAR)?.trim();
    let same = map.get(ACCOUNT_TOKENS_VAR)? == &tokens_digest(access, refresh);
    (same && !id.is_empty()).then(|| id.to_string())
}

/// The `settings.json` pairs that record `account_id` as the account of the
/// tokens `access` and `refresh`.
pub(crate) fn account_pairs(
    account_id: &str,
    access: Option<&Secret>,
    refresh: Option<&Secret>,
) -> [(&'static str, String); 2] {
    [
        (ACCOUNT_ID_VAR, account_id.to_string()),
        (ACCOUNT_TOKENS_VAR, tokens_digest(access, refresh)),
    ]
}

/// The `env` map `profile` selects, or the base one.
pub(crate) fn env_map<'a>(
    settings: &'a Settings,
    profile: Option<&str>,
) -> Option<&'a HashMap<String, String>> {
    match profile {
        Some(name) => settings.profiles.get(name).map(|p| &p.env),
        None => Some(&settings.env),
    }
}

/// A map as an [`EnvSource`], so the secret resolver's own helpers can name
/// which of a secret's spellings it sets.
struct Layer<'a>(&'a HashMap<String, String>);

impl EnvSource for Layer<'_> {
    fn var(&self, key: &str) -> Option<String> {
        self.0.get(key).cloned()
    }
}

/// The tokens as `settings.json` holds them, the plain values only: what a
/// refresh compares with its own to see that another process rotated them,
/// with the site they belong to, to see that they are still of the same login.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct StoredTokens {
    /// The access token.
    pub(crate) access: Option<Secret>,
    /// The refresh token.
    pub(crate) refresh: Option<Secret>,
    /// When the access token expires, in Unix seconds.
    pub(crate) expires_at: Option<i64>,
    /// The cloud ID of the site.
    pub(crate) cloud_id: Option<String>,
    /// The site URL, as written.
    pub(crate) site: Option<String>,
}

/// What `settings` holds for the tokens of `profile`.
pub(crate) fn stored_tokens(settings: &Settings, profile: Option<&str>) -> StoredTokens {
    let Some(map) = env_map(settings, profile) else {
        return StoredTokens::default();
    };
    let secret = |key: &str| {
        map.get(key)
            .filter(|value| !value.is_empty())
            .map(|value| Secret::new(value.as_str()))
    };
    StoredTokens {
        access: secret(ACCESS_TOKEN_VAR),
        refresh: secret(REFRESH_TOKEN_VAR),
        expires_at: map.get(EXPIRES_AT_VAR).and_then(|v| v.trim().parse().ok()),
        cloud_id: map.get(CLOUD_ID_VAR).map(|v| v.trim().to_string()),
        site: map.get(ATLASSIAN_INSTANCE_URL).cloned(),
    }
}

/// The spellings of the refresh token (when `refresh`) or the access token that
/// the `env` map `profile` selects sets other than the plain one: the `_FILE`,
/// `_COMMAND` and `_ENV` forms, whose token [`stored_tokens`] does not read.
pub(crate) fn indirect_forms(
    settings: &Settings,
    profile: Option<&str>,
    refresh: bool,
) -> Vec<String> {
    let name = if refresh {
        REFRESH_TOKEN_VAR
    } else {
        ACCESS_TOKEN_VAR
    };
    env_map(settings, profile).map_or_else(Vec::new, |map| {
        secret_vars_set(&Layer(map), name)
            .into_iter()
            .filter(|set| set != name)
            .collect()
    })
}

/// Whether the settings file's `text`, JSON that need not load as
/// [`Settings`], sets an OAuth token in any form in the `env` map `profile`
/// selects: what a logout removes all the same.
pub(crate) fn sets_a_token_untyped(text: &str, profile: Option<&str>) -> bool {
    let Ok(value) = serde_json::from_str::<serde_json::Value>(text) else {
        return false;
    };
    let env = match profile {
        Some(name) => value.get("profiles").and_then(|p| p.get(name)),
        None => Some(&value),
    }
    .and_then(|owner| owner.get("env"))
    .and_then(serde_json::Value::as_object);
    let Some(env) = env else {
        return false;
    };
    // Any value counts as set: only the presence of the key is asked.
    let keys: HashMap<String, String> = env
        .keys()
        .map(|key| (key.clone(), "set".to_string()))
        .collect();
    [ACCESS_TOKEN_VAR, REFRESH_TOKEN_VAR]
        .into_iter()
        .any(|name| !secret_vars_set(&Layer(&keys), name).is_empty())
}

/// Whether the `env` map `profile` selects sets an OAuth token, as the plain
/// variable or its `_FILE`, `_COMMAND` or `_ENV` form. No token is resolved.
fn sets_a_token(settings: &Settings, profile: Option<&str>) -> bool {
    env_map(settings, profile).is_some_and(|map| {
        [ACCESS_TOKEN_VAR, REFRESH_TOKEN_VAR]
            .into_iter()
            .any(|name| !secret_vars_set(&Layer(map), name).is_empty())
    })
}

/// Writes a login's `vars` over the `env` map `profile` selects, removing the
/// keys in `remove`, in one hold of the settings lock. When the map set an
/// OAuth token before, returns the settings as they were: that login is gone
/// from the file now, and nothing has asked Atlassian to revoke it. They are
/// read under the same hold, so their refresh token is the one removed, even
/// when a refresh was rotating it beside this.
pub(crate) fn replace_login(
    settings_path: &Path,
    profile: Option<&str>,
    vars: &[(&str, &str)],
    remove: &[&str],
) -> Result<Option<Settings>> {
    let lock = Settings::lock(settings_path)?;
    let before = Settings::load_from_path(settings_path)?;
    let replaced = sets_a_token(&before, profile).then_some(before);
    Settings::replace_env_vars_locked(&lock, settings_path, profile, vars, remove)?;
    Ok(replaced)
}

/// Why the tokens `profile` reads cannot be written back, or `None` when they
/// can: they come from the process environment (which outranks the file when
/// no profile is selected), or from a `_FILE`, `_COMMAND` or `_ENV` form in
/// the file.
pub(crate) fn read_only_reason(
    settings: &Settings,
    raw: &impl EnvSource,
    profile: Option<&str>,
) -> Option<String> {
    for name in [ACCESS_TOKEN_VAR, REFRESH_TOKEN_VAR] {
        if profile.is_none() {
            let set = secret_vars_set(raw, name);
            if !set.is_empty() {
                return Some(format!(
                    "{} {} set in the process environment",
                    set.join(", "),
                    if set.len() == 1 { "is" } else { "are" }
                ));
            }
        }
        if let Some(map) = env_map(settings, profile) {
            let others: Vec<String> = secret_vars_set(&Layer(map), name)
                .into_iter()
                .filter(|set| set != name)
                .collect();
            if !others.is_empty() {
                return Some(format!(
                    "{} is set in settings.json, so the token is read from elsewhere",
                    others.join(", ")
                ));
            }
        }
    }
    None
}

/// The credentials `env` holds, with the token's home and runtime left for the
/// caller to fill in. `Ok(None)` when no token is set.
///
/// # Errors
///
/// When a token's `_FILE`, `_COMMAND` or `_ENV` form cannot be resolved.
pub(crate) fn credentials_from(env: &impl EnvSource) -> Result<Option<OAuthCredentials>> {
    let access_token = secret_var(env, ACCESS_TOKEN_VAR)?;
    let refresh_token = secret_var(env, REFRESH_TOKEN_VAR)?;
    if access_token.is_none() && refresh_token.is_none() {
        return Ok(None);
    }
    let expires_at = env
        .var(EXPIRES_AT_VAR)
        .and_then(|value| value.trim().parse().ok());
    let cloud_id = env
        .var(CLOUD_ID_VAR)
        .map(|value| value.trim().to_string())
        .unwrap_or_default();
    let scopes = env
        .var(SCOPES_VAR)
        .map(|value| value.split_whitespace().map(str::to_string).collect())
        .unwrap_or_default();
    Ok(Some(OAuthCredentials {
        access_token,
        refresh_token,
        expires_at,
        cloud_id,
        scopes,
        account_id: None,
        home: TokenHome::default(),
        runtime: OAuthRuntime::default(),
    }))
}

/// The OAuth app's client ID and secret, read through `env`.
///
/// # Errors
///
/// When either is missing, or the secret's source cannot be resolved. The
/// message names the variables, never a value.
pub(crate) fn app_credentials(env: &impl EnvSource) -> Result<AppCredentials> {
    let client_id = env
        .var(CLIENT_ID_VAR)
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    let client_secret = secret_var(env, CLIENT_SECRET_VAR)?;
    match (client_id, client_secret) {
        (Some(client_id), Some(client_secret)) => Ok(AppCredentials {
            client_id,
            client_secret,
        }),
        (id, secret) => {
            let missing: Vec<&str> = [
                id.is_none().then_some(CLIENT_ID_VAR),
                secret.is_none().then_some(CLIENT_SECRET_VAR),
            ]
            .into_iter()
            .flatten()
            .collect();
            anyhow::bail!(
                "{} {} not set; they identify the OAuth app the login is made with \
                 (docs/oauth.md explains how to register one)",
                missing.join(" and "),
                if missing.len() == 1 { "is" } else { "are" }
            )
        }
    }
}

/// Whether the OAuth app's client ID and secret (in any form) are both in the
/// `env` map `profile` selects, as the user wrote them, so that a refresh by
/// any process that reads that file can find them. A login never writes them
/// and a logout never removes them: they are the user's, not the login's.
pub(crate) fn app_is_in_settings(settings: &Settings, profile: Option<&str>) -> bool {
    let Some(map) = env_map(settings, profile) else {
        return false;
    };
    map.get(CLIENT_ID_VAR)
        .is_some_and(|id| !id.trim().is_empty())
        && !secret_vars_set(&Layer(map), CLIENT_SECRET_VAR).is_empty()
}

/// The `settings.json` pairs a grant is stored as: the tokens, when the access
/// token expires and, when the server said, the scopes.
///
/// A response without a refresh token keeps `previous`, which a refresh
/// replaces only when Atlassian rotated it.
pub(crate) fn grant_pairs(
    grant: &TokenGrant,
    previous_refresh: Option<&Secret>,
) -> Vec<(&'static str, String)> {
    let mut pairs = vec![(
        ACCESS_TOKEN_VAR,
        grant.access_token.expose_secret().to_string(),
    )];
    if let Some(refresh) = grant.refresh_token.as_ref().or(previous_refresh) {
        pairs.push((REFRESH_TOKEN_VAR, refresh.expose_secret().to_string()));
    }
    if let Some(seconds) = grant.expires_in {
        pairs.push((EXPIRES_AT_VAR, (now_unix() + seconds).to_string()));
    }
    if let Some(scopes) = &grant.scopes {
        pairs.push((SCOPES_VAR, scopes.join(" ")));
    }
    pairs
}

/// Where the tokens of `profile` live, for the credentials loaded from
/// `settings` and `raw`. The path is filled in by the caller that knows it.
pub(crate) fn home_for(
    settings: &Settings,
    raw: &impl EnvSource,
    profile: Option<&str>,
) -> TokenHome {
    TokenHome {
        settings_path: None,
        profile: profile.map(str::to_string),
        read_only: read_only_reason(settings, raw, profile),
    }
}

/// Completes `home` with the settings file the credentials were loaded from;
/// without one there is nowhere to write a refreshed token.
pub(crate) fn with_path(mut home: TokenHome, path: Option<std::path::PathBuf>) -> TokenHome {
    if path.is_none() && home.read_only.is_none() {
        home.read_only = Some("the location of settings.json is not known".to_string());
    }
    home.settings_path = path;
    home
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;

    fn settings(json: &str) -> Settings {
        serde_json::from_str(json).unwrap()
    }

    #[test]
    fn stored_tokens_read_the_plain_values_of_the_selected_map() {
        let s = settings(
            r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "base-a"},
                "profiles": {"work": {"env": {
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a",
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r",
                    "ATLASSIAN_OAUTH_EXPIRES_AT": " 1700000000 "}}}}"#,
        );
        let work = stored_tokens(&s, Some("work"));
        assert_eq!(work.access.unwrap().expose_secret(), "a");
        assert_eq!(work.refresh.unwrap().expose_secret(), "r");
        assert_eq!(work.expires_at, Some(1_700_000_000));
        assert_eq!(work.cloud_id, None);
        let base = stored_tokens(&s, None);
        assert_eq!(base.access.unwrap().expose_secret(), "base-a");
        assert_eq!(base.refresh, None);
        assert_eq!(stored_tokens(&s, Some("missing")), StoredTokens::default());
    }

    #[test]
    fn empty_and_unparsable_stored_values_count_as_absent() {
        let s = settings(
            r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "",
                        "ATLASSIAN_OAUTH_EXPIRES_AT": "soon"}}"#,
        );
        assert_eq!(stored_tokens(&s, None), StoredTokens::default());
    }

    #[test]
    fn a_token_is_found_in_json_that_does_not_load() {
        let text = r#"{"mcp": 5, "env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE": "/x"},
                       "profiles": {"work": {"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": 1}}}}"#;
        assert!(sets_a_token_untyped(text, None));
        assert!(sets_a_token_untyped(text, Some("work")));
        assert!(!sets_a_token_untyped(text, Some("other")));
        assert!(!sets_a_token_untyped(
            r#"{"env": {"ATLASSIAN_API_TOKEN": "t"}}"#,
            None
        ));
        assert!(!sets_a_token_untyped("{", None));
        assert!(!sets_a_token_untyped("[]", None));
    }

    #[test]
    fn a_replaced_login_is_read_under_the_lock_that_removes_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let write = |refresh: &str| {
            let text = serde_json::json!({"env": {REFRESH_TOKEN_VAR: refresh}}).to_string();
            std::fs::write(&path, text).unwrap();
        };
        write("first-refresh");
        // A refresh holds the lock, and saves the rotated token before it lets
        // go.
        let held = Settings::lock(&path).unwrap();
        let before = std::thread::scope(|scope| {
            let replacing =
                scope.spawn(|| replace_login(&path, None, &[], &[REFRESH_TOKEN_VAR]).unwrap());
            // Long enough for a read made without the lock to have happened.
            std::thread::sleep(std::time::Duration::from_millis(300));
            write("rotated-refresh");
            drop(held);
            replacing.join().unwrap()
        })
        .unwrap();
        let replaced = stored_tokens(&before, None).refresh.unwrap();
        assert_eq!(replaced.expose_secret(), "rotated-refresh");
    }

    #[test]
    fn plain_tokens_in_the_file_are_writable() {
        let s = settings(
            r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "a", "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r"}}"#,
        );
        assert_eq!(read_only_reason(&s, &MapEnv::new(), None), None);
    }

    #[test]
    fn a_token_in_the_process_environment_is_read_only_unless_a_profile_is_selected() {
        let s =
            settings(r#"{"profiles": {"work": {"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN": "r"}}}}"#);
        let raw = MapEnv::new().with("ATLASSIAN_OAUTH_REFRESH_TOKEN", "from-env");
        let reason = read_only_reason(&s, &raw, None).unwrap();
        assert!(
            reason.contains("ATLASSIAN_OAUTH_REFRESH_TOKEN is set in the process environment"),
            "{reason}"
        );
        assert!(!reason.contains("from-env"));
        // A selected profile ignores the process environment for credentials.
        assert_eq!(read_only_reason(&s, &raw, Some("work")), None);
    }

    #[test]
    fn a_file_command_or_env_form_in_the_settings_is_read_only() {
        for companion in ["_FILE", "_COMMAND", "_ENV"] {
            let s = settings(&format!(
                r#"{{"env": {{"ATLASSIAN_OAUTH_ACCESS_TOKEN{companion}": "x"}}}}"#
            ));
            let reason = read_only_reason(&s, &MapEnv::new(), None).unwrap();
            assert!(
                reason.contains(&format!("ATLASSIAN_OAUTH_ACCESS_TOKEN{companion} is set")),
                "{reason}"
            );
        }
    }

    #[test]
    fn credentials_are_read_with_their_site_and_scopes() {
        let env = MapEnv::new()
            .with("ATLASSIAN_OAUTH_ACCESS_TOKEN", "a")
            .with("ATLASSIAN_OAUTH_EXPIRES_AT", "123")
            .with("ATLASSIAN_OAUTH_CLOUD_ID", " cloud-1 ")
            .with("ATLASSIAN_OAUTH_SCOPES", "read:jira-work  offline_access");
        let credentials = credentials_from(&env).unwrap().unwrap();
        assert_eq!(credentials.access_token.unwrap().expose_secret(), "a");
        assert_eq!(credentials.refresh_token, None);
        assert_eq!(credentials.expires_at, Some(123));
        assert_eq!(credentials.cloud_id, "cloud-1");
        assert_eq!(credentials.scopes, ["read:jira-work", "offline_access"]);
        assert!(credentials_from(&MapEnv::new()).unwrap().is_none());
    }

    #[test]
    fn a_refresh_token_alone_is_enough_to_have_credentials() {
        let env = MapEnv::new().with("ATLASSIAN_OAUTH_REFRESH_TOKEN", "r");
        let credentials = credentials_from(&env).unwrap().unwrap();
        assert!(credentials.access_token.is_none());
        assert_eq!(credentials.cloud_id, "");
        assert!(!credentials.is_usable());
    }

    #[test]
    fn an_unresolvable_token_source_is_an_error_naming_the_variable() {
        let env = MapEnv::new().with("ATLASSIAN_OAUTH_ACCESS_TOKEN_FILE", "relative/path");
        let error = credentials_from(&env).unwrap_err().to_string();
        assert!(
            error.contains("ATLASSIAN_OAUTH_ACCESS_TOKEN_FILE"),
            "{error}"
        );
    }

    #[test]
    fn app_credentials_need_both_values_and_say_which_is_missing() {
        let env = MapEnv::new()
            .with("JIRAIYA_OAUTH_CLIENT_ID", " id ")
            .with("JIRAIYA_OAUTH_CLIENT_SECRET", "s3cret");
        let app = app_credentials(&env).unwrap();
        assert_eq!(app.client_id, "id");
        assert_eq!(app.client_secret.expose_secret(), "s3cret");

        let error = app_credentials(&MapEnv::new().with("JIRAIYA_OAUTH_CLIENT_ID", "id"))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("JIRAIYA_OAUTH_CLIENT_SECRET is not set"),
            "{error}"
        );
        assert!(error.contains("JIRAIYA_OAUTH_CLIENT_SECRET"), "{error}");
        assert!(!error.contains("JIRAIYA_OAUTH_CLIENT_ID"), "{error}");

        let error = app_credentials(&MapEnv::new()).unwrap_err().to_string();
        assert!(error.contains(" are not set"), "{error}");
        assert!(
            error.contains("JIRAIYA_OAUTH_CLIENT_ID and JIRAIYA_OAUTH_CLIENT_SECRET"),
            "{error}"
        );
    }

    #[test]
    fn the_app_is_in_settings_only_when_the_map_has_both_halves() {
        let settings = |env: serde_json::Value| -> Settings {
            serde_json::from_value(serde_json::json!({"env": env})).unwrap()
        };
        assert!(app_is_in_settings(
            &settings(serde_json::json!({
                "JIRAIYA_OAUTH_CLIENT_ID": "id",
                "JIRAIYA_OAUTH_CLIENT_SECRET": "s",
            })),
            None
        ));
        assert!(app_is_in_settings(
            &settings(serde_json::json!({
                "JIRAIYA_OAUTH_CLIENT_ID": "id",
                "JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND": "op read x",
            })),
            None
        ));
        for env in [
            serde_json::json!({}),
            serde_json::json!({"JIRAIYA_OAUTH_CLIENT_ID": "id"}),
            serde_json::json!({"JIRAIYA_OAUTH_CLIENT_SECRET": "s"}),
            serde_json::json!({"JIRAIYA_OAUTH_CLIENT_ID": " ", "JIRAIYA_OAUTH_CLIENT_SECRET": "s"}),
        ] {
            assert!(!app_is_in_settings(&settings(env), None));
        }
        // A profile that is not there has nothing.
        assert!(!app_is_in_settings(
            &settings(serde_json::json!({})),
            Some("work")
        ));
    }

    #[test]
    fn a_grant_is_stored_with_its_expiry_and_keeps_the_refresh_token_it_was_not_given() {
        let grant = TokenGrant {
            access_token: Secret::new("a2"),
            refresh_token: None,
            expires_in: Some(3600),
            scopes: Some(vec!["x".to_string(), "y".to_string()]),
        };
        let before = now_unix();
        let pairs = grant_pairs(&grant, Some(&Secret::new("r1")));
        let get = |key: &str| {
            pairs
                .iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get(ACCESS_TOKEN_VAR).as_deref(), Some("a2"));
        assert_eq!(get(REFRESH_TOKEN_VAR).as_deref(), Some("r1"));
        assert_eq!(get(SCOPES_VAR).as_deref(), Some("x y"));
        let expires: i64 = get(EXPIRES_AT_VAR).unwrap().parse().unwrap();
        assert!((before + 3600..=now_unix() + 3600).contains(&expires));

        let rotated = TokenGrant {
            refresh_token: Some(Secret::new("r2")),
            expires_in: None,
            scopes: None,
            ..grant
        };
        let pairs = grant_pairs(&rotated, Some(&Secret::new("r1")));
        assert_eq!(pairs.len(), 2, "{pairs:?}");
        assert!(pairs.contains(&(REFRESH_TOKEN_VAR, "r2".to_string())));
        assert!(grant_pairs(&rotated, None)
            .iter()
            .any(|(k, _)| *k == REFRESH_TOKEN_VAR));
        let bare = TokenGrant {
            refresh_token: None,
            ..rotated
        };
        assert!(grant_pairs(&bare, None)
            .iter()
            .all(|(k, _)| *k != REFRESH_TOKEN_VAR));
    }

    #[test]
    fn a_home_without_a_settings_file_is_read_only() {
        let home = TokenHome::default();
        let without = with_path(home.clone(), None);
        assert!(without.read_only.unwrap().contains("not known"));
        let with = with_path(home, Some("/x/settings.json".into()));
        assert_eq!(with.read_only, None);
        assert_eq!(
            with.settings_path.unwrap().to_str(),
            Some("/x/settings.json")
        );
        let earlier = TokenHome {
            read_only: Some("because".to_string()),
            ..TokenHome::default()
        };
        assert_eq!(
            with_path(earlier, None).read_only.as_deref(),
            Some("because")
        );
    }

    #[test]
    fn home_for_names_the_profile_and_classifies_the_source() {
        let s = settings(r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE": "/x"}}"#);
        let home = home_for(&s, &MapEnv::new(), None);
        assert!(home.read_only.is_some());
        let home = home_for(&Settings::default(), &MapEnv::new(), Some("work"));
        assert_eq!(home.profile.as_deref(), Some("work"));
        assert_eq!(home.read_only, None);
    }

    #[test]
    fn a_saved_account_is_of_exactly_the_tokens_it_was_saved_with() {
        let (access, refresh, other) = (Secret::new("a"), Secret::new("r"), Secret::new("x"));
        let pairs = account_pairs("acct-1", Some(&access), Some(&refresh));
        let env: serde_json::Map<String, serde_json::Value> = pairs
            .into_iter()
            .map(|(key, value)| (key.to_string(), value.into()))
            .collect();
        let s = settings(&serde_json::json!({"profiles": {"work": {"env": env}}}).to_string());
        let of = |access, refresh| account_of(&s, Some("work"), access, refresh);
        assert_eq!(of(Some(&access), Some(&refresh)).as_deref(), Some("acct-1"));
        assert_eq!(of(Some(&other), Some(&refresh)), None);
        assert_eq!(of(Some(&access), Some(&other)), None);
        assert_eq!(of(Some(&access), None), None);
        // Another profile, and the base map, hold none.
        assert_eq!(account_of(&s, None, Some(&access), Some(&refresh)), None);
        // One token is not taken for the other.
        assert_ne!(
            tokens_digest(Some(&access), None),
            tokens_digest(None, Some(&access))
        );
        assert_ne!(
            tokens_digest(Some(&Secret::new("ab")), Some(&Secret::new("c"))),
            tokens_digest(Some(&Secret::new("a")), Some(&Secret::new("bc")))
        );
    }
}
