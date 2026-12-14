//! What becomes of the copy an earlier download left of a page that a later one
//! puts elsewhere, as after a rename (rust-works/jiraiya#500).
//!
//! Nothing is deleted. The files a download writes are moved into the run's
//! backup directory, and only for a page that was renamed or moved on the site,
//! from a directory whose `meta.json` names it. Anything else stays where it is
//! and is reported.

use std::collections::{BTreeMap, HashSet};
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use super::{
    backup_file, directory_of, join_portable, DownloadConfig, ManifestEntry, OnConflict, PageMeta,
    ATTACHMENTS_DIR, META_FILE,
};
use crate::utils::path::id_component;
use crate::utils::terminal;

/// The names a content file can have.
const CONTENT_FILES: [&str; 3] = ["index.md", "index.json", "index.html"];

/// How many of the things left in an old directory a progress line names.
const MAX_SHOWN: usize = 5;

/// The old copy of a page that this run put in another directory.
#[derive(Debug, Clone, Serialize)]
pub struct OldCopy {
    /// The page or blog post.
    pub id: String,
    /// Its title now.
    pub title: String,
    /// The old content file, as `manifest.json` recorded it: below the output
    /// directory.
    pub path: String,
    /// The directory the old files were moved to, when any were.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub moved_to: Option<String>,
    /// What is still in the old directory, below the output directory.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub left: Vec<String>,
    /// Why the old copy, or part of it, was not moved.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl OldCopy {
    /// The progress lines that say what became of this copy.
    pub(super) fn progress(&self) -> Vec<String> {
        let (id, title) = (&self.id, terminal::line(&self.title));
        let path = terminal::line(&self.path);
        let reason = self
            .reason
            .as_deref()
            .map(|reason| format!(" ({})", terminal::line(reason)))
            .unwrap_or_default();
        let Some(moved_to) = &self.moved_to else {
            let left = terminal::line(&self.left.join(", "));
            return vec![format!("  Old copy left: {id} - {title}: {left}{reason}")];
        };
        let mut lines = vec![format!(
            "  Old copy moved: {id} - {title}: {path} to {}{reason}",
            terminal::line(moved_to)
        )];
        if !self.left.is_empty() {
            let shown = self.left.len().min(MAX_SHOWN);
            let mut names = self.left[..shown].join(", ");
            if self.left.len() > shown {
                names.push_str(&format!(", and {} more", self.left.len() - shown));
            }
            lines.push(format!(
                "    Still there from {id} - {title}: {}",
                terminal::line(&names)
            ));
        }
        lines
    }
}

/// Moves aside, or reports, the old copy of every page in `current` (this run's
/// pages) that `previous` (the manifest the run started with) records in
/// another directory. An old attachment goes only if `saved`, the attachment
/// files this run saved, has it in the new one.
///
/// Called once every download has finished and the new manifest is written.
pub(super) async fn retire_old_copies(
    config: &DownloadConfig,
    previous: &BTreeMap<String, ManifestEntry>,
    current: &BTreeMap<String, ManifestEntry>,
    saved: &HashSet<PathBuf>,
) -> Vec<OldCopy> {
    let mut moved: Vec<(&String, &ManifestEntry, &ManifestEntry)> = current
        .iter()
        .filter_map(|(id, now)| {
            let before = previous.get(id)?;
            (directory_of(&before.path) != directory_of(&now.path)).then_some((id, before, now))
        })
        .collect();
    // A child's old directory is inside its parent's, so it is emptied first.
    moved.sort_by_key(|(_, before, _)| std::cmp::Reverse(before.path.split('/').count()));

    let mut copies = Vec::new();
    for (id, before, now) in moved {
        if let Some(copy) = retire(config, id, before, now, saved).await {
            copies.push(copy);
        }
    }
    // Listed last, when every old copy that could be has left.
    for copy in &mut copies {
        if copy.moved_to.is_some() {
            copy.left = remaining(&config.output_dir, directory_of(&copy.path));
        }
    }
    copies.sort_by(|a, b| a.path.cmp(&b.path));
    copies
}

/// Whether a page recorded as `before` and now as `now`, in another directory,
/// was renamed or moved on the site, itself or with something above it.
///
/// A download rooted elsewhere in the tree changes the directory too, by adding
/// or dropping directories at the top, and what stays below them is as it was.
/// The one directory added or dropped next to the shorter path says whether its
/// topmost item is still under the same parent.
fn changed_on_site(before: &ManifestEntry, now: &ManifestEntry) -> bool {
    let old: Vec<&str> = directory_of(&before.path).split('/').collect();
    let new: Vec<&str> = directory_of(&now.path).split('/').collect();
    let (entry, shorter, longer) = if old.len() <= new.len() {
        (before, &old, &new)
    } else {
        (now, &new, &old)
    };
    // A directory in both with another name: a rename, or another parent.
    let Some(added) = longer.strip_suffix(shorter.as_slice()) else {
        return true;
    };
    let Some(above) = added.last() else {
        return false;
    };
    let parent = if shorter.len() == 1 {
        Some(entry.parent_id.as_deref())
    } else {
        entry.root.as_ref().map(|root| root.parent_id.as_deref())
    };
    match parent {
        // An earlier version's manifest does not say, so nothing shows a move.
        None => false,
        // It was, or now is, at the top of the space.
        Some(None) => true,
        Some(Some(parent)) => !above.starts_with(&format!("{}-", id_component(parent))),
    }
}

/// Moves aside or reports the old copy of one page. `None` when there is
/// nothing of it left to speak of.
async fn retire(
    config: &DownloadConfig,
    id: &str,
    before: &ManifestEntry,
    now: &ManifestEntry,
    saved: &HashSet<PathBuf>,
) -> Option<OldCopy> {
    let mut copy = OldCopy {
        id: id.to_string(),
        title: now.title.clone(),
        path: before.path.clone(),
        moved_to: None,
        left: Vec::new(),
        reason: None,
    };
    let kept = |mut copy: OldCopy, reason: String| {
        copy.left = still_present(&config.output_dir, &copy.path);
        copy.reason = Some(reason);
        Some(copy)
    };

    // The manifest is a file anyone can edit, so its path is not taken on
    // trust.
    let Some(file_name) = download_file_name(id, &before.path) else {
        copy.left = vec![copy.path.clone()];
        copy.reason = Some("manifest.json records a path that is not a download's".to_string());
        return Some(copy);
    };
    let old_relative = directory_of(&before.path);
    let old_dir = join_portable(&config.output_dir, old_relative);
    let new_dir = join_portable(&config.output_dir, directory_of(&now.path));
    let index = old_dir.join(file_name);
    let meta = old_dir.join(META_FILE);
    if !is_present(&index) && !is_present(&meta) {
        return None;
    }
    if passes_a_link(&config.output_dir, old_relative) {
        return kept(
            copy,
            "there is a symbolic link on the way to it".to_string(),
        );
    }
    // Two names of one directory hold one copy.
    if is_same_entry(&old_dir, &new_dir) {
        return None;
    }
    if !changed_on_site(before, now) {
        return kept(
            copy,
            "nothing shows the page was renamed or moved on the site, so that copy may belong \
             to a download of another part of the tree"
                .to_string(),
        );
    }
    if matches!(config.on_conflict, OnConflict::Skip) {
        return kept(copy, "on-conflict `skip` leaves existing files".to_string());
    }
    if !names_page(&meta, id) {
        return kept(copy, format!("no {META_FILE} beside it names this page"));
    }

    let backup = join_portable(&config.backup_dir, old_relative);
    let mut problems = Vec::new();
    // The content file goes first: while it stays, so does the metadata that
    // says what it is.
    for name in [file_name, META_FILE] {
        let source = old_dir.join(name);
        // The metadata also says what a copy in the other format is.
        let shared = name == META_FILE
            && CONTENT_FILES
                .iter()
                .any(|other| *other != file_name && is_present(&old_dir.join(other)));
        if shared || !is_present(&source) {
            continue;
        }
        let relative = format!("{old_relative}/{name}");
        if let Err(problem) = move_aside(config, &source, &relative).await {
            problems.push(format!("{name} was not moved: {problem}"));
            break;
        }
        copy.moved_to = Some(backup.display().to_string());
    }
    if problems.is_empty() {
        let attachments = old_dir.join(ATTACHMENTS_DIR);
        for name in replaced_attachments(&attachments, &new_dir.join(ATTACHMENTS_DIR), saved) {
            let relative = format!("{old_relative}/{ATTACHMENTS_DIR}/{name}");
            match move_aside(config, &attachments.join(&name), &relative).await {
                Ok(()) => copy.moved_to = Some(backup.display().to_string()),
                Err(problem) => {
                    problems.push(format!("{ATTACHMENTS_DIR}/{name} was not moved: {problem}"));
                }
            }
        }
        remove_emptied(&config.output_dir, old_relative);
    }
    // Nothing of this copy was there but what another one shares.
    if copy.moved_to.is_none() && problems.is_empty() {
        return None;
    }
    if !problems.is_empty() {
        copy.reason = Some(problems.join("; "));
        if copy.moved_to.is_none() {
            copy.left = still_present(&config.output_dir, &copy.path);
        }
    }
    Some(copy)
}

/// The content file `path` and the metadata beside it, whichever are there.
fn still_present(base: &Path, path: &str) -> Vec<String> {
    [
        path.to_string(),
        format!("{}/{META_FILE}", directory_of(path)),
    ]
    .into_iter()
    .filter(|file| is_present(&join_portable(base, file)))
    .collect()
}

/// The file name of `path`, if it is where a download could have put the
/// content of page `id`: `…/<id>-<title>/index.<md|json|html>`, below the output
/// directory.
pub(super) fn download_file_name<'a>(id: &str, path: &'a str) -> Option<&'a str> {
    let parts: Vec<&str> = path.split('/').collect();
    let plain = parts.iter().all(|part| {
        let mut components = Path::new(part).components();
        matches!(components.next(), Some(Component::Normal(name)) if name == *part)
            && components.next().is_none()
    });
    let [.., directory, file] = parts.as_slice() else {
        return None;
    };
    (plain
        && directory.starts_with(&format!("{}-", id_component(id)))
        && CONTENT_FILES.contains(file))
    .then_some(*file)
}

/// Whether there is anything at `path`.
fn is_present(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok()
}

/// Whether any directory of `relative`, below `base`, is a symbolic link.
fn passes_a_link(base: &Path, relative: &str) -> bool {
    let mut path = base.to_path_buf();
    relative.split('/').any(|part| {
        path.push(part);
        std::fs::symlink_metadata(&path).is_ok_and(|entry| entry.is_symlink())
    })
}

/// Whether two paths lead to one file or directory.
#[cfg(unix)]
fn is_same_entry(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt;
    match (std::fs::metadata(a), std::fs::metadata(b)) {
        (Ok(a), Ok(b)) => a.dev() == b.dev() && a.ino() == b.ino(),
        _ => false,
    }
}

/// Whether two paths lead to one file or directory.
#[cfg(not(unix))]
fn is_same_entry(a: &Path, b: &Path) -> bool {
    matches!(
        (std::fs::canonicalize(a), std::fs::canonicalize(b)),
        (Ok(a), Ok(b)) if a == b
    )
}

/// Whether the `meta.json` at `path` is that of page `id`.
fn names_page(path: &Path, id: &str) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|entry| entry.is_file())
        && std::fs::read_to_string(path)
            .ok()
            .and_then(|text| serde_json::from_str::<PageMeta>(&text).ok())
            .is_some_and(|meta| meta.id == id)
}

/// The names of the files in the `old` attachments directory that this run
/// `saved` to the `new` one.
fn replaced_attachments(old: &Path, new: &Path, saved: &HashSet<PathBuf>) -> Vec<String> {
    if !std::fs::symlink_metadata(old).is_ok_and(|entry| entry.is_dir()) {
        return Vec::new();
    }
    let mut names: Vec<String> = std::fs::read_dir(old)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| {
            let replacement = new.join(name);
            saved.contains(&replacement) && !is_same_entry(&old.join(name), &replacement)
        })
        .collect();
    names.sort();
    names
}

/// Moves the file `source` to `relative` below the run's backup directory.
///
/// Only a regular file that may be written is moved, and never onto another.
async fn move_aside(config: &DownloadConfig, source: &Path, relative: &str) -> Result<(), String> {
    let entry = std::fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !entry.is_file() {
        return Err("it is not a regular file".to_string());
    }
    if entry.permissions().readonly() {
        return Err("it is read-only".to_string());
    }
    let destination: PathBuf = join_portable(&config.backup_dir, relative);
    if is_present(&destination) {
        return Err(format!("{} already exists", destination.display()));
    }
    backup_file(source, &config.backup_dir, relative)
        .await
        .map_err(|e| format!("{e:#}"))?;
    std::fs::remove_file(source).map_err(|e| format!("it was copied, but not removed: {e}"))
}

/// Removes the directories of an old copy that moving it left empty: its
/// attachments directory, its own, and those above it, up to `base`.
fn remove_emptied(base: &Path, relative: &str) {
    // `remove_dir` removes only an empty directory.
    let _ = std::fs::remove_dir(join_portable(base, relative).join(ATTACHMENTS_DIR));
    let mut relative = relative;
    while !relative.is_empty() && std::fs::remove_dir(join_portable(base, relative)).is_ok() {
        relative = directory_of(relative);
    }
}

/// What is in the directory `relative` below `base`, as paths below `base`.
/// The attachments are named one by one.
fn remaining(base: &Path, relative: &str) -> Vec<String> {
    let listed = |relative: &str| -> Vec<(String, bool)> {
        std::fs::read_dir(join_portable(base, relative))
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|entry| {
                let name = entry.file_name().to_string_lossy().into_owned();
                let directory = entry.file_type().is_ok_and(|kind| kind.is_dir());
                (name, directory)
            })
            .collect()
    };
    let mut left = Vec::new();
    for (name, directory) in listed(relative) {
        let path = format!("{relative}/{name}");
        if directory && name == ATTACHMENTS_DIR {
            left.extend(
                listed(&path)
                    .into_iter()
                    .map(|(name, _)| format!("{path}/{name}")),
            );
        } else if directory {
            left.push(format!("{path}/"));
        } else {
            left.push(path);
        }
    }
    left.sort();
    left
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::Arc;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::tests::{base_params, build_arc_api, mock_one_attachment};
    use super::super::{load_manifest, run_download, DownloadParams, DownloadRoot, Downloaded};
    use super::*;
    use crate::atlassian::confluence_api::ConfluenceApi;

    /// A page of the mocked site.
    struct Page {
        id: &'static str,
        title: &'static str,
        parent: Option<&'static str>,
    }

    fn page(id: &'static str, title: &'static str, parent: Option<&'static str>) -> Page {
        Page { id, title, parent }
    }

    /// Replaces the site with `pages`, each listing as its children the others
    /// that name it as their parent. A parent that is not among them is a
    /// folder, listed through `folders`.
    async fn site(server: &MockServer, pages: &[Page], folders: &[Page]) {
        server.reset().await;
        let all: Vec<(&Page, &str)> = pages
            .iter()
            .map(|p| (p, "page"))
            .chain(folders.iter().map(|f| (f, "folder")))
            .collect();
        for (item, kind) in &all {
            if *kind == "page" {
                Mock::given(method("GET"))
                    .and(path(format!("/wiki/api/v2/pages/{}", item.id)))
                    .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                        "id": item.id,
                        "title": item.title,
                        "status": "current",
                        "spaceId": "98765",
                        "parentId": item.parent,
                        "version": {"number": 1},
                        "body": {"atlas_doc_format": {
                            "value": "{\"version\":1,\"type\":\"doc\",\"content\":[]}"
                        }}
                    })))
                    .mount(server)
                    .await;
            }
            let children: Vec<_> = all
                .iter()
                .filter(|(child, _)| child.parent == Some(item.id))
                .map(|(child, kind)| {
                    serde_json::json!({"id": child.id, "type": kind, "title": child.title})
                })
                .collect();
            Mock::given(method("GET"))
                .and(path(format!(
                    "/wiki/api/v2/{kind}s/{}/direct-children",
                    item.id
                )))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"results": children})),
                )
                .mount(server)
                .await;
        }
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
            )
            .mount(server)
            .await;
    }

    struct Tree {
        server: MockServer,
        api: Arc<ConfluenceApi>,
        out: tempfile::TempDir,
    }

    impl Tree {
        async fn new() -> Self {
            let server = MockServer::start().await;
            let api = build_arc_api(&server);
            Self {
                server,
                api,
                out: tempfile::tempdir().unwrap(),
            }
        }

        fn params(&self, id: &str) -> DownloadParams {
            let mut params = base_params(self.out.path(), self.server.uri());
            params.id = Some(id.to_string());
            params.on_conflict = OnConflict::Backup;
            params
        }

        async fn download(&self, params: &DownloadParams) -> Downloaded {
            run_download(&self.api, params).await.unwrap()
        }

        fn at(&self, relative: &str) -> PathBuf {
            join_portable(self.out.path(), relative)
        }

        fn read(&self, relative: &str) -> String {
            std::fs::read_to_string(self.at(relative)).unwrap()
        }

        fn write(&self, relative: &str, text: &str) {
            std::fs::create_dir_all(self.at(relative).parent().unwrap()).unwrap();
            std::fs::write(self.at(relative), text).unwrap();
        }

        /// The content of `relative` in the one backup directory that has it.
        fn backed_up(&self, relative: &str) -> Option<String> {
            let found: Vec<String> = std::fs::read_dir(self.at(".backups"))
                .ok()?
                .filter_map(|run| {
                    std::fs::read_to_string(join_portable(&run.unwrap().path(), relative)).ok()
                })
                .collect();
            assert!(found.len() <= 1, "{relative}: {found:?}");
            found.into_iter().next()
        }

        /// Downloads page 100 as "Old", then renames it to "New" on the site.
        async fn renamed() -> Self {
            let tree = Self::new().await;
            site(&tree.server, &[page("100", "Old", None)], &[]).await;
            tree.download(&tree.params("100")).await;
            site(&tree.server, &[page("100", "New", None)], &[]).await;
            tree
        }
    }

    const OLD: &str = "100-old/index.md";
    const OLD_META: &str = "100-old/meta.json";
    const NEW: &str = "100-new/index.md";

    #[tokio::test]
    async fn a_renamed_pages_old_copy_is_moved_to_the_backups() {
        for (resume, on_conflict) in [
            (true, OnConflict::Backup),
            (false, OnConflict::Backup),
            (true, OnConflict::Overwrite),
        ] {
            let tree = Tree::renamed().await;
            tree.write(OLD, "local edit");
            let mut params = tree.params("100");
            params.resume = resume;
            params.on_conflict = on_conflict;

            let downloaded = tree.download(&params).await;

            assert!(tree.at(NEW).is_file());
            assert!(!tree.at("100-old").exists());
            assert_eq!(tree.backed_up(OLD).as_deref(), Some("local edit"));
            assert!(tree.backed_up(OLD_META).unwrap().contains("Old"));
            assert_eq!(load_manifest(tree.out.path()).unwrap()["100"].path, NEW);
            let [copy] = downloaded.old_copies.as_slice() else {
                panic!("{:?}", downloaded.old_copies);
            };
            assert_eq!((copy.id.as_str(), copy.path.as_str()), ("100", OLD));
            assert!(copy.moved_to.as_deref().unwrap().ends_with("100-old"));
            assert!(copy.left.is_empty() && copy.reason.is_none(), "{copy:?}");
            let log = tree.read("download.log");
            assert!(
                log.contains(&format!("[old-moved]  100  {OLD}  (to: ")),
                "{log}"
            );

            // The next run has nothing more to move.
            assert!(tree.download(&params).await.old_copies.is_empty());
        }
    }

    #[tokio::test]
    async fn renaming_a_parent_moves_the_copies_below_it_too() {
        let tree = Tree::new().await;
        let folder = [page("150", "Docs", Some("100"))];
        let named = |title| vec![page("100", title, None), page("200", "Child", Some("150"))];
        site(&tree.server, &named("Old"), &folder).await;
        tree.download(&tree.params("100")).await;
        site(&tree.server, &named("New"), &folder).await;

        let downloaded = tree.download(&tree.params("100")).await;

        assert!(tree.at("100-new/150-docs/200-child/index.md").is_file());
        // The old directories, the folder's among them, are left empty and go.
        assert!(!tree.at("100-old").exists());
        assert!(tree
            .backed_up("100-old/150-docs/200-child/index.md")
            .is_some());
        assert!(tree.backed_up(OLD).is_some());
        assert_eq!(downloaded.old_copies.len(), 2);
        assert!(downloaded.old_copies.iter().all(|c| c.left.is_empty()));
    }

    #[tokio::test]
    async fn a_page_moved_to_another_parent_leaves_one_copy() {
        let tree = Tree::new().await;
        let pages = |parent| {
            [
                page("100", "Root", None),
                page("200", "From", Some("100")),
                page("300", "To", Some("100")),
                page("400", "Leaf", Some(parent)),
            ]
        };
        site(&tree.server, &pages("200"), &[]).await;
        tree.download(&tree.params("100")).await;
        site(&tree.server, &pages("300"), &[]).await;

        let downloaded = tree.download(&tree.params("100")).await;

        assert!(tree.at("100-root/300-to/400-leaf/index.md").is_file());
        assert!(!tree.at("100-root/200-from/400-leaf").exists());
        assert!(tree.at("100-root/200-from/index.md").is_file());
        assert_eq!(downloaded.old_copies.len(), 1);
    }

    /// A download rooted elsewhere in the tree changes a page's directory
    /// without the page having moved, and takes nothing from the earlier one.
    #[tokio::test]
    async fn a_download_rooted_elsewhere_takes_nothing_from_an_earlier_one() {
        let pages = [
            page("100", "Root", None),
            page("200", "Child", Some("100")),
            page("300", "Leaf", Some("200")),
        ];
        let nested = "100-root/200-child/index.md";
        for (first, second, kept) in [("100", "200", nested), ("200", "100", "200-child/index.md")]
        {
            let tree = Tree::new().await;
            site(&tree.server, &pages, &[]).await;
            tree.download(&tree.params(first)).await;

            let downloaded = tree.download(&tree.params(second)).await;

            assert!(tree.at(kept).is_file(), "{first} then {second}");
            assert_eq!(downloaded.old_copies.len(), 2, "{first} then {second}");
            for copy in &downloaded.old_copies {
                assert!(copy.moved_to.is_none(), "{copy:?}");
                let meta = copy.path.replace("index.md", "meta.json");
                assert_eq!(copy.left, [copy.path.clone(), meta]);
                let reason = copy.reason.as_deref().unwrap();
                assert!(reason.contains("nothing shows"), "{copy:?}");
            }
            let log = tree.read("download.log");
            assert!(log.contains("[old-left]  200"), "{log}");
            assert!(!tree.at(".backups").join("100-root").exists());
        }
    }

    /// The page above moves, taking the one below with it: both old copies go,
    /// though the one below keeps its title and parent.
    #[tokio::test]
    async fn moving_a_parent_under_another_page_moves_the_copies_below_it() {
        let tree = Tree::new().await;
        let child = || page("200", "Child", Some("100"));
        site(&tree.server, &[page("100", "Part", None), child()], &[]).await;
        tree.download(&tree.params("100")).await;
        let moved = [
            page("900", "Top", None),
            page("100", "Part", Some("900")),
            child(),
        ];
        site(&tree.server, &moved, &[]).await;

        tree.download(&tree.params("900")).await;

        assert!(tree.at("900-top/100-part/200-child/index.md").is_file());
        assert!(!tree.at("100-part").exists());
        assert!(tree.backed_up("100-part/200-child/index.md").is_some());
    }

    #[tokio::test]
    async fn skip_leaves_the_old_copy_and_says_so() {
        let tree = Tree::renamed().await;
        let mut params = tree.params("100");
        params.on_conflict = OnConflict::Skip;

        let downloaded = tree.download(&params).await;

        assert!(tree.at(OLD).is_file() && tree.at(OLD_META).is_file());
        assert!(tree.at(NEW).is_file());
        let copy = &downloaded.old_copies[0];
        assert!(copy.reason.as_deref().unwrap().contains("skip"), "{copy:?}");
        assert!(copy.progress()[0]
            .starts_with("  Old copy left: 100 - New: 100-old/index.md, 100-old/meta.json ("));
    }

    #[tokio::test]
    async fn only_what_a_download_wrote_is_moved() {
        for include_attachments in [true, false] {
            let tree = Tree::new().await;
            site(&tree.server, &[page("100", "Old", None)], &[]).await;
            mock_one_attachment(&tree.server, "100", "DATA").await;
            let mut params = tree.params("100");
            params.include_attachments = true;
            tree.download(&params).await;
            tree.write("100-old/notes.txt", "my notes");
            tree.write("100-old/index.json", "another format");
            tree.write("100-old/attachments/mine.bin", "my file");
            tree.write("100-old/999-draft/index.md", "my page");
            site(&tree.server, &[page("100", "New", None)], &[]).await;
            mock_one_attachment(&tree.server, "100", "DATA").await;
            params.include_attachments = include_attachments;

            let downloaded = tree.download(&params).await;

            let attachment = "100-old/attachments/a.txt";
            let mut left = vec![
                "100-old/999-draft/",
                "100-old/attachments/mine.bin",
                "100-old/index.json",
                // It describes the copy in the other format too.
                "100-old/meta.json",
                "100-old/notes.txt",
            ];
            if include_attachments {
                assert_eq!(tree.backed_up(attachment).as_deref(), Some("DATA"));
                assert!(!tree.at(attachment).exists());
            } else {
                // Without a new copy of it, the old attachment is the only one.
                assert_eq!(tree.read(attachment), "DATA");
                left.insert(1, attachment);
            }
            assert_eq!(downloaded.old_copies[0].left, left);
            for kept in &left[1..] {
                assert!(tree.at(kept).is_file(), "{kept}");
            }
            let lines = downloaded.old_copies[0].progress();
            assert!(lines[1].contains("100-old/999-draft/"), "{lines:?}");
        }
    }

    #[tokio::test]
    async fn a_directory_that_does_not_name_the_page_is_left_alone() {
        for meta in [None, Some(r#"{"id": "7", "title": "Other"}"#), Some("mine")] {
            let tree = Tree::renamed().await;
            match meta {
                Some(text) => tree.write(OLD_META, text),
                None => std::fs::remove_file(tree.at(OLD_META)).unwrap(),
            }

            let downloaded = tree.download(&tree.params("100")).await;

            assert!(tree.at(OLD).is_file(), "{meta:?}");
            let copy = &downloaded.old_copies[0];
            assert!(
                copy.reason.as_deref().unwrap().contains("meta.json"),
                "{copy:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_path_that_is_not_a_downloads_is_not_followed() {
        let tree = Tree::new().await;
        let outside = tree.out.path().join("outside/100-old");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("index.md"), "theirs").unwrap();
        std::fs::write(outside.join("meta.json"), r#"{"id":"100","title":"Old"}"#).unwrap();
        let inner = tree.out.path().join("inner");
        site(&tree.server, &[page("100", "New", None)], &[]).await;
        let mut params = tree.params("100");
        params.output_dir.clone_from(&inner);
        std::fs::create_dir_all(&inner).unwrap();
        std::fs::write(
            inner.join("manifest.json"),
            r#"{"100": {"title": "Old", "path": "../outside/100-old/index.md"}}"#,
        )
        .unwrap();

        let downloaded = tree.download(&params).await;

        assert_eq!(
            std::fs::read_to_string(outside.join("index.md")).unwrap(),
            "theirs"
        );
        let copy = &downloaded.old_copies[0];
        assert!(
            copy.reason.as_deref().unwrap().contains("manifest.json"),
            "{copy:?}"
        );
    }

    #[test]
    fn only_a_downloads_path_is_taken_from_the_manifest() {
        assert_eq!(download_file_name("1", "1-a/index.md"), Some("index.md"));
        assert_eq!(
            download_file_name("1", "1-a/index.html"),
            Some("index.html")
        );
        assert_eq!(
            download_file_name("1", "2-b/1-/index.json"),
            Some("index.json")
        );
        for path in [
            "index.md",
            "1-a/notes.md",
            "2-a/index.md",
            "11-a/index.md",
            "../1-a/index.md",
            "./1-a/index.md",
            "/1-a/index.md",
            "x//1-a/index.md",
            "1-a/index.md/",
        ] {
            assert_eq!(download_file_name("1", path), None, "{path}");
        }
    }

    #[test]
    fn a_move_is_told_apart_from_a_download_rooted_elsewhere() {
        // `under` is what the download's first item was under, as the manifest
        // records it; `None` for a manifest that does not.
        let entry = |path: &str, parent: Option<&str>, under: Option<Option<&str>>| ManifestEntry {
            title: "t".to_string(),
            path: format!("{path}/index.md"),
            parent_id: parent.map(str::to_string),
            root: under.map(|parent| DownloadRoot {
                parent_id: parent.map(str::to_string),
            }),
        };
        let nested = |under| entry("1-a/2-b", Some("1"), under);
        let whole = entry("9-h/1-a/2-b", Some("1"), Some(None));
        for (before, now, changed) in [
            // Renamed, and moved to another parent.
            (nested(None), entry("1-a/2-c", Some("1"), None), true),
            (nested(None), entry("3-d/2-b", Some("3"), None), true),
            // Rooted lower, and higher.
            (nested(None), entry("2-b", Some("1"), None), false),
            (entry("2-b", Some("1"), None), nested(None), false),
            // Moved to the top, and from it.
            (nested(None), entry("2-b", None, None), true),
            (entry("2-b", None, None), nested(None), true),
            // The page above moved from the top of a space, or from under 5.
            (nested(Some(None)), whole.clone(), true),
            (nested(Some(Some("5"))), whole.clone(), true),
            (nested(Some(Some("9"))), whole.clone(), false),
            // An earlier manifest does not say.
            (nested(None), whole.clone(), false),
            // The page above moved to the top.
            (whole.clone(), nested(Some(None)), true),
            (whole, nested(Some(Some("9"))), false),
            // The same directory.
            (nested(None), nested(None), false),
        ] {
            assert_eq!(
                changed_on_site(&before, &now),
                changed,
                "{before:?} {now:?}"
            );
        }
    }

    /// A page whose download failed is judged on its own record when a later
    /// run fetches it, after those above it have been recorded anew.
    #[tokio::test]
    async fn a_retry_still_sees_that_the_page_above_moved() {
        let tree = Tree::new().await;
        let child = || page("200", "Child", Some("100"));
        site(&tree.server, &[page("100", "Part", None), child()], &[]).await;
        tree.download(&tree.params("100")).await;
        let moved = [
            page("900", "Top", None),
            page("100", "Part", Some("900")),
            child(),
        ];
        site(&tree.server, &moved, &[]).await;
        let new = "900-top/100-part/200-child/index.md";
        std::fs::create_dir_all(tree.at(new)).unwrap();
        let mut params = tree.params("900");
        params.on_conflict = OnConflict::Overwrite;

        let error = run_download(&tree.api, &params).await.unwrap_err();

        // The run failed, so its error says that files were moved.
        let error = error.to_string();
        assert!(
            error.contains("Old files of 1 renamed or moved page(s)"),
            "{error}"
        );
        assert!(tree.at("100-part/200-child/index.md").is_file());

        std::fs::remove_dir(tree.at(new)).unwrap();
        tree.download(&params).await;
        assert!(!tree.at("100-part").exists());
    }

    /// A folder has no manifest entry, and the pages under it still say where
    /// their download started.
    #[tokio::test]
    async fn moving_a_folder_under_a_page_moves_the_copies_below_it() {
        let tree = Tree::new().await;
        let leaf = || page("200", "Leaf", Some("150"));
        site(&tree.server, &[leaf()], &[page("150", "Docs", None)]).await;
        let folder_lookup = |parent: Option<&'static str>| {
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/folders/150"))
                .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": "150", "title": "Docs", "status": "current", "parentId": parent
                })))
        };
        folder_lookup(None).mount(&tree.server).await;
        tree.download(&tree.params("150")).await;
        site(
            &tree.server,
            &[page("900", "Top", None), leaf()],
            &[page("150", "Docs", Some("900"))],
        )
        .await;

        tree.download(&tree.params("900")).await;

        assert!(tree.at("900-top/150-docs/200-leaf/index.md").is_file());
        assert!(!tree.at("150-docs").exists());
    }

    /// An attachment this run did not save is not replaced by a file of its
    /// name left in the new directory by an earlier one.
    #[tokio::test]
    async fn an_attachment_is_moved_only_when_this_run_saved_it_anew() {
        let tree = Tree::new().await;
        site(&tree.server, &[page("100", "Old", None)], &[]).await;
        mock_one_attachment(&tree.server, "100", "NEWER").await;
        let mut params = tree.params("100");
        params.include_attachments = true;
        tree.download(&params).await;
        tree.write("100-new/attachments/a.txt", "stale");
        site(&tree.server, &[page("100", "New", None)], &[]).await;
        params.include_attachments = false;

        tree.download(&params).await;

        assert_eq!(tree.read("100-old/attachments/a.txt"), "NEWER");
    }

    #[tokio::test]
    async fn metadata_stays_beside_a_copy_in_the_other_format() {
        for recorded_removed in [false, true] {
            let tree = Tree::renamed().await;
            tree.write("100-old/index.json", "{}");
            if recorded_removed {
                std::fs::remove_file(tree.at(OLD)).unwrap();
            }

            let downloaded = tree.download(&tree.params("100")).await;

            assert!(tree.at(OLD_META).is_file());
            let left: Vec<_> = downloaded.old_copies.iter().map(|c| &c.left).collect();
            if recorded_removed {
                assert!(left.is_empty(), "{left:?}");
            } else {
                assert_eq!(left, [&["100-old/index.json", OLD_META]]);
                assert!(tree.backed_up(OLD).is_some());
            }
        }
    }

    #[tokio::test]
    async fn only_what_is_there_is_said_to_be_left() {
        let tree = Tree::renamed().await;
        std::fs::remove_file(tree.at(OLD)).unwrap();
        let mut params = tree.params("100");
        params.on_conflict = OnConflict::Skip;

        let downloaded = tree.download(&params).await;

        assert_eq!(downloaded.old_copies[0].left, [OLD_META]);
        assert!(downloaded.old_copies[0].progress()[0].contains(": 100-old/meta.json ("));
    }

    #[test]
    fn a_long_list_of_what_is_left_is_cut_short() {
        let copy = OldCopy {
            id: "1".to_string(),
            title: "A\nB".to_string(),
            path: "1-a/index.md".to_string(),
            moved_to: Some("out/.backups/t/1-a".to_string()),
            left: (1..=7).map(|n| format!("1-a/{n}")).collect(),
            reason: None,
        };
        assert_eq!(
            copy.progress(),
            [
                "  Old copy moved: 1 - A B: 1-a/index.md to out/.backups/t/1-a",
                "    Still there from 1 - A B: 1-a/1, 1-a/2, 1-a/3, 1-a/4, 1-a/5, and 2 more",
            ]
        );
    }

    #[tokio::test]
    async fn an_old_copy_the_user_removed_is_not_mentioned() {
        let tree = Tree::renamed().await;
        std::fs::remove_dir_all(tree.at("100-old")).unwrap();

        assert!(tree
            .download(&tree.params("100"))
            .await
            .old_copies
            .is_empty());
    }

    #[tokio::test]
    async fn another_format_in_the_same_directory_is_not_an_old_copy() {
        let tree = Tree::new().await;
        site(&tree.server, &[page("100", "Old", None)], &[]).await;
        tree.download(&tree.params("100")).await;
        let mut params = tree.params("100");
        params.format = crate::cli::atlassian::confluence::download::DownloadFormat::Adf;

        let downloaded = tree.download(&params).await;

        assert!(downloaded.old_copies.is_empty());
        assert!(tree.at(OLD).is_file() && tree.at("100-old/index.json").is_file());
    }

    /// The new copy comes first: until it is there, the old one stays recorded.
    #[tokio::test]
    async fn the_old_copy_stays_until_the_new_one_is_written() {
        let tree = Tree::renamed().await;
        // A directory where the new content file goes.
        std::fs::create_dir_all(tree.at(NEW)).unwrap();
        let mut params = tree.params("100");
        params.on_conflict = OnConflict::Overwrite;

        run_download(&tree.api, &params).await.unwrap_err();

        assert!(tree.at(OLD).is_file());
        assert_eq!(load_manifest(tree.out.path()).unwrap()["100"].path, OLD);

        std::fs::remove_dir(tree.at(NEW)).unwrap();
        tree.download(&params).await;
        assert!(!tree.at("100-old").exists());
    }

    fn set_read_only(path: &Path, read_only: bool) {
        let mut permissions = std::fs::metadata(path).unwrap().permissions();
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(read_only);
        std::fs::set_permissions(path, permissions).unwrap();
    }

    #[tokio::test]
    async fn nothing_moves_unless_the_new_manifest_is_written() {
        let tree = Tree::renamed().await;
        set_read_only(&tree.at("manifest.json"), true);

        run_download(&tree.api, &tree.params("100"))
            .await
            .unwrap_err();

        assert!(tree.at(OLD).is_file() && tree.at(OLD_META).is_file());
        set_read_only(&tree.at("manifest.json"), false);
    }

    #[tokio::test]
    async fn a_read_only_old_file_is_left() {
        let tree = Tree::renamed().await;
        set_read_only(&tree.at(OLD), true);

        let downloaded = tree.download(&tree.params("100")).await;

        set_read_only(&tree.at(OLD), false);
        // The metadata stays with the content it describes.
        assert!(tree.at(OLD).is_file() && tree.at(OLD_META).is_file());
        let copy = &downloaded.old_copies[0];
        assert!(copy.moved_to.is_none(), "{copy:?}");
        assert_eq!(copy.left, [OLD, OLD_META]);
        assert!(
            copy.reason.as_deref().unwrap().contains("read-only"),
            "{copy:?}"
        );
    }

    #[tokio::test]
    async fn a_read_only_old_attachment_is_left_and_named() {
        let tree = Tree::new().await;
        site(&tree.server, &[page("100", "Old", None)], &[]).await;
        mock_one_attachment(&tree.server, "100", "DATA").await;
        let mut params = tree.params("100");
        params.include_attachments = true;
        tree.download(&params).await;
        let attachment = "100-old/attachments/a.txt";
        set_read_only(&tree.at(attachment), true);
        site(&tree.server, &[page("100", "New", None)], &[]).await;
        mock_one_attachment(&tree.server, "100", "DATA").await;

        let downloaded = tree.download(&params).await;

        set_read_only(&tree.at(attachment), false);
        let copy = &downloaded.old_copies[0];
        assert!(copy.moved_to.is_some(), "{copy:?}");
        assert_eq!(copy.left, [attachment]);
        assert!(
            copy.reason.as_deref().unwrap().contains("a.txt"),
            "{copy:?}"
        );
        let log = tree.read("download.log");
        assert!(
            log.contains("still there: 100-old/attachments/a.txt"),
            "{log}"
        );
    }

    #[tokio::test]
    async fn a_file_already_in_the_backups_is_not_replaced() {
        let out = tempfile::tempdir().unwrap();
        let config = DownloadConfig {
            format: crate::cli::atlassian::confluence::download::DownloadFormat::Jfm,
            ext: "md".to_string(),
            instance_url: String::new(),
            on_conflict: OnConflict::Backup,
            output_dir: out.path().to_path_buf(),
            backup_dir: out.path().join("backup"),
            include_attachments: false,
            read_jira: true,
            contents: false,
            export: std::sync::OnceLock::new(),
        };
        std::fs::create_dir_all(&config.backup_dir).unwrap();
        std::fs::write(config.backup_dir.join("a"), "earlier").unwrap();
        let source = out.path().join("a");
        std::fs::write(&source, "later").unwrap();

        let problem = move_aside(&config, &source, "a").await.unwrap_err();

        assert!(problem.contains("already exists"), "{problem}");
        assert!(source.is_file());
        // Nothing is removed unless the copy is made: here a file stands where
        // a backup directory goes.
        let problem = move_aside(&config, &source, "a/b").await.unwrap_err();
        assert!(problem.contains("backup"), "{problem}");
        assert!(source.is_file());
        assert!(!is_same_entry(&source, &out.path().join("missing")));
        let directory = move_aside(&config, &config.backup_dir, "b")
            .await
            .unwrap_err();
        assert!(directory.contains("not a regular file"), "{directory}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_symbolic_link_on_the_way_leaves_the_old_copy() {
        let tree = Tree::renamed().await;
        let elsewhere = tempfile::tempdir().unwrap();
        let target = elsewhere.path().join("kept");
        std::fs::rename(tree.at("100-old"), &target).unwrap();
        std::os::unix::fs::symlink(&target, tree.at("100-old")).unwrap();

        let downloaded = tree.download(&tree.params("100")).await;

        assert!(target.join("index.md").is_file() && target.join("meta.json").is_file());
        let copy = &downloaded.old_copies[0];
        assert!(
            copy.reason.as_deref().unwrap().contains("symbolic link"),
            "{copy:?}"
        );
    }

    /// A new directory that is only another name of the old one holds the new
    /// copy, which must stay.
    #[cfg(unix)]
    #[tokio::test]
    async fn the_new_copy_under_the_old_name_is_not_moved() {
        let tree = Tree::renamed().await;
        std::os::unix::fs::symlink(tree.at("100-old"), tree.at("100-new")).unwrap();

        let downloaded = tree.download(&tree.params("100")).await;

        assert!(downloaded.old_copies.is_empty());
        assert!(tree.at(OLD).is_file() && tree.at(NEW).is_file());
    }
}
