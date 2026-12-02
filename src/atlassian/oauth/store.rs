//! Where OAuth credentials are saved.
//!
//! That is the `env` map of the active profile in `~/.jiraiya/settings.json`,
//! the file and the writer the API token and PAT use, owner-only (STYLE-0030,
//! `Settings::replace_env_vars_in`).
//!
//! A refresh token rotates, so jiraiya writes it back, and the CLI and the MCP
//! server (a long-lived process) may do so at once. Writers take an advisory
//! lock on a file beside `settings.json` ([`lock`]) and re-read the tokens
//! under it before spending the refresh token ([`read_tokens`]).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::{
    ClientApp, TokenSet, ATLASSIAN_OAUTH_ACCESS_TOKEN, ATLASSIAN_OAUTH_CLOUD_ID,
    ATLASSIAN_OAUTH_EXPIRES_AT, ATLASSIAN_OAUTH_REFRESH_TOKEN, ATLASSIAN_OAUTH_SCOPES,
    JIRAIYA_OAUTH_CLIENT_SECRET,
};
use crate::atlassian::auth::{
    ATLASSIAN_API_TOKEN, ATLASSIAN_EMAIL, ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT,
};
use crate::utils::secret::Secret;
use crate::utils::secret_env::spellings;
use crate::utils::settings::Settings;

/// Every variable of the tokens, the site and the grant (not the app's own
/// configuration, which a logout leaves for the next login).
pub const OAUTH_KEYS: [&str; 5] = [
    ATLASSIAN_OAUTH_ACCESS_TOKEN,
    ATLASSIAN_OAUTH_REFRESH_TOKEN,
    ATLASSIAN_OAUTH_EXPIRES_AT,
    ATLASSIAN_OAUTH_CLOUD_ID,
    ATLASSIAN_OAUTH_SCOPES,
];

/// The tokens as they stand in the settings file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredTokens {
    /// The access token.
    pub access_token: Secret,
    /// The refresh token.
    pub refresh_token: Option<Secret>,
    /// When the access token expires, in seconds since the Unix epoch.
    pub expires_at: Option<i64>,
}

/// The path of the lock file beside `settings`.
fn lock_path(settings: &Path) -> PathBuf {
    let mut name = settings
        .file_name()
        .map_or_else(|| "settings.json".into(), std::ffi::OsString::from);
    name.push(".lock");
    settings.with_file_name(name)
}

/// A held lock on the settings file's tokens; released when dropped.
#[derive(Debug)]
pub struct LockGuard {
    _file: std::fs::File,
}

/// Takes the exclusive lock that serialises token writers, waiting for it.
///
/// The wait is blocking, so it runs off the async workers. It lasts as long
/// as another process's refresh does (a request, bounded by the HTTP
/// timeouts).
///
/// # Errors
///
/// The lock file could not be created or locked.
pub async fn lock(settings: &Path) -> Result<LockGuard> {
    let path = lock_path(settings);
    tokio::task::spawn_blocking(move || lock_blocking(&path))
        .await
        .context("The task taking the settings lock failed")?
}

/// [`lock`], waiting on the calling thread.
fn lock_blocking(path: &Path) -> Result<LockGuard> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        crate::utils::fs::ensure_dir_0700(parent)?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).truncate(false).write(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let file = options
        .open(path)
        .with_context(|| format!("Failed to open the lock file {}", path.display()))?;
    // patchcov: coverage ignore reason="an advisory lock fails only on EINTR or ENOLCK, which a test cannot provoke"
    file.lock()
        .with_context(|| format!("Failed to lock {}", path.display()))?;
    // patchcov: coverage end
    Ok(LockGuard { _file: file })
}

/// The tokens saved for `profile` in the settings file at `path`, or `None`
/// when there are none.
///
/// # Errors
///
/// The settings file could not be read.
pub fn read_tokens(path: &Path, profile: Option<&str>) -> Result<Option<StoredTokens>> {
    let settings = Settings::load_from_path(path)?;
    let env = match profile {
        Some(name) => settings.profiles.get(name).map(|p| &p.env),
        None => Some(&settings.env),
    };
    let Some(env) = env else { return Ok(None) };
    let get = |key: &str| env.get(key).filter(|v| !v.is_empty());
    Ok(
        get(ATLASSIAN_OAUTH_ACCESS_TOKEN).map(|access| StoredTokens {
            access_token: Secret::new(access.as_str()),
            refresh_token: get(ATLASSIAN_OAUTH_REFRESH_TOKEN).map(|t| Secret::new(t.as_str())),
            expires_at: get(ATLASSIAN_OAUTH_EXPIRES_AT).and_then(|v| v.trim().parse().ok()),
        }),
    )
}

/// Saves rotated `tokens` over those of `profile`'s `env` map, leaving the
/// rest of the settings as they are. The caller holds [`lock`].
///
/// # Errors
///
/// The file could not be written, or the map fetches a token through a
/// `_COMMAND` (which a write would silently replace).
pub fn write_tokens(path: &Path, profile: Option<&str>, tokens: &TokenSet) -> Result<()> {
    let expires = tokens.expires_at.to_string();
    let scopes = tokens.scopes.join(" ");
    let mut vars: Vec<(&str, &str)> = vec![
        (
            ATLASSIAN_OAUTH_ACCESS_TOKEN,
            tokens.access_token.expose_secret(),
        ),
        (ATLASSIAN_OAUTH_EXPIRES_AT, &expires),
    ];
    if let Some(refresh) = &tokens.refresh_token {
        vars.push((ATLASSIAN_OAUTH_REFRESH_TOKEN, refresh.expose_secret()));
    }
    if !tokens.scopes.is_empty() {
        vars.push((ATLASSIAN_OAUTH_SCOPES, &scopes));
    }
    Settings::replace_env_vars_in(path, profile, &vars, &[])
}

/// What a login saves.
#[derive(Debug)]
pub struct LoginSave<'a> {
    /// The site's URL, as validated.
    pub site_url: &'a str,
    /// The site's cloud ID.
    pub cloud_id: &'a str,
    /// The tokens issued.
    pub tokens: &'a TokenSet,
    /// The OAuth app, so that a refresh finds it where the shell's
    /// environment is not.
    pub app: &'a ClientApp,
}

/// Saves a login to `profile`'s `env` map (the base map without one).
///
/// It saves the site, the tokens, the grant and the app's configuration. Any
/// Basic or PAT credentials of that map are removed, since one map holds one
/// kind. The caller holds [`lock`].
///
/// # Errors
///
/// As [`write_tokens`].
pub fn save_login(path: &Path, profile: Option<&str>, save: &LoginSave<'_>) -> Result<()> {
    let expires = save.tokens.expires_at.to_string();
    let scopes = save.tokens.scopes.join(" ");
    let mut vars: Vec<(&str, &str)> = vec![
        (ATLASSIAN_INSTANCE_URL, save.site_url),
        (ATLASSIAN_OAUTH_CLOUD_ID, save.cloud_id),
        (
            ATLASSIAN_OAUTH_ACCESS_TOKEN,
            save.tokens.access_token.expose_secret(),
        ),
        (ATLASSIAN_OAUTH_EXPIRES_AT, &expires),
        (ATLASSIAN_OAUTH_SCOPES, &scopes),
    ];
    // The app's secret is rewritten as the user configured it: the old
    // spellings go in the same write, so that none is left to conflict with
    // it and a failed write loses none.
    let mut remove: Vec<&str> = vec![
        ATLASSIAN_EMAIL,
        ATLASSIAN_API_TOKEN,
        ATLASSIAN_PAT,
        JIRAIYA_OAUTH_CLIENT_SECRET,
    ];
    match &save.tokens.refresh_token {
        Some(refresh) => vars.push((ATLASSIAN_OAUTH_REFRESH_TOKEN, refresh.expose_secret())),
        None => remove.push(ATLASSIAN_OAUTH_REFRESH_TOKEN),
    }
    let app = save.app.saved_settings();
    vars.extend(app.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    Settings::replace_env_vars_in(path, profile, &vars, &remove)
}

/// Removes the tokens, the site and the grant of `profile`'s `env` map.
///
/// That is the OAuth keys and the instance URL (the instance URL only when the
/// map holds OAuth credentials, so a logout of nothing changes nothing). The
/// app's configuration stays. Returns whether anything was removed.
///
/// # Errors
///
/// The settings file could not be read or written.
pub fn remove_login(path: &Path, profile: Option<&str>) -> Result<bool> {
    let mut keys = OAUTH_KEYS.to_vec();
    // The site goes with the login, but a map with no login keeps its own.
    if map_has_oauth(&Settings::load_from_path(path)?, profile) {
        keys.push(ATLASSIAN_INSTANCE_URL);
    }
    Settings::remove_env_vars_in(path, profile, &keys)
}

/// Every spelling of the OAuth secrets, for naming what a source sets.
#[must_use]
pub fn secret_spellings() -> Vec<String> {
    [ATLASSIAN_OAUTH_ACCESS_TOKEN, ATLASSIAN_OAUTH_REFRESH_TOKEN]
        .into_iter()
        .flat_map(spellings)
        .collect()
}

/// Whether `profile`'s `env` map (the base map without one) of `settings` sets
/// any OAuth variable, in any form.
#[must_use]
pub fn map_has_oauth(settings: &Settings, profile: Option<&str>) -> bool {
    let env = match profile {
        Some(name) => settings.profiles.get(name).map(|p| &p.env),
        None => Some(&settings.env),
    };
    env.is_some_and(|env| {
        secret_spellings()
            .iter()
            .any(|key| env.get(key).is_some_and(|v| !v.is_empty()))
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::oauth::fixtures::{app_env, CLIENT_ID, CLIENT_SECRET, SITE};
    use crate::test_support::env::MapEnv;

    fn tokens(access: &str, refresh: Option<&str>) -> TokenSet {
        TokenSet {
            access_token: Secret::new(access),
            refresh_token: refresh.map(Secret::new),
            expires_at: 1_234,
            scopes: vec!["read:jira-work".to_string(), "offline_access".to_string()],
        }
    }

    fn json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    fn save(path: &Path, profile: Option<&str>, tokens: &TokenSet, app: &ClientApp) {
        save_login(
            path,
            profile,
            &LoginSave {
                site_url: SITE,
                cloud_id: "cloud-1",
                tokens,
                app,
            },
        )
        .unwrap();
    }

    #[test]
    fn a_login_is_saved_to_the_base_map_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save(
            &path,
            None,
            &tokens("access", Some("refresh")),
            &ClientApp::from_env(&app_env()),
        );
        let saved = json(&path);
        let env = &saved["env"];
        assert_eq!(env["ATLASSIAN_INSTANCE_URL"], SITE);
        assert_eq!(env["ATLASSIAN_OAUTH_CLOUD_ID"], "cloud-1");
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], "access");
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "refresh");
        assert_eq!(env["ATLASSIAN_OAUTH_EXPIRES_AT"], "1234");
        assert_eq!(
            env["ATLASSIAN_OAUTH_SCOPES"],
            "read:jira-work offline_access"
        );
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], CLIENT_ID);
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_SECRET"], CLIENT_SECRET);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }

    #[test]
    fn a_login_replaces_other_credentials_of_the_map_and_keeps_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            serde_json::json!({
                "env": {"ATLASSIAN_EMAIL": "a@example.com", "ATLASSIAN_API_TOKEN": "t",
                         "ATLASSIAN_PAT": "p", "KEEP": "me"},
                "profiles": {"work": {"env": {"ATLASSIAN_API_TOKEN": "work-token"}}},
                "mcp": {"read_only": true}
            })
            .to_string(),
        )
        .unwrap();
        save(
            &path,
            None,
            &tokens("a", None),
            &ClientApp::from_env(&app_env()),
        );
        let saved = json(&path);
        for gone in ["ATLASSIAN_EMAIL", "ATLASSIAN_API_TOKEN", "ATLASSIAN_PAT"] {
            assert!(saved["env"].get(gone).is_none(), "{gone}");
        }
        assert_eq!(saved["env"]["KEEP"], "me");
        assert_eq!(
            saved["profiles"]["work"]["env"]["ATLASSIAN_API_TOKEN"],
            "work-token"
        );
        assert_eq!(saved["mcp"]["read_only"], true);
        // No refresh token was issued, and none is left over.
        assert!(saved["env"].get("ATLASSIAN_OAUTH_REFRESH_TOKEN").is_none());
    }

    #[test]
    fn a_login_to_a_profile_touches_only_that_profile() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_API_TOKEN": "base"}, "profiles": {"work": {"env": {}}}}"#,
        )
        .unwrap();
        save(
            &path,
            Some("work"),
            &tokens("a", Some("r")),
            &ClientApp::from_env(&app_env()),
        );
        let saved = json(&path);
        assert_eq!(saved["env"]["ATLASSIAN_API_TOKEN"], "base");
        assert_eq!(
            saved["profiles"]["work"]["env"]["ATLASSIAN_OAUTH_ACCESS_TOKEN"],
            "a"
        );
        assert_eq!(
            read_tokens(&path, Some("work"))
                .unwrap()
                .unwrap()
                .access_token
                .expose_secret(),
            "a"
        );
        assert!(read_tokens(&path, None).unwrap().is_none());
        assert!(read_tokens(&path, Some("absent")).unwrap().is_none());
    }

    #[test]
    fn the_app_is_saved_in_the_form_it_was_given_and_replaces_the_old_form() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save(
            &path,
            None,
            &tokens("a", Some("r")),
            &ClientApp::from_env(&app_env()),
        );
        let by_helper = MapEnv::new()
            .with("JIRAIYA_OAUTH_CLIENT_ID", "id-2")
            .with("JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND", "op read item");
        save(
            &path,
            None,
            &tokens("a", Some("r")),
            &ClientApp::from_env(&by_helper),
        );
        let env = &json(&path)["env"];
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], "id-2");
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_SECRET_COMMAND"], "op read item");
        assert!(
            env.get("JIRAIYA_OAUTH_CLIENT_SECRET").is_none(),
            "no conflicting spelling"
        );
    }

    #[test]
    fn rotated_tokens_replace_the_tokens_and_nothing_else() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        save(
            &path,
            None,
            &tokens("a", Some("r")),
            &ClientApp::from_env(&app_env()),
        );
        write_tokens(&path, None, &tokens("a2", Some("r2"))).unwrap();
        let env = json(&path)["env"].clone();
        assert_eq!(env["ATLASSIAN_OAUTH_ACCESS_TOKEN"], "a2");
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r2");
        assert_eq!(env["ATLASSIAN_OAUTH_CLOUD_ID"], "cloud-1");
        assert_eq!(env["ATLASSIAN_INSTANCE_URL"], SITE);
        // Without scopes in the answer, the recorded ones stay.
        let mut bare = tokens("a3", None);
        bare.scopes.clear();
        write_tokens(&path, None, &bare).unwrap();
        let env = &json(&path)["env"];
        assert_eq!(
            env["ATLASSIAN_OAUTH_SCOPES"],
            "read:jira-work offline_access"
        );
        assert_eq!(env["ATLASSIAN_OAUTH_REFRESH_TOKEN"], "r2");
    }

    #[test]
    fn tokens_fetched_by_a_command_are_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND": "op read x"}}"#,
        )
        .unwrap();
        let error = write_tokens(&path, None, &tokens("a", Some("r")))
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("ATLASSIAN_OAUTH_ACCESS_TOKEN_COMMAND"),
            "{error}"
        );
        assert!(!std::fs::read_to_string(&path).unwrap().contains("\"a\""));
    }

    #[test]
    fn nothing_saved_reads_as_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(read_tokens(&path, None).unwrap().is_none());
        std::fs::write(&path, r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": ""}}"#).unwrap();
        assert!(read_tokens(&path, None).unwrap().is_none());
        std::fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "a", "ATLASSIAN_OAUTH_EXPIRES_AT": "soon"}}"#,
        )
        .unwrap();
        let read = read_tokens(&path, None).unwrap().unwrap();
        assert_eq!((read.refresh_token, read.expires_at), (None, None));
    }

    #[test]
    fn a_logout_removes_the_login_and_keeps_the_app() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        assert!(!remove_login(&path, None).unwrap());
        save(
            &path,
            None,
            &tokens("a", Some("r")),
            &ClientApp::from_env(&app_env()),
        );
        assert!(remove_login(&path, None).unwrap());
        let env = &json(&path)["env"];
        for gone in OAUTH_KEYS.iter().chain(&["ATLASSIAN_INSTANCE_URL"]) {
            assert!(env.get(gone).is_none(), "{gone}");
        }
        assert_eq!(env["JIRAIYA_OAUTH_CLIENT_ID"], CLIENT_ID);
        assert!(!remove_login(&path, None).unwrap());
    }

    #[test]
    fn a_logout_of_nothing_leaves_the_instance_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        std::fs::write(
            &path,
            format!(r#"{{"env": {{"ATLASSIAN_INSTANCE_URL": "{SITE}"}}}}"#),
        )
        .unwrap();
        assert!(!remove_login(&path, None).unwrap());
        assert_eq!(json(&path)["env"]["ATLASSIAN_INSTANCE_URL"], SITE);
    }

    #[test]
    fn oauth_variables_of_a_map_are_found_in_any_form() {
        let settings: Settings = serde_json::from_str(
            r#"{"env": {"ATLASSIAN_OAUTH_REFRESH_TOKEN_FILE": "/x"},
                "profiles": {"a": {"env": {"ATLASSIAN_OAUTH_ACCESS_TOKEN": "t"}}, "b": {"env": {}}}}"#,
        )
        .unwrap();
        assert!(map_has_oauth(&settings, None));
        assert!(map_has_oauth(&settings, Some("a")));
        assert!(!map_has_oauth(&settings, Some("b")));
        assert!(!map_has_oauth(&settings, Some("absent")));
        assert_eq!(secret_spellings().len(), 8);
    }

    #[tokio::test]
    async fn the_lock_makes_a_second_writer_wait() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub").join("settings.json");
        let first = lock(&path).await.unwrap();
        assert!(dir.path().join("sub").join("settings.json.lock").exists());
        let waiting = tokio::spawn({
            let path = path.clone();
            async move { lock(&path).await.map(|_| ()) }
        });
        tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        assert!(
            !waiting.is_finished(),
            "the second lock is held until the first is dropped"
        );
        drop(first);
        waiting.await.unwrap().unwrap();
    }

    #[test]
    fn the_lock_file_sits_beside_the_settings() {
        assert_eq!(
            lock_path(Path::new("/home/u/.jiraiya/settings.json")),
            Path::new("/home/u/.jiraiya/settings.json.lock")
        );
        assert_eq!(lock_path(Path::new("/")), Path::new("/settings.json.lock"));
    }

    #[tokio::test]
    async fn a_lock_that_cannot_be_taken_says_where() {
        let dir = tempfile::tempdir().unwrap();
        // The lock file's name is taken by a directory.
        std::fs::create_dir(dir.path().join("settings.json.lock")).unwrap();
        let error = lock(&dir.path().join("settings.json")).await.unwrap_err();
        assert!(
            error.to_string().contains("settings.json.lock"),
            "{error:#}"
        );
        // And its directory is a file.
        let file = dir.path().join("a-file");
        std::fs::write(&file, "x").unwrap();
        assert!(lock(&file.join("settings.json")).await.is_err());
    }
}
