//! Keys and IDs given as the web address they were copied from
//! (rust-works/jiraiya#440).
//!
//! Wherever a command or MCP tool takes a Jira issue key, project key, or
//! filter, board or sprint ID, or a Confluence page, blog post or space, it
//! also takes the URL a browser shows for it (filters and projects:
//! rust-works/jiraiya#524). [`resolve`] turns such a URL into the bare key or ID, so the
//! request is exactly the one the bare value makes; any other input passes
//! through unchanged. Nothing is ever requested from the URL: even a tiny link
//! (`/wiki/x/<code>`) is decoded locally, so no credentials can go to the host
//! it names.
//!
//! The URL must name the site the command sends requests to. That site is
//! only known once credentials resolve (`--instance`, `--profile`, a tool
//! call's `instance`), so each resolved URL is kept for the call by
//! [`with_pasted_urls`], and [`crate::atlassian::auth::load_credentials`]
//! refuses the call with [`check_pasted_urls`] before any request when one is
//! for another site. A dry run that can go on without the site does not go on
//! past that refusal ([`offline_reason`], rust-works/jiraiya#720). The comparison is the one rust-works/jiraiya#154 and
//! rust-works/jiraiya#399 make: the whole origin, plus a Server/Data Center
//! context path.
//!
//! The CLI attaches the parsers in `crate::cli::atlassian::pasted_url` to each
//! argument; the MCP server rewrites the arguments of each tool call in
//! `crate::mcp::pasted_url`.

use std::fmt;

use anyhow::{bail, Result};
use base64::Engine;
use url::Url;

/// What a key or ID argument names, which decides the URL forms it takes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefKind {
    /// A Jira issue key.
    Issue,
    /// A Confluence page, folder, whiteboard, database or Smart Link ID.
    Page,
    /// A Confluence blog post ID.
    BlogPost,
    /// A Confluence page or blog post ID, for commands that take either.
    Content,
    /// A Confluence space key.
    Space,
    /// A Jira board ID.
    Board,
    /// A Jira board ID, for a command that deletes the board: only the
    /// board's own URL names it, not one of something inside it.
    OwnBoard,
    /// A Jira sprint ID.
    Sprint,
    /// A Jira saved filter ID.
    Filter,
    /// A Jira dashboard ID.
    Dashboard,
    /// A Jira project key.
    Project,
    /// A Jira project key, for a command that deletes the project: only the
    /// project's own URL names it, not one of something inside it.
    OwnProject,
}

impl RefKind {
    /// What the kind names, for messages.
    fn noun(self) -> &'static str {
        match self {
            Self::Issue => "issue key",
            Self::Page => "page ID",
            Self::BlogPost => "blog post ID",
            Self::Content => "page or blog post ID",
            Self::Space => "space key",
            Self::Board | Self::OwnBoard => "board ID",
            Self::Sprint => "sprint ID",
            Self::Filter => "filter ID",
            Self::Dashboard => "dashboard ID",
            Self::Project | Self::OwnProject => "project key",
        }
    }

    /// The URL forms the kind takes, for messages.
    fn forms(self) -> &'static str {
        match self {
            Self::Issue => {
                "https://<site>/browse/PROJ-123, or a board or search URL with ?selectedIssue=PROJ-123"
            }
            Self::Page => {
                "https://<site>/wiki/spaces/SPACE/pages/123456/Title, a folder, whiteboard, \
                 database or Smart Link URL, a ?pageId=123456 URL or a tiny link \
                 https://<site>/wiki/x/<code>"
            }
            Self::BlogPost => {
                "https://<site>/wiki/spaces/SPACE/blog/2026/01/31/123456/Title, \
                 a ?pageId=123456 URL or a tiny link https://<site>/wiki/x/<code>"
            }
            Self::Content => {
                "a page URL (https://<site>/wiki/spaces/SPACE/pages/123456/Title), \
                 a blog post URL, a ?pageId=123456 URL or a tiny link https://<site>/wiki/x/<code>"
            }
            Self::Space => "https://<site>/wiki/spaces/SPACE, or any page URL in the space",
            Self::Board => "https://<site>/jira/software/projects/PROJ/boards/42, or ?rapidView=42",
            Self::OwnBoard => {
                "https://<site>/jira/software/projects/PROJ/boards/42 or \
                 https://<site>/secure/RapidBoard.jspa?rapidView=42"
            }
            Self::Sprint => "a board or sprint report URL with ?sprint=17",
            Self::Filter => "https://<site>/issues/?filter=10000",
            Self::Dashboard => {
                "https://<site>/jira/dashboards/10000 or \
                 https://<site>/secure/Dashboard.jspa?selectPageId=10000"
            }
            Self::Project => {
                "https://<site>/jira/software/projects/PROJ/boards/42, \
                 https://<site>/browse/PROJ or https://<site>/projects/PROJ"
            }
            Self::OwnProject => "https://<site>/browse/PROJ or https://<site>/projects/PROJ",
        }
    }
}

/// A key or ID, and the URL it was taken from, if it was given as one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// The bare key or ID.
    pub value: String,
    /// The URL the value was taken from; `None` for a bare value.
    pub url: Option<Url>,
}

/// Whether `input` is given as a web address: it starts with `http://` or
/// `https://`, in any case. Nothing else is taken for one, so every bare key
/// or ID behaves as it always has.
#[must_use]
pub fn is_url(input: &str) -> bool {
    let input = input.trim_start();
    ["http://", "https://"].iter().any(|scheme| {
        input
            .get(..scheme.len())
            .is_some_and(|start| start.eq_ignore_ascii_case(scheme))
    })
}

/// The key or ID of `kind` that `input` gives: `input` itself unless it is a
/// URL ([`is_url`]), else the one the URL names.
///
/// # Errors
///
/// A URL that does not parse, or that names no key or ID of `kind`; the
/// message lists the forms `kind` takes.
pub fn resolve(kind: RefKind, input: &str) -> Result<Resolved> {
    if !is_url(input) {
        return Ok(Resolved {
            value: input.to_string(),
            url: None,
        });
    }
    let url = match Url::parse(input.trim()) {
        Ok(url) if url.host_str().is_some_and(|host| !host.is_empty()) => url,
        _ => bail!("`{input}` is not a valid URL"),
    };
    let found = match kind {
        RefKind::Issue => issue_key(&url),
        RefKind::Page => content_id(&url, true, false),
        RefKind::BlogPost => content_id(&url, false, true),
        RefKind::Content => content_id(&url, true, true),
        RefKind::Space => space_key(&url),
        RefKind::Board => board_id(&url),
        RefKind::OwnBoard => own_board_id(&url),
        RefKind::Sprint => sprint_id(&url),
        RefKind::Filter => filter_id(&url),
        RefKind::Dashboard => dashboard_id(&url),
        RefKind::Project => project_key(&url),
        RefKind::OwnProject => own_project_key(&url),
    };
    match found {
        Ok(value) => Ok(Resolved {
            value,
            url: Some(url),
        }),
        Err(Unfound(why)) => bail!(
            "`{input}` names no {}{}; use the {} itself or a URL like {}",
            kind.noun(),
            why.map(|why| format!(" ({why})")).unwrap_or_default(),
            kind.noun(),
            kind.forms()
        ),
    }
}

/// Why a URL names no key or ID of the wanted kind, when there is more to say
/// than that it does not.
struct Unfound(Option<&'static str>);

impl Unfound {
    const NONE: Self = Self(None);
}

/// The URL's path segments, percent-decoded; empty segments are dropped.
fn segments(url: &Url) -> Vec<String> {
    url.path_segments()
        .map(|segments| {
            segments
                .filter(|segment| !segment.is_empty())
                .map(|segment| {
                    percent_encoding::percent_decode_str(segment)
                        .decode_utf8_lossy()
                        .into_owned()
                })
                .collect()
        })
        .unwrap_or_default()
}

/// The value of query parameter `name`, if the URL has one that is not blank.
fn query(url: &Url, name: &str) -> Option<String> {
    url.query_pairs()
        .find(|(key, _)| key == name)
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// The segment after the first segment equal to `marker`.
fn after<'a>(segments: &'a [String], marker: &str) -> Option<&'a str> {
    segments
        .iter()
        .position(|segment| segment == marker)
        .and_then(|i| segments.get(i + 1))
        .map(String::as_str)
}

/// Whether `s` has the shape of a Jira issue key: a project key (a letter,
/// then letters, digits or underscores), a hyphen and a number.
pub(crate) fn is_issue_key(s: &str) -> bool {
    let Some((project, number)) = s.rsplit_once('-') else {
        return false;
    };
    project.starts_with(|c: char| c.is_ascii_alphabetic())
        && project
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_')
        && is_number(number)
}

/// Whether `s` is a non-empty run of ASCII digits.
fn is_number(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// The issue key in a Jira URL: `/browse/KEY`, `?selectedIssue=KEY`, or
/// `/issues/KEY`.
fn issue_key(url: &Url) -> Result<String, Unfound> {
    let segments = segments(url);
    let candidates = [
        after(&segments, "browse").map(str::to_owned),
        query(url, "selectedIssue"),
        after(&segments, "issues").map(str::to_owned),
    ];
    candidates
        .into_iter()
        .flatten()
        .find(|key| is_issue_key(key))
        .ok_or(Unfound::NONE)
}

/// The content ID in a Confluence URL, of a page (or folder, whiteboard,
/// database or Smart Link) when `page`, of a blog post when `blog`.
fn content_id(url: &Url, page: bool, blog: bool) -> Result<String, Unfound> {
    let segments = segments(url);
    if let Some(code) = tiny_link_code(&segments) {
        return decode_tiny_link(code)
            .map(|id| id.to_string())
            .ok_or(Unfound(Some("the tiny link does not decode")));
    }
    if let Some(id) = query(url, "pageId").filter(|id| is_number(id)) {
        return Ok(id);
    }
    let path = within_space(&segments);
    let page_id = ["pages", "folder", "whiteboard", "database", "embed"]
        .iter()
        .find_map(|marker| id_after(path, marker));
    let blog_id = blog_post_id(path);
    match (page_id, blog_id) {
        (Some(id), _) if page => Ok(id),
        (_, Some(id)) if blog => Ok(id),
        (Some(_), _) => Err(Unfound(Some("it is a page URL, not a blog post's"))),
        (_, Some(_)) => Err(Unfound(Some("it is a blog post URL, not a page's"))),
        (None, None) if segments.first().is_some_and(|s| s == "display") => Err(Unfound(Some(
            "a /display/ link names a page by its title; use its tiny link or ID",
        ))),
        (None, None) => Err(Unfound::NONE),
    }
}

/// The segments after `spaces/<key>`, where a page's or blog post's path
/// goes on, so a space whose key is `pages` or `blog` is not taken for the
/// marker; all of them when there is no `spaces` segment.
fn within_space(segments: &[String]) -> &[String] {
    match segments.iter().position(|segment| segment == "spaces") {
        Some(i) if i + 2 <= segments.len() => &segments[i + 2..],
        _ => segments,
    }
}

/// The numeric ID after `marker`, skipping an `edit-v2` or `edit` segment in
/// between (an editor URL).
fn id_after(segments: &[String], marker: &str) -> Option<String> {
    let i = segments.iter().position(|segment| segment == marker)?;
    let rest = &segments[i + 1..];
    let rest = match rest.first().map(String::as_str) {
        Some("edit-v2" | "edit") => &rest[1..],
        _ => rest,
    };
    rest.first().filter(|id| is_number(id)).cloned()
}

/// The ID in a blog post URL: `/blog/YYYY/MM/DD/<id>`, or `/blog/<id>` and
/// `/blog/edit-v2/<id>`.
fn blog_post_id(segments: &[String]) -> Option<String> {
    let i = segments.iter().position(|segment| segment == "blog")?;
    let rest = &segments[i + 1..];
    let dated = rest.len() >= 4
        && rest[0].len() == 4
        && rest[..3].iter().all(|part| is_number(part))
        && is_number(&rest[3]);
    if dated {
        return Some(rest[3].clone());
    }
    // A date without an ID after it names no post.
    let date_like = rest
        .first()
        .is_some_and(|year| year.len() == 4 && is_number(year))
        && rest.get(1).is_some_and(|month| is_number(month));
    if date_like {
        return None;
    }
    id_after(segments, "blog")
}

/// The code of a tiny link: `/x/<code>` as the URL's last two segments,
/// after only `/wiki` or a Server/Data Center context path (not inside a
/// space's or page's path, where `x` would be a space key or a title).
fn tiny_link_code(segments: &[String]) -> Option<&str> {
    match segments {
        [before @ .., x, code]
            if x == "x"
                && !before
                    .iter()
                    .any(|s| matches!(s.as_str(), "spaces" | "display" | "pages" | "blog")) =>
        {
            Some(code)
        }
        _ => None,
    }
}

/// The content ID a tiny link's code encodes, or `None` if it encodes none.
///
/// Confluence makes the code from the ID's eight little-endian bytes in
/// base64, with `/` as `-`, `+` as `_`, and the padding and trailing `A`s
/// (zero bits) removed; this pads it back and decodes it.
#[must_use]
pub fn decode_tiny_link(code: &str) -> Option<u64> {
    const ENCODED_LEN: usize = 11;
    if code.is_empty()
        || code.len() > ENCODED_LEN
        || !code
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let mut base64: String = code
        .chars()
        .map(|c| match c {
            '-' => '/',
            '_' => '+',
            c => c,
        })
        .collect();
    while base64.len() < ENCODED_LEN {
        base64.push('A');
    }
    base64.push('=');
    let engine = base64::engine::GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        base64::engine::GeneralPurposeConfig::new().with_decode_allow_trailing_bits(true),
    );
    let bytes: [u8; 8] = engine.decode(base64).ok()?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes)).filter(|id| *id != 0)
}

/// The space key in a Confluence URL: `/spaces/KEY`, `/display/KEY`, or
/// `?spaceKey=KEY` or `?key=KEY` on an `.action` URL.
///
/// One with a comma is no space's key, and would be read as two where keys are
/// listed with commas (rust-works/jiraiya#721).
fn space_key(url: &Url) -> Result<String, Unfound> {
    let segments = segments(url);
    let action = segments
        .last()
        .is_some_and(|last| last.ends_with(".action"));
    let from_path = ["spaces", "display"]
        .iter()
        .filter_map(|marker| after(&segments, marker))
        .find(|key| !key.ends_with(".action"))
        .map(str::to_owned);
    from_path
        .or_else(|| query(url, "spaceKey"))
        .or_else(|| action.then(|| query(url, "key")).flatten())
        .filter(|key| !key.contains(','))
        .ok_or(Unfound::NONE)
}

/// The board ID in a Jira URL: `/boards/<id>` or `?rapidView=<id>`.
fn board_id(url: &Url) -> Result<String, Unfound> {
    let segments = segments(url);
    after(&segments, "boards")
        .map(str::to_owned)
        .or_else(|| query(url, "rapidView"))
        .filter(|id| is_number(id))
        .ok_or(Unfound::NONE)
}

/// The board ID in the URL of a board itself: one that [`board_id`] reads,
/// whose path ends at `/boards/<id>` with no query, or a
/// `RapidBoard.jspa?rapidView=<id>` with nothing but the project's key beside
/// it; neither with a fragment.
///
/// A URL of an issue, a report, the backlog or the settings of a board is
/// refused, as is a Confluence URL, so that pasting one does not delete the
/// board.
fn own_board_id(url: &Url) -> Result<String, Unfound> {
    let id = board_id(url)?;
    let segments = segments(url);
    let path: Vec<&str> = segments.iter().map(String::as_str).collect();
    let confluence = path
        .iter()
        .any(|s| matches!(*s, "wiki" | "spaces" | "display"));
    let ends_at_it = match path.as_slice() {
        [.., "boards", last] => *last == id && url.query().is_none(),
        [.., "secure", "RapidBoard.jspa"] => url
            .query_pairs()
            .all(|(name, _)| name == "rapidView" || name == "projectKey"),
        _ => false,
    };
    if ends_at_it && !confluence && url.fragment().is_none() {
        Ok(id)
    } else {
        Err(Unfound(Some(
            "it is not the board's own URL, and only that deletes a board",
        )))
    }
}

/// The sprint ID in a Jira URL: `?sprint=<id>`, or `?sprints=<id>` naming
/// one sprint.
fn sprint_id(url: &Url) -> Result<String, Unfound> {
    query(url, "sprint")
        .or_else(|| query(url, "sprints"))
        .filter(|id| is_number(id))
        .ok_or(Unfound::NONE)
}

/// The saved filter ID in a Jira URL: `?filter=<id>`, or `?filterId=<id>` or
/// `?requestId=<id>` on a `.jspa` URL. The URL's other parameters, such as an
/// unsaved `jql=`, are not read.
fn filter_id(url: &Url) -> Result<String, Unfound> {
    let jspa = segments(url)
        .last()
        .is_some_and(|last| last.ends_with(".jspa"));
    let id = query(url, "filter")
        .or_else(|| jspa.then(|| query(url, "filterId")).flatten())
        .or_else(|| jspa.then(|| query(url, "requestId")).flatten())
        .ok_or(Unfound::NONE)?;
    if is_number(&id) {
        Ok(id)
    } else if id.strip_prefix('-').is_some_and(is_number) {
        Err(Unfound(Some(
            "a negative filter number is one of Jira's built-in searches, not a saved filter",
        )))
    } else {
        Err(Unfound::NONE)
    }
}

/// The dashboard ID in a Jira URL: `/dashboards/<id>` or
/// `?selectPageId=<id>`.
fn dashboard_id(url: &Url) -> Result<String, Unfound> {
    let segments = segments(url);
    after(&segments, "dashboards")
        .map(str::to_owned)
        .or_else(|| query(url, "selectPageId"))
        .filter(|id| is_number(id))
        .ok_or(Unfound::NONE)
}

/// Whether `s` has the shape of a Jira project key: a letter, then letters,
/// digits or underscores.
fn is_project_key(s: &str) -> bool {
    s.starts_with(|c: char| c.is_ascii_alphabetic())
        && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The project key in a Jira URL: `.../projects/KEY`,
/// `/plugins/servlet/project-config/KEY`, `/browse/KEY`, or `?projectKey=KEY`
/// on a `.jspa` URL.
///
/// A `/browse/PROJ-1` URL, which names an issue alone, is not taken for a
/// project's: a moved issue's old key would name the project it left. A URL
/// with the project in its path names that project, whatever it shows there.
fn project_key(url: &Url) -> Result<String, Unfound> {
    let segments = segments(url);
    // A Confluence URL, where `projects` may be a space's key or a title.
    if segments
        .iter()
        .any(|s| matches!(s.as_str(), "wiki" | "spaces" | "display"))
    {
        return Err(Unfound::NONE);
    }
    let browsed = after(&segments, "browse");
    let from_path = browsed
        .or_else(|| after(&segments, "project-config"))
        .or_else(|| after(&segments, "projects"))
        .map(str::to_owned);
    let jspa = segments.last().is_some_and(|last| last.ends_with(".jspa"));
    let key = from_path
        .or_else(|| jspa.then(|| query(url, "projectKey")).flatten())
        .ok_or(Unfound::NONE)?;
    if is_project_key(&key) {
        Ok(key)
    } else if browsed.is_some_and(is_issue_key) {
        Err(Unfound(Some("it is an issue URL, not a project's")))
    } else {
        Err(Unfound::NONE)
    }
}

/// The project key in the URL of a project itself: one that
/// [`project_key`] reads, whose path ends at the key (or at its `summary`
/// page), with no query or fragment.
///
/// A URL of a board, an issue or any other thing in a project is refused, so
/// that pasting one does not delete the whole project.
fn own_project_key(url: &Url) -> Result<String, Unfound> {
    let key = project_key(url)?;
    let segments = segments(url);
    let path: Vec<&str> = segments.iter().map(String::as_str).collect();
    let ends_at_it = matches!(
        path.as_slice(),
        [.., "browse" | "projects" | "project-config", last] if *last == key
    ) || matches!(
        path.as_slice(),
        [.., "projects" | "project-config", named, "summary"] if *named == key
    );
    if ends_at_it && url.query().is_none() && url.fragment().is_none() {
        Ok(key)
    } else {
        Err(Unfound(Some(
            "it is not the project's own URL, and only that deletes a project",
        )))
    }
}

/// The site part of `url` for messages: `<scheme>://host[:port]`.
struct Origin<'a>(&'a Url);

impl fmt::Display for Origin<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0.origin().ascii_serialization())
    }
}

/// Checks that `url` is on `instance_url`, the site requests go to.
///
/// That is the same origin (scheme, host and port, as the `url` crate
/// normalises them) and, for a Server/Data Center instance with a context
/// path, a path under it.
///
/// # Errors
///
/// When `url` is on another site; nothing has been sent at that point.
/// [`offline_reason`] knows this refusal from other errors.
pub fn check_site(url: &Url, instance_url: &str) -> Result<()> {
    let Ok(instance) = Url::parse(instance_url) else {
        bail!("the instance URL `{instance_url}` is not a valid URL");
    };
    let context = instance.path().trim_end_matches('/');
    let under_context = context.is_empty()
        || url.path() == context
        || url
            .path()
            .strip_prefix(context)
            .is_some_and(|rest| rest.starts_with('/'));
    if url.origin() == instance.origin() && under_context {
        return Ok(());
    }
    let place = if url.origin() == instance.origin() {
        "is not under".to_string()
    } else {
        format!("is on {}, not on", Origin(url))
    };
    Err(OtherSite(format!(
        "`{url}` {place} {instance_url}, the site this request goes to; nothing was sent. \
         Choose that site with --instance (an MCP tool call's `instance`), or give the key or \
         ID of an item on this site"
    ))
    .into())
}

/// [`check_site`]'s refusal of a URL on another site.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
struct OtherSite(String);

/// Why a dry run that can go on without the site is doing so: `err`, the
/// failure to get a client for it.
///
/// # Errors
///
/// `err` itself when it is [`check_site`]'s refusal: the command would meet it
/// too, so its dry run fails with it (rust-works/jiraiya#720).
pub fn offline_reason(err: anyhow::Error) -> Result<anyhow::Error> {
    if err.is::<OtherSite>() {
        Err(err)
    } else {
        Ok(err)
    }
}

tokio::task_local! {
    /// The URLs the keys and IDs of the running command or tool call were
    /// taken from.
    static PASTED_URLS: Vec<Url>;
}

/// Runs `future` with `urls` as the URLs its keys and IDs were taken from.
///
/// [`check_pasted_urls`] checks them once the site is known. A task the
/// future spawns does not inherit them, as with the call's selection, so
/// credentials must be loaded before work fans out.
pub async fn with_pasted_urls<F: std::future::Future>(urls: Vec<Url>, future: F) -> F::Output {
    PASTED_URLS.scope(urls, future).await
}

/// Checks every URL [`with_pasted_urls`] holds for this task with
/// [`check_site`] against `instance_url`.
///
/// # Errors
///
/// The first URL on another site.
pub fn check_pasted_urls(instance_url: &str) -> Result<()> {
    PASTED_URLS
        .try_with(|urls| {
            urls.iter()
                .try_for_each(|url| check_site(url, instance_url))
        })
        .unwrap_or(Ok(()))
}

/// Checks the site of the URLs [`with_pasted_urls`] holds for a dry run that
/// reads nothing from it.
///
/// `load` gets a client, which checks them, and is called only when there are
/// URLs to check. It sends nothing.
///
/// # Errors
///
/// A URL on another site than the client's. Any other failure of `load` is
/// left alone, as the dry run needs no client.
pub fn check_unread_pasted_urls<T>(load: impl FnOnce() -> Result<T>) -> Result<()> {
    if PASTED_URLS.try_with(Vec::is_empty).unwrap_or(true) {
        return Ok(());
    }
    match load() {
        Ok(_) => Ok(()),
        Err(err) => offline_reason(err).map(|_| ()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const SITE: &str = "https://example.atlassian.net";

    fn value(kind: RefKind, input: &str) -> String {
        resolve(kind, input).unwrap().value
    }

    fn error(kind: RefKind, input: &str) -> String {
        format!("{:#}", resolve(kind, input).unwrap_err())
    }

    #[test]
    fn a_dry_run_goes_on_past_any_failure_but_another_sites_url() {
        let refusal = check_site(&url("https://other.atlassian.net/browse/PROJ-1"), SITE)
            .unwrap_err()
            .context("loading credentials");
        assert!(offline_reason(refusal).is_err());
        let other = offline_reason(anyhow::anyhow!("no credentials")).unwrap();
        assert_eq!(other.to_string(), "no credentials");
    }

    #[tokio::test]
    async fn a_client_is_got_for_a_dry_run_reading_nothing_only_to_check_urls() {
        let asked = std::cell::Cell::new(0);
        let load = || -> Result<()> {
            asked.set(asked.get() + 1);
            Ok(())
        };
        check_unread_pasted_urls(load).unwrap();
        with_pasted_urls(Vec::new(), async { check_unread_pasted_urls(load) })
            .await
            .unwrap();
        assert_eq!(asked.get(), 0);
        let urls = vec![url("https://other.atlassian.net/browse/PROJ-1")];
        with_pasted_urls(urls, async {
            check_unread_pasted_urls(load).unwrap();
            assert_eq!(asked.get(), 1);
            check_unread_pasted_urls(|| -> Result<()> { bail!("no credentials") }).unwrap();
            let refused = check_unread_pasted_urls(|| check_pasted_urls(SITE)).unwrap_err();
            assert!(refused.to_string().contains("nothing was sent"));
        })
        .await;
    }

    /// The tiny link code Confluence makes for `id`.
    fn encode_tiny_link(id: u64) -> String {
        base64::engine::general_purpose::STANDARD
            .encode(id.to_le_bytes())
            .trim_end_matches('=')
            .trim_end_matches('A')
            .replace('/', "-")
            .replace('+', "_")
    }

    #[test]
    fn bare_values_pass_through_unchanged() {
        for kind in [
            RefKind::Issue,
            RefKind::Page,
            RefKind::BlogPost,
            RefKind::Content,
            RefKind::Space,
            RefKind::Board,
            RefKind::OwnBoard,
            RefKind::Sprint,
            RefKind::Filter,
            RefKind::Project,
            RefKind::OwnProject,
        ] {
            for input in [
                "PROJ-123",
                "123456",
                " padded ",
                "",
                "not a url",
                "ftp://x/y",
            ] {
                let resolved = resolve(kind, input).unwrap();
                assert_eq!(resolved.value, input);
                assert_eq!(resolved.url, None);
            }
        }
    }

    #[test]
    fn is_url_needs_an_http_scheme_in_any_case() {
        assert!(is_url("https://example.atlassian.net/browse/PROJ-1"));
        assert!(is_url("HTTP://host/x"));
        assert!(is_url("  https://host/x"));
        assert!(!is_url("example.atlassian.net/browse/PROJ-1"));
        assert!(!is_url("PROJ-1"));
        assert!(!is_url("htt"));
    }

    #[test]
    fn issue_urls_resolve_to_the_key() {
        for url in [
            "https://example.atlassian.net/browse/PROJ-123",
            "https://example.atlassian.net/browse/PROJ-123?focusedCommentId=10001",
            "https://example.atlassian.net/browse/PROJ-123#comment",
            "https://example.atlassian.net/browse/PROJ-123/",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/1?selectedIssue=PROJ-123",
            "https://example.atlassian.net/issues/?jql=project%3DPROJ&selectedIssue=PROJ-123",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/issues/PROJ-123",
            "https://jira.example.com/jira/browse/PROJ-123",
        ] {
            let resolved = resolve(RefKind::Issue, url).unwrap();
            assert_eq!(resolved.value, "PROJ-123", "{url}");
            assert_eq!(resolved.url.unwrap().as_str(), Url::parse(url).unwrap().as_str());
        }
        assert_eq!(
            value(
                RefKind::Issue,
                "https://example.atlassian.net/browse/AB_2-7"
            ),
            "AB_2-7"
        );
    }

    #[test]
    fn an_issue_url_without_a_key_is_refused() {
        for url in [
            "https://example.atlassian.net/browse/",
            "https://example.atlassian.net/browse/PROJ",
            "https://example.atlassian.net/browse/123",
            "https://example.atlassian.net/browse/PROJ-",
            "https://example.atlassian.net/browse/1PROJ-2",
            "https://example.atlassian.net/browse/PR-OJ-2x",
            "https://example.atlassian.net/jira/your-work",
            "https://example.atlassian.net/issues/?selectedIssue=",
        ] {
            let message = error(RefKind::Issue, url);
            assert!(message.contains("names no issue key"), "{url}: {message}");
            assert!(message.contains("/browse/PROJ-123"), "{message}");
        }
    }

    #[test]
    fn page_urls_resolve_to_the_page_id() {
        for url in [
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456/Title",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456/Title+With+Words?focusedCommentId=1",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/edit-v2/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/edit/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/folder/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/whiteboard/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/database/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/embed/123456",
            "https://example.atlassian.net/wiki/spaces/whiteboard/whiteboard/123456",
            "https://example.atlassian.net/wiki/spaces/database/database/123456",
            "https://example.atlassian.net/wiki/spaces/embed/embed/123456",
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123456",
            "https://confluence.example.com/pages/viewpage.action?pageId=123456",
            "https://example.atlassian.net/wiki/spaces/~5f00/pages/123456/Mine",
            "https://example.atlassian.net/wiki/spaces/pages/pages/123456/Title",
            "https://example.atlassian.net/wiki/spaces/folder/folder/123456",
        ] {
            assert_eq!(value(RefKind::Page, url), "123456", "{url}");
            assert_eq!(value(RefKind::Content, url), "123456", "{url}");
        }
    }

    #[test]
    fn blog_post_urls_resolve_to_the_blog_post_id() {
        for url in [
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/2026/01/31/123456/Title",
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/2026/01/31/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/edit-v2/123456",
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/123456",
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=123456",
            "https://example.atlassian.net/wiki/spaces/blog/blog/2026/01/31/123456/Title",
        ] {
            assert_eq!(value(RefKind::BlogPost, url), "123456", "{url}");
            assert_eq!(value(RefKind::Content, url), "123456", "{url}");
        }
    }

    #[test]
    fn a_page_url_is_not_a_blog_post_and_the_reverse() {
        let message = error(
            RefKind::BlogPost,
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456/Title",
        );
        assert!(message.contains("it is a page URL"), "{message}");
        let message = error(
            RefKind::Page,
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/2026/01/31/123456/Title",
        );
        assert!(message.contains("it is a blog post URL"), "{message}");
    }

    #[test]
    fn a_confluence_url_without_an_id_is_refused() {
        for url in [
            "https://example.atlassian.net/wiki/spaces/SPACE/overview",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/Title",
            "https://example.atlassian.net/wiki/spaces/SPACE/blog/2026/01/31",
            "https://example.atlassian.net/wiki/pages/viewpage.action?pageId=abc",
            "https://example.atlassian.net/wiki/home",
            "https://example.atlassian.net/wiki/spaces/x/overview",
        ] {
            for kind in [RefKind::Page, RefKind::BlogPost, RefKind::Content] {
                let message = error(kind, url);
                assert!(message.contains("names no"), "{url}: {message}");
                assert!(message.contains("tiny link"), "{message}");
            }
        }
        let message = error(
            RefKind::Page,
            "https://confluence.example.com/display/SPACE/Title",
        );
        assert!(message.contains("by its title"), "{message}");
    }

    #[test]
    fn tiny_links_decode_to_the_content_id() {
        for id in [1, 65_538, 123_456, 98_765_432, 4_294_967_296, u64::MAX] {
            let code = encode_tiny_link(id);
            assert_eq!(decode_tiny_link(&code), Some(id), "{code}");
            for kind in [RefKind::Page, RefKind::BlogPost, RefKind::Content] {
                let url = format!("{SITE}/wiki/x/{code}");
                assert_eq!(value(kind, &url), id.to_string(), "{url}");
                // Server/Data Center tiny links have no `/wiki`.
                let url = format!("https://confluence.example.com/x/{code}");
                assert_eq!(value(kind, &url), id.to_string(), "{url}");
            }
        }
        // The documented example: 65538 is `AgAB`.
        assert_eq!(decode_tiny_link("AgAB"), Some(65_538));
        // `-` and `_` stand for `/` and `+`.
        assert_eq!(encode_tiny_link(0xff_fb), "_-8");
        assert_eq!(decode_tiny_link("_-8"), Some(0xff_fb));
    }

    #[test]
    fn a_tiny_link_that_does_not_decode_is_refused() {
        for code in ["", "A", "AAAA", "abc$", "ABCDEFGHIJKL", "has.dot"] {
            assert_eq!(decode_tiny_link(code), None, "{code}");
        }
        let message = error(RefKind::Page, "https://example.atlassian.net/wiki/x/AAAA");
        assert!(message.contains("does not decode"), "{message}");
    }

    #[test]
    fn space_urls_resolve_to_the_space_key() {
        for url in [
            "https://example.atlassian.net/wiki/spaces/SPACE",
            "https://example.atlassian.net/wiki/spaces/SPACE/overview",
            "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456/Title",
            "https://confluence.example.com/display/SPACE/Title",
            "https://confluence.example.com/spaces/viewspace.action?key=SPACE",
            "https://confluence.example.com/pages/listpages.action?spaceKey=SPACE",
        ] {
            assert_eq!(value(RefKind::Space, url), "SPACE", "{url}");
        }
        assert_eq!(
            value(
                RefKind::Space,
                "https://example.atlassian.net/wiki/spaces/%7E5f00/overview"
            ),
            "~5f00"
        );
        let message = error(RefKind::Space, "https://example.atlassian.net/wiki/home");
        assert!(message.contains("names no space key"), "{message}");
        let message = error(
            RefKind::Space,
            "https://confluence.example.com/spaces/viewspace.action",
        );
        assert!(message.contains("names no space key"), "{message}");
    }

    #[test]
    fn a_url_of_the_board_itself_names_it() {
        for url in [
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/boards/42/",
            "https://example.atlassian.net/jira/people/abc/boards/42",
            "https://example.atlassian.net/secure/RapidBoard.jspa?rapidView=42",
            "https://jira.example.com/jira/secure/RapidBoard.jspa?rapidView=42&projectKey=PROJ",
        ] {
            assert_eq!(value(RefKind::OwnBoard, url), "42", "{url}");
        }
    }

    #[test]
    fn a_url_of_something_on_a_board_does_not_name_it_for_a_delete() {
        const SITE: &str = "https://example.atlassian.net";
        for path in [
            "/jira/software/projects/PROJ/boards/42?selectedIssue=PROJ-1",
            "/jira/software/projects/PROJ/boards/42/backlog",
            "/jira/software/c/projects/PROJ/boards/42/reports/burndown",
            "/jira/software/c/projects/PROJ/boards/42/settings",
            "/jira/software/projects/PROJ/boards/42#settings",
            "/secure/RapidBoard.jspa?rapidView=42&selectedIssue=PROJ-1",
            "/secure/RapidBoard.jspa?rapidView=42&view=reporting",
            "/secure/RapidView.jspa?rapidView=42&tab=columns",
            "/wiki/spaces/SPACE/boards/42",
            "/wiki/secure/RapidBoard.jspa?rapidView=42",
            "/issues/?jql=a&rapidView=42",
        ] {
            let url = format!("{SITE}{path}");
            let message = error(RefKind::OwnBoard, &url);
            assert!(
                message.contains("not the board's own URL"),
                "{url}: {message}"
            );
        }
        let message = error(RefKind::OwnBoard, &format!("{SITE}/browse/PROJ-1"));
        assert!(message.contains("names no board ID"), "{message}");
    }

    #[test]
    fn board_and_sprint_urls_resolve_to_their_ids() {
        for url in [
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/boards/42/backlog",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42?sprint=17",
            "https://jira.example.com/secure/RapidBoard.jspa?rapidView=42&sprint=17",
        ] {
            assert_eq!(value(RefKind::Board, url), "42", "{url}");
        }
        for url in [
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42?sprint=17",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/boards/42/reports/sprint-retrospective?sprint=17",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42/backlog?sprints=17",
        ] {
            assert_eq!(value(RefKind::Sprint, url), "17", "{url}");
        }
        for (kind, url) in [
            (
                RefKind::Board,
                "https://example.atlassian.net/jira/software/projects/PROJ/boards/x",
            ),
            (
                RefKind::Board,
                "https://example.atlassian.net/browse/PROJ-1",
            ),
            (
                RefKind::Sprint,
                "https://example.atlassian.net/jira/software/projects/PROJ/boards/42",
            ),
            (
                RefKind::Sprint,
                "https://example.atlassian.net/jira/x?sprints=17,18",
            ),
        ] {
            let message = error(kind, url);
            assert!(message.contains("names no"), "{url}: {message}");
        }
    }

    #[test]
    fn filter_urls_resolve_to_the_filter_id() {
        for url in [
            "https://example.atlassian.net/issues/?filter=10000",
            "https://example.atlassian.net/issues?filter=10000",
            "https://example.atlassian.net/issues/?filter=10000&jql=project%3DPROJ",
            "https://example.atlassian.net/browse/PROJ-1?filter=10000",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/issues/?filter=10000",
            "https://jira.example.com/jira/issues/?filter=10000",
            "https://jira.example.com/secure/IssueNavigator.jspa?mode=hide&requestId=10000",
            "https://jira.example.com/secure/EditFilter!default.jspa?filterId=10000",
        ] {
            assert_eq!(value(RefKind::Filter, url), "10000", "{url}");
        }
    }

    #[test]
    fn a_url_without_a_saved_filter_is_refused() {
        for url in [
            "https://example.atlassian.net/issues/",
            "https://example.atlassian.net/issues/?jql=project%3DPROJ",
            "https://example.atlassian.net/issues/?filter=",
            "https://example.atlassian.net/issues/?filter=mine",
            "https://example.atlassian.net/issues/?filter=-",
            "https://example.atlassian.net/jira/filters",
            // Read on a `.jspa` URL alone.
            "https://example.atlassian.net/issues/?filterId=10000",
            "https://example.atlassian.net/issues/?requestId=10000",
        ] {
            let message = error(RefKind::Filter, url);
            assert!(message.contains("names no filter ID;"), "{url}: {message}");
            assert!(message.contains("/issues/?filter=10000"), "{message}");
        }
        let message = error(
            RefKind::Filter,
            "https://example.atlassian.net/issues/?filter=-4",
        );
        assert!(message.contains("built-in searches"), "{message}");
    }

    #[test]
    fn project_urls_resolve_to_the_project_key() {
        for url in [
            "https://example.atlassian.net/jira/software/projects/PROJ",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42",
            "https://example.atlassian.net/jira/software/c/projects/PROJ/boards/42/backlog",
            "https://example.atlassian.net/jira/software/projects/PROJ/list?filter=text",
            "https://example.atlassian.net/jira/core/projects/PROJ/board",
            "https://example.atlassian.net/jira/servicedesk/projects/PROJ/queues/custom/3",
            "https://example.atlassian.net/jira/polaris/projects/PROJ/ideas",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/1?selectedIssue=OTHER-1",
            "https://example.atlassian.net/projects/PROJ",
            "https://example.atlassian.net/projects/PROJ/summary",
            "https://example.atlassian.net/projects/PROJ/issues/PROJ-1",
            "https://example.atlassian.net/browse/PROJ",
            "https://example.atlassian.net/browse/PROJ/",
            "https://example.atlassian.net/plugins/servlet/project-config/PROJ/summary",
            "https://jira.example.com/jira/projects/PROJ",
            "https://jira.example.com/secure/RapidBoard.jspa?rapidView=42&projectKey=PROJ",
        ] {
            assert_eq!(value(RefKind::Project, url), "PROJ", "{url}");
        }
        assert_eq!(
            value(
                RefKind::Project,
                "https://example.atlassian.net/browse/AB_2"
            ),
            "AB_2"
        );
    }

    #[test]
    fn a_url_of_the_project_itself_names_it() {
        for url in [
            "https://example.atlassian.net/browse/PROJ",
            "https://example.atlassian.net/browse/PROJ/",
            "https://example.atlassian.net/projects/PROJ",
            "https://example.atlassian.net/projects/PROJ/summary",
            "https://example.atlassian.net/jira/software/c/projects/PROJ",
            "https://example.atlassian.net/jira/software/projects/PROJ/summary",
            "https://example.atlassian.net/plugins/servlet/project-config/PROJ",
            "https://example.atlassian.net/plugins/servlet/project-config/PROJ/summary",
            "https://jira.example.com/jira/projects/PROJ",
        ] {
            assert_eq!(value(RefKind::OwnProject, url), "PROJ", "{url}");
        }
    }

    #[test]
    fn a_url_of_something_in_a_project_does_not_name_it_for_a_delete() {
        for url in [
            "https://example.atlassian.net/projects/PROJ/issues/PROJ-1",
            "https://example.atlassian.net/jira/software/projects/PROJ/issues",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/42",
            "https://example.atlassian.net/jira/software/projects/PROJ/boards/1?selectedIssue=PROJ-1",
            "https://example.atlassian.net/jira/servicedesk/projects/PROJ/queues/custom/3",
            "https://example.atlassian.net/plugins/servlet/project-config/PROJ/roles",
            "https://example.atlassian.net/browse/PROJ?selectedIssue=PROJ-1",
            "https://example.atlassian.net/projects/PROJ#issues",
            "https://jira.example.com/secure/RapidBoard.jspa?rapidView=42&projectKey=PROJ",
        ] {
            let message = error(RefKind::OwnProject, url);
            assert!(
                message.contains("not the project's own URL"),
                "{url}: {message}"
            );
        }
        let message = error(
            RefKind::OwnProject,
            "https://example.atlassian.net/browse/PROJ-123",
        );
        assert!(message.contains("it is an issue URL"), "{message}");
    }

    #[test]
    fn a_url_without_a_project_is_refused() {
        for url in [
            "https://example.atlassian.net/jira/projects",
            "https://example.atlassian.net/jira/your-work",
            "https://example.atlassian.net/projects/10000",
            "https://example.atlassian.net/browse/",
            "https://example.atlassian.net/issues/?jql=project%3DPROJ",
            "https://example.atlassian.net/issues/?projectKey=PROJ",
            "https://jira.example.com/secure/RapidBoard.jspa?rapidView=42",
            // Confluence, where `projects` is a space's key or a page's title.
            "https://example.atlassian.net/wiki/spaces/projects/overview",
            "https://example.atlassian.net/wiki/spaces/S/pages/12/projects/PROJ",
            "https://confluence.example.com/display/projects/PROJ",
        ] {
            let message = error(RefKind::Project, url);
            assert!(
                message.contains("names no project key;"),
                "{url}: {message}"
            );
            assert!(message.contains("/browse/PROJ"), "{message}");
        }
        let message = error(
            RefKind::Project,
            "https://example.atlassian.net/browse/PROJ-123",
        );
        assert!(message.contains("it is an issue URL"), "{message}");
    }

    #[test]
    fn a_url_that_does_not_parse_is_refused() {
        for url in ["https://", "https:// /browse/PROJ-1", "http://[::1/x"] {
            let message = error(RefKind::Issue, url);
            assert!(message.contains("is not a valid URL"), "{url}: {message}");
        }
    }

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn a_url_on_the_instance_passes_the_site_check() {
        for (link, instance) in [
            ("https://example.atlassian.net/browse/PROJ-1", SITE),
            (
                "https://example.atlassian.net/browse/PROJ-1",
                "https://example.atlassian.net/",
            ),
            ("https://EXAMPLE.atlassian.net:443/browse/PROJ-1", SITE),
            ("https://example.atlassian.net/wiki/x/AgAB", SITE),
            (
                "https://host.example/jira/browse/PROJ-1",
                "https://host.example/jira",
            ),
            ("https://host.example/jira", "https://host.example/jira/"),
            (
                "http://127.0.0.1:8080/browse/PROJ-1",
                "http://127.0.0.1:8080",
            ),
        ] {
            check_site(&url(link), instance).unwrap();
        }
    }

    #[test]
    fn a_url_on_another_site_fails_the_site_check() {
        for (link, instance) in [
            ("https://other.atlassian.net/browse/PROJ-1", SITE),
            (
                "https://example.atlassian.net.evil.example/browse/PROJ-1",
                SITE,
            ),
            (
                "https://example.atlassian.net@evil.example/browse/PROJ-1",
                SITE,
            ),
            ("http://example.atlassian.net/browse/PROJ-1", SITE),
            ("https://example.atlassian.net:8443/browse/PROJ-1", SITE),
            (
                "https://host.example/jira2/browse/PROJ-1",
                "https://host.example/jira",
            ),
            (
                "https://host.example/browse/PROJ-1",
                "https://host.example/jira",
            ),
        ] {
            let message = format!("{:#}", check_site(&url(link), instance).unwrap_err());
            assert!(message.contains("nothing was sent"), "{link}: {message}");
            assert!(message.contains("--instance"), "{message}");
        }
        // Another host is named by its origin alone.
        let message = format!(
            "{:#}",
            check_site(&url("https://other.atlassian.net/browse/PROJ-1"), SITE).unwrap_err()
        );
        assert!(
            message.contains("is on https://other.atlassian.net, not on"),
            "{message}"
        );
        let message = format!("{:#}", check_site(&url(SITE), "not a url").unwrap_err());
        assert!(message.contains("is not a valid URL"), "{message}");
    }

    #[tokio::test]
    async fn the_pasted_urls_of_a_call_are_checked_against_its_site() {
        // Outside a scope there is nothing to check.
        check_pasted_urls(SITE).unwrap();
        let urls = vec![
            url("https://example.atlassian.net/browse/PROJ-1"),
            url("https://other.atlassian.net/browse/PROJ-2"),
        ];
        let result = with_pasted_urls(urls, async { check_pasted_urls(SITE) }).await;
        let message = format!("{:#}", result.unwrap_err());
        assert!(message.contains("other.atlassian.net"), "{message}");
        with_pasted_urls(
            vec![url("https://example.atlassian.net/browse/PROJ-1")],
            async {
                check_pasted_urls(SITE).unwrap();
            },
        )
        .await;
    }

    #[test]
    fn resolves_dashboard_urls() {
        for (input, expected) in [
            ("10000", "10000"),
            (
                "https://example.atlassian.net/jira/dashboards/10000",
                "10000",
            ),
            (
                "https://example.atlassian.net/jira/dashboards/10000?something=1",
                "10000",
            ),
            (
                "https://example.atlassian.net/secure/Dashboard.jspa?selectPageId=10001",
                "10001",
            ),
        ] {
            let resolved = resolve(RefKind::Dashboard, input).unwrap();
            assert_eq!(resolved.value, expected, "{input}");
            assert_eq!(resolved.url.is_some(), is_url(input), "{input}");
        }
        for bad in [
            "https://example.atlassian.net/jira/dashboards/not-a-number",
            "https://example.atlassian.net/secure/Dashboard.jspa?selectPageId=abc",
            "https://example.atlassian.net/browse/PROJ-1",
        ] {
            let message = format!("{:#}", resolve(RefKind::Dashboard, bad).unwrap_err());
            assert!(
                message.contains("names no dashboard ID"),
                "{bad}: {message}"
            );
            assert!(
                message.contains("/jira/dashboards/10000"),
                "{bad}: {message}"
            );
        }
    }
}
