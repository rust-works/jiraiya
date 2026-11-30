//! What Confluence changes in a body's links when it stores them, and what in
//! a body's attributes it refuses.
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
//!
//! A control character that XML 1.0 forbids is different: in an `href`, a
//! link's `title` or another attribute, Confluence refuses the whole body with
//! an HTTP 400 that names nothing (rust-works/jiraiya#253), so
//! [`check_control_characters`] refuses it first. Such a body cannot have been
//! read from Confluence, which never stores one. In a text node Confluence
//! drops these characters instead, so text is not checked.

use anyhow::{bail, Result};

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

/// Checks a body sent to Confluence without a write plan (a create or a
/// comment): refuses one [`check_control_characters`] refuses, then reports
/// [`link_warnings`] through [`warnings::report`].
pub fn check_links(doc: &AdfDocument) -> Result<()> {
    check_control_characters(doc)?;
    for warning in link_warnings(doc) {
        warnings::report(warning);
    }
    Ok(())
}

/// Whether Confluence refuses a body that holds `c` in an attribute: the
/// control characters XML 1.0 forbids, which are U+0000 to U+001F except a
/// tab, a line feed and a carriage return.
fn is_refused(c: char) -> bool {
    matches!(c, '\u{0}'..='\u{8}' | '\u{b}' | '\u{c}' | '\u{e}'..='\u{1f}')
}

/// Refuses `doc` when any attribute of its nodes or marks, at any depth, holds
/// a control character Confluence refuses (U+0000 to U+001F except a tab, a
/// line feed and a carriage return), naming each one.
///
/// Text is not checked: Confluence drops these characters from it.
pub fn check_control_characters(doc: &AdfDocument) -> Result<()> {
    let mut found = Vec::new();
    refused_in(&doc.content, &mut found);
    if found.is_empty() {
        return Ok(());
    }
    let places: Vec<&str> = found.iter().map(|refused| refused.place.as_str()).collect();
    let hint = match found.iter().find(|refused| refused.in_address) {
        Some(refused) => format!(
            "; in an address, percent-encode it instead ({} is `%{:02X}`)",
            code_point(refused.c),
            u32::from(refused.c)
        ),
        None => String::new(),
    };
    bail!(
        "Confluence refuses a body with a control character other than a tab or a line break in \
         an attribute: {}. Remove the character{hint}",
        places.join("; ")
    )
}

/// The attributes that hold an address, which may percent-encode a character.
const ADDRESS_ATTRS: [&str; 2] = ["href", "url"];

/// At most this many characters either side of a refused one are quoted.
const CONTEXT_CHARS: usize = 30;

/// An attribute holding a character Confluence refuses.
struct Refused {
    /// What holds it, the attribute and the character, for the message.
    place: String,
    /// The character.
    c: char,
    /// Whether the attribute holds an address.
    in_address: bool,
}

/// `c` as `U+XXXX`.
fn code_point(c: char) -> String {
    format!("U+{:04X}", u32::from(c))
}

/// The first refused character in `text`, with `text`.
fn refused_in_str(text: &str) -> Option<(char, &str)> {
    text.chars().find(|&c| is_refused(c)).map(|c| (c, text))
}

/// The first refused character in a string anywhere in `value`, an object's
/// keys included, with that string.
fn refused_char(value: &serde_json::Value) -> Option<(char, &str)> {
    match value {
        serde_json::Value::String(text) => refused_in_str(text),
        serde_json::Value::Array(items) => items.iter().find_map(refused_char),
        serde_json::Value::Object(map) => map
            .iter()
            .find_map(|(key, value)| refused_in_str(key).or_else(|| refused_char(value))),
        _ => None,
    }
}

/// The attributes of `attrs` that hold a refused character, in their name or
/// value, in order, each with the character and the string holding it.
fn refused_attrs(attrs: Option<&serde_json::Value>) -> Vec<(&str, char, &str)> {
    let Some(serde_json::Value::Object(map)) = attrs else {
        return Vec::new();
    };
    map.iter()
        .filter_map(|(name, value)| {
            refused_in_str(name)
                .or_else(|| refused_char(value))
                .map(|(c, text)| (name.as_str(), c, text))
        })
        .collect()
}

/// One attribute holding a refused character.
fn refused_place(owner: &str, name: &str, c: char, text: &str) -> Refused {
    Refused {
        place: format!(
            "{owner} holds {} in its `{}` ({})",
            code_point(c),
            name.escape_debug(),
            excerpt(text, c)
        ),
        c,
        in_address: ADDRESS_ATTRS.contains(&name),
    }
}

/// `text` quoted and escaped, cut to [`CONTEXT_CHARS`] either side of the
/// first `c`.
fn excerpt(text: &str, c: char) -> String {
    let chars: Vec<char> = text.chars().collect();
    let at = chars.iter().position(|&x| x == c).unwrap_or(0);
    let start = at.saturating_sub(CONTEXT_CHARS);
    let end = (at + CONTEXT_CHARS + 1).min(chars.len());
    let window: String = chars[start..end].iter().collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if end < chars.len() { "…" } else { "" };
    format!("{before}{window:?}{after}")
}

/// Walks `nodes` and everything under them, adding to `found` each attribute
/// that holds a refused character, with that character. Neighbouring nodes
/// that carry the same link, such as `[**a** b](x)`, are one link.
fn refused_in(nodes: &[AdfNode], found: &mut Vec<Refused>) {
    let mut previous_link: Option<&AdfMark> = None;
    for (index, node) in nodes.iter().enumerate() {
        let owner = format!("{} `{}`", article(&node.node_type), node.node_type);
        let mut own = refused_attrs(node.attrs.as_ref());
        if let Some(local_id) = &node.local_id {
            if let Some(c) = local_id.chars().find(|&c| is_refused(c)) {
                own.push(("localId", c, local_id));
            }
        }
        if let Some((c, text)) = node.parameters.as_ref().and_then(refused_char) {
            own.push(("parameters", c, text));
        }
        for (name, c, text) in own {
            found.push(refused_place(&owner, name, c, text));
        }

        let link = node.marks.iter().flatten().find(|m| m.mark_type == "link");
        for mark in node.marks.iter().flatten() {
            let refused = refused_attrs(mark.attrs.as_ref());
            if refused.is_empty() {
                continue;
            }
            let owner = if mark.mark_type != "link" {
                format!("the `{}` mark of {owner}", mark.mark_type)
            } else if previous_link == Some(mark) {
                // Named with the start of its link.
                continue;
            } else {
                let rest = nodes[index + 1..].iter().take_while(|n| same_link(n, mark));
                let text: String = std::iter::once(node).chain(rest).map(node_label).collect();
                if text.trim().is_empty() {
                    "a link".to_string()
                } else {
                    format!("the link {:?}", text.trim())
                }
            };
            for (name, c, text) in refused {
                found.push(refused_place(&owner, name, c, text));
            }
        }
        previous_link = link;

        if let Some(children) = &node.content {
            refused_in(children, found);
        }
    }
}

/// The indefinite article for `word`.
fn article(word: &str) -> &'static str {
    if word.starts_with(['a', 'e', 'i', 'o', 'u']) {
        "an"
    } else {
        "a"
    }
}

/// Whether `node` carries a link mark equal to `link`.
fn same_link(node: &AdfNode, link: &AdfMark) -> bool {
    node.marks.iter().flatten().any(|mark| mark == link)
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
        return Some("it holds a tab, a line break or another control character");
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
    fn check_links_reports_each_warning() {
        let doc = markdown_to_adf("[a](https://example.com \"t\") [b](tel:1)").unwrap();
        let (checked, reported) = warnings::collect_sync(|| check_links(&doc));
        checked.unwrap();
        assert_eq!(reported, link_warnings(&doc));
        assert_eq!(reported.len(), 2);
    }

    #[test]
    fn check_links_refuses_before_reporting() {
        let doc = linked("tel:1\u{1}");
        let (checked, reported) = warnings::collect_sync(|| check_links(&doc));
        assert!(checked.is_err());
        assert!(reported.is_empty(), "{reported:?}");
    }

    /// A paragraph holding the text `docs` linked to `href`.
    fn linked(href: &str) -> AdfDocument {
        doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "docs", "marks": [{"type": "link", "attrs": {"href": href}}]}
        ]}]))
    }

    /// A document whose content is `content`.
    fn doc_of(content: serde_json::Value) -> AdfDocument {
        serde_json::from_value(serde_json::json!({"version": 1, "type": "doc", "content": content}))
            .unwrap()
    }

    /// The message [`check_control_characters`] refuses `doc` with.
    fn refusal(doc: &AdfDocument) -> String {
        check_control_characters(doc).unwrap_err().to_string()
    }

    /// The control characters Confluence Cloud refused in an `href`, written to
    /// a test page one at a time.
    fn refused_chars() -> impl Iterator<Item = char> {
        ('\u{0}'..='\u{1f}').filter(|c| !matches!(c, '\t' | '\n' | '\r'))
    }

    #[test]
    fn each_character_confluence_refuses_in_an_href_is_refused() {
        let refused: Vec<char> = refused_chars().collect();
        assert_eq!(refused.len(), 29);
        for c in refused {
            let doc = linked(&format!("https://example.com/a{c}b"));
            let message = refusal(&doc);
            assert!(message.contains(&code_point(c)), "{message}");
        }
    }

    #[test]
    fn characters_confluence_accepts_in_an_href_are_not_refused() {
        for c in [
            '\t', '\n', '\r', '\u{7f}', '\u{80}', '\u{85}', '\u{9f}', '\u{2028}', '\u{fffe}',
        ] {
            let doc = linked(&format!("https://example.com/a{c}b"));
            assert!(check_control_characters(&doc).is_ok(), "{c:?}");
        }
    }

    #[test]
    fn the_refusal_names_the_link_attribute_and_character() {
        assert_eq!(
            refusal(&linked("https://example.com/a\u{1}b")),
            "Confluence refuses a body with a control character other than a tab or a line break \
             in an attribute: the link \"docs\" holds U+0001 in its `href` \
             (\"https://example.com/a\\u{1}b\"). Remove the character; in an address, \
             percent-encode it instead (U+0001 is `%01`)"
        );
        assert!(refusal(&linked("a\u{1b}")).ends_with("(U+001B is `%1B`)"));
    }

    #[test]
    fn a_link_split_across_marks_is_named_once_with_all_its_text() {
        let doc = markdown_to_adf("Call [**our** desk](tel:1) now").unwrap();
        let mut doc = doc;
        let paragraph = doc.content[0].content.as_mut().unwrap();
        for node in paragraph.iter_mut() {
            for mark in node.marks.iter_mut().flatten() {
                if mark.mark_type == "link" {
                    mark.attrs = Some(serde_json::json!({"href": "tel:\u{b}1"}));
                }
            }
        }
        let message = refusal(&doc);
        assert_eq!(message.matches("holds").count(), 1, "{message}");
        assert!(
            message.contains("the link \"our desk\" holds U+000B"),
            "{message}"
        );
    }

    #[test]
    fn two_neighbouring_links_are_named_apart() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "a", "marks": [{"type": "link", "attrs": {"href": "x\u{1}"}}]},
            {"type": "text", "text": "b", "marks": [{"type": "link", "attrs": {"href": "y\u{2}"}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"a\" holds U+0001 in its `href` (\"x\\u{1}\"); the link \"b\" holds U+0002"),
            "{message}"
        );
        assert!(message.ends_with("(U+0001 is `%01`)"), "{message}");
    }

    #[test]
    fn a_link_title_and_a_link_without_text_are_refused() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "t", "marks": [
                {"type": "link", "attrs": {"href": "https://example.com/", "title": "a\u{1}"}}
            ]},
            {"type": "mention", "attrs": {"id": "a"},
             "marks": [{"type": "link", "attrs": {"href": "x\u{1}"}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"t\" holds U+0001 in its `title`"),
            "{message}"
        );
        assert!(
            message.contains("; a link holds U+0001 in its `href`"),
            "{message}"
        );
    }

    #[test]
    fn a_node_attribute_at_any_depth_is_refused() {
        let doc = doc_of(serde_json::json!([
            {"type": "codeBlock", "attrs": {"language": "py\u{1}"},
             "content": [{"type": "text", "text": "x"}]},
            {"type": "blockquote", "content": [{"type": "paragraph", "content": [
                {"type": "inlineCard", "attrs": {"url": "https://example.com/\u{c}"}}
            ]}]},
            {"type": "extension", "attrs": {"extensionKey": "k", "extensionType": "t",
             "parameters": {"macroParams": {"a": {"value": "v\u{1f}"}}, "z": ["\u{e}"]}}},
            {"type": "expand", "localId": "id\u{8}", "parameters": {"p": ["\u{0}"]},
             "content": [{"type": "paragraph"}]}
        ]));
        let message = refusal(&doc);
        for place in [
            "a `codeBlock` holds U+0001 in its `language` (\"py\\u{1}\")",
            "an `inlineCard` holds U+000C in its `url`",
            "an `extension` holds U+001F in its `parameters` (\"v\\u{1f}\")",
            "an `expand` holds U+0008 in its `localId`",
            "an `expand` holds U+0000 in its `parameters`",
        ] {
            assert!(message.contains(place), "{place}: {message}");
        }
    }

    #[test]
    fn a_mark_other_than_a_link_is_named_by_its_type() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "x", "marks": [{"type": "annotation",
             "attrs": {"id": "\u{1}", "annotationType": "inlineComment"}}]}
        ]}]));
        assert!(
            refusal(&doc).contains("the `annotation` mark of a `text` holds U+0001 in its `id`"),
            "{}",
            refusal(&doc)
        );
    }

    #[test]
    fn a_key_holding_a_control_character_is_refused() {
        let doc = doc_of(serde_json::json!([
            {"type": "extension", "attrs": {"extensionKey": "k", "extensionType": "t",
             "parameters": {"macroParams": {"a\u{1}": {"value": "v"}}}}},
            {"type": "paragraph", "attrs": {"x\u{2}": "y"}}
        ]));
        let message = refusal(&doc);
        assert!(
            message.contains("an `extension` holds U+0001 in its `parameters` (\"a\\u{1}\")"),
            "{message}"
        );
        assert!(
            message.contains("a `paragraph` holds U+0002 in its `x\\u{2}` (\"x\\u{2}\")"),
            "{message}"
        );
    }

    #[test]
    fn the_percent_encoding_hint_is_for_the_first_address() {
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "t", "marks": [
                {"type": "link", "attrs": {"href": "x\u{1b}", "title": "a\u{1}"}}
            ]}
        ]}]));
        assert!(
            refusal(&doc).ends_with("(U+001B is `%1B`)"),
            "{}",
            refusal(&doc)
        );

        let doc = doc_of(serde_json::json!([
            {"type": "codeBlock", "attrs": {"language": "py\u{1}"}}
        ]));
        assert!(
            refusal(&doc).ends_with("Remove the character"),
            "{}",
            refusal(&doc)
        );
    }

    #[test]
    fn link_text_is_escaped_and_a_long_value_cut_short() {
        let long = format!("{}\u{1}{}", "a".repeat(100), "b".repeat(100));
        let doc = doc_of(serde_json::json!([{"type": "paragraph", "content": [
            {"type": "text", "text": "\u{1b}[2J\"x\"", "marks": [{"type": "link", "attrs": {"href": long}}]}
        ]}]));
        let message = refusal(&doc);
        assert!(
            message.contains("the link \"\\u{1b}[2J\\\"x\\\"\" holds"),
            "{message}"
        );
        let window = format!("…\"{}\\u{{1}}{}\"…", "a".repeat(30), "b".repeat(30));
        assert!(message.contains(&window), "{message}");
        assert!(!message.contains(&"a".repeat(31)), "{message}");
    }

    #[test]
    fn control_characters_in_text_are_not_refused() {
        let text: String = refused_chars().collect();
        let doc = doc_of(serde_json::json!([
            {"type": "paragraph", "content": [{"type": "text", "text": text}]},
            {"type": "codeBlock", "attrs": {"language": "rust"},
             "content": [{"type": "text", "text": text}]},
            {"type": "paragraph", "content": [{"type": "text", "text": "x",
             "marks": [{"type": "link", "attrs": {"href": "https://example.com/", "count": 1}}]}]},
            {"type": "expand", "localId": "abc", "parameters": {"p": ["q"]},
             "content": [{"type": "paragraph"}]}
        ]));
        check_control_characters(&doc).unwrap();
    }
}
