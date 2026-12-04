//! A live probe of what Confluence stores for each link.
//!
//! It replays the link tables of
//! [`crate::atlassian::confluence_link_tables`] against a real Confluence
//! site, to tell when Confluence changes what it stores for a link
//! (rust-works/jiraiya#304).
//!
//! [`run_link_probe`] creates one page in a space with a link for every row,
//! updates it with the same links and adds a footer comment holding them,
//! reads each back, and reports every link that Confluence did not store as
//! its row says. It then moves the page to the trash; it never purges it.
//!
//! The probe sends real requests, so nothing runs it in normal CI: the
//! `live_link_probe` integration test runs it only when asked to, and the
//! `Confluence Link Probe` workflow runs that test when started by hand. The
//! module is built for tests and with the `live-probe` feature only.

use std::collections::HashMap;
use std::fmt;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::atlassian::adf::AdfDocument;
use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::api::AtlassianApi;
use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_link_tables::{
    Stored, FRAGMENTS, KEPT, REWRITTEN, SITE_ADDRESSES,
};
use crate::atlassian::confluence_links::LinkWrite;
use crate::atlassian::confluence_types::PageStatus;

/// The kinds of request the probe sends each row with, in the order it sends
/// them.
pub const WRITES: [LinkWrite; 3] = [LinkWrite::Create, LinkWrite::Update, LinkWrite::Comment];

/// One row of the tables: an `href`, and what Confluence stores for it on
/// each kind of request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Row {
    /// The `href` sent.
    pub href: &'static str,
    /// What a create stores.
    pub create: Stored,
    /// What an update stores.
    pub update: Stored,
    /// What a comment stores.
    pub comment: Stored,
}

impl Row {
    /// What Confluence stores for this row when it is sent with `write`.
    pub fn stored(&self, write: LinkWrite) -> Stored {
        match write {
            LinkWrite::Create => self.create,
            LinkWrite::Update => self.update,
            LinkWrite::Comment => self.comment,
        }
    }
}

/// Every row of the tables: [`KEPT`], then [`REWRITTEN`], then
/// [`FRAGMENTS`], then [`SITE_ADDRESSES`], which name nothing on the site and
/// so are kept.
pub fn rows() -> Vec<Row> {
    let same = |href, stored| Row {
        href,
        create: stored,
        update: stored,
        comment: stored,
    };
    KEPT.iter()
        .map(|&href| same(href, Stored::Kept))
        .chain(REWRITTEN.iter().map(|&href| same(href, Stored::Hash)))
        .chain(
            FRAGMENTS
                .iter()
                .map(|&(href, create, update, comment)| Row {
                    href,
                    create,
                    update,
                    comment,
                }),
        )
        .chain(SITE_ADDRESSES.iter().map(|&href| same(href, Stored::Kept)))
        .collect()
}

/// The text of the link for row `index`, which finds it again in the body
/// Confluence stored.
fn label(index: usize) -> String {
    format!("r{index}")
}

/// A body holding one paragraph per row, each a link to the row's `href`
/// whose text, `r<index>`, finds the row again in what Confluence stored.
pub fn probe_body(rows: &[Row]) -> Result<ValidatedAdfDocument> {
    let hrefs: Vec<&str> = rows.iter().map(|row| row.href).collect();
    let doc: AdfDocument =
        serde_json::from_value(linked_body(&hrefs)).context("Failed to build the probe body")?;
    ValidatedAdfDocument::try_new(doc).context("The probe body is not valid ADF")
}

/// An ADF body holding one paragraph per `href`, each a link to it whose text
/// is its [`label`].
fn linked_body(hrefs: &[&str]) -> Value {
    let paragraphs: Vec<Value> = hrefs
        .iter()
        .enumerate()
        .map(|(index, href)| {
            json!({
                "type": "paragraph",
                "content": [{
                    "type": "text",
                    "text": label(index),
                    "marks": [{ "type": "link", "attrs": { "href": href } }],
                }],
            })
        })
        .collect();
    json!({ "version": 1, "type": "doc", "content": paragraphs })
}

/// The `href` of each link in `body`, at any depth, by the link's text. The
/// first link with a given text wins.
pub fn stored_hrefs(body: &Value) -> HashMap<String, String> {
    let mut found = HashMap::new();
    collect_hrefs(body, &mut found);
    found
}

/// Adds the links of `node` and everything under it to `found`.
fn collect_hrefs(node: &Value, found: &mut HashMap<String, String>) {
    let text = node.get("text").and_then(Value::as_str);
    let href = node
        .get("marks")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|mark| mark.get("type").and_then(Value::as_str) == Some("link"))
        .find_map(|mark| mark.pointer("/attrs/href").and_then(Value::as_str));
    if let (Some(text), Some(href)) = (text, href) {
        found
            .entry(text.to_string())
            .or_insert_with(|| href.to_string());
    }
    for child in node
        .get("content")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        collect_hrefs(child, found);
    }
}

/// `href` with each carriage return, alone or before a line feed, made a
/// line feed, as Confluence stores it.
fn line_feeds(href: &str) -> String {
    href.replace("\r\n", "\n").replace('\r', "\n")
}

/// The page, and for a comment the comment, that a body was written to.
/// Confluence writes the address of one of them in place of some links.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Written<'a> {
    /// The page's ID.
    pub page: &'a str,
    /// The comment's ID, for a body written as a comment.
    pub comment: Option<&'a str>,
}

/// What Confluence stored for a row's link.
///
/// The page's and the comment's own addresses are not kept, since they name
/// the site and the page, and a report may be read in a public workflow log.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StoredHref {
    /// No link with the row's text was found.
    Missing,
    /// The address of the page the link was written to (or that holds the
    /// comment it was written to).
    PageAddress,
    /// The address of the comment the link was written to.
    CommentAddress,
    /// This `href`.
    Href(String),
}

impl StoredHref {
    /// `stored`, the `href` Confluence stored for `sent`, a link in a body
    /// written to `written`, if any. An `href` stored as sent is never taken
    /// for an address, even if it holds the page's or comment's ID.
    fn of(stored: Option<&String>, sent: &str, written: Written<'_>) -> Self {
        match stored {
            None => Self::Missing,
            Some(href) if *href == line_feeds(sent) => Self::Href(href.clone()),
            Some(href) if written.comment.is_some_and(|id| names_id(href, id)) => {
                Self::CommentAddress
            }
            Some(href) if names_id(href, written.page) => Self::PageAddress,
            Some(href) => Self::Href(href.clone()),
        }
    }
}

/// Whether `href` holds `id` as a whole number, not as part of a longer one.
fn names_id(href: &str, id: &str) -> bool {
    !id.is_empty()
        && href.match_indices(id).any(|(at, _)| {
            let before = href[..at].chars().next_back();
            let after = href[at + id.len()..].chars().next();
            !before.is_some_and(|c| c.is_ascii_digit())
                && !after.is_some_and(|c| c.is_ascii_digit())
        })
}

/// Whether Confluence storing `stored` for `sent` is what `expected` says.
fn matches(expected: Stored, sent: &str, stored: &StoredHref) -> bool {
    match (expected, stored) {
        (Stored::PageAddress, StoredHref::PageAddress)
        | (Stored::CommentAddress, StoredHref::CommentAddress) => true,
        // A fragment left with nothing but whitespace points at the page.
        (Stored::Dropped(want), StoredHref::PageAddress) => want
            .trim_start_matches('#')
            .chars()
            .all(char::is_whitespace),
        (Stored::Kept, StoredHref::Href(href)) => *href == line_feeds(sent),
        (Stored::Hash, StoredHref::Href(href)) => href == "#",
        (Stored::Dropped(want), StoredHref::Href(href)) => href == want,
        _ => false,
    }
}

/// A row Confluence did not store as the tables say.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mismatch {
    /// The request the row was sent with.
    pub write: LinkWrite,
    /// The `href` sent.
    pub href: &'static str,
    /// What the tables say Confluence stores.
    pub expected: Stored,
    /// What Confluence stored.
    pub stored: StoredHref,
}

impl fmt::Display for Mismatch {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:?} {:?}: expected {:?}, ",
            self.write, self.href, self.expected
        )?;
        match &self.stored {
            StoredHref::Missing => write!(f, "found no link"),
            StoredHref::PageAddress => write!(f, "stored the page's own address"),
            StoredHref::CommentAddress => write!(f, "stored the comment's own address"),
            StoredHref::Href(href) => write!(f, "stored {href:?}"),
        }
    }
}

/// The rows of `rows` that `body`, as Confluence stored it after a request of
/// kind `write` to `written`, does not hold as the tables say.
pub fn compare(
    rows: &[Row],
    write: LinkWrite,
    body: &Value,
    written: Written<'_>,
) -> Vec<Mismatch> {
    let hrefs = stored_hrefs(body);
    rows.iter()
        .enumerate()
        .filter_map(|(index, row)| {
            let expected = row.stored(write);
            let stored = StoredHref::of(hrefs.get(&label(index)), row.href, written);
            (!matches(expected, row.href, &stored)).then_some(Mismatch {
                write,
                href: row.href,
                expected,
                stored,
            })
        })
        .collect()
}

/// What a run of the probe found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeReport {
    /// The rows replayed.
    pub rows: usize,
    /// How many links were checked: each row on each kind of request.
    pub checked: usize,
    /// Each link Confluence did not store as the tables say.
    pub mismatches: Vec<Mismatch>,
}

/// Replays every row against a new page titled `title` in space `space_key`.
///
/// Each row goes through the page's create, an update and a footer comment,
/// and what Confluence stored is read back after each. The page is then moved
/// to the trash, even when the replay failed, and never purged.
pub async fn run_link_probe(
    api: &ConfluenceApi,
    space_key: &str,
    title: &str,
) -> Result<ProbeReport> {
    let rows = rows();
    let body = probe_body(&rows)?;
    let page_id = api
        .create_page(space_key, title, &body, None, PageStatus::Current)
        .await
        .context("Failed to create the probe page")?;
    let replayed = replay(api, &page_id, &rows, &body).await;
    let trashed = api.delete_page(&page_id, false).await;
    // The title, not the ID, names the page: the error may be read in a
    // public workflow log, so the ID is taken out of what went wrong too.
    let scrub = |e: anyhow::Error| scrubbed(&e, &page_id, title);
    match (replayed, trashed) {
        (Ok(mismatches), Ok(())) => Ok(ProbeReport {
            rows: rows.len(),
            checked: rows.len() * WRITES.len(),
            mismatches,
        }),
        (Err(e), Ok(())) => Err(scrub(e)),
        (Ok(_), Err(e)) => Err(scrub(e).context(format!(
            "The probe page {title:?} was not moved to the trash"
        ))),
        (Err(e), Err(trash)) => Err(scrub(e).context(format!(
            "The probe page {title:?} was not moved to the trash either: {:#}",
            scrub(trash)
        ))),
    }
}

/// `e`, with its causes, as one error in which each mention of the page's ID
/// is replaced with its title.
fn scrubbed(e: &anyhow::Error, page_id: &str, title: &str) -> anyhow::Error {
    anyhow::anyhow!(format!("{e:#}").replace(page_id, &format!("{title:?}")))
}

/// Reads back page `page_id`, just created with `body`, then updates it with
/// `body` and adds a footer comment holding it, reading back each, and
/// returns the links Confluence did not store as `rows` say.
async fn replay(
    api: &ConfluenceApi,
    page_id: &str,
    rows: &[Row],
    body: &ValidatedAdfDocument,
) -> Result<Vec<Mismatch>> {
    let page = Written {
        page: page_id,
        comment: None,
    };
    let mut mismatches = compare(
        rows,
        LinkWrite::Create,
        &page_body(api, page_id).await?,
        page,
    );

    api.update_content(page_id, body, None, None)
        .await
        .context("Failed to update the probe page")?;
    mismatches.extend(compare(
        rows,
        LinkWrite::Update,
        &page_body(api, page_id).await?,
        page,
    ));

    let added = api
        .add_page_comment(page_id, body)
        .await
        .context("Failed to add the probe comment")?;
    let comments = api
        .get_page_comments(page_id)
        .await
        .context("Failed to read the probe comment")?;
    let comment = match &added {
        Some(id) => comments.iter().find(|comment| &comment.id == id),
        None => comments.first(),
    }
    .context("The probe comment was not found on the probe page")?;
    let comment_body = comment
        .body_adf
        .as_ref()
        .context("The probe comment has no body")?;
    let written = Written {
        page: page_id,
        comment: Some(&comment.id),
    };
    mismatches.extend(compare(rows, LinkWrite::Comment, comment_body, written));
    Ok(mismatches)
}

/// The body of page `page_id`, as Confluence stored it.
async fn page_body(api: &ConfluenceApi, page_id: &str) -> Result<Value> {
    api.get_content(page_id)
        .await
        .context("Failed to read the probe page")?
        .body_adf
        .context("The probe page has no body")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::client::AtlassianClient;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The ID the mock site gives the probe page.
    const PAGE_ID: &str = "5550001";

    /// The ID the mock site gives the probe comment.
    const COMMENT_ID: &str = "7770001";

    /// The address Confluence writes in place of a link to the probe page.
    const PAGE_ADDRESS: &str = "https://example.atlassian.net/wiki/spaces/ENG/pages/5550001";

    /// The probe page, written to by a create or an update.
    const PAGE: Written<'static> = Written {
        page: PAGE_ID,
        comment: None,
    };

    /// The probe comment.
    const COMMENT: Written<'static> = Written {
        page: PAGE_ID,
        comment: Some(COMMENT_ID),
    };

    /// The address Confluence writes in place of a link in the probe comment.
    const COMMENT_ADDRESS: &str =
        "https://example.atlassian.net/wiki/spaces/ENG/pages/5550001?focusedCommentId=7770001";

    /// The `href` Confluence stores for `row` sent with `write`, as the
    /// tables say, writing `own` for the page's or comment's own address.
    fn as_stored(row: &Row, write: LinkWrite, own: &str) -> String {
        match row.stored(write) {
            Stored::Kept => line_feeds(row.href),
            Stored::Hash => "#".to_string(),
            Stored::PageAddress | Stored::CommentAddress => own.to_string(),
            Stored::Dropped(want) if want[1..].chars().all(char::is_whitespace) => own.to_string(),
            Stored::Dropped(want) => want.to_string(),
        }
    }

    /// The body Confluence stores for every row sent with `write`, as the
    /// tables say.
    fn confluence_body(write: LinkWrite, own: &str) -> Value {
        let stored: Vec<String> = rows()
            .iter()
            .map(|row| as_stored(row, write, own))
            .collect();
        let hrefs: Vec<&str> = stored.iter().map(String::as_str).collect();
        linked_body(&hrefs)
    }

    #[test]
    fn rows_hold_every_table_row_in_order() {
        let rows = rows();
        assert_eq!(
            rows.len(),
            KEPT.len() + REWRITTEN.len() + FRAGMENTS.len() + SITE_ADDRESSES.len()
        );
        let site = rows[KEPT.len() + REWRITTEN.len() + FRAGMENTS.len()];
        assert_eq!(site.href, SITE_ADDRESSES[0]);
        assert_eq!(site.comment, Stored::Kept);
        let first = rows[0];
        assert_eq!(first.href, KEPT[0]);
        let rewritten = rows[KEPT.len()];
        assert_eq!(rewritten.href, REWRITTEN[0]);
        for write in WRITES {
            assert_eq!(first.stored(write), Stored::Kept);
            assert_eq!(rewritten.stored(write), Stored::Hash);
        }
        // `#` is stored differently on each request.
        let fragment = rows[KEPT.len() + REWRITTEN.len()];
        assert_eq!(fragment.href, "#");
        assert_eq!(fragment.stored(LinkWrite::Create), Stored::PageAddress);
        assert_eq!(fragment.stored(LinkWrite::Update), Stored::Kept);
        assert_eq!(fragment.stored(LinkWrite::Comment), Stored::Kept);
        let comment = rows.iter().find(|row| row.href == "#section").unwrap();
        assert_eq!(comment.stored(LinkWrite::Comment), Stored::CommentAddress);
    }

    #[test]
    fn the_probe_body_links_each_row_by_its_label() {
        let rows = rows();
        let body = serde_json::to_value(probe_body(&rows).unwrap()).unwrap();
        let hrefs = stored_hrefs(&body);
        assert_eq!(hrefs.len(), rows.len());
        for (index, row) in rows.iter().enumerate() {
            assert_eq!(hrefs[&label(index)], row.href, "{index}");
        }
    }

    #[test]
    fn stored_hrefs_finds_links_at_any_depth_and_keeps_the_first() {
        let body = json!({
            "type": "doc",
            "content": [
                { "type": "bulletList", "content": [{ "type": "listItem", "content": [{
                    "type": "paragraph",
                    "content": [
                        { "type": "text", "text": "r0", "marks": [
                            { "type": "strong" },
                            { "type": "link", "attrs": { "href": "/deep" } },
                        ] },
                        { "type": "text", "text": "r0", "marks": [
                            { "type": "link", "attrs": { "href": "/second" } },
                        ] },
                    ],
                }] }] },
                { "type": "paragraph", "content": [
                    { "type": "text", "text": "r1" },
                    { "type": "text", "text": "r2", "marks": [{ "type": "em" }] },
                    { "type": "text", "text": "r3", "marks": [{ "type": "link" }] },
                ] },
            ],
        });
        let hrefs = stored_hrefs(&body);
        assert_eq!(hrefs.len(), 1);
        assert_eq!(hrefs["r0"], "/deep");
    }

    #[test]
    fn an_id_is_named_only_as_a_whole_number() {
        assert!(names_id(PAGE_ADDRESS, PAGE_ID));
        assert!(names_id(COMMENT_ADDRESS, COMMENT_ID));
        assert!(names_id("5550001", PAGE_ID));
        assert!(!names_id("/pages/55500012", PAGE_ID));
        assert!(!names_id("/pages/15550001", PAGE_ID));
        assert!(names_id("/pages/15550001/5550001", PAGE_ID));
        assert!(!names_id("#", PAGE_ID));
        assert!(!names_id(PAGE_ADDRESS, ""));
    }

    #[test]
    fn a_stored_href_is_told_apart_from_the_page_s_and_comment_s_address() {
        let of =
            |stored: &str, sent, written| StoredHref::of(Some(&stored.to_string()), sent, written);
        assert_eq!(StoredHref::of(None, "#", PAGE), StoredHref::Missing);
        assert_eq!(of(PAGE_ADDRESS, "#", PAGE), StoredHref::PageAddress);
        assert_eq!(of(PAGE_ADDRESS, "#x", COMMENT), StoredHref::PageAddress);
        assert_eq!(
            of(COMMENT_ADDRESS, "#x", COMMENT),
            StoredHref::CommentAddress
        );
        // Without a comment, its ID is just a number.
        assert_eq!(
            of(
                COMMENT_ADDRESS,
                "#x",
                Written {
                    page: "1",
                    comment: None
                }
            ),
            StoredHref::Href(COMMENT_ADDRESS.to_string())
        );
        assert_eq!(of("#", "#x", PAGE), StoredHref::Href("#".to_string()));
        // An href stored as sent is kept, though it holds an ID.
        let tel = "tel:5550001";
        assert_eq!(of(tel, tel, PAGE), StoredHref::Href(tel.to_string()));
        assert_eq!(
            of("a\nb5550001", "a\rb5550001", PAGE),
            StoredHref::Href("a\nb5550001".to_string())
        );
    }

    #[test]
    fn each_stored_form_matches_its_row() {
        let href = |s: &str| StoredHref::Href(s.to_string());
        let page = StoredHref::PageAddress;
        let comment = StoredHref::CommentAddress;
        assert!(matches(Stored::Kept, "/a", &href("/a")));
        assert!(matches(Stored::Kept, "a\r\nb\rc", &href("a\nb\nc")));
        assert!(!matches(Stored::Kept, "/a", &href("#")));
        assert!(!matches(Stored::Kept, "/a", &page));
        assert!(matches(Stored::Hash, "a b", &href("#")));
        assert!(!matches(Stored::Hash, "a b", &href("a b")));
        assert!(matches(Stored::PageAddress, "#", &page));
        assert!(!matches(Stored::PageAddress, "#", &comment));
        assert!(!matches(Stored::PageAddress, "#", &href("#")));
        assert!(matches(Stored::CommentAddress, "#x", &comment));
        assert!(!matches(Stored::CommentAddress, "#x", &page));
        assert!(matches(Stored::Dropped("#ab"), "#a\u{fffe}b", &href("#ab")));
        assert!(!matches(Stored::Dropped("#ab"), "#a\u{fffe}b", &page));
        assert!(matches(Stored::Dropped("#"), "#\u{fffe}", &page));
        assert!(matches(Stored::Dropped("# "), "# \u{fffe}", &page));
        assert!(matches(
            Stored::Dropped("#\u{2003}"),
            "#\u{2003}\u{fffe}",
            &page
        ));
        assert!(!matches(Stored::Dropped("#"), "#\u{fffe}", &comment));
        for expected in [Stored::Kept, Stored::Hash, Stored::PageAddress] {
            assert!(!matches(expected, "/a", &StoredHref::Missing));
        }
    }

    #[test]
    fn a_mismatch_says_what_was_sent_expected_and_stored() {
        let mismatch = |stored| {
            Mismatch {
                write: LinkWrite::Update,
                href: "#a b",
                expected: Stored::Kept,
                stored,
            }
            .to_string()
        };
        assert_eq!(
            mismatch(StoredHref::Href("#".into())),
            r##"Update "#a b": expected Kept, stored "#""##
        );
        assert_eq!(
            mismatch(StoredHref::Missing),
            r##"Update "#a b": expected Kept, found no link"##
        );
        assert_eq!(
            mismatch(StoredHref::PageAddress),
            r##"Update "#a b": expected Kept, stored the page's own address"##
        );
        assert_eq!(
            mismatch(StoredHref::CommentAddress),
            r##"Update "#a b": expected Kept, stored the comment's own address"##
        );
    }

    #[test]
    fn a_mismatch_passes_on_a_failed_write() {
        /// A writer that takes nothing.
        struct Refusing;
        impl fmt::Write for Refusing {
            fn write_str(&mut self, _: &str) -> fmt::Result {
                Err(fmt::Error)
            }
        }
        let mismatch = Mismatch {
            write: LinkWrite::Create,
            href: "/a",
            expected: Stored::Kept,
            stored: StoredHref::Missing,
        };
        assert!(fmt::write(&mut Refusing, format_args!("{mismatch}")).is_err());
    }

    #[test]
    fn a_scrubbed_error_names_the_page_by_its_title() {
        let e = anyhow::anyhow!("Page 5550001 not found").context("Failed to read the probe page");
        assert_eq!(
            scrubbed(&e, PAGE_ID, "probe-links-1").to_string(),
            r#"Failed to read the probe page: Page "probe-links-1" not found"#
        );
    }

    #[test]
    fn a_body_stored_as_the_tables_say_has_no_mismatches() {
        let rows = rows();
        for (write, written, own) in [
            (LinkWrite::Create, PAGE, PAGE_ADDRESS),
            (LinkWrite::Update, PAGE, PAGE_ADDRESS),
            (LinkWrite::Comment, COMMENT, COMMENT_ADDRESS),
        ] {
            let body = confluence_body(write, own);
            assert_eq!(compare(&rows, write, &body, written), [], "{write:?}");
        }
    }

    #[test]
    fn a_row_stored_otherwise_or_lost_is_a_mismatch() {
        let rows = &rows()[..3];
        let body = linked_body(&[rows[0].href, "#"]);
        assert_eq!(
            compare(rows, LinkWrite::Update, &body, PAGE),
            [
                Mismatch {
                    write: LinkWrite::Update,
                    href: rows[1].href,
                    expected: Stored::Kept,
                    stored: StoredHref::Href("#".into()),
                },
                Mismatch {
                    write: LinkWrite::Update,
                    href: rows[2].href,
                    expected: Stored::Kept,
                    stored: StoredHref::Missing,
                },
            ]
        );
    }

    /// How the mock site answers a run of the probe.
    struct Site {
        /// The status of the update.
        update: u16,
        /// The body of the response to the new comment.
        comment_created: Value,
        /// The comments listed on the page.
        comments: Value,
        /// The status of the move to the trash.
        trash: u16,
        /// The body the page holds after the update, if not as the tables
        /// say.
        updated: Option<Value>,
    }

    impl Default for Site {
        fn default() -> Self {
            Self {
                update: 200,
                comment_created: json!({ "id": COMMENT_ID }),
                comments: json!([comment(
                    COMMENT_ID,
                    Some(&confluence_body(LinkWrite::Comment, COMMENT_ADDRESS))
                )]),
                trash: 204,
                updated: None,
            }
        }
    }

    /// A footer comment in a listing, with `body` if given.
    fn comment(id: &str, body: Option<&Value>) -> Value {
        let mut comment = json!({
            "id": id,
            "version": { "number": 1, "authorId": "a1", "createdAt": "2026-01-01T00:00:00Z" },
        });
        if let Some(body) = body {
            comment["body"] = json!({ "atlas_doc_format": { "value": body.to_string() } });
        }
        comment
    }

    /// The probe page as the mock site returns it, holding `body`.
    fn page(body: &Value) -> Value {
        json!({
            "id": PAGE_ID,
            "title": "probe-links-1",
            "status": "current",
            "spaceId": "98765",
            "version": { "number": 1 },
            "body": { "atlas_doc_format": { "value": body.to_string() } },
        })
    }

    /// Starts a mock site that answers each request of a run of the probe as
    /// `site` says, and expects the page to be moved to the trash once.
    async fn mock_site(site: Site) -> MockServer {
        let server = MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": PAGE_ID })))
            .expect(1)
            .mount(&server)
            .await;
        let page_path = format!("/wiki/api/v2/pages/{PAGE_ID}");
        // Read back after the create, then read again by the update.
        Mock::given(method("GET"))
            .and(path(page_path.clone()))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(page(&confluence_body(LinkWrite::Create, PAGE_ADDRESS))),
            )
            .up_to_n_times(2)
            .mount(&server)
            .await;
        let updated = site
            .updated
            .unwrap_or_else(|| confluence_body(LinkWrite::Update, PAGE_ADDRESS));
        Mock::given(method("GET"))
            .and(path(page_path.clone()))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(&updated)))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "key": "ENG" })))
            .mount(&server)
            .await;
        Mock::given(method("PUT"))
            .and(path(page_path.clone()))
            .respond_with(ResponseTemplate::new(site.update).set_body_json(json!({})))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/footer-comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(site.comment_created))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("{page_path}/footer-comments")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({ "results": site.comments })),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(page_path))
            .respond_with(ResponseTemplate::new(site.trash))
            .expect(1)
            .mount(&server)
            .await;
        server
    }

    /// Runs the probe against `server`.
    async fn probe(server: &MockServer) -> Result<ProbeReport> {
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        run_link_probe(&ConfluenceApi::new(client), "ENG", "probe-links-1").await
    }

    /// The error of a run of the probe against a site answering as `site`
    /// says, with its causes.
    async fn probe_error(site: Site) -> String {
        let server = mock_site(site).await;
        format!("{:#}", probe(&server).await.unwrap_err())
    }

    #[tokio::test]
    async fn a_site_storing_every_row_as_the_tables_say_passes() {
        let server = mock_site(Site::default()).await;
        let report = probe(&server).await.unwrap();
        let rows = rows().len();
        assert_eq!(
            report,
            ProbeReport {
                rows,
                checked: rows * 3,
                mismatches: Vec::new(),
            }
        );

        // Each write sent the body holding every row, and the page was moved
        // to the trash, not purged.
        let requests = server.received_requests().await.unwrap();
        let sent = |verb: &str, at: &str| -> Value {
            let request = requests
                .iter()
                .find(|r| r.method.as_str() == verb && r.url.path() == at)
                .unwrap();
            let request: Value = serde_json::from_slice(&request.body).unwrap();
            serde_json::from_str(request["body"]["value"].as_str().unwrap()).unwrap()
        };
        let body = serde_json::to_value(probe_body(&super::rows()).unwrap()).unwrap();
        assert_eq!(sent("POST", "/wiki/api/v2/pages"), body);
        assert_eq!(sent("PUT", &format!("/wiki/api/v2/pages/{PAGE_ID}")), body);
        assert_eq!(sent("POST", "/wiki/api/v2/footer-comments"), body);
        let trash = requests
            .iter()
            .find(|r| r.method.as_str() == "DELETE")
            .unwrap();
        assert_eq!(trash.url.query(), None);
    }

    #[tokio::test]
    async fn a_row_the_site_stores_otherwise_is_reported() {
        let mut updated = confluence_body(LinkWrite::Update, PAGE_ADDRESS);
        updated["content"][0]["content"][0]["marks"][0]["attrs"]["href"] = json!("#");
        let server = mock_site(Site {
            updated: Some(updated),
            ..Site::default()
        })
        .await;
        let report = probe(&server).await.unwrap();
        assert_eq!(
            report.mismatches,
            [Mismatch {
                write: LinkWrite::Update,
                href: KEPT[0],
                expected: Stored::Kept,
                stored: StoredHref::Href("#".into()),
            }]
        );
    }

    #[tokio::test]
    async fn a_comment_the_site_does_not_name_is_found_in_the_listing() {
        let server = mock_site(Site {
            comment_created: json!({}),
            ..Site::default()
        })
        .await;
        assert_eq!(probe(&server).await.unwrap().mismatches, []);
    }

    #[tokio::test]
    async fn a_failed_replay_still_moves_the_page_to_the_trash() {
        let error = probe_error(Site {
            update: 500,
            ..Site::default()
        })
        .await;
        assert!(
            error.starts_with("Failed to update the probe page"),
            "{error}"
        );
    }

    #[tokio::test]
    async fn a_missing_comment_fails_the_probe() {
        let error = probe_error(Site {
            comments: json!([comment("123", None)]),
            ..Site::default()
        })
        .await;
        assert_eq!(error, "The probe comment was not found on the probe page");
    }

    #[tokio::test]
    async fn a_comment_without_a_body_fails_the_probe() {
        let error = probe_error(Site {
            comments: json!([comment(COMMENT_ID, None)]),
            ..Site::default()
        })
        .await;
        assert_eq!(error, "The probe comment has no body");
    }

    #[tokio::test]
    async fn a_page_left_out_of_the_trash_is_named_by_its_title() {
        let error = probe_error(Site {
            trash: 500,
            ..Site::default()
        })
        .await;
        assert!(
            error.starts_with("The probe page \"probe-links-1\" was not moved to the trash: "),
            "{error}"
        );
        assert!(!error.contains(PAGE_ID), "{error}");
    }

    #[tokio::test]
    async fn a_page_the_site_cannot_find_to_trash_is_not_named_by_its_id() {
        let error = probe_error(Site {
            trash: 404,
            ..Site::default()
        })
        .await;
        assert!(
            error.contains(r#"Page "probe-links-1" not found"#),
            "{error}"
        );
        assert!(!error.contains(PAGE_ID), "{error}");
    }

    #[tokio::test]
    async fn a_failed_replay_and_trash_are_both_reported() {
        let error = probe_error(Site {
            update: 500,
            trash: 500,
            ..Site::default()
        })
        .await;
        assert!(
            error.starts_with(
                "The probe page \"probe-links-1\" was not moved to the trash either: "
            ),
            "{error}"
        );
        assert!(error.contains("Failed to update the probe page"), "{error}");
    }

    #[tokio::test]
    async fn a_page_without_a_body_fails_the_probe() {
        let server = MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "id": PAGE_ID })))
            .mount(&server)
            .await;
        let mut bodiless = page(&json!({}));
        bodiless.as_object_mut().unwrap().remove("body");
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/pages/{PAGE_ID}")))
            .respond_with(ResponseTemplate::new(200).set_body_json(bodiless))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/spaces/98765"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({ "key": "ENG" })))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(path(format!("/wiki/api/v2/pages/{PAGE_ID}")))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let error = format!("{:#}", probe(&server).await.unwrap_err());
        assert_eq!(error, "The probe page has no body");
    }

    #[tokio::test]
    async fn a_page_that_cannot_be_created_is_not_trashed() {
        let server = MockServer::start().await;
        crate::test_support::mount_title_lookup(&server, "98765", json!([])).await;
        Mock::given(method("POST"))
            .and(path("/wiki/api/v2/pages"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no"))
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .expect(0)
            .mount(&server)
            .await;
        let error = format!("{:#}", probe(&server).await.unwrap_err());
        assert!(
            error.starts_with("Failed to create the probe page"),
            "{error}"
        );
    }
}
