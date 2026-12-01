//! Clap value parsers for key and ID arguments that also take a URL
//! (rust-works/jiraiya#440).
//!
//! Each parser hands clap the bare key or ID, so the field keeps its type
//! (`String` or `u64`) and no command changes; see
//! [`crate::atlassian::pasted_url`] for the forms. The URLs they resolve are
//! held for this thread until [`Cli::execute`](crate::cli::Cli::execute) takes
//! them with [`take_parsed_urls`] and runs the command inside
//! [`with_pasted_urls`](crate::atlassian::pasted_url::with_pasted_urls), where
//! loading credentials refuses one on another site. Parsing and executing run
//! on the same thread (`main` does both on its own).
//!
//! A new key or ID argument takes one with `value_parser`:
//!
//! ```text
//! /// JIRA issue key (e.g., PROJ-123), or the issue's URL.
//! #[arg(value_parser = pasted_url::issue_key)]
//! pub key: String,
//! ```

use std::cell::RefCell;

use url::Url;

use crate::atlassian::pasted_url::{resolve, RefKind};

thread_local! {
    /// The URLs this thread's parsers have resolved since they were last taken.
    static PARSED_URLS: RefCell<Vec<Url>> = const { RefCell::new(Vec::new()) };
}

/// Takes the URLs this thread's parsers have resolved, each once.
pub fn take_parsed_urls() -> Vec<Url> {
    let parsed = PARSED_URLS.with(|parsed| std::mem::take(&mut *parsed.borrow_mut()));
    let mut urls = Vec::with_capacity(parsed.len());
    for url in parsed {
        if !urls.contains(&url) {
            urls.push(url);
        }
    }
    urls
}

/// Resolves `input` as a `kind`, keeping the URL it came from.
fn parse(kind: RefKind, input: &str) -> Result<String, String> {
    let (value, url) = resolve_one(kind, input)?;
    keep(url);
    Ok(value)
}

/// Resolves `input` as a `kind`, returning the URL it came from rather than
/// keeping it.
fn resolve_one(kind: RefKind, input: &str) -> Result<(String, Option<Url>), String> {
    let resolved = resolve(kind, input).map_err(|e| format!("{e:#}"))?;
    Ok((resolved.value, resolved.url))
}

/// Keeps `urls` for [`take_parsed_urls`].
fn keep(urls: impl IntoIterator<Item = Url>) {
    PARSED_URLS.with(|parsed| parsed.borrow_mut().extend(urls));
}

/// Resolves `input` as a `kind` whose ID is a number.
fn parse_number(kind: RefKind, input: &str) -> Result<u64, String> {
    parse(kind, input)?.parse().map_err(|e| format!("{e}"))
}

/// A Jira issue key, or an issue URL.
///
/// # Errors
///
/// A URL that names no issue.
pub fn issue_key(input: &str) -> Result<String, String> {
    parse(RefKind::Issue, input)
}

/// A Jira issue key that must not be empty, or an issue URL.
///
/// # Errors
///
/// An empty value, or a URL that names no issue.
pub fn nonempty_issue_key(input: &str) -> Result<String, String> {
    if input.is_empty() {
        return Err("a value is required".to_string());
    }
    issue_key(input)
}

/// Comma-separated Jira issue keys, each of which may be an issue URL.
///
/// # Errors
///
/// A URL that names no issue.
pub fn issue_keys(input: &str) -> Result<String, String> {
    if !input.contains("://") {
        return Ok(input.to_string());
    }
    // Keep the URLs only once every item resolves.
    let resolved = input
        .split(',')
        .map(|item| resolve_one(RefKind::Issue, item.trim()))
        .collect::<Result<Vec<_>, _>>()?;
    let (keys, urls): (Vec<_>, Vec<_>) = resolved.into_iter().unzip();
    keep(urls.into_iter().flatten());
    Ok(keys.join(","))
}

/// A Confluence page (or folder) ID, or a page URL.
///
/// # Errors
///
/// A URL that names no page.
pub fn page_id(input: &str) -> Result<String, String> {
    parse(RefKind::Page, input)
}

/// A Confluence blog post ID, or a blog post URL.
///
/// # Errors
///
/// A URL that names no blog post.
pub fn blog_post_id(input: &str) -> Result<String, String> {
    parse(RefKind::BlogPost, input)
}

/// A Confluence page or blog post ID, or the URL of either.
///
/// # Errors
///
/// A URL that names neither.
pub fn content_id(input: &str) -> Result<String, String> {
    parse(RefKind::Content, input)
}

/// A Confluence space key, or a URL in the space.
///
/// # Errors
///
/// A URL that names no space.
pub fn space_key(input: &str) -> Result<String, String> {
    parse(RefKind::Space, input)
}

/// A Jira board ID, or a board URL.
///
/// # Errors
///
/// A URL that names no board, or a value that is not a number.
pub fn board_id(input: &str) -> Result<u64, String> {
    parse_number(RefKind::Board, input)
}

/// A Jira sprint ID, or a URL with `?sprint=`.
///
/// # Errors
///
/// A URL that names no sprint, or a value that is not a number.
pub fn sprint_id(input: &str) -> Result<u64, String> {
    parse_number(RefKind::Sprint, input)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn each_parser_resolves_its_kind_and_keeps_the_url() {
        take_parsed_urls();
        assert_eq!(
            issue_key("https://example.atlassian.net/browse/PROJ-1").unwrap(),
            "PROJ-1"
        );
        assert_eq!(
            page_id("https://example.atlassian.net/wiki/spaces/S/pages/12/T").unwrap(),
            "12"
        );
        assert_eq!(
            blog_post_id("https://example.atlassian.net/wiki/spaces/S/blog/2026/01/31/13/T")
                .unwrap(),
            "13"
        );
        assert_eq!(
            content_id("https://example.atlassian.net/wiki/spaces/S/blog/2026/01/31/13/T").unwrap(),
            "13"
        );
        assert_eq!(
            space_key("https://example.atlassian.net/wiki/spaces/S/overview").unwrap(),
            "S"
        );
        assert_eq!(
            board_id("https://example.atlassian.net/jira/software/projects/P/boards/4").unwrap(),
            4
        );
        assert_eq!(
            sprint_id("https://example.atlassian.net/jira/software/projects/P/boards/4?sprint=5")
                .unwrap(),
            5
        );
        // The same URL twice (the blog post's, and the issue's below) is kept once.
        issue_key("https://example.atlassian.net/browse/PROJ-1").unwrap();
        let urls = take_parsed_urls();
        assert_eq!(urls.len(), 6, "{urls:?}");
        assert!(take_parsed_urls().is_empty());
    }

    #[test]
    fn bare_values_pass_and_keep_no_url() {
        take_parsed_urls();
        assert_eq!(issue_key("PROJ-1").unwrap(), "PROJ-1");
        assert_eq!(page_id("12").unwrap(), "12");
        assert_eq!(space_key("S").unwrap(), "S");
        assert_eq!(board_id("4").unwrap(), 4);
        assert_eq!(sprint_id("5").unwrap(), 5);
        assert_eq!(issue_keys("PROJ-1,PROJ-2").unwrap(), "PROJ-1,PROJ-2");
        assert!(take_parsed_urls().is_empty());
    }

    #[test]
    fn issue_key_lists_resolve_each_url() {
        take_parsed_urls();
        assert_eq!(
            issue_keys("https://example.atlassian.net/browse/PROJ-1, PROJ-2,https://example.atlassian.net/browse/PROJ-3")
                .unwrap(),
            "PROJ-1,PROJ-2,PROJ-3"
        );
        assert_eq!(take_parsed_urls().len(), 2);
        let message = issue_keys(
            "https://example.atlassian.net/browse/PROJ-1,https://example.atlassian.net/wiki/home",
        )
        .unwrap_err();
        assert!(message.contains("names no issue key"), "{message}");
        // A list that fails keeps none of its URLs.
        assert!(take_parsed_urls().is_empty());
    }

    /// Every argument path and argument of `cmd`'s tree.
    fn arguments(cmd: &clap::Command, path: &str, found: &mut Vec<(String, clap::Arg)>) {
        for arg in cmd.get_arguments() {
            found.push((path.to_string(), arg.clone()));
        }
        for sub in cmd.get_subcommands() {
            arguments(sub, &format!("{path} {}", sub.get_name()), found);
        }
    }

    /// Whether `arg`'s value parser is one of these: a URL that names
    /// nothing is refused by them as naming no key or ID, while any other
    /// parser keeps it or refuses it as something else.
    fn takes_urls(arg: &clap::Arg) -> bool {
        let probe = clap::Command::new("probe").arg(
            clap::Arg::new("v")
                .long("v")
                .action(clap::ArgAction::Set)
                .value_parser(arg.get_value_parser().clone()),
        );
        let result = probe.try_get_matches_from(["probe", "--v", "https://example.atlassian.net/"]);
        result.is_err_and(|e| e.to_string().contains("names no"))
    }

    /// Argument names that hold a key or ID in this CLI. An argument with one
    /// of these names must take a URL through a parser here
    /// (rust-works/jiraiya#440), unless [`NOT_URL`] lists it.
    const NAMES: [&str; 19] = [
        "key",
        "keys",
        "issue",
        "issues",
        "parent",
        "child",
        "inward",
        "outward",
        "before",
        "after",
        "board_id",
        "sprint_id",
        "page_id",
        "page",
        "blog_post",
        "space",
        "space_key",
        "target",
        "id",
    ];

    /// Arguments with a name in [`NAMES`] that hold no issue, page, blog
    /// post, space, board or sprint: command path and argument.
    const NOT_URL: [(&str, &str); 7] = [
        // A comment ID.
        ("jiraiya confluence comment replies", "id"),
        // Task IDs.
        ("jiraiya confluence task get", "id"),
        ("jiraiya confluence task complete", "id"),
        ("jiraiya confluence task reopen", "id"),
        // A template ID.
        ("jiraiya confluence template read", "id"),
        // A request-log record ID.
        ("jiraiya log", "id"),
        // An embedded resource's name.
        ("jiraiya resources show", "id"),
    ];

    /// A new command whose key or ID argument does not take a URL fails
    /// here: give it `value_parser = pasted_url::<kind>` (see the module
    /// comment), or list it in [`NOT_URL`] if it names something else.
    #[test]
    fn every_key_or_id_argument_takes_a_url() {
        use clap::CommandFactory;
        let mut found = Vec::new();
        arguments(&crate::cli::Cli::command(), "jiraiya", &mut found);
        let missing: Vec<(&str, &str)> = found
            .iter()
            .map(|(path, arg)| (path.as_str(), arg.get_id().as_str(), arg))
            .filter(|(_, id, _)| NAMES.contains(id))
            .filter(|(path, id, _)| !NOT_URL.contains(&(path, id)))
            .filter_map(|(path, id, arg)| (!takes_urls(arg)).then_some((path, id)))
            .collect();
        assert!(missing.is_empty(), "missing: {missing:#?}");
        let listed: Vec<_> = NOT_URL
            .iter()
            .filter(|(path, id)| {
                !found
                    .iter()
                    .any(|(p, arg)| p == path && arg.get_id().as_str() == *id && !takes_urls(arg))
            })
            .collect();
        assert!(listed.is_empty(), "stale NOT_URL entries: {listed:?}");
    }

    #[test]
    fn errors_name_the_problem() {
        assert_eq!(nonempty_issue_key("").unwrap_err(), "a value is required");
        assert_eq!(nonempty_issue_key("PROJ-1").unwrap(), "PROJ-1");
        let message = board_id("x").unwrap_err();
        assert_eq!(message, "invalid digit found in string");
        let message = sprint_id("https://example.atlassian.net/browse/PROJ-1").unwrap_err();
        assert!(message.contains("names no sprint ID"), "{message}");
        let message = issue_key("https://").unwrap_err();
        assert!(message.contains("is not a valid URL"), "{message}");
    }
}
