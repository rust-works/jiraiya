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

use crate::atlassian::jira_filter_share::FilterShareSpec;
use crate::atlassian::jira_sprint::SprintDestination;
use crate::atlassian::pasted_url::{is_url, resolve, RefKind};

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

/// Resolves each item of the comma-separated list `input` as a `kind`, and
/// joins them with commas again. A list with no URL is left as it is. The URLs
/// are kept only once every item resolves.
///
/// A URL with a query or fragment must be the last item, or be followed by
/// another URL: the comma after it may be the URL's own, and the rest of the
/// URL would be taken for another item (rust-works/jiraiya#721).
fn parse_list(kind: RefKind, input: &str) -> Result<String, String> {
    if !input.contains("://") {
        return Ok(input.to_string());
    }
    let items: Vec<&str> = input.split(',').map(str::trim).collect();
    // What follows a URL's query may be the rest of it.
    if items
        .windows(2)
        .any(|pair| is_url(pair[0]) && pair[0].contains(['?', '#']) && !is_url(pair[1]))
    {
        return Err(format!(
            "cannot tell where a URL ends in {input:?}: write a comma in a URL as %2C; if the \
             comma separates two items, leave out the URL's query and fragment, or give its key \
             instead"
        ));
    }
    let resolved = items
        .iter()
        .map(|item| resolve_one(kind, item))
        .collect::<Result<Vec<_>, _>>()?;
    let (values, urls): (Vec<_>, Vec<_>) = resolved.into_iter().unzip();
    keep(urls.into_iter().flatten());
    Ok(values.join(","))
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
/// A URL that names no issue, or one whose query or fragment holds a comma
/// that cannot be told from the list's.
pub fn issue_keys(input: &str) -> Result<String, String> {
    parse_list(RefKind::Issue, input)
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

/// Comma-separated space keys, each of which may be a URL in the space.
///
/// # Errors
///
/// A URL that names no space, or one whose query or fragment holds a comma
/// that cannot be told from the list's.
pub fn space_keys(input: &str) -> Result<String, String> {
    parse_list(RefKind::Space, input)
}

/// A Jira board ID, or a board URL.
///
/// # Errors
///
/// A URL that names no board, or a value that is not a number.
pub fn board_id(input: &str) -> Result<u64, String> {
    parse_number(RefKind::Board, input)
}

/// A Jira board ID, or the URL of the board itself, for a command that
/// deletes the board.
///
/// # Errors
///
/// A URL that names no board or names something on one, or a value that is
/// not a number.
pub fn own_board_id(input: &str) -> Result<u64, String> {
    parse_number(RefKind::OwnBoard, input)
}

/// A Jira sprint ID, or a URL with `?sprint=`.
///
/// # Errors
///
/// A URL that names no sprint, or a value that is not a number.
pub fn sprint_id(input: &str) -> Result<u64, String> {
    parse_number(RefKind::Sprint, input)
}

/// Where a closing sprint's open issues go: `next`, `backlog`, a sprint ID or
/// a URL with `?sprint=`.
///
/// # Errors
///
/// Any other value, and a URL that names no sprint.
pub fn sprint_destination(input: &str) -> Result<SprintDestination, String> {
    if is_url(input) {
        sprint_id(input).map(SprintDestination::Sprint)
    } else {
        input.parse()
    }
}

/// A Jira saved filter ID, or a URL with `?filter=`.
///
/// # Errors
///
/// A URL that names no saved filter.
pub fn filter_id(input: &str) -> Result<String, String> {
    parse(RefKind::Filter, input)
}

/// A Jira dashboard ID, or a dashboard URL.
///
/// # Errors
///
/// A URL that names no dashboard.
pub fn dashboard_id(input: &str) -> Result<String, String> {
    parse(RefKind::Dashboard, input)
}

/// A Jira project key (or, where taken, ID), or a URL in the project.
///
/// # Errors
///
/// A URL that names no project.
pub fn project_key(input: &str) -> Result<String, String> {
    parse(RefKind::Project, input)
}

/// A Jira project key or ID, or the URL of the project itself, for a command
/// that deletes the project.
///
/// # Errors
///
/// A URL that names no project, or names something inside one.
pub fn own_project_key(input: &str) -> Result<String, String> {
    parse(RefKind::OwnProject, input)
}

/// A filter share target ([`FilterShareSpec`]), whose project may be a URL in
/// it: `project:<URL>` or `project:<URL>:ROLE`.
///
/// # Errors
///
/// A target of no known form, a URL that names no project, or a URL followed
/// by something that cannot be told from a role.
pub fn share_spec(input: &str) -> Result<FilterShareSpec, String> {
    let url_value = input
        .split_once(':')
        .filter(|(kind, value)| kind.trim() == "project" && is_url(value));
    let Some((_, value)) = url_value else {
        return input.parse();
    };
    let (url, role) = split_role(value.trim())?;
    let project = project_key(url)?;
    Ok(FilterShareSpec::Project {
        project,
        role: role.map(str::to_string),
    })
}

/// Splits a project URL from the role after it, at the `:` past the URL's
/// host (and port).
///
/// The split is made only where it cannot be taken two ways: one `:`, before
/// any `?` or `#`, with none of `/`, `?` or `#` after it. A wrong split would
/// share with another role than the one named, or add a role to a URL that
/// holds a `:` of its own.
///
/// # Errors
///
/// A `:` past the host that is not such a separator.
fn split_role(value: &str) -> Result<(&str, Option<&str>), String> {
    let host = value.find("://").map_or(0, |i| i + 3);
    let path = value[host..]
        .find(['/', '?', '#'])
        .map_or(value.len(), |i| host + i);
    let Some(colon) = value[path..].find(':').map(|i| path + i) else {
        return Ok((value, None));
    };
    let (url, role) = (&value[..colon], value[colon + 1..].trim());
    if url.contains(['?', '#']) || role.is_empty() || role.contains([':', '/', '?', '#']) {
        return Err(format!(
            "cannot tell the project URL from a role in {value:?}: leave out the URL's query, \
             or give the project's key instead of its URL"
        ));
    }
    Ok((url.trim_end(), Some(role)))
}

/// Comma-separated project keys, each of which may be a project URL.
///
/// # Errors
///
/// A URL that names no project, or one whose query or fragment holds a comma
/// that cannot be told from the list's.
pub fn project_keys(input: &str) -> Result<String, String> {
    parse_list(RefKind::Project, input)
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
    fn filter_and_project_parsers_resolve_urls_and_keep_them() {
        take_parsed_urls();
        assert_eq!(
            filter_id("https://example.atlassian.net/issues/?filter=10000").unwrap(),
            "10000"
        );
        assert_eq!(
            project_key("https://example.atlassian.net/jira/software/projects/P/boards/4").unwrap(),
            "P"
        );
        assert_eq!(filter_id("10000").unwrap(), "10000");
        assert_eq!(project_key("P").unwrap(), "P");
        assert_eq!(take_parsed_urls().len(), 2);
    }

    #[test]
    fn share_targets_take_a_project_url() {
        take_parsed_urls();
        let project = |project: &str, role: Option<&str>| FilterShareSpec::Project {
            project: project.to_string(),
            role: role.map(str::to_string),
        };
        for (input, expected) in [
            (
                "project:https://example.atlassian.net/browse/PROJ",
                project("PROJ", None),
            ),
            (
                " project : https://example.atlassian.net/jira/software/projects/PROJ/boards/4 ",
                project("PROJ", None),
            ),
            (
                "project:https://example.atlassian.net/browse/PROJ:Developers",
                project("PROJ", Some("Developers")),
            ),
            (
                "project:https://example.atlassian.net/browse/PROJ : 10002",
                project("PROJ", Some("10002")),
            ),
            (
                "project:https://jira.example.com:8443/projects/PROJ",
                project("PROJ", None),
            ),
            (
                "project:https://jira.example.com:8443/projects/PROJ:Users",
                project("PROJ", Some("Users")),
            ),
            // Bare targets are parsed as before.
            (
                "project:PROJ:Developers",
                project("PROJ", Some("Developers")),
            ),
            (
                "project:https://example.atlassian.net/browse/PROJ?a=1",
                project("PROJ", None),
            ),
            (
                "group:https://example",
                FilterShareSpec::Group("https://example".to_string()),
            ),
            ("authenticated", FilterShareSpec::Authenticated),
        ] {
            assert_eq!(share_spec(input).unwrap(), expected, "{input}");
        }
        assert_eq!(take_parsed_urls().len(), 4);

        for input in [
            // The role cannot be told from the rest of the URL.
            "project:https://example.atlassian.net/browse/PROJ:Dev/Ops",
            "project:https://example.atlassian.net/browse/PROJ:",
            "project:https://example.atlassian.net/browse/PROJ?a=1:b",
            "project:https://example.atlassian.net/browse/PROJ#a:b",
            "project:https://example.atlassian.net/projects/PROJ/summary:Team: Admins",
        ] {
            let message = share_spec(input).unwrap_err();
            assert!(message.contains("cannot tell"), "{input}: {message}");
        }
        let message =
            share_spec("project:https://example.atlassian.net/browse/PROJ-1").unwrap_err();
        assert!(message.contains("names no project key"), "{message}");
        let message = share_spec("project:https://example.atlassian.net").unwrap_err();
        assert!(message.contains("names no project key"), "{message}");
        let message = share_spec("nonsense").unwrap_err();
        assert!(message.starts_with("Invalid share target"), "{message}");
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
    fn project_key_lists_resolve_each_url() {
        take_parsed_urls();
        assert_eq!(project_keys("ONE,TWO").unwrap(), "ONE,TWO");
        assert_eq!(
            project_keys(
                "ONE,https://example.atlassian.net/browse/TWO, \
                 https://example.atlassian.net/projects/THREE?a=1"
            )
            .unwrap(),
            "ONE,TWO,THREE"
        );
        assert_eq!(
            project_keys(
                "https://example.atlassian.net/browse/ONE?a=1,https://example.atlassian.net/browse/TWO"
            )
            .unwrap(),
            "ONE,TWO"
        );
        // The URL of `TWO`, given twice, is kept once.
        assert_eq!(take_parsed_urls().len(), 3);
        // The comma may be the URL's own.
        for input in [
            "https://example.atlassian.net/browse/ONE?assignee=abc,unassigned",
            "https://example.atlassian.net/browse/ONE#a,10000",
        ] {
            let message = project_keys(input).unwrap_err();
            assert!(message.contains("cannot tell where"), "{input}: {message}");
        }
        let message = project_keys("ONE,https://example.atlassian.net/browse/TWO-1").unwrap_err();
        assert!(message.contains("names no project key"), "{message}");
        assert!(take_parsed_urls().is_empty());
    }

    #[test]
    fn a_urls_query_ends_a_list_or_comes_before_another_url() {
        take_parsed_urls();
        let url = |key: &str| format!("https://example.atlassian.net/browse/{key}");
        for (parser, one, two) in [
            (
                issue_keys as fn(&str) -> Result<String, String>,
                "PROJ-1",
                "PROJ-2",
            ),
            (project_keys, "ONE", "TWO"),
        ] {
            for input in [
                format!("{two},{}?a=1", url(one)),
                format!("{}?a=1,{}", url(one), url(two)),
                // Without a query or fragment the comma is the list's.
                format!("{},{two}", url(one)),
            ] {
                parser(&input).unwrap();
            }
            for input in [
                format!("{}?a=1,{two}", url(one)),
                format!("{}?a=b,10005", url(one)),
                format!("{}#a,{two}", url(one)),
                format!("{}?a=1,", url(one)),
                format!("{two},{}?a=1, {two}", url(one)),
            ] {
                let message = parser(&input).unwrap_err();
                assert!(message.contains("cannot tell where"), "{input}: {message}");
            }
        }
        take_parsed_urls();
    }

    #[test]
    fn space_key_lists_resolve_each_url() {
        take_parsed_urls();
        let space = "https://example.atlassian.net/wiki/spaces/ONE";
        assert_eq!(space_keys("ONE, TWO").unwrap(), "ONE, TWO");
        assert_eq!(space_keys(&format!("TWO, {space}")).unwrap(), "TWO,ONE");
        assert_eq!(take_parsed_urls().len(), 1);
        let message = space_keys(&format!("{space}?a=b,TWO")).unwrap_err();
        assert!(message.contains("cannot tell where"), "{message}");
        // A comma written as %2C is not read back as two keys.
        let message = space_keys(&format!("{space}%2CTWO")).unwrap_err();
        assert!(message.contains("names no space key"), "{message}");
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
    const NAMES: [&str; 24] = [
        "project",
        "shared_with",
        "filter",
        "filter_id",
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
        "homepage",
        "blog_post",
        "space",
        "space_key",
        "target",
        "id",
    ];

    /// Arguments with a name in [`NAMES`] that hold no issue, page, blog
    /// post, space, board, sprint, filter or project: command path and
    /// argument.
    const NOT_URL: [(&str, &str); 18] = [
        // A parent option's ID.
        ("jiraiya jira field option add", "parent"),
        // A new project's key.
        ("jiraiya jira project create", "key"),
        // A workflow scheme ID.
        ("jiraiya jira workflow-scheme show", "id"),
        ("jiraiya jira workflow-scheme update", "id"),
        ("jiraiya jira workflow-scheme delete", "id"),
        // A field ID.
        ("jiraiya jira screen field move", "after"),
        // A filename filter.
        ("jiraiya jira attachment download", "filter"),
        // A comment ID.
        ("jiraiya confluence comment replies", "id"),
        // A property key filter.
        ("jiraiya confluence property list", "key"),
        // A new space's key.
        ("jiraiya confluence space create", "key"),
        // Task IDs.
        ("jiraiya confluence task get", "id"),
        ("jiraiya confluence task complete", "id"),
        ("jiraiya confluence task reopen", "id"),
        // Template IDs.
        ("jiraiya confluence template read", "id"),
        ("jiraiya confluence template update", "id"),
        ("jiraiya confluence template delete", "id"),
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
        assert_eq!(
            dashboard_id("https://example.atlassian.net/jira/dashboards/10000").unwrap(),
            "10000"
        );
        let urls = take_parsed_urls();
        assert_eq!(urls.len(), 1);
        let message = dashboard_id("https://example.atlassian.net/browse/PROJ-1").unwrap_err();
        assert!(message.contains("names no dashboard ID"), "{message}");
    }
}
