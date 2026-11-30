//! What Confluence changes in a body's links when it stores them, and what in
//! a body's attributes it refuses.
//!
//! The ADF schema types a link's `href` as any string and gives it a `title`,
//! and jiraiya sends both as written. Confluence keeps neither as sent:
//!
//! - it discards every link's `title` (rust-works/jiraiya#124);
//! - it replaces an `href` it will not store with `#`, so the link goes
//!   nowhere (rust-works/jiraiya#204);
//! - it changes a link to a bare fragment (`#…`) in a way that depends on the
//!   request ([`LinkWrite`]): on a create it treats one like any relative
//!   address, on an update it keeps one but drops U+FFFE and U+FFFF from it,
//!   and in a comment it replaces one with the comment's own address
//!   (rust-works/jiraiya#292).
//!
//! None of this is refused, because a page as Confluence stored it must still
//! write back. Instead [`link_warnings`] says what will be lost, for page
//! writes (through their plan), creates and comments.
//!
//! `href_change` encodes what Confluence Cloud was observed to do with some
//! 200 forms of `href` written to a test page and read back
//! (rust-works/jiraiya#204), with every format character, every noncharacter
//! and a sample of every other category of character outside ASCII
//! (rust-works/jiraiya#278), with some 400 bare fragments sent through every
//! kind of request (rust-works/jiraiya#292), with some 330 schemes and every
//! ASCII character right after a scheme or as the first of a host
//! (rust-works/jiraiya#303), and with whitespace and control characters at
//! either end of an address (rust-works/jiraiya#314). An `href` it does not
//! recognise is taken to be kept, so a form it misses goes unreported rather
//! than being reported wrongly.
//!
//! A control character that XML 1.0 forbids is different: in an `href`, a
//! link's `title` or another attribute, Confluence refuses the whole body with
//! an HTTP 400 that names nothing (rust-works/jiraiya#253), so
//! [`check_control_characters`] refuses it first. Such a body cannot have been
//! read from Confluence, which never stores one. In a text node Confluence
//! drops these characters instead, so text is not checked.
//!
//! A date whose `timestamp` is not a whole number of milliseconds is refused
//! the same way, by [`check_dates`]: Confluence answers it with an HTTP 400
//! `NumberFormatException` (rust-works/jiraiya#184). Jira stores any non-empty
//! string there, so the shared ADF validator does not check the digits.

use std::borrow::Cow;
use std::fmt::Write as _;
use std::sync::LazyLock;

use anyhow::{bail, Result};
use regex::Regex;

use crate::atlassian::adf::{AdfDocument, AdfMark, AdfNode};
use crate::atlassian::warnings;

/// The warning for a document whose links have titles.
const LINK_TITLE_WARNING: &str =
    "Confluence discards a link's title, so the document's link titles will not be stored";

/// The schemes Confluence keeps, in lowercase. Any other scheme becomes `#`.
const KEPT_SCHEMES: [&str; 24] = [
    "callto", "cvs", "facetime", "feed", "file", "ftp", "ftps", "git", "http", "https", "irc",
    "irc6", "itms", "mailto", "mvn", "news", "nntp", "notes", "skype", "smb", "ssh", "svn", "tel",
    "urn",
];

/// The schemes whose `href` Confluence keeps only with `//` and a host after
/// the colon, in lowercase.
const HOST_SCHEMES: [&str; 4] = ["ftp", "ftps", "http", "https"];

/// The kind of request a body is sent to Confluence with. Confluence changes a
/// link to a bare fragment (`#…`) differently on each (rust-works/jiraiya#292).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkWrite {
    /// Creating a page or blog post.
    Create,
    /// Updating a page or blog post.
    Update,
    /// Adding, replying to or editing a comment, footer or inline.
    Comment,
}

/// The warnings for what Confluence will change in `doc`'s links when it is
/// sent with `write`: one for link titles, if any link has one, then one for
/// each link whose `href` it changes, in document order.
pub fn link_warnings(doc: &AdfDocument, write: LinkWrite) -> Vec<String> {
    let mut found = Found {
        write,
        titled: false,
        changed: Vec::new(),
    };
    found.visit(&doc.content);
    let mut warnings = Vec::new();
    if found.titled {
        warnings.push(LINK_TITLE_WARNING.to_string());
    }
    for warning in found.changed {
        if !warnings.contains(&warning) {
            warnings.push(warning);
        }
    }
    warnings
}

/// Checks a body sent to Confluence with `write` without a write plan (a
/// create or a comment): refuses one [`check_attributes`] refuses, then
/// reports [`link_warnings`] through [`warnings::report`].
pub fn check_links(doc: &AdfDocument, write: LinkWrite) -> Result<()> {
    check_attributes(doc)?;
    for warning in link_warnings(doc, write) {
        warnings::report(warning);
    }
    Ok(())
}

/// Refuses a body whose attributes Confluence refuses: one that
/// [`check_control_characters`] or [`check_dates`] refuses.
pub fn check_attributes(doc: &AdfDocument) -> Result<()> {
    check_control_characters(doc)?;
    check_dates(doc)
}

/// Refuses `doc` when a date's `timestamp`, at any depth, is not a whole
/// number of milliseconds that fits in 64 bits, naming each one.
///
/// Confluence reads the timestamp with Java's `Long.parseLong`, which takes an
/// optional sign and digits, and answers anything else, such as
/// `2026-01-15`, `1.5` or a leading space, with an HTTP 400
/// `NumberFormatException` (rust-works/jiraiya#184). Rust's `i64` parser
/// takes the same forms. An absent or empty timestamp is left to the ADF
/// validator.
pub fn check_dates(doc: &AdfDocument) -> Result<()> {
    let mut found = Vec::new();
    bad_dates_in(&doc.content, &mut found);
    if found.is_empty() {
        return Ok(());
    }
    let dates: Vec<String> = found.iter().map(|t| format!("{t:?}")).collect();
    bail!(
        "Confluence refuses a date whose timestamp is not a whole number of milliseconds \
         since 1970: {}. Write the date as `:date[YYYY-MM-DD]`, or give its milliseconds as \
         `{{timestamp=…}}`",
        dates.join(", ")
    )
}

/// Adds to `found` the timestamp of each date in `nodes`, at any depth, that
/// Confluence cannot read as a number.
fn bad_dates_in<'a>(nodes: &'a [AdfNode], found: &mut Vec<&'a str>) {
    for node in nodes {
        if node.node_type == "date" {
            let timestamp = node
                .attrs
                .as_ref()
                .and_then(|a| a.get("timestamp"))
                .and_then(serde_json::Value::as_str);
            if let Some(t) = timestamp.filter(|t| !t.is_empty() && t.parse::<i64>().is_err()) {
                found.push(t);
            }
        }
        if let Some(content) = &node.content {
            bad_dates_in(content, found);
        }
    }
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

/// What Confluence does to an `href` it does not store as written.
#[derive(Debug, PartialEq, Eq)]
enum HrefChange {
    /// It stores the `href` as `#`, so the link points nowhere, for this
    /// reason.
    Hash(Cow<'static, str>),
    /// On an update, it drops these characters (U+FFFE, U+FFFF) from a bare
    /// fragment and stores what is left.
    Dropped {
        /// Each distinct character dropped, in order.
        chars: Vec<char>,
        /// The `href` without them.
        stored: String,
    },
    /// In a comment, it replaces a bare fragment with the comment's own
    /// address.
    CommentAddress,
}

/// What Confluence does to `href` in a body sent with `write`, or `None` when
/// it keeps it.
///
/// Confluence takes an `href` to be a bare fragment when it starts with `#`
/// and holds no other `#`; it treats any other `href` the same on every
/// request. A bare `#` is not reported: Confluence keeps it, or on a create replaces
/// it with the page's own address, which is where it pointed.
fn href_change(href: &str, write: LinkWrite) -> Option<HrefChange> {
    if href == "#" {
        return None;
    }
    let fragment = href.strip_prefix('#').filter(|rest| !rest.contains('#'));
    if let (Some(fragment), LinkWrite::Update | LinkWrite::Comment) = (fragment, write) {
        if fragment.chars().all(is_trimmed) {
            return Some(HrefChange::Hash(Cow::Borrowed(
                "its fragment is only whitespace",
            )));
        }
        if write == LinkWrite::Comment {
            return Some(HrefChange::CommentAddress);
        }
        return dropped_characters(href);
    }
    known_reason(href)
        .or_else(|| unkept_character(href))
        .map(HrefChange::Hash)
}

/// Whether Confluence trims `c` from a fragment: Java's
/// `Character.isWhitespace`, which unlike [`char::is_whitespace`] leaves out
/// U+0085 and the no-break spaces U+00A0, U+2007 and U+202F. Java also counts
/// U+001C to U+001F, left out here since Confluence refuses them in any
/// attribute.
fn is_trimmed(c: char) -> bool {
    c.is_whitespace() && !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}')
}

/// The characters Confluence drops from a bare fragment on an update, U+FFFE
/// and U+FFFF, if `href` holds any; it keeps every other noncharacter.
fn dropped_characters(href: &str) -> Option<HrefChange> {
    let dropped = |c: &char| matches!(c, '\u{fffe}' | '\u{ffff}');
    let mut chars: Vec<char> = Vec::new();
    for c in href.chars().filter(dropped) {
        if !chars.contains(&c) {
            chars.push(c);
        }
    }
    if chars.is_empty() {
        return None;
    }
    let stored = href.chars().filter(|c| !dropped(c)).collect();
    Some(HrefChange::Dropped { chars, stored })
}

/// A character outside ASCII that is not a letter, a number or a space.
#[allow(clippy::unwrap_used)] // Compile-time constant regex pattern
static UNKEPT_CHARACTER: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"[^\x00-\x7F\p{L}\p{N}\p{Zs}]").unwrap());

/// Why Confluence replaces `href` with `#` for a character it holds, or `None`
/// when it holds none Confluence drops the address for.
///
/// Outside ASCII, Confluence keeps only letters and numbers in an address
/// (and spaces in an absolute one), so an invisible format character such as
/// U+200B, a noncharacter, a combining mark, a dash, a curly quote or an emoji
/// makes it store the address as `#` (rust-works/jiraiya#278). This holds for
/// a bare fragment only on a create; [`href_change`] handles one sent
/// otherwise. Confluence's Unicode tables are older than [`regex`]'s: a letter
/// or number added in Unicode 15.1 or 16.0 goes unreported, although
/// Confluence drops the address for it too.
fn unkept_character(href: &str) -> Option<Cow<'static, str>> {
    let mut found: Vec<char> = Vec::new();
    let mut in_host = false;
    let host = host_range(href);
    for m in UNKEPT_CHARACTER.find_iter(href) {
        in_host |= host.as_ref().is_some_and(|host| host.contains(&m.start()));
        let c = m.as_str().chars().next()?;
        if !found.contains(&c) {
            found.push(c);
        }
    }
    if found.is_empty() {
        return None;
    }
    let names: Vec<String> = found.iter().map(|&c| code_point(c)).collect();
    let pronoun = if found.len() == 1 { "it" } else { "them" };
    let advice = if in_host {
        format!("remove {pronoun}, since a host cannot be percent-encoded")
    } else {
        let encoded: Vec<String> = found.iter().map(|&c| percent_encoded(c)).collect();
        format!(
            "percent-encode {pronoun} as {} or remove {pronoun}",
            and_list(&encoded)
        )
    };
    Some(Cow::Owned(format!(
        "it holds {}, and outside ASCII Confluence keeps only a letter, a number or a space in \
         an address; {advice}",
        and_list(&names)
    )))
}

/// The byte range of an absolute `href`'s host (with any user and port), or
/// `None` when it has no `//` after its scheme.
fn host_range(href: &str) -> Option<std::ops::Range<usize>> {
    let lead = href.len() - href.trim_start_matches(is_trimmed_from_address).len();
    let (scheme, rest) = split_scheme(&href[lead..])?;
    rest.strip_prefix("//")?;
    let start = lead + scheme.len() + "://".len();
    let end = href[start..]
        .find(['/', '?', '#'])
        .map_or(href.len(), |at| start + at);
    Some(start..end)
}

/// `c` percent-encoded as UTF-8, in backticks: `` `%E2%80%8B` `` for U+200B.
fn percent_encoded(c: char) -> String {
    let mut utf8 = [0; 4];
    let mut encoded = String::from("`");
    for byte in c.encode_utf8(&mut utf8).bytes() {
        let _ = write!(encoded, "%{byte:02X}");
    }
    encoded.push('`');
    encoded
}

/// `items` joined as prose: `a`, `a and b`, `a, b and c`.
fn and_list(items: &[String]) -> String {
    match items {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// Why Confluence replaces `href` with `#` for its form, or `None` when its
/// form is one Confluence keeps.
fn known_reason(href: &str) -> Option<Cow<'static, str>> {
    let trimmed = href.trim_matches(is_trimmed_from_address);
    if trimmed.is_empty() {
        return Some(Cow::Borrowed("it is empty"));
    }
    let absolute = split_scheme(trimmed);
    if absolute.is_none() {
        if let Some(reason) = untrimmed_lead_reason(trimmed) {
            return Some(reason);
        }
    }
    // Confluence trims an absolute address before checking it, so only its
    // ends may hold a tab or a line break.
    let checked = if absolute.is_some() { trimmed } else { href };
    if checked
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return Some(Cow::Borrowed(
            "it holds a tab, a line break or another control character",
        ));
    }
    if href.contains(['<', '>', '|', '`']) {
        return Some(Cow::Borrowed("it holds `<`, `>`, `|` or a backtick"));
    }
    let Some((scheme, rest)) = absolute else {
        return relative_reason(href);
    };
    let scheme = scheme.to_ascii_lowercase();
    if !KEPT_SCHEMES.contains(&scheme.as_str()) {
        return Some(Cow::Borrowed("Confluence keeps no link of that scheme"));
    }
    if rest.is_empty() {
        return Some(Cow::Borrowed("it has nothing after the scheme"));
    }
    if HOST_SCHEMES.contains(&scheme.as_str()) {
        match rest.strip_prefix("//").map(|after| after.chars().next()) {
            None => return Some(Cow::Borrowed("it needs `//` after the scheme")),
            Some(None) => return Some(Cow::Borrowed("it has no host")),
            Some(Some('[')) => {
                return Some(Cow::Borrowed("its host is an IP address in brackets"));
            }
            Some(Some(c)) if !starts_kept(c) => {
                return Some(Cow::Owned(format!(
                    "its host starts with {}, and Confluence keeps only a host that starts \
                     with a letter, a number or `/`; remove it",
                    char_name(c)
                )));
            }
            Some(Some(_)) => {}
        }
    } else if let Some(c) = rest.chars().next().filter(|&c| !starts_kept(c)) {
        return Some(Cow::Owned(format!(
            "it has {} right after the scheme, and Confluence keeps only an address that has \
             a letter, a number or `/` there; remove it, since percent-encoding it does not \
             help",
            char_name(c)
        )));
    }
    if rest.contains('\\') {
        return Some(Cow::Borrowed("it holds a backslash"));
    }
    None
}

/// Whether Confluence trims `c` from either end of an `href` before reading
/// it as an absolute address: a space, a tab, a line feed or a carriage
/// return (rust-works/jiraiya#314). It keeps the `href` as written, so
/// `\thttps://example.com/\n` is kept, but stores a carriage return, alone
/// or before a line feed, as a line feed. Java's `trim` also removes the other characters up to U+0020, but
/// Confluence refuses a body that holds one ([`check_control_characters`]).
/// It does not trim a space outside ASCII, such as U+00A0, and a relative
/// `href` is not trimmed: `\t/wiki/x` and `\u{a0}https://example.com/`
/// become `#`.
fn is_trimmed_from_address(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// Why Confluence replaces `trimmed`, an `href` without the characters
/// Confluence trims from its ends, with `#` when it is an absolute address but
/// for characters before its scheme that Confluence keeps in no address, such
/// as U+00A0, U+200B or U+007F, or `None` when it is not one. Confluence trims
/// none of them (rust-works/jiraiya#314), so it reads the `href` as a relative
/// address, which cannot hold `:`. The reason names them, and adds why
/// Confluence would still replace the address without them.
fn untrimmed_lead_reason(trimmed: &str) -> Option<Cow<'static, str>> {
    let rest = trimmed.trim_start_matches(|c: char| {
        c.is_whitespace() || c.is_control() || UNKEPT_CHARACTER.is_match(c.encode_utf8(&mut [0; 4]))
    });
    split_scheme(rest)?;
    let mut found: Vec<char> = Vec::new();
    for c in trimmed[..trimmed.len() - rest.len()].chars() {
        if !is_trimmed_from_address(c) && !found.contains(&c) {
            found.push(c);
        }
    }
    let names: Vec<String> = found.iter().map(|&c| code_point(c)).collect();
    let pronoun = if found.len() == 1 { "it" } else { "them" };
    let mut reason = format!(
        "it starts with {}, which Confluence does not trim before a scheme; remove {pronoun}",
        and_list(&names)
    );
    if let Some(more) = known_reason(rest).or_else(|| unkept_character(rest)) {
        let _ = write!(reason, "; even without {pronoun}, {more}");
    }
    Some(Cow::Owned(reason))
}

/// Whether Confluence keeps an absolute `href` whose part after the scheme
/// (or, for a scheme in [`HOST_SCHEMES`], whose host) starts with `c`: a
/// letter or a number of any script, or `/` (rust-works/jiraiya#303). So
/// `tel:123` and `tel:/+1` are kept but `tel:+1` is not. Any other scheme
/// keeps whatever follows a `/`, so `ssh://+h/x` is kept too.
fn starts_kept(c: char) -> bool {
    c == '/' || KEPT_START.is_match(c.encode_utf8(&mut [0; 4]))
}

/// A letter or a number.
#[allow(clippy::unwrap_used)] // Compile-time constant regex pattern
static KEPT_START: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[\p{L}\p{N}]$").unwrap());

/// `c` for a message: in backticks when it is printable ASCII, else as
/// `U+XXXX`.
fn char_name(c: char) -> String {
    if c.is_ascii_graphic() {
        format!("`{c}`")
    } else {
        code_point(c)
    }
}

/// Why Confluence replaces a relative `href` (a path, query or fragment, or
/// on a create a bare fragment) with `#`, or `None` when it keeps it.
fn relative_reason(href: &str) -> Option<Cow<'static, str>> {
    match href.chars().find(|c| c.is_whitespace()) {
        Some(' ') => {
            return Some(Cow::Borrowed(
                "a relative address cannot hold a space; write one as `%20`",
            ));
        }
        Some(c) => {
            return Some(Cow::Owned(format!(
                "a relative address cannot hold a space ({}); write it as {}",
                code_point(c),
                percent_encoded(c)
            )));
        }
        None => {}
    }
    if href.contains(['(', ')']) {
        return Some(Cow::Borrowed(
            "a relative address cannot hold `(` or `)`; write them as `%28` and `%29`",
        ));
    }
    if href.contains(':') {
        return Some(Cow::Borrowed(
            "a relative address cannot hold `:`; write it as `%3A`",
        ));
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
struct Found {
    /// The request the document is sent with.
    write: LinkWrite,
    /// Whether any link has a title.
    titled: bool,
    /// A warning for each link whose `href` Confluence changes.
    changed: Vec<String>,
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

    /// Records the warning for a finished link, if Confluence changes it.
    fn close(&mut self, run: Option<(&str, String)>) {
        let Some((href, text)) = run else { return };
        if let Some(change) = href_change(href, self.write) {
            let text = if text.trim().is_empty() {
                "a link".to_string()
            } else {
                format!("the link \"{}\"", text.trim())
            };
            self.changed.push(change_warning(&change, &text, href));
        }
    }
}

/// The warning that Confluence will make `change` to `href`, the address of
/// the link described by `text`.
fn change_warning(change: &HrefChange, text: &str, href: &str) -> String {
    match change {
        HrefChange::Hash(reason) => format!(
            "Confluence will store the address of {text} as `#`, so it will point nowhere: \
             {reason} ({href:?})"
        ),
        HrefChange::Dropped { chars, stored } => {
            let names: Vec<String> = chars.iter().map(|&c| code_point(c)).collect();
            let encoded: Vec<String> = chars.iter().map(|&c| percent_encoded(c)).collect();
            let pronoun = if chars.len() == 1 { "it" } else { "them" };
            let target = if stored[1..].chars().all(is_trimmed) {
                "the page itself".to_string()
            } else {
                format!("{stored:?}")
            };
            format!(
                "Confluence will drop {} from the address of {text}, so it will point to \
                 {target}: it keeps neither U+FFFE nor U+FFFF in a fragment; percent-encode \
                 {pronoun} as {} or remove {pronoun} ({href:?})",
                and_list(&names),
                and_list(&encoded)
            )
        }
        HrefChange::CommentAddress => format!(
            "Confluence will replace the address of {text} with the comment's own address, so \
             it will not point to the fragment: a comment keeps no link to a bare fragment; \
             write the page's address before the `#`, such as \
             `/wiki/spaces/SPACE/pages/123{}` ({href:?})",
            href.escape_debug()
        ),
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

    /// The kinds of request, each of which Confluence Cloud was probed with.
    const WRITES: [LinkWrite; 3] = [LinkWrite::Create, LinkWrite::Update, LinkWrite::Comment];

    /// `href`s Confluence Cloud stored as sent (but for a carriage return,
    /// alone or before a line feed, stored as a line feed), read back from a test page created with them,
    /// a page updated with them and a comment. Bare fragments are in
    /// [`FRAGMENTS`].
    const KEPT: &[&str] = &[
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
        "https://example.com/a\u{a0}\u{2009}b",
        "https://example.com/a\u{3000}b",
        "https://example.com/a\u{1680}b",
        "https://example.com/caf\u{e9}",
        "https://th.wikipedia.org/wiki/\u{e1b}\u{e23}\u{e30}\u{e40}\u{e17}\u{e28}\u{e44}\u{e17}\u{e22}",
        "https://example.com/a\u{b9}b",
        "https://example.com/\u{216b}",
        "https://example.com/a\u{aa}b",
        "https://example.com/a\u{663}b",
        "https://example.com/a\u{3164}b",
        "https://example.com/a\u{10570}b",
        "https://example.com/a\u{11f04}b",
        "a\u{b2}b",
        "https://example.com/a%E2%80%94b",
        "https://example.com/a%E2%80%8Bb",
        "https://example.com/cafe%CC%81",
        "a%E2%80%8Bb",
        "a%3Ab",
        "/wiki/a%3Ab",
        "?q=a%3Ab",
        "a/b%3Ac",
        "/wiki/spaces/X/pages/1#section",
        "https://example.com/x#section",
        // rust-works/jiraiya#303: `tel`, `callto`, `cvs` and `irc6` are kept
        // schemes, and what follows a scheme's colon (or `//`, for a host)
        // may start with a letter or a number of any script, or `/`.
        "tel:123",
        "tel:1",
        "TEL:123",
        "tel:0",
        "tel:5551234567",
        "tel:555-1234",
        "tel:555.1234",
        "tel:1 2",
        "tel:1;ext=2",
        "tel:1,2",
        "tel:1*2",
        "tel:1(2)",
        "tel:1?a=b",
        "tel:1#x",
        "tel:1:2",
        "tel:1@2",
        "tel:1/x",
        "tel:1/+",
        "tel:a1",
        "tel:/1",
        "tel:/+1",
        "tel://+1",
        "tel:/",
        "tel://",
        "tel:\u{e9}1",
        "tel:\u{663}",
        "tel:\u{b2}1",
        "tel:\u{216b}1",
        "tel:\u{aa}1",
        "callto:123",
        "callto:x1",
        "CALLTO:1",
        "callto://x",
        "cvs:x1",
        "Cvs:1",
        "cvs://h/x",
        "irc6:x1",
        "IRC6:1",
        "irc6://h",
        "mailto:1",
        "mailto:\u{e9}1",
        "mailto:/+1",
        "mailto://+1",
        "skype:1",
        "skype:live:x",
        "news:1",
        "file:1",
        "file:/",
        "urn:1",
        "urn:/",
        "https:///a.com/",
        "https://0a.com/",
        "https://\u{e9}a.com/",
        "https://\u{663}a.com/",
        "https://\u{216b}a.com/",
        "ftp://\u{b2}a.com/",
        // Only a scheme in `HOST_SCHEMES` has its host checked.
        "ssh://+h/x",
        "smb://-h/x",
        "git://_h/x",
        "irc://%h/x",
        "tel://.h/x",
        "file://~h/x",
        // rust-works/jiraiya#314: Confluence trims a space, a tab or a line
        // break from either end of an absolute address before checking it.
        // It stores a carriage return, alone or before a line feed, as a line
        // feed, which is not reported.
        "\thttps://example.com/",
        "https://example.com/\t",
        "\nhttps://example.com/",
        "https://example.com/\n",
        "\rhttps://example.com/",
        "https://example.com/\r",
        "\r\nhttps://example.com/",
        "https://example.com/\r\n",
        "\nhttps://example.com/\r",
        "\t\n https://example.com/",
        " \thttps://example.com/ \n",
        "\t\thttps://example.com/x\t\t",
        "\thttps://example.com",
        "https://example.com\t",
        "https://example.com:8080\n",
        "\thttps://example.com/a b",
        "\tHTTPS://EXAMPLE.COM/",
        "\ttel:1",
        "tel:1\t",
        "\ntel:1",
        "tel:1\n",
        "\tmailto:a@example.com",
        "mailto:a@example.com\n",
        "\tfile:///x",
        "file:///x\r",
        "\tssh://h",
        "ssh://h\n",
        "\turn:1",
        "urn:1\t",
        // A space outside ASCII is kept at the end of an absolute address,
        // as anywhere after its scheme.
        "https://example.com/\u{a0}",
        "https://example.com/\u{3000}",
        "https://example.com/\u{2003}",
        "https://example.com/\u{1680}",
        "https://example.com/\u{2007}",
        "https://example.com/\u{202f}",
        "tel:1\u{a0}",
        // A relative address may hold a space outside ASCII percent-encoded.
        "a%C2%A0b",
        "/wiki/x%E3%80%80",
    ];

    /// `href`s Confluence Cloud stored as `#`, read back from a test page
    /// created with them, a page updated with them and a comment. Bare
    /// fragments are in [`FRAGMENTS`].
    const REWRITTEN: &[&str] = &[
        "",
        "  ",
        "a b",
        "my file.pdf",
        "www.example.com/x y",
        "/abs path",
        " #x",
        " a",
        "a ",
        "a\tb",
        "a\rb",
        "a\u{a0}b",
        "a\u{2003}b",
        "a#b c",
        "?q=a b",
        "./a b",
        "a(b)",
        "a)",
        "(a",
        "/wiki/a(b)",
        "a<b",
        "a>b",
        "a|b",
        "a`b",
        "/wiki/a:b",
        "/a:b",
        "a/b:c",
        "?q=a:b",
        "./a:b",
        "a#b:c",
        "1a:b",
        "//example.com:80/x",
        "/wiki/x#a b",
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
        "https://example.com/a\u{ad}b",
        "https://example.com/a\u{200b}b",
        "https://example.com/a\u{200c}b",
        "https://example.com/a\u{200d}b",
        "https://example.com/a\u{200e}b",
        "https://example.com/a\u{202e}b",
        "https://example.com/a\u{2060}b",
        "https://example.com/a\u{2066}b",
        "https://example.com/\u{feff}x",
        "\u{feff}https://example.com/",
        "https://example.com/x\u{200b}",
        "https://ex\u{ad}ample.com/",
        "https://example.com/?q=a\u{200b}b",
        "https://example.com/#a\u{200b}b",
        "https://example.com/a\u{fdd0}b",
        "https://example.com/a\u{fffe}b",
        "https://example.com/a\u{ffff}b",
        "https://example.com/a\u{10fffe}b",
        "mailto:a\u{200b}b@example.com",
        "a\u{ad}b",
        "a\u{200b}b",
        "a\u{202a}b",
        "a\u{2069}b",
        "a\u{e0041}b",
        "a\u{fdef}b",
        "?q=a\u{200b}b",
        "?q=a\u{fffe}b",
        "/wiki/a\u{2060}b",
        "https://example.com/cafe\u{301}",
        "https://hi.wikipedia.org/wiki/\u{92d}\u{93e}\u{930}\u{924}",
        "https://example.com/a\u{bc1}b",
        "https://example.com/a\u{20dd}b",
        "https://example.com/a\u{fe0f}b",
        "https://example.com/a\u{2013}b",
        "https://example.com/a\u{2014}b",
        "https://example.com/it\u{2019}s",
        "https://example.com/a\u{b7}b",
        "https://ja.wikipedia.org/wiki/\u{65e5}\u{672c}\u{30fb}\u{6771}\u{4eac}",
        "https://example.com/\u{300c}a\u{300d}",
        "https://example.com/a\u{203f}b",
        "https://example.com/?q=\u{20ac}5",
        "https://example.com/#a\u{2014}b",
        "https://example.com/a\u{d7}b",
        "https://example.com/a\u{2dc}b",
        "https://example.com/a\u{a9}b",
        "https://example.com/\u{1f600}",
        "https://example.com/a\u{fffd}b",
        "https://example.com/a\u{2800}b",
        "https://example.com/a\u{e000}b",
        "https://example.com/a\u{f8ff}b",
        "https://example.com/a\u{378}b",
        // A Unicode 17.0 letter, unassigned in the `regex` crate's 16.0
        // tables. Should those move to 17.0, this row fails: update the
        // Unicode versions in `unkept_character`'s docs and the JFM spec.
        "https://example.com/a\u{16eaf}b",
        "mailto:a\u{a9}b@example.com",
        "/wiki/a\u{20ac}b",
        // rust-works/jiraiya#303: an unknown scheme is rewritten whatever
        // follows it, and so is a kept scheme followed by anything but a
        // letter, a number or `/` (for a host, after the `//`).
        "foo:1",
        "foo:123",
        "foo:0",
        "foo:1/x",
        "sms:123",
        "sip:123",
        "fax:123",
        "x:1",
        "tele:1",
        "tel2:1",
        "ircs:x1",
        "localhost:8080",
        "example.com:8080",
        "example.com:8080/x",
        "http:1",
        "ftp:1",
        "tel:+1",
        "tel:+",
        "tel:+1/x",
        "tel:-1",
        "tel:.1",
        "tel:%1",
        "tel:%2B1",
        "tel:(555)1234",
        "tel:)1",
        "tel: 1",
        "tel:\u{a0}1",
        "tel:!1",
        "tel:\"1",
        "tel:#1",
        "tel:$1",
        "tel:&1",
        "tel:'1",
        "tel:*1",
        "tel:,1",
        "tel::1",
        "tel:;1",
        "tel:=1",
        "tel:?1",
        "tel:@1",
        "tel:[1",
        "tel:]1",
        "tel:^1",
        "tel:_1",
        "tel:{1",
        "tel:}1",
        "tel:~1",
        "tel:\\1",
        "tel:\u{2014}1",
        "tel:\u{200b}1",
        "tel:a\\b",
        "tel:1\u{2014}2",
        "callto:",
        "callto:-1",
        "callto:+15551234567",
        "cvs:",
        "cvs:+1",
        "irc6:",
        "irc6:+1",
        "mailto:+1@x.com",
        "mailto:%41@x.com",
        "mailto:_a@x.com",
        "mailto:.a@x.com",
        "mailto:~a@x.com",
        "skype:+15551234567",
        "facetime:+15551234567",
        "news:-x",
        "urn:%1",
        "file:+1",
        "file:\"x",
        "mailto:?subject=Hello",
        "git:-x",
        "svn:~x",
        "ssh:@x",
        "smb:$x",
        "notes:!x",
        "nntp:=x",
        "irc:#x",
        "itms:&x",
        "feed:*x",
        "mvn:,x",
        "news:;x",
        "facetime::x",
        "skype:'x",
        "https://+a.com/",
        "https://%a.com/",
        "https://~a.com/",
        "https://@a.com/",
        "https://:a.com/",
        "https://!a.com/",
        "https://\u{a0}a.com/",
        "https://\u{2014}a.com/",
        "ftp://*a.com/",
        "ftp://]a.com/",
        // rust-works/jiraiya#314: Confluence trims only a space, a tab or a
        // line break from the ends of an absolute address, keeps none inside
        // it, and trims nothing from a relative one.
        "\u{7f}https://example.com/",
        "https://example.com/\u{7f}",
        "\u{85}https://example.com/",
        "https://example.com/\u{85}",
        "\u{9f}https://example.com/",
        "https://example.com/\u{9f}",
        "\u{2028}https://example.com/",
        "https://example.com/\u{2028}",
        "\u{2029}https://example.com/",
        "https://example.com/\u{2029}",
        "https://example.com/\u{feff}",
        "\u{200b}https://example.com/",
        "https://example.com/\u{200b}",
        "\u{180e}https://example.com/",
        "https://example.com/\u{180e}",
        "\u{a0}https://example.com/",
        "\u{3000}https://example.com/",
        "\u{2003}https://example.com/",
        "\u{1680}https://example.com/",
        "\u{2007}https://example.com/",
        "\u{202f}https://example.com/",
        "\u{a0}tel:1",
        "\u{3000}tel:1",
        "\u{7f}tel:1",
        "tel:1\u{7f}",
        "\thttps://example.com/a\tb",
        "https:\t//example.com/",
        "https://\texample.com/",
        "https\t://example.com/",
        "mailto:\ta@example.com",
        "tel:\t1",
        "\tfoo:1",
        "foo:1\t",
        "\tjavascript:alert(1)",
        "\ttel:",
        "tel:\t",
        "\thttps://",
        "https://\t",
        "\ttel:+1",
        "\thttps://-a.com/",
        "\thttps://example.com/a\\b",
        "\thttps://example.com/a|b",
        "\thttps://ex\u{2014}ample.com/",
        "\t/wiki/x",
        "/wiki/x\t",
        "a\t",
        "\ta",
        "\n/wiki/x",
        "/wiki/x\n",
        "\r/wiki/x",
        "/wiki/x\r",
        "\t?q=1",
        "?q=1\n",
        "\t//example.com/x",
        "//example.com/x\t",
        "\t#x",
        "\n#x",
        " /wiki/x",
        "/wiki/x ",
        "\u{a0}/wiki/x",
        "/wiki/x\u{a0}",
        "\t",
        "\n",
        " \t ",
        "\texample.com",
        "example.com\n",
        "\t\u{a0}https://example.com/",
        "\u{a0}https://example.com/\t",
        "\u{a0}\u{200b}foo:1",
        "\u{a0}https://example.com/a\u{2014}b",
        "\u{a0}https://-a.com/",
        "\u{200b}tel:1",
        "\u{a0}",
        "\u{3000}",
    ];

    /// What Confluence Cloud stored for a bare fragment.
    #[derive(Clone, Copy, Debug)]
    enum Stored {
        /// The fragment as sent.
        Kept,
        /// The page's own address, for a bare `#` on a create.
        PageAddress,
        /// `#`.
        Hash,
        /// The fragment without U+FFFE and U+FFFF, as given (with the page's
        /// own address for a bare `#`).
        Dropped(&'static str),
        /// The comment's own address.
        CommentAddress,
    }

    use Stored::{CommentAddress, Dropped, Hash, Kept, PageAddress};

    /// Bare fragments, each with what Confluence Cloud stored for it on a page
    /// created with it, on a page updated with it, and in a comment (added,
    /// replied, edited, footer or inline). Blog posts behave as pages. One
    /// change is not reported: an update stores a carriage return in a
    /// fragment as a line feed (`#a\rb` becomes `#a\nb`).
    const FRAGMENTS: &[(&str, Stored, Stored, Stored)] = &[
        ("#", PageAddress, Kept, Kept),
        ("#section", Kept, Kept, CommentAddress),
        ("#a\"b", Kept, Kept, CommentAddress),
        ("#a\\b", Kept, Kept, CommentAddress),
        ("#a%20b", Kept, Kept, CommentAddress),
        ("#a%3Ab", Kept, Kept, CommentAddress),
        ("#a%EF%BF%BEb", Kept, Kept, CommentAddress),
        ("#a{b}[c]^~", Kept, Kept, CommentAddress),
        ("#caf\u{e9}", Kept, Kept, CommentAddress),
        ("#\u{65e5}\u{672c}", Kept, Kept, CommentAddress),
        ("#a b", Hash, Kept, CommentAddress),
        ("#x ", Hash, Kept, CommentAddress),
        ("# x", Hash, Kept, CommentAddress),
        ("#a(b)", Hash, Kept, CommentAddress),
        ("#a<b", Hash, Kept, CommentAddress),
        ("#a>b", Hash, Kept, CommentAddress),
        ("#a|b", Hash, Kept, CommentAddress),
        ("#a`b", Hash, Kept, CommentAddress),
        ("#a:b", Hash, Kept, CommentAddress),
        ("#:", Hash, Kept, CommentAddress),
        ("#a/b:c", Hash, Kept, CommentAddress),
        ("#a\tb", Hash, Kept, CommentAddress),
        ("#a\nb", Hash, Kept, CommentAddress),
        ("#a\u{7f}b", Hash, Kept, CommentAddress),
        ("#a\u{85}b", Hash, Kept, CommentAddress),
        ("#a\u{9f}b", Hash, Kept, CommentAddress),
        ("#a\u{2028}b", Hash, Kept, CommentAddress),
        ("#a\u{a0}b", Hash, Kept, CommentAddress),
        ("#a\u{2003}b", Hash, Kept, CommentAddress),
        ("#\u{a0}", Hash, Kept, CommentAddress),
        ("#\u{2007}", Hash, Kept, CommentAddress),
        ("#\u{202f}", Hash, Kept, CommentAddress),
        ("#\u{85}", Hash, Kept, CommentAddress),
        ("#a\u{ad}b", Hash, Kept, CommentAddress),
        ("#a\u{200b}b", Hash, Kept, CommentAddress),
        ("#a\u{202e}b", Hash, Kept, CommentAddress),
        ("#a\u{feff}b", Hash, Kept, CommentAddress),
        ("#\u{2066}a\u{2069}", Hash, Kept, CommentAddress),
        ("#a\u{fdd0}b", Hash, Kept, CommentAddress),
        ("#a\u{1fffe}b", Hash, Kept, CommentAddress),
        ("#a\u{10ffff}b", Hash, Kept, CommentAddress),
        ("#a\u{2014}b", Hash, Kept, CommentAddress),
        ("#a\u{20ac}b", Hash, Kept, CommentAddress),
        ("#a\u{301}b", Hash, Kept, CommentAddress),
        ("#a\u{1f600}b", Hash, Kept, CommentAddress),
        ("#a\u{fffe}b", Hash, Dropped("#ab"), CommentAddress),
        ("#a\u{ffff}b", Hash, Dropped("#ab"), CommentAddress),
        ("#a\u{fffe}\u{ffff}b", Hash, Dropped("#ab"), CommentAddress),
        ("#a b\u{fffe}", Hash, Dropped("#a b"), CommentAddress),
        (
            "#a\u{fffe}\u{200b}b",
            Hash,
            Dropped("#a\u{200b}b"),
            CommentAddress,
        ),
        ("#\u{fffe}", Hash, Dropped("#"), CommentAddress),
        ("# \u{fffe}", Hash, Dropped("# "), CommentAddress),
        (
            "#\u{2003}\u{fffe}",
            Hash,
            Dropped("#\u{2003}"),
            CommentAddress,
        ),
        ("# ", Hash, Hash, Hash),
        ("#  ", Hash, Hash, Hash),
        ("#\t", Hash, Hash, Hash),
        ("#\n", Hash, Hash, Hash),
        ("#\r", Hash, Hash, Hash),
        ("#\u{2003}", Hash, Hash, Hash),
        ("#\u{3000}", Hash, Hash, Hash),
        ("#\u{2028}", Hash, Hash, Hash),
        ("#\u{2029}", Hash, Hash, Hash),
        ("#\u{1680}", Hash, Hash, Hash),
        ("#\u{205f}", Hash, Hash, Hash),
        ("#\u{2000}", Hash, Hash, Hash),
        ("#\u{200a}", Hash, Hash, Hash),
        // A second `#` makes it an ordinary relative address.
        ("#a#b", Kept, Kept, Kept),
        ("##", Kept, Kept, Kept),
        ("#a#b c", Hash, Hash, Hash),
        ("# #", Hash, Hash, Hash),
        ("#a#b(c)", Hash, Hash, Hash),
        ("#a#b\u{2014}", Hash, Hash, Hash),
        ("#a#b\u{fffe}", Hash, Hash, Hash),
    ];

    /// Whether `change` is what jiraiya should report for `stored`.
    fn reports(change: Option<&HrefChange>, stored: Stored) -> bool {
        match (stored, change) {
            (Kept | PageAddress, None)
            | (Hash, Some(HrefChange::Hash(_)))
            | (CommentAddress, Some(HrefChange::CommentAddress)) => true,
            (Dropped(want), Some(HrefChange::Dropped { stored, .. })) => stored == want,
            _ => false,
        }
    }

    /// The reason Confluence stores `href` as `#` when sent with `write`.
    fn hash_reason(href: &str, write: LinkWrite) -> Option<String> {
        match href_change(href, write) {
            Some(HrefChange::Hash(reason)) => Some(reason.into_owned()),
            _ => None,
        }
    }

    #[test]
    fn the_table_helpers_tell_a_mismatch() {
        // A row whose stored form differs from what is reported fails.
        assert!(!reports(None, Hash));
        assert!(!reports(Some(&HrefChange::CommentAddress), Kept));
        // Only `Hash` has a reason.
        assert_eq!(hash_reason("#a\u{fffe}b", LinkWrite::Update), None);
        assert_eq!(hash_reason("#top", LinkWrite::Comment), None);
    }

    #[test]
    fn hrefs_confluence_keeps_are_not_reported() {
        for write in WRITES {
            for href in KEPT {
                assert_eq!(href_change(href, write), None, "{write:?} {href:?}");
            }
        }
    }

    #[test]
    fn hrefs_confluence_replaces_are_reported() {
        for write in WRITES {
            for href in REWRITTEN {
                assert!(hash_reason(href, write).is_some(), "{write:?} {href:?}");
            }
        }
    }

    #[test]
    fn each_bare_fragment_is_reported_as_each_request_stores_it() {
        for &(href, create, update, comment) in FRAGMENTS {
            for (write, stored) in [
                (LinkWrite::Create, create),
                (LinkWrite::Update, update),
                (LinkWrite::Comment, comment),
            ] {
                let change = href_change(href, write);
                assert!(
                    reports(change.as_ref(), stored),
                    "{write:?} {href:?}: {change:?}, stored {stored:?}"
                );
            }
        }
    }

    #[test]
    fn a_bare_fragment_on_a_create_has_the_reasons_of_a_relative_address() {
        for (href, reason) in [
            ("#a b", "`%20`"),
            ("#a(b)", "`%28`"),
            ("#a:b", "`%3A`"),
            ("#a|b", "`|`"),
            ("#a\tb", "control character"),
            ("#a\u{200b}b", "U+200B"),
            ("#a\u{fffe}b", "U+FFFE"),
        ] {
            let got = hash_reason(href, LinkWrite::Create).unwrap();
            assert!(got.contains(reason), "{href:?}: {got}");
        }
        assert_eq!(
            hash_reason("# ", LinkWrite::Update).unwrap(),
            "its fragment is only whitespace"
        );
    }

    #[test]
    fn dropped_characters_are_named_once_each_in_order() {
        assert_eq!(
            href_change("#\u{ffff}a\u{fffe}\u{ffff}", LinkWrite::Update),
            Some(HrefChange::Dropped {
                chars: vec!['\u{ffff}', '\u{fffe}'],
                stored: "#a".to_string(),
            })
        );
    }

    #[test]
    fn a_dropped_character_warning_names_the_characters_and_what_is_left() {
        let doc = linked("#a\u{fffe}b");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will drop U+FFFE from the address of the link \"docs\", so it will \
                 point to \"#ab\": it keeps neither U+FFFE nor U+FFFF in a fragment; \
                 percent-encode it as `%EF%BF%BE` or remove it (\"#a\\u{fffe}b\")"
            ]
        );
        let doc = linked("# \u{ffff}\u{fffe}");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will drop U+FFFF and U+FFFE from the address of the link \"docs\", \
                 so it will point to the page itself: it keeps neither U+FFFE nor U+FFFF in a \
                 fragment; percent-encode them as `%EF%BF%BF` and `%EF%BF%BE` or remove them \
                 (\"# \\u{ffff}\\u{fffe}\")"
            ]
        );
    }

    #[test]
    fn a_comment_s_fragment_warning_says_to_write_the_page_s_address() {
        let doc = linked("#top");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Comment),
            [
                "Confluence will replace the address of the link \"docs\" with the comment's \
                 own address, so it will not point to the fragment: a comment keeps no link to a \
                 bare fragment; write the page's address before the `#`, such as \
                 `/wiki/spaces/SPACE/pages/123#top` (\"#top\")"
            ]
        );
        assert!(link_warnings(&doc, LinkWrite::Create).is_empty());
        assert!(link_warnings(&doc, LinkWrite::Update).is_empty());

        let warnings = link_warnings(&linked("#a\tb"), LinkWrite::Comment);
        assert!(
            warnings[0].contains("`/wiki/spaces/SPACE/pages/123#a\\tb`"),
            "{warnings:?}"
        );
    }

    #[test]
    fn a_fragment_only_of_trimmed_whitespace_is_stored_as_a_hash() {
        // On an update and in a comment, Confluence trims what Java's
        // `Character.isWhitespace` counts; a create stores any whitespace
        // in a fragment as `#`.
        let mut whitespace = 0;
        for c in ('\t'..='\u{3000}').filter(|c| c.is_whitespace()) {
            whitespace += 1;
            let href = format!("#{c}");
            let trimmed = !matches!(c, '\u{85}' | '\u{a0}' | '\u{2007}' | '\u{202f}');
            assert!(hash_reason(&href, LinkWrite::Create).is_some(), "{href:?}");
            for (write, untrimmed) in [
                (LinkWrite::Update, None),
                (LinkWrite::Comment, Some(HrefChange::CommentAddress)),
            ] {
                let change = href_change(&href, write);
                if trimmed {
                    assert_eq!(
                        change,
                        Some(HrefChange::Hash(Cow::Borrowed(
                            "its fragment is only whitespace"
                        ))),
                        "{write:?} {href:?}"
                    );
                } else {
                    assert_eq!(change, untrimmed, "{write:?} {href:?}");
                }
            }
        }
        assert_eq!(whitespace, 25);
    }

    /// The format characters (Unicode 17's category Cf) and noncharacters
    /// written to a test page, each of which Confluence Cloud stored as `#` in
    /// an absolute URL, a relative path and a query, and in a bare fragment on
    /// a create. An update kept each in a bare fragment, except that it
    /// dropped U+FFFE and U+FFFF from one. A sample of every other
    /// category outside ASCII was stored as `#` the same way, except letters,
    /// numbers and, in an absolute URL, spaces; `KEPT` and `REWRITTEN` hold
    /// examples of each.
    fn probed_format_and_noncharacters() -> Vec<char> {
        let format = [
            (0xad, 0xad),
            (0x600, 0x605),
            (0x61c, 0x61c),
            (0x6dd, 0x6dd),
            (0x70f, 0x70f),
            (0x890, 0x891),
            (0x8e2, 0x8e2),
            (0x180e, 0x180e),
            (0x200b, 0x200f),
            (0x202a, 0x202e),
            (0x2060, 0x2064),
            (0x2066, 0x206f),
            (0xfeff, 0xfeff),
            (0xfff9, 0xfffb),
            (0x110bd, 0x110bd),
            (0x110cd, 0x110cd),
            (0x13430, 0x1343f),
            (0x1bca0, 0x1bca3),
            (0x1d173, 0x1d17a),
            (0xe0001, 0xe0001),
            (0xe0020, 0xe007f),
        ];
        let planes =
            (0..=0x10).flat_map(|plane| [plane * 0x10000 + 0xfffe, plane * 0x10000 + 0xffff]);
        format
            .into_iter()
            .flat_map(|(first, last)| first..=last)
            .chain(0xfdd0..=0xfdef)
            .chain(planes)
            .map(|cp| char::from_u32(cp).unwrap())
            .collect()
    }

    #[test]
    fn each_probed_format_character_and_noncharacter_is_reported() {
        let probed = probed_format_and_noncharacters();
        assert_eq!(probed.len(), 170 + 66);
        for c in probed {
            let fragment = format!("#a{c}b");
            for href in [
                format!("https://example.com/a{c}b"),
                format!("a{c}b"),
                format!("?q=a{c}b"),
                fragment.clone(),
            ] {
                let reason = hash_reason(&href, LinkWrite::Create).unwrap_or_default();
                assert!(reason.contains(&code_point(c)), "{href:?}: {reason}");
            }
            let dropped = matches!(c, '\u{fffe}' | '\u{ffff}');
            assert_eq!(
                href_change(&fragment, LinkWrite::Update).is_some(),
                dropped,
                "{c:?}"
            );
            assert_eq!(
                href_change(&fragment, LinkWrite::Comment),
                Some(HrefChange::CommentAddress),
                "{c:?}"
            );
        }
    }

    #[test]
    fn letters_newer_than_confluence_s_unicode_go_unreported() {
        // Confluence Cloud stored both as `#`: its Unicode tables are 15.0's,
        // so a letter from Unicode 15.1 (U+2EBF0) or a digit from 16.0
        // (U+10D45) is not one there. The `regex` crate's tables are 16.0's,
        // so jiraiya takes them to be kept; a form the rules miss goes
        // unreported rather than being reported wrongly.
        for href in [
            "https://example.com/a\u{2ebf0}b",
            "https://example.com/a\u{10d45}b",
        ] {
            assert_eq!(href_change(href, LinkWrite::Create), None, "{href:?}");
        }
    }

    #[test]
    fn and_list_joins_items_as_prose() {
        let items = |n: usize| -> Vec<String> {
            ["a", "b", "c"][..n]
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        assert_eq!(and_list(&items(0)), "");
        assert_eq!(and_list(&items(1)), "a");
        assert_eq!(and_list(&items(2)), "a and b");
        assert_eq!(and_list(&items(3)), "a, b and c");
    }

    #[test]
    fn a_format_character_warning_names_the_link_and_escapes_the_character() {
        let doc = linked("https://example.com/a\u{200b}b");
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will store the address of the link \"docs\" as `#`, so it will \
                 point nowhere: it holds U+200B, and outside ASCII Confluence keeps only a \
                 letter, a number or a space in an address; percent-encode it as `%E2%80%8B` or \
                 remove it (\"https://example.com/a\\u{200b}b\")"
            ]
        );
    }

    #[test]
    fn each_reason_says_what_to_change() {
        for (href, reason) in [
            ("", "it is empty"),
            ("a\nb", "control character"),
            ("\thttps://example.com/a\tb", "control character"),
            (
                "\u{a0}https://example.com/",
                "it starts with U+00A0, which Confluence does not trim before a scheme; remove \
                 it",
            ),
            ("\u{3000}tel:1", "it starts with U+3000,"),
            ("\t\u{a0}https://example.com/\t", "it starts with U+00A0,"),
            ("\u{200b}https://example.com/", "it starts with U+200B,"),
            ("\u{7f}tel:1", "it starts with U+007F,"),
            (
                "\u{a0}\u{200b}\t\u{a0}foo:1",
                "it starts with U+00A0 and U+200B, which Confluence does not trim before a \
                 scheme; remove them; even without them, Confluence keeps no link of that \
                 scheme",
            ),
            (
                "\u{a0}https://example.com/a\u{2014}b",
                "remove it; even without it, it holds U+2014,",
            ),
            (
                "\u{a0}/wiki/x",
                "a relative address cannot hold a space (U+00A0); write it as `%C2%A0`",
            ),
            ("\u{3000}", "a space (U+3000); write it as `%E3%80%80`"),
            ("a|b", "`|`"),
            ("foo:1", "no link of that scheme"),
            (
                "tel:+1",
                "it has `+` right after the scheme, and Confluence keeps only an address that has \
                 a letter, a number or `/` there; remove it, since percent-encoding it does not \
                 help",
            ),
            ("mailto:\u{a0}a@example.com", "it has U+00A0 right after"),
            ("mailto:", "nothing after the scheme"),
            ("https:x", "needs `//`"),
            ("https://", "no host"),
            ("http://[::1]/", "in brackets"),
            ("http://-/", "starts with `-`"),
            (
                "https://+a.com/",
                "its host starts with `+`, and Confluence keeps only a host that starts with a \
                 letter, a number or `/`; remove it",
            ),
            ("https://\u{2014}a.com/", "its host starts with U+2014,"),
            ("smb://h\\x", "backslash"),
            ("a b", "`%20`"),
            ("a(b)", "`%28`"),
            ("/a:b", "`%3A`"),
            ("a\u{200b}b", "U+200B"),
            ("https://example.com/a\u{2014}b", "`%E2%80%94`"),
            ("a\u{1f600}b", "`%F0%9F%98%80`"),
            (
                "https://example.com/it\u{2019}s\u{2014}x\u{2019}",
                "it holds U+2019 and U+2014, and outside ASCII Confluence keeps only a letter, a \
                 number or a space in an address; percent-encode them as `%E2%80%99` and \
                 `%E2%80%94` or remove them",
            ),
            ("a\u{ad}\u{200b}\u{fffe}b", "U+00AD, U+200B and U+FFFE,"),
            (
                "https://user@ex\u{ad}ample.com:8080/a\u{2014}b",
                "it holds U+00AD and U+2014, and outside ASCII Confluence keeps only a letter, a \
                 number or a space in an address; remove them, since a host cannot be \
                 percent-encoded",
            ),
            ("https://ex\u{ad}ample.com", "remove it, since a host"),
            ("\t https://ex\u{ad}ample.com/\n", "remove it, since a host"),
            ("https://ex\u{ad}ample.com?q", "remove it, since a host"),
            (
                "https://example.com?q=\u{ad}",
                "percent-encode it as `%C2%AD`",
            ),
            (
                "mailto:a\u{ad}b@example.com",
                "percent-encode it as `%C2%AD`",
            ),
        ] {
            let got = hash_reason(href, LinkWrite::Create).unwrap();
            assert!(got.contains(reason), "{href:?}: {got}");
        }
    }

    #[test]
    fn a_link_names_its_text_and_address() {
        let doc = markdown_to_adf("Call [**our** desk](tel:+1555) now").unwrap();
        assert_eq!(
            link_warnings(&doc, LinkWrite::Update),
            [
                "Confluence will store the address of the link \"our desk\" as `#`, so it will \
                 point nowhere: it has `+` right after the scheme, and Confluence keeps only an \
                 address that has a letter, a number or `/` there; remove it, since \
                 percent-encoding it does not help (\"tel:+1555\")"
            ]
        );
    }

    #[test]
    fn links_are_found_at_any_depth_and_reported_once() {
        let doc = markdown_to_adf(
            "- [a](https://example.com \"t\")\n\n> [x](tel:+1) and [x](tel:+1)\n\n| [y](a b) |\n|---|\n| [z](https://example.com) |",
        )
        .unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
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
                 "marks": [{"type": "link", "attrs": {"href": "tel:+1"}}]},
                {"type": "text", "text": " ",
                 "marks": [{"type": "link", "attrs": {"href": "https://example.com", "title": null}}]}
            ]}]
        }))
        .unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("address of a link as"), "{warnings:?}");
    }

    #[test]
    fn a_title_in_parentheses_and_an_autolink_are_checked_like_any_link() {
        // rust-works/jiraiya#123: both are read as links.
        let doc = markdown_to_adf("[a](https://example.com (t)) and <tel:+1555>").unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Update);
        assert_eq!(warnings.len(), 2, "{warnings:?}");
        assert_eq!(warnings[0], LINK_TITLE_WARNING);
        assert!(warnings[1].contains("\"tel:+1555\""), "{warnings:?}");
    }

    #[test]
    fn a_plain_document_has_no_link_warnings() {
        let doc = markdown_to_adf("[a](https://example.com) and [b](#top) and text").unwrap();
        assert!(link_warnings(&doc, LinkWrite::Update).is_empty());
    }

    #[test]
    fn a_phone_link_confluence_keeps_is_not_reported() {
        // rust-works/jiraiya#303: Confluence keeps `tel:` without a leading
        // `+`, and rewrites it with one.
        let doc = markdown_to_adf("[desk](tel:5551234567) or [mobile](tel:+15551234567)").unwrap();
        let warnings = link_warnings(&doc, LinkWrite::Create);
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(warnings[0].contains("\"mobile\""), "{warnings:?}");
    }

    #[test]
    fn check_links_reports_each_warning() {
        let doc = markdown_to_adf("[a](https://example.com \"t\") [b](tel:+1)").unwrap();
        let (checked, reported) = warnings::collect_sync(|| check_links(&doc, LinkWrite::Update));
        checked.unwrap();
        assert_eq!(reported, link_warnings(&doc, LinkWrite::Update));
        assert_eq!(reported.len(), 2);
    }

    #[test]
    fn check_links_refuses_before_reporting() {
        let doc = linked("tel:+1\u{1}");
        let (checked, reported) = warnings::collect_sync(|| check_links(&doc, LinkWrite::Update));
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
        let doc = markdown_to_adf("Call [**our** desk](tel:+1) now").unwrap();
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

    // ---- Dates (rust-works/jiraiya#184) -----------------------------------

    /// A table cell holding a paragraph with a date whose timestamp is each of
    /// `timestamps`, and an empty one.
    fn dated(timestamps: &[&str]) -> AdfDocument {
        let dates: Vec<serde_json::Value> = timestamps
            .iter()
            .map(|t| serde_json::json!({"type": "date", "attrs": {"timestamp": t}}))
            .chain([serde_json::json!({"type": "date", "attrs": {}})])
            .collect();
        doc_of(
            serde_json::json!([{"type": "table", "content": [{"type": "tableRow", "content": [
                {"type": "tableCell", "content": [{"type": "paragraph", "content": dates}]}
            ]}]}]),
        )
    }

    #[test]
    fn dates_confluence_reads_pass() {
        // Each was stored as sent (`+` is dropped); an empty one is left to
        // the ADF validator.
        let doc = dated(&["1767225600000", "-86400000", "0", "+1767225600000", ""]);
        assert!(check_dates(&doc).is_ok());
        assert!(check_attributes(&doc).is_ok());
    }

    #[test]
    fn dates_confluence_cannot_read_are_named() {
        let doc = dated(&["1", "2026-01-15", " 1", "1.5", "99999999999999999999"]);
        let message = check_attributes(&doc).unwrap_err().to_string();
        assert_eq!(
            message,
            "Confluence refuses a date whose timestamp is not a whole number of milliseconds \
             since 1970: \"2026-01-15\", \" 1\", \"1.5\", \"99999999999999999999\". Write the \
             date as `:date[YYYY-MM-DD]`, or give its milliseconds as `{timestamp=…}`"
        );
        let (checked, _) = warnings::collect_sync(|| check_links(&doc, LinkWrite::Update));
        assert!(checked.is_err());
    }

    #[test]
    fn control_characters_are_refused_before_dates() {
        let mut doc = dated(&["x"]);
        doc.content.extend(linked("a\u{1}").content);
        assert!(check_attributes(&doc)
            .unwrap_err()
            .to_string()
            .contains("control character"));
    }
}
