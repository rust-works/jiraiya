//! What Confluence changes in a body's links when it stores them.
//!
//! The ADF schema types a link's `href` as any string and gives it a `title`,
//! and jiraiya sends both as written. Confluence keeps neither as sent:
//!
//! - it discards every link's `title` (rust-works/jiraiya#124);
//! - it replaces an `href` it will not store with `#`, so the link goes
//!   nowhere (rust-works/jiraiya#204).
//!
//! Neither is refused, because a page as Confluence stored it must still write
//! back. Instead [`link_warnings`] says what will be lost, for page writes
//! (through their plan), creates and comments.
//!
//! [`rewritten_href`] encodes what Confluence Cloud was observed to do with
//! some 200 forms of `href` written to a test page and read back. An `href` it
//! does not recognise is taken to be kept, so a form it misses goes unreported
//! rather than being reported wrongly.

use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use crate::atlassian::warnings;

/// The warning for a document whose links have titles.
const LINK_TITLE_WARNING: &str =
    "Confluence discards a link's title, so the document's link titles will not be stored";

/// The schemes Confluence keeps, in lowercase. Any other scheme becomes `#`.
const KEPT_SCHEMES: [&str; 20] = [
    "facetime", "feed", "file", "ftp", "ftps", "git", "http", "https", "irc", "itms", "mailto",
    "mvn", "news", "nntp", "notes", "skype", "smb", "ssh", "svn", "urn",
];

/// The schemes whose `href` Confluence keeps only with `//` and a host after
/// the colon, in lowercase.
const HOST_SCHEMES: [&str; 4] = ["ftp", "ftps", "http", "https"];

/// The warnings for what Confluence will change in `doc`'s links: one for link
/// titles, if any link has one, then one for each link whose `href` it
/// replaces with `#`, in document order.
pub fn link_warnings(doc: &AdfDocument) -> Vec<String> {
    let mut found = Found::default();
    found.visit(&doc.content);
    let mut warnings = Vec::new();
    if found.titled {
        warnings.push(LINK_TITLE_WARNING.to_string());
    }
    for warning in found.rewritten {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Reports [`link_warnings`] for a body sent to Confluence without a write
/// plan (a create or a comment), through [`warnings::report`].
pub fn report_link_warnings(doc: &AdfDocument) {
    for warning in link_warnings(doc) {
        warnings::report(warning);
    }
}

/// Why Confluence replaces `href` with `#`, or `None` when it keeps it.
///
/// A bare `#` is not reported: Confluence replaces it with the page's own
/// address, which is where it pointed.
pub fn rewritten_href(href: &str) -> Option<&'static str> {
    let trimmed = href.trim();
    if trimmed.is_empty() {
        return Some("it is empty");
    }
    if href
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Some("it holds a line break or another control character");
    }
    if href.contains(['<', '>', '|', '`']) {
        return Some("it holds `<`, `>`, `|` or a backtick");
    }
    let Some((scheme, rest)) = split_scheme(trimmed) else {
        return relative_reason(href);
    };
    let scheme = scheme.to_ascii_lowercase();
    if !KEPT_SCHEMES.contains(&scheme.as_str()) {
        return Some("Confluence keeps no link of that scheme");
    }
    if rest.is_empty() {
        return Some("it has nothing after the scheme");
    }
    if HOST_SCHEMES.contains(&scheme.as_str()) {
        match rest.strip_prefix("//").map(|after| after.chars().next()) {
            None => return Some("it needs `//` after the scheme"),
            Some(None) => return Some("it has no host"),
            Some(Some('[')) => return Some("its host is an IP address in brackets"),
            Some(Some('-' | '_' | '.')) => {
                return Some("its host starts with `-`, `_` or `.`");
            }
            Some(Some(_)) => {}
        }
    }
    if rest.contains('\\') {
        return Some("it holds a backslash");
    }
    None
}

/// Why Confluence replaces a relative `href` (a path, query or fragment) with
/// `#`, or `None` when it keeps it.
fn relative_reason(href: &str) -> Option<&'static str> {
    if href.chars().any(char::is_whitespace) {
        return Some("a relative address cannot hold a space; write one as `%20`");
    }
    if href.contains(['(', ')']) {
        return Some("a relative address cannot hold `(` or `)`; write them as `%28` and `%29`");
    }
    None
}

/// Splits an absolute `href` into its scheme and what follows the colon, or
/// `None` when it has no scheme (RFC 3986: a letter, then letters, digits, `+`,
/// `-` or `.`).
fn split_scheme(href: &str) -> Option<(&str, &str)> {
    let (scheme, rest) = href.split_once(':')?;
    let mut chars = scheme.chars();
    let starts_with_letter = chars.next().is_some_and(|c| c.is_ascii_alphabetic());
    let valid = chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'));
    (starts_with_letter && valid).then_some((scheme, rest))
}

/// What [`link_warnings`] finds in a document.
#[derive(Default)]
struct Found {
    /// Whether any link has a title.
    titled: bool,
    /// A warning for each link whose `href` Confluence replaces.
    rewritten: Vec<String>,
}

impl Found {
    /// Walks `nodes` and everything under them. Neighbouring nodes that carry
    /// the same link, such as `[**a** b](x)`, are one link.
    fn visit(&mut self, nodes: &[AdfNode]) {
        let mut run: Option<(&str, String)> = None;
        for node in nodes {
            let link = node.marks.iter().flatten().find(|m| m.mark_type == "link");
            if let Some(mark) = link {
                self.titled |= mark_attr(mark, "title").is_some_and(|t| !t.is_null());
            }
            let href = link
                .and_then(|mark| mark_attr(mark, "href"))
                .and_then(serde_json::Value::as_str);
            match (&mut run, href) {
                (Some((current, text)), Some(href)) if *current == href => {
                    text.push_str(&node_label(node));
                }
                _ => {
                    self.close(run.take());
                    run = href.map(|href| (href, node_label(node)));
                }
            }
            if let Some(children) = &node.content {
                self.visit(children);
            }
        }
        self.close(run);
    }

    /// Records the warning for a finished link, if Confluence rewrites it.
    fn close(&mut self, run: Option<(&str, String)>) {
        let Some((href, text)) = run else { return };
        if let Some(reason) = rewritten_href(href) {
            let text = if text.trim().is_empty() {
                "a link".to_string()
            } else {
                format!("the link \"{}\"", text.trim())
            };
            self.rewritten.push(format!(
                "Confluence will store the address of {text} as `#`, so it will point nowhere: \
                 {reason} ({href:?})"
            ));
        }
    }
}

/// An attribute of a mark.
fn mark_attr<'a>(mark: &'a AdfMark, name: &str) -> Option<&'a serde_json::Value> {
    mark.attrs.as_ref().and_then(|attrs| attrs.get(name))
}

/// The text a linked node shows: its own text, or nothing for a node without
/// any (an image, a mention).
fn node_label(node: &AdfNode) -> String {
    node.text.clone().unwrap_or_default()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::convert::markdown_to_adf;

    /// `href`s Confluence Cloud stored as sent, read back from a test page.
    const KEPT: &[&str] = &[
        "#section",
        "#a\"b",
        "/wiki/spaces/X/pages/1",
        "relative/path.html",
        "../up.html",
        "?q=1",
        "//example.com/proto",
        "example.com",
        "nospace",
        "a%20b",
        "%",
        "a%2",
        "日本",
        "a\"b",
        "a{b}",
        "a^b",
        "a[b]",
        "a'b",
        "a\\b",
        "\\\\server\\share",
        "mailto:a@example.com",
        "Mailto:a@example.com",
        "mailto:a b@example.com",
        "mailto:a(b)@x.com",
        "mailto:x@example.com?subject=a(b)",
        "ftp://example.com/f",
        "ftps://h/x",
        "file:///C:/x.txt",
        "file://server/share",
        "file:/C:/x",
        "FILE:///x",
        "file:x",
        "file://",
        "HTTPS://EXAMPLE.COM/",
        "HTTP://example.com/",
        "  https://example.com/lead",
        " https://example.com/trail ",
        "https://example.com/a b",
        "http://exa mple.com/",
        "https://example.com/a\u{2003}b",
        "https://example.com/a\u{a0}b",
        "https://example.com/#a b",
        "https://example.com:99999/",
        "https://example.com:abc/",
        "https://exa_mple.com/",
        "https://exa[mple.com/",
        "http://exa(mple.com/",
        "https://example.com/a[b]",
        "https://example.com/a{b}",
        "https://example.com/a^b",
        "https://example.com/\"q\"",
        "https://example.com/%zz",
        "https://example.com/a%0Ab",
        "https://example.com/a%20b",
        "https://en.wikipedia.org/wiki/Foo_(bar)",
        "https://example.com/?q=(1)",
        "https://example.com/a(b",
        "https://example.com/a)",
        "https://example.com/a#b(c)",
        "https://user:pass@example.com/",
        "https:///path",
        "http://例え.jp/",
        "http://127.0.0.1/",
        "http://h-/",
        "http://a..b/",
        "skype:user?call",
        "Skype:user",
        "notes://server/db",
        "notes:x",
        "irc://irc.example.com",
        "IRC://h",
        "irc:x",
        "smb://server/share",
        "smb:x",
        "ssh://host",
        "ssh:host",
        "ssh://",
        "git://example.com/r",
        "git:x",
        "svn://h/x",
        "news:comp.lang",
        "news:a(b)",
        "nntp://h/x",
        "feed://h/x",
        "itms://x",
        "facetime:x",
        "urn:isbn:1",
        "mvn:x",
        "#",
    ];

    /// `href`s Confluence Cloud stored as `#`, read back from a test page.
    const REWRITTEN: &[&str] = &[
        "",
        "  ",
        "a b",
        "my file.pdf",
        "www.example.com/x y",
        "/abs path",
        "#a b",
        "# ",
        " #x",
        " a",
        "a ",
        "a\tb",
        "a\rb",
        "a\u{a0}b",
        "a\u{2003}b",
        "#a\u{a0}b",
        "a#b c",
        "?q=a b",
        "./a b",
        "a(b)",
        "a)",
        "(a",
        "#a(b)",
        "/wiki/a(b)",
        "a<b",
        "a>b",
        "a|b",
        "a`b",
        "#a<b",
        "#a|b",
        "https://example.com/a\nb",
        "https://example.com/a\tb",
        "https://example.com/a\rb",
        "https://example.com/a\u{2028}b",
        "https://example.com/<x>",
        "https://example.com/a>b",
        "https://example.com/a|b",
        "https://example.com/a`b",
        "https://example.com/?q=a|b",
        "https://example.com/#a|b",
        "https://exa<mple.com/",
        "https://exa|mple.com/",
        "mailto:a<b@example.com",
        "mailto:a|b",
        "ms-word:ofe|u|https://x",
        "tel:+15551234567",
        "tel:+1 555 1234",
        "tel:",
        "javascript:alert(1)",
        "JavaScript:alert(1)",
        "vbscript:msgbox",
        "data:text/plain,hi",
        "sms:+1555",
        "callto:+1555",
        "foo:bar",
        "x-custom:thing",
        "chrome://settings",
        "sftp://host/x",
        "webcal://example.com/c.ics",
        "onenote:x",
        "msteams:/l/x",
        "slack://open",
        "zoommtg://zoom.us/join",
        "rtsp://h/x",
        "mms://h/x",
        "telnet://h",
        "gopher://h",
        "ldap://h",
        "svn+ssh://h/x",
        "aim:goim?x",
        "xmpp:a@b",
        "sip:a@b",
        "spotify:track:1",
        "jira:x",
        "afp://h/x",
        "cifs://h/x",
        "nfs://h/x",
        "nfs:x",
        "rdp://h",
        "vnc://h",
        "steam://run/1",
        "magnet:?xt=1",
        "bitcoin:1abc",
        "geo:1,2",
        "maps:q",
        "vscode://x",
        "idea://x",
        "confluence:x",
        "cid:x",
        "mid:x",
        "tag:x",
        "about:blank",
        "blob:x",
        "ws://h",
        "wss://h",
        "teams:x",
        "outlook:x",
        "lotus:x",
        "doi:x",
        "C:\\path\\file.txt",
        "mailto:",
        "ssh:",
        "ftp:",
        "file:",
        "news:",
        "http:",
        "https://",
        "ftp://",
        "https:example.com",
        "https:x",
        "ftps:x",
        "ftp:x",
        "ftp:/x",
        "http:/single",
        "http://[::1",
        "http://[::1]/",
        "http://[2001:db8::1]:8080/",
        "http://-/",
        "https://-h.com/",
        "http://_/",
        "http://./",
        "http://.a/",
        "https://example.com/a\\b",
        "https://example.com/a\\u0000",
        "http://exa\\mple.com/",
        "file:///C:\\x",
        "smb://h\\x",
        "mailto:a\\b@x.com",
        "irc://h/a\\b",
    ];

    #[test]
    fn hrefs_confluence_keeps_are_not_reported() {
        for href in KEPT {
            assert_eq!(rewritten_href(href), None, "{href:?}");
        }
    }

    #[test]
    fn hrefs_confluence_replaces_are_reported() {
        for href in REWRITTEN {
            assert!(rewritten_href(href).is_some(), "{href:?}");
        }
    }

    #[test]
    fn each_reason_says_what_to_change() {
        for (href, reason) in [
            ("", "it is empty"),
            ("a\nb", "control character"),
            ("a|b", "`|`"),
            ("tel:+1", "no link of that scheme"),
            ("mailto:", "nothing after the scheme"),
            ("https:x", "needs `//`"),
            ("https://", "no host"),
            ("http://[::1]/", "in brackets"),
            ("http://-/", "starts with `-`"),
            ("smb://h\\x", "backslash"),
            ("a b", "`%20`"),
            ("a(b)", "`%28`"),
        ] {
            let got = rewritten_href(href).unwrap();
            assert!(got.contains(reason), "{href:?}: {got}");
        }
    }

    #[test]
    fn a_link_names_its_text_and_address() {
        let doc = markdown_to_adf("Call [**our** desk](tel:+1555) now").unwrap();
        assert_eq!(
            link_warnings(&doc),
            [
                "Confluence will store the address of the link \"our desk\" as `#`, so it will \
                 point nowhere: Confluence keeps no link of that scheme (\"tel:+1555\")"
            ]
        );
    }

    #[test]
    fn links_are_found_at_any_depth_and_reported_once() {
        let doc = markdown_to_adf(
            "- [a](https://example.com \"t\")\n\n> [x](tel:1) and [x](tel:1)\n\n| [y](a b) |\n|---|\n| [z](https://example.com) |",
        )
        .unwrap();
        let warnings = link_warnings(&doc);
        assert_eq!(warnings.len(), 3, "{warnings:?}");
        assert_eq!(warnings[0], LINK_TITLE_WARNING);
        assert!(warnings[1].contains("\"x\""), "{warnings:?}");
        assert!(warnings[2].contains("\"y\""), "{warnings:?}");
    }

    #[test]
    fn a_link_without_text_is_named_as_a_link() {
        let doc: AdfDocument = serde_json::from_value(serde_json::json!({
            "version": 1, "type": "doc", "content": [{"type": "paragraph", "content": [
                {"type": "mention", "attrs": {"id": "a"},
                 "marks": [{"type": "link", "attrs": {"href": "tel:1"}}]},
                {"type": "text", "text": " ",
                 "marks": [{"type": "link", "attrs": {"href": "https://example.com", "title": null}}]}
            ]}]
        }))
        .unwrap();
        let warnings = link_warnings(&doc);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("address of a link as"), "{warnings:?}");
    }

    #[test]
    fn a_title_in_parentheses_and_an_autolink_are_checked_like_any_link() {
        // rust-works/jiraiya#123: both are read as links.
        let doc = markdown_to_adf("[a](https://example.com (t)) and <tel:+1555>").unwrap();
        let warnings = link_warnings(&doc);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(warnings[0], LINK_TITLE_WARNING);
        assert!(warnings[1].contains("\"tel:+1555\""), "{warnings:?}");
    }

    #[test]
    fn a_plain_document_has_no_link_warnings() {
        let doc = markdown_to_adf("[a](https://example.com) and [b](#top) and text").unwrap();
        assert!(link_warnings(&doc).is_empty());
    }

    #[test]
    fn report_link_warnings_reports_each_warning() {
        let doc = markdown_to_adf("[a](https://example.com \"t\") [b](tel:1)").unwrap();
        let ((), reported) = warnings::collect_sync(|| report_link_warnings(&doc));
        assert_eq!(reported, link_warnings(&doc));
        assert_eq!(reported.len(), 2);
    }
}
