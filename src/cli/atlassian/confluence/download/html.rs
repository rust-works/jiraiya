//! `confluence download --format html`: each page written as a page to open in a
//! browser, linked to the others and to the attachments saved beside them
//! (rust-works/jiraiya#477).
//!
//! What may be in such a page, and why, is
//! [`export`](crate::atlassian::rendered_html::export)'s; this is where its
//! links lead.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;
use std::sync::{Arc, MutexGuard, PoisonError};

use anyhow::{Context, Result};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use tokio::sync::{Mutex, OnceCell};

use super::old_copies::download_file_name;
use super::{
    directory_of, download_page_attachments, join_portable, Attachments, DownloadConfig,
    DownloadStats, LogEntry, ManifestEntry, OnConflict, ATTACHMENTS_DIR,
};
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::{ConfluenceAttachment, ConfluenceContentType};
use crate::atlassian::rendered_html::export::{
    clean_body, contents_document, is_contents_document, is_to_be_rewritten, mark_incomplete,
    relink, AttachmentRef, CleanBody, LocalFile, LocalFiles, NavLink, PageDocument, PageLink,
};
use crate::utils::download::replace_file;

/// The content file of an exported page, and the contents page of an export.
pub(super) const HTML_FILE: &str = "index.html";

/// What is encoded in a part of an address of the export.
const PATH_PART: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~');

/// The pages a run exports, known once the tree is listed.
#[derive(Debug, Default)]
pub(super) struct ExportSet {
    pages: Vec<ExportedPage>,
    by_id: HashMap<String, usize>,
    /// The page whose files are in each directory.
    by_directory: HashMap<String, usize>,
    /// The pages directly below each page, in the order the site lists them.
    below: HashMap<usize, Vec<usize>>,
    /// The attachments of the pages they were needed of, by page ID.
    attachments: std::sync::Mutex<HashMap<String, Arc<OnceCell<Arc<Attachments>>>>>,
    /// The pages this run wrote, and their links to other pages.
    written: std::sync::Mutex<Vec<(String, Vec<PageLink>)>>,
}

/// What `mutex` holds. A task that panicked holding it left it whole.
fn locked<T>(mutex: &std::sync::Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Debug, Clone)]
pub(super) struct ExportedPage {
    pub(super) id: String,
    pub(super) title: String,
    pub(super) content_type: ConfluenceContentType,
    /// The content file below the output directory, as the manifest records it.
    pub(super) path: String,
    /// Whether a resume leaves it as it is.
    pub(super) kept: bool,
}

impl ExportSet {
    pub(super) fn new(pages: Vec<ExportedPage>) -> Self {
        let mut set = Self {
            pages,
            ..Self::default()
        };
        for (index, page) in set.pages.iter().enumerate() {
            set.by_id.insert(page.id.clone(), index);
            set.by_directory
                .insert(directory_of(&page.path).to_string(), index);
        }
        for index in 0..set.pages.len() {
            if let Some(&parent) = set.above(index).last() {
                set.below.entry(parent).or_default().push(index);
            }
        }
        set
    }

    /// The exported pages above page `index`, the topmost first. A folder
    /// between them is passed over.
    fn above(&self, index: usize) -> Vec<usize> {
        let mut directory = directory_of(&self.pages[index].path);
        let mut above = Vec::new();
        while !directory.is_empty() {
            directory = directory_of(directory);
            above.extend(self.by_directory.get(directory).copied());
        }
        above.reverse();
        above
    }

    fn page(&self, id: &str) -> Option<&ExportedPage> {
        self.by_id.get(id).map(|&index| &self.pages[index])
    }

    /// Records that this run wrote page `id`, holding `links`.
    pub(super) fn wrote(&self, id: &str, links: Vec<PageLink>) {
        locked(&self.written).push((id.to_string(), links));
    }

    fn link(&self, from: &str, index: usize) -> NavLink {
        let page = &self.pages[index];
        NavLink {
            id: page.id.clone(),
            title: shown_title(&page.title),
            href: relative(from, &page.path),
        }
    }
}

fn shown_title(title: &str) -> String {
    if title.trim().is_empty() {
        "(untitled)".to_string()
    } else {
        title.to_string()
    }
}

/// The address of `target` from a page in directory `from`, both as paths below
/// the output directory.
fn relative(from: &str, target: &str) -> String {
    let from: Vec<&str> = from.split('/').filter(|part| !part.is_empty()).collect();
    let target: Vec<&str> = target.split('/').collect();
    let common = from
        .iter()
        .zip(&target[..target.len().saturating_sub(1)])
        .take_while(|(a, b)| a == b)
        .count();
    let mut parts: Vec<String> = vec!["..".to_string(); from.len() - common];
    parts.extend(
        target[common..]
            .iter()
            .map(|part| utf8_percent_encode(part, PATH_PART).to_string()),
    );
    parts.join("/")
}

/// An attachment file of the export.
#[derive(Debug, Clone)]
pub(super) struct SavedAttachment {
    id: String,
    file_id: Option<String>,
    title: String,
    /// Its name on disk.
    name: String,
}

impl SavedAttachment {
    pub(super) fn new(attachment: &ConfluenceAttachment, destination: &Path) -> Option<Self> {
        Some(Self {
            id: attachment.id.clone(),
            file_id: attachment.file_id.clone(),
            title: attachment.title.clone(),
            name: destination.file_name()?.to_str()?.to_string(),
        })
    }

    /// How well this is the attachment `wanted`, the lower the better: by its
    /// ID, its media file ID or its name.
    fn rank(&self, wanted: &AttachmentRef) -> Option<u8> {
        let numbered = |id: &str| id.strip_prefix("att").unwrap_or(id).to_string();
        if wanted
            .attachment_id
            .as_deref()
            .is_some_and(|id| numbered(id) == numbered(&self.id))
        {
            Some(0)
        } else if wanted.file_id.is_some() && wanted.file_id == self.file_id {
            Some(1)
        } else {
            (wanted.name.as_ref() == Some(&self.title)).then_some(2)
        }
    }
}

/// The files that the page in directory `from` can show or link to.
struct PageFiles<'a> {
    set: &'a ExportSet,
    from: &'a str,
    /// The attachment files of the pages looked into, by page ID.
    attachments: HashMap<String, Arc<Attachments>>,
}

impl LocalFiles for PageFiles<'_> {
    fn page(&self, id: &str) -> Option<String> {
        self.set
            .page(id)
            .map(|page| relative(self.from, &page.path))
    }

    fn attachment(&self, wanted: &AttachmentRef) -> Option<LocalFile> {
        let file = self
            .attachments
            .get(&wanted.container)?
            .files
            .iter()
            .filter_map(|file| Some((file.rank(wanted)?, file)))
            .min_by_key(|(rank, _)| *rank)?
            .1;
        let directory = directory_of(&self.set.page(&wanted.container)?.path);
        Some(LocalFile {
            href: relative(
                self.from,
                &format!("{directory}/{ATTACHMENTS_DIR}/{}", file.name),
            ),
            name: file.name.clone(),
        })
    }
}

/// The attachments of exported page `id`, saved below its directory. A page can
/// show another's, so they are downloaded once in a run, by whichever task
/// needs them first. `None` when `id` is not a page of the export.
pub(super) async fn attachments_of(
    api: &ConfluenceApi,
    config: &DownloadConfig,
    id: &str,
    stats: &DownloadStats,
    log_entries: &Mutex<Vec<LogEntry>>,
) -> Option<Arc<Attachments>> {
    let set = config.export.get()?;
    let page = set.page(id)?;
    let cell = Arc::clone(locked(&set.attachments).entry(page.id.clone()).or_default());
    let attachments = cell
        .get_or_init(|| async {
            let dir = join_portable(&config.output_dir, directory_of(&page.path));
            // A resume leaves what a page it keeps already has.
            let on_conflict = if page.kept {
                OnConflict::Skip
            } else {
                config.on_conflict.clone()
            };
            let attachments = download_page_attachments(
                api,
                page.content_type,
                &page.id,
                &page.title,
                &dir,
                config,
                &on_conflict,
                log_entries,
            )
            .await;
            stats
                .attachments_failed
                .fetch_add(attachments.failures, Ordering::Relaxed);
            Arc::new(attachments)
        })
        .await;
    Some(Arc::clone(attachments))
}

/// The page or blog post written for an export.
pub(super) struct Composed {
    pub(super) html: String,
    /// Its links to other pages of the export.
    pub(super) links: Vec<PageLink>,
    pub(super) images_left_out: usize,
}

/// Reads page or blog post `id` as it shows, saves its attachments if asked,
/// and writes the HTML to open in a browser. The caller writes it to disk.
pub(super) async fn compose(
    api: &ConfluenceApi,
    content_type: ConfluenceContentType,
    id: &str,
    config: &DownloadConfig,
    stats: &DownloadStats,
    log_entries: &Mutex<Vec<LogEntry>>,
) -> Result<Composed> {
    let set = config
        .export
        .get()
        .context("The pages of the export have not been listed")?;
    let own = set
        .page(id)
        .with_context(|| format!("Page {id} is not one of the export"))?;
    let directory = directory_of(&own.path);

    let mut content = api.get_rendered_content(content_type, id, None).await?;
    api.fill_rendered_macros(&mut content, config.read_jira)
        .await;

    let mut files = PageFiles {
        set,
        from: directory,
        attachments: HashMap::new(),
    };
    if config.include_attachments {
        if let Some(saved) = attachments_of(api, config, id, stats, log_entries).await {
            files.attachments.insert(id.to_string(), saved);
        }
    }

    let clean = |files: &PageFiles<'_>| -> CleanBody {
        clean_body(&content.html, &config.instance_url, id, files)
    };
    let mut body = clean(&files);
    // A page can show another's attachments.
    if config.include_attachments {
        let mut found = false;
        for other in body
            .missing_from
            .iter()
            .filter(|other| other.as_str() != id)
        {
            if let Some(saved) = attachments_of(api, config, other, stats, log_entries).await {
                files.attachments.insert(other.clone(), saved);
                found = true;
            }
        }
        if found {
            body = clean(&files);
        }
    }

    let index = set.by_id[id];
    let mut attachments: Vec<LocalFile> = files
        .attachments
        .get(id)
        .into_iter()
        .flat_map(|saved| &saved.files)
        .map(|file| LocalFile {
            href: relative(
                directory,
                &format!("{directory}/{ATTACHMENTS_DIR}/{}", file.name),
            ),
            name: file.name.clone(),
        })
        .collect();
    attachments.sort_by(|a, b| a.name.cmp(&b.name));

    let shown = shown_title(&content.title);
    let (html, links) = PageDocument {
        title: &shown,
        contents: config.contents.then(|| relative(directory, HTML_FILE)),
        above: set
            .above(index)
            .into_iter()
            .map(|above| set.link(directory, above))
            .collect(),
        space_key: &content.space_key,
        version: content.version,
        on_site: on_site(&config.instance_url, id),
        body: &body,
        below: set
            .below
            .get(&index)
            .into_iter()
            .flatten()
            .map(|&below| set.link(directory, below))
            .collect(),
        attachments,
        incomplete: files.attachments.values().any(|saved| saved.failures > 0),
    }
    .render();

    Ok(Composed {
        html,
        links,
        images_left_out: body.images_left_out,
    })
}

/// Page or blog post `id` on the site.
fn on_site(instance_url: &str, id: &str) -> String {
    format!(
        "{}/wiki/pages/viewpage.action?pageId={}",
        instance_url.trim_end_matches('/'),
        utf8_percent_encode(id, PATH_PART)
    )
}

/// Whether a resume is to write the exported page at `path` again, for what
/// the run that wrote it could not save or link to.
pub(super) fn is_incomplete(path: &Path, with_attachments: bool) -> bool {
    std::fs::read_to_string(path)
        .is_ok_and(|document| is_to_be_rewritten(&document, with_attachments))
}

/// Once every page is written, points the links of those this run wrote that
/// lead to a page with no file at that page on the site, and marks them for a
/// resume to write again.
pub(super) fn relink_missing(config: &DownloadConfig) -> Result<()> {
    let Some(set) = config.export.get() else {
        return Ok(());
    };
    let missing: HashSet<&str> = set
        .pages
        .iter()
        .filter(|page| !join_portable(&config.output_dir, &page.path).is_file())
        .map(|page| page.id.as_str())
        .collect();
    if missing.is_empty() {
        return Ok(());
    }
    for (id, links) in locked(&set.written).iter() {
        if !links.iter().any(|link| missing.contains(link.id.as_str())) {
            continue;
        }
        let Some(page) = set.page(id) else {
            continue;
        };
        let path = join_portable(&config.output_dir, &page.path);
        let document = std::fs::read_to_string(&path)
            .with_context(|| format!("Failed to read {}", path.display()))?;
        let relinked = relink(&document, links, |id| {
            missing
                .contains(id)
                .then(|| on_site(&config.instance_url, id))
        });
        if let Some(relinked) = relinked {
            let marked = mark_incomplete(&relinked, config.include_attachments);
            replace_file(&path, marked.as_bytes())
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }
    }
    Ok(())
}

/// Whether the export has a contents page in `output_dir`, and whether this run
/// writes it. A file there that is not an earlier export's contents is left as
/// it is.
pub(super) fn contents_page(output_dir: &Path, on_conflict: &OnConflict) -> (bool, bool) {
    let path = output_dir.join(HTML_FILE);
    let Ok(entry) = std::fs::symlink_metadata(&path) else {
        return (true, true);
    };
    let ours = entry.is_file()
        && std::fs::read_to_string(&path).is_ok_and(|text| is_contents_document(&text));
    (ours, ours && !matches!(on_conflict, OnConflict::Skip))
}

/// The contents page a run wrote.
pub(super) struct Contents {
    pub(super) path: PathBuf,
    /// Where the one it replaced was copied.
    pub(super) backup: Option<PathBuf>,
}

/// Writes the contents page of the export in `output_dir`: every exported page
/// that `manifest` records, those of this run in the order the site lists them.
/// A different one there is first copied into `backup_dir`, if given.
pub(super) fn write_contents(
    output_dir: &Path,
    backup_dir: Option<&Path>,
    manifest: &BTreeMap<String, ManifestEntry>,
    set: &ExportSet,
) -> Result<Contents> {
    // The manifest is a file anyone can edit, so only a path a download writes
    // is linked.
    let mut listed: Vec<(Vec<&str>, &str, NavLink)> = manifest
        .iter()
        .filter(|(id, entry)| download_file_name(id, &entry.path) == Some(HTML_FILE))
        .map(|(id, entry)| {
            (
                directory_of(&entry.path).split('/').collect(),
                id.as_str(),
                NavLink {
                    id: id.clone(),
                    title: shown_title(&entry.title),
                    href: relative("", &entry.path),
                },
            )
        })
        .collect();

    // Sorted by the place of each directory among its siblings: the order of
    // this run's pages, and then titles.
    let place: HashMap<String, (usize, String)> = listed
        .iter()
        .map(|(directories, id, link)| {
            let order = set.by_id.get(*id).copied().unwrap_or(usize::MAX);
            (directories.join("/"), (order, link.title.to_lowercase()))
        })
        .collect();
    let key = |directories: &[&str]| -> Vec<((usize, String), String)> {
        (1..=directories.len())
            .map(|length| {
                let directory = directories[..length].join("/");
                let found = place
                    .get(&directory)
                    .cloned()
                    // A folder has no page, and goes where its name sorts.
                    .unwrap_or_else(|| (usize::MAX, directories[length - 1].to_string()));
                (found, directory)
            })
            .collect()
    };
    listed.sort_by_cached_key(|(directories, ..)| key(directories));

    let pages: Vec<(usize, NavLink)> = listed
        .into_iter()
        .map(|(directories, _, link)| {
            let depth = (1..directories.len())
                .filter(|&length| place.contains_key(&directories[..length].join("/")))
                .count();
            (depth, link)
        })
        .collect();

    let path = output_dir.join(HTML_FILE);
    let document = contents_document(&pages);
    let replaced = std::fs::read(&path)
        .ok()
        .filter(|old| old != document.as_bytes());
    let backup = match (backup_dir, replaced) {
        (Some(backup_dir), Some(old)) => Some(back_up_contents(backup_dir, &old)?),
        _ => None,
    };
    replace_file(&path, document.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))?;
    Ok(Contents { path, backup })
}

/// Copies the contents page `old` into the run's directory under `.backups`.
/// Either may be a link someone else put there, and nothing is written through
/// one.
fn back_up_contents(backup_dir: &Path, old: &[u8]) -> Result<PathBuf> {
    for dir in [backup_dir.parent(), Some(backup_dir)]
        .into_iter()
        .flatten()
    {
        if std::fs::symlink_metadata(dir).is_ok_and(|entry| entry.is_symlink()) {
            anyhow::bail!(
                "{} is a symbolic link, so no backup is written through it",
                dir.display()
            );
        }
    }
    let copy = backup_dir.join(HTML_FILE);
    std::fs::create_dir_all(backup_dir)
        .and_then(|()| replace_file(&copy, old))
        .with_context(|| format!("Failed to back up to {}", copy.display()))?;
    Ok(copy)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::sync::atomic::AtomicBool;
    use std::sync::Arc;

    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::tests::{base_params, build_arc_api};
    use super::super::{
        run_download, run_download_until, DownloadCancelled, DownloadFormat, DownloadParams,
    };
    use super::*;

    #[test]
    fn an_address_of_the_export_is_relative_and_encoded() {
        for (from, target, address) in [
            ("1-a", "1-a/index.html", "index.html"),
            ("1-a", "1-a/2-b/index.html", "2-b/index.html"),
            ("1-a/2-b", "1-a/index.html", "../index.html"),
            ("1-a/2-b", "3-c/index.html", "../../3-c/index.html"),
            ("1-a/2-b", "index.html", "../../index.html"),
            ("", "1-a/index.html", "1-a/index.html"),
            (
                "1-a",
                "1-a/attachments/x: y#?%\"é.png",
                "attachments/x%3A%20y%23%3F%25%22%C3%A9.png",
            ),
        ] {
            assert_eq!(relative(from, target), address, "{from} {target}");
        }
    }

    #[test]
    fn a_saved_attachment_is_found_by_the_best_name_given() {
        let file = SavedAttachment {
            id: "att7".to_string(),
            file_id: Some("f".to_string()),
            title: "a.png".to_string(),
            name: "a-att7.png".to_string(),
        };
        let wanted = |id: Option<&str>, file_id: Option<&str>, name: Option<&str>| AttachmentRef {
            container: "1".to_string(),
            attachment_id: id.map(str::to_string),
            file_id: file_id.map(str::to_string),
            name: name.map(str::to_string),
        };
        for (id, file_id, name, rank) in [
            (Some("7"), None, None, Some(0)),
            (Some("att7"), Some("f"), Some("a.png"), Some(0)),
            (Some("8"), Some("f"), None, Some(1)),
            (Some("8"), Some("g"), Some("a.png"), Some(2)),
            (None, None, Some("a.png"), Some(2)),
            (None, None, Some("A.png"), None),
            (None, None, None, None),
        ] {
            let wanted = wanted(id, file_id, name);
            assert_eq!(file.rank(&wanted), rank, "{wanted:?}");
        }
    }

    fn page(id: &str, path: &str) -> ExportedPage {
        ExportedPage {
            id: id.to_string(),
            title: format!("T{id}"),
            content_type: ConfluenceContentType::Page,
            path: path.to_string(),
            kept: false,
        }
    }

    #[test]
    fn a_folder_between_two_pages_is_passed_over() {
        let set = ExportSet::new(vec![
            page("1", "1-a/index.html"),
            page("3", "1-a/2-folder/3-c/index.html"),
        ]);
        assert_eq!(set.above(1), [0]);
        assert_eq!(set.below[&0], [1]);
        assert!(set.above(0).is_empty());
    }

    #[test]
    fn the_contents_list_the_manifests_pages_in_the_sites_order() {
        let out = tempfile::tempdir().unwrap();
        let entry = |title: &str, path: &str| ManifestEntry {
            title: title.to_string(),
            path: path.to_string(),
            parent_id: None,
            root: None,
        };
        let manifest = BTreeMap::from([
            ("1".to_string(), entry("Home", "1-home/index.html")),
            (
                "2".to_string(),
                entry("Second", "1-home/2-second/index.html"),
            ),
            ("3".to_string(), entry("First", "1-home/3-first/index.html")),
            // Under a folder, and from an earlier run.
            (
                "5".to_string(),
                entry("Old", "1-home/4-dir/5-old/index.html"),
            ),
            // Not an export's pages.
            ("6".to_string(), entry("Markdown", "6-m/index.md")),
            ("7".to_string(), entry("Outside", "../7-x/index.html")),
        ]);
        let set = ExportSet::new(vec![
            page("1", "1-home/index.html"),
            page("3", "1-home/3-first/index.html"),
            page("2", "1-home/2-second/index.html"),
        ]);

        let written = write_contents(out.path(), None, &manifest, &set).unwrap();

        let text = std::fs::read_to_string(written.path).unwrap();
        let at = |title: &str| text.find(&format!(">{title}</a>")).unwrap();
        assert!(at("Home") < at("First") && at("First") < at("Second"));
        assert!(at("Second") < at("Old"));
        assert!(
            !text.contains("Markdown") && !text.contains("Outside"),
            "{text}"
        );
        assert!(text.contains("href=\"1-home/index.html\""), "{text}");
    }

    #[test]
    fn only_an_exports_own_contents_page_is_replaced() {
        let out = tempfile::tempdir().unwrap();
        let path = out.path().join(HTML_FILE);
        let decide = |on_conflict| contents_page(out.path(), &on_conflict);
        assert_eq!(decide(OnConflict::Backup), (true, true));

        std::fs::write(&path, "mine").unwrap();
        assert_eq!(decide(OnConflict::Overwrite), (false, false));

        std::fs::write(&path, contents_document(&[])).unwrap();
        assert_eq!(decide(OnConflict::Backup), (true, true));
        assert_eq!(decide(OnConflict::Skip), (true, false));

        #[cfg(unix)]
        {
            let target = out.path().join("target");
            std::fs::rename(&path, &target).unwrap();
            std::os::unix::fs::symlink(&target, &path).unwrap();
            assert_eq!(decide(OnConflict::Overwrite), (false, false));
        }
    }

    async fn get(server: &MockServer, at: &str, body: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Mounts page `id`, which shows `html`, over `children`.
    async fn mount_page(
        server: &MockServer,
        id: &str,
        title: &str,
        html: &str,
        children: &[(&str, &str)],
    ) {
        let page = |format: &str, value: &str| {
            let mut body = serde_json::Map::new();
            body.insert(format.to_string(), json!({ "value": value }));
            json!({"id": id, "title": title, "status": "current", "spaceId": "9",
                   "version": {"number": 2}, "body": body})
        };
        let at = format!("/wiki/api/v2/pages/{id}");
        // The first mounted that matches answers.
        Mock::given(method("GET"))
            .and(path(at.as_str()))
            .and(query_param("body-format", "export_view"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page("export_view", html)))
            .mount(server)
            .await;
        get(
            server,
            &at,
            page(
                "atlas_doc_format",
                r#"{"version":1,"type":"doc","content":[]}"#,
            ),
        )
        .await;
        let children: Vec<_> = children
            .iter()
            .map(|(id, title)| json!({"id": id, "type": "page", "title": title}))
            .collect();
        get(
            server,
            &format!("{at}/direct-children"),
            json!({ "results": children }),
        )
        .await;
    }

    /// Mounts the attachments `names` of page `id`, each holding its name.
    async fn mount_attachments(server: &MockServer, id: &str, names: &[&str]) {
        let listed: Vec<_> = names
            .iter()
            .enumerate()
            .map(|(at, name)| {
                json!({"id": format!("att{id}{at}"), "title": name,
                       "downloadLink": format!("/files/{id}/{at}")})
            })
            .collect();
        get(
            server,
            &format!("/wiki/api/v2/pages/{id}/attachments"),
            json!({ "results": listed }),
        )
        .await;
        for (at, name) in names.iter().enumerate() {
            Mock::given(method("GET"))
                .and(path(format!("/wiki/files/{id}/{at}")))
                .respond_with(ResponseTemplate::new(200).set_body_string(*name))
                .mount(server)
                .await;
        }
    }

    const HOME: &str = "100-home/index.html";
    const CHILD: &str = "100-home/200-child/index.html";

    struct Export {
        server: MockServer,
        api: Arc<ConfluenceApi>,
        out: tempfile::TempDir,
    }

    impl Export {
        /// Page 100, "<Home>", with two attachments, over page 200, which
        /// shows one of them.
        async fn new() -> Self {
            let server = MockServer::start().await;
            mount_page(
                &server,
                "100",
                "<Home>",
                "<p><a href=\"/wiki/spaces/K/pages/200/Child\">child</a>\
                 <img src=\"/wiki/download/attachments/100/a%20b.png\" alt=\"own\">\
                 <a href=\"/wiki/download/attachments/100/run.html\">run</a></p>\
                 <script>alert(1)</script>",
                &[("200", "Child")],
            )
            .await;
            mount_page(
                &server,
                "200",
                "Child",
                "<p><a href=\"/wiki/spaces/K/pages/100/Home\">up</a>\
                 <img src=\"/wiki/download/attachments/100/a%20b.png\" alt=\"theirs\">\
                 <img src=\"/wiki/download/attachments/999/c.png\" alt=\"elsewhere\"></p>",
                &[],
            )
            .await;
            get(&server, "/wiki/api/v2/spaces/9", json!({"key": "K"})).await;
            mount_attachments(&server, "100", &["a b.png", "run.html"]).await;
            mount_attachments(&server, "200", &[]).await;
            Self {
                api: build_arc_api(&server),
                server,
                out: tempfile::tempdir().unwrap(),
            }
        }

        fn params(&self) -> DownloadParams {
            DownloadParams {
                id: Some("100".to_string()),
                format: DownloadFormat::Html,
                include_attachments: true,
                on_conflict: OnConflict::Backup,
                ..base_params(self.out.path(), self.server.uri())
            }
        }

        fn read(&self, relative: &str) -> String {
            std::fs::read_to_string(join_portable(self.out.path(), relative)).unwrap()
        }

        /// How many requests were made for `at`.
        async fn requests(&self, at: &str) -> usize {
            let requests = self.server.received_requests().await.unwrap();
            requests.iter().filter(|r| r.url.path() == at).count()
        }

        /// Refuses requests for `at` while the returned flag is set.
        async fn refusing(&self, at: &str) -> Arc<AtomicBool> {
            let refusing = Arc::new(AtomicBool::new(true));
            let flag = Arc::clone(&refusing);
            // Not a scoped mock: wiremock loses track of one when priorities
            // differ.
            Mock::given(method("GET"))
                .and(path(at))
                .and(move |_: &wiremock::Request| flag.load(Ordering::Relaxed))
                .respond_with(ResponseTemplate::new(403))
                .with_priority(1)
                .mount(&self.server)
                .await;
            refusing
        }

        /// The contents pages the runs replaced and kept.
        fn contents_backups(&self) -> Vec<String> {
            std::fs::read_dir(self.out.path().join(".backups"))
                .into_iter()
                .flatten()
                .filter_map(|run| std::fs::read_to_string(run.unwrap().path().join(HTML_FILE)).ok())
                .collect()
        }
    }

    #[tokio::test]
    async fn a_link_to_a_page_that_failed_goes_to_the_site_until_it_is_resumed() {
        let export = Export::new().await;
        let refused = export.refusing("/wiki/api/v2/pages/200").await;

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("1 page(s) failed"), "{err}");
        let home = export.read(HOME);
        assert!(!home.contains("200-child"), "{home}");
        // The link of the body and the one to the page below.
        assert_eq!(
            home.matches("/wiki/pages/viewpage.action?pageId=200\" rel=")
                .count(),
            2,
            "{home}"
        );

        refused.store(false, Ordering::Relaxed);
        let resumed = DownloadParams {
            resume: true,
            ..export.params()
        };
        let downloaded = run_download(&export.api, &resumed).await.unwrap();

        assert!(downloaded.resumed.is_empty(), "{:?}", downloaded.resumed);
        let home = export.read(HOME);
        assert!(
            home.contains("href=\"200-child/index.html\">child</a>"),
            "{home}"
        );
        assert!(!home.contains("jiraiya-export-incomplete"), "{home}");
        assert!(export.read("download.log").contains("[incomplete]  100"));
    }

    #[tokio::test]
    async fn text_that_looks_like_a_link_is_left_as_text_when_links_are_moved() {
        let export = Export::new().await;
        export.server.reset().await;
        mount_page(
            &export.server,
            "100",
            "Home",
            "<p title=\"x href=\">/../200-child/index.html#<b title=\"z onfocus=alert(1) \
             tabindex=1 autofocus srcset=https://evil.example/t.png\">bold</b> after</p>\
             <p title=\"a href=\"><a href=\"/wiki/spaces/K/pages/200/Child\">child</a></p>",
            &[("200", "Child")],
        )
        .await;
        get(&export.server, "/wiki/api/v2/spaces/9", json!({"key": "K"})).await;
        mount_attachments(&export.server, "100", &[]).await;

        run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        let home = export.read(HOME);
        assert!(
            home.contains(
                "<p title=\"x href=\">/../200-child/index.html#<b title=\"z onfocus=alert(1) \
                 tabindex=1 autofocus srcset=https://evil.example/t.png\">bold</b> after</p>"
            ),
            "{home}"
        );
        assert!(!home.contains("href=\"200-child/"), "{home}");
        assert!(home.contains("pageId=200\" rel="), "{home}");
        assert!(home.contains("jiraiya-export-incomplete"), "{home}");
    }

    #[tokio::test]
    async fn a_link_to_a_page_that_failed_keeps_leading_to_an_earlier_copy() {
        let export = Export::new().await;
        run_download(&export.api, &export.params()).await.unwrap();
        export.refusing("/wiki/api/v2/pages/200").await;

        run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        let home = export.read(HOME);
        assert!(
            home.contains("href=\"200-child/index.html\">child</a>"),
            "{home}"
        );
    }

    #[tokio::test]
    async fn a_page_whose_attachment_failed_is_written_again_by_a_resume() {
        let export = Export::new().await;
        let refused = export.refusing("/wiki/files/100/0").await;

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("1 attachment"), "{err}");
        // Neither the page holding the file nor the one showing it is left
        // with an image of a file that is not there.
        for page in [HOME, CHILD] {
            let text = export.read(page);
            assert!(!text.contains("<img"), "{text}");
            assert!(text.contains("jiraiya-export-incomplete"), "{text}");
        }
        refused.store(false, Ordering::Relaxed);

        // Neither of these could write it with more than it has.
        let resumed = DownloadParams {
            resume: true,
            ..export.params()
        };
        for params in [
            DownloadParams {
                on_conflict: OnConflict::Skip,
                ..resumed
            },
            DownloadParams {
                resume: true,
                include_attachments: false,
                ..export.params()
            },
        ] {
            let downloaded = run_download(&export.api, &params).await.unwrap();
            assert_eq!(downloaded.resumed.len(), 2);
            assert!(!export.read(HOME).contains("<img"));
        }

        let resumed = DownloadParams {
            resume: true,
            ..export.params()
        };
        let downloaded = run_download(&export.api, &resumed).await.unwrap();

        assert!(downloaded.resumed.is_empty(), "{:?}", downloaded.resumed);
        for page in [HOME, CHILD] {
            let text = export.read(page);
            assert!(text.contains("<img"), "{text}");
            assert!(!text.contains("jiraiya-export-incomplete"), "{text}");
        }
    }

    #[tokio::test]
    async fn a_replaced_contents_page_is_backed_up() {
        let export = Export::new().await;
        let index = export.out.path().join(HTML_FILE);
        let old = contents_document(&[]);
        std::fs::write(&index, &old).unwrap();

        run_download(&export.api, &export.params()).await.unwrap();

        assert_eq!(export.contents_backups(), std::slice::from_ref(&old));
        assert!(export
            .read("download.log")
            .contains("[clobbered]  contents"));

        // One that is the same is not copied, nor is any with `overwrite`.
        run_download(&export.api, &export.params()).await.unwrap();
        std::fs::write(&index, &old).unwrap();
        let overwriting = DownloadParams {
            on_conflict: OnConflict::Overwrite,
            ..export.params()
        };
        run_download(&export.api, &overwriting).await.unwrap();
        assert_eq!(export.contents_backups(), [old]);
        assert_ne!(export.read(HTML_FILE), contents_document(&[]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn no_contents_backup_is_written_through_a_link() {
        let export = Export::new().await;
        let elsewhere = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(elsewhere.path(), export.out.path().join(".backups")).unwrap();
        let index = export.out.path().join(HTML_FILE);
        let old = contents_document(&[]);
        std::fs::write(&index, &old).unwrap();

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("symbolic link"), "{err}");
        assert_eq!(export.read(HTML_FILE), old);
        assert!(std::fs::read_dir(elsewhere.path())
            .unwrap()
            .next()
            .is_none());
    }

    #[tokio::test]
    async fn an_export_links_its_pages_and_files_to_each_other() {
        let export = Export::new().await;

        let downloaded = run_download(&export.api, &export.params()).await.unwrap();

        let home = export.read(HOME);
        assert!(home.contains("<h1>&lt;Home&gt;</h1>"), "{home}");
        assert!(
            home.contains("href=\"200-child/index.html\">child</a>"),
            "{home}"
        );
        assert!(home.contains("src=\"attachments/a%20b.png\""), "{home}");
        // A file a browser would run is linked on the site instead.
        assert!(
            home.contains("/wiki/download/attachments/100/run.html\" rel="),
            "{home}"
        );
        assert!(!home.contains("alert(1)"), "{home}");
        assert!(home.contains("Pages below this one"), "{home}");
        assert!(
            home.contains("href=\"../index.html\">Contents</a>"),
            "{home}"
        );

        let child = export.read(CHILD);
        assert!(child.contains("href=\"../index.html\">up</a>"), "{child}");
        assert!(
            child.contains("src=\"../attachments/a%20b.png\""),
            "{child}"
        );
        assert!(child.contains(">elsewhere</a>]"), "{child}");
        assert!(
            child.contains("href=\"../../index.html\">Contents</a> / <a href=\"../index.html\">"),
            "{child}"
        );
        assert!(!home.contains("jiraiya-export-incomplete"), "{home}");
        // Both pages show page 100's file, which is listed and fetched once.
        assert_eq!(
            export.requests("/wiki/api/v2/pages/100/attachments").await,
            1
        );
        assert_eq!(export.requests("/wiki/files/100/0").await, 1);

        assert_eq!(export.read("100-home/attachments/a b.png"), "a b.png");
        let contents = export.read("index.html");
        assert!(
            contents.contains("href=\"100-home/index.html\""),
            "{contents}"
        );
        assert!(
            contents.contains("href=\"100-home/200-child/index.html\""),
            "{contents}"
        );
        assert_eq!(downloaded.contents, Some(export.out.path().join(HTML_FILE)));
        assert_eq!(downloaded.images_left_out, 1);
        assert_eq!(downloaded.pages["100"].path, HOME);
        assert!(export.read("100-home/meta.json").contains("<Home>"));
    }

    #[tokio::test]
    async fn without_attachments_an_image_is_a_link_and_nothing_is_listed() {
        let export = Export::new().await;
        let params = DownloadParams {
            include_attachments: false,
            ..export.params()
        };

        let downloaded = run_download(&export.api, &params).await.unwrap();

        let home = export.read(HOME);
        assert!(!home.contains("<img"), "{home}");
        assert!(home.contains(">own</a>]"), "{home}");
        assert_eq!(downloaded.images_left_out, 3);
        assert!(!export.out.path().join("100-home/attachments").exists());
        let requests = export.server.received_requests().await.unwrap();
        assert!(!requests
            .iter()
            .any(|r| r.url.path().ends_with("/attachments")));
    }

    #[tokio::test]
    async fn a_second_export_resumes_or_backs_up_or_skips() {
        let export = Export::new().await;
        run_download(&export.api, &export.params()).await.unwrap();

        let resumed = DownloadParams {
            resume: true,
            ..export.params()
        };
        let downloaded = run_download(&export.api, &resumed).await.unwrap();
        assert_eq!(downloaded.resumed.len(), 2);
        assert!(downloaded.contents.is_some());

        std::fs::write(export.out.path().join(HOME), "edited").unwrap();
        run_download(&export.api, &export.params()).await.unwrap();
        assert!(export.read(HOME).contains("<main>"));
        let backups = export.out.path().join(".backups");
        assert!(std::fs::read_dir(backups).unwrap().any(|run| {
            std::fs::read_to_string(run.unwrap().path().join(HOME))
                .is_ok_and(|text| text == "edited")
        }));

        std::fs::write(export.out.path().join(HOME), "edited").unwrap();
        std::fs::remove_file(export.out.path().join("100-home/attachments/a b.png")).unwrap();
        let skipping = DownloadParams {
            on_conflict: OnConflict::Skip,
            ..export.params()
        };
        let downloaded = run_download(&export.api, &skipping).await.unwrap();
        assert_eq!(export.read(HOME), "edited");
        assert!(downloaded.contents.is_none());
        assert_eq!(export.read("100-home/attachments/a b.png"), "a b.png");
    }

    #[tokio::test]
    async fn an_export_is_refused_where_markdown_was_downloaded() {
        let export = Export::new().await;
        let markdown = DownloadParams {
            format: DownloadFormat::Jfm,
            ..export.params()
        };
        run_download(&export.api, &markdown).await.unwrap();
        let manifest = export.read("manifest.json");

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("--output-dir"), "{err}");
        assert_eq!(export.read("manifest.json"), manifest);
        assert!(!export.out.path().join(HOME).exists());
    }

    #[tokio::test]
    async fn someone_elses_index_is_left_alone() {
        let export = Export::new().await;
        let index = export.out.path().join(HTML_FILE);
        std::fs::write(&index, "mine").unwrap();

        let downloaded = run_download(&export.api, &export.params()).await.unwrap();

        assert!(downloaded.contents.is_none());
        assert_eq!(std::fs::read_to_string(&index).unwrap(), "mine");
        let home = export.read(HOME);
        assert!(!home.contains(">Contents</a>"), "{home}");
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_rendered_fails_the_export() {
        let export = Export::new().await;
        export.server.reset().await;
        // Only what lists the page: its rendered body is missing.
        get(&export.server, "/wiki/api/v2/spaces/9", json!({"key": "K"})).await;
        get(
            &export.server,
            "/wiki/api/v2/pages/100",
            json!({"id": "100", "title": "Home", "status": "current", "spaceId": "9"}),
        )
        .await;
        get(
            &export.server,
            "/wiki/api/v2/pages/100/direct-children",
            json!({"results": []}),
        )
        .await;

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("1 page(s) failed"), "{err}");
        assert!(!export.out.path().join(HOME).exists());
        assert!(export.read("download.log").contains("no rendered body"));
    }

    #[tokio::test]
    async fn an_untitled_page_and_another_pages_unlisted_files_are_still_exported() {
        let export = Export::new().await;
        export.server.reset().await;
        mount_page(
            &export.server,
            "100",
            " ",
            "<p>home</p>",
            &[("200", "Child")],
        )
        .await;
        mount_page(
            &export.server,
            "200",
            "Child",
            "<p><img src=\"/wiki/download/attachments/100/a%20b.png\"></p>",
            &[],
        )
        .await;
        get(&export.server, "/wiki/api/v2/spaces/9", json!({"key": "K"})).await;
        mount_attachments(&export.server, "200", &[]).await;

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("attachment"), "{err}");
        assert!(export
            .read("100-/index.html")
            .contains("<h1>(untitled)</h1>"));
        let child = export.read("100-/200-child/index.html");
        assert!(child.contains(">a b.png</a>]"), "{child}");
        assert!(child.contains("jiraiya-export-incomplete"), "{child}");
    }

    #[tokio::test]
    async fn a_contents_page_that_cannot_be_written_fails_the_export() {
        let export = Export::new().await;
        let index = export.out.path().join(HTML_FILE);
        std::fs::write(&index, contents_document(&[])).unwrap();
        let mut permissions = std::fs::metadata(&index).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&index, permissions.clone()).unwrap();

        let err = run_download(&export.api, &export.params())
            .await
            .unwrap_err();

        assert!(err.to_string().contains("contents page"), "{err}");
        assert!(export.read(HOME).contains("<main>"));
        #[allow(clippy::permissions_set_readonly_false)]
        permissions.set_readonly(false);
        std::fs::set_permissions(&index, permissions).unwrap();
    }

    #[tokio::test]
    async fn a_cancelled_export_downloads_nothing() {
        let export = Export::new().await;
        let cancel = tokio_util::sync::CancellationToken::new();
        cancel.cancel();

        let err = run_download_until(&export.api, &export.params(), &cancel)
            .await
            .unwrap_err();

        assert!(err.is::<DownloadCancelled>(), "{err}");
        assert!(!export.out.path().join(HOME).exists());
    }
}
