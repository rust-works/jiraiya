//! The local store of a page's comments and versions
//! ([ADR-0014](../../docs/adrs/adr-0014.md)).
//!
//! Every fact is its own file, named by the SHA-256 of its bytes and never
//! changed, so two copies of a store merge by taking the files of both. What
//! is current is worked out on reading ([`PageState`]).
//!
//! ```text
//! <root>/<site>/<page ID>/facts/<sha256>.json   comments, versions, what was seen
//! <root>/<site>/<page ID>/texts/<sha256>.json   page bodies, never shared
//! <root>/<site>/<page ID>.lock
//! ```
//!
//! The page ID comes from the server and the site from settings, so neither is
//! used in a path unchecked ([`Store::page`]); nothing else in a fact is ever
//! part of a path.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::atlassian::confluence_types::{CommentKind, ConfluenceContentType};
use crate::atlassian::confluence_write::site_of;
use crate::atlassian::warnings;
use crate::utils::env::{non_empty_var, EnvSource, SystemEnv};
use crate::utils::fs::{ensure_dir_0700, lock_exclusive, write_atomic_0600, FileLock};

/// The variable that moves the store, from the per-user data folder.
pub const STORE_DIR_VAR: &str = "JIRAIYA_STORE_DIR";

/// The format every fact file names. A reader skips any other.
const FORMAT: u32 = 1;

/// The largest file read as a fact.
const MAX_FACT_BYTES: u64 = 32 * 1024 * 1024;

/// How long a sync waits for another sync of the same page.
const LOCK_WAIT: Duration = Duration::from_secs(120);

/// The longest site folder name.
const MAX_SITE_NAME: usize = 80;

/// One thing learned about a page.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Fact {
    /// What the store holds pages of.
    Page {
        /// A page's or a blog post's.
        content_type: ConfluenceContentType,
    },
    /// A version of the page.
    PageVersion {
        /// Version number.
        number: u32,
        /// When it was made; empty if Confluence did not say.
        created_at: String,
        /// Who made it; empty if Confluence did not say.
        author_id: String,
        /// The edit message.
        message: String,
        /// Whether the edit was minor.
        minor_edit: bool,
    },
    /// A comment or reply, as it was made.
    Comment(CommentFact),
    /// A version of a comment's text.
    CommentVersion {
        /// The comment.
        comment_id: String,
        /// Version number, from 1.
        number: u32,
        /// Who wrote this version.
        author_id: String,
        /// When this version was made.
        created_at: String,
        /// The body as ADF.
        body_adf: Option<Value>,
    },
    /// The resolution status a comment was seen with.
    Resolution {
        /// The comment.
        comment_id: String,
        /// Confluence's status, such as `open` or `resolved`.
        status: String,
        /// Orders observations; see [`PageState::next_seq`].
        seq: u64,
        /// When it was seen.
        observed_at: String,
    },
    /// A comment seen to stop, or to start again, being listed.
    Listing {
        /// The comment.
        comment_id: String,
        /// `false` when it is no longer on Confluence: deleted, or hidden from
        /// the account.
        listed: bool,
        /// Orders observations; see [`PageState::next_seq`].
        seq: u64,
        /// When it was seen.
        observed_at: String,
    },
    /// The body of a version of the page. Kept under `texts/`.
    PageText {
        /// Version number.
        version: u32,
        /// Whether a newer version had replaced this one when it was read.
        /// Only then can no more comment markers be added to it.
        is_final: bool,
        /// The body as ADF.
        adf: Value,
    },
}

/// A comment or reply, as it was made.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommentFact {
    /// Comment ID.
    pub comment_id: String,
    /// Footer or inline.
    pub comment_kind: CommentKind,
    /// The comment it replies to.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Who made it.
    pub author_id: String,
    /// When it was made.
    pub created_at: String,
    /// The newest version of the page that existed when it was made.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_version: Option<u32>,
    /// Where an inline comment was put.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anchor: Option<Anchor>,
}

/// Where an inline comment was put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// The `annotation` mark that bears it.
    pub marker_ref: String,
    /// The highlighted text.
    pub quote: String,
    /// The text before it; empty when the version read did not bear the mark.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub before: String,
    /// The text after it; empty when the version read did not bear the mark.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub after: String,
}

/// A fact as written.
#[derive(Serialize)]
struct Envelope<'a> {
    format: u32,
    #[serde(flatten)]
    fact: &'a Fact,
}

/// `value` with the keys of every object sorted, so a fact has one spelling
/// whatever order Confluence sent it in.
fn canonical(value: Value) -> Value {
    match value {
        Value::Array(items) => Value::Array(items.into_iter().map(canonical).collect()),
        Value::Object(map) => {
            let sorted: BTreeMap<String, Value> =
                map.into_iter().map(|(k, v)| (k, canonical(v))).collect();
            Value::Object(sorted.into_iter().collect())
        }
        other => other,
    }
}

/// The bytes of `fact`'s file: one line of JSON with no newline, so that no
/// line-ending conversion can change it.
fn encode(fact: &Fact) -> Result<Vec<u8>> {
    let value = serde_json::to_value(Envelope {
        format: FORMAT,
        fact,
    })
    .context("failed to encode a fact")?;
    serde_json::to_vec(&canonical(value)).context("failed to encode a fact")
}

/// The SHA-256 of `bytes` in hex.
fn digest(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    Sha256::digest(bytes)
        .iter()
        .fold(String::new(), |mut out, byte| {
            // Writing to a `String` cannot fail.
            let _ = write!(out, "{byte:02x}");
            out
        })
}

/// The folder name of the site at `instance_url`.
///
/// A plain host name is used as it is. Anything else has the characters a
/// folder name should not hold replaced, and is told apart by a digest of the
/// whole.
fn site_folder(instance_url: &str) -> Result<String> {
    let site = site_of(instance_url);
    if site.is_empty() {
        bail!("cannot tell which site {instance_url:?} names");
    }
    let mut name: String = site
        .chars()
        .take(MAX_SITE_NAME)
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '.' | '-' => c,
            _ => '_',
        })
        .collect();
    if name != site || name.starts_with('.') || name.ends_with('.') {
        if name.starts_with('.') {
            name.replace_range(..1, "_");
        }
        name = format!("{name}~{}", &digest(site.as_bytes())[..8]);
    }
    Ok(name)
}

/// The folder a store is kept in.
#[derive(Debug, Clone)]
pub struct Store {
    root: PathBuf,
}

impl Store {
    /// The private store: [`STORE_DIR_VAR`], else `jiraiya/confluence` in the
    /// per-user data folder.
    pub fn private() -> Result<Self> {
        Self::private_with(&SystemEnv, dirs::data_dir())
    }

    /// [`Self::private`] with the environment and data folder given.
    fn private_with(env: &impl EnvSource, data_dir: Option<PathBuf>) -> Result<Self> {
        if let Some(dir) = non_empty_var(env, STORE_DIR_VAR) {
            let dir = PathBuf::from(dir);
            // A relative one could put a private store inside a repository.
            if !dir.is_absolute() {
                bail!(
                    "{STORE_DIR_VAR} must be an absolute path, not {}",
                    dir.display()
                );
            }
            return Ok(Self::at(dir));
        }
        let data_dir =
            data_dir.context("cannot determine the data folder; set JIRAIYA_STORE_DIR")?;
        // A test that does not redirect `HOME` must not reach the real store.
        #[cfg(test)]
        let data_dir = crate::test_support::sandboxed_home(data_dir);
        Ok(Self::at(data_dir.join("jiraiya").join("confluence")))
    }

    /// The store in `root`.
    #[must_use]
    pub fn at(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// The part of the store for page or blog post `page_id` of the site at
    /// `instance_url`. Nothing is created.
    pub fn page(&self, instance_url: &str, page_id: &str) -> Result<PageStore> {
        check_page_id(page_id)?;
        let site = self.root.join(site_folder(instance_url)?);
        Ok(PageStore {
            dir: site.join(page_id),
            lock: site.join(format!("{page_id}.lock")),
        })
    }
}

/// Refuses a page ID that is not a number, as Confluence's are: it is part of
/// a path.
pub(crate) fn check_page_id(page_id: &str) -> Result<()> {
    if page_id.is_empty() || page_id.len() > 32 || !page_id.bytes().all(|b| b.is_ascii_digit()) {
        bail!("invalid page ID {page_id:?}: a Confluence page ID is a number");
    }
    Ok(())
}

/// One page's part of a store.
#[derive(Debug, Clone)]
pub struct PageStore {
    dir: PathBuf,
    lock: PathBuf,
}

impl PageStore {
    /// The folder holding the page's facts.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Waits for any other sync of the page, and holds the others off until
    /// the lock is dropped. Blocks the thread.
    pub fn lock(&self) -> Result<FileLock> {
        lock_exclusive(&self.lock, LOCK_WAIT)
    }

    /// Writes `fact`, unless it is already there. Returns whether it was
    /// written.
    pub fn put(&self, fact: &Fact) -> Result<bool> {
        let folder = match fact {
            Fact::PageText { .. } => "texts",
            _ => "facts",
        };
        let bytes = encode(fact)?;
        let folder = self.dir.join(folder);
        let path = folder.join(format!("{}.json", digest(&bytes)));
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if !meta.is_file() => {
                bail!("{} is not a regular file", path.display())
            }
            // A file that does not hold what its name says is written again.
            Ok(_) if std::fs::read(&path).is_ok_and(|held| held == bytes) => return Ok(false),
            _ => {}
        }
        ensure_dir_0700(&self.dir)?;
        ensure_dir_0700(&folder)?;
        write_atomic_0600(&path, &bytes)?;
        Ok(true)
    }

    /// Everything the store holds on the page.
    pub fn read(&self) -> Result<PageState> {
        let mut state = PageState::default();
        let mut skipped = 0usize;
        for folder in ["facts", "texts"] {
            for (name, bytes) in read_folder(&self.dir.join(folder), &mut skipped)? {
                match decode(&bytes) {
                    Some(fact) => state.add(&name, fact),
                    None => skipped += 1,
                }
            }
        }
        if skipped > 0 {
            warnings::report(format!(
                "{skipped} file(s) in {} could not be used: damaged, or written by a newer jiraiya",
                self.dir.display()
            ));
        }
        Ok(state)
    }
}

/// The name (without `.json`) and bytes of each sound fact file in `folder`,
/// in name order. A missing folder has none. Links, oversize files and files
/// that do not hold what their name says are counted in `skipped`; other names
/// are ignored.
fn read_folder(folder: &Path, skipped: &mut usize) -> Result<Vec<(String, Vec<u8>)>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => {
            return Err(err).with_context(|| format!("failed to read {}", folder.display()))
        }
    };
    let mut found = Vec::new();
    for entry in entries {
        let entry = entry.with_context(|| format!("failed to read {}", folder.display()))?;
        let file_name = entry.file_name();
        let Some(name) = file_name
            .to_str()
            .and_then(|name| name.strip_suffix(".json"))
            .filter(|name| name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()))
        else {
            continue;
        };
        // Of the entry itself, so a link is not followed.
        let sound = entry
            .metadata()
            .is_ok_and(|meta| meta.is_file() && meta.len() <= MAX_FACT_BYTES);
        let bytes = sound
            .then(|| std::fs::read(entry.path()).ok())
            .flatten()
            .filter(|bytes| digest(bytes) == name);
        match bytes {
            Some(bytes) => found.push((name.to_string(), bytes)),
            None => *skipped += 1,
        }
    }
    found.sort();
    Ok(found)
}

/// The fact in `bytes`; `None` if it is of another format or kind.
fn decode(bytes: &[u8]) -> Option<Fact> {
    let value: Value = serde_json::from_slice(bytes).ok()?;
    if value.get("format")?.as_u64()? != u64::from(FORMAT) {
        return None;
    }
    serde_json::from_value(value).ok()
}

/// What an observation is ordered by: its sequence number, then when it was
/// made, then its file's name, so every copy of a store agrees.
type Order = (u64, String, String);

/// A version of a comment's text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentText {
    /// Who wrote it.
    pub author_id: String,
    /// When.
    pub created_at: String,
    /// The body as ADF.
    pub body_adf: Option<Value>,
}

/// What the store holds on one comment.
#[derive(Debug, Clone, Default)]
pub struct CommentState {
    /// The comment as made. When copies of a store disagree, the one naming a
    /// parent wins, then the earliest: a reply left behind by a deleted thread
    /// is listed as a new comment, dated at the deletion.
    pub fact: Option<CommentFact>,
    /// The versions of its text, by number.
    pub versions: BTreeMap<u32, CommentText>,
    resolution: Option<(Order, String)>,
    listing: Option<(Order, bool)>,
}

impl CommentState {
    /// The resolution status last seen.
    #[must_use]
    pub fn resolution(&self) -> Option<&str> {
        self.resolution.as_ref().map(|(_, status)| status.as_str())
    }

    /// Whether Confluence still listed the comment when last seen.
    #[must_use]
    pub fn listed(&self) -> bool {
        self.listing.as_ref().is_none_or(|(_, listed)| *listed)
    }
}

/// A page's facts, resolved into what is current.
#[derive(Debug, Clone, Default)]
pub struct PageState {
    /// Each comment and reply, by ID.
    pub comments: BTreeMap<String, CommentState>,
    /// The page versions recorded.
    pub page_versions: BTreeSet<u32>,
    /// The versions whose body is held.
    pub texts: BTreeSet<u32>,
    /// The body of each version that is held as replaced, which no longer
    /// changes.
    pub final_texts: BTreeMap<u32, Value>,
    max_seq: u64,
}

impl PageState {
    /// The sequence number of the next observation: one past every one the
    /// store holds, so that it follows them whatever the clocks say.
    #[must_use]
    pub fn next_seq(&self) -> u64 {
        self.max_seq.saturating_add(1)
    }

    fn add(&mut self, name: &str, fact: Fact) {
        match fact {
            Fact::Page { .. } => {}
            Fact::PageVersion { number, .. } => {
                self.page_versions.insert(number);
            }
            Fact::Comment(new) => {
                let held = self.comments.entry(new.comment_id.clone()).or_default();
                let rank = |f: &CommentFact| {
                    (
                        f.parent_id.is_none(),
                        f.created_at.parse::<jiff::Timestamp>().ok(),
                    )
                };
                if held.fact.as_ref().is_none_or(|old| rank(&new) < rank(old)) {
                    held.fact = Some(new);
                }
            }
            Fact::CommentVersion {
                comment_id,
                number,
                author_id,
                created_at,
                body_adf,
            } => {
                let versions = &mut self.comments.entry(comment_id).or_default().versions;
                if versions.get(&number).is_none_or(|v| v.body_adf.is_none()) {
                    versions.insert(
                        number,
                        CommentText {
                            author_id,
                            created_at,
                            body_adf,
                        },
                    );
                }
            }
            Fact::Resolution {
                comment_id,
                status,
                seq,
                observed_at,
            } => {
                self.max_seq = self.max_seq.max(seq);
                let held = &mut self.comments.entry(comment_id).or_default().resolution;
                let order = (seq, observed_at, name.to_string());
                if held.as_ref().is_none_or(|(old, _)| *old < order) {
                    *held = Some((order, status));
                }
            }
            Fact::Listing {
                comment_id,
                listed,
                seq,
                observed_at,
            } => {
                self.max_seq = self.max_seq.max(seq);
                let held = &mut self.comments.entry(comment_id).or_default().listing;
                let order = (seq, observed_at, name.to_string());
                if held.as_ref().is_none_or(|(old, _)| *old < order) {
                    *held = Some((order, listed));
                }
            }
            Fact::PageText {
                version,
                is_final,
                adf,
            } => {
                self.texts.insert(version);
                if is_final {
                    self.final_texts.insert(version, adf);
                }
            }
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;
    use serde_json::json;

    const SITE: &str = "https://org.atlassian.net";

    fn page() -> (tempfile::TempDir, PageStore) {
        let dir = tempfile::tempdir().unwrap();
        let page = Store::at(dir.path()).page(SITE, "123").unwrap();
        (dir, page)
    }

    fn comment(parent: Option<&str>, created: &str) -> Fact {
        Fact::Comment(CommentFact {
            comment_id: "7".into(),
            comment_kind: CommentKind::Inline,
            parent_id: parent.map(Into::into),
            author_id: "a".into(),
            created_at: created.into(),
            page_version: Some(1),
            anchor: None,
        })
    }

    fn resolution(status: &str, seq: u64, at: &str) -> Fact {
        Fact::Resolution {
            comment_id: "7".into(),
            status: status.into(),
            seq,
            observed_at: at.into(),
        }
    }

    fn files(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    #[test]
    fn a_fact_is_one_owner_only_file_named_by_its_content() {
        let (_dir, page) = page();
        let fact = resolution("open", 1, "2026-01-01T00:00:00Z");
        assert!(page.put(&fact).unwrap());
        assert!(!page.put(&fact).unwrap());
        let files = files(&page.dir().join("facts"));
        assert_eq!(files.len(), 1);
        let bytes = std::fs::read(&files[0]).unwrap();
        assert!(!bytes.contains(&b'\n'));
        assert_eq!(
            files[0].file_name().unwrap().to_str().unwrap(),
            format!("{}.json", digest(&bytes))
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&files[0]), 0o600);
            assert_eq!(mode(page.dir()), 0o700);
        }
    }

    #[test]
    fn a_body_has_one_spelling_whatever_order_its_keys_come_in() {
        let body = |text: &str| Fact::CommentVersion {
            comment_id: "7".into(),
            number: 1,
            author_id: "a".into(),
            created_at: "t".into(),
            body_adf: Some(serde_json::from_str(text).unwrap()),
        };
        assert_eq!(
            encode(&body(r#"{"type":"doc","version":1}"#)).unwrap(),
            encode(&body(r#"{"version":1,"type":"doc"}"#)).unwrap()
        );
    }

    #[test]
    fn the_latest_observation_wins_by_sequence_then_time() {
        let (_dir, page) = page();
        for fact in [
            resolution("open", 1, "2026-01-03T00:00:00Z"),
            resolution("reopened", 3, "2026-01-01T00:00:00Z"),
            resolution("resolved", 2, "2026-01-02T00:00:00Z"),
        ] {
            page.put(&fact).unwrap();
        }
        let state = page.read().unwrap();
        assert_eq!(state.comments["7"].resolution(), Some("reopened"));
        assert_eq!(state.next_seq(), 4);
    }

    #[test]
    fn a_thread_survives_a_later_listing_that_shows_the_reply_alone() {
        let (_dir, page) = page();
        page.put(&comment(None, "2026-02-01T00:00:00Z")).unwrap();
        page.put(&comment(Some("1"), "2026-01-01T00:00:00Z"))
            .unwrap();
        let state = page.read().unwrap();
        let fact = state.comments["7"].fact.as_ref().unwrap();
        assert_eq!(fact.parent_id.as_deref(), Some("1"));
    }

    #[test]
    fn damaged_linked_and_unknown_files_are_not_used() {
        let (dir, page) = page();
        page.put(&resolution("open", 1, "t")).unwrap();
        let facts = page.dir().join("facts");
        let write = |bytes: &[u8]| {
            std::fs::write(facts.join(format!("{}.json", digest(bytes))), bytes).unwrap();
        };
        write(br#"{"format":2,"kind":"resolution"}"#);
        write(br#"{"format":1,"kind":"from_the_future"}"#);
        std::fs::write(facts.join(format!("{}.json", "0".repeat(64))), b"{}").unwrap();
        std::fs::write(facts.join(".tmp123"), b"half").unwrap();
        #[cfg(unix)]
        {
            let bytes = encode(&resolution("resolved", 9, "t")).unwrap();
            let outside = dir.path().join("outside");
            std::fs::write(&outside, &bytes).unwrap();
            let link = facts.join(format!("{}.json", digest(&bytes)));
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(page.put(&resolution("resolved", 9, "t")).is_err());
        }
        let _ = dir;
        let state = page.read().unwrap();
        assert_eq!(state.comments["7"].resolution(), Some("open"));
    }

    #[test]
    fn a_damaged_file_is_written_again() {
        let (_dir, page) = page();
        let fact = resolution("open", 1, "t");
        page.put(&fact).unwrap();
        let path = files(&page.dir().join("facts")).remove(0);
        std::fs::write(&path, b"torn").unwrap();
        assert!(page.put(&fact).unwrap());
        assert_eq!(
            page.read().unwrap().comments["7"].resolution(),
            Some("open")
        );
    }

    #[test]
    fn a_page_id_that_is_not_a_number_is_refused() {
        let store = Store::at("/nowhere");
        for id in ["", "..", "1/2", "../1", "12a", &"1".repeat(33)] {
            assert!(store.page(SITE, id).is_err(), "{id:?}");
        }
    }

    #[test]
    fn sites_have_separate_folders_that_stay_inside_the_store() {
        assert_eq!(
            site_folder("https://Org.atlassian.net/wiki/").unwrap(),
            "org.atlassian.net"
        );
        let other = site_folder("http://localhost:8080/confluence").unwrap();
        assert!(other.starts_with("localhost_8080_confluence~"), "{other}");
        assert_ne!(
            site_folder("http://a/b_c").unwrap(),
            site_folder("http://a/b/c").unwrap()
        );
        let dots = site_folder("https://..").unwrap();
        assert!(dots.starts_with('_'), "{dots}");
        assert!(site_folder("").is_err());
    }

    #[test]
    fn the_private_store_is_in_the_data_folder_unless_moved() {
        let env = MapEnv::new();
        let temp = std::env::temp_dir().join("data");
        let store = Store::private_with(&env, Some(temp.clone())).unwrap();
        assert_eq!(store.root, temp.join("jiraiya").join("confluence"));
        let moved = temp.join("elsewhere");
        let env = MapEnv::new().with(STORE_DIR_VAR, moved.to_str().unwrap());
        assert_eq!(Store::private_with(&env, None).unwrap().root, moved);
        let env = MapEnv::new().with(STORE_DIR_VAR, "relative");
        assert!(Store::private_with(&env, None).is_err());
        assert!(Store::private_with(&MapEnv::new(), None).is_err());
    }

    #[test]
    fn a_test_cannot_reach_the_real_data_folder() {
        // Absolute on each platform, and neither temporary nor the crate's.
        let real = PathBuf::from(if cfg!(windows) {
            r"C:\Users\someone\AppData\Roaming"
        } else {
            "/Users/someone/Library/Application Support"
        });
        let store = Store::private_with(&MapEnv::new(), Some(real.clone())).unwrap();
        assert!(!store.root.starts_with(real), "{}", store.root.display());
    }

    #[test]
    fn an_absent_page_reads_as_empty() {
        let (_dir, page) = page();
        let state = page.read().unwrap();
        assert!(state.comments.is_empty());
        assert_eq!(state.next_seq(), 1);
    }

    #[test]
    fn a_text_is_final_only_when_recorded_so() {
        let (_dir, page) = page();
        for (version, is_final) in [(1, false), (1, true), (2, false)] {
            page.put(&Fact::PageText {
                version,
                is_final,
                adf: json!({"type": "doc"}),
            })
            .unwrap();
        }
        let state = page.read().unwrap();
        assert_eq!(state.texts, BTreeSet::from([1, 2]));
        assert_eq!(state.final_texts.keys().copied().collect::<Vec<_>>(), [1]);
    }
}
