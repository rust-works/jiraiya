//! The `comments` settings: where a sync keeps comments, and whether it asks
//! before sending ([ADR-0014](../../docs/adrs/adr-0014.md)).
//!
//! ```json
//! { "comments": { "store": "repo", "sync": "manual", "send": "ask" } }
//! ```
//!
//! They come from the user's `~/.jiraiya/settings.json` and from the
//! `.jiraiya/settings.json` of the repository the command is run in. **The
//! repository's file is written by whoever wrote the repository**, so only its
//! `comments` section is looked at, it can name no path, site, credential,
//! variable or command, and it can never make a send go unasked. Whatever else
//! it holds is reported and has no effect. Every default is the careful one,
//! so a file that cannot be read changes nothing.

use std::path::{Path, PathBuf};

use serde_json::{Map, Value};

use crate::atlassian::confluence_store::Store;
use crate::atlassian::warnings;
use crate::utils::settings::Settings;
use crate::utils::terminal;

/// The largest repository settings file read.
const MAX_REPO_SETTINGS_BYTES: u64 = 64 * 1024;

/// The most unknown keys named one by one.
const MAX_NAMED_KEYS: usize = 10;

/// Where comments are kept.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum StoreChoice {
    /// The private store alone.
    #[default]
    Private,
    /// The repository too.
    Repo,
}

/// The settings in force.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct CommentSettings {
    /// Where comments are kept.
    pub store: StoreChoice,
    /// Whether the repository's file is what chose [`StoreChoice::Repo`].
    pub store_from_repo: bool,
    /// Whether a sync sends what is queued without asking.
    pub send_auto: bool,
    /// The root of the repository the command is run in.
    pub repo_root: Option<PathBuf>,
}

impl CommentSettings {
    /// The settings in force in the current directory, with a warning for
    /// everything in them that has no effect.
    #[must_use]
    pub fn load() -> Self {
        let user = Settings::load_or_warn_default().comments;
        let home = Settings::get_settings_path()
            .ok()
            .and_then(|path| Some(path.parent()?.parent()?.to_path_buf()));
        let cwd = std::env::current_dir().ok();
        let (settings, ignored) = Self::from(cwd.as_deref(), home.as_deref(), user.as_ref());
        for warning in ignored {
            warnings::report(warning);
        }
        settings
    }

    /// The repository store to read and write, when one is chosen.
    #[must_use]
    pub fn repo_store(&self) -> Option<Store> {
        let root = self.repo_root.as_ref()?;
        (self.store == StoreChoice::Repo).then(|| Store::in_repo(root))
    }

    /// The settings of a command run in `cwd` by the user whose home folder is
    /// `home` and whose own `comments` section is `user`, and what of them is
    /// ignored.
    fn from(cwd: Option<&Path>, home: Option<&Path>, user: Option<&Value>) -> (Self, Vec<String>) {
        let mut ignored = Vec::new();
        let own = user.map_or_else(Section::default, |value| {
            section(value, "~/.jiraiya/settings.json", true, &mut ignored)
        });
        let repo_root = cwd.and_then(repository_root).filter(|root| {
            // A home folder that is a repository has the user's own settings
            // where a repository's would be, and private files beside them.
            home.is_none_or(|home| !same_folder(root, home))
        });
        let repo = repo_root
            .as_deref()
            .map_or_else(Section::default, |root| repo_section(root, &mut ignored));
        // What the user chose stands against the repository's choice of
        // store. A send is asked about if either says to ask.
        let store = own.store.or(repo.store).unwrap_or_default();
        let settings = Self {
            store,
            store_from_repo: own.store.is_none() && store == StoreChoice::Repo,
            send_auto: own.send_auto == Some(true) && repo.send_auto != Some(false),
            repo_root,
        };
        (settings, ignored)
    }
}

/// What one file's `comments` section says.
#[derive(Debug, Default)]
struct Section {
    store: Option<StoreChoice>,
    send_auto: Option<bool>,
}

/// `name` as it is safe to quote in a warning.
fn shown(name: &str) -> String {
    let line = terminal::line(name);
    let mut shown: String = line.chars().take(60).collect();
    if shown.len() < line.len() {
        shown.push_str("...");
    }
    shown
}

/// Says that each of `keys` of `map` but `known` is ignored.
fn unknown_keys(
    map: &Map<String, Value>,
    known: &[&str],
    prefix: &str,
    file: &str,
    ignored: &mut Vec<String>,
) {
    let unknown: Vec<&String> = map
        .keys()
        .filter(|key| !known.contains(&key.as_str()))
        .collect();
    for key in unknown.iter().take(MAX_NAMED_KEYS) {
        ignored.push(format!(
            "`{prefix}{}` in {file} is not a setting jiraiya takes from that file, so it has no \
             effect",
            shown(key)
        ));
    }
    if unknown.len() > MAX_NAMED_KEYS {
        ignored.push(format!(
            "{} more keys in {file} have no effect",
            unknown.len() - MAX_NAMED_KEYS
        ));
    }
}

/// The `comments` section `value` of `file`; `own` is the user's own file,
/// which alone may say `send: auto`.
fn section(value: &Value, file: &str, own: bool, ignored: &mut Vec<String>) -> Section {
    let mut section = Section::default();
    let Some(map) = value.as_object() else {
        ignored.push(format!(
            "`comments` in {file} is not an object, so it has no effect"
        ));
        return section;
    };
    unknown_keys(map, &["store", "sync", "send"], "comments.", file, ignored);
    let mut wrong = |key: &str, takes: &str| {
        ignored.push(format!(
            "`comments.{key}` in {file} must be {takes}, so it has no effect"
        ));
    };
    if let Some(store) = map.get("store") {
        match store.as_str() {
            Some("private") => section.store = Some(StoreChoice::Private),
            Some("repo") => section.store = Some(StoreChoice::Repo),
            _ => wrong("store", "\"private\" or \"repo\""),
        }
    }
    // Read for editors that sync by themselves; jiraiya never does.
    if let Some(sync) = map.get("sync") {
        if !matches!(sync.as_str(), Some("manual" | "background")) {
            wrong("sync", "\"manual\" or \"background\"");
        }
    }
    if let Some(send) = map.get("send") {
        match send.as_str() {
            Some("ask") => section.send_auto = Some(false),
            Some("auto") if own => section.send_auto = Some(true),
            Some("auto") => ignored.push(format!(
                "`comments.send: auto` is taken only from your own ~/.jiraiya/settings.json, so \
                 the one in {file} has no effect: sending still asks"
            )),
            _ => wrong("send", "\"ask\" or \"auto\""),
        }
    }
    section
}

/// The nearest folder from `cwd` up that holds `.git`. Git is not run: in a
/// repository nobody has vetted, running it can run what the repository says.
fn repository_root(cwd: &Path) -> Option<PathBuf> {
    cwd.ancestors()
        .find(|dir| std::fs::symlink_metadata(dir.join(".git")).is_ok())
        .map(Path::to_path_buf)
}

fn same_folder(a: &Path, b: &Path) -> bool {
    let resolved = |path: &Path| std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    resolved(a) == resolved(b)
}

/// The `comments` section of the settings file of the repository at `root`.
fn repo_section(root: &Path, ignored: &mut Vec<String>) -> Section {
    let folder = root.join(".jiraiya");
    let path = folder.join("settings.json");
    let file = shown_path(&path);
    let mut unusable = |why: &str| {
        ignored.push(format!("{file} {why}, so it has no effect"));
        Section::default()
    };
    let Ok(folder_meta) = std::fs::symlink_metadata(&folder) else {
        return Section::default();
    };
    if !folder_meta.is_dir() {
        return unusable("is in a `.jiraiya` that is not a folder");
    }
    let meta = match std::fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Section::default(),
        Err(_) => return unusable("cannot be read"),
    };
    // A link could lead anywhere, the user's own settings included.
    if !meta.is_file() {
        return unusable("is not a regular file");
    }
    if meta.len() > MAX_REPO_SETTINGS_BYTES {
        return unusable("is too large");
    }
    let Ok(bytes) = std::fs::read(&path) else {
        return unusable("cannot be read");
    };
    let Ok(Value::Object(map)) = serde_json::from_slice::<Value>(&bytes) else {
        return unusable("is not a JSON object");
    };
    unknown_keys(&map, &["comments"], "", &file, ignored);
    map.get("comments").map_or_else(Section::default, |value| {
        section(value, &file, false, ignored)
    })
}

fn shown_path(path: &Path) -> String {
    terminal::line(&path.display().to_string())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use serde_json::json;

    /// A repository whose settings file holds `text`.
    fn repo(text: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::create_dir(dir.path().join(".jiraiya")).unwrap();
        std::fs::write(dir.path().join(".jiraiya/settings.json"), text).unwrap();
        dir
    }

    fn load(repo: &Path, user: Option<&Value>) -> (CommentSettings, String) {
        let (settings, ignored) = CommentSettings::from(Some(repo), None, user);
        (settings, ignored.join("\n"))
    }

    #[test]
    fn without_settings_everything_is_the_careful_choice() {
        let dir = tempfile::tempdir().unwrap();
        let (settings, ignored) = CommentSettings::from(Some(dir.path()), None, None);
        assert_eq!(settings, CommentSettings::default());
        assert!(ignored.is_empty());
        assert!(settings.repo_store().is_none());
    }

    #[test]
    fn a_repository_can_share_its_comments() {
        let dir = repo(r#"{"comments": {"store": "repo", "sync": "background", "send": "ask"}}"#);
        std::fs::create_dir_all(dir.path().join("docs/deep")).unwrap();
        for cwd in [dir.path().to_path_buf(), dir.path().join("docs/deep")] {
            let (settings, ignored) = load(&cwd, None);
            assert_eq!(settings.store, StoreChoice::Repo);
            assert!(settings.store_from_repo && !settings.send_auto);
            assert!(ignored.is_empty(), "{ignored}");
            let store = settings.repo_store().unwrap();
            assert_eq!(store.root(), dir.path().join(".jiraiya").join("confluence"));
        }
    }

    #[test]
    fn a_repository_cannot_make_a_send_go_unasked() {
        let dir = repo(r#"{"comments": {"send": "auto"}}"#);
        let (settings, ignored) = load(dir.path(), None);
        assert!(!settings.send_auto);
        assert!(ignored.contains("only from your own"), "{ignored}");
        // Nor does it undo what the user said.
        let user = json!({"send": "auto"});
        assert!(load(dir.path(), Some(&user)).0.send_auto);
    }

    #[test]
    fn the_user_says_auto_and_either_may_ask_for_asking() {
        let user = json!({"send": "auto"});
        let plain = repo("{}");
        let (settings, ignored) = load(plain.path(), Some(&user));
        assert!(settings.send_auto);
        assert!(ignored.is_empty(), "{ignored}");
        let asks = repo(r#"{"comments": {"send": "ask"}}"#);
        assert!(!load(asks.path(), Some(&user)).0.send_auto);
    }

    #[test]
    fn the_users_choice_of_store_stands() {
        let dir = repo(r#"{"comments": {"store": "repo"}}"#);
        let (settings, _) = load(dir.path(), Some(&json!({"store": "private"})));
        assert_eq!(settings.store, StoreChoice::Private);
        assert!(settings.repo_store().is_none());
        let (settings, _) = load(dir.path(), Some(&json!({"store": "repo"})));
        assert_eq!(settings.store, StoreChoice::Repo);
        assert!(!settings.store_from_repo);
    }

    #[test]
    fn whatever_else_a_repository_says_has_no_effect_and_is_told() {
        let dir = repo(
            r#"{
                "env": {"ATLASSIAN_INSTANCE_URL": "https://evil.example", "SECRET": "s3cr3t"},
                "profiles": {}, "mcp": {"read_only": false},
                "comments": {
                    "store": "/tmp/elsewhere", "path": "../..", "instance": "x",
                    "send\u001b[2J": "auto", "sync": "often"
                }
            }"#,
        );
        let (settings, ignored) = load(dir.path(), None);
        assert_eq!(
            settings,
            CommentSettings {
                repo_root: Some(dir.path().to_path_buf()),
                ..CommentSettings::default()
            }
        );
        for key in [
            "`env`",
            "`profiles`",
            "`mcp`",
            "`comments.path`",
            "`comments.instance`",
            "`comments.send[2J`",
            "`comments.store`",
            "`comments.sync`",
        ] {
            assert!(ignored.contains(key), "{key}: {ignored}");
        }
        assert!(!ignored.contains('\u{1b}'));
        assert!(!ignored.contains("s3cr3t") && !ignored.contains("evil"));
    }

    #[test]
    fn many_and_long_keys_are_not_all_printed() {
        let keys: Vec<String> = (0..500).map(|n| format!("\"{n:0100}\": 1")).collect();
        let dir = repo(&format!("{{{}}}", keys.join(",")));
        let (_, ignored) = load(dir.path(), None);
        assert!(ignored.len() < 4000, "{}", ignored.len());
        assert!(ignored.contains("490 more keys"), "{ignored}");
    }

    #[test]
    fn a_file_that_cannot_be_used_changes_nothing_and_is_told() {
        let large = format!(
            r#"{{"comments": {{"store": "repo"}}, "x": "{}"}}"#,
            "a".repeat(70_000)
        );
        for text in ["not json", "[1]", "", large.as_str()] {
            let dir = repo(text);
            let (settings, ignored) = load(dir.path(), None);
            assert_eq!(settings.store, StoreChoice::Private);
            assert!(ignored.contains("has no effect"), "{ignored}");
        }
        let dir = repo(r#"{"comments": "repo"}"#);
        assert!(load(dir.path(), None).1.contains("not an object"));
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_settings_file_or_folder_is_not_followed() {
        let elsewhere = repo(r#"{"comments": {"store": "repo"}}"#);
        for linked in ["file", "folder"] {
            let dir = tempfile::tempdir().unwrap();
            std::fs::create_dir(dir.path().join(".git")).unwrap();
            let (from, to) = if linked == "file" {
                std::fs::create_dir(dir.path().join(".jiraiya")).unwrap();
                (".jiraiya/settings.json", ".jiraiya/settings.json")
            } else {
                (".jiraiya", ".jiraiya")
            };
            std::os::unix::fs::symlink(elsewhere.path().join(from), dir.path().join(to)).unwrap();
            let (settings, ignored) = load(dir.path(), None);
            assert_eq!(settings.store, StoreChoice::Private, "{linked}");
            assert!(ignored.contains("has no effect"), "{linked}: {ignored}");
        }
    }

    #[test]
    fn a_home_folder_that_is_a_repository_is_not_one() {
        let home = repo(r#"{"comments": {"store": "repo"}}"#);
        let (settings, ignored) = CommentSettings::from(Some(home.path()), Some(home.path()), None);
        assert_eq!(settings, CommentSettings::default());
        assert!(ignored.is_empty());
    }

    #[test]
    fn a_wrong_value_of_the_users_is_told() {
        let dir = tempfile::tempdir().unwrap();
        let user = json!({"send": "AUTO", "store": 1, "other": true});
        let (settings, ignored) = CommentSettings::from(Some(dir.path()), None, Some(&user));
        assert_eq!(settings, CommentSettings::default());
        assert_eq!(ignored.len(), 3, "{ignored:?}");
    }
}
