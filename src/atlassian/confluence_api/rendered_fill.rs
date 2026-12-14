//! Fills in, in the rendered HTML of a page or blog post, what Confluence
//! leaves to the browser (rust-works/jiraiya#569): the summary and status of a
//! Jira issue macro, and the pages of a page tree macro.
//!
//! The step is HTML to HTML, so that whatever shows a rendered view can use
//! it. Each macro it handles is replaced by generated HTML, of the class
//! [`FILLED_CLASS`], that says jiraiya added it, or why it did not. A read
//! never fails for want of it, and what it asks for is bounded
//! ([`FillLimits`]).
//!
//! Macro parameters come from page authors and are not trusted:
//!
//! - Nothing is requested from an address in the page. Every request goes to
//!   the site the client is signed in to.
//! - Only a key with the shape of an issue key is looked up, and only when the
//!   macro's link goes to that key on that site.
//! - Only a number is taken as a page tree's root. Confluence resolves the
//!   root the macro names, so no page title is looked up.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::ops::Range;
use std::time::Duration;

use anyhow::{Context, Result};
use html5gum::{DefaultEmitter, Token, Tokenizer};
use serde::Deserialize;
use tokio::time::error::Elapsed;
use tokio::time::Instant;
use tracing::debug;
use url::Url;

use super::{ConfluenceApi, ConfluenceListing};
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::confluence_rendered::RenderedContent;
use crate::atlassian::error::AtlassianError;
use crate::atlassian::jira_bulk_read::{BulkOutcome, ASKED_AGAIN_FAILED, NOT_RETURNED};
use crate::atlassian::jira_types::JiraIssueEnvelope;
use crate::atlassian::pasted_url::is_issue_key;
use crate::atlassian::rendered_html::{sanitize, shows_a_tree, Limits};
use crate::atlassian::request_url::path_segment;

/// The class of the HTML this step writes.
pub(crate) const FILLED_CLASS: &str = "jiraiya-filled";

/// The levels below its root that a page tree is listed to: the most the
/// descendants endpoint takes.
const TREE_DEPTH: u32 = 10;

/// The most pages of a descendants listing read for one root.
const TREE_REQUESTS: usize = 4;

/// The longest issue key looked up.
const MAX_KEY_BYTES: usize = 64;

/// How much one read fills in.
#[derive(Debug, Clone, Copy)]
struct FillLimits {
    /// Whether Jira may be read at all.
    read_jira: bool,
    /// Distinct issue keys looked up.
    issues: usize,
    /// Entries listed, over all the page trees.
    tree_entries: usize,
    /// Distinct page tree roots listed.
    trees: usize,
    /// How long the lookups may take altogether.
    time: Duration,
}

impl Default for FillLimits {
    fn default() -> Self {
        Self {
            read_jira: true,
            issues: 100,
            tree_entries: 200,
            trees: 5,
            time: Duration::from_secs(20),
        }
    }
}

// ── finding the macros ─────────────────────────────────────────────────────

/// A macro that is left to the browser, and where it is in the HTML.
#[derive(Debug, PartialEq, Eq)]
struct Found {
    range: Range<usize>,
    wanted: Wanted,
}

/// What a macro is missing.
#[derive(Debug, PartialEq, Eq)]
enum Wanted {
    /// The details of the issue `key`, which `href` links to.
    Issue { key: String, href: Option<String> },
    /// The pages of a page tree.
    Tree { root: TreeRoot, order: TreeOrder },
}

/// What a page tree starts from.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TreeRoot {
    /// The pages below this one.
    Page(String),
    /// Every page of the space.
    Space,
}

/// The order of a page tree's siblings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TreeOrder {
    by_title: bool,
    reverse: bool,
}

/// The element being read for a macro.
struct Capture {
    name: String,
    /// How many elements of its name are open inside it.
    depth: usize,
    start: usize,
    kind: Kind,
}

enum Kind {
    Issue(IssueSpan),
    /// The hidden inputs of a page tree, which say what it shows.
    Tree(HashMap<String, String>),
}

/// What a single-issue macro's element holds, which says whether Confluence
/// left it to the browser.
struct IssueSpan {
    key: String,
    href: Option<String>,
    /// Its text, without that of a `style` or a `script`.
    text: String,
    /// Whether it holds the loading text of the browser's lookup.
    placeholder: bool,
    /// The `style` or `script` being read.
    skipping: Option<String>,
}

impl IssueSpan {
    fn new(key: String) -> Self {
        Self {
            key,
            href: None,
            text: String::new(),
            placeholder: false,
            skipping: None,
        }
    }

    /// Whether the macro holds nothing Confluence filled in: its loading
    /// text, or its key and no more. Anything else, an issue's details or an
    /// error, is the page's content and stays.
    fn is_left_to_the_browser(&self) -> bool {
        self.placeholder || self.text.trim().eq_ignore_ascii_case(&self.key)
    }
}

/// Finds the macros of `html` that are left to the browser. A Jira macro or a
/// page tree that Confluence filled in, or reported an error for, is not
/// among them.
fn scan(html: &str) -> Vec<Found> {
    let mut emitter = DefaultEmitter::<usize>::new_with_span();
    emitter.naively_switch_states(true);
    let tokenizer = Tokenizer::new_with_emitter(html, emitter);

    let mut found = Vec::new();
    let mut capture: Option<Capture> = None;
    for Ok(token) in tokenizer {
        match token {
            Token::StartTag(tag) => {
                let name = String::from_utf8_lossy(&tag.name).into_owned();
                let attribute = |wanted: &str| {
                    let value = tag.attributes.get(wanted.as_bytes())?;
                    Some(sanitize(&String::from_utf8_lossy(value)))
                };
                let classes = attribute("class").unwrap_or_default();
                let has_class =
                    |wanted: &str| classes.split_ascii_whitespace().any(|c| c == wanted);

                let Some(open) = &mut capture else {
                    if tag.self_closing {
                        continue;
                    }
                    // Only these hold a macro, and either has an end tag.
                    if name != "span" && name != "div" {
                        continue;
                    }
                    let kind = if has_class("confluence-jim-macro") {
                        attribute("data-jira-key").map(|key| Kind::Issue(IssueSpan::new(key)))
                    } else {
                        (name == "div" && has_class("plugin_pagetree"))
                            .then(|| Kind::Tree(HashMap::new()))
                    };
                    capture = kind.map(|kind| Capture {
                        name,
                        depth: 0,
                        start: tag.span.start,
                        kind,
                    });
                    continue;
                };
                if name == open.name && !tag.self_closing {
                    open.depth += 1;
                }
                let filled = match &mut open.kind {
                    Kind::Issue(span) => {
                        if name == "a" && span.href.is_none() {
                            span.href = attribute("href");
                        }
                        span.placeholder |= has_class("issue-placeholder");
                        if (name == "style" || name == "script") && !tag.self_closing {
                            span.skipping = Some(name);
                        }
                        false
                    }
                    Kind::Tree(inputs) => {
                        if name == "input" {
                            if let (Some(key), Some(value)) =
                                (attribute("name"), attribute("value"))
                            {
                                inputs.insert(key, value);
                            }
                        }
                        shows_a_tree(&name, attribute("href").as_deref(), Some(&classes))
                    }
                };
                if filled {
                    capture = None;
                }
            }
            Token::String(text) => {
                if let Some(Capture {
                    kind: Kind::Issue(span),
                    ..
                }) = &mut capture
                {
                    if span.skipping.is_none() {
                        span.text.push_str(&String::from_utf8_lossy(&text));
                    }
                }
            }
            Token::EndTag(tag) => {
                let Some(open) = &mut capture else {
                    continue;
                };
                if let Kind::Issue(span) = &mut open.kind {
                    span.skipping
                        .take_if(|skipped| skipped.as_bytes() == &tag.name[..]);
                }
                if open.name.as_bytes() != &tag.name[..] {
                    continue;
                }
                if open.depth > 0 {
                    open.depth -= 1;
                    continue;
                }
                let Some(Capture { start, kind, .. }) = capture.take() else {
                    continue;
                };
                let wanted = match kind {
                    Kind::Issue(span) => span.is_left_to_the_browser().then_some(Wanted::Issue {
                        key: span.key,
                        href: span.href,
                    }),
                    Kind::Tree(inputs) => tree(&inputs),
                };
                if let Some(wanted) = wanted {
                    found.push(Found {
                        range: start..tag.span.end,
                        wanted,
                    });
                }
            }
            _ => {}
        }
    }
    found
}

/// The page tree the hidden inputs of its macro describe, when they do.
fn tree(inputs: &HashMap<String, String>) -> Option<Wanted> {
    let root = if inputs.get("noRoot").is_some_and(|value| value == "true") {
        TreeRoot::Space
    } else {
        let id = inputs.get("rootPageId")?;
        if !is_content_id(id) {
            return None;
        }
        TreeRoot::Page(id.clone())
    };
    let query = inputs
        .get("treeRequestId")
        .and_then(|address| address.split_once('?'))
        .map(|(_, query)| query)
        .unwrap_or_default();
    let mut order = TreeOrder {
        by_title: false,
        reverse: false,
    };
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match (key.as_ref(), value.as_ref()) {
            ("sort", "natural" | "bitwise") => order.by_title = true,
            ("reverse", "true") => order.reverse = true,
            _ => {}
        }
    }
    Some(Wanted::Tree { root, order })
}

/// Whether `id` is the number of a piece of content.
fn is_content_id(id: &str) -> bool {
    (1..=20).contains(&id.len()) && id != "0" && id.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `href` is the address of issue `key` on `site`.
fn is_on_site(href: &str, key: &str, site: &Url) -> bool {
    site.join(href).is_ok_and(|url| {
        url.origin() == site.origin()
            && url
                .path()
                .strip_prefix("/browse/")
                .is_some_and(|linked| linked.eq_ignore_ascii_case(key))
    })
}

// ── looking them up ────────────────────────────────────────────────────────

/// What is shown of an issue.
struct Issue {
    key: String,
    summary: String,
    status: String,
}

impl Issue {
    fn new(envelope: &JiraIssueEnvelope) -> Self {
        let text = |value: Option<&serde_json::Value>| {
            value
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default()
                .to_string()
        };
        Self {
            key: envelope.key.clone(),
            summary: text(envelope.fields.get("summary")),
            status: text(
                envelope
                    .fields
                    .get("status")
                    .and_then(|status| status.get("name")),
            ),
        }
    }
}

/// What was found for each key looked up, by the key in upper case, or why
/// it was not.
type Issues = HashMap<String, Result<Issue, String>>;

/// Why a lookup that failed with `error` filled in nothing. It holds nothing
/// the site sent but a status code.
fn why_not(error: &anyhow::Error, product: &str) -> String {
    debug!(error = format!("{error:#}"), "Could not fill in a macro");
    match error.downcast_ref::<AtlassianError>() {
        Some(AtlassianError::ApiRequestFailed { status, .. }) => {
            format!("{product} refused the request (HTTP {status})")
        }
        Some(AtlassianError::CredentialsRejected { status, .. }) => {
            format!("{product} rejected the credentials (HTTP {status})")
        }
        Some(AtlassianError::OAuthScopeMismatch(_)) => {
            format!("this OAuth login lacks a {product} scope that the lookup needs")
        }
        _ => format!("the {product} request failed"),
    }
}

/// Why a lookup that ran out of `time` filled in nothing.
fn timed_out(product: &str, time: Duration) -> String {
    format!("{product} did not answer within {} s", time.as_secs())
}

/// Reads the summary and status of `keys` in one bulk read.
async fn look_up_issues(
    client: &AtlassianClient,
    keys: &[String],
    deadline: Instant,
    time: Duration,
) -> Issues {
    if keys.is_empty() {
        return Issues::new();
    }
    let fields = ["summary".to_string(), "status".to_string()];
    let read = client.bulk_fetch_issue_envelopes_until(keys, &fields, Some(deadline));
    let failed = |why: String| {
        keys.iter()
            .map(|key| (key.clone(), Err(why.clone())))
            .collect()
    };
    match read.await {
        Err(error) if error.is::<Elapsed>() => failed(timed_out("Jira", time)),
        Err(error) => failed(why_not(&error, "Jira")),
        // The entries for the keys asked for come first, in their order.
        Ok(entries) => keys
            .iter()
            .zip(entries)
            .map(|(key, entry)| {
                let issue = match entry.outcome {
                    BulkOutcome::Read(envelope) => Ok(Issue::new(&envelope)),
                    // It may have moved, and finding out was cut short.
                    BulkOutcome::Failed(why) if why.contains(ASKED_AGAIN_FAILED) => Err(format!(
                        "Jira returned no issue under this key, and whether it has moved could \
                         not be found out within {} s or the request failed",
                        time.as_secs()
                    )),
                    BulkOutcome::Failed(why) if why.starts_with(NOT_RETURNED) => {
                        Err(NOT_RETURNED.to_string())
                    }
                    BulkOutcome::Failed(_) => Err("Jira could not read it".to_string()),
                };
                (key.clone(), issue)
            })
            .collect(),
    }
}

/// An entry of a descendants listing.
#[derive(Deserialize)]
struct Descendant {
    id: String,
    #[serde(default)]
    title: String,
    #[serde(rename = "type", default)]
    content_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(rename = "parentId", default)]
    parent_id: Option<String>,
    #[serde(rename = "childPosition", default)]
    child_position: Option<i64>,
}

/// The pages below a root.
struct Listing {
    entries: Vec<Descendant>,
    /// Whether there are more than were read.
    more: bool,
}

impl ConfluenceApi {
    /// Lists up to `most` current pages, folders and the like below page
    /// `id`, to [`TREE_DEPTH`] levels, a parent ahead of its children.
    async fn list_descendants(&self, id: &str, most: usize) -> Result<Listing> {
        let mut url = format!(
            "{}/wiki/api/v2/pages/{}/descendants?depth={TREE_DEPTH}&limit=250",
            self.client.instance_url(),
            path_segment("page ID", id)?
        );
        let mut entries: Vec<Descendant> = Vec::new();
        for _ in 0..TREE_REQUESTS {
            let response = self
                .client
                .get_json(&url)
                .await
                .context("Failed to fetch descendant pages")?;
            let listing: ConfluenceListing<Descendant> = AtlassianClient::ensure_success(response)
                .await?
                .json()
                .await
                .context("Failed to parse the descendant pages response")?;
            entries.extend(listing.results.into_iter().filter(|entry| {
                entry
                    .status
                    .as_deref()
                    .is_none_or(|status| status == "current")
            }));
            let next = listing.links.and_then(|links| links.next);
            if entries.len() > most || next.is_none() {
                let more = entries.len() > most || next.is_some();
                entries.truncate(most);
                return Ok(Listing { entries, more });
            }
            if let Some(next) = next {
                url = self.client.confluence_rest_next_url(&next);
            }
        }
        Ok(Listing {
            entries,
            more: true,
        })
    }

    /// Lists each of the first [`FillLimits::trees`] distinct roots in
    /// `roots`.
    async fn look_up_trees(
        &self,
        roots: &[String],
        limits: FillLimits,
        deadline: Instant,
    ) -> HashMap<String, Result<Listing, String>> {
        let mut listings = HashMap::new();
        for id in roots {
            if listings.contains_key(id) {
                continue;
            }
            let listing = if listings.len() >= limits.trees {
                Err(format!(
                    "only the first {} page tree roots of a page are listed",
                    limits.trees
                ))
            } else {
                let read = self.list_descendants(id, limits.tree_entries);
                match tokio::time::timeout_at(deadline, read).await {
                    Err(_) => Err(timed_out("Confluence", limits.time)),
                    Ok(Err(error)) => Err(why_not(&error, "Confluence")),
                    Ok(Ok(listing)) => Ok(listing),
                }
            };
            listings.insert(id.clone(), listing);
        }
        listings
    }

    /// Fills in what Confluence left to the browser in the rendered view
    /// `content`: the summary and status of Jira issue macros, and the pages
    /// of page tree macros. What cannot be filled in says why.
    ///
    /// Without `read_jira`, nothing is asked of Jira: an MCP server whose
    /// tool selection hides `jira_read` is not a way to read issues.
    pub async fn fill_rendered_macros(&self, content: &mut RenderedContent, read_jira: bool) {
        let limits = FillLimits {
            read_jira,
            ..FillLimits::default()
        };
        self.fill_rendered_macros_within(content, limits).await;
    }

    async fn fill_rendered_macros_within(&self, content: &mut RenderedContent, limits: FillLimits) {
        // No more is read than the conversion to markdown reads.
        let mut end = content.html.len().min(Limits::default().html_bytes);
        while !content.html.is_char_boundary(end) {
            end -= 1;
        }
        let found = scan(&content.html[..end]);
        let Ok(site) = Url::parse(self.client.instance_url()) else {
            return;
        };
        if found.is_empty() {
            return;
        }

        let mut keys = Vec::new();
        let mut seen = HashSet::new();
        let mut roots = Vec::new();
        for macro_ in &found {
            match &macro_.wanted {
                Wanted::Issue {
                    key,
                    href: Some(href),
                } if key.len() <= MAX_KEY_BYTES
                    && is_issue_key(key)
                    && is_on_site(href, key, &site) =>
                {
                    let key = key.to_ascii_uppercase();
                    if keys.len() < limits.issues && seen.insert(key.clone()) {
                        keys.push(key);
                    }
                }
                Wanted::Tree {
                    root: TreeRoot::Page(id),
                    ..
                } => roots.push(id.clone()),
                _ => {}
            }
        }

        let asked: &[String] = if limits.read_jira { &keys } else { &[] };
        let deadline = Instant::now() + limits.time;
        let (issues, trees) = tokio::join!(
            look_up_issues(&self.client, asked, deadline, limits.time),
            self.look_up_trees(&roots, limits, deadline),
        );

        let mut writer = Filler {
            site: &site,
            limits,
            issues,
            trees,
            entries_left: limits.tree_entries,
        };
        let mut html = String::with_capacity(content.html.len());
        let mut copied = 0;
        for macro_ in found {
            html.push_str(&content.html[copied..macro_.range.start]);
            writer.write(&mut html, &macro_.wanted);
            copied = macro_.range.end;
        }
        html.push_str(&content.html[copied..]);
        content.html = html;
    }
}

// ── writing what was found ─────────────────────────────────────────────────

/// `text` as HTML text or a double-quoted attribute value.
fn escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// Writes the HTML that takes a macro's place.
struct Filler<'a> {
    site: &'a Url,
    limits: FillLimits,
    issues: Issues,
    trees: HashMap<String, Result<Listing, String>>,
    /// The entries the trees not yet written may list.
    entries_left: usize,
}

impl Filler<'_> {
    fn write(&mut self, html: &mut String, wanted: &Wanted) {
        match wanted {
            Wanted::Issue { key, href } => self.issue(html, key, href.as_deref()),
            Wanted::Tree { root, order } => self.tree(html, root, *order),
        }
    }

    /// Why the issue `key` that `href` links to was not looked up, or what
    /// was found for it.
    fn found_issue(&self, key: &str, href: Option<&str>) -> Result<&Issue, String> {
        if key.len() > MAX_KEY_BYTES || !is_issue_key(key) {
            return Err("this is not an issue key".to_string());
        }
        if !href.is_some_and(|href| is_on_site(href, key, self.site)) {
            return Err("the macro does not link to this issue on this site".to_string());
        }
        if !self.limits.read_jira {
            return Err("this server does not expose jira_read, so Jira is not read".to_string());
        }
        match self.issues.get(&key.to_ascii_uppercase()) {
            Some(found) => found.as_ref().map_err(Clone::clone),
            None => Err(format!(
                "only the first {} issues of a page are looked up",
                self.limits.issues
            )),
        }
    }

    fn issue(&self, html: &mut String, key: &str, href: Option<&str>) {
        let note = match self.found_issue(key, href) {
            Ok(issue) => {
                let moved = if issue.key.eq_ignore_ascii_case(key) {
                    String::new()
                } else {
                    format!("now {}, ", issue.key)
                };
                format!(
                    "(jiraiya added from Jira: {moved}{}; status {})",
                    issue.summary, issue.status
                )
            }
            Err(why) => format!(
                "(issue details not rendered by Confluence; jiraiya did not fill them in: {why})"
            ),
        };
        let link = match href {
            Some(href) => format!("<a href=\"{}\">{}</a>", escape(href), escape(key)),
            None => escape(key),
        };
        let _ = write!(
            html,
            "<span class=\"{FILLED_CLASS}\">{link} {}</span>",
            escape(&note)
        );
    }

    fn tree(&mut self, html: &mut String, root: &TreeRoot, order: TreeOrder) {
        let _ = write!(html, "<div class=\"{FILLED_CLASS}\">");
        let listed = match root {
            TreeRoot::Page(id) => match self.trees.get(id) {
                Some(Ok(listing)) if self.entries_left > 0 || listing.entries.is_empty() => {
                    Ok((id.as_str(), listing))
                }
                Some(Ok(_)) => Err(format!(
                    "the {} entries that the page trees of a page may list are used up",
                    self.limits.tree_entries
                )),
                Some(Err(why)) => Err(why.clone()),
                None => Err("it was not looked up".to_string()),
            },
            TreeRoot::Space => Err("a tree of every page in the space is not listed; list \
                                    the space's pages instead"
                .to_string()),
        };
        match listed {
            Err(why) => paragraph(
                html,
                &format!(
                    "(page tree macro: not rendered by Confluence; jiraiya did not list it: {why})"
                ),
            ),
            Ok((id, listing)) if listing.entries.is_empty() && !listing.more => paragraph(
                html,
                &format!("(page tree, listed by jiraiya: no pages below page {id})"),
            ),
            Ok((id, listing)) => {
                paragraph(
                    html,
                    &format!("(page tree: the pages below page {id}, listed by jiraiya)"),
                );
                let base = self.site.as_str().trim_end_matches('/');
                let mut tree = TreeWriter::new(base, listing, order, self.entries_left);
                tree.children(html, id, 1);
                self.entries_left = tree.left;
                if tree.cut || listing.more {
                    paragraph(html, "(page tree cut short: not every page is listed)");
                }
                // The listing does not say whether the last level has pages
                // below it.
                if tree.deepest {
                    paragraph(
                        html,
                        &format!(
                            "(listed to {TREE_DEPTH} levels below the root: any pages further \
                             down are not shown)"
                        ),
                    );
                }
            }
        }
        html.push_str("</div>");
    }
}

/// Writes `text` as a paragraph.
fn paragraph(html: &mut String, text: &str) {
    let _ = write!(html, "<p>{}</p>", escape(text));
}

/// Writes a listing as nested lists.
struct TreeWriter<'a> {
    /// The address of the site, without a final `/`.
    base: &'a str,
    /// The entries directly below each ID, in the tree's order.
    below: HashMap<&'a str, Vec<&'a Descendant>>,
    written: HashSet<&'a str>,
    /// The entries that may still be written.
    left: usize,
    /// Whether an entry was left out for want of that.
    cut: bool,
    /// Whether an entry was written at the last level listed.
    deepest: bool,
}

impl<'a> TreeWriter<'a> {
    fn new(base: &'a str, listing: &'a Listing, order: TreeOrder, left: usize) -> Self {
        let mut below: HashMap<&str, Vec<&Descendant>> = HashMap::new();
        for entry in &listing.entries {
            if let Some(parent) = &entry.parent_id {
                below.entry(parent.as_str()).or_default().push(entry);
            }
        }
        for siblings in below.values_mut() {
            if order.by_title {
                siblings.sort_by_cached_key(|entry| natural_key(&entry.title));
            } else {
                siblings.sort_by_key(|entry| entry.child_position.unwrap_or(i64::MAX));
            }
            if order.reverse {
                siblings.reverse();
            }
        }
        Self {
            base,
            below,
            written: HashSet::new(),
            left,
            cut: false,
            deepest: false,
        }
    }

    fn children(&mut self, html: &mut String, parent: &str, depth: u32) {
        let Some(entries) = self.below.get(parent).cloned() else {
            return;
        };
        html.push_str("<ul>");
        for entry in entries {
            if self.left == 0 {
                self.cut = true;
                break;
            }
            if !self.written.insert(entry.id.as_str()) {
                continue;
            }
            self.left -= 1;
            self.deepest |= depth >= TREE_DEPTH;
            let title = if entry.title.trim().is_empty() {
                "(untitled)"
            } else {
                &entry.title
            };
            html.push_str("<li>");
            match entry.content_type.as_deref() {
                None | Some("page") if is_content_id(&entry.id) => {
                    let _ = write!(
                        html,
                        "<a href=\"{}/wiki/pages/viewpage.action?pageId={}\">{}</a>",
                        escape(self.base),
                        entry.id,
                        escape(title)
                    );
                }
                content_type => {
                    let _ = write!(
                        html,
                        "{}",
                        escape(&format!(
                            "{title} ({} {})",
                            content_type.unwrap_or("page"),
                            entry.id
                        ))
                    );
                }
            }
            if depth < TREE_DEPTH {
                self.children(html, &entry.id, depth + 1);
            }
            html.push_str("</li>");
        }
        html.push_str("</ul>");
    }
}

/// What a title sorts by when a tree is in title order: case is ignored, and
/// a run of digits counts as the number it is.
fn natural_key(title: &str) -> Vec<(u8, usize, String)> {
    let mut parts = Vec::new();
    let mut rest = title;
    while let Some(first) = rest.chars().next() {
        if first.is_ascii_digit() {
            let end = rest
                .find(|c: char| !c.is_ascii_digit())
                .unwrap_or(rest.len());
            let number = rest[..end].trim_start_matches('0');
            parts.push((0, number.len(), number.to_string()));
            rest = &rest[end..];
        } else {
            parts.push((1, 0, first.to_lowercase().collect()));
            rest = &rest[first.len_utf8()..];
        }
    }
    parts
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::confluence_rendered::is_rendered;
    use crate::atlassian::confluence_types::ConfluenceContentType;
    use crate::atlassian::rendered_html::html_to_markdown;
    use crate::test_support::{
        browser_issue_macro, browser_tree_macro, descendant, mount_descendants, mount_issues,
    };

    const BULK: &str = "/rest/api/3/issue/bulkfetch";

    fn api(server: &MockServer) -> ConfluenceApi {
        ConfluenceApi::new(AtlassianClient::new(&server.uri(), "a@b.example", "token").unwrap())
    }

    fn content(html: &str) -> RenderedContent {
        RenderedContent {
            content_type: ConfluenceContentType::Page,
            id: "12345".to_string(),
            title: "Page".to_string(),
            space_key: "SPACE".to_string(),
            status: "current".to_string(),
            version: Some(1),
            parent_id: None,
            html: html.to_string(),
        }
    }

    /// The markdown of `html` filled in within `limits`.
    async fn filled_within(server: &MockServer, html: &str, limits: FillLimits) -> String {
        let api = api(server);
        let mut content = content(html);
        api.fill_rendered_macros_within(&mut content, limits).await;
        html_to_markdown(&content.html, &server.uri())
    }

    async fn filled(server: &MockServer, html: &str) -> String {
        filled_within(server, html, FillLimits::default()).await
    }

    async fn requests(server: &MockServer) -> Vec<wiremock::Request> {
        server.received_requests().await.unwrap()
    }

    fn contains(markdown: &str, wanted: &str) {
        assert!(markdown.contains(wanted), "{wanted:?} not in:\n{markdown}");
    }

    // ── finding the macros ─────────────────────────────────────────────

    /// The span Confluence leaves for a single issue, and the older one that
    /// holds its loading text.
    #[test]
    fn an_issue_macro_is_found_whole() {
        for inner in [
            "<a href=\"https://s.example/browse/PROJ-1\" class=\"jira-issue-key\">PROJ-1</a>",
            "<a href=\"https://s.example/browse/PROJ-1\"><span class=\"aui-icon \
             issue-placeholder\"></span>PROJ-1</a> - <span class=\"summary\">Getting issue \
             details...</span> <span class=\"aui-lozenge issue-placeholder\">STATUS</span>",
        ] {
            let span = format!(
                "<span class=\"confluence-jim-macro jira-issue\" \
                 data-jira-key=\"PROJ-1\">{inner}</span>"
            );
            let html = format!("<p>\u{e9} {span} end</p>");
            let found = scan(&html);
            assert_eq!(found.len(), 1, "{html}");
            assert_eq!(&html[found[0].range.clone()], span);
            assert_eq!(
                found[0].wanted,
                Wanted::Issue {
                    key: "PROJ-1".to_string(),
                    href: Some("https://s.example/browse/PROJ-1".to_string()),
                }
            );
        }
    }

    #[test]
    fn what_confluence_filled_in_and_what_is_not_a_macro_are_left() {
        for html in [
            // A table of issues.
            "<div class=\"confluence-jim-macro\" data-jira-key=\"A-1\"><table></table></div>",
            "<div class=\"confluence-jim-macro jira-table\"><table></table></div>",
            // A tree that was shown, or could not be.
            "<div class=\"plugin_pagetree\"><ul><li>x</li></ul></div>",
            "<div class=\"plugin_pagetree\"><a href=\"/wiki/p\">x</a></div>",
            "<div class=\"plugin_pagetree\"><span class=\"errorMessage\">No</span></div>",
            // A tree that says nothing of its root.
            "<div class=\"plugin_pagetree\"><ul></ul></div>",
            "<div class=\"plugin_pagetree\"><input name=\"rootPageId\" value=\"0\"></div>",
            "<div class=\"plugin_pagetree\"><input name=\"rootPageId\" value=\"1/../2\"></div>",
            // Not a macro: in a script, a comment or text, or never ended.
            "<script><span class=\"confluence-jim-macro\" data-jira-key=\"A-1\">A-1</span></script>",
            "<!-- <span class=\"confluence-jim-macro\" data-jira-key=\"A-1\">A-1</span> -->",
            "&lt;span class=\"confluence-jim-macro\" data-jira-key=\"A-1\"&gt;A-1",
            "<span class=\"confluence-jim-macro\" data-jira-key=\"A-1\"><a>A-1</a>",
            "<span class=\"confluence-jim-macro\" data-jira-key=\"A-1\"/>",
            "<img class=\"confluence-jim-macro\" data-jira-key=\"A-1\">",
        ] {
            assert_eq!(scan(html), [], "{html}");
        }
    }

    /// Only a macro that holds its key and no more, or its loading text, is
    /// left to the browser. A `style` or `script` in it says nothing.
    #[test]
    fn a_macro_with_only_its_key_is_left_to_the_browser() {
        for inner in [
            "A-1",
            " \n <a href=\"/browse/A-1\">a-1</a>\u{a0}\n ",
            "<style>.jira-issue {}</style><img><a href=\"/browse/A-1\">A-1</a><script>x</script>",
        ] {
            let html = format!(
                "<span class=\"confluence-jim-macro\" data-jira-key=\"A-1\">{inner}</span>"
            );
            assert_eq!(scan(&html).len(), 1, "{html}");
        }
    }

    /// What Confluence rendered of an issue, or an error it gives for the
    /// macro, is the page's content and is not replaced
    /// (rust-works/jiraiya#569).
    #[tokio::test]
    async fn a_macro_confluence_rendered_keeps_its_content() {
        let server = MockServer::start().await;
        let site = server.uri();
        for (inner, shown) in [
            (
                format!(
                    "<a href=\"{site}/browse/A-1\" class=\"jira-issue-key\">A-1</a> - <span \
                     class=\"summary\">Ship it</span> <span class=\"aui-lozenge\">Done</span>"
                ),
                format!("[A-1]({site}/browse/A-1) - Ship it Done"),
            ),
            (
                "<span class=\"jim-error-message\">Unable to locate Jira server for this macro.\
                 </span>"
                    .to_string(),
                "Unable to locate Jira server for this macro.".to_string(),
            ),
        ] {
            let html = format!(
                "<p><span class=\"confluence-jim-macro jira-issue\" \
                 data-jira-key=\"A-1\">{inner}</span></p>"
            );
            let api = api(&server);
            let mut content = content(&html);
            api.fill_rendered_macros(&mut content, true).await;
            assert_eq!(content.html, html);
            assert_eq!(html_to_markdown(&content.html, &site), format!("{shown}\n"));
        }
        assert!(requests(&server).await.is_empty());
    }

    #[test]
    fn a_tree_is_found_with_its_root_and_order() {
        let tree = |root, by_title, reverse| Wanted::Tree {
            root,
            order: TreeOrder { by_title, reverse },
        };
        // The controls around an empty tree are not a tree.
        let controls = "<div><form><input type=\"text\" name=\"queryString\"></form>\
                        <a href=\"#\">Expand all</a></div>";
        let html = format!(
            "{controls}{}",
            browser_tree_macro("42", "natural", true).replacen(
                "<ul></ul>",
                &format!("{controls}<ul></ul>"),
                1
            )
        );
        let found = scan(&html);
        assert_eq!(
            found[0].wanted,
            tree(TreeRoot::Page("42".to_string()), true, true)
        );
        assert_eq!(found[0].range, controls.len()..html.len());

        let found = scan(
            "<div class=\"plugin_pagetree\"><input name=\"noRoot\" value=\"true\">\
             <input name=\"rootPageId\" value=\"0\"></div>",
        );
        assert_eq!(found[0].wanted, tree(TreeRoot::Space, false, false));
    }

    #[test]
    fn only_a_link_to_the_issue_on_this_site_counts() {
        let site = Url::parse("https://s.example/").unwrap();
        for href in [
            "https://s.example/browse/PROJ-1?src=confmacro",
            "https://s.example:443/browse/proj-1",
            "/browse/PROJ-1",
        ] {
            assert!(is_on_site(href, "PROJ-1", &site), "{href}");
        }
        for href in [
            "https://other.example/browse/PROJ-1",
            "https://s.example.evil.example/browse/PROJ-1",
            "https://s.example@evil.example/browse/PROJ-1",
            "http://s.example/browse/PROJ-1",
            "//other.example/browse/PROJ-1",
            "https://s.example/browse/PROJ-2",
            "https://s.example/x/browse/PROJ-1",
            "javascript:alert(1)",
            "http://[",
        ] {
            assert!(!is_on_site(href, "PROJ-1", &site), "{href}");
        }
    }

    // ── Jira issues ────────────────────────────────────────────────────

    #[tokio::test]
    async fn issues_are_read_once_and_marked_as_added() {
        let server = MockServer::start().await;
        mount_issues(
            &server,
            &[
                ("PROJ-1", "Fix <it> & \"that\" [now](http://x)", "To Do"),
                ("PROJ-2", "Second", "Done"),
            ],
        )
        .await;
        let site = server.uri();
        let html = format!(
            "<p>{}</p><p>{}</p><p>{}</p>",
            browser_issue_macro(&site, "PROJ-1"),
            browser_issue_macro(&site, "proj-2"),
            browser_issue_macro(&site, "PROJ-1"),
        );
        let markdown = filled(&server, &html).await;
        let first = format!(
            "[PROJ-1]({site}/browse/PROJ-1?src=confmacro) (jiraiya added from Jira: Fix \\<it> & \
             \"that\" \\[now\\](http://x); status To Do)"
        );
        assert_eq!(markdown.matches(&first).count(), 2, "{markdown}");
        contains(&markdown, "(jiraiya added from Jira: Second; status Done)");

        let sent = requests(&server).await;
        assert_eq!(sent.len(), 1);
        assert_eq!(
            sent[0].body_json::<serde_json::Value>().unwrap(),
            json!({"issueIdsOrKeys": ["PROJ-1", "PROJ-2"], "fields": ["summary", "status"]})
        );
    }

    /// Nothing is asked of Jira for a macro of another site, or for a key
    /// that is not one.
    #[tokio::test]
    async fn another_sites_issues_and_bad_keys_are_not_looked_up() {
        let server = MockServer::start().await;
        let html = format!(
            "<p>{}</p><p>{}</p><p><span class=\"confluence-jim-macro\" \
             data-jira-key=\"PROJ-3\">PROJ-3</span></p>",
            browser_issue_macro("https://other.example", "PROJ-1"),
            browser_issue_macro(&server.uri(), "../../secret"),
        );
        let markdown = filled(&server, &html).await;
        contains(
            &markdown,
            "[PROJ-1](https://other.example/browse/PROJ-1?src=confmacro) (issue details not \
             rendered by Confluence; jiraiya did not fill them in: the macro does not link to \
             this issue on this site)",
        );
        contains(&markdown, "this is not an issue key)");
        contains(
            &markdown,
            "PROJ-3 (issue details not rendered by Confluence;",
        );
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn issues_past_the_limit_and_ones_jira_does_not_return_say_so() {
        let server = MockServer::start().await;
        mount_issues(&server, &[("PROJ-1", "One", "To Do")]).await;
        let site = server.uri();
        let html = ["PROJ-1", "PROJ-9", "PROJ-3"]
            .map(|key| format!("<p>{}</p>", browser_issue_macro(&site, key)))
            .concat();
        let limits = FillLimits {
            issues: 2,
            ..FillLimits::default()
        };
        let markdown = filled_within(&server, &html, limits).await;
        contains(&markdown, "added from Jira: One;");
        contains(
            &markdown,
            &format!("jiraiya did not fill them in: {NOT_RETURNED})"),
        );
        contains(
            &markdown,
            "only the first 2 issues of a page are looked up)",
        );
    }

    /// An issue that has moved comes back under its new key, which is said.
    #[tokio::test]
    async fn a_moved_issue_names_its_new_key() {
        let server = MockServer::start().await;
        mount_issues(&server, &[("NEW-4", "Moved", "To Do")]).await;
        let html = browser_issue_macro(&server.uri(), "OLD-1");
        let markdown = filled(&server, &html).await;
        contains(
            &markdown,
            "(jiraiya added from Jira: now NEW-4, Moved; status To Do)",
        );
    }

    /// When time runs out while moved issues are asked about one by one,
    /// what was already read is shown.
    #[tokio::test]
    async fn what_was_read_is_kept_when_time_runs_out() {
        let server = MockServer::start().await;
        let issue = |id: &str, key: &str| {
            json!({"id": id, "key": key,
                   "fields": {"summary": key, "status": {"id": "1", "name": "Done"}}})
        };
        let all = json!({"issues": [
            issue("1", "STAY-1"), issue("2", "NEW-1"), issue("3", "NEW-2"), issue("4", "NEW-3")
        ]});
        let first = issue("2", "NEW-1");
        Mock::given(method("POST"))
            .and(path(BULK))
            .respond_with(move |request: &wiremock::Request| {
                let body: serde_json::Value = request.body_json().unwrap();
                let asked = body["issueIdsOrKeys"].to_string();
                if asked == r#"["OLD-1"]"# {
                    ResponseTemplate::new(200).set_body_json(json!({"issues": [first]}))
                } else if asked == r#"["OLD-2"]"# {
                    ResponseTemplate::new(200).set_delay(Duration::from_secs(30))
                } else {
                    ResponseTemplate::new(200).set_body_json(&all)
                }
            })
            .mount(&server)
            .await;
        let site = server.uri();
        // Two moved keys are still unpaired when time runs out: one alone
        // would be paired with the one issue left over.
        let html = ["STAY-1", "OLD-1", "OLD-2", "OLD-3"]
            .map(|key| format!("<p>{}</p>", browser_issue_macro(&site, key)))
            .concat();
        let limits = FillLimits {
            time: Duration::from_secs(1),
            ..FillLimits::default()
        };
        let markdown = filled_within(&server, &html, limits).await;
        contains(&markdown, "(jiraiya added from Jira: STAY-1; status Done)");
        contains(
            &markdown,
            "(jiraiya added from Jira: now NEW-1, NEW-1; status Done)",
        );
        contains(
            &markdown,
            "jiraiya did not fill them in: Jira returned no issue under this key, and whether it \
             has moved could not be found out within 1 s or the request failed)",
        );
    }

    #[tokio::test]
    async fn without_jira_reads_nothing_is_asked_of_jira() {
        let server = MockServer::start().await;
        let limits = FillLimits {
            read_jira: false,
            ..FillLimits::default()
        };
        let html = browser_issue_macro(&server.uri(), "PROJ-1");
        let markdown = filled_within(&server, &html, limits).await;
        contains(
            &markdown,
            "jiraiya did not fill them in: this server does not expose jira_read, so Jira is not \
             read)",
        );
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn an_issue_jira_reports_an_error_for_shows_none_of_its_text() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path(BULK))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "issues": [],
                "issueErrors": [{"id": "PROJ-1", "errorMessage": "site text"}]
            })))
            .mount(&server)
            .await;
        let markdown = filled(&server, &browser_issue_macro(&server.uri(), "PROJ-1")).await;
        contains(&markdown, "Jira could not read it)");
        assert!(!markdown.contains("site text"), "{markdown}");
    }

    /// A Jira that refuses, or does not answer in time, leaves the
    /// placeholder and says why.
    #[tokio::test]
    async fn a_jira_that_cannot_be_read_is_said_and_fails_nothing() {
        for (response, why) in [
            (
                ResponseTemplate::new(403).set_body_string("site text"),
                "Jira refused the request (HTTP 403)",
            ),
            (
                ResponseTemplate::new(200).set_body_string("site text"),
                "the Jira request failed",
            ),
            (
                ResponseTemplate::new(200).set_delay(Duration::from_secs(30)),
                "Jira did not answer within 1 s",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path(BULK))
                .respond_with(response)
                .mount(&server)
                .await;
            let limits = FillLimits {
                time: Duration::from_secs(1),
                ..FillLimits::default()
            };
            let html = browser_issue_macro(&server.uri(), "PROJ-1");
            let markdown = filled_within(&server, &html, limits).await;
            contains(
                &markdown,
                &format!(
                    "(issue details not rendered by Confluence; jiraiya did not fill them in: \
                     {why})"
                ),
            );
            assert!(!markdown.contains("site text"), "{markdown}");
        }
    }

    #[test]
    fn a_refused_login_or_scope_is_named() {
        let rejected = anyhow::Error::from(AtlassianError::CredentialsRejected {
            status: 401,
            reason: "site text".to_string(),
            oauth: false,
        });
        assert_eq!(
            why_not(&rejected.context("Failed"), "Jira"),
            "Jira rejected the credentials (HTTP 401)"
        );
        let scope = AtlassianError::OAuthScopeMismatch("long advice".to_string()).into();
        assert_eq!(
            why_not(&scope, "Confluence"),
            "this OAuth login lacks a Confluence scope that the lookup needs"
        );
    }

    // ── page trees ─────────────────────────────────────────────────────

    #[tokio::test]
    async fn a_tree_lists_the_pages_below_its_root_in_order() {
        let server = MockServer::start().await;
        // Out of position order, with a draft, a folder and an untitled page.
        let mut draft = descendant("6", "Draft", "1", 1, 0);
        draft["status"] = json!("draft");
        let mut folder = descendant("4", "Folder", "1", 1, 30);
        folder["type"] = json!("folder");
        mount_descendants(
            &server,
            "1",
            vec![
                descendant("2", "Item 10", "1", 1, 20),
                descendant("3", "Child [of] <10>", "2", 2, 5),
                descendant("5", "item 9", "1", 1, 10),
                folder,
                descendant("7", " ", "4", 2, 1),
                draft,
                // Its parent is not listed.
                descendant("8", "Orphan", "6", 2, 1),
            ],
        )
        .await;
        let site = server.uri();
        let link = |title: &str, id: &str| {
            format!("[{title}]({site}/wiki/pages/viewpage.action?pageId={id})")
        };

        let markdown = filled(&server, &browser_tree_macro("1", "position", false)).await;
        assert_eq!(
            markdown,
            format!(
                "(page tree: the pages below page 1, listed by jiraiya)\n\n- {}\n- {}\n  - {}\n- \
                 Folder (folder 4)\n  - {}\n",
                link("item 9", "5"),
                link("Item 10", "2"),
                link("Child \\[of\\] <10>", "3"),
                link("(untitled)", "7"),
            )
        );

        let markdown = filled(&server, &browser_tree_macro("1", "natural", false)).await;
        let at = |wanted: &str| markdown.find(wanted).unwrap();
        assert!(at("Folder (") < at("item 9"), "{markdown}");
        assert!(at("item 9") < at("Item 10"), "{markdown}");
        let markdown = filled(&server, &browser_tree_macro("1", "natural", true)).await;
        let at = |wanted: &str| markdown.find(wanted).unwrap();
        assert!(at("Item 10") < at("item 9"), "{markdown}");
        assert!(at("item 9") < at("Folder ("), "{markdown}");
    }

    #[test]
    fn titles_sort_by_their_numbers() {
        let mut titles = ["b", "A10", "a9", "a09x", "a100000000000000000000", "1"];
        titles.sort_by_cached_key(|title| natural_key(title));
        assert_eq!(
            titles,
            ["1", "a9", "a09x", "A10", "a100000000000000000000", "b"]
        );
    }

    /// One budget of entries covers every tree of a page, and a cut listing
    /// says so.
    #[tokio::test]
    async fn trees_are_cut_at_their_limits() {
        let server = MockServer::start().await;
        for root in ["1", "2", "3"] {
            mount_descendants(
                &server,
                root,
                vec![
                    descendant(&format!("{root}1"), "First", root, 1, 1),
                    descendant(&format!("{root}2"), "Second", root, 1, 2),
                    descendant(&format!("{root}3"), "Under", &format!("{root}1"), 2, 1),
                ],
            )
            .await;
        }
        let html = ["1", "2", "1", "3"]
            .map(|root| browser_tree_macro(root, "position", false))
            .concat();
        let limits = FillLimits {
            tree_entries: 4,
            trees: 2,
            ..FillLimits::default()
        };
        let markdown = filled_within(&server, &html, limits).await;
        assert_eq!(markdown.matches("- [").count(), 4, "{markdown}");
        contains(&markdown, "(page tree cut short: not every page is listed)");
        contains(
            &markdown,
            "the 4 entries that the page trees of a page may list are used up)",
        );
        contains(
            &markdown,
            "only the first 2 page tree roots of a page are listed)",
        );
        // Each root is read once, and no third one.
        assert_eq!(requests(&server).await.len(), 2);
    }

    #[tokio::test]
    async fn a_tree_listed_to_the_last_level_says_that_it_stops_there() {
        let note = "(listed to 10 levels below the root: any pages further down are not shown)";
        for (levels, noted) in [(9, false), (10, true)] {
            let server = MockServer::start().await;
            // A single chain of pages, each below the one before.
            let chain = (1..=levels)
                .map(|level: u32| {
                    let (id, parent) = (100 + level, 99 + level);
                    let parent = if level == 1 { 1 } else { parent };
                    descendant(
                        &id.to_string(),
                        &format!("Level {level}"),
                        &parent.to_string(),
                        level,
                        1,
                    )
                })
                .collect();
            mount_descendants(&server, "1", chain).await;
            let markdown = filled(&server, &browser_tree_macro("1", "position", false)).await;
            contains(&markdown, &format!("[Level {levels}]"));
            assert_eq!(markdown.contains(note), noted, "{levels}: {markdown}");
        }
    }

    #[tokio::test]
    async fn an_empty_tree_and_one_of_a_whole_space_say_so() {
        let server = MockServer::start().await;
        mount_descendants(&server, "1", Vec::new()).await;
        let html = format!(
            "{}<div class=\"plugin_pagetree\"><input name=\"noRoot\" value=\"true\"></div>",
            browser_tree_macro("1", "position", false)
        );
        let markdown = filled(&server, &html).await;
        contains(
            &markdown,
            "(page tree, listed by jiraiya: no pages below page 1)",
        );
        contains(
            &markdown,
            "(page tree macro: not rendered by Confluence; jiraiya did not list it: a tree of \
             every page in the space is not listed; list the space's pages instead)",
        );
    }

    #[tokio::test]
    async fn a_listing_is_read_by_pages_up_to_the_limit() {
        let server = MockServer::start().await;
        let route = "/wiki/api/v2/pages/1/descendants";
        let page = |id: &str, next: Option<String>| {
            ResponseTemplate::new(200).set_body_json(json!({
                "results": [descendant(id, id, "1", 1, 1)],
                "_links": {"next": next}
            }))
        };
        Mock::given(method("GET"))
            .and(path(route))
            .and(query_param("depth", "10"))
            .and(query_param_is_missing("cursor"))
            .respond_with(page("2", Some(format!("{route}?cursor=b"))))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(route))
            .and(query_param("cursor", "b"))
            .respond_with(page("3", None))
            .mount(&server)
            .await;
        let api = api(&server);
        let whole = api.list_descendants("1", 2).await.unwrap();
        assert_eq!(whole.entries.len(), 2);
        assert!(!whole.more);
        let cut = api.list_descendants("1", 1).await.unwrap();
        assert_eq!(cut.entries.len(), 1);
        assert!(cut.more);
    }

    /// A listing that keeps naming another page is given up after a few.
    #[tokio::test]
    async fn a_listing_without_end_is_cut() {
        let server = MockServer::start().await;
        let route = "/wiki/api/v2/pages/1/descendants";
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "results": [],
                "_links": {"next": format!("{route}?cursor=again")}
            })))
            .mount(&server)
            .await;
        let markdown = filled(&server, &browser_tree_macro("1", "position", false)).await;
        contains(&markdown, "(page tree cut short: not every page is listed)");
        assert_eq!(requests(&server).await.len(), TREE_REQUESTS);
    }

    #[tokio::test]
    async fn a_tree_that_cannot_be_listed_says_why() {
        for (response, why) in [
            (
                ResponseTemplate::new(404),
                "Confluence refused the request (HTTP 404)",
            ),
            (
                ResponseTemplate::new(200).set_delay(Duration::from_secs(30)),
                "Confluence did not answer within 1 s",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/wiki/api/v2/pages/1/descendants"))
                .respond_with(response)
                .mount(&server)
                .await;
            let limits = FillLimits {
                time: Duration::from_secs(1),
                ..FillLimits::default()
            };
            let html = browser_tree_macro("1", "position", false);
            let markdown = filled_within(&server, &html, limits).await;
            contains(&markdown, &format!("jiraiya did not list it: {why})"));
        }
    }

    // ── the whole view ─────────────────────────────────────────────────

    #[tokio::test]
    async fn html_without_such_macros_is_untouched_and_asks_nothing() {
        let server = MockServer::start().await;
        let html = "<p>Text <span class=\"x\">here</span></p>";
        let mut content = content(html);
        api(&server).fill_rendered_macros(&mut content, true).await;
        assert_eq!(content.html, html);
        assert!(requests(&server).await.is_empty());
    }

    #[tokio::test]
    async fn a_filled_view_is_still_refused_as_input() {
        let server = MockServer::start().await;
        mount_issues(&server, &[("PROJ-1", "One", "To Do")]).await;
        let mut content = content(&browser_issue_macro(&server.uri(), "PROJ-1"));
        api(&server).fill_rendered_macros(&mut content, true).await;
        assert!(content.html.contains(FILLED_CLASS), "{}", content.html);
        let document = content.to_document(&server.uri()).unwrap();
        assert!(document.contains("jiraiya added from Jira"), "{document}");
        assert!(is_rendered(&document));
    }
}
