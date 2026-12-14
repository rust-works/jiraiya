//! The OAuth scopes the Jira and Confluence operations jiraiya calls need.
//!
//! One table, [`scopes.tsv`](scopes.tsv), lists every operation by API, method
//! and path with the scopes Atlassian's published OpenAPI document of that API
//! gives it. Two things come from it:
//!
//! - the scopes `jiraiya login` asks for when `--scope` does not choose
//!   ([`default_scopes`]): the union over every row, less
//!   [`NOT_REQUESTED_BY_DEFAULT`], plus `offline_access`, so that a token is
//!   issued with a refresh token and every command can run; and
//! - the hint an OAuth request that Atlassian refuses with
//!   "scope does not match" is answered with ([`scope_mismatch_hint`]): the
//!   scopes that very operation needs.
//!
//! In test builds the client asks `require_listed` of every request it sends,
//! so a Cloud operation without a row fails the test that sends it.
//!
//! The classic scopes (`read:jira-work`) work for Jira platform REST v3 and
//! Confluence REST v1. Confluence v2 and Jira Software's agile API are
//! documented with granular scopes only (`read:space:confluence`,
//! `read:board-scope:jira-software`), so the table asks for those where it
//! must. The table was read from the published documents, not tried against a
//! live app (`docs/oauth.md` says what that leaves unverified).
//!
//! The scope names Atlassian publishes are listed in
//! [`scope_catalogue.tsv`](scope_catalogue.tsv), so that a name `--scope` is
//! given that Atlassian does not publish is reported, and a typo in the table
//! fails a test.

use std::collections::BTreeSet;
use std::sync::LazyLock;

/// The scope that makes the token endpoint issue a refresh token. It is not an
/// API scope, so no document lists it.
pub(crate) const OFFLINE_ACCESS: &str = "offline_access";

/// Scopes of the table that `jiraiya login` asks for only when `--scope` names
/// them. An app has to have every scope a login asks for under its
/// Permissions, so the default set is not widened under the apps users have
/// already registered.
///
/// - `manage:confluence-configuration`: global-settings administration, which
///   one read uses (the site's time zone, for a blog post's title check) and
///   the command goes on without.
/// - `read:whiteboard:confluence`, `read:database:confluence` and
///   `read:embed:confluence`: reading whiteboards, databases and Smart Links
///   (embeds), including in [`crate::atlassian::confluence_api::ConfluenceApi::find_container`]
///   and move read-back (which both cope without them), and `confluence
///   whiteboard|database|smart-link get` / `access` (rust-works/jiraiya#465,
///   rust-works/jiraiya#758, rust-works/jiraiya#769).
/// - `write:whiteboard:confluence`, `write:database:confluence` and
///   `write:embed:confluence`: creating whiteboards, databases and Smart Links
///   (rust-works/jiraiya#465), and changing access of whiteboards or databases
///   (rust-works/jiraiya#769).
/// - `delete:whiteboard:confluence`, `delete:database:confluence` and
///   `delete:embed:confluence`: moving whiteboards, databases and Smart Links
///   to the trash (rust-works/jiraiya#465).
/// - `readonly:content.attachment:confluence`: the published scope of the REST
///   download link of a Confluence attachment, which a login with the default
///   set followed on a real site without it.
/// - `read:watcher:confluence` and `read:user:confluence`: the only scopes the
///   listing of a space's watchers is documented with (`confluence watcher
///   list --space`); a page's listing, with `--include-space`, needs neither
///   (rust-works/jiraiya#768).
/// - `write:space:confluence` and `write:confluence-space`: creating, updating
///   and deleting Confluence spaces (rust-works/jiraiya#464) and writing or
///   deleting Confluence space properties (rust-works/jiraiya#466).
/// - `write:servicedesk-request`: the Jira Service Management scope of an
///   internal comment. An app must have that API added to it as well
///   (rust-works/jiraiya#757).
const NOT_REQUESTED_BY_DEFAULT: [&str; 16] = [
    "delete:database:confluence",
    "delete:embed:confluence",
    "delete:whiteboard:confluence",
    "manage:confluence-configuration",
    "read:database:confluence",
    "read:embed:confluence",
    "read:user:confluence",
    "read:watcher:confluence",
    "read:whiteboard:confluence",
    "readonly:content.attachment:confluence",
    "write:confluence-space",
    "write:database:confluence",
    "write:embed:confluence",
    "write:servicedesk-request",
    "write:space:confluence",
    "write:whiteboard:confluence",
];

/// How a refusal of the unpublished development-information endpoints begins.
const DEV_STATUS_PREFIX: &str = "/rest/dev-status/";

/// The operations table, as shipped.
const TABLE: &str = include_str!("scopes.tsv");

/// The scope names Atlassian publishes, as shipped.
const CATALOGUE: &str = include_str!("scope_catalogue.tsv");

/// One operation of the table.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Operation {
    /// The API whose document lists the operation (`jira-platform`,
    /// `jira-software`, `jira-service-management`, `jira-forms`,
    /// `confluence-v1` or `confluence-v2`).
    pub(crate) api: String,
    /// The HTTP method, upper case.
    pub(crate) method: String,
    /// The path as jiraiya calls it; `{name}` stands for one segment.
    pub(crate) path: String,
    /// The scopes the operation needs, all of them.
    pub(crate) scopes: Vec<String>,
    /// Where the scopes come from: `spec`, or why they are an assumption.
    pub(crate) basis: String,
}

impl Operation {
    /// How many segments of the path are literal, to prefer `/issue/bulkfetch`
    /// over `/issue/{id}`.
    fn literal_segments(&self) -> usize {
        self.path
            .split('/')
            .filter(|s| !(s.starts_with('{') && s.ends_with('}')))
            .count()
    }

    /// Whether this operation is `method path` (the path without a query).
    fn matches(&self, method: &str, path: &str) -> bool {
        if !self.method.eq_ignore_ascii_case(method) {
            return false;
        }
        let mut wanted = path.trim_end_matches('/').split('/');
        let mut have = self.path.split('/');
        loop {
            match (have.next(), wanted.next()) {
                (None, None) => return true,
                (Some(h), Some(w)) => {
                    let any = h.starts_with('{') && h.ends_with('}') && !w.is_empty();
                    if !any && h != w {
                        return false;
                    }
                }
                _ => return false,
            }
        }
    }
}

/// Parses a table: tab-separated `api, method, path, scopes, basis` lines,
/// `#` comments and blank lines skipped. The error names the first bad line.
pub(crate) fn parse_table(text: &str) -> Result<Vec<Operation>, String> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| !line.trim().is_empty() && !line.starts_with('#'))
        .map(|(at, line)| {
            let columns: Vec<&str> = line.split('\t').collect();
            let [api, method, path, scopes, basis] = columns.as_slice() else {
                return Err(format!(
                    "line {}: expected 5 tab-separated columns, found {}",
                    at + 1,
                    columns.len()
                ));
            };
            let scopes: Vec<String> = scopes.split_whitespace().map(str::to_string).collect();
            if scopes.is_empty() || !path.starts_with('/') || basis.is_empty() {
                return Err(format!(
                    "line {}: a scope, a path or a basis is missing",
                    at + 1
                ));
            }
            Ok(Operation {
                api: (*api).to_string(),
                method: method.to_ascii_uppercase(),
                path: (*path).to_string(),
                scopes,
                basis: (*basis).to_string(),
            })
        })
        .collect()
}

/// The operations table. A table that does not parse is empty here; a test
/// fails the build before one can ship.
static OPERATIONS: LazyLock<Vec<Operation>> =
    LazyLock::new(|| parse_table(TABLE).unwrap_or_default());

/// The scope names Atlassian publishes: the second column of the catalogue.
static PUBLISHED: LazyLock<BTreeSet<&'static str>> = LazyLock::new(|| {
    CATALOGUE
        .lines()
        .filter(|line| !line.trim().is_empty() && !line.starts_with('#'))
        .filter_map(|line| line.split('\t').nth(1))
        .collect()
});

/// Every operation of the table.
pub(crate) fn operations() -> &'static [Operation] {
    &OPERATIONS
}

/// The scopes `jiraiya login` asks for when `--scope` does not choose: every
/// scope of the table once, in name order, but for
/// [`NOT_REQUESTED_BY_DEFAULT`], then [`OFFLINE_ACCESS`].
pub(crate) fn default_scopes() -> Vec<String> {
    let all: BTreeSet<&str> = operations()
        .iter()
        .flat_map(|op| op.scopes.iter().map(String::as_str))
        .filter(|scope| !NOT_REQUESTED_BY_DEFAULT.contains(scope))
        .collect();
    all.into_iter()
        .map(str::to_string)
        .chain([OFFLINE_ACCESS.to_string()])
        .collect()
}

/// How the paths of the Cloud REST APIs jiraiya calls begin: a request under
/// one is an operation the table has to list. Server and Data Center's own
/// paths (`/rest/api/2/`, `/rest/api/content/`) and the site's
/// `/wiki/download/` links, which take no OAuth token, are not among them.
#[cfg(test)]
const LISTED_PREFIXES: [&str; 7] = [
    "/forms/",
    "/rest/api/3/",
    "/rest/agile/",
    "/rest/software/",
    "/rest/dev-status/",
    "/wiki/api/v2/",
    "/wiki/rest/api/",
];

/// The operations jiraiya calls that have no row on purpose: no published scope
/// covers them, so there is none to give.
#[cfg(test)]
pub(crate) const WITHOUT_ROW: [(&str, &str); 1] = [
    // An unpublished endpoint, and Atlassian publishes no scope for slides.
    ("GET", "/wiki/api/v2/slides/"),
];

/// Fails the test that sends `method url` when that is a Cloud operation
/// without a row. The client's one send path asks this in every test build, so
/// a new call fails the first test that exercises it until it is listed.
///
/// Only operations some test sends are seen, and a new literal path can be
/// taken for a row's `{placeholder}`.
#[cfg(test)]
#[allow(clippy::panic)]
pub(crate) fn require_listed(method: &str, url: &str) {
    let Ok(url) = reqwest::Url::parse(url) else {
        return;
    };
    // An API token reaches Jira Forms at another path than an OAuth login,
    // whose path the table has.
    let forms = url
        .path()
        .strip_prefix("/jira/forms/cloud/")
        .and_then(|rest| rest.split_once('/'))
        .map(|(_cloud, rest)| format!("/forms/{rest}"));
    let path = forms.as_deref().unwrap_or_else(|| url.path());
    if !LISTED_PREFIXES
        .iter()
        .any(|prefix| path.starts_with(prefix))
    {
        return;
    }
    let exempt = WITHOUT_ROW.iter().any(|(exempt, under)| {
        *exempt == method
            && path
                .strip_prefix(under)
                .is_some_and(|id| !id.is_empty() && !id.contains('/'))
    });
    assert!(
        exempt || find_operation(method, path).is_some(),
        "{method} {path} has no row in src/atlassian/oauth/scopes.tsv: add one with the scopes \
         Atlassian's OpenAPI description gives the operation"
    );
}

/// Whether Atlassian publishes `scope` (or it is [`OFFLINE_ACCESS`]).
pub(crate) fn is_published(scope: &str) -> bool {
    scope == OFFLINE_ACCESS || PUBLISHED.contains(scope)
}

/// The operation `method path` is, the most specific one when several match.
/// `path` is the path of the request without its query, with or without the
/// gateway's `/ex/<product>/<cloud ID>` in front.
pub(crate) fn find_operation(method: &str, path: &str) -> Option<&'static Operation> {
    let path = strip_gateway(path);
    operations()
        .iter()
        .filter(|op| op.matches(method, path))
        .max_by_key(|op| op.literal_segments())
}

/// `path` without a leading `/ex/<product>/<cloud ID>`.
fn strip_gateway(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("/ex/") else {
        return path;
    };
    let mut parts = rest.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some(_product), Some(_cloud), Some(tail)) => &path[path.len() - tail.len() - 1..],
        _ => path,
    }
}

/// The scopes the table gives `method path`, none when it has no row.
pub(crate) fn scopes_of(method: &str, path: &str) -> &'static [String] {
    find_operation(method, path).map_or(&[], |op| op.scopes.as_slice())
}

/// The scopes in `wanted` that `granted` lacks.
pub(crate) fn missing<'a>(wanted: &'a [String], granted: &[String]) -> Vec<&'a str> {
    wanted
        .iter()
        .filter(|scope| !granted.contains(scope))
        .map(String::as_str)
        .collect()
}

/// Whether a 401 body says the token's scopes do not cover the operation.
pub(crate) fn is_scope_mismatch(body: &str) -> bool {
    body.to_ascii_lowercase().contains("scope does not match")
}

/// The explanation of an operation Atlassian refused because the token's
/// scopes do not cover it: which scopes it needs, which the token has, and
/// that the app needs them in the developer console as well as a new login.
///
/// A token that has every scope the table lists is not told to add one, and the
/// development-information endpoints, which Atlassian does not publish, are
/// said not to work with an OAuth login.
pub(crate) fn scope_mismatch_hint(method: &str, path: &str, granted: &[String]) -> String {
    let path = strip_gateway(path);
    if path.starts_with(DEV_STATUS_PREFIX) {
        return format!(
            "Atlassian refused {method} {path} with HTTP 401 (scope does not match). `jira dev` \
             (the `jira_dev` tool) is not supported with an OAuth login: it reads development \
             information through endpoints Atlassian does not publish, and no scope is known to \
             open them to an OAuth token. Use an API token for it (`jiraiya auth login`, in a \
             profile of its own to keep this login)"
        );
    }
    let granted_text = if granted.is_empty() {
        "none recorded".to_string()
    } else {
        granted.join(" ")
    };
    let Some(op) = find_operation(method, path) else {
        return format!(
            "Atlassian refused {method} {path} with HTTP 401: the token's scopes do not match. \
             jiraiya does not know which scope that operation needs; the token has \
             {granted_text}. Find the operation in Atlassian's REST documentation, add its \
             scope to the app under Permissions in the Atlassian developer console, then run \
             `jiraiya login` again, so that the new token carries it"
        );
    };
    let needed = op.scopes.join(" and ");
    if missing(&op.scopes, granted).is_empty() {
        return format!(
            "Atlassian refused {method} {} with HTTP 401: the token's scopes do not match. That \
             operation is listed as needing {needed}, which the token has, so adding scopes is \
             unlikely to help: it may need a scope jiraiya does not know of, or not accept an \
             OAuth token. Check Atlassian's REST documentation for it, or use an API token \
             (`jiraiya auth login`)",
            op.path
        );
    }
    let by_name: Vec<&str> = op
        .scopes
        .iter()
        .map(String::as_str)
        .filter(|scope| {
            NOT_REQUESTED_BY_DEFAULT.contains(scope) && !granted.iter().any(|g| g == scope)
        })
        .collect();
    let by_name = if by_name.is_empty() {
        String::new()
    } else {
        format!(
            ". `jiraiya login` asks for {} only when `--scope` names it, with every other scope \
             wanted",
            by_name.join(" and ")
        )
    };
    format!(
        "Atlassian refused {method} {} with HTTP 401: the token's scopes do not match. \
         That operation needs {needed}; the token has {granted_text}. Add the missing scopes to \
         the app under Permissions in the Atlassian developer console, then run \
         `jiraiya login` again, so that the new token carries them (a token keeps the \
         scopes it was issued with){by_name}",
        op.path
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    /// Names that look like scopes and are not: Atlassian has no such scope.
    const NOT_SCOPES: [&str; 3] = [
        "manage:jira-software",
        "read:confluence-content",
        "read:confluence-space",
    ];

    #[test]
    fn the_shipped_table_parses_and_is_not_empty() {
        let table = parse_table(TABLE).unwrap();
        assert!(table.len() > 150, "{} rows", table.len());
        assert_eq!(table.len(), operations().len());
    }

    #[test]
    fn every_scope_of_the_table_is_one_atlassian_publishes() {
        for op in operations() {
            for scope in &op.scopes {
                assert!(
                    is_published(scope),
                    "{} {} names {scope}, which no published document names",
                    op.method,
                    op.path
                );
            }
        }
    }

    #[test]
    fn every_default_scope_is_published_and_the_list_is_sorted_and_unique() {
        let defaults = default_scopes();
        assert_eq!(defaults.last().map(String::as_str), Some(OFFLINE_ACCESS));
        let (names, _) = defaults.split_at(defaults.len() - 1);
        let mut sorted = names.to_vec();
        sorted.sort();
        sorted.dedup();
        assert_eq!(names, sorted);
        for scope in &defaults {
            assert!(is_published(scope), "{scope}");
        }
    }

    #[test]
    fn no_invented_scope_name_is_shipped() {
        for shipped in [TABLE, CATALOGUE] {
            for bad in NOT_SCOPES {
                // A scope may begin with another's name (`read:confluence-content.all`).
                let found = shipped
                    .split(|c: char| c.is_whitespace())
                    .any(|word| word == bad);
                assert!(!found, "{bad} is not a scope");
            }
        }
        assert!(NOT_SCOPES.iter().all(|bad| !is_published(bad)));
    }

    #[test]
    fn the_default_scopes_include_what_each_api_needs() {
        let defaults = default_scopes();
        for scope in [
            // Jira platform and Confluence v1: classic.
            "read:jira-work",
            "write:jira-work",
            "read:jira-user",
            "manage:jira-project",
            "search:confluence",
            "read:confluence-content.all",
            "write:confluence-content",
            // Jira Software agile and Confluence v2: granular only.
            "read:board-scope:jira-software",
            "read:project:jira",
            "read:sprint:jira-software",
            "read:space:confluence",
            "read:page:confluence",
            "write:page:confluence",
            "offline_access",
        ] {
            assert!(defaults.iter().any(|d| d == scope), "{scope} is missing");
        }
    }

    #[test]
    fn rows_are_well_formed_and_unique() {
        let mut seen = BTreeSet::new();
        for op in operations() {
            assert!(
                ["GET", "POST", "PUT", "DELETE"].contains(&op.method.as_str()),
                "{op:?}"
            );
            assert!(
                [
                    "jira-platform",
                    "jira-software",
                    "jira-service-management",
                    "jira-forms",
                    "confluence-v1",
                    "confluence-v2"
                ]
                .contains(&op.api.as_str()),
                "{op:?}"
            );
            assert!(
                op.basis == "spec" || op.basis.starts_with("assumed:"),
                "{op:?}"
            );
            assert!(
                seen.insert((op.method.clone(), op.path.clone())),
                "{} {} is listed twice",
                op.method,
                op.path
            );
        }
        assert!(operations().iter().any(|op| op.basis != "spec"));
    }

    #[test]
    fn a_malformed_table_is_reported_with_its_line() {
        assert!(parse_table("a\tGET\t/x\tread:y\n")
            .unwrap_err()
            .contains("line 1"));
        assert!(parse_table("# c\n\na\tGET\t/x\t\tspec\n")
            .unwrap_err()
            .contains("line 3"));
        assert!(parse_table("a\tGET\tx\ts\tspec\n").is_err());
        assert_eq!(parse_table("# only comments\n\n").unwrap(), Vec::new());
    }

    #[test]
    fn an_operation_is_found_by_method_and_path() {
        for (method, path, expected) in [
            ("GET", "/rest/api/3/issue/PROJ-1", "read:jira-work"),
            ("get", "/rest/api/3/issue/PROJ-1/", "read:jira-work"),
            ("PUT", "/rest/api/3/issue/PROJ-1", "write:jira-work"),
            ("POST", "/rest/api/3/issue/bulkfetch", "read:jira-work"),
            (
                "GET",
                "/rest/agile/1.0/board",
                "read:board-scope:jira-software",
            ),
            ("GET", "/wiki/api/v2/spaces", "read:space:confluence"),
            ("GET", "/wiki/rest/api/search", "search:confluence"),
            (
                "GET",
                "/ex/confluence/0000/wiki/api/v2/pages/123",
                "read:page:confluence",
            ),
            ("GET", "/ex/jira/0000/rest/api/3/myself", "read:jira-user"),
        ] {
            let op = find_operation(method, path).unwrap_or_else(|| panic!("{method} {path}"));
            assert!(
                op.scopes.iter().any(|s| s == expected),
                "{method} {path}: {op:?}"
            );
        }
    }

    #[test]
    fn the_most_specific_row_wins_and_unknown_operations_are_not_found() {
        // `/issue/createmeta/{project}/issuetypes` is not `/issue/{key}/...`.
        let op = find_operation("GET", "/rest/api/3/issue/createmeta/P/issuetypes").unwrap();
        assert_eq!(
            op.path,
            "/rest/api/3/issue/createmeta/{projectIdOrKey}/issuetypes"
        );
        assert!(find_operation("GET", "/rest/api/3/nothing/here").is_none());
        assert!(find_operation("PATCH", "/rest/api/3/issue/PROJ-1").is_none());
        assert!(find_operation("GET", "/rest/api/3/issue//comment").is_none());
        // Too short and too long.
        assert!(find_operation("GET", "/rest/api/3").is_none());
        assert!(find_operation("GET", "/rest/api/3/issue/PROJ-1/comment/1/extra").is_none());
    }

    #[test]
    fn a_gateway_prefix_is_stripped_only_when_whole() {
        assert_eq!(strip_gateway("/ex/jira/abc/rest/api/3/x"), "/rest/api/3/x");
        assert_eq!(strip_gateway("/ex/jira/abc"), "/ex/jira/abc");
        assert_eq!(strip_gateway("/ex/jira"), "/ex/jira");
        assert_eq!(strip_gateway("/rest/api/3/x"), "/rest/api/3/x");
    }

    #[test]
    fn missing_lists_what_the_grant_lacks() {
        let wanted = vec!["a".to_string(), "b".to_string(), "c".to_string()];
        assert_eq!(missing(&wanted, &["b".to_string()]), ["a", "c"]);
        assert!(missing(&wanted, &wanted).is_empty());
        assert!(missing(&[], &wanted).is_empty());
    }

    #[test]
    fn a_scope_mismatch_is_recognised_in_a_401_body() {
        assert!(is_scope_mismatch(
            r#"{"code":401,"message":"Unauthorized; scope does not match"}"#
        ));
        assert!(is_scope_mismatch("SCOPE DOES NOT MATCH"));
        assert!(!is_scope_mismatch(r#"{"message":"Unauthorized"}"#));
        assert!(!is_scope_mismatch(""));
    }

    #[test]
    fn the_hint_names_the_scopes_the_operation_needs_and_the_two_steps() {
        let hint = scope_mismatch_hint(
            "GET",
            "/ex/jira/0000/rest/agile/1.0/board",
            &["read:jira-work".to_string()],
        );
        for part in [
            "GET /rest/agile/1.0/board",
            "read:board-scope:jira-software and read:project:jira",
            "the token has read:jira-work",
            "developer console",
            "`jiraiya login` again",
        ] {
            assert!(hint.contains(part), "{part}: {hint}");
        }
        let unknown = scope_mismatch_hint("GET", "/rest/api/3/nothing", &[]);
        assert!(unknown.contains("does not know which scope"), "{unknown}");
        assert!(unknown.contains("none recorded"), "{unknown}");
        assert!(unknown.contains("GET /rest/api/3/nothing"), "{unknown}");
    }

    /// The scope of a global-settings administrator: not asked for unless
    /// named, but still a scope of the table, so a refusal can name it.
    #[test]
    fn the_confluence_admin_scope_is_not_asked_for_by_default() {
        const ADMIN: &str = "manage:confluence-configuration";
        assert!(!default_scopes().iter().any(|scope| scope == ADMIN));
        assert!(is_published(ADMIN));
        let op = find_operation("GET", "/wiki/rest/api/settings/systemInfo").unwrap();
        assert_eq!(op.scopes, [ADMIN]);
        let hint = scope_mismatch_hint(
            "GET",
            "/wiki/rest/api/settings/systemInfo",
            &["read:jira-work".to_string()],
        );
        assert!(hint.contains(ADMIN), "{hint}");
        assert!(hint.contains("only when `--scope` names it"), "{hint}");
        // An operation of the default set says nothing of `--scope`.
        let hint = scope_mismatch_hint("GET", "/rest/api/3/myself", &[]);
        assert!(!hint.contains("--scope"), "{hint}");
    }

    /// The Service Management scope needs an API most apps are registered
    /// without, so only `--scope` asks for it; a refusal says so
    /// (rust-works/jiraiya#757).
    #[test]
    fn the_service_management_scope_is_not_asked_for_by_default() {
        const SCOPE: &str = "write:servicedesk-request";
        const PATH: &str = "/rest/servicedeskapi/request/SD-1/comment";
        assert!(!default_scopes().iter().any(|scope| scope == SCOPE));
        assert!(default_scopes()
            .iter()
            .all(|scope| !scope.contains("servicedesk")));
        assert!(is_published(SCOPE));
        // Its sibling, which `--scope` may name with no operation of the table
        // using it (rust-works/jiraiya#779).
        assert!(is_published("read:servicedesk-request"));
        let op = find_operation("POST", PATH).unwrap();
        assert_eq!(op.scopes, [SCOPE]);
        let hint = scope_mismatch_hint(
            "POST",
            &format!("/ex/jira/0000{PATH}"),
            &["write:jira-work".to_string()],
        );
        assert!(hint.contains(SCOPE), "{hint}");
        assert!(hint.contains("only when `--scope` names it"), "{hint}");
        let page = include_str!("../../../docs/oauth.md");
        assert!(page.contains(&format!("`{SCOPE}`")));
    }

    #[test]
    fn a_token_that_has_every_listed_scope_is_not_told_to_add_one() {
        let granted = vec![
            "read:jira-work".to_string(),
            "read:board-scope:jira-software".to_string(),
            "read:project:jira".to_string(),
        ];
        let hint = scope_mismatch_hint("GET", "/rest/agile/1.0/board", &granted);
        for part in [
            "GET /rest/agile/1.0/board",
            "read:board-scope:jira-software and read:project:jira",
            "which the token has",
            "API token",
        ] {
            assert!(hint.contains(part), "{part}: {hint}");
        }
        for part in ["Add the missing scopes", "`jiraiya login` again"] {
            assert!(!hint.contains(part), "{part}: {hint}");
        }
    }

    #[test]
    fn development_information_is_said_to_be_unsupported_with_oauth() {
        let granted = vec!["read:jira-work".to_string()];
        for path in [
            "/ex/jira/0000/rest/dev-status/1.0/issue/summary",
            "/rest/dev-status/1.0/issue/detail",
        ] {
            let hint = scope_mismatch_hint("GET", path, &granted);
            for part in [
                "`jira dev`",
                "not supported with an OAuth login",
                "does not publish",
                "API token",
                "`jiraiya auth login`",
            ] {
                assert!(hint.contains(part), "{part}: {hint}");
            }
            for part in ["Add the missing scopes", "read:jira-work"] {
                assert!(!hint.contains(part), "{part}: {hint}");
            }
        }
    }

    /// Users register their own app with the permissions `docs/oauth.md`
    /// lists, and an app has to have every scope a login asks for: whiteboards,
    /// databases and Smart Links are read only by a login that names theirs.
    #[test]
    fn the_container_scopes_are_listed_and_not_asked_for_by_default() {
        for (collection, one) in [
            ("whiteboards", "whiteboard"),
            ("databases", "database"),
            ("embeds", "embed"),
        ] {
            let scope = format!("read:{one}:confluence");
            let path = format!("/wiki/api/v2/{collection}/1");
            assert_eq!(scopes_of("GET", &path), [scope.as_str()]);
            assert!(is_published(&scope), "{scope}");
            assert!(!default_scopes().contains(&scope), "{scope}");
            let hint = scope_mismatch_hint("GET", &path, &[]);
            for part in [&scope, "only when `--scope` names it"] {
                assert!(hint.contains(part), "{part}: {hint}");
            }
            for (method, op_path, verb) in [
                ("POST", format!("/wiki/api/v2/{collection}"), "write"),
                ("DELETE", format!("/wiki/api/v2/{collection}/1"), "delete"),
            ] {
                let op_scope = format!("{verb}:{one}:confluence");
                assert_eq!(scopes_of(method, &op_path), [op_scope.as_str()]);
                assert!(is_published(&op_scope), "{op_scope}");
                assert!(!default_scopes().contains(&op_scope), "{op_scope}");
                let op_hint = scope_mismatch_hint(method, &op_path, &[]);
                for part in [&op_scope, "only when `--scope` names it"] {
                    assert!(op_hint.contains(part), "{part}: {op_hint}");
                }
            }
        }
        assert!(scopes_of("GET", "/wiki/api/v2/slides/1").is_empty());
    }

    /// rust-works/jiraiya#768: listing a space's watchers by key has granular
    /// scopes only, which a default login does not ask for; a page's listing
    /// needs none beyond the default set.
    #[test]
    fn the_space_watcher_scopes_are_not_asked_for_by_default() {
        let space = "/wiki/rest/api/space/ENG/watch";
        assert_eq!(
            scopes_of("GET", space),
            ["read:watcher:confluence", "read:user:confluence"]
        );
        let hint = scope_mismatch_hint("GET", space, &[]);
        assert!(hint.contains("only when `--scope` names it"), "{hint}");
        for listing in ["child-created", "created"] {
            let path = format!("/wiki/rest/api/content/1/notification/{listing}");
            let needed = scopes_of("GET", &path);
            assert!(!needed.is_empty(), "{path}");
            assert!(missing(needed, &default_scopes()).is_empty(), "{path}");
        }
    }

    /// The published scope of an attachment's download link, which the default
    /// login was not refused without.
    #[test]
    fn the_attachment_download_scope_is_listed_and_not_asked_for_by_default() {
        const SCOPE: &str = "readonly:content.attachment:confluence";
        let path = "/wiki/rest/api/content/1/child/attachment/att2/download";
        assert_eq!(scopes_of("GET", path), [SCOPE]);
        assert!(!default_scopes().iter().any(|scope| scope == SCOPE));
        let hint = scope_mismatch_hint("GET", path, &[]);
        assert!(hint.contains("only when `--scope` names it"), "{hint}");
    }

    #[test]
    #[should_panic(expected = "has no row in src/atlassian/oauth/scopes.tsv")]
    fn a_cloud_operation_without_a_row_is_refused_in_tests() {
        require_listed("PATCH", "https://x.example/rest/api/3/issue/PROJ-1");
    }

    #[test]
    fn listed_exempt_and_other_paths_pass_the_guard() {
        for url in [
            "https://x.example/rest/api/3/issue/PROJ-1?fields=summary",
            "https://x.example/wiki/api/v2/slides/1",
            // Server and Data Center's paths, a download link and no URL.
            "https://x.example/rest/api/2/anything",
            "https://x.example/rest/api/content/1",
            "https://x.example/wiki/download/attachments/1/a.png",
            "not a URL",
        ] {
            require_listed("GET", url);
        }
    }

    #[test]
    fn the_exemption_covers_one_slide_and_nothing_under_or_beside_it() {
        for (method, path) in [
            ("DELETE", "/wiki/api/v2/slides/1"),
            ("GET", "/wiki/api/v2/slides/"),
            ("GET", "/wiki/api/v2/slides/1/versions"),
        ] {
            let url = format!("https://x.example{path}");
            assert!(
                std::panic::catch_unwind(|| require_listed(method, &url)).is_err(),
                "{method} {path}"
            );
        }
    }

    /// The client's one send path asks the guard.
    #[tokio::test]
    #[should_panic(expected = "GET /rest/api/3/unlisted has no row")]
    async fn a_client_request_without_a_row_fails_the_test() {
        let client = crate::atlassian::client::AtlassianClient::new(
            "http://127.0.0.1:9",
            "user@example.com",
            "token",
        )
        .unwrap();
        let _ = client
            .get_json(&format!("{}/rest/api/3/unlisted", client.instance_url()))
            .await;
    }

    /// `docs/oauth.md` lists the scopes by product and states how many there
    /// are: when the table changes, the page has to be read again.
    #[test]
    fn the_scope_page_lists_every_default_scope_and_counts_them() {
        let page = include_str!("../../../docs/oauth.md");
        let defaults = default_scopes();
        for scope in &defaults {
            if scope != OFFLINE_ACCESS {
                assert!(
                    page.contains(&format!("`{scope}`")),
                    "docs/oauth.md lacks {scope}"
                );
            }
        }
        assert!(
            page.contains(&format!("{} in all", defaults.len())),
            "docs/oauth.md should say {} in all",
            defaults.len()
        );
        // Not asked for by default, and still explained.
        for scope in NOT_REQUESTED_BY_DEFAULT {
            assert!(page.contains(&format!("`{scope}`")), "{scope}");
        }
        for scope in NOT_SCOPES {
            // Named only to say they are not used.
            assert!(page.matches(&format!("`{scope}`")).count() <= 1, "{scope}");
        }
    }

    /// The bulk watch and unwatch operations are both in the table
    /// (`jira_bulk.rs` calls both).
    #[test]
    fn bulk_watch_and_unwatch_need_the_work_scope() {
        for verb in ["watch", "unwatch"] {
            let op = find_operation("POST", &format!("/rest/api/3/bulk/issues/{verb}")).unwrap();
            assert_eq!(op.scopes, ["write:jira-work"], "{verb}");
        }
    }

    /// rust-works/jiraiya#464: creating, updating and deleting Confluence
    /// spaces use scopes left out of the default login so existing apps do not
    /// need new permissions.
    #[test]
    fn space_write_scopes_are_listed_and_not_asked_for_by_default() {
        for (method, path, scope) in [
            ("POST", "/wiki/api/v2/spaces", "write:space:confluence"),
            ("PUT", "/wiki/rest/api/space/ENG", "write:confluence-space"),
            (
                "DELETE",
                "/wiki/rest/api/space/ENG",
                "write:confluence-space",
            ),
        ] {
            assert_eq!(scopes_of(method, path), [scope]);
            assert!(!default_scopes().iter().any(|s| s == scope), "{scope}");
            let hint = scope_mismatch_hint(method, path, &[]);
            assert!(hint.contains(scope), "{hint}");
            assert!(hint.contains("only when `--scope` names it"), "{hint}");
        }
    }

    /// rust-works/jiraiya#459: Jira permission checks and Confluence permitted
    /// operations reuse existing scopes; whiteboard, database and embed
    /// operations remain opt-in.
    #[test]
    fn permission_check_endpoints_are_listed_with_expected_scopes() {
        assert_eq!(
            scopes_of("GET", "/rest/api/3/mypermissions"),
            ["read:jira-work"]
        );
        for (collection, scope, in_default) in [
            ("pages", "read:page:confluence", true),
            ("blogposts", "read:page:confluence", true),
            ("folders", "read:folder:confluence", true),
            ("spaces", "read:space:confluence", true),
            ("whiteboards", "read:whiteboard:confluence", false),
            ("databases", "read:database:confluence", false),
            ("embeds", "read:embed:confluence", false),
        ] {
            let path = format!("/wiki/api/v2/{collection}/123/operations");
            assert_eq!(scopes_of("GET", &path), [scope], "{path}");
            assert_eq!(
                default_scopes().iter().any(|s| s == scope),
                in_default,
                "{scope}"
            );
        }
    }

    /// rust-works/jiraiya#473: Jira workflow and screen read endpoints use
    /// existing classic scopes (`manage:jira-configuration` and
    /// `manage:jira-project`) without widening the default login set.
    #[test]
    fn workflow_and_screen_endpoints_are_listed_with_expected_scopes() {
        for (method, path, scope) in [
            (
                "GET",
                "/rest/api/3/workflows/search",
                "manage:jira-configuration",
            ),
            ("POST", "/rest/api/3/workflows", "manage:jira-configuration"),
            (
                "GET",
                "/rest/api/3/workflows/capabilities",
                "manage:jira-configuration",
            ),
            // rust-works/jiraiya#956: the workflow writes and what they read.
            (
                "POST",
                "/rest/api/3/workflows/copy",
                "manage:jira-configuration",
            ),
            (
                "POST",
                "/rest/api/3/workflows/create",
                "manage:jira-configuration",
            ),
            (
                "POST",
                "/rest/api/3/workflows/create/validation",
                "manage:jira-configuration",
            ),
            (
                "POST",
                "/rest/api/3/workflows/update",
                "manage:jira-configuration",
            ),
            (
                "POST",
                "/rest/api/3/workflows/update/validation",
                "manage:jira-configuration",
            ),
            (
                "DELETE",
                "/rest/api/3/workflow/3f2a0000-0000-0000-0000-000000000000",
                "manage:jira-configuration",
            ),
            (
                "GET",
                "/rest/api/3/workflow/10001/projectUsages",
                "manage:jira-configuration",
            ),
            (
                "GET",
                "/rest/api/3/workflow/10001/workflowSchemes",
                "manage:jira-configuration",
            ),
            (
                "GET",
                "/rest/api/3/workflowscheme/10001",
                "manage:jira-configuration",
            ),
            ("GET", "/rest/api/3/statuses", "manage:jira-configuration"),
            ("GET", "/rest/api/3/screens", "manage:jira-project"),
            (
                "GET",
                "/rest/api/3/screens/10001/tabs",
                "manage:jira-project",
            ),
            (
                "GET",
                "/rest/api/3/screens/10001/tabs/10002/fields",
                "manage:jira-project",
            ),
        ] {
            assert_eq!(scopes_of(method, path), [scope], "{method} {path}");
            assert!(is_published(scope), "{scope}");
            assert!(
                default_scopes().iter().any(|s| s == scope),
                "{scope} should already be in default_scopes"
            );
        }
    }

    /// rust-works/jiraiya#467: listing a version's related work uses
    /// `read:jira-work`, already in the default login set.
    #[test]
    fn version_related_work_uses_default_read_scope() {
        let scopes = scopes_of("GET", "/rest/api/3/version/10000/relatedwork");
        assert_eq!(scopes, ["read:jira-work"]);
        assert!(default_scopes().iter().any(|s| s == "read:jira-work"));
    }
}
