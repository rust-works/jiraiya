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
//! The private store also holds the queue of changes not yet sent
//! (`confluence_queue`), which is no part of a page's facts.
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
        /// When it was seen.
        observed_at: String,
        /// The observations this one replaces, by file name without `.json`:
        /// those of the comment's status that its writer held and had not
        /// seen replaced.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        follows: Vec<String>,
    },
    /// A comment seen to stop, or to start again, being listed.
    Listing {
        /// The comment.
        comment_id: String,
        /// `false` when it is no longer on Confluence: deleted, or hidden from
        /// the account.
        listed: bool,
        /// When it was seen.
        observed_at: String,
        /// The listing observations this one replaces, as for
        /// [`Fact::Resolution`].
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        follows: Vec<String>,
        /// Whether jiraiya deleted it, when it is not listed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        deleted: bool,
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
    /// Confluence's `inlineOriginalSelection` when the comment was first
    /// stored, kept beside [`Anchor::quote`]. Confluence can rewrite it when
    /// the page is edited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_selection: Option<String>,
}

/// Where an inline comment was put.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Anchor {
    /// The `annotation` mark that bears it.
    pub marker_ref: String,
    /// The highlighted text.
    pub quote: String,
    /// The text before it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub before: String,
    /// The text after it.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub after: String,
    /// The page version whose text the quote and the words around it were
    /// taken from; `None` when no text read bore the mark, and the quote is
    /// the one Confluence stores on the comment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_version: Option<u32>,
}

impl CommentFact {
    /// How much the fact says about where the comment was put; the lower, the
    /// more: the text of the version it was made on, then of another, then
    /// Confluence's quote alone, then nothing.
    pub(crate) fn anchor_rank(&self) -> u8 {
        match &self.anchor {
            Some(Anchor {
                text_version: Some(version),
                ..
            }) if Some(*version) == self.page_version => 0,
            Some(Anchor {
                text_version: Some(_),
                ..
            }) => 1,
            Some(_) => 2,
            None => 3,
        }
    }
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

    /// The folder the store is in.
    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The account ID login `login` last synced the site at `instance_url`
    /// as; `None` when none did, or the record cannot be read.
    pub fn account(&self, instance_url: &str, login: &str) -> Option<String> {
        self.accounts(instance_url).ok()?.remove(login)
    }

    /// Records that login `login` syncs the site at `instance_url` as account
    /// `account_id`, so that a change queued offline can name its account.
    pub fn record_account(&self, instance_url: &str, login: &str, account_id: &str) -> Result<()> {
        let mut accounts = self.accounts(instance_url).unwrap_or_default();
        if accounts.get(login).is_some_and(|held| held == account_id) {
            return Ok(());
        }
        accounts.insert(login.to_string(), account_id.to_string());
        let site = self.root.join(site_folder(instance_url)?);
        refuse_link(&site)?;
        ensure_dir_0700(&self.root)?;
        ensure_dir_0700(&site)?;
        let bytes = serde_json::to_vec(&accounts).context("failed to encode the accounts")?;
        write_atomic_0600(&site.join("accounts.json"), &bytes)
    }

    fn accounts(&self, instance_url: &str) -> Result<BTreeMap<String, String>> {
        let site = self.root.join(site_folder(instance_url)?);
        refuse_link(&site)?;
        let path = site.join("accounts.json");
        if !std::fs::symlink_metadata(&path)?.is_file() {
            bail!("{} is not a regular file", path.display());
        }
        Ok(serde_json::from_slice(&std::fs::read(&path)?)?)
    }

    /// The part of the store for page or blog post `page_id` of the site at
    /// `instance_url`. Nothing is created.
    pub fn page(&self, instance_url: &str, page_id: &str) -> Result<PageStore> {
        check_page_id(page_id)?;
        let site = self.root.join(site_folder(instance_url)?);
        Ok(PageStore {
            dir: site.join(page_id),
            lock: site.join(format!("{page_id}.lock")),
            site,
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
    site: PathBuf,
    dir: PathBuf,
    lock: PathBuf,
}

impl PageStore {
    /// The page whose folder is `dir`, found by listing the site folder
    /// `site`.
    pub(crate) fn at_dir(site: &Path, dir: &Path) -> Self {
        let mut lock = dir.as_os_str().to_os_string();
        lock.push(".lock");
        Self {
            site: site.to_path_buf(),
            dir: dir.to_path_buf(),
            lock: lock.into(),
        }
    }

    /// The folder holding the page's facts.
    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Waits for any other sync of the page, and holds the others off until
    /// the lock is dropped. Blocks the thread.
    pub fn lock(&self) -> Result<FileLock> {
        self.lock_at(&self.lock)
    }

    /// Takes the lock `<page ID>.<name>` beside the page's folder.
    pub(crate) fn lock_named(&self, name: &str) -> Result<FileLock> {
        self.lock_at(&self.lock.with_extension(name))
    }

    fn lock_at(&self, lock: &Path) -> Result<FileLock> {
        refuse_link(&self.site)?;
        if std::fs::symlink_metadata(lock).is_ok_and(|meta| !meta.is_file()) {
            bail!("{} is not a regular file", lock.display());
        }
        lock_exclusive(lock, LOCK_WAIT)
    }

    /// Writes `fact`, unless it is already there. Returns whether it was
    /// written.
    pub fn put(&self, fact: &Fact) -> Result<bool> {
        let folder = match fact {
            Fact::PageText { .. } => "texts",
            _ => "facts",
        };
        let bytes = encode(fact)?;
        let folder = self.folder(folder)?;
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

    /// The folder `name` of the page, which need not exist yet. Neither it
    /// nor any folder above it, up to the store's own, may be a link: what is
    /// read and written stays inside the store.
    pub(crate) fn folder(&self, name: &str) -> Result<PathBuf> {
        let folder = self.dir.join(name);
        for path in [&self.site, &self.dir, &folder] {
            refuse_link(path)?;
        }
        Ok(folder)
    }

    /// Everything the store holds on the page.
    pub fn read(&self) -> Result<PageState> {
        let mut state = PageState::default();
        let mut skipped = 0usize;
        for folder in ["facts", "texts"] {
            for (name, bytes) in read_folder(&self.folder(folder)?, &mut skipped)? {
                match decode(&bytes) {
                    Some(fact) => state.add(&name, fact),
                    None => skipped += 1,
                }
            }
        }
        state.unreadable = skipped;
        if skipped > 0 {
            warnings::report(format!(
                "{skipped} file(s) in {} could not be used: damaged, or written by a newer jiraiya",
                self.dir.display()
            ));
        }
        Ok(state)
    }
}

/// Refuses `path` when something other than a folder is there, a link
/// included.
fn refuse_link(path: &Path) -> Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if !meta.is_dir() => bail!(
            "{} is not a folder; the store does not follow links",
            path.display()
        ),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err).with_context(|| format!("failed to read {}", path.display())),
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

/// `text` as a time, ordered so that one that cannot be read comes last.
fn latest_key(text: &str) -> Option<jiff::Timestamp> {
    text.parse().ok()
}

/// As [`latest_key`], for picking the earliest.
fn earliest_key(text: &str) -> (bool, Option<jiff::Timestamp>) {
    let time = latest_key(text);
    (time.is_none(), time)
}

/// Every observation of one thing about one comment.
#[derive(Debug, Clone)]
struct Observed<T> {
    /// By file name: when it was made, and what was seen.
    seen: BTreeMap<String, (Option<jiff::Timestamp>, T)>,
    /// The names that another observation replaces.
    replaced: BTreeSet<String>,
}

impl<T> Default for Observed<T> {
    fn default() -> Self {
        Self {
            seen: BTreeMap::new(),
            replaced: BTreeSet::new(),
        }
    }
}

impl<T> Observed<T> {
    fn add(&mut self, name: &str, observed_at: &str, follows: Vec<String>, value: T) {
        self.seen
            .insert(name.to_string(), (latest_key(observed_at), value));
        self.replaced.extend(follows);
    }

    /// Those no other replaces.
    fn unreplaced(&self) -> impl Iterator<Item = (&String, &(Option<jiff::Timestamp>, T))> {
        self.seen
            .iter()
            .filter(|(name, _)| !self.replaced.contains(*name))
    }

    /// Of those no other replaces, the latest; the file name settles a tie, so
    /// every copy of a store agrees.
    fn current(&self) -> Option<&T> {
        self.current_at().map(|(_, value)| value)
    }

    /// [`Self::current`] with when it was seen.
    fn current_at(&self) -> Option<(Option<jiff::Timestamp>, &T)> {
        self.unreplaced()
            .max_by(|(a, (at, _)), (b, (bt, _))| at.cmp(bt).then_with(|| a.cmp(b)))
            .map(|(_, (at, value))| (*at, value))
    }

    /// What a new observation replaces.
    fn heads(&self) -> Vec<String> {
        self.unreplaced().map(|(name, _)| name.clone()).collect()
    }
}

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

impl CommentText {
    /// Which of two facts of one version to keep: one with a body, then the
    /// earlier, since a reply left behind by a deleted thread is dated at the
    /// deletion.
    fn rank(&self) -> (bool, (bool, Option<jiff::Timestamp>)) {
        (self.body_adf.is_none(), earliest_key(&self.created_at))
    }
}

/// What the store holds on one comment.
#[derive(Debug, Clone, Default)]
pub struct CommentState {
    /// The comment as made. When copies of a store disagree, the one naming a
    /// parent wins, then the earliest (a reply left behind by a deleted thread
    /// is listed as a new comment, dated at the deletion), then the one saying
    /// most about where it was put.
    pub fact: Option<CommentFact>,
    /// The versions of its text, by number.
    pub versions: BTreeMap<u32, CommentText>,
    resolution: Observed<String>,
    listing: Observed<bool>,
    /// The listing observations that record a delete by jiraiya.
    deletions: BTreeSet<String>,
}

impl CommentState {
    /// The resolution status that is current.
    #[must_use]
    pub fn resolution(&self) -> Option<&str> {
        self.resolution.current().map(String::as_str)
    }

    /// Whether jiraiya deleted the comment, as far as is known.
    #[must_use]
    pub fn deleted_by_jiraiya(&self) -> bool {
        !self.listed()
            && self
                .listing
                .unreplaced()
                .any(|(name, _)| self.deletions.contains(name))
    }

    /// Whether Confluence still listed the comment, as far as is known.
    #[must_use]
    pub fn listed(&self) -> bool {
        self.listing.current().is_none_or(|listed| *listed)
    }

    /// When the comment was seen to be gone, as the current observation
    /// records it; `None` while it is listed.
    #[must_use]
    pub fn unlisted_since(&self) -> Option<jiff::Timestamp> {
        self.listing
            .current_at()
            .filter(|(_, listed)| !**listed)
            .and_then(|(at, _)| at)
    }

    /// The status observations a new one replaces.
    #[must_use]
    pub fn resolution_heads(&self) -> Vec<String> {
        self.resolution.heads()
    }

    /// The listing observations a new one replaces.
    #[must_use]
    pub fn listing_heads(&self) -> Vec<String> {
        self.listing.heads()
    }
}

/// A page's facts, resolved into what is current.
#[derive(Debug, Clone, Default)]
pub struct PageState {
    /// How many files could not be used: damaged, or of a format or kind this
    /// build does not know.
    pub unreadable: usize,
    /// Whether it is a page or a blog post; `None` when no fact says.
    pub content_type: Option<ConfluenceContentType>,
    /// Each comment and reply, by ID.
    pub comments: BTreeMap<String, CommentState>,
    /// The page versions recorded.
    pub page_versions: BTreeSet<u32>,
    /// The versions whose body is held.
    pub texts: BTreeSet<u32>,
    /// The body of each version that is held as replaced, which no longer
    /// changes.
    pub final_texts: BTreeMap<u32, Value>,
    /// The copies of each version's body read while it was current. They can
    /// differ in their comment markers.
    pub current_texts: BTreeMap<u32, Vec<Value>>,
}

impl PageState {
    /// Whether the store holds anything on the page.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.content_type.is_none()
            && self.comments.is_empty()
            && self.page_versions.is_empty()
            && self.texts.is_empty()
    }

    /// Every held copy of the body of `version`, the final ones first.
    pub fn texts_of(&self, version: u32) -> impl Iterator<Item = &Value> {
        self.final_texts
            .get(&version)
            .into_iter()
            .chain(self.current_texts.get(&version).into_iter().flatten())
    }

    fn add(&mut self, name: &str, fact: Fact) {
        match fact {
            Fact::Page { content_type } => self.content_type = Some(content_type),
            Fact::PageVersion { number, .. } => {
                self.page_versions.insert(number);
            }
            Fact::Comment(new) => {
                let held = self.comments.entry(new.comment_id.clone()).or_default();
                let rank = |f: &CommentFact| {
                    (
                        f.parent_id.is_none(),
                        earliest_key(&f.created_at),
                        f.anchor_rank(),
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
                let new = CommentText {
                    author_id,
                    created_at,
                    body_adf,
                };
                if versions
                    .get(&number)
                    .is_none_or(|old| new.rank() < old.rank())
                {
                    versions.insert(number, new);
                }
            }
            Fact::Resolution {
                comment_id,
                status,
                observed_at,
                follows,
            } => self.comments.entry(comment_id).or_default().resolution.add(
                name,
                &observed_at,
                follows,
                status,
            ),
            Fact::Listing {
                comment_id,
                listed,
                observed_at,
                follows,
                deleted,
            } => {
                let held = self.comments.entry(comment_id).or_default();
                if deleted {
                    held.deletions.insert(name.to_string());
                }
                held.listing.add(name, &observed_at, follows, listed);
            }
            Fact::PageText {
                version,
                is_final,
                adf,
            } => {
                self.texts.insert(version);
                if is_final {
                    self.final_texts.insert(version, adf);
                } else {
                    self.current_texts.entry(version).or_default().push(adf);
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
            original_selection: None,
        })
    }

    fn resolution(status: &str, at: &str) -> Fact {
        following(status, at, &[])
    }

    fn following(status: &str, at: &str, follows: &[&Fact]) -> Fact {
        Fact::Resolution {
            comment_id: "7".into(),
            status: status.into(),
            observed_at: at.into(),
            follows: follows
                .iter()
                .map(|fact| digest(&encode(fact).unwrap()))
                .collect(),
        }
    }

    fn status_of(facts: &[&Fact]) -> String {
        let (_dir, page) = page();
        for fact in facts {
            page.put(fact).unwrap();
        }
        page.read().unwrap().comments["7"]
            .resolution()
            .unwrap()
            .to_string()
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
        let fact = resolution("open", "2026-01-01T00:00:00Z");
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
    fn an_observation_replaces_those_it_follows_whatever_the_clocks_say() {
        let open = resolution("open", "2026-01-05T00:00:00Z");
        let resolved = following("resolved", "2026-01-01T00:00:00Z", &[&open]);
        assert_eq!(status_of(&[&open, &resolved]), "resolved");
    }

    #[test]
    fn of_two_merged_stores_the_later_concurrent_observation_wins() {
        let open = resolution("open", "2026-01-01T00:00:00Z");
        let monday = following("resolved", "2026-01-05T00:00:00Z", &[&open]);
        let friday = following("reopened", "2026-01-09T00:00:00Z", &[&open]);
        assert_eq!(status_of(&[&open, &monday, &friday]), "reopened");
        // The next change replaces both.
        let next = following("open", "2026-01-02T00:00:00Z", &[&monday, &friday]);
        assert_eq!(status_of(&[&open, &monday, &friday, &next]), "open");
    }

    #[test]
    fn times_are_compared_as_times_and_an_unreadable_one_is_oldest() {
        // As text, the whole second would sort after the fraction.
        let whole = resolution("resolved", "2026-01-01T00:00:00Z");
        let later = resolution("reopened", "2026-01-01T00:00:00.5Z");
        assert_eq!(status_of(&[&whole, &later]), "reopened");
        let unreadable = resolution("open", "not a time");
        assert_eq!(status_of(&[&whole, &unreadable]), "resolved");
    }

    #[test]
    fn the_original_date_beats_that_of_a_reply_left_behind_or_none() {
        let version = |at: &str| Fact::CommentVersion {
            comment_id: "7".into(),
            number: 1,
            author_id: "a".into(),
            created_at: at.into(),
            body_adf: Some(json!({"type": "doc"})),
        };
        let (_dir, page) = page();
        for at in ["2026-02-01T00:00:00Z", "", "2026-01-01T00:00:00Z"] {
            page.put(&version(at)).unwrap();
            page.put(&comment(Some("1"), at)).unwrap();
        }
        let held = &page.read().unwrap().comments["7"];
        assert_eq!(held.versions[&1].created_at, "2026-01-01T00:00:00Z");
        assert_eq!(
            held.fact.as_ref().unwrap().created_at,
            "2026-01-01T00:00:00Z"
        );
    }

    #[test]
    fn a_fact_that_says_where_the_comment_was_put_wins() {
        let fact = |quote: &str, text_version| {
            Fact::Comment(CommentFact {
                comment_id: "7".into(),
                comment_kind: CommentKind::Inline,
                parent_id: None,
                author_id: "a".into(),
                created_at: "2026-01-01T00:00:00Z".into(),
                page_version: Some(2),
                anchor: Some(Anchor {
                    marker_ref: "m".into(),
                    quote: quote.into(),
                    before: String::new(),
                    after: String::new(),
                    text_version,
                }),
                original_selection: None,
            })
        };
        let (_dir, page) = page();
        for (quote, text_version) in [("stored", None), ("later", Some(3)), ("base", Some(2))] {
            page.put(&fact(quote, text_version)).unwrap();
            let held = page.read().unwrap().comments["7"].fact.clone().unwrap();
            assert_eq!(held.anchor.unwrap().quote, quote);
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_linked_folder_is_not_followed() {
        for linked in ["site", "page", "facts", "texts"] {
            let dir = tempfile::tempdir().unwrap();
            let outside = tempfile::tempdir().unwrap();
            let page = Store::at(dir.path()).page(SITE, "123").unwrap();
            let link = match linked {
                "site" => page.site.clone(),
                "page" => page.dir.clone(),
                name => page.dir.join(name),
            };
            std::fs::create_dir_all(link.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(outside.path(), &link).unwrap();
            assert!(page.read().is_err(), "{linked}");
            let fact = if linked == "texts" {
                Fact::PageText {
                    version: 1,
                    is_final: false,
                    adf: json!({}),
                }
            } else {
                resolution("open", "t")
            };
            assert!(page.put(&fact).is_err(), "{linked}");
            if linked == "site" {
                assert!(page.lock().is_err());
            }
            assert_eq!(std::fs::read_dir(outside.path()).unwrap().count(), 0);
        }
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
        page.put(&resolution("open", "t")).unwrap();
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
            let bytes = encode(&resolution("resolved", "u")).unwrap();
            let outside = dir.path().join("outside");
            std::fs::write(&outside, &bytes).unwrap();
            let link = facts.join(format!("{}.json", digest(&bytes)));
            std::os::unix::fs::symlink(&outside, &link).unwrap();
            assert!(page.put(&resolution("resolved", "u")).is_err());
        }
        let _ = dir;
        let state = page.read().unwrap();
        assert_eq!(state.comments["7"].resolution(), Some("open"));
    }

    #[test]
    fn a_damaged_file_is_written_again() {
        let (_dir, page) = page();
        let fact = resolution("open", "t");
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
