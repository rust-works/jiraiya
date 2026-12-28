//! Shared test-only helpers.
//!
//! These utilities are consumed by unit tests across the crate and must
//! stay in sync between shim-writing sites — see issue #642.

#![allow(clippy::unwrap_used, clippy::expect_used)]

/// A client signed in with a personal access token, as for Jira Server or
/// Data Center, against `base_url`.
pub(crate) fn pat_client(base_url: &str) -> crate::atlassian::client::AtlassianClient {
    crate::atlassian::client::AtlassianClient::with_auth(
        base_url,
        &crate::atlassian::auth::AtlassianAuth::Bearer {
            token: "pat".into(),
        },
    )
    .unwrap()
}

/// Mocks the search for folders and other non-page content at the top of a
/// space, finding none.
pub(crate) async fn mount_no_root_containers(server: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
        )
        .mount(server)
        .await;
}

/// Mocks the listing of page `page_id`'s attachments, which precedes every
/// upload, to answer with `results`.
pub(crate) async fn mount_page_attachments(
    server: &wiremock::MockServer,
    page_id: &str,
    results: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/pages/{page_id}/attachments"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": results})),
        )
        .mount(server)
        .await;
}

/// Mocks the two reads that precede an attachment update: attachment `id`
/// belongs to page `page_id`, is called `title`, and is the only one there.
pub(crate) async fn mount_attachment_on_page(
    server: &wiremock::MockServer,
    id: &str,
    page_id: &str,
    title: &str,
) {
    let attachment = serde_json::json!({"id": id, "title": title, "pageId": page_id});
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/attachments/{id}"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(&attachment))
        .mount(server)
        .await;
    mount_page_attachments(server, page_id, serde_json::json!([attachment])).await;
}

/// Mocks the reads a page create or a title change makes in space `ENG`: the
/// key resolves to `space_id`, and the pages of the space that hold the title
/// are `holders`.
pub(crate) async fn mount_title_lookup(
    server: &wiremock::MockServer,
    space_id: &str,
    holders: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
        .and(wiremock::matchers::query_param("keys", "ENG"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": [{"id": space_id, "key": "ENG"}]})),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{space_id}/pages"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "results": holders })),
        )
        .mount(server)
        .await;
}

/// Mocks the title lookup a publish or a restore from the trash makes in
/// space `space_id`, whose key is `ENG`: the pages that hold the title are
/// `holders`.
pub(crate) async fn mount_space_title_holders(
    server: &wiremock::MockServer,
    space_id: &str,
    holders: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{space_id}/pages"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "results": holders })),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{space_id}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": space_id, "key": "ENG"})),
        )
        .mount(server)
        .await;
}

/// Mocks the reads a blog post's title check makes: the site's time zone is
/// `UTC`, and the blog posts of space `space_id` that hold the title are
/// `holders` (each with its `_links.webui`).
pub(crate) async fn mount_blog_title_lookup(
    server: &wiremock::MockServer,
    space_id: &str,
    holders: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(
            "/wiki/rest/api/settings/systemInfo",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"defaultTimeZone": "UTC"})),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{space_id}/blogposts"
        )))
        .and(wiremock::matchers::query_param("status", "current"))
        .and(wiremock::matchers::query_param("limit", "250"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "results": holders })),
        )
        .mount(server)
        .await;
}

/// A blog post `id` titled `title`, published on `date` (`YYYY/MM/DD`), as a
/// v2 listing gives it.
pub(crate) fn dated_blog_post(id: &str, title: &str, date: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "title": title,
        "status": "current",
        "_links": {"webui": format!("/spaces/ENG/blog/{date}/{id}/x")},
    })
}

/// Mocks the read of `parent_id`, the parent of a new page: its `status`, and
/// its space, `space_key` with ID `space_id`. The parent is a page.
pub(crate) async fn mount_parent(
    server: &wiremock::MockServer,
    parent_id: &str,
    status: &str,
    space_id: u64,
    space_key: &str,
) {
    mount_parent_of_type(server, parent_id, "page", status, space_id, space_key).await;
}

/// [`mount_parent`] for a parent of content type `kind` (`blogpost`, `folder`).
/// As on Cloud, a page or folder is read from its v2 collection, with the key
/// of its space read apart, and any other content from v1, which sends the
/// space ID as a number.
pub(crate) async fn mount_parent_of_type(
    server: &wiremock::MockServer,
    parent_id: &str,
    kind: &str,
    status: &str,
    space_id: u64,
    space_key: &str,
) {
    if matches!(kind, "page" | "folder") {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/{kind}s/{parent_id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": parent_id,
                    "status": status,
                    "spaceId": space_id.to_string(),
                })),
            )
            .mount(server)
            .await;
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/spaces/{space_id}"
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"id": space_id.to_string(), "key": space_key}),
                ),
            )
            // A test's own mock of the space wins.
            .with_priority(10)
            .mount(server)
            .await;
        return;
    }
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/rest/api/content/{parent_id}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": parent_id,
                "type": kind,
                "status": status,
                "space": {"id": space_id, "key": space_key},
            })),
        )
        .mount(server)
        .await;
}

/// The space every folder of [`mount_folder`] and [`mount_folder_space`] is
/// in: key `ENG`, ID `98765`.
pub(crate) const FOLDER_SPACE_ID: &str = "98765";

/// The query parameter the search for the folders holding a title is told
/// apart by, and a part of its value.
pub(crate) const FOLDER_TITLE_SEARCH: (&str, &str) = ("cql", "type=folder and space=");

/// Mocks the CQL search for the folders of a space that hold a title, to
/// answer with `results` (v1 content entries: `id`, `type`, `title`,
/// `status`), and the v2 read of each folder found, which agrees with the
/// search unless a test mounts its own. It takes precedence over the empty
/// answer of [`mount_folder_space`].
pub(crate) async fn mount_folder_titles(server: &wiremock::MockServer, results: serde_json::Value) {
    for entry in results.as_array().unwrap() {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(format!(
                "/wiki/api/v2/folders/{}",
                entry["id"].as_str().unwrap()
            )))
            .respond_with(
                wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                    "id": entry["id"],
                    "title": entry["title"],
                    "status": entry["status"],
                    "spaceId": FOLDER_SPACE_ID,
                })),
            )
            .with_priority(10)
            .mount(server)
            .await;
    }
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
        .and(wiremock::matchers::query_param_contains(
            FOLDER_TITLE_SEARCH.0,
            FOLDER_TITLE_SEARCH.1,
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": results})),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// Mocks the lookups of space `ENG` (ID [`FOLDER_SPACE_ID`]): its ID by key,
/// and its key by ID. The search for the folders holding a title finds none.
pub(crate) async fn mount_folder_space(server: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/rest/api/content/search"))
        .and(wiremock::matchers::query_param_contains(
            FOLDER_TITLE_SEARCH.0,
            FOLDER_TITLE_SEARCH.1,
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": []})),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/api/v2/spaces"))
        .and(wiremock::matchers::query_param("keys", "ENG"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(
                serde_json::json!({"results": [{"id": FOLDER_SPACE_ID, "key": "ENG"}]}),
            ),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{FOLDER_SPACE_ID}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": FOLDER_SPACE_ID, "key": "ENG"})),
        )
        .mount(server)
        .await;
}

/// A folder `id` titled `Plans` in `status`, under page `100` of space `ENG`,
/// as the v2 folder API returns it.
pub(crate) fn folder_json(id: &str, status: &str) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "type": "folder",
        "title": "Plans",
        "status": status,
        "spaceId": FOLDER_SPACE_ID,
        "parentId": "100",
        "parentType": "page",
        "_links": {"webui": format!("/spaces/ENG/folder/{id}")},
    })
}

/// Mocks a site holding folder `id` ([`folder_json`]) in `status`: its read,
/// its ancestors (page `100`), and the space lookups of
/// [`mount_folder_space`].
pub(crate) async fn mount_folder(server: &wiremock::MockServer, id: &str, status: &str) {
    mount_folder_space(server).await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/folders/{id}"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(folder_json(id, status)))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/folders/{id}/ancestors"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": [{"id": "100", "type": "page"}]})),
        )
        .mount(server)
        .await;
}

/// Folder `id` ([`folder_json`]) in the trash at version 3, as the v2 folder
/// API returns it: a trashed folder has no parent.
pub(crate) fn trashed_folder_json(id: &str) -> serde_json::Value {
    let mut folder = folder_json(id, "trashed");
    let fields = folder.as_object_mut().unwrap();
    fields.remove("parentId");
    fields.remove("parentType");
    fields.insert("version".to_string(), serde_json::json!({"number": 3}));
    folder
}

/// Mocks a site where folder `id` is in the trash ([`trashed_folder_json`])
/// and a restore of it succeeds: the first `reads` reads find it trashed,
/// later ones current under page `200`, the space's home page; the v1 `PUT`
/// that restores it answers 200. With [`mount_folder_space`]'s lookups, so
/// no folder holds its title.
pub(crate) async fn mount_folder_restore(server: &wiremock::MockServer, id: &str, reads: u64) {
    mount_folder_space(server).await;
    let path = format!("/wiki/api/v2/folders/{id}");
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(path.as_str()))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(trashed_folder_json(id)))
        .up_to_n_times(reads)
        .with_priority(1)
        .mount(server)
        .await;
    let mut restored = folder_json(id, "current");
    restored["parentId"] = serde_json::json!("200");
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(path.as_str()))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(restored))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path(format!(
            "/wiki/rest/api/content/{id}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": id, "status": "current"})),
        )
        .mount(server)
        .await;
}

/// Gives the space of [`mount_folder_space`] home page `200`, whose direct
/// children are `children`.
pub(crate) async fn mount_home_page(server: &wiremock::MockServer, children: serde_json::Value) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{FOLDER_SPACE_ID}"
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            serde_json::json!({"id": FOLDER_SPACE_ID, "key": "ENG", "homepageId": "200"}),
        ))
        .with_priority(1)
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(HOME_PAGE_CHILDREN))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": children})),
        )
        .mount(server)
        .await;
}

/// The path listing the direct children of [`mount_home_page`]'s home page.
pub(crate) const HOME_PAGE_CHILDREN: &str = "/wiki/api/v2/pages/200/direct-children";

/// The bodies of the `PUT`s `server` received, in order.
pub(crate) async fn put_bodies(server: &wiremock::MockServer) -> Vec<serde_json::Value> {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|r| r.method.as_str() == "PUT")
        .map(|r| r.body_json().unwrap())
        .collect()
}

/// The `export_view` HTML of a page with an include and a Jira issues macro,
/// shaped as Confluence renders them (issue #448).
pub(crate) const RENDERED_MACRO_HTML: &str = r#"<style type='text/css'>/*<![CDATA[*/
div.toc ul {list-style: disc;}
/*]]>*/</style><div class='toc-macro'><ul class='toc-indentation'>
<li><a href='#Page-Included'>Included</a></li></ul></div>
<h1 id="Page-Included">Included</h1>
<p>Text from the included page.</p>
<div id="refresh-module-1" class="confluence-jim-macro refresh-module-id jira-table " >
  <p>
    <div id="jira-issues-1" class="jira-issues">
      <table class="aui"><tbody>
        <tr></tr>
        <tr><th><span>Key</span></th><th><span>Summary</span></th><th><span>Status</span></th></tr>
        <tr class="rowNormal">
          <td nowrap="true">
              <a href="https://example.atlassian.net/browse/PROJ-123">PROJ-123</a>
          </td>
          <td>
              <a href="https://example.atlassian.net/browse/PROJ-123">
                  An issue the macro lists
              </a>
          </td>
          <td><span class="aui-lozenge">
              To Do
          </span></td>
        </tr>
      </tbody></table>
    </div>
  </p>
</div>
<script>window.tracked = true;</script>"#;

/// Mounts `content_type` content 12345 and its space, answering the rendered
/// read (`body-format=export_view`, at `version` if one is given) with `html`.
pub(crate) async fn mount_rendered(
    server: &wiremock::MockServer,
    content_type: crate::atlassian::confluence_types::ConfluenceContentType,
    version: Option<u32>,
    html: &str,
) {
    use wiremock::matchers::{method, path, query_param, query_param_is_missing};
    let content = wiremock::Mock::given(method("GET"))
        .and(path(format!(
            "/wiki/api/v2/{}/12345",
            content_type.collection()
        )))
        .and(query_param("body-format", "export_view"));
    let content = match version {
        Some(version) => content.and(query_param("version", version.to_string())),
        None => content.and(query_param_is_missing("version")),
    };
    content
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345",
                "title": "Rendered Page",
                "status": "current",
                "spaceId": "98",
                "parentId": "100",
                "version": {"number": version.unwrap_or(4)},
                "body": {"export_view": {"representation": "export_view", "value": html}}
            })),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(method("GET"))
        .and(path("/wiki/api/v2/spaces/98"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "SPACE"})),
        )
        .mount(server)
        .await;
}

/// Asserts that `document`, the rendered view of [`RENDERED_MACRO_HTML`],
/// holds the output of its macros and nothing of its scripts and styles.
#[track_caller]
pub(crate) fn assert_rendered_macros(document: &str) {
    for wanted in [
        "type: confluence-rendered",
        "read_only: true",
        "<!-- jiraiya:rendered-read-only",
        "- Included\n",
        "Text from the included page.",
        "| Key | Summary | Status |",
        "[PROJ-123](https://example.atlassian.net/browse/PROJ-123)",
        "An issue the macro lists",
        "To Do",
    ] {
        assert!(document.contains(wanted), "{wanted:?} not in:\n{document}");
    }
    for unwanted in ["list-style", "tracked", "<div", "<table"] {
        assert!(!document.contains(unwanted), "{unwanted:?} in:\n{document}");
    }
}

/// The span Confluence leaves a single-issue Jira macro as in the
/// `export_view` of a page: the link to issue `key` on `site`, and nothing of
/// the issue (issue rust-works/jiraiya#569).
pub(crate) fn browser_issue_macro(site: &str, key: &str) -> String {
    format!(
        "<span class=\"confluence-jim-macro jira-issue\" data-jira-key=\"{key}\">\n\
         <a href=\"{site}/browse/{key}?src=confmacro\" class=\"jira-issue-key\">{key}</a>\n\
         </span>"
    )
}

/// The empty tree Confluence leaves a page tree macro as in the `export_view`
/// of a page, with the inputs that say its root and order.
pub(crate) fn browser_tree_macro(root: &str, sort: &str, reverse: bool) -> String {
    format!(
        "<div class=\"plugin_pagetree\"><ul></ul><fieldset class=\"hidden\">\
         <input type=\"hidden\" name=\"treeRequestId\" value=\"/wiki/plugins/pagetree/\
         naturalchildren.action?excerpt=false&amp;sort={sort}&amp;reverse={reverse}\">\
         <input type=\"hidden\" name=\"noRoot\" value=\"false\">\
         <input type=\"hidden\" name=\"rootPageId\" value=\"{root}\">\
         <fieldset><input type=\"hidden\" name=\"ancestorId\" value=\"{root}\"></fieldset>\
         </fieldset></div>"
    )
}

/// Answers an `issue/bulkfetch` with `issues`, as `(key, summary, status)`.
pub(crate) async fn mount_issues(server: &wiremock::MockServer, issues: &[(&str, &str, &str)]) {
    let issues: Vec<serde_json::Value> = issues
        .iter()
        .enumerate()
        .map(|(at, (key, summary, status))| {
            serde_json::json!({
                "id": (10_000 + at).to_string(),
                "key": key,
                "fields": {"summary": summary, "status": {"id": "1", "name": status}}
            })
        })
        .collect();
    let answer = move |request: &wiremock::Request| {
        let body: serde_json::Value = request.body_json().unwrap();
        let asked: Vec<String> = serde_json::from_value(body["issueIdsOrKeys"].clone()).unwrap();
        // Jira returns a moved issue for its old key, so one nothing else
        // answers gets whatever is left.
        let named = |issue: &&serde_json::Value| {
            asked
                .iter()
                .any(|key| issue["key"].as_str().unwrap().eq_ignore_ascii_case(key))
        };
        let moved = |issue: &&serde_json::Value| issue["key"].as_str().unwrap().starts_with("NEW-");
        let returned: Vec<&serde_json::Value> = issues
            .iter()
            .filter(|issue| named(issue) || moved(issue))
            .collect();
        wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"issues": returned}))
    };
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
        .respond_with(answer)
        .mount(server)
        .await;
}

/// An entry of a descendants listing.
pub(crate) fn descendant(
    id: &str,
    title: &str,
    parent: &str,
    depth: u32,
    position: i64,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "title": title, "type": "page", "status": "current",
        "parentId": parent, "depth": depth, "childPosition": position
    })
}

/// Lists `entries` as what is below page `root`.
pub(crate) async fn mount_descendants(
    server: &wiremock::MockServer,
    root: &str,
    entries: Vec<serde_json::Value>,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/pages/{root}/descendants"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"results": entries, "_links": {}})),
        )
        .mount(server)
        .await;
}

/// Mounts `content_type` content 12345 whose rendered view holds a Jira issue
/// macro and a page tree macro left to the browser, and what answers the
/// lookups of both (issue rust-works/jiraiya#569).
pub(crate) async fn mount_browser_macros(
    server: &wiremock::MockServer,
    content_type: crate::atlassian::confluence_types::ConfluenceContentType,
) {
    let html = format!(
        "<p>{}</p>{}",
        browser_issue_macro(&server.uri(), "PROJ-1"),
        browser_tree_macro("100", "position", false)
    );
    mount_rendered(server, content_type, None, &html).await;
    mount_issues(server, &[("PROJ-1", "Fix the login", "In Progress")]).await;
    mount_descendants(server, "100", vec![descendant("101", "Child", "100", 1, 1)]).await;
}

/// Asserts that `document`, the rendered view of [`mount_browser_macros`],
/// holds what jiraiya filled in.
#[track_caller]
pub(crate) fn assert_filled_macros(document: &str) {
    for wanted in [
        "type: confluence-rendered",
        "<!-- jiraiya:rendered-read-only",
        "(jiraiya added from Jira: Fix the login; status In Progress)",
        "(page tree: the pages below page 100, listed by jiraiya)",
        "- [Child](",
        "/wiki/pages/viewpage.action?pageId=101)",
    ] {
        assert!(document.contains(wanted), "{wanted:?} not in:\n{document}");
    }
}

/// A body with an `Install` and a `Usage` section, for the section edits of
/// issue #444.
pub(crate) fn sectioned_body() -> serde_json::Value {
    serde_json::json!({"version": 1, "type": "doc", "content": [
        {"type": "heading", "attrs": {"level": 2}, "content": [
            {"type": "text", "text": "Install"}]},
        {"type": "paragraph", "content": [{"type": "text", "text": "Run it."}]},
        {"type": "heading", "attrs": {"level": 2}, "content": [
            {"type": "text", "text": "Usage"}]},
        {"type": "paragraph", "content": [{"type": "text", "text": "Call it."}]}
    ]})
}

/// Serves `content_type` content `id` at version 3 with
/// [`sectioned_body`], in space ENG, and accepts its update.
pub(crate) async fn mount_sectioned_content(
    server: &wiremock::MockServer,
    content_type: crate::atlassian::confluence_types::ConfluenceContentType,
    id: &str,
) {
    let path = format!("/wiki/api/v2/{}/{id}", content_type.collection());
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(path.as_str()))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "title": "Plan", "status": "current", "spaceId": "1",
                "version": {"number": 3},
                "body": {"atlas_doc_format": {"value": sectioned_body().to_string()}}
            })),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path(path.as_str()))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({})))
        .mount(server)
        .await;
}

/// Answers an update of content `id` of `collection` as Confluence does one it
/// made no new version for: with the version it holds, ahead of any other mock
/// of the update (issue rust-works/jiraiya#596).
pub(crate) async fn mount_kept_version(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    version: u32,
) {
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/{collection}/{id}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": id, "version": {"number": version}})),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// A body as one was stored before an `attachment:` image was refused: the
/// external image `attachment:a.png` (issue rust-works/jiraiya#915), then the
/// sections of [`sectioned_body`].
pub(crate) fn broken_image_body() -> serde_json::Value {
    let image = crate::atlassian::convert::markdown_to_adf("![a](attachment:a.png)\n").unwrap();
    let mut body = sectioned_body();
    let image = serde_json::to_value(&image.content[0]).unwrap();
    body["content"].as_array_mut().unwrap().insert(0, image);
    body
}

/// A document the ADF schema refuses for one thing alone, an `expand` in a
/// `panel` (issue rust-works/jiraiya#914), after a paragraph of `text`.
pub(crate) fn expand_in_panel_body(text: &str) -> serde_json::Value {
    let mut body = paragraph_body(text);
    body["content"]
        .as_array_mut()
        .unwrap()
        .push(serde_json::json!({
            "type": "panel", "attrs": {"panelType": "info"}, "content": [
                {"type": "paragraph", "content": [{"type": "text", "text": "In"}]},
                {"type": "expand", "attrs": {"title": "More"}, "content": [
                    {"type": "paragraph", "content": [{"type": "text", "text": "x"}]}
                ]}
            ]
        }));
    body
}

/// A body of one task list and one decision list: with `""` as the `localId`
/// of each node, or with none, which Jira refuses (issue #939).
pub(crate) fn task_and_decision_body(local_ids: bool) -> serde_json::Value {
    let node = |kind: &str, mut attrs: serde_json::Value, content: serde_json::Value| {
        if local_ids {
            attrs["localId"] = serde_json::json!("");
        }
        let mut node = serde_json::json!({"type": kind, "content": [content]});
        if attrs.as_object().is_some_and(|attrs| !attrs.is_empty()) {
            node["attrs"] = attrs;
        }
        node
    };
    let text = serde_json::json!({"type": "text", "text": "a"});
    let task = node(
        "taskItem",
        serde_json::json!({"state": "TODO"}),
        text.clone(),
    );
    let decision = node(
        "decisionItem",
        serde_json::json!({"state": "DECIDED"}),
        text,
    );
    serde_json::json!({"version": 1, "type": "doc", "content": [
        node("taskList", serde_json::json!({}), task),
        node("decisionList", serde_json::json!({}), decision),
    ]})
}

/// A body holding one paragraph of `text`.
pub(crate) fn paragraph_body(text: &str) -> serde_json::Value {
    serde_json::json!({"version": 1, "type": "doc", "content": [
        {"type": "paragraph", "content": [{"type": "text", "text": text}]}
    ]})
}

/// Serves the Confluence editor's draft of content `id` of `collection`
/// (`pages` or `blogposts`), titled `title` and holding `body`, ahead of any
/// mock of the content itself (issue rust-works/jiraiya#485).
pub(crate) async fn mount_editor_draft(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    title: &str,
    body: &serde_json::Value,
) {
    let always = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(true));
    mount_editor_draft_once(server, collection, id, title, body, &always).await;
}

/// [`mount_editor_draft`] for a draft saved while a command runs: it is served
/// once `saved` is set (issue rust-works/jiraiya#555).
pub(crate) async fn mount_editor_draft_once(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    title: &str,
    body: &serde_json::Value,
    saved: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let saved = std::sync::Arc::clone(saved);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(move |_: &wiremock::Request| saved.load(std::sync::atomic::Ordering::SeqCst))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/{collection}/{id}"
        )))
        .and(wiremock::matchers::query_param("get-draft", "true"))
        .and(wiremock::matchers::query_param(
            "body-format",
            "atlas_doc_format",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "title": title, "status": "draft", "spaceId": "1",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": body.to_string()}}
            })),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// Serves page `12345` at `version`, once `published` is set, in place of the
/// page already mocked: as published while a command runs. The editor's draft
/// is left as mocked.
pub(crate) async fn mount_page_published_once(
    server: &wiremock::MockServer,
    space_id: &str,
    version: u32,
    published: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let published = std::sync::Arc::clone(published);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(move |_: &wiremock::Request| published.load(std::sync::atomic::Ordering::SeqCst))
        .and(wiremock::matchers::path("/wiki/api/v2/pages/12345"))
        .and(wiremock::matchers::query_param_is_missing("get-draft"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "12345", "title": "Published since", "status": "current",
                "spaceId": space_id,
                "version": {"number": version},
                "body": {"atlas_doc_format": {"value": paragraph_body("Later.").to_string()}}
            })),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// The v2 read of content `id` of space `space_id`: in `status` at `version`,
/// titled `title` and holding `body`.
pub(crate) fn content_answer(
    id: &str,
    space_id: &str,
    (status, version): (&str, u32),
    title: &str,
    body: &serde_json::Value,
) -> serde_json::Value {
    serde_json::json!({
        "id": id, "title": title, "status": status, "spaceId": space_id,
        "version": {"number": version},
        "body": {"atlas_doc_format": {"value": body.to_string()}}
    })
}

/// `answer`, a v2 read of content such as [`content_answer`], as a live doc's
/// (rust-works/jiraiya#736).
pub(crate) fn as_live_doc(mut answer: serde_json::Value) -> serde_json::Value {
    answer["subtype"] = serde_json::json!("live");
    answer
}

/// Serves content `id` of `collection` as `content` once `changed` is set, in
/// place of what is already mocked: changed while a command runs
/// (rust-works/jiraiya#663).
pub(crate) async fn mount_content_changed_once(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    content: serde_json::Value,
    changed: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let changed = std::sync::Arc::clone(changed);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(move |_: &wiremock::Request| changed.load(std::sync::atomic::Ordering::SeqCst))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/{collection}/{id}"
        )))
        .and(wiremock::matchers::query_param_is_missing("get-draft"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(content))
        .with_priority(1)
        .mount(server)
        .await;
}

/// Lists `holder` among the content of space `space_id` that holds a title
/// (`collection` is `pages` or `blogposts`) once `taken` is set: a title taken
/// while a command runs.
pub(crate) async fn mount_title_taken_once(
    server: &wiremock::MockServer,
    collection: &str,
    space_id: &str,
    holder: serde_json::Value,
    taken: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let taken = std::sync::Arc::clone(taken);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(move |_: &wiremock::Request| taken.load(std::sync::atomic::Ordering::SeqCst))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/spaces/{space_id}/{collection}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({ "results": [holder] })),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// Serves content `id` of `collection` as it is once `added` is set, in place
/// of what is already mocked: given inline comment 101 while a command runs.
/// It keeps its `title`, space and `version`, and `body` gains a paragraph
/// "rollout plan" bearing the comment's mark, which the editor's draft holds
/// without it. The comment is listed, open (rust-works/jiraiya#651).
pub(crate) async fn mount_comment_added_once(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    (title, space_id, version): (&str, &str, u32),
    body: &serde_json::Value,
    added: &std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let mut draft = body.clone();
    let mut published = body.clone();
    let text = serde_json::json!({"type": "text", "text": "rollout plan"});
    let mut marked = text.clone();
    marked["marks"] = serde_json::json!([
        {"type": "annotation", "attrs": {"id": "m", "annotationType": "inlineComment"}}
    ]);
    for (doc, text) in [(&mut draft, text), (&mut published, marked)] {
        doc["content"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({"type": "paragraph", "content": [text]}));
    }
    mount_editor_draft_once(server, collection, id, title, &draft, added).await;
    let content = serde_json::json!({
        "id": id, "title": title, "status": "current", "spaceId": space_id,
        "version": {"number": version},
        "body": {"atlas_doc_format": {"value": published.to_string()}}
    });
    let comments = serde_json::json!({"results": [{
        "id": "101", "resolutionStatus": "open",
        "version": {"authorId": "someone", "createdAt": "2026-01-01T00:00:00Z"},
        "properties": {"inlineMarkerRef": "m", "inlineOriginalSelection": "rollout plan"}
    }]});
    for (route, answer) in [
        (format!("/wiki/api/v2/{collection}/{id}"), content),
        (
            format!("/wiki/api/v2/{collection}/{id}/inline-comments"),
            comments,
        ),
    ] {
        let added = std::sync::Arc::clone(added);
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(move |_: &wiremock::Request| added.load(std::sync::atomic::Ordering::SeqCst))
            .and(wiremock::matchers::path(route))
            .and(wiremock::matchers::query_param_is_missing("get-draft"))
            .and(wiremock::matchers::query_param_is_missing("version"))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(answer))
            .with_priority(1)
            .mount(server)
            .await;
    }
}

/// The number of inline-comment listings `server` was asked for.
pub(crate) async fn comment_listing_count(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| request.url.path().ends_with("/inline-comments"))
        .count()
}

/// The number of times `server` was asked for an editor draft.
pub(crate) async fn draft_reads(server: &wiremock::MockServer) -> usize {
    server
        .received_requests()
        .await
        .unwrap()
        .iter()
        .filter(|request| {
            request
                .url
                .query()
                .is_some_and(|query| query.contains("get-draft=true"))
        })
        .count()
}

/// Standard input holding an answer to a prompt, setting `asked` once it is
/// read: what happens in between happens while the prompt waits. Read it
/// through a [`std::io::BufReader`], as standard input is.
pub(crate) struct Answer {
    input: std::io::Cursor<Vec<u8>>,
    asked: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Answer {
    pub(crate) fn reader(
        line: &str,
        asked: &std::sync::Arc<std::sync::atomic::AtomicBool>,
    ) -> std::io::BufReader<Self> {
        std::io::BufReader::new(Self {
            input: std::io::Cursor::new(line.as_bytes().to_vec()),
            asked: std::sync::Arc::clone(asked),
        })
    }
}

impl std::io::Read for Answer {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.asked.store(true, std::sync::atomic::Ordering::SeqCst);
        std::io::Read::read(&mut self.input, buf)
    }
}

/// Serves issue PROJ-1 with [`sectioned_body`] as its description, and
/// accepts its update.
pub(crate) async fn mount_sectioned_issue(server: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"key": "PROJ-1", "fields": {
                "summary": "S", "description": sectioned_body()}})),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("PUT"))
        .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
        .respond_with(wiremock::ResponseTemplate::new(204))
        .mount(server)
        .await;
}

/// Mocks the read of page `id` that precedes its deletion, answering that the
/// page's status is `status`.
pub(crate) async fn mount_page_status(server: &wiremock::MockServer, id: &str, status: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!("/wiki/api/v2/pages/{id}")))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"id": id, "status": status})),
        )
        .mount(server)
        .await;
}

/// Serves content `id` of `collection` (`pages` or `blogposts`) titled `Plan`,
/// under page `7`, with `status` and the paragraph `Published.`, as the reads
/// of a status change or an archive see it (rust-works/jiraiya#463).
pub(crate) async fn mount_state_page(
    server: &wiremock::MockServer,
    collection: &str,
    id: &str,
    status: &str,
) {
    mount_delete_target(
        server,
        &format!("/wiki/api/v2/{collection}/{id}"),
        serde_json::json!({
            "id": id, "title": "Plan", "status": status, "spaceId": "1",
            "version": {"number": 4}, "parentId": "7", "parentType": "page",
            "body": {"atlas_doc_format": {"value": paragraph_body("Published.").to_string()}}
        }),
    )
    .await;
}

/// Serves the current pages `children` as those directly under page `id`.
pub(crate) async fn mount_children(server: &wiremock::MockServer, id: &str, children: &[&str]) {
    let results: Vec<_> = children
        .iter()
        .map(|child| {
            serde_json::json!({
                "id": child, "title": format!("Child {child}"), "type": "page",
                "status": "current"
            })
        })
        .collect();
    mount_delete_target(
        server,
        &format!("/wiki/api/v2/pages/{id}/direct-children"),
        serde_json::json!({"results": results}),
    )
    .await;
}

/// Answers the read of the status of content `id` with `state`, or with no
/// status when it is null.
pub(crate) async fn mount_content_state(
    server: &wiremock::MockServer,
    id: &str,
    state: serde_json::Value,
) {
    mount_delete_target(
        server,
        &format!("/wiki/rest/api/content/{id}/state"),
        serde_json::json!({"contentState": state, "lastUpdated": "2026-01-02T03:04:05.000Z"}),
    )
    .await;
}

/// The status `In progress`, as Confluence sends one.
pub(crate) fn in_progress_state() -> serde_json::Value {
    serde_json::json!({"id": 11, "name": "In progress", "color": "#2684ff"})
}

/// Serves the statuses available on content `id`: the space's `In progress`
/// (11) and `Verified` (12), and the custom `Verified` (21, another colour)
/// and `Parked` (22).
pub(crate) async fn mount_available_states(server: &wiremock::MockServer, id: &str) {
    mount_delete_target(
        server,
        &format!("/wiki/rest/api/content/{id}/state/available"),
        serde_json::json!({
            "spaceContentStates": [
                in_progress_state(),
                {"id": 12, "name": "Verified", "color": "#1d7afc"}
            ],
            "customContentStates": [
                {"id": 21, "name": "Verified", "color": "#57d9a3"},
                {"id": 22, "name": "Parked", "color": "#ffc400"}
            ]
        }),
    )
    .await;
}

/// The method, path and query of every request `server` got, in order.
pub(crate) async fn sent_requests(server: &wiremock::MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|request| {
            let query = request
                .url
                .query()
                .map(|query| format!("?{query}"))
                .unwrap_or_default();
            format!("{} {}{query}", request.method, request.url.path())
        })
        .collect()
}

/// Answers `GET route` with `body`: the read of a delete's target that its
/// prompt and dry run make to name it (rust-works/jiraiya#490).
pub(crate) async fn mount_delete_target(
    server: &wiremock::MockServer,
    route: &str,
    body: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(route))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
        .mount(server)
        .await;
}

/// Answers the read of content `id` through its restrictions, naming it as
/// `content_type` content with no users or groups restricted
/// (rust-works/jiraiya#796).
pub(crate) async fn mount_restricted_content(
    server: &wiremock::MockServer,
    id: &str,
    content_type: &str,
) {
    mount_content_restrictions(server, id, content_type, (&[], &[]), (&[], &[])).await;
}

/// Answers the read of content `id` through its restrictions, naming it as
/// `content_type` content with the given `(users, groups)` for `read` and
/// `update`.
pub(crate) async fn mount_content_restrictions(
    server: &wiremock::MockServer,
    id: &str,
    content_type: &str,
    read: (&[&str], &[(&str, &str)]),
    update: (&[&str], &[(&str, &str)]),
) {
    let content = serde_json::json!({"type": content_type});
    let entry = |operation: &str, (users, groups): (&[&str], &[(&str, &str)])| {
        let users: Vec<_> = users
            .iter()
            .map(|account_id| serde_json::json!({"accountId": account_id}))
            .collect();
        let groups: Vec<_> = groups
            .iter()
            .map(|(gid, name)| serde_json::json!({"id": gid, "name": name}))
            .collect();
        serde_json::json!({
            "operation": operation,
            "content": content,
            "restrictions": {
                "user": {"results": users},
                "group": {"results": groups}
            }
        })
    };
    mount_delete_target(
        server,
        &format!("/wiki/rest/api/content/{id}/restriction"),
        serde_json::json!({"results": [
            entry("read", read),
            entry("update", update),
        ]}),
    )
    .await;
}

/// Answers `GET route` with `before` once, the read a delete's question is
/// asked from, and with `after` once, the read made after the answer: a target
/// that changed while the question waited (rust-works/jiraiya#728).
pub(crate) async fn mount_changed_target(
    server: &wiremock::MockServer,
    route: &str,
    before: serde_json::Value,
    after: serde_json::Value,
) {
    for body in [before, after] {
        wiremock::Mock::given(wiremock::matchers::method("GET"))
            .and(wiremock::matchers::path(route))
            .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
            .up_to_n_times(1)
            .expect(1)
            .mount(server)
            .await;
    }
}

/// Issue `key`, with ID `id`, as the bulk delete reads it, with the sub-tasks
/// given as `(ID, key)`.
pub(crate) fn issue_with_subtasks(
    id: &str,
    key: &str,
    subtasks: &[(&str, &str)],
) -> serde_json::Value {
    let subtasks: Vec<serde_json::Value> = subtasks
        .iter()
        .map(|(id, key)| serde_json::json!({"id": id, "key": key}))
        .collect();
    serde_json::json!({"id": id, "key": key, "fields": {"subtasks": subtasks}})
}

/// Answers the bulk delete's read of the issues `selected` and their sub-tasks
/// with `issues`, once (rust-works/jiraiya#692). A key it gives no issue for
/// is then read on its own, which an unmocked server answers 404.
pub(crate) async fn mount_delete_read(
    server: &wiremock::MockServer,
    selected: &[&str],
    issues: Vec<serde_json::Value>,
) {
    mount_delete_reads(server, selected, issues, 1).await;
}

/// [`mount_delete_read`], answered `times`: twice for a delete that a question
/// is answered `y` to (rust-works/jiraiya#727).
pub(crate) async fn mount_delete_reads(
    server: &wiremock::MockServer,
    selected: &[&str],
    issues: Vec<serde_json::Value>,
    times: u64,
) {
    mount_named_keys(server).await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
        .and(wiremock::matchers::body_json(serde_json::json!({
            "issueIdsOrKeys": selected,
            "fields": ["summary", "subtasks"],
        })))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"issues": issues})),
        )
        .expect(times)
        .mount(server)
        .await;
}

/// [`mount_delete_read`] where every issue of `selected` is read, the first
/// with the sub-tasks `subtasks`. A sub-task that is selected itself has the
/// ID its selected issue does.
pub(crate) async fn mount_delete_selection(
    server: &wiremock::MockServer,
    selected: &[&str],
    subtasks: &[&str],
) {
    mount_delete_selections(server, selected, subtasks, 1).await;
}

/// [`mount_delete_selection`], answered `times`, as [`mount_delete_reads`].
pub(crate) async fn mount_delete_selections(
    server: &wiremock::MockServer,
    selected: &[&str],
    subtasks: &[&str],
    times: u64,
) {
    let id = |key: &str| {
        selected
            .iter()
            .position(|k| *k == key)
            .map_or_else(|| format!("2{key}"), |n| format!("{}", 10000 + n))
    };
    let ids: Vec<String> = subtasks.iter().map(|k| id(k)).collect();
    let subtasks: Vec<(&str, &str)> = ids
        .iter()
        .map(String::as_str)
        .zip(subtasks.iter().copied())
        .collect();
    let issues = selected
        .iter()
        .enumerate()
        .map(|(n, key)| {
            let own: &[(&str, &str)] = if n == 0 { &subtasks } else { &[] };
            issue_with_subtasks(&id(key), key, own)
        })
        .collect();
    mount_delete_reads(server, selected, issues, times).await;
}

/// Matches the read a bulk selection makes of the keys it names.
pub(crate) struct NamesRead;

impl wiremock::Match for NamesRead {
    fn matches(&self, request: &wiremock::Request) -> bool {
        request
            .body_json::<serde_json::Value>()
            .is_ok_and(|body| body["fields"] == serde_json::json!(["summary"]))
    }
}

/// Answers the read a bulk selection makes of the keys it names
/// (rust-works/jiraiya#711): each stands for an issue of its own, under that
/// key in upper case. A test that names an issue by its ID mocks the read
/// itself.
pub(crate) async fn mount_named_keys(server: &wiremock::MockServer) {
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path("/rest/api/3/issue/bulkfetch"))
        .and(NamesRead)
        .respond_with(|request: &wiremock::Request| {
            let body: serde_json::Value = request.body_json().unwrap_or_default();
            let issues: Vec<serde_json::Value> = body["issueIdsOrKeys"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(serde_json::Value::as_str)
                .map(|name| {
                    let key = name.to_ascii_uppercase();
                    serde_json::json!({"id": format!("id-{key}"), "key": key, "fields": {}})
                })
                .collect();
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"issues": issues}))
        })
        // Above a mock that answers every bulk read. A test that names issues
        // itself gives its mock this priority and mounts it first.
        .with_priority(1)
        .mount(server)
        .await;
}

/// The methods and paths of every request `server` received other than a
/// `GET`: what a dry run must never send.
pub(crate) async fn writes_sent(server: &wiremock::MockServer) -> Vec<String> {
    server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .filter(|r| r.method.as_str() != "GET")
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect()
}

/// A site holding `content_type` content 777 in `status`.
pub(crate) async fn mount_content_in(
    server: &wiremock::MockServer,
    content_type: crate::atlassian::confluence_types::ConfluenceContentType,
    status: &str,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/{}/777",
            content_type.collection()
        )))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(
            serde_json::json!({
                "id": "777", "title": "Plan", "status": status, "spaceId": "1",
                "version": {"number": 1},
                "body": {"atlas_doc_format": {"value": "{\"type\":\"doc\",\"version\":1,\"content\":[]}"}}
            }),
        ))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/wiki/api/v2/spaces/1"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({"key": "ENG"})),
        )
        .mount(server)
        .await;
}

/// The hint a command gives, after the error's other lines, when `id` is
/// read as `asked` content but is the other type's, and `hint` is its
/// caller's spelling.
pub(crate) fn other_type_hint(
    id: &str,
    asked: crate::atlassian::confluence_types::ConfluenceContentType,
    hint: crate::atlassian::confluence_api::ContentTypeHint,
) -> String {
    let actual = asked.other();
    let advice = match actual {
        crate::atlassian::confluence_types::ConfluenceContentType::Page => hint.page,
        crate::atlassian::confluence_types::ConfluenceContentType::BlogPost => hint.blog_post,
    };
    format!(
        "{id} is a {}, not a {}: {advice}",
        actual.noun(),
        asked.noun()
    )
}

/// Mocks Confluence's answers when `id`, the other type's, is asked for as
/// `asked` content, as a test site gave them: the comment listings answer 400
/// "Invalid input", a new comment 404, any other request for it 404, and the
/// other type's read of it 200.
pub(crate) async fn mount_read_as_the_other_type(
    server: &wiremock::MockServer,
    id: &str,
    asked: crate::atlassian::confluence_types::ConfluenceContentType,
) {
    let actual = asked.other();
    let collection = asked.collection();
    let error = |status: u16, title: &str| {
        wiremock::ResponseTemplate::new(status).set_body_json(serde_json::json!({
            "errors": [{"status": status, "code": "NOT_FOUND", "title": title, "detail": null}]
        }))
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(format!(
            r"^/wiki/api/v2/{collection}/{id}/(footer|inline)-comments$"
        )))
        .respond_with(error(400, "Invalid input"))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(format!(
            r"^/wiki/api/v2/{collection}/{id}(/.*)?$"
        )))
        .respond_with(error(
            404,
            &format!("Cannot find a {} with id [{id}]", asked.as_str()),
        ))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("POST"))
        .and(wiremock::matchers::path_regex(
            r"^/wiki/api/v2/(footer|inline)-comments$",
        ))
        .respond_with(error(
            404,
            &format!(
                "Could not find container with id [{id}], type [{}], and status [current]",
                asked.as_str()
            ),
        ))
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/{}/{id}",
            actual.collection()
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id,
                "status": "current",
                "title": "Some content"
            })),
        )
        .mount(server)
        .await;
}

/// Asserts that `server` was asked once for `id` as the other type than
/// `asked`, last, and otherwise only for it as `asked` content or for comments.
pub(crate) async fn assert_other_type_probed(
    server: &wiremock::MockServer,
    id: &str,
    asked: crate::atlassian::confluence_types::ConfluenceContentType,
) {
    let requests: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    let probe = format!("GET /wiki/api/v2/{}/{id}", asked.other().collection());
    let as_asked = format!("/{}/", asked.collection());
    assert_eq!(requests.last(), Some(&probe), "{requests:?}");
    assert_eq!(
        requests.iter().filter(|r| **r == probe).count(),
        1,
        "{requests:?}"
    );
    assert!(
        requests
            .iter()
            .all(|r| *r == probe || r.contains(&as_asked) || r.contains("-comments")),
        "{requests:?}"
    );
}

/// Mocks Confluence's lookup of what content `id` is: `content_type`, or the
/// 404 for no content.
pub(crate) async fn mount_content_type(
    server: &wiremock::MockServer,
    id: &str,
    content_type: Option<&str>,
) {
    let response = match content_type {
        Some(content_type) => {
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "type": content_type, "status": "current", "title": "Some content"
            }))
        }
        None => wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
            "statusCode": 404, "message": format!("No content found with id : {id}")
        })),
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/rest/api/content/{id}"
        )))
        .and(wiremock::matchers::query_param("status", "any"))
        .respond_with(response)
        .mount(server)
        .await;
}

/// Mocks Confluence's answers when folder `id` is asked for as a page or blog
/// post, as a test site gave them: every read of it as either 404, the v2 read
/// of the folder, and the v1 lookup of its type.
pub(crate) async fn mount_read_as_folder(server: &wiremock::MockServer, id: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/wiki/api/v2/folders/{id}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": id, "status": "current", "spaceId": "98", "title": "Some content"
            })),
        )
        .mount(server)
        .await;
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(format!(
            r"^/wiki/api/v2/(pages|blogposts|custom-content)/{id}(/.*)?$"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(404).set_body_json(serde_json::json!({
                "errors": [{
                    "status": 404,
                    "code": "NOT_FOUND",
                    "title": format!("Cannot find a page with id [{id}]"),
                    "detail": null
                }]
            })),
        )
        .mount(server)
        .await;
    mount_content_type(server, id, Some("folder")).await;
}

/// Asserts that `server` was asked for content `id` as a folder `times` times,
/// the last of them last, and that nothing but reads was sent.
pub(crate) async fn assert_looked_up_as_folder(
    server: &wiremock::MockServer,
    id: &str,
    times: usize,
) {
    let requests: Vec<String> = server
        .received_requests()
        .await
        .unwrap_or_default()
        .iter()
        .map(|r| format!("{} {}", r.method, r.url.path()))
        .collect();
    let lookup = format!("GET /wiki/api/v2/folders/{id}");
    assert_eq!(requests.last(), Some(&lookup), "{requests:?}");
    assert_eq!(
        requests.iter().filter(|r| **r == lookup).count(),
        times,
        "{requests:?}"
    );
    assert!(
        requests.iter().all(|r| r.starts_with("GET ")),
        "{requests:?}"
    );
}

/// The issue type ID that [`mount_create_screen`] gives its issue type.
pub(crate) const CREATE_SCREEN_ISSUE_TYPE_ID: &str = "10001";

/// Mocks the components and versions project `PROJ` has, version `10` (`0.9`)
/// archived, and the read of the project of issue `PROJ-1`, so that an ID a
/// screen does not list is looked for among them (issue #576).
pub(crate) async fn mount_project_values(server: &wiremock::MockServer) {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, ResponseTemplate};

    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    // Ahead of any other read of the issue, whenever that is mounted.
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/PROJ-1"))
        .and(query_param("fields", "project"))
        .respond_with(ok(serde_json::json!({
            "id": "1", "key": "PROJ-1", "fields": {"project": {"key": "PROJ"}}
        })))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/PROJ/components"))
        .respond_with(ok(serde_json::json!([
            {"id": "20", "name": "Backend"},
            {"id": "21", "name": "API"},
            {"id": "22", "name": "Web"}
        ])))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/PROJ/versions"))
        .respond_with(ok(serde_json::json!([
            {"id": "10", "name": "0.9", "released": true, "archived": true},
            {"id": "11", "name": "1.0", "released": false, "archived": false},
            {"id": "12", "name": "2.0", "released": false, "archived": false}
        ])))
        .mount(server)
        .await;
}

/// Mocks what a bulk edit of Fix versions on `P-1` reads: the key, the fields
/// the issue can be bulk edited in, and the versions it holds there, one of
/// them the archived `0.9` (rust-works/jiraiya#754).
pub(crate) async fn mount_bulk_archived_holder(server: &wiremock::MockServer) {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, ResponseTemplate};

    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    // Ahead of the read that names the keys.
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/bulkfetch"))
        .and(body_json(serde_json::json!({
            "issueIdsOrKeys": ["P-1"], "fields": ["fixVersions"]
        })))
        .respond_with(ok(serde_json::json!({"issues": [
            {"id": "1", "key": "P-1", "fields": {"fixVersions": [
                {"id": "10", "name": "0.9", "archived": true}
            ]}}
        ]})))
        .with_priority(1)
        .mount(server)
        .await;
    mount_named_keys(server).await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/bulk/issues/fields"))
        .respond_with(ok(serde_json::json!({"fields": [
            {"id": "fixVersions", "name": "Fix versions", "type": "fixVersions"}
        ]})))
        .mount(server)
        .await;
}

/// Mocks the reads of the project of issue `P-1` and of that project's
/// versions, `10` (`0.9`) archived, for a bulk edit written by hand
/// (rust-works/jiraiya#760).
pub(crate) async fn mount_bulk_project_versions(server: &wiremock::MockServer) {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, ResponseTemplate};

    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/rest/api/3/issue/P-1"))
        .and(query_param("fields", "project"))
        .respond_with(ok(serde_json::json!({
            "id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}
        })))
        .with_priority(1)
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/api/3/project/P/versions"))
        .respond_with(ok(serde_json::json!([
            {"id": "10", "name": "0.9", "released": true, "archived": true},
            {"id": "11", "name": "1.0", "released": false, "archived": false}
        ])))
        .mount(server)
        .await;
}

/// Mocks what a bulk edit written by hand reads besides
/// [`mount_bulk_project_versions`] to check a version picker custom field,
/// `customfield_1`, and a removal from Affects versions, where `P-1` holds
/// nothing (rust-works/jiraiya#783, rust-works/jiraiya#784).
pub(crate) async fn mount_bulk_picker_and_unheld(server: &wiremock::MockServer) {
    use wiremock::matchers::{body_json, method, path};
    use wiremock::{Mock, ResponseTemplate};

    let ok = |body: serde_json::Value| ResponseTemplate::new(200).set_body_json(body);
    Mock::given(method("GET"))
        .and(path("/rest/api/3/field"))
        .respond_with(ok(serde_json::json!([
            {"id": "customfield_1", "name": "Target", "custom": true, "schema": {
                "type": "version",
                "custom": "com.atlassian.jira.plugin.system.customfieldtypes:version"
            }}
        ])))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/rest/api/3/issue/bulkfetch"))
        .and(body_json(serde_json::json!({
            "issueIdsOrKeys": ["P-1"], "fields": ["versions"]
        })))
        .respond_with(ok(serde_json::json!({"issues": [
            {"id": "1", "key": "P-1", "fields": {"versions": []}}
        ]})))
        .with_priority(1)
        .mount(server)
        .await;
}

/// The bulk edits written by hand that [`mount_bulk_picker_and_unheld`] has
/// refused, each with what its refusal says.
pub(crate) fn refused_picker_and_removal_edits() -> [(serde_json::Value, &'static str); 3] {
    [
        (
            serde_json::json!({"singleVersionPickerFields": [
                {"fieldId": "customfield_1", "version": {"versionId": "99"}}
            ]}),
            "Cannot change field \"Target\" (customfield_1) in a bulk edit: project P has no \
             version with the ID 99",
        ),
        (
            serde_json::json!({"multipleVersionPickerFields": [
                {"fieldId": "versions", "bulkEditMultiSelectFieldOption": "REMOVE_ALL",
                    "versions": [{"versionId": "10"}]}
            ]}),
            "Cannot clear field \"Affects versions\" (versions) in a bulk edit: the version \
             \"0.9\" (ID 10) is archived",
        ),
        (
            serde_json::json!({"multipleVersionPickerFields": [
                {"fieldId": "customfield_1", "bulkEditMultiSelectFieldOption": "REMOVE",
                    "versions": [{"versionId": "11"}]}
            ]}),
            "Cannot remove from field \"Target\" (customfield_1) with `REMOVE` in a bulk edit: \
             it picks a single version",
        ),
    ]
}

/// Mocks the read of issue `PROJ-1`, which has two components, a fix version
/// and an archived affected version, each as Jira gives one (issue #525).
pub(crate) async fn mount_issue_with_named_lists(server: &wiremock::MockServer) {
    let item = |kind: &str, id: &str, name: &str| {
        serde_json::json!({
            "self": format!("{}/rest/api/3/{kind}/{id}", server.uri()),
            "id": id,
            "name": name
        })
    };
    let mut archived = item("version", "10", "0.9");
    archived["archived"] = true.into();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "1",
                "key": "PROJ-1",
                "fields": {
                    "summary": "Original",
                    "issuetype": {"name": "Task"},
                    "labels": [],
                    "components": [
                        item("component", "20", "Backend"),
                        item("component", "21", "API")
                    ],
                    "fixVersions": [item("version", "11", "1.0")],
                    "versions": [archived]
                },
                "names": {
                    "components": "Components",
                    "fixVersions": "Fix versions",
                    "versions": "Affects versions"
                }
            })),
        )
        .mount(server)
        .await;
}

/// Mocks the read of issue `PROJ-1`, whose component, version, option, text
/// and label values are all text that YAML would read as a number or a boolean
/// if it were not quoted (issue #575).
pub(crate) async fn mount_issue_with_number_like_names(server: &wiremock::MockServer) {
    let item = |kind: &str, id: &str, name: &str| {
        serde_json::json!({
            "self": format!("{}/rest/api/3/{kind}/{id}", server.uri()),
            "id": id,
            "name": name
        })
    };
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/api/3/issue/PROJ-1"))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "1",
                "key": "PROJ-1",
                "fields": {
                    "summary": "2.10",
                    "issuetype": {"name": "Task"},
                    "labels": ["2.10", "0x10"],
                    "components": [
                        item("component", "30", "1.0"),
                        item("component", "31", "1e5")
                    ],
                    "fixVersions": [item("version", "210", "2.10")],
                    "customfield_30": item("version", "210", "2.10"),
                    "customfield_31": [{"value": "1.50"}, {"value": "True"}],
                    "customfield_32": "0o17",
                    "customfield_33": [".5", "+5", "null"]
                },
                "names": {
                    "components": "Components",
                    "fixVersions": "Fix versions",
                    "customfield_30": "Target version",
                    "customfield_31": "Flags",
                    "customfield_32": "Code",
                    "customfield_33": "Tags"
                }
            })),
        )
        .mount(server)
        .await;
}

/// The custom fields of [`mount_issue_with_number_like_names`] on a screen.
/// Beside each value it offers the one an unquoted spelling would turn it
/// into, such as `2.1` beside `2.10`.
pub(crate) fn number_like_names_screen() -> serde_json::Value {
    let custom = "com.atlassian.jira.plugin.system.customfieldtypes";
    let named = |options: &[(&str, &str)]| -> serde_json::Value {
        options
            .iter()
            .map(|(id, name)| serde_json::json!({"id": id, "name": name}))
            .collect()
    };
    let versions = named(&[("21", "2.1"), ("210", "2.10")]);
    serde_json::json!({
        "components": {"name": "Components",
            "schema": {"type": "array", "items": "component"},
            "allowedValues": named(&[("30", "1.0"), ("31", "1e5"), ("32", "100000.0")])},
        "fixVersions": {"name": "Fix versions",
            "schema": {"type": "array", "items": "version"},
            "allowedValues": &versions},
        "customfield_30": {"name": "Target version",
            "schema": {"type": "version", "custom": format!("{custom}:version")},
            "allowedValues": versions},
        "customfield_31": {"name": "Flags",
            "schema": {"type": "array", "items": "option",
                "custom": format!("{custom}:multicheckboxes")},
            "allowedValues": [
                {"value": "1.5"}, {"value": "1.50"}, {"value": "True"}, {"value": "true"}
            ]},
        "customfield_32": {"name": "Code",
            "schema": {"type": "string", "custom": format!("{custom}:textfield")}},
        "customfield_33": {"name": "Tags",
            "schema": {"type": "array", "items": "string",
                "custom": format!("{custom}:labels")}}
    })
}

/// The `fields` a write or create sends for the custom values of
/// [`mount_issue_with_number_like_names`], resolved on
/// [`number_like_names_screen`].
pub(crate) fn number_like_names_payload() -> serde_json::Value {
    serde_json::json!({
        "components": [{"id": "30"}, {"id": "31"}],
        "fixVersions": [{"id": "210"}],
        "customfield_30": {"id": "210"},
        "customfield_31": [{"value": "1.50"}, {"value": "True"}],
        "customfield_32": "0o17",
        "customfield_33": [".5", "+5", "null"]
    })
}

/// A screen with a number field `Points`, a text field `Code`, a list of
/// strings `Tags` and a rich-text field `Notes`.
pub(crate) fn typed_values_screen() -> serde_json::Value {
    let custom = "com.atlassian.jira.plugin.system.customfieldtypes";
    serde_json::json!({
        "customfield_1": {"name": "Points", "schema": {"type": "number"}},
        "customfield_10": {"name": "Code",
            "schema": {"type": "string", "custom": format!("{custom}:textfield")}},
        "customfield_11": {"name": "Tags",
            "schema": {"type": "array", "items": "string"}},
        "customfield_12": {"name": "Notes",
            "schema": {"type": "string", "custom": format!("{custom}:textarea")}}
    })
}

/// The Components, Fix versions and Affects versions fields of a screen, with
/// the values of [`mount_issue_with_named_lists`] and one more of each. The
/// archived version is left out, as Jira may.
pub(crate) fn named_lists_screen() -> serde_json::Value {
    let field = |name: &str, items: &str, allowed: serde_json::Value| {
        serde_json::json!({
            "name": name,
            "schema": {"type": "array", "items": items},
            "allowedValues": allowed
        })
    };
    let versions = serde_json::json!([{"id": "11", "name": "1.0"}, {"id": "12", "name": "2.0"}]);
    serde_json::json!({
        "components": field("Components", "component", serde_json::json!([
            {"id": "20", "name": "Backend"},
            {"id": "21", "name": "API"},
            {"id": "22", "name": "Web"}
        ])),
        "fixVersions": field("Fix versions", "version", versions.clone()),
        "versions": field("Affects versions", "version", versions)
    })
}

/// Mocks the two reads a Jira create screen comes from: project `project`
/// can create one issue type, `issue_type`, with ID
/// [`CREATE_SCREEN_ISSUE_TYPE_ID`], and its create screen has `fields`.
///
/// `fields` maps each field ID to the field's metadata; each field is sent
/// with its `fieldId`, as `GET /rest/api/3/issue/createmeta/{project}/issuetypes/{id}`
/// sends it.
pub(crate) async fn mount_create_screen(
    server: &wiremock::MockServer,
    project: &str,
    issue_type: &str,
    fields: serde_json::Value,
) {
    mount_create_screen_in(server, 3, project, issue_type, fields).await;
}

/// [`mount_create_screen`] for REST API version `api`: 3 on Jira Cloud, 2 on
/// Server and Data Center.
pub(crate) async fn mount_create_screen_in(
    server: &wiremock::MockServer,
    api: u8,
    project: &str,
    issue_type: &str,
    fields: serde_json::Value,
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/{api}/issue/createmeta/{project}/issuetypes"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": 1,
                "issueTypes": [
                    {"id": CREATE_SCREEN_ISSUE_TYPE_ID, "name": issue_type, "subtask": false}
                ]
            })),
        )
        .mount(server)
        .await;

    let fields: Vec<serde_json::Value> = fields
        .as_object()
        .expect("fields must be an object keyed by field ID")
        .iter()
        .map(|(id, field)| {
            let mut field = field.clone();
            field["fieldId"] = serde_json::Value::String(id.clone());
            field
        })
        .collect();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/{api}/issue/createmeta/{project}/issuetypes/{CREATE_SCREEN_ISSUE_TYPE_ID}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0,
                "maxResults": 100,
                "total": fields.len(),
                "fields": fields
            })),
        )
        .mount(server)
        .await;
}

/// Issue types as Jira lists them, each `(name, subtask, hierarchy level)`,
/// with IDs counting from `1`.
fn issue_types_json(types: &[(&str, bool, i32)]) -> Vec<serde_json::Value> {
    types
        .iter()
        .enumerate()
        .map(|(index, (name, subtask, level))| {
            serde_json::json!({
                "id": (index + 1).to_string(), "name": name, "subtask": subtask,
                "hierarchyLevel": level
            })
        })
        .collect()
}

/// An epic, two standard types and a sub-task type, for the hierarchy mocks.
pub(crate) const HIERARCHY_TYPES: [(&str, bool, i32); 4] = [
    ("Epic", false, 1),
    ("Task", false, 0),
    ("Story", false, 0),
    ("Sub-task", true, -1),
];

/// Mocks the issue types that can be created in `project`:
/// [`HIERARCHY_TYPES`], each with a create screen that requires nothing unless
/// a test mounts another.
pub(crate) async fn mount_issue_types(server: &wiremock::MockServer, project: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path_regex(format!(
            "^/rest/api/3/issue/createmeta/{project}/issuetypes/[0-9]+$"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"total": 0, "fields": []})),
        )
        .with_priority(250)
        .mount(server)
        .await;
    let types = issue_types_json(&HIERARCHY_TYPES);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/3/issue/createmeta/{project}/issuetypes"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "startAt": 0, "maxResults": 100, "total": types.len(), "issueTypes": types
            })),
        )
        .mount(server)
        .await;
}

/// Mocks the read of project `project`'s details, whose issue types are
/// [`HIERARCHY_TYPES`].
pub(crate) async fn mount_project_types(server: &wiremock::MockServer, project: &str) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/3/project/{project}"
        )))
        .and(wiremock::matchers::query_param(
            "expand",
            "description,lead,issueTypes",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "10000", "key": project, "name": project,
                "issueTypes": issue_types_json(&HIERARCHY_TYPES)
            })),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// Mocks the read of where issue `key` stands in the hierarchy: its type is
/// the one of [`HIERARCHY_TYPES`] named `issue_type`, and it has no parent.
pub(crate) async fn mount_issue_place(server: &wiremock::MockServer, key: &str, issue_type: &str) {
    mount_issue_place_under(server, key, issue_type, None).await;
}

/// As [`mount_issue_place`], for an issue whose parent, if any, is `parent`,
/// its key and ID.
pub(crate) async fn mount_issue_place_under(
    server: &wiremock::MockServer,
    key: &str,
    issue_type: &str,
    parent: Option<(&str, &str)>,
) {
    let (name, subtask, level) = HIERARCHY_TYPES
        .iter()
        .find(|(name, ..)| *name == issue_type)
        .expect("a type of HIERARCHY_TYPES");
    let project = key.rsplit_once('-').map_or(key, |(project, _)| project);
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!("/rest/api/3/issue/{key}")))
        .and(wiremock::matchers::query_param(
            "fields",
            "issuetype,project,parent",
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "key": key,
                "fields": {
                    "issuetype": {"name": name, "subtask": subtask, "hierarchyLevel": level},
                    "project": {"key": project},
                    "parent": parent.map(|(key, id)| serde_json::json!({"key": key, "id": id}))
                }
            })),
        )
        .with_priority(1)
        .mount(server)
        .await;
}

/// The project ID that [`mount_project_priorities`] gives its project.
pub(crate) const PRIORITIES_PROJECT_ID: &str = "10002";

/// Mocks the two reads a project's priorities come from: project `project`
/// has ID [`PRIORITIES_PROJECT_ID`], and its priority scheme has `names`.
pub(crate) async fn mount_project_priorities(
    server: &wiremock::MockServer,
    project: &str,
    names: &[&str],
) {
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path(format!(
            "/rest/api/3/project/{project}"
        )))
        .respond_with(
            wiremock::ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": PRIORITIES_PROJECT_ID, "key": project, "name": project
            })),
        )
        .mount(server)
        .await;
    let values: Vec<serde_json::Value> = names
        .iter()
        .enumerate()
        .map(|(i, name)| serde_json::json!({"id": (i + 1).to_string(), "name": name}))
        .collect();
    wiremock::Mock::given(wiremock::matchers::method("GET"))
        .and(wiremock::matchers::path("/rest/api/3/priority/search"))
        .and(wiremock::matchers::query_param(
            "projectId",
            PRIORITIES_PROJECT_ID,
        ))
        .respond_with(
            wiremock::ResponseTemplate::new(200)
                .set_body_json(serde_json::json!({"isLast": true, "values": values})),
        )
        .mount(server)
        .await;
}

/// Fails a test that reads an `ATLASSIAN_*` variable from the process
/// environment without holding [`HOME_ENV_MUTEX`]. It would read the
/// developer's own credentials, and reach their site with them, or whatever a
/// test running alongside has set (rust-works/jiraiya#879).
///
/// [`SystemEnv`](crate::utils::env::SystemEnv) calls it on every read, so a
/// test fails on any machine, whether or not anything is exported.
///
/// A Tokio worker thread never holds the lock, though the test that started it
/// may: there the lock need only be held by someone.
///
/// In a spawned task, such as the one an MCP server handles a request in, a
/// panic ends the task and not the test, which then waits for a reply that
/// never comes. There the process is aborted instead, ending the whole test
/// run, after the reason is written to standard error itself, which the test
/// harness does not capture.
///
/// # Panics
///
/// On such a read outside a spawned task.
pub(crate) fn check_env_read(key: &str) {
    remove_developer_vars();
    if !key.starts_with("ATLASSIAN_") || holds_env_lock() {
        return;
    }
    use std::io::Write as _;
    let thread = std::thread::current();
    let thread = thread.name().unwrap_or("unnamed");
    if thread.starts_with("tokio-") && HOME_ENV_MUTEX.is_locked() {
        return;
    }
    let message = format!(
        "a test read {key} from the process environment without holding the env lock, \
         so it can use the developer's credentials or another test's: inject the client \
         or the environment (a `run_*` seam, `dispatch`, `MapEnv`; STYLE-0028), or, \
         where neither can be, hold `AUTH_ENV_MUTEX` (`EnvGuard::take`)"
    );
    if tokio::task::try_id().is_some() {
        // Not `eprintln!`, which the test harness captures and an abort loses.
        let _ = writeln!(std::io::stderr(), "thread '{thread}': {message}"); // patchcov: coverage ignore-line reason="runs only in the child process of a test, which aborts before writing its coverage"
        std::process::abort(); // patchcov: coverage ignore-line reason="runs only in the child process of a test, which aborts before writing its coverage"
    }
    panic!("{message}");
}

/// `home` when it is one a test could have made, in the temporary directory or
/// in the crate's own `tmp`; else a directory that holds nothing.
///
/// A test that does not redirect `HOME` would otherwise read the developer's
/// own `~/.jiraiya/settings.json`, send the login saved there to the
/// developer's site, and rewrite the file when it refreshes an OAuth login.
pub(crate) fn sandboxed_home(home: std::path::PathBuf) -> std::path::PathBuf {
    let temp = std::env::temp_dir();
    let own = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp");
    if home.is_relative() || home.starts_with(&temp) || home.starts_with(own) {
        return home;
    }
    temp.join(format!("jiraiya-test-no-home-{}", std::process::id()))
}

/// Process-wide mutex serialising every test in the crate that mutates the
/// global `HOME` environment variable, or any credential env var whose
/// resolution depends on it (`dirs::home_dir()` /
/// `Settings::get_settings_path()`).
///
/// Every HOME-mutating test-support module (Atlassian, the
/// settings tests, …) aliases this **one** static
/// rather than declaring its own `Mutex<()>`. Independent per-module mutexes
/// provide no mutual exclusion against each other — each only serialises its
/// own module's tests — while `HOME` itself is shared process-wide state, so
/// two modules' tests can still interleave and race on it. That exact
/// pattern caused the flaky race fixed for Atlassian in issue #950, and
/// resurfaced as a cross-domain race (two domains' tests both mutating `HOME`
/// under their own independent mutex) in issue #1465.
///
/// A test that reads an `ATLASSIAN_*` variable from the process environment,
/// as one that loads credentials does, holds it too ([`check_env_read`]).
pub(crate) static HOME_ENV_MUTEX: EnvMutex = EnvMutex(std::sync::Mutex::new(()));

thread_local! {
    /// Whether this thread holds [`HOME_ENV_MUTEX`].
    static HOLDS_ENV_LOCK: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Whether the calling thread holds [`HOME_ENV_MUTEX`]. Another thread
/// holding it says nothing about what this one may read.
pub(crate) fn holds_env_lock() -> bool {
    HOLDS_ENV_LOCK.get()
}

/// A mutex that knows which thread holds it ([`holds_env_lock`]), locked as a
/// [`std::sync::Mutex`] is.
pub(crate) struct EnvMutex(std::sync::Mutex<()>);

/// [`EnvMutex`], held.
pub(crate) struct EnvLock {
    _guard: std::sync::MutexGuard<'static, ()>,
}

impl EnvLock {
    fn new(guard: std::sync::MutexGuard<'static, ()>) -> Self {
        remove_developer_vars();
        HOLDS_ENV_LOCK.set(true);
        Self { _guard: guard }
    }
}

impl Drop for EnvLock {
    fn drop(&mut self) {
        HOLDS_ENV_LOCK.set(false);
    }
}

/// Removes the developer's own `ATLASSIAN_*` and `JIRAIYA_*` variables from
/// the test process, once, before the lock is first taken or the environment
/// first read through [`SystemEnv`](crate::utils::env::SystemEnv), and so
/// before any test sets one of its own. A test would otherwise be merged with
/// whatever is exported: `ATLASSIAN_PAT` conflicts with its token, and
/// `JIRAIYA_INSTANCE` sends it to a real site.
fn remove_developer_vars() {
    static REMOVE: std::sync::Once = std::sync::Once::new();
    REMOVE.call_once(|| {
        for (name, _) in std::env::vars_os() {
            if is_developer_var(&name.to_string_lossy()) {
                std::env::remove_var(name);
            }
        }
    });
}

/// Whether `name` is a variable that chooses credentials, a site or how
/// jiraiya behaves. `JIRAIYA_TEST_*` are for the tests themselves.
pub(crate) fn is_developer_var(name: &str) -> bool {
    // In any case, as Windows reads them.
    let name = name.to_ascii_uppercase();
    (name.starts_with("ATLASSIAN_") || name.starts_with("JIRAIYA_"))
        && !name.starts_with("JIRAIYA_TEST_")
}

impl EnvMutex {
    pub(crate) fn lock(&'static self) -> std::sync::LockResult<EnvLock> {
        self.0
            .lock()
            .map(EnvLock::new)
            .map_err(|poisoned| std::sync::PoisonError::new(EnvLock::new(poisoned.into_inner())))
    }

    /// Whether any thread holds the mutex.
    pub(crate) fn is_locked(&self) -> bool {
        matches!(self.0.try_lock(), Err(std::sync::TryLockError::WouldBlock))
    }
}

/// The `HOME` that [`redirect_home`] replaced, and the empty directory now
/// standing in for it.
static HOME_REDIRECT: std::sync::Mutex<Option<(Option<std::ffi::OsString>, tempfile::TempDir)>> =
    std::sync::Mutex::new(None);

/// Points `HOME` at an empty directory until [`restore_home`], so that a test
/// that sets credentials in the process environment does not merge the
/// developer's own `~/.jiraiya/settings.json` into them: a login saved there
/// (an OAuth login, a PAT) would conflict with the token the test sets.
///
/// For the tests that already hold [`HOME_ENV_MUTEX`] (through
/// `AUTH_ENV_MUTEX`) and set `ATLASSIAN_*` themselves, where taking a
/// [`HomeGuard`] would deadlock. Calling it again before the restore does
/// nothing, and neither does a `HOME` that is already in the temporary
/// directory.
///
/// # Panics
///
/// When nobody holds [`HOME_ENV_MUTEX`], which would let another test read the
/// redirected `HOME`.
#[allow(clippy::unwrap_used)]
pub(crate) fn redirect_home() {
    assert!(
        HOME_ENV_MUTEX.is_locked(),
        "redirect_home needs HOME_ENV_MUTEX (AUTH_ENV_MUTEX) held"
    );
    let mut redirect = HOME_REDIRECT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // A test that already pointed `HOME` at a directory of its own (a
    // `HomeGuard`, `clear_credentials`) keeps it.
    let isolated = std::env::var_os("HOME").is_some_and(|home| {
        ISOLATED_HOME
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .as_ref()
            .is_some_and(|own| *own == home)
    });
    if redirect.is_none() && !isolated {
        let previous = std::env::var_os("HOME");
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        *redirect = Some((previous, home));
    }
}

/// The `HOME` a guard of its own has set, if one is live: [`redirect_home`]
/// leaves it alone.
static ISOLATED_HOME: std::sync::Mutex<Option<std::ffi::OsString>> = std::sync::Mutex::new(None);

/// Records the `HOME` a test guard has pointed at a directory of its own, or
/// that it no longer does (`None`). Call it with [`HOME_ENV_MUTEX`] held.
pub(crate) fn note_isolated_home(home: Option<&std::path::Path>) {
    *ISOLATED_HOME
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) =
        home.map(|path| path.as_os_str().to_owned());
}

/// Puts back the `HOME` that [`redirect_home`] replaced. Nothing to do when it
/// was not redirected.
pub(crate) fn restore_home() {
    assert!(
        HOME_ENV_MUTEX.is_locked(),
        "restore_home needs HOME_ENV_MUTEX (AUTH_ENV_MUTEX) held"
    );
    let mut redirect = HOME_REDIRECT
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if let Some((previous, _home)) = redirect.take() {
        match previous {
            Some(previous) => std::env::set_var("HOME", previous),
            None => std::env::remove_var("HOME"), // patchcov: coverage ignore-line reason="runs only if the test process started without HOME"
        }
    }
}

/// Points `HOME` at a fresh, empty directory for the life of the guard,
/// holding [`HOME_ENV_MUTEX`] and restoring the previous `HOME` on drop.
///
/// For tests of a path parameter that expands `~`. On Windows a test build
/// reads the home directory from `HOME` too (`utils::path::home_dir`).
pub(crate) struct HomeGuard {
    _lock: EnvLock,
    previous: Option<std::ffi::OsString>,
    /// Held so the directory lives as long as the guard; only [`Self::path`]
    /// (MCP tests) reads it.
    #[cfg_attr(
        not(feature = "mcp"),
        allow(dead_code, reason = "held to keep the directory alive")
    )]
    home: tempfile::TempDir,
}

impl HomeGuard {
    pub(crate) fn new() -> Self {
        let lock = HOME_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let previous = std::env::var_os("HOME");
        let home = tempfile::tempdir().unwrap();
        std::env::set_var("HOME", home.path());
        note_isolated_home(Some(home.path()));
        Self {
            _lock: lock,
            previous,
            home,
        }
    }

    /// The directory `HOME` points at. Only the MCP tests read it.
    #[cfg(feature = "mcp")]
    pub(crate) fn path(&self) -> &std::path::Path {
        self.home.path()
    }
}

impl Drop for HomeGuard {
    fn drop(&mut self) {
        note_isolated_home(None);
        match self.previous.take() {
            Some(previous) => std::env::set_var("HOME", previous),
            None => std::env::remove_var("HOME"), // patchcov: coverage ignore-line reason="runs only if the test process started without HOME; a test cannot unset it safely while other tests read it"
        }
    }
}

/// Thread-scoped log buffer backing [`capture_at`].
#[derive(Clone, Default)]
struct CaptureWriter(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);

impl std::io::Write for CaptureWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CaptureWriter {
    type Writer = Self;
    fn make_writer(&'a self) -> Self::Writer {
        self.clone()
    }
}

/// Keeps one extra dispatcher registered for the life of the process, so that
/// [`capture_at`] cannot lose events to a race.
///
/// `tracing-core` caches each callsite's interest. While only *one* dispatcher is
/// registered it recomputes that interest against the *calling thread's* default
/// instead of every registered dispatcher. In the parallel test binary that
/// lets a thread with no subscriber installed — the first to reach a callsite
/// while another thread's capture subscriber is the only one live — cache
/// "never" for it, and the capturing thread's event is then silently dropped:
/// a flake in the capturing test, and a macro line that reports uncovered. A
/// second, never-dropped registration keeps `tracing-core` on the path that
/// consults every live dispatcher. It is never installed as a default, so it
/// changes what no thread logs.
fn keep_every_dispatcher_consulted() {
    static KEEP: std::sync::OnceLock<tracing::Dispatch> = std::sync::OnceLock::new();
    KEEP.get_or_init(|| tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()));
}

/// Runs `f` under a thread-local subscriber that captures every event at
/// `level` or above, and returns everything it logged. `f` must be fully
/// synchronous on this thread. The one shared home for this capture
/// pattern (issue #1744); per-module `capture_info`/`capture_warnings`
/// helpers are thin aliases over it.
pub(crate) fn capture_at(level: tracing::Level, f: impl FnOnce()) -> String {
    keep_every_dispatcher_consulted();
    let writer = CaptureWriter::default();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(level)
        .with_ansi(false)
        .with_writer(writer.clone())
        .finish();
    tracing::subscriber::with_default(subscriber, f);
    let logs = String::from_utf8_lossy(&writer.0.lock().unwrap()).into_owned();
    logs
}

pub(crate) mod sprint_report {
    //! A site with a closed sprint 42 on board 3 (project `PROJ`) whose
    //! issues were committed, completed, added, removed and re-estimated.

    use serde_json::{json, Value};
    use wiremock::matchers::{body_partial_json, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    pub(crate) const START: &str = "2026-01-05T09:00:00.000Z";
    pub(crate) const COMPLETE: &str = "2026-01-19T09:00:00.000Z";
    const BEFORE: &str = "2026-01-01T09:00:00.000+0000";
    const DURING: &str = "2026-01-10T09:00:00.000+0000";

    pub(crate) async fn serve(server: &MockServer, verb: &str, at: &str, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    pub(crate) fn sprint(state: &str) -> Value {
        json!({"id": 42, "name": "Sprint 42", "state": state, "originBoardId": 3,
               "startDate": START, "completeDate": COMPLETE})
    }

    pub(crate) fn board_config() -> Value {
        json!({"id": 3, "name": "PROJ board", "type": "scrum",
               "columnConfig": {"columns": [
                   {"name": "To Do", "statuses": [{"id": "1"}]},
                   {"name": "Doing", "statuses": [{"id": "3"}]},
                   {"name": "Done", "statuses": [{"id": "10"}]}]},
               "estimation": {"type": "field",
                   "field": {"fieldId": "customfield_10016", "displayName": "Story Points"}}})
    }

    /// The reads that say how to read the sprint: the board, the statuses, the
    /// fields and the board's projects.
    pub(crate) async fn mount_setup(server: &MockServer) {
        serve(
            server,
            "GET",
            "/rest/agile/1.0/board/3/configuration",
            board_config(),
        )
        .await;
        serve(
            server,
            "GET",
            "/rest/api/3/status",
            json!([
                {"id": "1", "name": "To Do", "statusCategory": {"key": "new"}},
                {"id": "3", "name": "In Progress", "statusCategory": {"key": "indeterminate"}},
                {"id": "10", "name": "Done", "statusCategory": {"key": "done"}}
            ]),
        )
        .await;
        serve(
            server,
            "GET",
            "/rest/api/3/field",
            json!([
                {"id": "customfield_10020", "name": "Sprint", "custom": true,
                 "schema": {"type": "array",
                            "custom": "com.pyxis.greenhopper.jira:gh-sprint"}},
                {"id": "customfield_10016", "name": "Story Points", "custom": true,
                 "schema": {"type": "number"}},
                {"id": "timeoriginalestimate", "name": "Original estimate", "custom": false,
                 "schema": {"type": "number"}}
            ]),
        )
        .await;
        serve(
            server,
            "GET",
            "/rest/agile/1.0/board/3/project",
            json!({"values": [{"id": "10000", "key": "PROJ", "name": "Proj"}], "isLast": true}),
        )
        .await;
    }

    fn envelope(n: u32, status: (&str, &str), points: Option<f64>, sprints: &[u64]) -> Value {
        let sprints: Vec<Value> = sprints
            .iter()
            .map(|id| {
                json!({"id": id, "name": format!("Sprint {id}"),
                       "state": if *id == 42 { "closed" } else { "future" },
                       "completeDate": if *id == 42 { Some(COMPLETE) } else { None }})
            })
            .collect();
        let created = if n == 5 { DURING } else { BEFORE };
        json!({"id": format!("100{n}"), "key": format!("PROJ-{n}"), "fields": {
            "summary": format!("Issue {n}"),
            "created": created,
            "status": {"id": status.0, "name": status.1},
            "issuetype": {"name": "Task", "subtask": n == 6 || n == 8},
            "customfield_10016": points,
            "customfield_10020": sprints,
        }})
    }

    fn sprint_change(id: &str, at: &str, from: &str, to: &str) -> Value {
        json!({"id": id, "created": at, "items": [{"field": "Sprint",
            "fieldId": "customfield_10020", "from": from, "to": to}]})
    }

    fn status_change(id: &str, at: &str, from: &str, to: &str) -> Value {
        let name = |id: &str| if id == "1" { "To Do" } else { "Done" };
        json!({"id": id, "created": at, "items": [{"field": "status", "fieldId": "status",
            "from": from, "fromString": name(from), "to": to, "toString": name(to)}]})
    }

    /// The issues and their histories:
    ///
    /// - `PROJ-1` (3 points): committed, done in the sprint.
    /// - `PROJ-2` (5): committed, not done, carried to sprint 43.
    /// - `PROJ-3` (2): committed, removed to the backlog, then done and
    ///   re-estimated while still in the sprint's time.
    /// - `PROJ-4` (8, then 13): added in the sprint, not done.
    /// - `PROJ-5` (1): created in the sprint, and done.
    /// - `PROJ-6`: a sub-task in the sprint.
    /// - `PROJ-7`: recently updated, never in the sprint.
    /// - `PROJ-8`: a sub-task taken out of the sprint.
    pub(crate) async fn mount_issues(server: &MockServer) {
        let found: Vec<Value> = [1, 2, 4, 5, 6]
            .iter()
            .map(|n| json!({"id": format!("100{n}"), "fields": {"project": {"key": "PROJ"}}}))
            .collect();
        Mock::given(method("POST"))
            .and(path("/rest/api/3/search/jql"))
            .and(body_partial_json(json!({"jql": "sprint = 42"})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": found})))
            .mount(server)
            .await;
        let recent: Vec<Value> = [1, 3, 7, 8]
            .iter()
            .map(|n| json!({"id": format!("100{n}")}))
            .collect();
        serve(
            server,
            "POST",
            "/rest/api/3/search/jql",
            json!({"issues": recent}),
        )
        .await;

        let log = |n: u32, changes: Vec<Value>| json!({"issueId": format!("100{n}"), "changeHistories": changes});
        Mock::given(method("POST"))
            .and(path("/rest/api/3/changelog/bulkfetch"))
            .and(body_partial_json(
                json!({"fieldIds": ["customfield_10020"]}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"issueChangeLogs": [
                    log(1, vec![sprint_change("11", BEFORE, "", "42")]),
                    log(2, vec![
                        sprint_change("21", BEFORE, "", "42"),
                        sprint_change("22", "2026-01-19T09:00:01.000+0000", "42", "42, 43"),
                    ]),
                    log(3, vec![
                        sprint_change("31", BEFORE, "", "42"),
                        sprint_change("32", DURING, "42", ""),
                    ]),
                    log(4, vec![sprint_change("41", DURING, "", "42")]),
                    log(7, vec![sprint_change("71", DURING, "", "420")]),
                log(8, vec![
                    sprint_change("81", BEFORE, "", "42"),
                    sprint_change("82", DURING, "42", ""),
                ]),
                ]})),
            )
            .mount(server)
            .await;
        serve(
            server,
            "POST",
            "/rest/api/3/changelog/bulkfetch",
            json!({"issueChangeLogs": [
                log(1, vec![status_change("12", DURING, "1", "10")]),
                log(4, vec![json!({"id": "42", "created": "2026-01-12T09:00:00.000+0000",
                    "items": [{"field": "Story Points", "fieldId": "customfield_10016",
                               "fromString": "8", "toString": "13"}]})]),
                log(5, vec![status_change("51", "2026-01-11T09:00:00.000+0000", "1", "10")]),
                // After its removal: not what became of it in the sprint.
                log(3, vec![
                    status_change("33", "2026-01-12T09:00:00.000+0000", "1", "10"),
                    json!({"id": "34", "created": "2026-01-12T09:00:00.000+0000",
                        "items": [{"field": "Story Points", "fieldId": "customfield_10016",
                                   "fromString": "2", "toString": "20"}]}),
                ]),
                // After the sprint closed: changes nothing in the report.
                log(2, vec![status_change("23", "2026-02-01T09:00:00.000+0000", "1", "10")]),
            ]}),
        )
        .await;
        serve(
            server,
            "POST",
            "/rest/api/3/issue/bulkfetch",
            json!({"issues": [
                envelope(1, ("10", "Done"), Some(3.0), &[42]),
                envelope(2, ("10", "Done"), Some(5.0), &[42, 43]),
                envelope(3, ("10", "Done"), Some(20.0), &[]),
                envelope(4, ("1", "To Do"), Some(13.0), &[42]),
                envelope(5, ("10", "Done"), Some(1.0), &[42]),
                envelope(6, ("1", "To Do"), None, &[42]),
                envelope(8, ("1", "To Do"), None, &[]),
            ]}),
        )
        .await;
    }

    /// The whole site.
    pub(crate) async fn site() -> MockServer {
        let server = MockServer::start().await;
        serve(
            &server,
            "GET",
            "/rest/agile/1.0/sprint/42",
            sprint("closed"),
        )
        .await;
        mount_setup(&server).await;
        mount_issues(&server).await;
        server
    }
}

/// A scrum board (ID 3) with an active sprint 1, "One", and a future sprint 2,
/// "Two", for the sprint close and swap tests. Its done column holds status 5;
/// status 1 is open.
pub(crate) mod sprint {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// A sprint of board 3 as Jira answers it.
    pub(crate) fn sprint(id: u64, name: &str, state: &str) -> Value {
        json!({"id": id, "name": name, "state": state, "originBoardId": 3})
    }

    /// A sprint issue listing of `issues`, each a key and a status ID.
    pub(crate) fn issues(issues: &[(&str, &str)]) -> Value {
        let issues: Vec<Value> = issues
            .iter()
            .map(|(key, status)| {
                json!({"key": key, "fields": {
                    "status": {"id": status},
                    "issuetype": {"subtask": false}
                }})
            })
            .collect();
        json!({"issues": issues, "isLast": true})
    }

    async fn serve(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Serves sprint 1's issues as `listed` to the next read alone, when
    /// mounted before [`mount_closing_site`].
    pub(crate) async fn mount_issues_once(server: &MockServer, listed: &[(&str, &str)]) {
        Mock::given(method("GET"))
            .and(path("/rest/software/1.0/sprint/1/issue"))
            .respond_with(ResponseTemplate::new(200).set_body_json(issues(listed)))
            .up_to_n_times(1)
            .mount(server)
            .await;
    }

    /// The configuration of board `board`, whose last column with statuses
    /// holds status 5.
    pub(crate) fn board_config(board: u64) -> Value {
        json!({"id": board, "name": "B", "columnConfig": {"columns": [
            {"name": "To Do", "statuses": [{"id": "1"}]},
            {"name": "Done", "statuses": [{"id": "5"}]},
            {"name": "Empty", "statuses": []}
        ]}})
    }

    /// Mounts the reads of the site: the sprints, the board's configuration,
    /// and P-1 (open) and P-2 (done) in sprint 1.
    pub(crate) async fn mount_closing_site(server: &MockServer) {
        serve(
            server,
            "/rest/agile/1.0/sprint/1",
            sprint(1, "One", "active"),
        )
        .await;
        serve(
            server,
            "/rest/agile/1.0/sprint/2",
            sprint(2, "Two", "future"),
        )
        .await;
        serve(
            server,
            "/rest/agile/1.0/board/3/configuration",
            board_config(3),
        )
        .await;
        serve(
            server,
            "/rest/software/1.0/sprint/1/issue",
            issues(&[("P-1", "1"), ("P-2", "5")]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/agile/1.0/board/3/sprint"))
            .and(query_param("state", "future"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"values": [sprint(2, "Two", "future")], "isLast": true})),
            )
            .mount(server)
            .await;
    }

    /// [`mount_closing_site`] on a new server.
    pub(crate) async fn closing_site() -> MockServer {
        let server = MockServer::start().await;
        mount_closing_site(&server).await;
        server
    }

    /// Has the close of sprint 1 and an add to sprint 2 succeed.
    pub(crate) async fn accept_writes(server: &MockServer) {
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(sprint(1, "One", "closed")))
            .mount(server)
            .await;
        Mock::given(method("POST"))
            .and(path("/rest/agile/1.0/sprint/2/issue"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }
}

pub(crate) mod failing_io {
    //! Writer fixture that always returns `ErrorKind::Other` from
    //! `write` and `flush`. Used to drive `?`-propagation Err branches
    //! in destructive-command tests where the prompt/preview write or
    //! the post-API-success writeln is expected to fail.
    pub(crate) struct FailingWriter;

    impl std::io::Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("simulated write failure"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("simulated flush failure"))
        }
    }

    /// Writer that accepts its first `remaining` writes, then fails every
    /// later one like [`FailingWriter`].
    pub(crate) struct FailingAfter {
        pub(crate) remaining: usize,
    }

    impl std::io::Write for FailingAfter {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if self.remaining == 0 {
                return FailingWriter.write(buf);
            }
            self.remaining -= 1;
            Ok(buf.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Runs `render` against a writer that fails at its first write, then
    /// its second, and so on until `render` completes, asserting that every
    /// failure reaches the caller instead of being swallowed.
    pub(crate) fn assert_every_write_failure_propagates(
        mut render: impl FnMut(&mut FailingAfter) -> anyhow::Result<()>,
    ) {
        let mut remaining = 0;
        while let Err(e) = render(&mut FailingAfter { remaining }) {
            let message = format!("{e:#}");
            assert!(message.contains("simulated write failure"), "{message}");
            remaining += 1;
        }
        assert!(remaining > 0, "rendering wrote nothing");
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::io::Write;

        /// Direct cover for `FailingWriter::flush`. The destructive-command
        /// tests fail at the prior `write!` so flush never fires; this
        /// asserts its body still returns the expected error.
        #[test]
        fn flush_returns_error() {
            let mut w = FailingWriter;
            let err = w.flush().unwrap_err();
            assert!(err.to_string().contains("simulated flush failure"));
        }

        #[test]
        fn failing_after_fails_once_its_writes_run_out() {
            let mut w = FailingAfter { remaining: 1 };
            assert_eq!(w.write(b"ok").unwrap(), 2);
            w.flush().unwrap();
            let err = w.write(b"no").unwrap_err();
            assert!(err.to_string().contains("simulated write failure"));
        }
    }
}

pub(crate) mod env {
    //! Pure in-memory [`EnvSource`](crate::utils::env::EnvSource) for tests.
    //!
    //! `MapEnv` lets env-parsing boundaries be tested without mutating the
    //! process-global environment: a test builds its own map and passes
    //! `&map` to the seam's `*_with(&impl EnvSource, …)` entry point. Because
    //! the map is an owned value with no shared state, such tests need no
    //! lock and run fully in parallel (issue #1030 / #821).
    use std::collections::HashMap;

    /// An [`EnvSource`](crate::utils::env::EnvSource) backed by an in-memory
    /// map — the test counterpart to
    /// [`SystemEnv`](crate::utils::env::SystemEnv).
    #[derive(Debug, Default, Clone)]
    pub(crate) struct MapEnv(HashMap<String, String>);

    impl MapEnv {
        /// Creates an empty environment (every lookup returns `None`).
        pub(crate) fn new() -> Self {
            Self::default()
        }

        /// Inserts `key = value` and returns `self`, for builder-style setup.
        pub(crate) fn with(mut self, key: &str, value: &str) -> Self {
            self.0.insert(key.to_string(), value.to_string());
            self
        }
    }

    impl crate::utils::env::EnvSource for MapEnv {
        fn var(&self, key: &str) -> Option<String> {
            self.0.get(key).cloned()
        }
    }

    /// Writes `contents` to an owner-only (`0600`) file in a fresh temp dir,
    /// for tests of a secret's `<NAME>_FILE` companion (issue #2006). Returns
    /// the dir (keep it alive) and the file's absolute path.
    #[allow(clippy::unwrap_used)]
    pub(crate) fn secret_file(contents: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let path = path.to_str().unwrap().to_string();
        (dir, path)
    }
}

pub(crate) mod atlassian_env {
    //! In-process Atlassian env-var guard for tests that drive
    //! `cli::atlassian::helpers::create_client()` end-to-end.
    //!
    //! Mirrors `tests/mcp_integration_test.rs::AtlassianEnvGuard` (which lives
    //! in a *separate* integration-test process and so keeps its own lock).
    //! Within the lib-test process every guard that mutates the Atlassian
    //! credential env vars **must serialise on the one canonical mutex**
    //! [`crate::atlassian::auth::test_util::AUTH_ENV_MUTEX`] — independent
    //! mutexes over the same process-global vars provide no mutual exclusion
    //! and caused the flaky env race in issue #950.
    //!
    //! This is transitional scaffolding: as the remaining `*Command` tests
    //! migrate to the [`create_client_from`] dependency-injection seam (and
    //! stop mutating env entirely), their use of this guard — and eventually
    //! the guard itself — can be removed.
    //!
    //! [`create_client_from`]: crate::cli::atlassian::helpers::create_client_from
    pub(crate) struct AtlassianEnvGuard {
        _guard: super::EnvLock,
        prev_home: Option<String>,
        prev_xdg: Option<String>,
        prev_url: Option<String>,
        prev_email: Option<String>,
        prev_token: Option<String>,
        _tmp: tempfile::TempDir,
    }

    impl AtlassianEnvGuard {
        /// Repoints HOME at an empty tempdir and sets the Atlassian env
        /// vars so `create_client()` produces a client targeting the
        /// supplied URL with the supplied credentials.
        pub(crate) fn new(instance_url: &str, email: &str, token: &str) -> Self {
            let guard = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let tmp = tempfile::tempdir().unwrap();
            let prev_home = std::env::var("HOME").ok();
            let prev_xdg = std::env::var("XDG_CONFIG_HOME").ok();
            let prev_url = std::env::var("ATLASSIAN_INSTANCE_URL").ok();
            let prev_email = std::env::var("ATLASSIAN_EMAIL").ok();
            let prev_token = std::env::var("ATLASSIAN_API_TOKEN").ok();
            std::env::set_var("HOME", tmp.path());
            crate::test_support::note_isolated_home(Some(tmp.path()));
            std::env::set_var("XDG_CONFIG_HOME", tmp.path().join("xdg"));
            std::env::set_var("ATLASSIAN_INSTANCE_URL", instance_url);
            std::env::set_var("ATLASSIAN_EMAIL", email);
            std::env::set_var("ATLASSIAN_API_TOKEN", token);
            Self {
                _guard: guard,
                prev_home,
                prev_xdg,
                prev_url,
                prev_email,
                prev_token,
                _tmp: tmp,
            }
        }
    }

    impl Drop for AtlassianEnvGuard {
        fn drop(&mut self) {
            crate::test_support::note_isolated_home(None);
            restore("HOME", self.prev_home.as_deref());
            restore("XDG_CONFIG_HOME", self.prev_xdg.as_deref());
            restore("ATLASSIAN_INSTANCE_URL", self.prev_url.as_deref());
            restore("ATLASSIAN_EMAIL", self.prev_email.as_deref());
            restore("ATLASSIAN_API_TOKEN", self.prev_token.as_deref());
        }
    }

    fn restore(key: &str, prev: Option<&str>) {
        match prev {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
    }
}

pub(crate) mod timestamp_forms {
    //! Pins how a timestamp field serializes, independently of the date-time
    //! library behind it (#2257).
    //!
    //! Every helper takes the timestamp as a string and leaves the field's type to
    //! inference ([`parse`]), so a test written against one library runs unchanged
    //! against another. What a test pins is the string on the wire or on disk.

    use serde::de::DeserializeOwned;
    use serde::Serialize;
    use serde_json::Value;

    /// `(input, serialized)` pairs for a UTC timestamp field: the fraction is
    /// written with 0, 3, 6 or 9 digits, whichever is the fewest that hold it,
    /// and a non-UTC input is normalized to `Z`.
    pub(crate) const UTC: &[(&str, &str)] = &[
        ("2026-10-07T12:00:00Z", "2026-10-07T12:00:00Z"),
        ("2026-10-07T12:00:00.5Z", "2026-10-07T12:00:00.500Z"),
        ("2026-10-07T12:00:00.123Z", "2026-10-07T12:00:00.123Z"),
        ("2026-10-07T12:00:00.12345Z", "2026-10-07T12:00:00.123450Z"),
        ("2026-10-07T12:00:00.123456Z", "2026-10-07T12:00:00.123456Z"),
        (
            "2026-10-07T12:00:00.1234567Z",
            "2026-10-07T12:00:00.123456700Z",
        ),
        (
            "2026-10-07T12:00:00.123456789Z",
            "2026-10-07T12:00:00.123456789Z",
        ),
        ("2026-10-07T22:30:00+10:30", "2026-10-07T12:00:00Z"),
        ("2026-10-07T07:00:00.25-05:00", "2026-10-07T12:00:00.250Z"),
    ];

    /// `(input, serialized)` pairs for a field that keeps its UTC offset (a
    /// commit's author date): the same fraction rule as [`UTC`], with the offset
    /// written as `±HH:MM`, except that a zero offset is `Z`.
    pub(crate) const OFFSET: &[(&str, &str)] = &[
        ("2024-01-01T10:00:00+10:00", "2024-01-01T10:00:00+10:00"),
        ("2024-01-01T00:00:00Z", "2024-01-01T00:00:00Z"),
        ("2024-01-01T00:00:00+00:00", "2024-01-01T00:00:00Z"),
        (
            "2024-01-01T00:00:00.5-05:30",
            "2024-01-01T00:00:00.500-05:30",
        ),
        (
            "2024-06-30T23:59:59.1234567+05:45",
            "2024-06-30T23:59:59.123456700+05:45",
        ),
        ("2024-12-31T19:00:00-09:00", "2024-12-31T19:00:00-09:00"),
    ];

    /// For each of [`UTC`], writes the input at JSON `pointer` of `template`,
    /// deserializes it into `T`, serializes it back and asserts the string at
    /// `pointer` is the expected form: a round trip through a persisted file or
    /// a wire reply.
    pub(crate) fn assert_round_trips<T: Serialize + DeserializeOwned>(
        template: &Value,
        pointer: &str,
    ) {
        round_trip::<T>(UTC, template, pointer);
    }

    fn round_trip<T: Serialize + DeserializeOwned>(
        forms: &[(&str, &str)],
        template: &Value,
        pointer: &str,
    ) {
        for (input, expected) in forms {
            let parsed: T = serde_json::from_value(with_string(template, pointer, input))
                .unwrap_or_else(|e| panic!("deserialize {input:?} at {pointer}: {e}"));
            let json = serde_json::to_value(&parsed).unwrap();
            assert_eq!(
                json.pointer(pointer).and_then(Value::as_str),
                Some(*expected),
                "{pointer} for input {input:?} in {json}"
            );
        }
    }

    fn with_string(template: &Value, pointer: &str, s: &str) -> Value {
        let mut value = template.clone();
        *value
            .pointer_mut(pointer)
            .unwrap_or_else(|| panic!("{pointer} is not in the template")) = Value::from(s);
        value
    }
}

/// Jira's answer to a worklog add (`201`) or update (`200`): the worklog,
/// restricted to `visibility` (Jira's `visibility` object) when given.
pub(crate) fn worklog_reply(
    status: u16,
    visibility: Option<serde_json::Value>,
) -> wiremock::ResponseTemplate {
    let mut worklog = serde_json::json!({
        "id": "10010",
        "author": {
            "displayName": "Alice",
            "accountId": "123456:00000000-0000-0000-0000-00000000000a"
        },
        "timeSpent": "2h",
        "timeSpentSeconds": 7200,
        "started": "2026-04-16T09:00:00.000+0000"
    });
    if let Some(visibility) = visibility {
        worklog["visibility"] = visibility;
    }
    wiremock::ResponseTemplate::new(status).set_body_json(worklog)
}

/// The body of a page with a link to another page, an image attachment and a
/// table of contents macro, as Confluence returns a stored version of it:
/// unlike the current version ([`current_version_adf`]), the link carries
/// `__confluenceMetadata`, the image `__fileName`, `__fileMimeType` and
/// `__fileSize`, and the macro's parameters `_parentId`. Taken from a live
/// page, with its identifiers replaced; `details` is the text of its second
/// section.
pub(crate) fn stored_version_adf(details: &str) -> serde_json::Value {
    let mut body = current_version_adf(details);
    let content = &mut body["content"];
    content[2]["content"][0]["attrs"]
        .as_object_mut()
        .unwrap()
        .extend([
            ("__fileMimeType".to_string(), serde_json::json!("image/png")),
            ("__fileName".to_string(), serde_json::json!("diagram.png")),
            ("__fileSize".to_string(), serde_json::json!(75)),
        ]);
    content[3]["attrs"]["parameters"]["macroParams"]["_parentId"] =
        serde_json::json!({"value": "654321"});
    content[6]["content"][1]["marks"][0]["attrs"]["__confluenceMetadata"] =
        serde_json::json!({"isRenamedTitle": true, "linkType": "self"});
    body
}

/// The body of the page [`stored_version_adf`] describes, as Confluence
/// returns its current version.
pub(crate) fn current_version_adf(details: &str) -> serde_json::Value {
    serde_json::json!({
        "type": "doc",
        "version": 1,
        "content": [
            {"type": "heading", "attrs": {"level": 1},
             "content": [{"type": "text", "text": "Overview"}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "See the "},
                {"type": "text", "text": "example site",
                 "marks": [{"type": "link", "attrs": {"href": "https://example.com/docs"}}]},
                {"type": "text", "text": " for details."}
            ]},
            {"type": "mediaSingle",
             "attrs": {"layout": "center", "width": 8, "widthType": "pixel"},
             "content": [{"type": "media", "attrs": {
                 "collection": "contentId-123456",
                 "height": 8,
                 "id": "11111111-2222-3333-4444-555555555555",
                 "type": "file",
                 "width": 8
             }}]},
            {"type": "extension", "attrs": {
                "extensionKey": "toc",
                "extensionType": "com.atlassian.confluence.macro.core",
                "layout": "default",
                "parameters": {
                    "macroMetadata": {
                        "macroId": {"value": "66666666-7777-8888-9999-000000000000"},
                        "schemaVersion": {"value": "1"},
                        "title": "Table of Contents"
                    },
                    "macroParams": {"maxLevel": {"value": "2"}, "minLevel": {"value": "1"}}
                }
            }},
            {"type": "heading", "attrs": {"level": 1},
             "content": [{"type": "text", "text": "Details"}]},
            {"type": "paragraph", "content": [{"type": "text", "text": details}]},
            {"type": "paragraph", "content": [
                {"type": "text", "text": "Return to "},
                {"type": "text", "text": "this page", "marks": [{"type": "link", "attrs": {
                    "href": "https://example.atlassian.net/wiki/spaces/SPACE/pages/123456"
                }}]},
                {"type": "text", "text": "."}
            ]}
        ]
    })
}

pub(crate) mod oauth_site {
    //! A mocked Cloud site signed in to with an OAuth login, for tests of what
    //! happens while its token is refreshed (rust-works/jiraiya#710). Every
    //! credential in it is made up.

    use std::sync::Arc;

    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::env::MapEnv;
    use crate::atlassian::auth::AtlassianAuth;
    use crate::atlassian::client::AtlassianClient;
    use crate::atlassian::interrupt::test_support::CancelOnRequest;
    use crate::atlassian::oauth::{now_unix, Endpoints, OAuthCredentials, OAuthRuntime, TokenHome};
    use crate::utils::secret::Secret;

    const CLOUD: &str = "cloud-1";

    /// One server that is the site, the API gateway and the authorization
    /// server.
    pub(crate) struct OAuthSite {
        pub(crate) server: MockServer,
        /// Holds the settings file the tokens are saved in.
        _dir: tempfile::TempDir,
    }

    /// The path on the gateway of `path` on `product` (`jira`, `confluence`).
    pub(crate) fn gateway_path(product: &str, path: &str) -> String {
        format!("/ex/{product}/{CLOUD}{path}")
    }

    /// A refresh's answer: a token with `lifetime` seconds to live.
    fn tokens(lifetime: i64) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "access_token": "a2",
            "refresh_token": "r2",
            "expires_in": lifetime,
        }))
    }

    impl OAuthSite {
        /// A site, and a client signed in to it with an access token that has
        /// `lifetime` seconds to live. One with less than a minute left is
        /// refreshed before a request is sent.
        pub(crate) async fn start(lifetime: i64) -> (Self, AtlassianClient) {
            Self::start_granted(lifetime, &[]).await
        }

        /// [`Self::start`], with a login recorded as granted `scopes`.
        pub(crate) async fn start_granted(
            lifetime: i64,
            scopes: &[&str],
        ) -> (Self, AtlassianClient) {
            let server = MockServer::start().await;
            let dir = tempfile::tempdir().unwrap();
            // Another origin than the gateway, under the same address.
            let site = format!("http://localhost:{}", server.address().port());
            let settings = dir.path().join("settings.json");
            std::fs::write(
                &settings,
                serde_json::json!({"env": {
                    "ATLASSIAN_OAUTH_ACCESS_TOKEN": "a1",
                    "ATLASSIAN_OAUTH_REFRESH_TOKEN": "r1",
                    "ATLASSIAN_OAUTH_CLOUD_ID": CLOUD,
                    "ATLASSIAN_INSTANCE_URL": site,
                    "JIRAIYA_OAUTH_CLIENT_ID": "client-1",
                    "JIRAIYA_OAUTH_CLIENT_SECRET": "made-up-client-secret",
                }})
                .to_string(),
            )
            .unwrap();
            let auth = AtlassianAuth::OAuth(Box::new(OAuthCredentials {
                access_token: Some(Secret::new("a1")),
                refresh_token: Some(Secret::new("r1")),
                expires_at: Some(now_unix() + lifetime),
                cloud_id: CLOUD.to_string(),
                scopes: scopes.iter().map(ToString::to_string).collect(),
                account_id: None,
                home: TokenHome {
                    settings_path: Some(settings),
                    profile: None,
                    read_only: None,
                },
                runtime: OAuthRuntime {
                    endpoints: Endpoints {
                        auth_base: server.uri(),
                        api_base: server.uri(),
                    },
                    env: Arc::new(MapEnv::new()),
                },
            }));
            let client = AtlassianClient::with_auth(&site, &auth).unwrap();
            (Self { server, _dir: dir }, client)
        }

        /// Answers the next `count` refreshes with a token that is itself
        /// about to expire, so that the request after each refreshes again.
        pub(crate) async fn short_refreshes(&self, count: u64) {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(tokens(30))
                .up_to_n_times(count)
                .expect(count)
                .mount(&self.server)
                .await;
        }

        /// Answers one more refresh, cancelling `token` while the client
        /// waits for it.
        pub(crate) async fn cancel_during_refresh(&self, token: &CancellationToken) {
            Mock::given(method("POST"))
                .and(path("/oauth/token"))
                .respond_with(CancelOnRequest {
                    token: token.clone(),
                    response: tokens(3600),
                })
                .expect(1)
                .mount(&self.server)
                .await;
        }

        /// The method and query of each request sent through the gateway
        /// that changes the site.
        pub(crate) async fn writes(&self) -> Vec<String> {
            self.server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .filter(|r| r.url.path().starts_with("/ex/") && r.method.as_str() != "GET")
                .map(|r| format!("{} {}", r.method, r.url.query().unwrap_or_default()))
                .collect()
        }
    }
}

#[cfg(test)]
mod capture_writer_tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn capture_writer_collects_writes_and_flush_is_a_no_op() {
        let mut writer = CaptureWriter::default();
        assert_eq!(writer.write(b"hello ").unwrap(), 6);
        writer.write_all(b"world").unwrap();
        writer.flush().unwrap();
        assert_eq!(&*writer.0.lock().unwrap(), b"hello world");
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod delete_target_helper_tests {
    /// `writes_sent` names each request but a `GET`.
    #[tokio::test]
    async fn writes_sent_lists_all_but_reads() {
        let server = wiremock::MockServer::start().await;
        super::mount_delete_target(&server, "/r", serde_json::json!({})).await;
        let client = reqwest::Client::new();
        client
            .get(format!("{}/r", server.uri()))
            .send()
            .await
            .unwrap();
        client
            .delete(format!("{}/r", server.uri()))
            .send()
            .await
            .unwrap();
        assert_eq!(super::writes_sent(&server).await, ["DELETE /r"]);
    }
}

pub(crate) mod image_upload {
    //! A site that takes an upload of `shot.png` to issue `PROJ-1` or page
    //! `12345`, neither of which has an attachment yet, and the writes that
    //! would embed it (issues #889 and #891).

    use wiremock::matchers::{body_string_contains, method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// The media ID of the uploaded `shot.png`.
    pub(crate) const MEDIA_ID: &str = "0f6c2a1e-1111-2222-3333-444455556666";

    /// A JFM body that no write accepts.
    pub(crate) const INVALID_BODY: &str =
        ":::panel{type=info}\n:::expand{title=\"x\"}\nbody\n:::\n:::";

    async fn mount(server: &MockServer, verb: &str, at: &str, response: ResponseTemplate) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(response)
            .mount(server)
            .await;
    }

    fn ok(body: &serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    /// Issue `PROJ-1` of a software project, with comment `10`.
    pub(crate) async fn jira() -> MockServer {
        let server = MockServer::start().await;
        let issue = "/rest/api/3/issue/PROJ-1";
        Mock::given(method("GET"))
            .and(path(issue))
            .and(query_param("fields", "attachment"))
            .respond_with(ok(&serde_json::json!({"fields": {"attachment": []}})))
            .mount(&server)
            .await;
        let read = serde_json::json!({
            "id": "1",
            "key": "PROJ-1",
            "fields": {
                "summary": "T",
                "project": {"key": "PROJ", "projectTypeKey": "software"}
            }
        });
        mount(&server, "GET", issue, ok(&read)).await;
        mount(&server, "PUT", issue, ResponseTemplate::new(204)).await;
        let attachments = "/rest/api/3/issue/PROJ-1/attachments";
        let uploaded = serde_json::json!([{
            "id": "300", "filename": "shot.png", "mimeType": "image/png",
            "size": 3, "content": "https://x/300"
        }]);
        mount(&server, "POST", attachments, ok(&uploaded)).await;
        let location = format!("https://api.media.atlassian.com/file/{MEDIA_ID}/binary?token=t");
        let redirect = ResponseTemplate::new(303).insert_header("Location", location.as_str());
        mount(
            &server,
            "GET",
            "/rest/api/3/attachment/content/300",
            redirect,
        )
        .await;
        let comments = "/rest/api/3/issue/PROJ-1/comment";
        let added = ResponseTemplate::new(201).set_body_json(serde_json::json!({"id": "10"}));
        mount(&server, "POST", comments, added).await;
        let comment = "/rest/api/3/issue/PROJ-1/comment/10";
        let ten = serde_json::json!({"id": "10"});
        mount(&server, "GET", comment, ok(&ten)).await;
        mount(&server, "PUT", comment, ok(&ten)).await;
        server
    }

    /// Page `12345`, "My Page" at version 3, holding the text "anchor here",
    /// with footer comment `555` at version 2 on it.
    pub(crate) async fn confluence() -> MockServer {
        let server = MockServer::start().await;
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "anchor here"}]}
        ]});
        let page = "/wiki/api/v2/pages/12345";
        let read = serde_json::json!({
            "id": "12345",
            "title": "My Page",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 3},
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        });
        mount(&server, "GET", page, ok(&read)).await;
        mount(&server, "PUT", page, ok(&serde_json::json!({}))).await;
        let space = serde_json::json!({"key": "ENG"});
        mount(&server, "GET", "/wiki/api/v2/spaces/98765", ok(&space)).await;
        let none = serde_json::json!({"results": []});
        let listing = "/wiki/api/v2/pages/12345/attachments";
        mount(&server, "GET", listing, ok(&none)).await;
        let uploaded = serde_json::json!({"results": [{
            "id": "att1",
            "title": "shot.png",
            "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": MEDIA_ID},
            "container": {"id": "12345"}
        }]});
        let upload = "/wiki/rest/api/content/12345/child/attachment";
        mount(&server, "POST", upload, ok(&uploaded)).await;
        let added = serde_json::json!({"id": "c9"});
        mount(&server, "POST", "/wiki/api/v2/footer-comments", ok(&added)).await;
        mount(&server, "POST", "/wiki/api/v2/inline-comments", ok(&added)).await;
        let comment = "/wiki/api/v2/footer-comments/555";
        let five = serde_json::json!({
            "id": "555", "pageId": "12345", "version": {"number": 2}
        });
        mount(&server, "GET", comment, ok(&five)).await;
        mount(&server, "PUT", comment, ok(&five)).await;
        server
    }

    /// Adds to `server` comment `id` of `segment` (`footer-comments` or
    /// `inline-comments`) at version 2, with the keys of `on` saying what it is
    /// on and what it replies to, and takes an edit of it.
    pub(crate) async fn add_comment(
        server: &MockServer,
        segment: &str,
        id: &str,
        on: serde_json::Value,
    ) {
        let mut comment = serde_json::json!({"id": id, "version": {"number": 2}});
        comment
            .as_object_mut()
            .unwrap()
            .extend(on.as_object().unwrap().clone());
        let at = format!("/wiki/api/v2/{segment}/{id}");
        mount(server, "GET", &at, ok(&comment)).await;
        mount(server, "PUT", &at, ok(&comment)).await;
    }

    /// The media ID of the attachment `old.png` that [`attach_old_png`] lists.
    pub(crate) const OLD_MEDIA_ID: &str = "7d3b9c4e-aaaa-bbbb-cccc-ddddeeeeffff";

    /// Adds to `server` blog post `777`, "My Post" at version 3, which has no
    /// attachment yet and takes an upload of `shot.png`.
    pub(crate) async fn add_blog_post(server: &MockServer) {
        let body = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "old"}]}
        ]});
        let post = "/wiki/api/v2/blogposts/777";
        let read = serde_json::json!({
            "id": "777",
            "title": "My Post",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 3},
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        });
        mount(server, "GET", post, ok(&read)).await;
        mount(server, "PUT", post, ok(&serde_json::json!({}))).await;
        let none = serde_json::json!({"results": []});
        let listing = "/wiki/api/v2/blogposts/777/attachments";
        mount(server, "GET", listing, ok(&none)).await;
        let uploaded = serde_json::json!({"results": [{
            "id": "att1",
            "title": "shot.png",
            "extensions": {"mediaType": "image/png", "fileSize": 3, "fileId": MEDIA_ID},
            "container": {"id": "777"}
        }]});
        let upload = "/wiki/rest/api/content/777/child/attachment";
        mount(server, "POST", upload, ok(&uploaded)).await;
        let on_post = serde_json::json!({"blogPostId": "777"});
        add_comment(server, "footer-comments", "666", on_post).await;
    }

    /// Lists an attachment `old.png` on content `id` of the v2 `collection`
    /// (`pages` or `blogposts`).
    pub(crate) async fn attach_old_png(server: &MockServer, collection: &str, id: &str) {
        let listed = serde_json::json!({"results": [
            {"id": "att2", "title": "old.png", "fileSize": 9, "fileId": OLD_MEDIA_ID}
        ]});
        Mock::given(method("GET"))
            .and(path(format!("/wiki/api/v2/{collection}/{id}/attachments")))
            .respond_with(ok(&listed))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// The ADF of the body the only `request` (`METHOD path`) to `server` sent.
    pub(crate) async fn sent_adf(server: &MockServer, request: &str) -> String {
        let sent: Vec<String> = server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| format!("{} {}", r.method, r.url.path()) == request)
            .map(|r| {
                let body: serde_json::Value = r.body_json().unwrap();
                let value = &body["body"]["value"];
                value.as_str().unwrap().to_string()
            })
            .collect();
        assert_eq!(sent.len(), 1, "{request}: {sent:?}");
        sent.into_iter().next().unwrap()
    }

    /// Gives page `12345` of [`confluence`] the body `body`.
    pub(crate) async fn set_page_body(server: &MockServer, body: &serde_json::Value) {
        let read = serde_json::json!({
            "id": "12345",
            "title": "My Page",
            "status": "current",
            "spaceId": "98765",
            "version": {"number": 3},
            "body": {"atlas_doc_format": {"value": body.to_string()}}
        });
        Mock::given(method("GET"))
            .and(path("/wiki/api/v2/pages/12345"))
            .respond_with(ok(&read))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// A body section for the field [`add_unscreened_field`] adds, holding the
    /// local image `shot.png`.
    pub(crate) const UNSCREENED_SECTION: &str =
        "---\n<!-- field: Hidden (customfield_2) -->\n\n![s](shot.png)\n";

    /// Gives `PROJ-1` of [`jira`] a rich-text field `Hidden` that its edit
    /// screen lacks.
    pub(crate) async fn add_unscreened_field(server: &MockServer) {
        let held = serde_json::json!({"version": 1, "type": "doc", "content": [
            {"type": "paragraph", "content": [{"type": "text", "text": "Old."}]}
        ]});
        let read = serde_json::json!({
            "id": "1",
            "key": "PROJ-1",
            "fields": {
                "summary": "T",
                "attachment": [],
                "customfield_2": held,
                "project": {"key": "PROJ", "projectTypeKey": "software"}
            },
            "names": {"customfield_2": "Hidden"}
        });
        for (at, body) in [
            ("/rest/api/3/issue/PROJ-1", read),
            (
                "/rest/api/3/issue/PROJ-1/editmeta",
                serde_json::json!({"fields": {}}),
            ),
        ] {
            Mock::given(method("GET"))
                .and(path(at))
                .respond_with(ok(&body))
                .with_priority(1)
                .mount(server)
                .await;
        }
    }

    /// The media ID of the attachment `old.png` that [`set_description`] lists.
    pub(crate) const OLD_ISSUE_MEDIA_ID: &str = "1c1c1c1c-2222-3333-4444-555555555555";

    /// Gives `PROJ-1` of [`jira`] the description `body`, and the attachment
    /// `old.png` when `attached`.
    pub(crate) async fn set_description(
        server: &MockServer,
        body: &serde_json::Value,
        attached: bool,
    ) {
        let attachments = if attached {
            serde_json::json!([{
                "id": "301", "filename": "old.png", "mimeType": "image/png",
                "size": 9, "content": "https://x/301"
            }])
        } else {
            serde_json::json!([])
        };
        let read = serde_json::json!({
            "id": "1",
            "key": "PROJ-1",
            "fields": {
                "summary": "T",
                "description": body,
                "attachment": attachments,
                "project": {"key": "PROJ", "projectTypeKey": "software"}
            }
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1"))
            .respond_with(ok(&read))
            .with_priority(1)
            .mount(server)
            .await;
        let location =
            format!("https://api.media.atlassian.com/file/{OLD_ISSUE_MEDIA_ID}/binary?token=t");
        let redirect = ResponseTemplate::new(303).insert_header("Location", location.as_str());
        mount(
            server,
            "GET",
            "/rest/api/3/attachment/content/301",
            redirect,
        )
        .await;
    }

    /// A body whose `Usage` section holds `text`.
    pub(crate) fn usage_body(text: &str) -> serde_json::Value {
        let markdown = format!("## Usage\n\n{text}\n\n## Install\n\nRun it.\n");
        let adf = crate::atlassian::convert::markdown_to_adf(&markdown).unwrap();
        serde_json::to_value(adf).unwrap()
    }

    /// Makes the upload of a file called `name` to page `12345` fail, while
    /// other uploads still succeed.
    pub(crate) async fn refuse_upload_of(server: &MockServer, name: &str) {
        Mock::given(method("POST"))
            .and(path("/wiki/rest/api/content/12345/child/attachment"))
            .and(body_string_contains(format!("filename=\"{name}\"")))
            .respond_with(ResponseTemplate::new(400).set_body_string("refused by the site"))
            .with_priority(1)
            .mount(server)
            .await;
    }

    /// The requests `server` received that change the site, as `METHOD path`,
    /// with `?query` after one that has a query.
    pub(crate) async fn writes(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.method != wiremock::http::Method::GET)
            .map(|r| match r.url.query() {
                Some(query) => format!("{} {}?{query}", r.method, r.url.path()),
                None => format!("{} {}", r.method, r.url.path()),
            })
            .collect()
    }

    /// A body file holding `content`, beside an image `shot.png`, in a new
    /// directory that lasts as long as the first value.
    pub(crate) fn body_file(content: &str) -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("shot.png"), b"png").unwrap();
        let body = dir.path().join("body.md");
        std::fs::write(&body, content).unwrap();
        let body = body.to_str().unwrap().to_string();
        (dir, body)
    }
}

/// Two boards to compare (rust-works/jiraiya#960).
pub(crate) mod board_compare {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    async fn serve(server: &MockServer, at: &str, body: Value) {
        Mock::given(method("GET"))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    /// Statuses 1 and 11 are both "To Do", and 12 is a "To Do" in progress; 10
    /// and 20 are both "Done", and 30 is "Closed".
    pub(crate) async fn mount_statuses(server: &MockServer) {
        let status = |id: &str, name: &str, category: &str| json!({"id": id, "name": name, "statusCategory": {"key": category}});
        serve(
            server,
            "/rest/api/3/status",
            json!([
                status("1", "To Do", "new"),
                status("3", "In Progress", "indeterminate"),
                status("10", "Done", "done"),
                status("11", "To Do", "new"),
                status("12", "To Do", "indeterminate"),
                status("20", "Done", "done"),
                status("30", "Closed", "done"),
            ]),
        )
        .await;
    }

    /// Scrum board `board` over filter `100 + board`.
    pub(crate) fn config(board: u64) -> Value {
        json!({"id": board, "name": format!("Board {board}"), "type": "scrum",
            "filter": {"id": (100 + board).to_string()},
            "columnConfig": {"constraintType": "none", "columns": [
                {"name": "To Do", "statuses": [{"id": "1"}]},
                {"name": "Done", "statuses": [{"id": "10"}]}]},
            "estimation": {"type": "field",
                "field": {"fieldId": "customfield_10016", "displayName": "Story Points"}},
            "ranking": {"rankCustomFieldId": 10011}})
    }

    pub(crate) fn quick_filter(id: u64, name: &str, jql: &str) -> Value {
        json!({"id": id, "name": name, "jql": jql})
    }

    /// Mounts board `board`'s configuration and its quick filters.
    pub(crate) async fn mount_board(
        server: &MockServer,
        board: u64,
        config: Value,
        quick_filters: Value,
    ) {
        serve(
            server,
            &format!("/rest/agile/1.0/board/{board}/configuration"),
            config,
        )
        .await;
        serve(
            server,
            &format!("/rest/agile/1.0/board/{board}/quickfilter"),
            json!({"values": quick_filters, "isLast": true}),
        )
        .await;
    }
}

/// Mocks of the Server and Data Center bodies that are passed through as they
/// are (ADR-0012).
pub(crate) mod wiki {
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use crate::atlassian::auth::test_util::AUTH_ENV_MUTEX;
    use crate::atlassian::auth::{ATLASSIAN_INSTANCE_URL, ATLASSIAN_PAT};

    /// A body that a trim, a newline added or removed, or a conversion would
    /// change.
    pub(crate) const STORAGE_BODY: &str = "<h1>T</h1>\r\n<p>a&nbsp;b ${x} {{y}}  </p>\n\
        <ac:structured-macro ac:name=\"code\"><ac:plain-text-body><![CDATA[---\n]]>\
        </ac:plain-text-body></ac:structured-macro>\n\n";

    /// Signs the process in to `url` with a personal access token until it
    /// is dropped.
    pub(crate) struct PatEnv {
        _lock: crate::test_support::EnvLock,
    }

    impl PatEnv {
        pub(crate) fn set(url: &str) -> Self {
            let lock = AUTH_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            super::redirect_home();
            std::env::set_var(ATLASSIAN_INSTANCE_URL, url);
            std::env::set_var(ATLASSIAN_PAT, "pat");
            Self { _lock: lock }
        }
    }

    impl Drop for PatEnv {
        fn drop(&mut self) {
            std::env::remove_var(ATLASSIAN_INSTANCE_URL);
            std::env::remove_var(ATLASSIAN_PAT);
            super::restore_home();
        }
    }

    /// Content `id` of type `kind`, as REST API v1 answers it.
    pub(crate) fn content_json(
        id: &str,
        kind: &str,
        version: u32,
        body: &str,
    ) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "type": kind,
            "title": "Title",
            "version": {"number": version, "when": "2026-01-02T03:04:05.000Z"},
            "body": {"storage": {"value": body, "representation": "storage"}},
        })
    }

    /// Mocks the reads of content `id`.
    pub(crate) async fn mount_content(
        server: &MockServer,
        id: &str,
        kind: &str,
        version: u32,
        body: &str,
    ) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/content/{id}")))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(content_json(id, kind, version, body)),
            )
            .mount(server)
            .await;
    }

    /// Mocks the read of the description of issue `key`, `None` for none.
    pub(crate) async fn mount_description(server: &MockServer, key: &str, text: Option<&str>) {
        Mock::given(method("GET"))
            .and(path(format!("/rest/api/2/issue/{key}")))
            .and(query_param("fields", "description"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "1", "key": key, "fields": {"description": text}
            })))
            .mount(server)
            .await;
    }

    /// Comment `id` with `body`, as REST API v2 answers it.
    pub(crate) fn comment_json(id: &str, body: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "author": {"name": "jdoe", "displayName": "J Doe"},
            "body": body,
            "created": "2026-01-02T03:04:05.000+0000",
            "updated": "2026-01-02T03:04:05.000+0000",
        })
    }
}

/// A site for the field, context, option and field scheme writes
/// (rust-works/jiraiya#959).
///
/// Custom field `customfield_1` ("Gate") is a select with the global context
/// `100` (options `1` and `2`) and the context `200` of project 10001 (option
/// `3`, with the child `4`). Project `OWN` (10001) is on field scheme 7,
/// which `OTHER` (10002) shares; `NEW` (10003) is on the default scheme 1,
/// which `OLD` shares; `TEAM` is team-managed. Scheme 7 has `customfield_2`
/// and `summary`; scheme 1 has `customfield_3`.
pub(crate) mod field_site {
    use serde_json::{json, Value};
    use wiremock::matchers::{method, path, path_regex, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Answers `verb at` with `body`.
    pub(crate) async fn mount(server: &MockServer, verb: &str, at: &str, body: Value) {
        Mock::given(method(verb))
            .and(path(at))
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .mount(server)
            .await;
    }

    fn page(values: Value) -> Value {
        json!({ "isLast": true, "values": values })
    }

    /// The site described by the module.
    pub(crate) async fn site() -> MockServer {
        let server = MockServer::start().await;
        let field = json!({
            "id": "customfield_1", "name": "Gate", "description": "old words",
            "searcherKey": "com.atlassian.jira.plugin.system.customfieldtypes:multiselectsearcher",
            "projectsCount": 2, "contextsCount": 2, "screensCount": 1,
            "schema": {"custom": "com.atlassian.jira.plugin.system.customfieldtypes:select"},
        });
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/search"))
            .and(query_param("id", "customfield_1"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([field]))))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/search"))
            .and(query_param("query", "gate"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page(json!([
                field,
                {"id": "customfield_9", "name": "Gate keeper"},
            ]))))
            .mount(&server)
            .await;
        mount(&server, "GET", "/rest/api/3/field/search", page(json!([]))).await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/field/search/trashed"))
            .and(query_param("id", "customfield_8"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(page(json!([{"id": "customfield_8", "name": "Gone"}]))),
            )
            .mount(&server)
            .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/field/search/trashed",
            page(json!([])),
        )
        .await;
        mount(
            &server,
            "GET",
            "/rest/api/3/field",
            json!([
                {"id": "summary", "name": "Summary", "custom": false},
                {"id": "customfield_2", "name": "Team size", "custom": true},
                {"id": "customfield_3", "name": "Region", "custom": true},
            ]),
        )
        .await;

        mount(
            &server,
            "GET",
            "/rest/api/3/field/customfield_1/association/project",
            page(json!([{"projectId": "10001"}, {"projectId": "10002"}])),
        )
        .await;
        let context = "/rest/api/3/field/customfield_1/context";
        mount(
            &server,
            "GET",
            context,
            page(json!([
                {"id": "100", "name": "Everyone", "isGlobalContext": true, "isAnyIssueType": true},
                {"id": "200", "name": "Ours", "description": "mine", "isAnyIssueType": false},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{context}/projectmapping"),
            page(json!([
                {"contextId": "100", "isGlobalContext": true},
                {"contextId": "200", "projectId": "10001"},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{context}/issuetypemapping"),
            page(json!([
                {"contextId": "100", "isAnyIssueType": true},
                {"contextId": "200", "issueTypeId": "3"},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{context}/100/option"),
            page(json!([{"id": "1", "value": "Yes"}, {"id": "2", "value": "No"}])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{context}/200/option"),
            page(json!([
                {"id": "3", "value": "Fruit"},
                {"id": "4", "value": "Apple", "optionId": "3"},
            ])),
        )
        .await;

        for (id, key, style) in [
            ("10001", "OWN", "classic"),
            ("10002", "OTHER", "classic"),
            ("10003", "NEW", "classic"),
            ("10009", "TEAM", "next-gen"),
        ] {
            let project = json!({"id": id, "key": key, "name": key, "style": style});
            for by in [key, id] {
                mount(
                    &server,
                    "GET",
                    &format!("/rest/api/3/project/{by}"),
                    project.clone(),
                )
                .await;
            }
        }
        mount(
            &server,
            "GET",
            "/rest/api/3/project/search",
            page(json!([
                {"id": "10001", "key": "OWN"},
                {"id": "10002", "key": "OTHER"},
                {"id": "10003", "key": "NEW"},
            ])),
        )
        .await;
        mount(
            &server,
            "POST",
            "/rest/api/3/search/approximate-count",
            json!({"count": 5}),
        )
        .await;

        let schemes = "/rest/api/3/config/fieldschemes";
        let default = json!({"id": 1, "name": "Default", "isDefault": true, "fieldsCount": 1});
        let own = json!({"id": "7", "name": "Ours", "description": "d", "fieldsCount": 2});
        mount(&server, "GET", schemes, page(json!([default, own]))).await;
        mount(&server, "GET", &format!("{schemes}/1"), default).await;
        mount(&server, "GET", &format!("{schemes}/7"), own).await;
        Mock::given(method("GET"))
            .and(path(format!("{schemes}/projects")))
            .respond_with(|request: &wiremock::Request| {
                let values: Vec<Value> = request
                    .url
                    .query_pairs()
                    .filter(|(name, _)| name == "projectId")
                    .filter_map(|(_, id)| id.parse::<u64>().ok())
                    .map(|id| {
                        let scheme = if id == 10003 { 1 } else { 7 };
                        json!({"projectId": id, "schemeId": scheme})
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(page(json!(values)))
            })
            .mount(&server)
            .await;
        mount(
            &server,
            "GET",
            &format!("{schemes}/7/projects"),
            page(json!([
                {"id": "10001", "key": "OWN", "name": "Own"},
                {"id": "10002", "key": "OTHER", "name": "Other"},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{schemes}/1/projects"),
            page(json!([
                {"id": "10003", "key": "NEW", "name": "New"},
                {"id": "10004", "key": "OLD", "name": "Old", "deleted": true},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{schemes}/7/fields"),
            page(json!([
                {
                    "fieldId": "customfield_2",
                    "allowedOperations": ["REMOVE", "CHANGE_REQUIRED", "CHANGE_DESCRIPTION"],
                    "parameters": {"isRequired": false, "description": "how many"},
                    "restrictedToWorkTypes": ["3"],
                    "workTypeParameters": [{"workTypeId": 3, "isRequired": true}],
                },
                {"fieldId": "summary", "allowedOperations": [], "parameters": {"isRequired": true}},
            ])),
        )
        .await;
        mount(
            &server,
            "GET",
            &format!("{schemes}/1/fields"),
            page(json!([
                {"fieldId": "customfield_3", "parameters": {"isRequired": true}},
                {"fieldId": "summary", "parameters": {"isRequired": false}},
            ])),
        )
        .await;
        // Anything else read is a 404, as for something the site does not have.
        Mock::given(method("GET"))
            .and(path_regex(".*"))
            .respond_with(
                ResponseTemplate::new(404)
                    .set_body_json(json!({"errorMessages": ["not on this site"]})),
            )
            .with_priority(200)
            .mount(&server)
            .await;
        server
    }

    /// The writes `server` received: every request but a `GET` and the issue
    /// count, which is a `POST` that reads.
    pub(crate) async fn writes(server: &MockServer) -> Vec<String> {
        super::writes_sent(server)
            .await
            .into_iter()
            .filter(|w| !w.ends_with("/search/approximate-count"))
            .collect()
    }

    /// The body of the last write `server` received.
    pub(crate) async fn last_body(server: &MockServer) -> Value {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .rev()
            .find(|r| r.method.as_str() != "GET" && !r.url.path().ends_with("approximate-count"))
            .and_then(|r| serde_json::from_slice(&r.body).ok())
            .unwrap_or(Value::Null)
    }
}
