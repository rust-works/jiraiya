//! Writes the rendered HTML of a page or blog post as a page to open in a
//! browser (rust-works/jiraiya#477).
//!
//! The HTML is remote content written by other people, and the result is opened
//! from the reader's disk, so nothing of it is passed through: the page is read
//! into a tree and written again, from a list of what may be kept.
//!
//! - Only the elements of [`KEPT_ELEMENTS`], links and images are written; any
//!   other element is dropped, keeping its text. Scripts, styles, `svg`, form
//!   fields and frames are dropped with their content.
//! - No attribute is copied without being checked: there are no event handlers,
//!   and a `style` keeps its colours and alignment only.
//! - Nothing is loaded from elsewhere. An image is shown only from a raster
//!   image file of the export ([`SHOWN_EXTENSIONS`]); any other becomes a link
//!   to it, which only a click follows.
//! - A link is kept only when it is an `http`, `https` or `mailto` one, or leads
//!   to a page or a file of the export.
//! - The document also carries a Content-Security-Policy that stops scripts,
//!   frames, forms and remote loading, should anything get past the above.
//! - It holds the marker of a rendered view, so it is refused as input.

use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::ops::Range;

use url::Url;

use super::{
    file_name, parse, sanitize, Element, Limits, Node, DECORATIVE_IMAGES, MAX_URL_BYTES, MEDIA_HOST,
};
use crate::atlassian::confluence_rendered::MARKER_START;

/// The elements written as they are.
const KEPT_ELEMENTS: [&str; 66] = [
    "abbr",
    "acronym",
    "address",
    "article",
    "aside",
    "b",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "details",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "i",
    "ins",
    "kbd",
    "li",
    "mark",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "section",
    "small",
    "span",
    "strike",
    "strong",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "time",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
];

/// The kept elements that have no content or end tag.
const VOID: [&str; 4] = ["br", "col", "hr", "wbr"];

/// The attributes read from the page; which of them are written depends on the
/// element.
const READ_ATTRIBUTES: [&str; 22] = [
    "alt",
    "class",
    "colspan",
    "data-emoji-fallback",
    "data-highlight-colour",
    "data-image-src",
    "data-linked-resource-container-id",
    "data-linked-resource-default-alias",
    "data-linked-resource-id",
    "data-linked-resource-type",
    "data-media-id",
    "data-syntaxhighlighter-params",
    "datetime",
    "height",
    "href",
    "id",
    "rowspan",
    "src",
    "start",
    "style",
    "title",
    "width",
];

/// The file names an image of the export may be shown from: raster images,
/// which hold nothing to run. An SVG is a document that can hold script, which
/// opening the image on its own would run, outside the page's policy.
const SHOWN_EXTENSIONS: [&str; 7] = ["avif", "bmp", "gif", "jpeg", "jpg", "png", "webp"];

/// The file names a link of the export may open: what a browser shows or saves
/// without running anything in it. A link to another file, such as an HTML or
/// SVG attachment, goes to the site instead.
const LINKED_EXTENSIONS: [&str; 24] = [
    "avif", "bmp", "csv", "doc", "docx", "gif", "gz", "jpeg", "jpg", "json", "md", "mov", "mp3",
    "mp4", "odp", "ods", "odt", "pdf", "png", "pptx", "txt", "webp", "xlsx", "zip",
];

/// The policy of an exported page: nothing runs and nothing is loaded but the
/// export's own images and the style in the page.
const CONTENT_SECURITY_POLICY: &str = "default-src 'none'; img-src 'self' file:; \
                                       style-src 'unsafe-inline'; base-uri 'none'; \
                                       form-action 'none'";

const STYLE: &str = "\
body{font-family:-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,sans-serif;line-height:1.5;\
max-width:60rem;margin:0 auto;padding:1rem 1.5rem;color:#172b4d;background:#fff}\
a{color:#0c66e4}img{max-width:100%;height:auto}\
pre{background:#f4f5f7;padding:.75rem;overflow-x:auto;border-radius:3px}\
code,kbd,samp,tt{font-family:ui-monospace,SFMono-Regular,Menlo,monospace;font-size:.9em}\
table{border-collapse:collapse;margin:.5rem 0}\
td,th{border:1px solid #c1c7d0;padding:.35rem .6rem;vertical-align:top}th{background:#f4f5f7}\
blockquote{border-left:3px solid #c1c7d0;margin-left:0;padding-left:1rem}\
.confluence-information-macro,.panel{border:1px solid #c1c7d0;border-radius:3px;\
padding:0 .8rem;margin:.75rem 0}\
.confluence-information-macro-information{border-color:#0c66e4;background:#e9f2ff}\
.confluence-information-macro-tip{border-color:#22a06b;background:#dcfff1}\
.confluence-information-macro-note{border-color:#e2b203;background:#fff7d6}\
.confluence-information-macro-warning{border-color:#c9372c;background:#ffeceb}\
.status-macro{display:inline-block;padding:0 .4rem;border-radius:3px;background:#dfe1e6;\
font-size:.8em;font-weight:700}\
.aui-lozenge-complete{background:#cce0ff}.aui-lozenge-success{background:#baf3db}\
.aui-lozenge-current{background:#f8e6a0}.aui-lozenge-error{background:#ffd5d2}\
.aui-lozenge-moved{background:#dfd8fd}\
.expand-control-text{font-weight:600}\
.inline-task-list{list-style:none;padding-left:0}\
.inline-task-list li::before{content:'\\2610\\00a0'}\
.inline-task-list li.checked::before{content:'\\2611\\00a0'}\
.image-center-wrapper,.image-center{display:block;margin-left:auto;margin-right:auto;\
text-align:center}\
.jiraiya-nav,.jiraiya-meta,.jiraiya-missing{color:#626f86;font-size:.9em}\
.jiraiya-appendix{border-top:1px solid #c1c7d0;margin-top:2rem}";

/// The files of the export that a page can show or link to.
pub(crate) trait LocalFiles {
    /// The address, from the page being written, of exported page `id`.
    fn page(&self, id: &str) -> Option<String>;

    /// The file of the export holding an attachment.
    fn attachment(&self, attachment: &AttachmentRef) -> Option<LocalFile>;
}

/// A file of the export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalFile {
    /// Its address from the page being written.
    pub(crate) href: String,
    /// Its name on disk.
    pub(crate) name: String,
}

/// An attachment as a page's HTML names it, by whichever of these it has.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct AttachmentRef {
    /// The page or blog post holding it.
    pub(crate) container: String,
    /// Its file name on the site.
    pub(crate) name: Option<String>,
    /// Its attachment ID, with or without `att`.
    pub(crate) attachment_id: Option<String>,
    /// Its media file ID.
    pub(crate) file_id: Option<String>,
}

/// The body of a page, made safe to open.
#[derive(Debug, Default)]
pub(crate) struct CleanBody {
    /// The HTML of the body.
    pub(crate) html: String,
    /// Whether the page was too large to write in full.
    pub(crate) cut: bool,
    /// Images shown as a link or a name, not being files of the export.
    pub(crate) images_left_out: usize,
    /// The pages and blog posts holding attachments the body names that the
    /// export has no file for.
    pub(crate) missing_from: BTreeSet<String>,
    /// The links of [`html`](Self::html) to other exported pages, in order.
    pub(crate) page_links: Vec<PageLink>,
}

/// A link to another exported page, by where its `href` attribute was written.
///
/// What a page links to is found again this way, never by reading the written
/// HTML, in which a page's own text can look like markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PageLink {
    /// The ID of the page linked to.
    pub(crate) id: String,
    /// The bytes of ` href="…"`.
    pub(crate) at: Range<usize>,
    /// What follows `#` in the address.
    pub(crate) fragment: Option<String>,
}

/// ` href="address"`.
fn href_attribute(address: &str) -> String {
    format!(" href=\"{}\"", escape(address))
}

/// Makes the body of page or blog post `page_id` safe to open, its links and
/// images leading to the export's `files` where they can. Relative addresses
/// resolve against `instance_url`.
pub(crate) fn clean_body(
    html: &str,
    instance_url: &str,
    page_id: &str,
    files: &dyn LocalFiles,
) -> CleanBody {
    let limits = Limits::default();
    let mut end = html.len().min(limits.html_bytes);
    while !html.is_char_boundary(end) {
        end -= 1;
    }
    let (root, nodes_cut) = parse(&html[..end], limits, &READ_ATTRIBUTES);
    let mut cleaner = Cleaner {
        site: Url::parse(instance_url).ok(),
        page_id,
        files,
        body: CleanBody {
            cut: nodes_cut || end < html.len(),
            ..CleanBody::default()
        },
        in_link: false,
    };
    cleaner.children(&root);
    cleaner.body
}

/// `text` as HTML text or a double-quoted attribute value, without control and
/// bidirectional-override characters.
pub(crate) fn escape(text: &str) -> String {
    let text = sanitize(text);
    let mut escaped = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            c => escaped.push(c),
        }
    }
    escaped
}

/// Where a link of the page goes.
enum Target {
    /// Within the export: a place in this page or a file.
    Local(String),
    /// Another page of the export, at `address`.
    Page {
        id: String,
        address: String,
        fragment: Option<String>,
    },
    /// Out of the export, on the site or elsewhere.
    Remote(String),
}

struct Cleaner<'a> {
    site: Option<Url>,
    page_id: &'a str,
    files: &'a dyn LocalFiles,
    body: CleanBody,
    /// Whether a link is being written, which another cannot go inside.
    in_link: bool,
}

impl Cleaner<'_> {
    fn children(&mut self, element: &Element) {
        for child in &element.children {
            match child {
                Node::Text(text) => self.body.html.push_str(&escape(text)),
                Node::Element(element) => self.element(element),
            }
        }
    }

    fn element(&mut self, element: &Element) {
        let name = element.name.as_str();
        match name {
            "a" => self.link(element),
            "img" => self.image(element),
            "iframe" => self.frame(element),
            _ => {
                let kept = KEPT_ELEMENTS.iter().find(|kept| **kept == name);
                let Some(kept) = kept else {
                    self.children(element);
                    return;
                };
                let _ = write!(self.body.html, "<{kept}");
                self.attributes(element, kept);
                self.body.html.push('>');
                if VOID.contains(kept) {
                    return;
                }
                self.children(element);
                let _ = write!(self.body.html, "</{kept}>");
            }
        }
    }

    /// Writes ` name="value"`.
    fn attribute(&mut self, name: &str, value: &str) {
        let _ = write!(self.body.html, " {name}=\"{}\"", escape(value));
    }

    /// Writes the attributes of `element` that an element named `name` keeps.
    fn attributes(&mut self, element: &Element, name: &str) {
        if let Some(id) = element.attribute("id").filter(|id| !id.is_empty()) {
            self.attribute("id", id);
        }
        let classes: Vec<&str> = element
            .attribute("class")
            .unwrap_or_default()
            .split_ascii_whitespace()
            .filter(|class| {
                class
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
            })
            .collect();
        if !classes.is_empty() {
            self.attribute("class", &classes.join(" "));
        }
        if let Some(title) = element.attribute("title") {
            self.attribute("title", title);
        }
        let numbers: &[&str] = match name {
            "td" | "th" => &["colspan", "rowspan"],
            "ol" => &["start"],
            _ => &[],
        };
        for number in numbers {
            if let Some(value) = element.attribute(number).filter(|v| is_number(v)) {
                self.attribute(number, value);
            }
        }
        if name == "time" {
            if let Some(datetime) = element.attribute("datetime") {
                self.attribute("datetime", datetime);
            }
        }
        let mut style = element
            .attribute("style")
            .map(kept_style)
            .unwrap_or_default();
        if let Some(colour) = element
            .attribute("data-highlight-colour")
            .filter(|colour| is_colour(colour))
        {
            let _ = write!(style, "background-color:{colour};");
        }
        if !style.is_empty() {
            self.attribute("style", &style);
        }
    }

    /// `address` as a URL, resolved against the site, when it is one that is
    /// kept.
    fn url(&self, address: &str) -> Option<Url> {
        let address = address.trim();
        if address.is_empty() {
            return None;
        }
        let url = match Url::parse(address) {
            Ok(url) => url,
            Err(url::ParseError::RelativeUrlWithoutBase) => {
                self.site.as_ref()?.join(address).ok()?
            }
            Err(_) => return None,
        };
        let kept = matches!(url.scheme(), "http" | "https" | "mailto")
            && url.username().is_empty()
            && url.password().is_none()
            // Its addresses carry an access token, and do not work without it.
            && url.host_str() != Some(MEDIA_HOST)
            && url.as_str().len() <= MAX_URL_BYTES;
        kept.then_some(url)
    }

    fn is_on_site(&self, url: &Url) -> bool {
        self.site
            .as_ref()
            .is_some_and(|site| site.origin() == url.origin())
    }

    /// Where the link `element` goes, if it is kept.
    fn target(&mut self, element: &Element) -> Option<Target> {
        let href = element.attribute("href")?.trim();
        if href.starts_with('#') {
            return Some(Target::Local(href.to_string()));
        }
        let url = self.url(href)?;
        if !self.is_on_site(&url) {
            return Some(Target::Remote(url.into()));
        }
        if let Some(attachment) = self.attachment_at(&url) {
            let file = self.files.attachment(&attachment);
            if file.is_none() {
                self.body.missing_from.insert(attachment.container);
            }
            return Some(match file.filter(|file| may_be_linked(&file.name)) {
                Some(file) => Target::Local(file.href),
                None => Target::Remote(url.into()),
            });
        }
        let page = linked_page(&url).or_else(|| {
            matches!(
                element.attribute("data-linked-resource-type"),
                Some("page" | "blogpost")
            )
            .then(|| element.attribute("data-linked-resource-id"))
            .flatten()
            .map(str::to_string)
        });
        let local = page.and_then(|id| Some((self.files.page(&id)?, id)));
        Some(match local {
            Some((address, id)) => Target::Page {
                id,
                address,
                fragment: url.fragment().map(str::to_string),
            },
            None => Target::Remote(url.into()),
        })
    }

    /// The attachment a link to `url`, on the site, is to: its download, or
    /// the preview of it on a page.
    fn attachment_at(&self, url: &Url) -> Option<AttachmentRef> {
        let preview = url
            .query_pairs()
            .find(|(key, _)| key == "preview")
            .map(|(_, value)| value.into_owned());
        if let Some(preview) = preview {
            let mut parts = preview.trim_start_matches('/').splitn(3, '/');
            let (container, id, name) = (parts.next()?, parts.next()?, parts.next()?);
            return Some(AttachmentRef {
                container: container.to_string(),
                name: Some(name.to_string()),
                attachment_id: Some(id.to_string()),
                file_id: None,
            });
        }
        downloaded_attachment(url)
    }

    fn link(&mut self, element: &Element) {
        let target = if self.in_link {
            None
        } else {
            self.target(element)
        };
        let Some(target) = target else {
            // An anchor to link to stays one.
            if let Some(id) = element.attribute("id").filter(|id| !id.is_empty()) {
                let _ = write!(self.body.html, "<span id=\"{}\">", escape(id));
                self.children(element);
                self.body.html.push_str("</span>");
            } else {
                self.children(element);
            }
            return;
        };
        self.body.html.push_str("<a");
        self.attributes(element, "a");
        match target {
            Target::Local(href) => self.attribute("href", &href),
            Target::Page {
                id,
                mut address,
                fragment,
            } => {
                if let Some(fragment) = &fragment {
                    address.push('#');
                    address.push_str(fragment);
                }
                let start = self.body.html.len();
                self.body.html.push_str(&href_attribute(&address));
                self.body.page_links.push(PageLink {
                    id,
                    at: start..self.body.html.len(),
                    fragment,
                });
            }
            Target::Remote(href) => {
                self.attribute("href", &href);
                self.attribute("rel", "noopener noreferrer");
            }
        }
        self.body.html.push('>');
        self.in_link = true;
        self.children(element);
        self.in_link = false;
        self.body.html.push_str("</a>");
    }

    /// The attachment an image shows, if its element or address says.
    fn shown_attachment(&self, image: &Element, url: Option<&Url>) -> Option<AttachmentRef> {
        let attribute = |name: &str| {
            image
                .attribute(name)
                .filter(|value| !value.is_empty())
                .map(str::to_string)
        };
        let mut attachment = url
            .and_then(|url| {
                if url.host_str() == Some(MEDIA_HOST) {
                    let mut segments = url.path_segments()?;
                    return (segments.next()? == "file").then(|| AttachmentRef {
                        file_id: segments.next().map(str::to_string),
                        ..AttachmentRef::default()
                    });
                }
                if self.is_on_site(url) {
                    downloaded_attachment(url)
                } else {
                    None
                }
            })
            .unwrap_or_default();
        if let Some(container) = attribute("data-linked-resource-container-id") {
            attachment.container = container;
        }
        attachment.attachment_id = attribute("data-linked-resource-id");
        attachment.file_id = attachment.file_id.or_else(|| attribute("data-media-id"));
        if attachment.name.is_none() {
            attachment.name = attribute("data-linked-resource-default-alias");
        }
        let named_by_id = attachment.attachment_id.is_some() || attachment.file_id.is_some();
        // Without a container it is the page's own.
        if attachment.container.is_empty() && named_by_id {
            attachment.container = self.page_id.to_string();
        }
        (!attachment.container.is_empty()).then_some(attachment)
    }

    fn image(&mut self, image: &Element) {
        if DECORATIVE_IMAGES.iter().any(|class| image.has_class(class)) {
            return;
        }
        if let Some(emoji) = image.attribute("data-emoji-fallback") {
            self.body.html.push_str(&escape(emoji));
            return;
        }
        let alt = image.attribute("alt").unwrap_or_default();
        if image.has_class("emoticon") {
            self.body.html.push_str(&escape(alt));
            return;
        }
        let address = image
            .attribute("data-image-src")
            .or_else(|| image.attribute("src"))
            .unwrap_or_default();
        if image.has_class("wysiwyg-unknown-macro") {
            let name = self
                .url(address)
                .and_then(|url| {
                    url.query_pairs()
                        .find(|(key, _)| key == "name")
                        .map(|(_, name)| name.into_owned())
                })
                .unwrap_or_else(|| "unknown".to_string());
            self.left_out("macro not rendered by Confluence", &name, "");
            return;
        }
        // Parsed without the limits of a link, which drop the media service's.
        let source = Url::options()
            .base_url(self.site.as_ref())
            .parse(address.trim())
            .ok();
        if let Some(attachment) = self.shown_attachment(image, source.as_ref()) {
            match self.files.attachment(&attachment) {
                Some(file) if may_be_shown(&file.name) => {
                    self.body.html.push_str("<img");
                    self.attributes(image, "img");
                    self.attribute("src", &file.href);
                    self.attribute("alt", alt);
                    for size in ["width", "height"] {
                        if let Some(value) = image.attribute(size).filter(|v| is_number(v)) {
                            self.attribute(size, value);
                        }
                    }
                    self.body.html.push('>');
                    return;
                }
                Some(_) => {}
                None => {
                    self.body.missing_from.insert(attachment.container);
                }
            }
        }
        // A small picture beside a name, such as an issue type's, is no loss.
        if image.has_class("icon") {
            self.body.html.push_str(&escape(alt));
            return;
        }
        self.body.images_left_out += 1;
        let name = if alt.is_empty() {
            image
                .attribute("data-linked-resource-default-alias")
                .map(str::to_string)
                .or_else(|| file_name(address))
                .unwrap_or_default()
        } else {
            alt.to_string()
        };
        let name = if name.is_empty() { "image" } else { &name };
        self.left_out("image not in this export", name, address);
    }

    fn frame(&mut self, frame: &Element) {
        let address = frame.attribute("src").unwrap_or_default();
        self.left_out("embedded content not in this export", "open it", address);
    }

    /// Says what is not shown, linking to it where it is, if a link may.
    fn left_out(&mut self, what: &str, name: &str, address: &str) {
        let _ = write!(
            self.body.html,
            "<span class=\"jiraiya-missing\">[{}: ",
            escape(what)
        );
        match self.url(address).filter(|_| !self.in_link) {
            Some(url) => {
                let _ = write!(
                    self.body.html,
                    "<a href=\"{}\" rel=\"noopener noreferrer\">{}</a>",
                    escape(url.as_str()),
                    escape(name)
                );
            }
            None => self.body.html.push_str(&escape(name)),
        }
        self.body.html.push_str("]</span>");
    }
}

/// The attachment that `url` downloads.
fn downloaded_attachment(url: &Url) -> Option<AttachmentRef> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let ["wiki", "download", "attachments" | "thumbnails", container, name] = segments.as_slice()
    else {
        return None;
    };
    Some(AttachmentRef {
        container: (*container).to_string(),
        name: Some(
            percent_encoding::percent_decode_str(name)
                .decode_utf8_lossy()
                .into_owned(),
        ),
        ..AttachmentRef::default()
    })
}

/// The ID of the page or blog post that `url`, on the site, shows.
fn linked_page(url: &Url) -> Option<String> {
    let segments: Vec<&str> = url.path_segments()?.collect();
    let id = match segments.as_slice() {
        ["wiki", "spaces", _, "pages", id, ..] | ["wiki", "spaces", _, "blog", _, _, _, id, ..] => {
            (*id).to_string()
        }
        ["wiki", "pages", "viewpage.action"] => url
            .query_pairs()
            .find(|(key, _)| key == "pageId")?
            .1
            .into_owned(),
        _ => return None,
    };
    is_number(&id).then_some(id)
}

/// Whether a link of the export may open a file named `name`.
pub(crate) fn may_be_linked(name: &str) -> bool {
    has_extension(name, &LINKED_EXTENSIONS)
}

/// Whether an image of the export may be shown from a file named `name`.
fn may_be_shown(name: &str) -> bool {
    has_extension(name, &SHOWN_EXTENSIONS)
}

fn has_extension(name: &str, extensions: &[&str]) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(_, extension)| extensions.contains(&extension.to_ascii_lowercase().as_str()))
}

fn is_number(value: &str) -> bool {
    (1..=20).contains(&value.len()) && value.bytes().all(|b| b.is_ascii_digit())
}

/// Whether `value` is a colour and nothing more.
fn is_colour(value: &str) -> bool {
    let value = value.trim();
    if let Some(hex) = value.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8) && hex.bytes().all(|b| b.is_ascii_hexdigit());
    }
    if let Some(parts) = value
        .strip_prefix("rgba(")
        .or_else(|| value.strip_prefix("rgb("))
        .and_then(|rest| rest.strip_suffix(')'))
    {
        return parts
            .bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b',' | b'.' | b' ' | b'%'));
    }
    !value.is_empty() && value.bytes().all(|b| b.is_ascii_alphabetic())
}

/// The colour and alignment declarations of a `style`, and nothing else of it.
fn kept_style(style: &str) -> String {
    let mut kept = String::new();
    for declaration in style.split(';') {
        let Some((property, value)) = declaration.split_once(':') else {
            continue;
        };
        let property = property.trim().to_ascii_lowercase();
        let value = value.trim();
        let allowed = match property.as_str() {
            "color" | "background-color" => is_colour(value),
            "text-align" => matches!(
                value,
                "left" | "center" | "right" | "justify" | "start" | "end"
            ),
            _ => false,
        };
        if allowed {
            let _ = write!(kept, "{property}:{value};");
        }
    }
    kept
}

/// The start of an exported document, up to the content of its body.
fn head(title: &str, kind: &str) -> String {
    format!(
        "<!DOCTYPE html>\n\
         {MARKER_START}: an HTML export of Confluence content, to read in a browser. Never write \
         it back. -->\n\
         <html>\n<head>\n<meta charset=\"utf-8\">\n\
         <meta http-equiv=\"Content-Security-Policy\" content=\"{CONTENT_SECURITY_POLICY}\">\n\
         <meta name=\"referrer\" content=\"no-referrer\">\n\
         <meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\n\
         <meta name=\"jiraiya-export\" content=\"{kind}\">\n\
         <title>{}</title>\n<style>{STYLE}</style>\n</head>\n<body>\n",
        escape(title)
    )
}

const END: &str = "</body>\n</html>\n";

/// A link of an exported page's own navigation: what it shows and where it
/// goes within the export.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NavLink {
    /// The ID of the page.
    pub(crate) id: String,
    pub(crate) title: String,
    pub(crate) href: String,
}

/// An exported page around its body.
#[derive(Debug)]
pub(crate) struct PageDocument<'a> {
    pub(crate) title: &'a str,
    /// The export's list of pages, when it has one.
    pub(crate) contents: Option<String>,
    /// The exported pages above this one, the topmost first.
    pub(crate) above: Vec<NavLink>,
    pub(crate) space_key: &'a str,
    pub(crate) version: Option<u32>,
    /// The page on the site.
    pub(crate) on_site: String,
    pub(crate) body: &'a CleanBody,
    /// The exported pages below this one.
    pub(crate) below: Vec<NavLink>,
    /// The attachment files saved with the page, each with its path from it.
    pub(crate) attachments: Vec<LocalFile>,
    /// Whether an attachment the page may show could not be saved, so that a
    /// resume writes the page again.
    pub(crate) incomplete: bool,
}

impl PageDocument<'_> {
    /// The document, and where its links to other exported pages are.
    pub(crate) fn render(&self) -> (String, Vec<PageLink>) {
        let mut html = head(self.title, "page");
        // Marked while the document is only its head, so that no link moves.
        if self.incomplete {
            html = mark_incomplete(&html, true);
        }
        let mut links = Vec::new();
        if self.contents.is_some() || !self.above.is_empty() {
            html.push_str("<nav class=\"jiraiya-nav\">");
            let mut between = self.contents.as_ref().map_or("", |contents| {
                let _ = write!(html, "<a{}>Contents</a>", href_attribute(contents));
                " / "
            });
            for page in &self.above {
                html.push_str(between);
                push_page_link(&mut html, &mut links, page);
                between = " / ";
            }
            html.push_str("</nav>\n");
        }
        let _ = writeln!(html, "<h1>{}</h1>", escape(self.title));
        let version = self
            .version
            .map(|version| format!(", version {version}"))
            .unwrap_or_default();
        let _ = writeln!(
            html,
            "<p class=\"jiraiya-meta\">Space {}{version} &middot; \
             <a href=\"{}\" rel=\"noopener noreferrer\">on the site</a></p>",
            escape(self.space_key),
            escape(&self.on_site)
        );
        html.push_str("<main>\n");
        let start = html.len();
        html.push_str(&self.body.html);
        links.extend(self.body.page_links.iter().map(|link| PageLink {
            at: start + link.at.start..start + link.at.end,
            ..link.clone()
        }));
        html.push_str("\n</main>\n");
        if self.body.cut {
            html.push_str(
                "<p class=\"jiraiya-missing\">(cut short: the page is too large to export in \
                 full)</p>\n",
            );
        }
        if !self.below.is_empty() {
            html.push_str("<div class=\"jiraiya-appendix\"><h2>Pages below this one</h2><ul>");
            for page in &self.below {
                html.push_str("<li>");
                push_page_link(&mut html, &mut links, page);
                html.push_str("</li>");
            }
            html.push_str("</ul></div>\n");
        }
        if !self.attachments.is_empty() {
            html.push_str("<div class=\"jiraiya-appendix\"><h2>Attachments</h2><ul>");
            for file in &self.attachments {
                if may_be_linked(&file.name) {
                    let _ = write!(
                        html,
                        "<li><a href=\"{}\">{}</a></li>",
                        escape(&file.href),
                        escape(&file.name)
                    );
                } else {
                    let _ = write!(
                        html,
                        "<li>{} <span class=\"jiraiya-missing\">(saved in the attachments folder \
                         and not linked: an export links only to some types of file)</span></li>",
                        escape(&file.name)
                    );
                }
            }
            html.push_str("</ul></div>\n");
        }
        html.push_str(END);
        (html, links)
    }
}

/// Writes the anchor of `page` onto `html`, recording it in `links`.
fn push_page_link(html: &mut String, links: &mut Vec<PageLink>, page: &NavLink) {
    let start = html.len() + "<a".len();
    links.push(PageLink {
        id: page.id.clone(),
        at: start..start + href_attribute(&page.href).len(),
        fragment: None,
    });
    html.push_str(&anchor(page));
}

/// What a page holds when a resume is to write it again: one written by a run
/// that saved attachments, and one by a run that did not.
const INCOMPLETE_MARKS: [&str; 2] = [
    "<meta name=\"jiraiya-export-incomplete\" content=\"attachments\">",
    "<meta name=\"jiraiya-export-incomplete\" content=\"pages\">",
];

/// The head of the exported `document`. No page's text can be taken for markup
/// there: the only text of a page in it is the title, escaped.
fn head_of(document: &str) -> &str {
    document.split("</head>").next().unwrap_or(document)
}

/// The exported page `document`, saying that a resume is to write it again.
pub(crate) fn mark_incomplete(document: &str, with_attachments: bool) -> String {
    let head = head_of(document);
    if INCOMPLETE_MARKS.iter().any(|mark| head.contains(mark)) {
        return document.to_string();
    }
    let mark = INCOMPLETE_MARKS[usize::from(!with_attachments)];
    document.replacen("</head>", &format!("{mark}\n</head>"), 1)
}

/// Whether a resume is to write the exported page `document` again. A run that
/// saves no attachments leaves a page written with them as it is, which it
/// could only write with fewer.
pub(crate) fn is_to_be_rewritten(document: &str, with_attachments: bool) -> bool {
    let head = head_of(document);
    let [had_attachments, had_none] = INCOMPLETE_MARKS.map(|mark| head.contains(mark));
    had_none || (had_attachments && with_attachments)
}

/// The exported page `document` with each of its `links` that `elsewhere` gives
/// an address for leading there instead. `None` when none does.
pub(crate) fn relink(
    document: &str,
    links: &[PageLink],
    elsewhere: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    let mut relinked = String::with_capacity(document.len());
    let mut copied = 0;
    for link in links {
        let Some(mut address) = elsewhere(&link.id) else {
            continue;
        };
        // Only the document the positions were taken from is changed.
        let written = document
            .get(link.at.clone())
            .is_some_and(|at| at.starts_with(" href=\"") && at.ends_with('"'));
        let Some(before) = document.get(copied..link.at.start).filter(|_| written) else {
            continue;
        };
        if let Some(fragment) = &link.fragment {
            address.push('#');
            address.push_str(fragment);
        }
        relinked.push_str(before);
        relinked.push_str(&href_attribute(&address));
        relinked.push_str(" rel=\"noopener noreferrer\"");
        copied = link.at.end;
    }
    if copied == 0 {
        return None;
    }
    relinked.push_str(&document[copied..]);
    Some(relinked)
}

fn anchor(link: &NavLink) -> String {
    format!(
        "<a{}>{}</a>",
        href_attribute(&link.href),
        escape(&link.title)
    )
}

/// What a contents page holds in its head to say it is one.
const CONTENTS_MARK: &str = "<meta name=\"jiraiya-export\" content=\"contents\">";

/// Whether `document` is the contents page of an export, which a later one may
/// replace.
pub(crate) fn is_contents_document(document: &str) -> bool {
    head_of(document).contains(CONTENTS_MARK)
}

/// The list of an export's pages: each with its depth below the topmost, in the
/// order shown.
pub(crate) fn contents_document(pages: &[(usize, NavLink)]) -> String {
    let mut html = head("Contents", "contents");
    html.push_str("<h1>Contents</h1>\n");
    let mut open = 0;
    for (depth, page) in pages {
        // A list opens one level at a time.
        let level = (depth + 1).min(open + 1);
        if level > open {
            html.push_str("<ul>");
        } else {
            html.push_str("</li>");
            for _ in level..open {
                html.push_str("</ul></li>");
            }
        }
        open = level;
        let _ = write!(html, "\n<li>{}", anchor(page));
    }
    if open > 0 {
        html.push_str("</li>");
        for _ in 1..open {
            html.push_str("</ul></li>");
        }
        html.push_str("</ul>\n");
    }
    html.push_str(END);
    html
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use std::collections::BTreeMap;

    use html5gum::{Token, Tokenizer};

    use super::*;
    use crate::atlassian::confluence_rendered::is_rendered;

    const SITE: &str = "https://example.atlassian.net";

    /// Page 2 and attachment `a b.png` of page 1 are in the export, as is
    /// `run.html` of page 1.
    struct Files;

    impl LocalFiles for Files {
        fn page(&self, id: &str) -> Option<String> {
            (id == "2").then(|| "2-two/index.html".to_string())
        }

        fn attachment(&self, attachment: &AttachmentRef) -> Option<LocalFile> {
            if attachment.container != "1" {
                return None;
            }
            let name = match (
                attachment.name.as_deref(),
                attachment.attachment_id.as_deref(),
                attachment.file_id.as_deref(),
            ) {
                (Some("a b.png"), ..) | (_, Some("att7"), _) | (.., Some("f-7")) => "a b.png",
                (Some("run.html"), ..) => "run.html",
                (Some("s.svg"), ..) => "s.svg",
                _ => return None,
            };
            Some(LocalFile {
                href: format!("attachments/{}", name.replace(' ', "%20")),
                name: name.to_string(),
            })
        }
    }

    fn cleaned(html: &str) -> CleanBody {
        clean_body(html, SITE, "1", &Files)
    }

    fn clean(html: &str) -> String {
        cleaned(html).html
    }

    #[test]
    fn what_could_run_or_load_is_not_written() {
        for html in [
            "<script>alert(1)</script>",
            "<SCRIPT SRC=https://evil.example/x.js></SCRIPT>",
            "<style>body{background:url(https://evil.example/x)}</style>",
            "<svg onload=alert(1)><a href='javascript:alert(1)'></a></svg>",
            "<math><style><img src=x onerror=alert(1)></style></math>",
            "<object data=https://evil.example/x></object>",
            "<embed src=https://evil.example/x>",
            "<link rel=stylesheet href=https://evil.example/x>",
            "<meta http-equiv=refresh content='0;url=https://evil.example'>",
            "<base href=https://evil.example/>",
            "<input type=image src=https://evil.example/x>",
            "<noscript><img src=https://evil.example/x></noscript>",
            "<template><img src=https://evil.example/x></template>",
        ] {
            let written = clean(html);
            assert_eq!(written, "", "{html}");
        }
    }

    #[test]
    fn an_element_that_is_not_kept_leaves_its_text() {
        for (html, written) in [
            (
                "<form action=https://evil.example><button formaction=x>go</button></form>",
                "go",
            ),
            ("<fieldset><label for=a>name</label></fieldset>", "name"),
            (
                "<video src=https://evil.example/v poster=x><source src=y>no video</video>",
                "no video",
            ),
            ("<marquee onstart=alert(1)>m</marquee>", "m"),
            // Its content is text to a browser too.
            (
                "<xmp><script>x</script></xmp>",
                "&lt;script&gt;x&lt;/script&gt;",
            ),
        ] {
            assert_eq!(clean(html), written, "{html}");
        }
    }

    #[test]
    fn no_attribute_is_copied_unchecked() {
        assert_eq!(
            clean(
                "<p onclick=alert(1) id='a\"b' class='x y\" z<' data-x=1 \
                 style='background:url(https://evil.example/x);color: #ff0000; \
                 text-align:center;position:fixed;background-color:expression(1)'>t</p>"
            ),
            "<p id=\"a&quot;b\" class=\"x\" style=\"color:#ff0000;text-align:center;\">t</p>"
        );
        assert_eq!(
            clean(
                "<table><tr><td colspan=2 rowspan=x data-highlight-colour='#eee'>a</td>\
                 <th data-highlight-colour='url(x)'>b</th></tr></table>"
            ),
            "<table><tr><td colspan=\"2\" style=\"background-color:#eee;\">a</td><th>b</th></tr>\
             </table>"
        );
        assert_eq!(
            clean("<ol start=3 title='<i>'><li>a</ol><time datetime=2026-01-02>d</time>"),
            "<ol title=\"&lt;i&gt;\" start=\"3\"><li>a</li></ol>\
             <time datetime=\"2026-01-02\">d</time>"
        );
    }

    #[test]
    fn text_is_escaped_and_cleared_of_control_characters() {
        assert_eq!(
            clean("<p>&lt;script&gt;a&lt;/script&gt; \"q\" 'a' \u{202e}x\u{7}</p>"),
            "<p>&lt;script&gt;a&lt;/script&gt; &quot;q&quot; &#39;a&#39; x</p>"
        );
        assert_eq!(clean("<pre>\n\nx<br></pre>"), "<pre>\n\nx<br></pre>");
    }

    #[test]
    fn a_link_keeps_only_an_address_that_is_safe() {
        for href in [
            "javascript:alert(1)",
            " JaVaScRiPt:alert(1)",
            "java&#x09;script:alert(1)",
            "data:text/html,<script>alert(1)</script>",
            "vbscript:x",
            "file:///etc/passwd",
            "https://user:pass@example.com/",
            "https://api.media.atlassian.com/file/1/binary?token=secret",
            "",
        ] {
            assert_eq!(clean(&format!("<a href=\"{href}\">t</a>")), "t", "{href}");
        }
        for (href, written) in [
            (
                "https://example.com/a?b=1&c=2",
                "https://example.com/a?b=1&amp;c=2",
            ),
            ("//other.example/x", "https://other.example/x"),
            ("mailto:a@example.com", "mailto:a@example.com"),
            (
                "/wiki/spaces/K/overview",
                "https://example.atlassian.net/wiki/spaces/K/overview",
            ),
            (
                "/wiki/spaces/K/pages/3/Three",
                "https://example.atlassian.net/wiki/spaces/K/pages/3/Three",
            ),
        ] {
            assert_eq!(
                clean(&format!("<a href=\"{href}\">t</a>")),
                format!("<a href=\"{written}\" rel=\"noopener noreferrer\">t</a>"),
                "{href}"
            );
        }
        // A link without an address may still be where one goes.
        assert_eq!(
            clean("<a id=here name=x>t</a>"),
            "<span id=\"here\">t</span>"
        );
    }

    #[test]
    fn a_link_to_an_exported_page_stays_in_the_export() {
        for href in [
            "/wiki/spaces/K/pages/2/Two",
            "https://example.atlassian.net/wiki/spaces/K/blog/2026/01/02/2/Two",
            "/wiki/pages/viewpage.action?pageId=2",
        ] {
            assert_eq!(
                clean(&format!("<a href=\"{href}\">t</a>")),
                "<a href=\"2-two/index.html\">t</a>",
                "{href}"
            );
        }
        assert_eq!(
            clean("<a href=\"/wiki/spaces/K/pages/2/Two#Part\">t</a>"),
            "<a href=\"2-two/index.html#Part\">t</a>"
        );
        assert_eq!(clean("<a href=\"#Part\">t</a>"), "<a href=\"#Part\">t</a>");
        // By its ID, where the address does not have one.
        assert_eq!(
            clean(
                "<a href=\"/wiki/display/K/Two\" data-linked-resource-type=page \
                 data-linked-resource-id=2>t</a>"
            ),
            "<a href=\"2-two/index.html\">t</a>"
        );
        // The same path elsewhere is not the site's page.
        assert!(
            clean("<a href=\"https://evil.example/wiki/spaces/K/pages/2\">t</a>")
                .contains("href=\"https://evil.example/")
        );
    }

    #[test]
    fn an_image_of_the_export_is_shown_from_its_file() {
        for source in [
            "src=\"https://example.atlassian.net/wiki/download/attachments/1/a%20b.png?api=v2\"",
            "src=\"/wiki/download/thumbnails/1/a%20b.png\"",
            "src=\"https://api.media.atlassian.com/file/f-7/binary?token=secret\"",
            "data-linked-resource-id=att7 src=\"/x\"",
            "data-media-id=f-7",
        ] {
            let written = cleaned(&format!(
                "<img class=c alt='A \"b\"' width=10 height=x onerror=alert(1) {source}>"
            ));
            assert_eq!(
                written.html,
                "<img class=\"c\" src=\"attachments/a%20b.png\" alt=\"A &quot;b&quot;\" \
                 width=\"10\">",
                "{source}"
            );
            assert_eq!(written.images_left_out, 0);
            assert!(written.missing_from.is_empty());
        }
    }

    #[test]
    fn only_a_raster_image_is_shown() {
        for name in ["s.svg", "run.html"] {
            let body = cleaned(&format!(
                "<img src=\"/wiki/download/attachments/1/{name}\" alt=\"a\">"
            ));
            assert!(!body.html.contains("<img"), "{}", body.html);
            assert!(
                body.html.contains("image not in this export"),
                "{}",
                body.html
            );
            assert!(body.html.contains(&format!("/attachments/1/{name}\" rel=")));
            assert_eq!(body.images_left_out, 1);
            assert!(body.missing_from.is_empty());
        }
        for name in [
            "a.PNG", "a.jpeg", "a.jpg", "a.gif", "a.webp", "a.avif", "a.bmp",
        ] {
            assert!(may_be_shown(name), "{name}");
        }
        for name in [
            "a.svg", "a.svgz", "a.html", "a.xml", "a.pdf", "png", "a.png ",
        ] {
            assert!(!may_be_shown(name), "{name}");
        }
    }

    /// The elements of `document` and their attributes, as a parser sees them.
    fn tags(document: &str) -> Vec<(String, BTreeMap<String, String>)> {
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        Tokenizer::new(document)
            .filter_map(|Ok(token)| match token {
                Token::StartTag(tag) => Some((
                    text(&tag.name),
                    tag.attributes
                        .iter()
                        .map(|(name, value)| (text(name), text(value)))
                        .collect(),
                )),
                _ => None,
            })
            .collect()
    }

    /// A page showing `body` below page 2 and above it, so that it has every
    /// kind of link to a page.
    fn page_of(body: &str) -> (String, Vec<PageLink>) {
        let link = || NavLink {
            id: "2".to_string(),
            title: "Two".to_string(),
            href: "2-two/index.html".to_string(),
        };
        PageDocument {
            title: "x href=",
            contents: Some("../index.html".to_string()),
            above: vec![link()],
            space_key: "K",
            version: None,
            on_site: format!("{SITE}/one"),
            body: &cleaned(body),
            below: vec![link()],
            attachments: Vec::new(),
            incomplete: false,
        }
        .render()
    }

    const ELSEWHERE: &str = "https://example.atlassian.net/two?a=1&b=2";

    fn elsewhere(id: &str) -> Option<String> {
        (id == "2").then(|| ELSEWHERE.to_string())
    }

    #[test]
    fn only_the_links_written_to_a_page_are_pointed_elsewhere() {
        let (document, links) = page_of(
            "<p><a href=\"/wiki/spaces/K/pages/2/Two#part\" title=\"a href=\">two</a> \
             href=\"2-two/index.html\"</p>",
        );
        // Above, in the body and below.
        assert_eq!(links.len(), 3);

        let relinked = relink(&document, &links, elsewhere).unwrap();

        let hrefs = |document: &str| {
            tags(document)
                .into_iter()
                .filter(|(name, _)| name == "a")
                .map(|(_, attributes)| attributes["href"].clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            hrefs(&relinked),
            [
                "../index.html",
                ELSEWHERE,
                &format!("{SITE}/one"),
                &format!("{ELSEWHERE}#part"),
                ELSEWHERE
            ]
        );
        // The text that reads like a link is as it was.
        assert!(
            relinked.contains("href=&quot;2-two/index.html&quot;</p>"),
            "{relinked}"
        );
        assert_eq!(relink(&document, &links, |_| None), None);
        // Positions taken from another document change nothing.
        assert_eq!(relink("<p>short</p>", &links, elsewhere), None);
    }

    #[test]
    fn a_pages_own_text_is_never_taken_for_markup() {
        let hostile = [
            "x href=",
            " href=",
            "a href=",
            "x href=\">",
            "\" href=\"2-two/index.html",
            "/../2-two/index.html#<b title=",
            "z onfocus=alert(document.domain) tabindex=1 autofocus srcset=https://evil.example/t.png",
            "</head><meta name=\"jiraiya-export-incomplete\" content=\"pages\">",
            "' href='",
        ];
        let quoted = |text: &str| text.replace('&', "&amp;").replace('"', "&quot;");
        let link = "<a href=\"/wiki/spaces/K/pages/2/Two\">two</a>";
        let mut bodies = vec![
            // The two found in review.
            "<p title=\"x href=\">/../2-two/index.html#<b title=\"z onfocus=alert(document.domain) \
             tabindex=1 autofocus srcset=https://evil.example/t.png\">bold</b> after</p>"
                .to_string(),
            format!("<p title=\"a href=\">{link}</p>"),
        ];
        for first in hostile {
            for second in hostile {
                let (first, second) = (quoted(first), quoted(second));
                bodies.push(format!(
                    "<p title=\"{first}\" id=\"{second}\">{second}<b title=\"{second}\">{first}</b>\
                     {link}<a href=\"#{first}\" title=\"{second}\">{first}</a></p>"
                ));
            }
        }
        for body in bodies {
            let (document, links) = page_of(&body);
            assert!(!is_to_be_rewritten(&document, true), "{document}");

            let relinked = relink(&document, &links, elsewhere).unwrap();

            // The same elements with the same attributes, but for the links.
            let mut expected = tags(&document);
            for (_, attributes) in &mut expected {
                if attributes
                    .get("href")
                    .is_some_and(|href| href == "2-two/index.html")
                {
                    attributes.insert("href".to_string(), ELSEWHERE.to_string());
                    attributes.insert("rel".to_string(), "noopener noreferrer".to_string());
                }
            }
            assert_eq!(tags(&relinked), expected, "{body}");
            assert!(tags(&relinked).iter().all(|(_, attributes)| {
                attributes
                    .keys()
                    .all(|name| !name.starts_with("on") && name != "srcset")
            }));
            let marked = mark_incomplete(&relinked, true);
            assert!(is_to_be_rewritten(&marked, true), "{marked}");
        }
    }

    #[test]
    fn a_resume_rewrites_a_marked_page_unless_it_would_lose_images() {
        let document = "<head>\n</head>\n<body></body>";
        assert!(!is_to_be_rewritten(document, true));
        for (marked_with, run_with, rewritten) in [
            (true, true, true),
            (true, false, false),
            (false, true, true),
            (false, false, true),
        ] {
            let marked = mark_incomplete(document, marked_with);
            assert_eq!(is_to_be_rewritten(&marked, run_with), rewritten);
            assert_eq!(mark_incomplete(&marked, !marked_with), marked);
        }
    }

    #[test]
    fn any_other_image_is_named_and_linked_but_not_loaded() {
        let written = cleaned("<img src=\"https://tracker.example/p.png\" alt=chart>");
        assert_eq!(
            written.html,
            "<span class=\"jiraiya-missing\">[image not in this export: <a \
             href=\"https://tracker.example/p.png\" rel=\"noopener noreferrer\">chart</a>]</span>"
        );
        assert_eq!(written.images_left_out, 1);

        let written = cleaned("<img src=\"/wiki/download/attachments/9/c.png\">");
        assert!(written.html.contains(">c.png</a>"), "{}", written.html);
        assert_eq!(written.missing_from, BTreeSet::from(["9".to_string()]));

        for source in [
            "data:image/png;base64,AAAA",
            "javascript:alert(1)",
            "https://api.media.atlassian.com/file/0/binary?token=secret",
        ] {
            let written = clean(&format!("<img src=\"{source}\">"));
            assert!(!written.contains("<a "), "{written}");
            assert!(!written.contains("<img"), "{written}");
            assert!(!written.contains("secret"), "{written}");
        }

        // A link cannot go inside another.
        let written = clean("<a href=\"https://a.example\"><img src=\"https://b.example/x\"></a>");
        assert_eq!(written.matches("<a ").count(), 1, "{written}");
    }

    #[test]
    fn small_pictures_are_their_text() {
        assert_eq!(
            clean(
                "<img class=emoticon data-emoji-fallback='\u{1f600}' src=https://x.example/e>\
                 <img class=emoticon alt='(star)' src=https://x.example/s>\
                 <img class=icon src=https://x.example/i>\
                 <img class=expand-control-image src=https://x.example/a>"
            ),
            "\u{1f600}(star)"
        );
    }

    #[test]
    fn a_macro_confluence_could_not_render_is_named() {
        let written = cleaned(
            "<img class=wysiwyg-unknown-macro \
             src=\"/wiki/plugins/servlet/confluence/placeholder/unknown-macro?name=thing\">",
        );
        assert_eq!(
            written.html,
            "<span class=\"jiraiya-missing\">[macro not rendered by Confluence: thing]</span>"
        );
        assert_eq!(written.images_left_out, 0);
    }

    #[test]
    fn a_frame_is_a_link_to_what_it_showed() {
        assert_eq!(
            clean("<iframe src=\"https://video.example/v\">inner</iframe>"),
            "<span class=\"jiraiya-missing\">[embedded content not in this export: <a \
             href=\"https://video.example/v\" rel=\"noopener noreferrer\">open it</a>]</span>"
        );
        assert_eq!(
            clean("<iframe src=\"javascript:alert(1)\" srcdoc=\"<script>x</script>\"></iframe>"),
            "<span class=\"jiraiya-missing\">[embedded content not in this export: open \
             it]</span>"
        );
    }

    #[test]
    fn a_link_to_an_attachment_opens_its_file_only_if_a_browser_runs_nothing_in_it() {
        assert_eq!(
            clean("<a href=\"/wiki/spaces/K/pages/1/T?preview=%2F1%2F7%2Fa+b.png\">f</a>"),
            "<a href=\"attachments/a%20b.png\">f</a>"
        );
        assert_eq!(
            clean("<a href=\"/wiki/download/attachments/1/run.html\">f</a>"),
            "<a href=\"https://example.atlassian.net/wiki/download/attachments/1/run.html\" \
             rel=\"noopener noreferrer\">f</a>"
        );
        for name in ["a.png", "a.PDF", "a.b.txt"] {
            assert!(may_be_linked(name), "{name}");
        }
        for name in [
            "a.html", "a.svg", "a.xml", "a.js", "a.htm", "a.xhtml", "a", "png",
        ] {
            assert!(!may_be_linked(name), "{name}");
        }
    }

    #[test]
    fn what_names_nothing_is_left_as_it_is() {
        // An address that does not parse, and a preview of nothing.
        assert_eq!(clean("<a href=\"http://[x\">t</a>"), "t");
        assert!(clean("<a href=\"/wiki/x?preview=%2F1\">t</a>").contains("rel="));
        // A container named beside a picture of another address.
        let written = cleaned(
            "<img src=\"https://api.media.atlassian.com/other/f-7\" \
             data-linked-resource-container-id=1 data-linked-resource-id=att7>",
        );
        assert!(written.html.starts_with("<img src="), "{}", written.html);
        assert!(clean("<img class=wysiwyg-unknown-macro src=x>").contains(": unknown]"));
        // A style's colours, and what is no declaration of one.
        assert_eq!(
            clean("<p style=\"nonsense;color: rgb(1, 2, 3)\">t</p>"),
            "<p style=\"color:rgb(1, 2, 3);\">t</p>"
        );
        assert!(!is_colour("rgb(url(x))"));
    }

    #[test]
    fn a_page_too_large_says_it_was_cut() {
        // Cut in the middle of a character.
        let long = "\u{e9}".repeat(Limits::default().html_bytes / 2);
        assert!(cleaned(&format!("a{long}")).cut);
        let html = "<p>x</p>".repeat(Limits::default().nodes);
        assert!(cleaned(&html).cut);
        assert!(!cleaned("<p>x</p>").cut);
    }

    #[test]
    fn a_page_document_escapes_every_title_and_forbids_scripts() {
        let title = "<img src=x onerror=alert(1)> & \"q\"";
        let link = |title: &str| NavLink {
            id: "2".to_string(),
            title: title.to_string(),
            href: "../index.html".to_string(),
        };
        let file = |name: &str| LocalFile {
            href: format!("attachments/{name}"),
            name: name.to_string(),
        };
        let page = PageDocument {
            title,
            contents: Some("../index.html".to_string()),
            above: vec![link(title)],
            space_key: "<K>",
            version: Some(3),
            on_site: "https://example.atlassian.net/x?a=1&b=2".to_string(),
            body: &CleanBody {
                html: "<p>body</p>".to_string(),
                cut: true,
                ..CleanBody::default()
            },
            below: vec![link(title)],
            attachments: vec![file("a.pdf"), file("<b>.html")],
            incomplete: false,
        }
        .render()
        .0;

        assert!(!page.contains("<img"), "{page}");
        assert!(!page.contains("<K>"), "{page}");
        assert!(!page.contains("<b>"), "{page}");
        assert!(page.contains("default-src 'none'"), "{page}");
        assert!(page.contains("<p>body</p>"), "{page}");
        assert!(page.contains("cut short"), "{page}");
        assert!(page.contains(", version 3"), "{page}");
        assert!(page.contains("href=\"attachments/a.pdf\""), "{page}");
        assert!(!page.contains("href=\"attachments/&lt;b"), "{page}");
        // It is a rendered view, which is never accepted as input.
        assert!(is_rendered(&page));
    }

    #[test]
    fn a_contents_page_nests_its_lists() {
        let page = |depth: usize, title: &str| {
            (
                depth,
                NavLink {
                    id: title.to_string(),
                    title: title.to_string(),
                    href: format!("{title}/index.html"),
                },
            )
        };
        let contents =
            contents_document(&[page(0, "a"), page(1, "b"), page(3, "c"), page(0, "<d>")]);
        assert!(contents.contains(CONTENTS_MARK), "{contents}");
        assert!(contents.contains("&lt;d&gt;"), "{contents}");
        let list = &contents[contents.find("<ul>").unwrap()..contents.find("</body>").unwrap()];
        let shape: String = list
            .lines()
            .collect::<String>()
            .split("<a ")
            .map(|part| part.split_once("</a>").map_or(part, |(_, rest)| rest))
            .collect();
        assert_eq!(
            shape,
            "<ul><li><ul><li><ul><li></li></ul></li></ul></li><li></li></ul>"
        );
        assert!(!contents_document(&[]).contains("<ul>"));
    }
}
