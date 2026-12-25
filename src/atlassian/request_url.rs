//! Encoding of caller-supplied values placed in request URLs.
//!
//! Every value that a caller can influence goes through one of these two
//! functions before it is spliced into a URL: [`path_segment`] for a value
//! that fills one path segment, [`query_value`] for the value of one query
//! parameter. Neither result can add a path segment, start a query string or
//! fragment, or add a second parameter.

use std::fmt::Write as _;

use anyhow::{bail, Result};

/// Encodes `value` to fill exactly one path segment.
///
/// `what` names the value in the error message (for example `"page ID"`).
///
/// # Errors
///
/// Rejects a value that no ID, key or name can be, and that percent-encoding
/// cannot make safe: an empty value, `.` or `..` (URL normalisation removes
/// those segments, percent-encoded or not), and a value containing `/`, `\` or
/// a control character.
pub(crate) fn path_segment(what: &str, value: &str) -> Result<String> {
    if value.is_empty() {
        bail!("Invalid {what}: it must not be empty");
    }
    if value == "." || value == ".." {
        bail!("Invalid {what} {value:?}: it must not be \".\" or \"..\"");
    }
    if value
        .chars()
        .any(|c| matches!(c, '/' | '\\') || c.is_control())
    {
        bail!("Invalid {what} {value:?}: it must not contain \"/\", \"\\\" or control characters");
    }
    Ok(percent_encode(value))
}

/// Encodes `value` as the value of one query parameter.
pub(crate) fn query_value(value: &str) -> String {
    percent_encode(value)
}

/// Encodes a comma-separated list as the value of one query parameter,
/// keeping the commas between `items` literal.
pub(crate) fn query_list<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items
        .into_iter()
        .map(query_value)
        .collect::<Vec<_>>()
        .join(",")
}

/// The items of a list typed by a person, ready for [`query_list`]: each
/// trimmed, and the empty ones dropped. Split a comma-separated value first
/// (`list_items(value.split(','))`), so `"scrum, kanban,"` gives
/// `["scrum", "kanban"]`. An empty result means the list names nothing, and
/// the caller should then send no parameter at all.
pub(crate) fn list_items<'a>(items: impl IntoIterator<Item = &'a str>) -> Vec<&'a str> {
    items
        .into_iter()
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .collect()
}

/// Resolves a Confluence `_links.next` value to the URL of the next page.
///
/// The v1 API reports it relative to the `/wiki` context
/// (`/rest/api/…`), the v2 API with the context included (`/wiki/api/v2/…`).
/// The result is always on `instance_url`: an absolute link keeps only its path
/// and query, so credentials are never sent to another host.
pub(crate) fn confluence_next_url(instance_url: &str, next: &str) -> String {
    rest_next_url(
        &format!("{}/wiki", instance_url.trim_end_matches('/')),
        next,
    )
}

/// Resolves a v1 `_links.next` value against `root`, the URL its paths are
/// relative to: `{instance}/wiki` on Confluence Cloud, the instance URL itself
/// (which holds any context path) on Server and Data Center.
///
/// A link that already starts with the context path of `root` keeps it, and
/// any other link is appended to `root`. An absolute link keeps only its path
/// and query, so the result is always on the host of `root`.
pub(crate) fn rest_next_url(root: &str, next: &str) -> String {
    let path = match url_path(next) {
        Some(path) => path,
        None => next,
    };
    let path = path.strip_prefix('/').unwrap_or(path);
    let path = without_gateway_prefix(path);
    let root = root.trim_end_matches('/');
    let (origin, context) = match url_path(root) {
        Some(context) => (&root[..root.len() - context.len()], context),
        None => (root, ""),
    };
    let context = context.strip_prefix('/').unwrap_or(context);
    let has_context = !context.is_empty()
        && path
            .strip_prefix(context)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
    if has_context {
        format!("{origin}/{path}")
    } else {
        format!("{root}/{path}")
    }
}

/// `path` (without its leading slash) with the API gateway's
/// `ex/<product>/<cloud ID>/` prefix removed, when it has one. A link that
/// comes back through the gateway (`/ex/confluence/{id}/wiki/api/v2/...`) is
/// for the same site as the request that returned it, and the client maps the
/// site URL to the gateway again when it sends it, so the prefix must not be
/// kept (it would be added twice).
fn without_gateway_prefix(path: &str) -> &str {
    let Some(rest) = path.strip_prefix("ex/") else {
        return path;
    };
    let mut parts = rest.splitn(3, '/');
    match (parts.next(), parts.next(), parts.next()) {
        (Some("jira" | "confluence"), Some(id), Some(tail)) if !id.is_empty() => tail,
        _ => path,
    }
}

/// The path and query of `url` when it is an absolute `http`/`https` URL
/// (empty when it has none), `None` when it is not one.
pub(crate) fn url_path(url: &str) -> Option<&str> {
    url.split_once("://")
        .filter(|(scheme, _)| matches!(*scheme, "http" | "https"))
        .map(|(_, rest)| rest.find('/').map_or("", |start| &rest[start..]))
}

/// Percent-encodes every byte outside the RFC 3986 unreserved set.
fn percent_encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(char::from(byte));
        } else {
            // Writing to a `String` cannot fail.
            let _ = write!(out, "%{byte:02X}");
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn path_segment_leaves_ids_and_keys_unchanged() {
        for id in [
            "12345",
            "att98765",
            "PROJ-123",
            "customfield_10001",
            "a.b~c",
        ] {
            assert_eq!(path_segment("ID", id).unwrap(), id);
        }
    }

    #[test]
    fn path_segment_encodes_reserved_characters() {
        assert_eq!(
            path_segment("ID", "a b?c#d%e&f=g+h;i:j@k").unwrap(),
            "a%20b%3Fc%23d%25e%26f%3Dg%2Bh%3Bi%3Aj%40k"
        );
        // An already-encoded dot segment stays literal text.
        assert_eq!(path_segment("ID", "%2e%2e").unwrap(), "%252e%252e");
        assert_eq!(path_segment("ID", "é").unwrap(), "%C3%A9");
    }

    #[test]
    fn path_segment_rejects_values_that_cannot_be_one_segment() {
        for bad in ["", ".", "..", "a/b", "../1", "1/..", "a\\b", "a\nb", "a\tb"] {
            let err = path_segment("page ID", bad).unwrap_err().to_string();
            assert!(err.starts_with("Invalid page ID"), "{bad:?}: {err}");
        }
    }

    #[test]
    fn path_segment_result_survives_url_parsing_as_one_segment() {
        let segment = path_segment("ID", "a?b#c%2F..d").unwrap();
        let url =
            reqwest::Url::parse(&format!("https://example.atlassian.net/a/{segment}/z")).unwrap();
        assert_eq!(url.path(), format!("/a/{segment}/z"));
        assert_eq!(url.query(), None);
        assert_eq!(url.fragment(), None);
    }

    #[test]
    fn query_value_encodes_delimiters_and_round_trips() {
        let value = "a b&c=d#e?f/g%h+i,j é";
        let encoded = query_value(value);
        assert!(!encoded.contains([' ', '&', '=', '#', '?', '+', ',']));
        let url =
            reqwest::Url::parse(&format!("https://example.atlassian.net/a?v={encoded}")).unwrap();
        let pairs: Vec<_> = url.query_pairs().into_owned().collect();
        assert_eq!(pairs, vec![("v".to_string(), value.to_string())]);
    }

    #[test]
    fn confluence_next_url_adds_the_context_only_when_missing() {
        let base = "https://example.atlassian.net";
        for (next, expected) in [
            (
                "/rest/api/content/search?cursor=a%3D&limit=3",
                "/wiki/rest/api/content/search?cursor=a%3D&limit=3",
            ),
            (
                "/wiki/api/v2/spaces?cursor=a",
                "/wiki/api/v2/spaces?cursor=a",
            ),
            ("rest/api/x", "/wiki/rest/api/x"),
            ("/wikipedia/x", "/wiki/wikipedia/x"),
            (
                "https://elsewhere.example.com/wiki/rest/api/x?c=1",
                "/wiki/rest/api/x?c=1",
            ),
            (
                "http://elsewhere.example.com/rest/api/x",
                "/wiki/rest/api/x",
            ),
            (
                "/rest/api/x?url=https://example.com/y",
                "/wiki/rest/api/x?url=https://example.com/y",
            ),
        ] {
            assert_eq!(
                confluence_next_url(&format!("{base}/"), next),
                format!("{base}{expected}"),
                "{next}"
            );
        }
    }

    /// A `_links.next` that came back through the gateway is for the same site:
    /// its `/ex/<product>/<cloud ID>` prefix is dropped, as the client adds it
    /// again when it sends the request.
    #[test]
    fn a_link_through_the_gateway_loses_its_prefix() {
        let base = "https://example.atlassian.net";
        for (next, expected) in [
            (
                "https://api.atlassian.com/ex/confluence/c-1/wiki/api/v2/x?cursor=1",
                "/wiki/api/v2/x?cursor=1",
            ),
            (
                "/ex/confluence/c-1/wiki/rest/api/content?start=2",
                "/wiki/rest/api/content?start=2",
            ),
            (
                "https://api.atlassian.com/ex/confluence/c-1/rest/api/content?start=2",
                "/wiki/rest/api/content?start=2",
            ),
            // Not a gateway prefix: kept as any other path.
            ("/ex/other/c-1/x", "/wiki/ex/other/c-1/x"),
            ("/ex/confluence//x", "/wiki/ex/confluence//x"),
            ("/ex/confluence/c-1", "/wiki/ex/confluence/c-1"),
        ] {
            assert_eq!(
                confluence_next_url(base, next),
                format!("{base}{expected}"),
                "{next}"
            );
        }
    }

    #[test]
    fn rest_next_url_keeps_a_server_context_path_once() {
        for (root, next, expected) in [
            (
                "https://host.example.com/confluence",
                "/rest/api/space?limit=2&start=2",
                "https://host.example.com/confluence/rest/api/space?limit=2&start=2",
            ),
            (
                "https://host.example.com/confluence/",
                "/confluence/rest/api/space?start=2",
                "https://host.example.com/confluence/rest/api/space?start=2",
            ),
            (
                "https://host.example.com/confluence",
                "https://other.example.com/confluence/rest/api/x?start=2",
                "https://host.example.com/confluence/rest/api/x?start=2",
            ),
            (
                "https://host.example.com/confluence",
                "/confluencex/rest/api/x",
                "https://host.example.com/confluence/confluencex/rest/api/x",
            ),
            (
                "https://host.example.com",
                "/rest/api/x?start=2",
                "https://host.example.com/rest/api/x?start=2",
            ),
            (
                "https://host.example.com/",
                "rest/api/x",
                "https://host.example.com/rest/api/x",
            ),
            (
                "https://host.example.com/confluence",
                "https://other.example.com",
                "https://host.example.com/confluence/",
            ),
            // A root that is no absolute URL has no context to find.
            (
                "/confluence",
                "/confluence/rest/api/x",
                "/confluence/confluence/rest/api/x",
            ),
        ] {
            assert_eq!(rest_next_url(root, next), expected, "{root} {next}");
        }
    }

    #[test]
    fn query_list_keeps_separators_and_encodes_items() {
        assert_eq!(query_list(["A", "B&x=1", "C,D"]), "A,B%26x%3D1,C%2CD");
        assert_eq!(query_list(std::iter::empty()), "");
    }

    #[test]
    fn list_items_trims_and_drops_empty_items() {
        assert_eq!(
            list_items(" scrum , kanban,,simple ".split(',')),
            ["scrum", "kanban", "simple"]
        );
        assert_eq!(list_items(["a b ", " ", ""]), ["a b"]);
        assert!(list_items(" , ,".split(',')).is_empty());
        assert!(list_items(std::iter::empty()).is_empty());
    }
}

/// Calls every request builder that takes a caller-supplied value, once with
/// reserved characters and once with a value that cannot be a path segment, and
/// asserts on the request that reaches the server.
#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::large_futures)]
mod builder_tests {
    use wiremock::MockServer;

    use crate::atlassian::adf_validated::{markdown_to_validated_adf, ValidatedAdfDocument};
    use crate::atlassian::api::AtlassianApi;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::confluence_api::ConfluenceApi;
    use crate::atlassian::confluence_api::OnReplies;
    use crate::atlassian::confluence_types::{
        CommentKind, CopyDestination, CopyOptions, CrossSpaceMove, MovePosition,
        RestrictionReadOptions, TitleOptions, WatchTarget,
    };
    use crate::atlassian::jira_types::{FieldSelection, WorklogWriteOptions};

    /// Holds every character that could change what a URL means.
    const RAW: &str = "a?b#c%d&e=f+g h;i";
    /// [`RAW`] as it must appear on the wire.
    const ENC: &str = "a%3Fb%23c%25d%26e%3Df%2Bg%20h%3Bi";
    /// Values that must never be placed in a path.
    const BAD: [&str; 5] = ["", ".", "..", "../1", "1/2"];

    /// Runs `$call` against a server that answers 404 to everything and asserts
    /// the first request it received.
    macro_rules! sends {
        ($server:ident, $call:expr, $expected:expr) => {{
            $server.reset().await;
            let _ = $call.await;
            let requests = $server.received_requests().await.unwrap();
            let first = requests.first().map(|r| {
                let query = r.url.query().map(|q| format!("?{q}")).unwrap_or_default();
                format!("{} {}{query}", r.method, r.url.path())
            });
            assert_eq!(
                first.as_deref(),
                Some(String::from($expected).as_str()),
                "{}",
                stringify!($call)
            );
        }};
    }

    /// Asserts that `$call` fails on the value `$bad` without sending anything.
    macro_rules! rejects {
        ($server:ident, $bad:ident, $call:expr) => {{
            $server.reset().await;
            let error = match $call.await {
                Ok(_) => panic!("accepted {:?}: {}", $bad, stringify!($call)),
                Err(error) => format!("{error:#}"),
            };
            assert!(
                error.contains("Invalid "),
                "{:?}: {}: {error}",
                $bad,
                stringify!($call)
            );
            let requests = $server.received_requests().await.unwrap();
            assert!(
                requests.is_empty(),
                "{:?} sent a request: {}",
                $bad,
                stringify!($call)
            );
        }};
    }

    fn body() -> ValidatedAdfDocument {
        markdown_to_validated_adf("text").unwrap()
    }

    /// Told not to notify, so that each builder here also pins that it does
    /// not carry `notifyUsers`, but for the edits of an issue and a comment
    /// (rust-works/jiraiya#761).
    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@example.com", "token")
            .unwrap()
            .with_edit_notifications(false)
    }

    #[tokio::test]
    async fn jira_issue_builders_encode_the_issue_key() {
        let s = MockServer::start().await;
        let c = client(&s);
        let adf = body();
        let none = std::collections::BTreeMap::new();
        let file = tempfile::NamedTempFile::new().unwrap();
        let files = [file.path().to_path_buf()];
        let issue = format!("/rest/api/3/issue/{ENC}");

        sends!(
            s,
            c.get_issue_with_fields(RAW, FieldSelection::All),
            format!("GET {issue}?fields=*all&expand=names%2Cschema")
        );
        sends!(
            s,
            c.update_issue(RAW, &adf, None),
            format!("PUT {issue}?notifyUsers=false")
        );
        sends!(s, c.get_editmeta(RAW), format!("GET {issue}/editmeta"));
        sends!(
            s,
            c.get_issue_edit_meta(RAW),
            format!("GET {issue}/editmeta")
        );
        sends!(
            s,
            c.get_comments(RAW, 1),
            format!("GET {issue}/comment?orderBy=-created&maxResults=1&startAt=0")
        );
        sends!(
            s,
            c.add_comment(RAW, &adf, None),
            format!("POST {issue}/comment")
        );
        sends!(
            s,
            c.comment_audience(RAW),
            format!("GET {issue}?fields=project")
        );
        sends!(
            s,
            c.add_internal_comment(RAW, "note"),
            format!("POST /rest/servicedeskapi/request/{ENC}/comment")
        );
        sends!(
            s,
            c.update_comment(RAW, RAW, &adf, None),
            format!("PUT {issue}/comment/{ENC}?notifyUsers=false")
        );
        sends!(
            s,
            c.delete_comment(RAW, RAW),
            format!("DELETE {issue}/comment/{ENC}")
        );
        sends!(
            s,
            c.get_worklogs(RAW, 1),
            format!("GET {issue}/worklog?maxResults=1")
        );
        sends!(
            s,
            c.add_worklog(RAW, "1h", None, None, &WorklogWriteOptions::default()),
            format!("POST {issue}/worklog")
        );
        sends!(
            s,
            c.update_worklog(
                RAW,
                RAW,
                Some("1h"),
                None,
                None,
                &WorklogWriteOptions::default()
            ),
            format!("PUT {issue}/worklog/{ENC}")
        );
        sends!(
            s,
            c.delete_worklog(RAW, RAW, &WorklogWriteOptions::default()),
            format!("DELETE {issue}/worklog/{ENC}")
        );
        sends!(
            s,
            c.get_transitions(RAW),
            format!("GET {issue}/transitions")
        );
        sends!(
            s,
            c.get_transitions_with_fields(RAW),
            format!("GET {issue}/transitions?expand=transitions.fields")
        );
        sends!(
            s,
            c.get_transitions_with_screen_fields(RAW),
            format!("GET {issue}/transitions?expand=transitions.fields")
        );
        sends!(
            s,
            c.do_transition(RAW, "1"),
            format!("POST {issue}/transitions")
        );
        sends!(
            s,
            c.get_issue_links(RAW),
            format!("GET {issue}?fields=issuelinks")
        );
        sends!(
            s,
            c.get_remote_issue_links(RAW),
            format!("GET {issue}/remotelink")
        );
        sends!(
            s,
            c.create_remote_issue_link(RAW, "https://example.com", "t", None, None, None),
            format!("POST {issue}/remotelink")
        );
        sends!(
            s,
            c.delete_remote_issue_link(RAW, RAW),
            format!("DELETE {issue}/remotelink/{ENC}")
        );
        sends!(s, c.set_issue_parent(RAW, "PROJ-1"), format!("PUT {issue}"));
        sends!(
            s,
            c.modify_issue_labels(RAW, &[], &[]),
            format!("PUT {issue}")
        );
        sends!(s, c.get_issue_id(RAW), format!("GET {issue}?fields="));
        sends!(
            s,
            c.get_dev_status_summary(RAW),
            format!("GET {issue}?fields=")
        );
        sends!(
            s,
            c.get_dev_status(RAW, None, None),
            format!("GET {issue}?fields=")
        );
        sends!(
            s,
            c.get_attachments(RAW),
            format!("GET {issue}?fields=attachment")
        );
        sends!(
            s,
            c.upload_attachments(RAW, &files),
            format!("POST {issue}/attachments")
        );
        sends!(
            s,
            c.get_changelog(RAW, 1),
            format!("GET {issue}/changelog?maxResults=100&startAt=0")
        );
        sends!(s, c.delete_issue(RAW, false), format!("DELETE {issue}"));
        sends!(
            s,
            c.delete_issue(RAW, true),
            format!("DELETE {issue}?deleteSubtasks=true")
        );
        sends!(
            s,
            c.get_issue_subtasks(RAW),
            format!("GET {issue}?fields=summary,subtasks")
        );
        sends!(s, c.get_watchers(RAW), format!("GET {issue}/watchers"));
        sends!(
            s,
            c.add_watcher(RAW, "abc"),
            format!("POST {issue}/watchers")
        );
        sends!(
            s,
            c.remove_watcher(RAW, RAW),
            format!("DELETE {issue}/watchers?accountId={ENC}")
        );

        for bad in BAD {
            rejects!(s, bad, c.get_issue(bad));
            rejects!(s, bad, c.update_issue(bad, &adf, None));
            rejects!(
                s,
                bad,
                c.update_issue_with_custom_fields(bad, Some(&adf), None, &none)
            );
            rejects!(s, bad, c.get_editmeta(bad));
            rejects!(s, bad, c.get_issue_edit_meta(bad));
            rejects!(s, bad, c.get_comments(bad, 1));
            rejects!(s, bad, c.add_comment(bad, &adf, None));
            rejects!(s, bad, c.comment_audience(bad));
            rejects!(s, bad, c.add_internal_comment(bad, "note"));
            rejects!(s, bad, c.update_comment(bad, "1", &adf, None));
            rejects!(s, bad, c.update_comment("PROJ-1", bad, &adf, None));
            rejects!(s, bad, c.delete_comment(bad, "1"));
            rejects!(s, bad, c.delete_comment("PROJ-1", bad));
            rejects!(s, bad, c.get_worklogs(bad, 1));
            rejects!(
                s,
                bad,
                c.add_worklog(bad, "1h", None, None, &WorklogWriteOptions::default())
            );
            rejects!(
                s,
                bad,
                c.update_worklog(
                    bad,
                    "1",
                    Some("1h"),
                    None,
                    None,
                    &WorklogWriteOptions::default()
                )
            );
            rejects!(
                s,
                bad,
                c.update_worklog(
                    "PROJ-1",
                    bad,
                    Some("1h"),
                    None,
                    None,
                    &WorklogWriteOptions::default()
                )
            );
            rejects!(
                s,
                bad,
                c.delete_worklog(bad, "1", &WorklogWriteOptions::default())
            );
            rejects!(
                s,
                bad,
                c.delete_worklog("PROJ-1", bad, &WorklogWriteOptions::default())
            );
            rejects!(s, bad, c.get_transitions(bad));
            rejects!(s, bad, c.get_transitions_with_fields(bad));
            rejects!(s, bad, c.get_transitions_with_screen_fields(bad));
            rejects!(s, bad, c.do_transition(bad, "1"));
            rejects!(s, bad, c.get_issue_links(bad));
            rejects!(s, bad, c.get_remote_issue_links(bad));
            rejects!(
                s,
                bad,
                c.create_remote_issue_link(bad, "https://example.com", "t", None, None, None)
            );
            rejects!(s, bad, c.delete_remote_issue_link(bad, "1"));
            rejects!(s, bad, c.delete_remote_issue_link("PROJ-1", bad));
            rejects!(s, bad, c.set_issue_parent(bad, "PROJ-1"));
            rejects!(s, bad, c.modify_issue_labels(bad, &[], &[]));
            rejects!(s, bad, c.get_issue_id(bad));
            rejects!(s, bad, c.get_dev_status_summary(bad));
            rejects!(s, bad, c.get_dev_status(bad, None, None));
            rejects!(s, bad, c.get_attachments(bad));
            rejects!(s, bad, c.upload_attachments(bad, &files));
            rejects!(s, bad, c.get_changelog(bad, 1));
            rejects!(s, bad, c.delete_issue(bad, false));
            rejects!(s, bad, c.get_issue_subtasks(bad));
            rejects!(s, bad, c.get_watchers(bad));
            rejects!(s, bad, c.add_watcher(bad, "abc"));
            rejects!(s, bad, c.remove_watcher(bad, "abc"));
        }
    }

    #[tokio::test]
    async fn jira_project_field_and_agile_builders_encode_values() {
        let s = MockServer::start().await;
        let c = client(&s);

        sends!(
            s,
            c.get_project_versions(RAW, None, None),
            format!("GET /rest/api/3/project/{ENC}/versions")
        );
        sends!(
            s,
            c.update_project_version(RAW, Some("n"), None, None, None, None, None),
            format!("PUT /rest/api/3/version/{ENC}")
        );
        sends!(
            s,
            c.delete_project_version(RAW, None, None, &[]),
            format!("POST /rest/api/3/version/{ENC}/removeAndSwap")
        );
        sends!(
            s,
            c.merge_project_version(RAW, "10001"),
            format!("PUT /rest/api/3/version/{ENC}/mergeto/10001")
        );
        // A personal access token (Server or Data Center) keeps the query form,
        // on REST API v2.
        let pat = AtlassianClient::with_auth(
            &s.uri(),
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        sends!(
            s,
            pat.delete_project_version(RAW, Some("10001"), Some("10002"), &[]),
            format!(
                "DELETE /rest/api/2/version/{ENC}?moveFixIssuesTo=10001&moveAffectedIssuesTo=10002"
            )
        );
        sends!(
            s,
            pat.merge_project_version(RAW, "10001"),
            format!("PUT /rest/api/2/version/{ENC}/mergeto/10001")
        );
        sends!(
            s,
            c.get_version_unresolved_count(RAW),
            format!("GET /rest/api/3/version/{ENC}/unresolvedIssueCount")
        );
        sends!(
            s,
            c.get_project_components(RAW),
            format!("GET /rest/api/3/project/{ENC}/components")
        );
        sends!(
            s,
            c.update_component(RAW, Some("n"), None),
            format!("PUT /rest/api/3/component/{ENC}")
        );
        sends!(
            s,
            c.delete_component(RAW, Some(RAW)),
            format!("DELETE /rest/api/3/component/{ENC}?moveIssuesTo={ENC}")
        );
        sends!(
            s,
            c.remove_issue_link(RAW),
            format!("DELETE /rest/api/3/issueLink/{ENC}")
        );
        sends!(
            s,
            c.delete_attachment(RAW),
            format!("DELETE /rest/api/3/attachment/{ENC}")
        );
        sends!(
            s,
            c.get_field_contexts(RAW),
            format!("GET /rest/api/3/field/{ENC}/context?startAt=0&maxResults=100")
        );
        sends!(
            s,
            c.get_field_options(RAW, Some(RAW)),
            format!("GET /rest/api/3/field/{ENC}/context/{ENC}/option?startAt=0&maxResults=100")
        );
        // The board type is one of a closed set, so only the project is free.
        sends!(
            s,
            c.get_boards(Some(RAW), Some("scrum, kanban"), 1),
            format!(
                "GET /rest/agile/1.0/board?maxResults=1&startAt=0&projectKeyOrId={ENC}&type=scrum,kanban"
            )
        );
        sends!(
            s,
            c.search_boards(None, None, Some(RAW), 1),
            format!("GET /rest/agile/1.0/board?maxResults=1&startAt=0&name={ENC}")
        );
        sends!(
            s,
            c.search_projects(Some(RAW), 1),
            format!(
                "GET /rest/api/3/project/search?maxResults=1&startAt=0&expand=lead&query={ENC}"
            )
        );
        sends!(
            s,
            c.get_sprints(1, Some(RAW), 1),
            format!("GET /rest/agile/1.0/board/1/sprint?maxResults=1&startAt=0&state={ENC}")
        );
        // A comma-separated filter stays a list.
        sends!(
            s,
            c.get_sprints(1, Some("active,future"), 1),
            "GET /rest/agile/1.0/board/1/sprint?maxResults=1&startAt=0&state=active,future"
        );

        for bad in BAD {
            rejects!(s, bad, c.get_project_versions(bad, None, None));
            rejects!(
                s,
                bad,
                c.update_project_version(bad, Some("n"), None, None, None, None, None)
            );
            rejects!(
                s,
                bad,
                c.edit_project_version(
                    bad,
                    &crate::atlassian::jira_types::JiraVersionEdit::default()
                )
            );
            rejects!(s, bad, c.delete_project_version(bad, None, None, &[]));
            rejects!(s, bad, c.get_project_version_details(bad));
            rejects!(s, bad, c.get_version_unresolved_count(bad));
            rejects!(s, bad, c.release_project_version(bad, None, false, None));
            rejects!(
                s,
                bad,
                c.preview_release_project_version(bad, None, false, None)
            );
            rejects!(s, bad, c.merge_project_version(bad, "10001"));
            rejects!(s, bad, c.get_project_components(bad));
            rejects!(s, bad, c.update_component(bad, Some("n"), None));
            rejects!(s, bad, c.delete_component(bad, None));
            rejects!(s, bad, c.remove_issue_link(bad));
            rejects!(s, bad, c.delete_attachment(bad));
            rejects!(s, bad, c.get_field_contexts(bad));
            rejects!(s, bad, c.get_field_options(bad, Some("1")));
            rejects!(s, bad, c.get_field_options("customfield_1", Some(bad)));
        }
    }

    #[tokio::test]
    async fn jira_dev_status_detail_encodes_its_filters() {
        let s = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": "10" })),
            )
            .mount(&s)
            .await;

        let _ = client(&s)
            .get_dev_status("PROJ-1", Some(RAW), Some(RAW))
            .await;

        let requests = s.received_requests().await.unwrap();
        assert_eq!(
            requests[1].url.query(),
            Some(format!("issueId=10&applicationType={ENC}&dataType={ENC}").as_str())
        );
    }

    /// The group ID a lookup returns goes into the restriction path encoded,
    /// and one that cannot be a path segment is refused before the write.
    #[tokio::test]
    async fn confluence_group_restrictions_encode_the_group_id() {
        let s = MockServer::start().await;
        let api = ConfluenceApi::new(client(&s));
        for (group_id, expected) in [
            (
                RAW,
                Some(format!(
                    "/wiki/rest/api/content/{ENC}/restriction/byOperation/read/byGroupId/{ENC}"
                )),
            ),
            ("..", None),
            ("1/2", None),
        ] {
            s.reset().await;
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({
                        "results": [{ "id": group_id, "name": "devs" }]
                    }),
                ))
                .mount(&s)
                .await;
            for revoke in [false, true] {
                let result = if revoke {
                    api.revoke_content_restriction(RAW, "read", None, Some("devs"))
                        .await
                } else {
                    api.grant_content_restriction(RAW, "read", None, Some("devs"))
                        .await
                };
                let requests = s.received_requests().await.unwrap();
                let writes: Vec<String> = requests
                    .iter()
                    .filter(|r| r.method.as_str() != "GET")
                    .map(|r| r.url.path().to_string())
                    .collect();
                if let Some(path) = &expected {
                    assert_eq!(writes.last(), Some(path), "{group_id:?}");
                } else {
                    let error = format!("{:#}", result.unwrap_err());
                    assert!(error.contains("Invalid group ID"), "{group_id:?}: {error}");
                    assert!(writes.is_empty(), "{group_id:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn confluence_page_builders_encode_the_page_id() {
        let s = MockServer::start().await;
        let api = ConfluenceApi::new(client(&s));
        let adf = body();
        let file = tempfile::NamedTempFile::new().unwrap();
        let page = format!("/wiki/api/v2/pages/{ENC}");
        let content = format!("/wiki/rest/api/content/{ENC}");

        sends!(
            s,
            api.get_content(RAW),
            format!("GET {page}?body-format=atlas_doc_format")
        );
        sends!(
            s,
            api.update_content(RAW, &adf, None, None),
            format!("GET {page}?body-format=atlas_doc_format")
        );
        sends!(
            s,
            api.convert_adf_to_storage(RAW, &adf),
            format!("POST /wiki/rest/api/contentbody/convert/async/storage?contentIdContext={ENC}")
        );
        sends!(
            s,
            api.resolve_anchor(RAW, "x", None),
            format!("GET {page}?body-format=atlas_doc_format")
        );
        sends!(
            s,
            api.get_page_at_version(RAW, 2),
            format!("GET {page}?body-format=atlas_doc_format&version=2")
        );
        sends!(s, api.get_page_metadata(RAW), format!("GET {page}"));
        // A delete reads the page's status first.
        sends!(s, api.delete_page(RAW, false), format!("GET {page}"));
        sends!(
            s,
            api.get_page_comments(RAW),
            format!("GET {page}/footer-comments?body-format=atlas_doc_format")
        );
        sends!(
            s,
            api.get_page_inline_comments(RAW),
            format!("GET {page}/inline-comments?body-format=atlas_doc_format")
        );
        sends!(s, api.get_labels(RAW), format!("GET {page}/labels"));
        sends!(
            s,
            api.list_page_versions(RAW, None, 1),
            format!("GET {page}/versions?limit=1")
        );
        sends!(
            s,
            api.list_attachments(RAW, Some(RAW), 1),
            format!("GET {page}/attachments?limit=1&cursor={ENC}")
        );
        sends!(
            s,
            api.get_children(RAW),
            format!("GET {page}/direct-children?limit=250")
        );
        for (content_type, collection) in [("folder", "folders"), ("database", "databases")] {
            sends!(
                s,
                api.get_children_of(RAW, content_type),
                format!("GET /wiki/api/v2/{collection}/{ENC}/direct-children?limit=250")
            );
        }
        // A move reads what moves and its target first. Allowed, the move is
        // sent even though those reads fail.
        sends!(
            s,
            api.move_page(RAW, RAW, MovePosition::Append, CrossSpaceMove::Allow),
            format!("GET {content}?expand=space&status=any")
        );
        let requests = s.received_requests().await.unwrap();
        assert_eq!(
            format!("{} {}", requests[1].method, requests[1].url.path()),
            format!("GET {content}")
        );
        assert_eq!(
            format!("{} {}", requests[2].method, requests[2].url.path()),
            format!("PUT {content}/move/append/{ENC}")
        );
        sends!(
            s,
            api.copy_page(
                RAW,
                &CopyDestination::ParentPage("1".to_string()),
                "t",
                CopyOptions::default()
            ),
            format!("POST {content}/copy")
        );
        sends!(
            s,
            api.copy_page_hierarchy(RAW, "1", CopyOptions::default(), &TitleOptions::default()),
            format!("POST {content}/pagehierarchy/copy")
        );
        sends!(
            s,
            api.get_long_task(RAW),
            format!("GET /wiki/rest/api/longtask/{ENC}")
        );
        sends!(
            s,
            api.get_content_restrictions(RAW, RestrictionReadOptions::default()),
            format!("GET {content}/restriction?expand=restrictions.user,restrictions.group,content&limit=100")
        );
        sends!(
            s,
            api.grant_content_restriction(RAW, "read", Some("0123456789abcdef01234567"), None),
            format!("PUT {content}/restriction/byOperation/read/user?accountId=0123456789abcdef01234567")
        );
        // A group is looked up before the restriction is changed.
        sends!(
            s,
            api.grant_content_restriction(RAW, "update", None, Some(RAW)),
            format!("GET /wiki/rest/api/group/picker?query={ENC}&limit=200")
        );
        sends!(
            s,
            api.revoke_content_restriction(RAW, "read", Some("0123456789abcdef01234567"), None),
            format!("DELETE {content}/restriction/byOperation/read/user?accountId=0123456789abcdef01234567")
        );
        // A group is looked up before the restriction is changed.
        sends!(
            s,
            api.revoke_content_restriction(RAW, "update", None, Some(RAW)),
            format!("GET /wiki/rest/api/group/picker?query={ENC}&limit=200")
        );
        sends!(
            s,
            api.add_labels(RAW, &["x".to_string()]),
            format!("POST {content}/label")
        );
        sends!(
            s,
            api.remove_label(RAW, RAW),
            format!("DELETE {content}/label?name={ENC}")
        );
        // Characters that are only dangerous in a path are fine in a label.
        sends!(
            s,
            api.remove_label("1", "../a/b"),
            "DELETE /wiki/rest/api/content/1/label?name=..%2Fa%2Fb"
        );
        sends!(
            s,
            api.upload_attachment(RAW, file.path(), None, None, false),
            format!("GET /wiki/api/v2/pages/{ENC}/attachments?limit=250")
        );
        sends!(
            s,
            api.update_attachment(RAW, RAW, file.path(), None, None, false),
            format!("GET /wiki/api/v2/attachments/{ENC}")
        );
        sends!(
            s,
            api.watch_status(WatchTarget::Content(RAW), Some("0123456789abcdef01234567")),
            format!(
                "GET /wiki/rest/api/user/watch/content/{ENC}?accountId=0123456789abcdef01234567"
            )
        );
        sends!(
            s,
            api.add_watcher(WatchTarget::Content(RAW), None),
            format!("POST /wiki/rest/api/user/watch/content/{ENC}")
        );
        sends!(
            s,
            api.remove_watcher(WatchTarget::Content(RAW), Some("0123456789abcdef01234567")),
            format!(
                "DELETE /wiki/rest/api/user/watch/content/{ENC}?accountId=0123456789abcdef01234567"
            )
        );
        sends!(
            s,
            api.watch_status(WatchTarget::Space(RAW), Some("0123456789abcdef01234567")),
            format!("GET /wiki/rest/api/user/watch/space/{ENC}?accountId=0123456789abcdef01234567")
        );
        sends!(
            s,
            api.add_watcher(WatchTarget::Label(RAW), None),
            format!("POST /wiki/rest/api/user/watch/label/{ENC}")
        );
        sends!(
            s,
            api.remove_watcher(WatchTarget::Space(RAW), None),
            format!("DELETE /wiki/rest/api/user/watch/space/{ENC}")
        );

        for bad in BAD {
            rejects!(s, bad, api.get_content(bad));
            rejects!(s, bad, api.update_content(bad, &adf, None, None));
            rejects!(s, bad, api.resolve_anchor(bad, "x", None));
            rejects!(s, bad, api.get_page_at_version(bad, 2));
            rejects!(s, bad, api.get_page_metadata(bad));
            rejects!(s, bad, api.delete_page(bad, false));
            rejects!(s, bad, api.get_page_comments(bad));
            rejects!(s, bad, api.get_page_inline_comments(bad));
            rejects!(s, bad, api.get_labels(bad));
            rejects!(s, bad, api.list_page_versions(bad, None, 1));
            rejects!(s, bad, api.list_attachments(bad, None, 1));
            rejects!(s, bad, api.get_children(bad));
            rejects!(s, bad, api.get_children_of(bad, "folder"));
            rejects!(
                s,
                bad,
                api.move_page(bad, "1", MovePosition::Append, CrossSpaceMove::Allow)
            );
            rejects!(
                s,
                bad,
                api.move_page("1", bad, MovePosition::Append, CrossSpaceMove::Allow)
            );
            rejects!(
                s,
                bad,
                api.copy_page(
                    bad,
                    &CopyDestination::ParentPage("1".to_string()),
                    "t",
                    CopyOptions::default()
                )
            );
            rejects!(
                s,
                bad,
                api.copy_page_hierarchy(bad, "1", CopyOptions::default(), &TitleOptions::default())
            );
            rejects!(s, bad, api.get_long_task(bad));
            rejects!(
                s,
                bad,
                api.get_content_restrictions(bad, RestrictionReadOptions::default())
            );
            rejects!(
                s,
                bad,
                api.grant_content_restriction(bad, "read", Some("a"), None)
            );
            rejects!(
                s,
                bad,
                api.grant_content_restriction("1", bad, Some("a"), None)
            );
            rejects!(
                s,
                bad,
                api.revoke_content_restriction(bad, "read", Some("a"), None)
            );
            rejects!(
                s,
                bad,
                api.revoke_content_restriction("1", bad, Some("a"), None)
            );
            rejects!(s, bad, api.add_labels(bad, &["x".to_string()]));
            rejects!(s, bad, api.remove_label(bad, "x"));
            rejects!(
                s,
                bad,
                api.upload_attachment(bad, file.path(), None, None, false)
            );
            rejects!(
                s,
                bad,
                api.update_attachment(bad, "1", file.path(), None, None, false)
            );
            rejects!(
                s,
                bad,
                api.update_attachment("1", bad, file.path(), None, None, false)
            );
            for target in [
                WatchTarget::Content(bad),
                WatchTarget::Space(bad),
                WatchTarget::Label(bad),
            ] {
                rejects!(s, bad, api.watch_status(target, None));
                rejects!(s, bad, api.add_watcher(target, None));
                rejects!(s, bad, api.remove_watcher(target, None));
            }
        }
        // An empty label names nothing.
        let empty = "";
        rejects!(s, empty, api.remove_label("1", empty));
    }

    #[tokio::test]
    async fn confluence_space_comment_and_attachment_builders_encode_values() {
        let s = MockServer::start().await;
        let api = ConfluenceApi::new(client(&s));
        let adf = body();

        sends!(
            s,
            api.list_spaces(&[RAW, "B,C"], Some(RAW), Some(RAW), Some(RAW), 1),
            format!(
                "GET /wiki/api/v2/spaces?limit=1&keys={ENC},B%2CC&type={ENC}&status={ENC}&cursor={ENC}"
            )
        );
        // A key is looked up in the query; only an all-digit ID, or the ID
        // the lookup returns, goes in the path.
        sends!(
            s,
            api.get_space(RAW),
            format!("GET /wiki/api/v2/spaces?limit=1&keys={ENC}")
        );
        sends!(
            s,
            api.get_space("123"),
            "GET /wiki/api/v2/spaces/123?description-format=plain&include-labels=true&include-operations=true"
        );
        sends!(
            s,
            api.list_space_pages(RAW, Some(RAW), Some(RAW), Some(RAW), 1),
            format!(
                "GET /wiki/api/v2/spaces/{ENC}/pages?limit=1&status={ENC}&sort={ENC}&cursor={ENC}"
            )
        );
        sends!(
            s,
            api.get_space_root_pages(RAW),
            format!("GET /wiki/api/v2/spaces/{ENC}/pages?depth=root&limit=50")
        );
        // A delete reads the attachment first, with a purge or without.
        sends!(
            s,
            api.delete_attachment(RAW, false),
            format!("GET /wiki/api/v2/attachments/{ENC}")
        );
        // The DELETEs that follow the read of a purge keep the ID encoded.
        s.reset().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({"id": "att1", "title": "a.png"})),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&s)
            .await;
        api.delete_attachment(RAW, true).await.unwrap();
        let deletes: Vec<_> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "DELETE")
            .map(|r| (r.url.path().to_string(), r.url.query().map(str::to_string)))
            .collect();
        let path = format!("/wiki/api/v2/attachments/{ENC}");
        assert_eq!(
            deletes,
            [(path.clone(), None), (path, Some("purge=true".to_string()))]
        );
        // A purge is only ever requested by the flag, not by the ID.
        let _ = api.delete_attachment("att1?purge=true", false).await;
        let deleted = s.received_requests().await.unwrap().pop().unwrap();
        assert_eq!(
            (
                deleted.method.as_str(),
                deleted.url.path(),
                deleted.url.query()
            ),
            (
                "DELETE",
                "/wiki/api/v2/attachments/att1%3Fpurge%3Dtrue",
                None
            )
        );
        sends!(
            s,
            api.get_attachment(RAW),
            format!("GET /wiki/api/v2/attachments/{ENC}")
        );
        sends!(
            s,
            api.download_attachment(RAW),
            format!("GET /wiki/api/v2/attachments/{ENC}")
        );
        for (kind, segment) in [
            (CommentKind::Footer, "footer-comments"),
            (CommentKind::Inline, "inline-comments"),
        ] {
            let comment = format!("/wiki/api/v2/{segment}/{ENC}");
            sends!(
                s,
                api.get_comment_replies(RAW, kind),
                format!("GET {comment}/children?body-format=atlas_doc_format")
            );
            sends!(
                s,
                api.update_page_comment(RAW, kind, &adf, None),
                format!("GET {comment}")
            );
            sends!(
                s,
                api.delete_page_comment(RAW, kind, OnReplies::Orphan),
                format!("GET {comment}?body-format=atlas_doc_format")
            );
        }
        sends!(
            s,
            api.set_inline_comment_resolved(RAW, true),
            format!("GET /wiki/api/v2/inline-comments/{ENC}")
        );

        for bad in BAD {
            rejects!(s, bad, api.list_space_pages(bad, None, None, None, 1));
            rejects!(s, bad, api.get_space_root_pages(bad));
            rejects!(s, bad, api.delete_attachment(bad, false));
            rejects!(s, bad, api.get_attachment(bad));
            rejects!(s, bad, api.download_attachment(bad));
            rejects!(s, bad, api.get_comment_replies(bad, CommentKind::Footer));
            rejects!(
                s,
                bad,
                api.update_page_comment(bad, CommentKind::Footer, &adf, None)
            );
            rejects!(
                s,
                bad,
                api.delete_page_comment(bad, CommentKind::Inline, OnReplies::Orphan)
            );
            rejects!(s, bad, api.set_inline_comment_resolved(bad, true));
        }
    }

    /// The name check and the upload that follow an attachment lookup use the
    /// same IDs.
    #[tokio::test]
    async fn confluence_attachment_update_encodes_every_request() {
        let s = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/attachments/{ENC}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "id": RAW, "title": "a", "pageId": RAW })),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&s)
            .await;
        let file = tempfile::NamedTempFile::new().unwrap();

        let _ = ConfluenceApi::new(client(&s))
            .update_attachment(RAW, RAW, file.path(), None, None, false)
            .await;

        let sent: Vec<String> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(
            sent,
            [
                format!("GET /wiki/api/v2/attachments/{ENC}"),
                format!("GET /wiki/api/v2/pages/{ENC}/attachments"),
                format!("POST /wiki/rest/api/content/{ENC}/child/attachment/{ENC}/data"),
            ]
        );
    }

    /// The reads and the request of a comment delete use the same URL.
    #[tokio::test]
    async fn confluence_comment_delete_encodes_every_request() {
        let s = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&s)
            .await;

        ConfluenceApi::new(client(&s))
            .delete_page_comment(RAW, CommentKind::Footer, OnReplies::Orphan)
            .await
            .unwrap();

        let sent: Vec<String> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        let comment = format!("/wiki/api/v2/footer-comments/{ENC}");
        assert_eq!(
            sent,
            [
                format!("GET {comment}"),
                format!("GET {comment}/children"),
                format!("DELETE {comment}"),
            ]
        );
    }

    /// The second step of a read-then-write comment update uses the same URL.
    #[tokio::test]
    async fn confluence_comment_writes_encode_the_comment_id() {
        let s = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "version": { "number": 1 } })),
            )
            .mount(&s)
            .await;
        let api = ConfluenceApi::new(client(&s));

        let _ = api
            .update_page_comment(RAW, CommentKind::Footer, &body(), None)
            .await;
        let _ = api.set_inline_comment_resolved(RAW, true).await;

        let puts: Vec<String> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method.as_str() == "PUT")
            .map(|r| r.url.path().to_string())
            .collect();
        assert_eq!(
            puts,
            [
                format!("/wiki/api/v2/footer-comments/{ENC}"),
                format!("/wiki/api/v2/inline-comments/{ENC}"),
            ]
        );
    }

    /// Subtree discovery and bottom-up trashing encode page, space and folder
    /// IDs across every read and `DELETE`, and reject path-traversal IDs.
    #[tokio::test]
    async fn confluence_subtree_delete_encodes_every_request() {
        use crate::atlassian::confluence_api::SUBTREE_CLI;

        let s = MockServer::start().await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{ENC}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": RAW,
                    "title": "Root",
                    "status": "current",
                    "spaceId": RAW,
                    "version": { "number": 1 }
                })),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/spaces/{ENC}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "key": "ENG" })),
            )
            .mount(&s)
            .await;
        let child_folder = format!("folder-{RAW}");
        let child_folder_enc = format!("folder-{ENC}");
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/pages/{ENC}/direct-children"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "results": [{
                        "id": child_folder,
                        "type": "folder",
                        "title": "Specs",
                        "status": "current"
                    }]
                })),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/folders/{child_folder_enc}/direct-children"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "results": [] })),
            )
            .mount(&s)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("DELETE"))
            .respond_with(wiremock::ResponseTemplate::new(204))
            .mount(&s)
            .await;

        let api = ConfluenceApi::new(client(&s));
        let plan = api.plan_subtree_delete(RAW, SUBTREE_CLI).await.unwrap();
        let report = api
            .apply_subtree_delete(&plan, Some(2), SUBTREE_CLI)
            .await
            .unwrap();
        assert!(report.failure.is_none());

        let sent: Vec<String> = s
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect();
        assert_eq!(
            sent,
            [
                format!("GET /wiki/api/v2/pages/{ENC}"),
                format!("GET /wiki/api/v2/spaces/{ENC}"),
                format!("GET /wiki/api/v2/pages/{ENC}/direct-children"),
                format!("GET /wiki/api/v2/folders/{child_folder_enc}/direct-children"),
                format!("DELETE /wiki/api/v2/folders/{child_folder_enc}"),
                format!("DELETE /wiki/api/v2/pages/{ENC}"),
            ]
        );

        for bad in BAD {
            rejects!(s, bad, api.plan_subtree_delete(bad, SUBTREE_CLI));
        }
    }
}
