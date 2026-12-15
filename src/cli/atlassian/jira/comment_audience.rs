//! The check made before a command or tool adds a Jira comment, and the
//! comment `jira comment add` sends (rust-works/jiraiya#757).
//!
//! A comment on an issue of a Service Management project is shown to its
//! customers unless it is created as an internal one, which is easy to miss,
//! the more so for an agent writing through MCP. So the issue's project type is
//! read before an ordinary comment is sent: such a comment is warned of, and
//! when the type cannot be read nothing is sent.

use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::atlassian::adf_validated::ValidatedAdfDocument;
use crate::atlassian::client::{comment_body, AtlassianClient, ISSUE_LINK_COMMENT};
use crate::atlassian::jira_bulk::{describe_keys, issue_count};
use crate::atlassian::jira_comment_audience::{
    edits_comments, internal_comment_body, internal_comment_text, CommentAudience,
};
use crate::atlassian::jira_deployment::ServerDcGap;
use crate::atlassian::jira_types::JiraVisibility;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::warnings;
use crate::cli::atlassian::jira::comment::comment_added_message;
use crate::cli::atlassian::jira::visibility::Caller;

/// What adds an ordinary comment, which says how to add an internal one
/// instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AddedBy {
    /// `jira comment add`, MCP `jira_comment`.
    CommentAdd,
    /// A transition's comment.
    Transition,
    /// The comment of a new issue link: `jira link create --comment`, MCP
    /// `jira_link_create` `comment`.
    LinkCreate,
    /// A wiki markup comment on Server and Data Center.
    WikiComment,
}

impl AddedBy {
    /// How `caller` keeps the note to the team instead.
    fn instead(self, caller: Caller) -> &'static str {
        match self {
            Self::CommentAdd => caller.either(
                "For a note to the team only, use `--internal`",
                "For a note to the team only, pass `internal: true`",
            ),
            Self::Transition => caller.either(
                "For a note to the team only, run the transition without `--comment` and add the \
                 note with `jira comment add --internal`",
                "For a note to the team only, run the transition without `comment` and add the \
                 note with `jira_comment` (`action: \"add\"`, `internal: true`)",
            ),
            Self::WikiComment => {
                "jiraiya adds no internal comment on Server and Data Center: for a note to the \
                 team only, add it in Jira"
            }
            Self::LinkCreate => caller.either(
                "For a note to the team only, create the link without `--comment` and add the \
                 note with `jira comment add --internal`",
                "For a note to the team only, create the link without `comment` and add the \
                 note with `jira_comment` (`action: \"add\"`, `internal: true`)",
            ),
        }
    }
}

/// The warning for an ordinary comment on `key`, whose audience is `audience`;
/// none where there are no customers. A restricted comment is warned of too:
/// whether a restriction hides it from customers is not known.
fn public_comment_warning(
    key: &str,
    audience: &CommentAudience,
    restricted: bool,
    added_by: AddedBy,
    caller: Caller,
) -> Option<String> {
    let seen = match audience {
        CommentAudience::Team(_) => return None,
        CommentAudience::Customers => format!(
            "{key} is in a Jira Service Management project, where an ordinary comment is public: \
             customers who can see the request can see it"
        ),
        CommentAudience::Unrecognised(kind) => format!(
            "{key} is in a project of type {kind:?}, for which jiraiya does not know whether \
             customers can see an ordinary comment"
        ),
    };
    let restriction = if restricted {
        ". Whether its visibility restriction hides it from them is not known"
    } else {
        ""
    };
    Some(format!("{seen}{restriction}. {}", added_by.instead(caller)))
}

/// Checks who sees an ordinary comment about to be added to `key`, restricted
/// to `visibility`, and warns when that may be customers.
///
/// # Errors
///
/// When the issue's project type cannot be read, so that the comment is not
/// sent without knowing; or on Server and Data Center, where jiraiya adds no
/// comment.
pub(crate) async fn check_public_comment(
    client: &AtlassianClient,
    key: &str,
    visibility: Option<&JiraVisibility>,
    added_by: AddedBy,
    caller: Caller,
) -> Result<()> {
    client.require_jira_cloud("Adding a Jira comment", ServerDcGap::RichText)?;
    warn_public_comment(client, key, visibility, added_by, caller).await
}

/// [`check_public_comment`] of a wiki markup comment, which only Server and
/// Data Center take.
pub(crate) async fn check_wiki_comment_audience(
    client: &AtlassianClient,
    key: &str,
    visibility: Option<&JiraVisibility>,
    added_by: AddedBy,
    caller: Caller,
) -> Result<()> {
    client.require_jira_wiki()?;
    warn_public_comment(client, key, visibility, added_by, caller).await
}

/// Reads who would see an ordinary comment on `key`, and warns when that may
/// be customers.
async fn warn_public_comment(
    client: &AtlassianClient,
    key: &str,
    visibility: Option<&JiraVisibility>,
    added_by: AddedBy,
    caller: Caller,
) -> Result<()> {
    let audience = read_audience(client, key).await?;
    if let Some(warning) =
        public_comment_warning(key, &audience, visibility.is_some(), added_by, caller)
    {
        warnings::report(warning);
    }
    Ok(())
}

/// Checks who may see the comment of a new link between `inward` and
/// `outward`, and warns when that may be customers.
///
/// Jira has been seen to add the comment to the inward issue, but Atlassian's
/// description of the operation names the outward one, so the projects of both
/// are read.
///
/// # Errors
///
/// When either issue's project type cannot be read, so that the comment is not
/// sent without knowing; or on Server and Data Center, where jiraiya adds no
/// comment.
pub(crate) async fn check_link_comment(
    client: &AtlassianClient,
    inward: &str,
    outward: &str,
    caller: Caller,
) -> Result<()> {
    client.require_jira_cloud(ISSUE_LINK_COMMENT, ServerDcGap::RichText)?;
    let on_inward = read_audience(client, inward).await?;
    let on_outward = read_audience(client, outward).await?;
    let warn =
        |key, audience| public_comment_warning(key, audience, false, AddedBy::LinkCreate, caller);
    if let Some(warning) = warn(inward, &on_inward) {
        warnings::report(warning);
    }
    // With customers on the inward issue, the outward one adds nothing. A
    // type that is only unrecognised there does not stand in for it.
    if on_inward == CommentAudience::Customers {
        return Ok(());
    }
    if let Some(warning) = warn(outward, &on_outward) {
        warnings::report(format!(
            "Jira has been seen to add a link's comment to the inward issue ({inward}), but \
             Atlassian describes it as added to the outward one, so check where it lands. \
             {warning}"
        ));
    }
    Ok(())
}

/// [`AtlassianClient::comment_audience`], saying why a failure sends nothing.
async fn read_audience(client: &AtlassianClient, key: &str) -> Result<CommentAudience> {
    client.comment_audience(key).await.with_context(|| {
        format!(
            "could not tell whether {key} is in a Jira Service Management project, where \
             customers see comments, so nothing was sent"
        )
    })
}

/// Checks a bulk edit of `edits` and `actions` on the issues `keys` that adds
/// a comment to each, and warns of those whose customers may see it. Any other
/// bulk edit reads nothing.
///
/// # Errors
///
/// When the project type of any of the issues cannot be read, so that the
/// comments are not sent without knowing.
pub(crate) async fn check_bulk_comment(
    client: &AtlassianClient,
    keys: &[String],
    edits: &Value,
    actions: &[String],
    caller: Caller,
) -> Result<()> {
    if !edits_comments(edits, actions) {
        return Ok(());
    }
    let audience = client.bulk_comment_audience(keys).await.context(
        "could not tell which of the selected issues are in a Jira Service Management project, \
         where customers see comments, so nothing was sent",
    )?;
    let instead = caller.either(
        "For a note to the team only, leave the comment out of the bulk edit and add it to each \
         with `jira comment add --internal`",
        "For a note to the team only, leave the comment out of the bulk edit and add it to each \
         with `jira_comment` (`action: \"add\"`, `internal: true`)",
    );
    if !audience.customers.is_empty() {
        warnings::report(format!(
            "this bulk edit adds an ordinary comment to {} of a Jira Service Management project \
             ({}), where it is public: customers who can see a request can see it. {instead}",
            issue_count(audience.customers.len()),
            describe_keys(&audience.customers)
        ));
    }
    if !audience.unrecognised.is_empty() {
        warnings::report(format!(
            "this bulk edit adds an ordinary comment to {} ({}) in a project of a type for which \
             jiraiya does not know whether customers can see it. {instead}",
            issue_count(audience.unrecognised.len()),
            describe_keys(&audience.unrecognised)
        ));
    }
    Ok(())
}

/// The comment `jira comment add` and MCP `jira_comment` add, checked as far
/// as it can be before any request.
#[derive(Debug)]
pub(crate) enum NewComment<'a> {
    /// An ordinary comment, through the platform API, restricted when asked.
    Ordinary {
        adf: &'a ValidatedAdfDocument,
        visibility: Option<&'a JiraVisibility>,
    },
    /// An internal comment of a Service Management request, as plain text.
    Internal { text: String },
}

impl<'a> NewComment<'a> {
    /// The comment of `adf`: an `internal` one, or an ordinary one restricted
    /// to `visibility`.
    ///
    /// # Errors
    ///
    /// When an internal comment is given a restriction, which the Service
    /// Management API does not take, or holds more than plain text.
    pub(crate) fn new(
        adf: &'a ValidatedAdfDocument,
        visibility: Option<&'a JiraVisibility>,
        internal: bool,
        caller: Caller,
    ) -> Result<Self> {
        if !internal {
            return Ok(Self::Ordinary { adf, visibility });
        }
        if visibility.is_some() {
            bail!(
                "an internal comment takes no visibility restriction (the Service Management \
                 API has none), so nothing was posted: give {} or the restriction, not both",
                caller.either("`--internal`", "`internal`")
            );
        }
        Ok(Self::Internal {
            text: internal_comment_text(adf)?,
        })
    }

    /// Reads who would see this comment on `key`: warns of an ordinary one
    /// that customers may see, and refuses an internal one where there are no
    /// customers.
    async fn check(&self, client: &AtlassianClient, key: &str, caller: Caller) -> Result<()> {
        match self {
            Self::Ordinary { visibility, .. } => {
                check_public_comment(client, key, *visibility, AddedBy::CommentAdd, caller).await
            }
            Self::Internal { .. } => {
                client
                    .require_jira_cloud("Adding an internal Jira comment", ServerDcGap::RichText)?;
                if let CommentAudience::Team(kind) = read_audience(client, key).await? {
                    bail!(
                        "{key} is in a {kind} project, not a Jira Service Management one, so it \
                         has no internal comments and nothing was posted. Leave out {} to add an \
                         ordinary comment",
                        caller.either("`--internal`", "`internal`")
                    );
                }
                Ok(())
            }
        }
    }

    /// Checks and adds the comment to `key`, and returns the line reporting
    /// it. An internal comment that cannot be added is an error: no ordinary
    /// one is added in its place.
    pub(crate) async fn add(
        &self,
        client: &AtlassianClient,
        key: &str,
        caller: Caller,
    ) -> Result<String> {
        self.check(client, key, caller).await?;
        match self {
            Self::Ordinary { adf, visibility } => {
                let created = client.add_comment(key, adf, *visibility).await?;
                comment_added_message(key, &created, *visibility, caller)
            }
            Self::Internal { text } => {
                let id = client.add_internal_comment(key, text).await?;
                Ok(format!("Internal comment {id} added to {key}."))
            }
        }
    }

    /// Checks the comment as [`Self::add`] does, and returns what adding it to
    /// `key` would do and send, without sending it.
    pub(crate) async fn preview(
        &self,
        client: &AtlassianClient,
        key: &str,
        caller: Caller,
    ) -> Result<CommentPreview> {
        let (outcome, url, body) = match self {
            Self::Ordinary { adf, visibility } => {
                let url = client.jira_api_url(&format!(
                    "issue/{}/comment",
                    path_segment("issue key", key)?
                ));
                let outcome = match visibility {
                    Some(v) => format!("A comment restricted to {v} would be added to {key}."),
                    None => format!("A comment would be added to {key}."),
                };
                (outcome, url, comment_body(adf, *visibility)?)
            }
            Self::Internal { text } => (
                format!(
                    "An internal comment would be added to {key}. Jira refuses it if the issue \
                     is not a customer request, and then nothing is posted."
                ),
                client.internal_comment_url(key)?,
                internal_comment_body(text),
            ),
        };
        self.check(client, key, caller).await?;
        Ok(CommentPreview {
            outcome,
            path: client.path_of(&url),
            body,
        })
    }
}

/// What a dry run of a [`NewComment`] shows.
#[derive(Debug)]
pub(crate) struct CommentPreview {
    /// What the call would do, naming the issue.
    pub(crate) outcome: String,
    /// The path the `POST` would go to.
    pub(crate) path: String,
    /// The request body.
    pub(crate) body: Value,
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::adf_validated::body_to_validated_adf;
    use crate::atlassian::jira_comment_audience::mount_project_type;
    use crate::atlassian::jira_types::JiraVisibilityType;

    const PUBLIC: &str = "/rest/api/3/issue/SD-1/comment";
    const INTERNAL: &str = "/rest/servicedeskapi/request/SD-1/comment";

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn role() -> JiraVisibility {
        JiraVisibility::from_parts(
            "comment",
            JiraVisibilityType::Role,
            Some("Developers".to_string()),
            None,
        )
        .unwrap()
    }

    async fn mount_public(server: &MockServer, expected: u64) {
        Mock::given(method("POST"))
            .and(path(PUBLIC))
            .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": "5"})))
            .expect(expected)
            .mount(server)
            .await;
    }

    /// Adds a comment and returns its result with the warnings reported.
    async fn add(
        server: &MockServer,
        visibility: Option<&JiraVisibility>,
        internal: bool,
        caller: Caller,
    ) -> (Result<String>, Vec<String>) {
        let adf = body_to_validated_adf("note").unwrap();
        let client = client(server);
        warnings::collect(async {
            NewComment::new(&adf, visibility, internal, caller)?
                .add(&client, "SD-1", caller)
                .await
        })
        .await
    }

    fn paths(requests: &[wiremock::Request]) -> Vec<String> {
        requests
            .iter()
            .map(|r| format!("{} {}", r.method, r.url.path()))
            .collect()
    }

    #[tokio::test]
    async fn an_ordinary_comment_on_a_service_project_is_warned_of() {
        for (caller, names) in [
            (Caller::Cli, "`--internal`"),
            (Caller::Mcp, "internal: true"),
        ] {
            let server = MockServer::start().await;
            mount_project_type(&server, "SD-1", "service_desk").await;
            mount_public(&server, 1).await;
            let (result, warned) = add(&server, None, false, caller).await;
            assert_eq!(result.unwrap(), "Comment 5 added to SD-1.");
            let [warning] = warned.as_slice() else {
                panic!("{warned:?}")
            };
            assert!(
                warning.contains("SD-1 is in a Jira Service Management"),
                "{warning}"
            );
            assert!(
                warning.contains("customers who can see the request"),
                "{warning}"
            );
            assert!(warning.contains(names), "{warning}");
            assert!(!warning.contains("restriction"), "{warning}");
        }
    }

    #[test]
    fn a_restriction_does_not_silence_the_warning() {
        let warning = public_comment_warning(
            "SD-1",
            &CommentAudience::Customers,
            true,
            AddedBy::CommentAdd,
            Caller::Cli,
        )
        .unwrap();
        assert!(
            warning.contains("restriction hides it from them is not known"),
            "{warning}"
        );
    }

    #[test]
    fn a_transition_comment_says_how_to_add_an_internal_note() {
        for (caller, names) in [
            (Caller::Cli, "jira comment add --internal"),
            (Caller::Mcp, "`jira_comment`"),
        ] {
            let warning = public_comment_warning(
                "SD-1",
                &CommentAudience::Customers,
                false,
                AddedBy::Transition,
                caller,
            )
            .unwrap();
            assert!(warning.contains("run the transition without"), "{warning}");
            assert!(warning.contains(names), "{warning}");
        }
    }

    #[tokio::test]
    async fn a_project_with_no_customers_is_not_warned_of() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "software").await;
        mount_public(&server, 1).await;
        let (result, warned) = add(&server, None, false, Caller::Cli).await;
        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn an_unrecognised_project_type_is_warned_of() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "customer_service").await;
        mount_public(&server, 1).await;
        let (result, warned) = add(&server, None, false, Caller::Cli).await;
        result.unwrap();
        assert!(
            warned[0].contains("type \"customer_service\""),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn an_unread_project_type_sends_no_comment() {
        for internal in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .respond_with(ResponseTemplate::new(500))
                .mount(&server)
                .await;
            let (result, _) = add(&server, None, internal, Caller::Cli).await;
            let err = format!("{:#}", result.unwrap_err());
            assert!(err.contains("could not tell whether SD-1"), "{err}");
            assert!(err.contains("nothing was sent"), "{err}");
            let requests = server.received_requests().await.unwrap();
            assert!(
                requests.iter().all(|r| r.method.as_str() == "GET"),
                "{requests:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_internal_comment_uses_the_service_management_api_alone() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        Mock::given(method("POST"))
            .and(path(INTERNAL))
            .respond_with(
                ResponseTemplate::new(201).set_body_json(json!({"id": "9", "public": false})),
            )
            .expect(1)
            .mount(&server)
            .await;
        mount_public(&server, 0).await;
        let (result, warned) = add(&server, None, true, Caller::Cli).await;
        assert_eq!(result.unwrap(), "Internal comment 9 added to SD-1.");
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn a_refused_internal_comment_is_never_posted_as_an_ordinary_one() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        Mock::given(method("POST"))
            .and(path(INTERNAL))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        mount_public(&server, 0).await;
        let (result, _) = add(&server, None, true, Caller::Cli).await;
        let err = format!("{:#}", result.unwrap_err());
        assert!(err.contains("no public comment was posted"), "{err}");
        assert_eq!(
            paths(&server.received_requests().await.unwrap()),
            [
                "GET /rest/api/3/issue/SD-1".to_string(),
                format!("POST {INTERNAL}")
            ]
        );
    }

    #[tokio::test]
    async fn an_internal_comment_is_refused_where_there_are_no_customers() {
        for (caller, names) in [(Caller::Cli, "`--internal`"), (Caller::Mcp, "`internal`")] {
            let server = MockServer::start().await;
            mount_project_type(&server, "SD-1", "software").await;
            let (result, _) = add(&server, None, true, caller).await;
            let err = result.unwrap_err().to_string();
            assert!(err.contains("SD-1 is in a software project"), "{err}");
            assert!(err.contains(names), "{err}");
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
        }
    }

    #[tokio::test]
    async fn an_internal_comment_takes_no_restriction_and_nothing_is_sent() {
        let server = MockServer::start().await;
        let role = role();
        let (result, _) = add(&server, Some(&role), true, Caller::Cli).await;
        let err = result.unwrap_err().to_string();
        assert!(err.contains("takes no visibility restriction"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_dry_run_warns_and_sends_nothing() {
        let server = MockServer::start().await;
        mount_project_type(&server, "SD-1", "service_desk").await;
        let adf = body_to_validated_adf("note").unwrap();
        let role = role();
        let client = client(&server);
        let comment = NewComment::new(&adf, Some(&role), false, Caller::Cli).unwrap();
        let (preview, warned) =
            warnings::collect(comment.preview(&client, "SD-1", Caller::Cli)).await;
        let preview = preview.unwrap();
        assert_eq!(preview.path, PUBLIC);
        assert!(
            preview.outcome.contains("restricted to"),
            "{}",
            preview.outcome
        );
        assert_eq!(preview.body["visibility"]["value"], "Developers");
        assert!(warned[0].contains("public"), "{warned:?}");

        let internal = NewComment::new(&adf, None, true, Caller::Cli).unwrap();
        let preview = internal
            .preview(&client, "SD-1", Caller::Cli)
            .await
            .unwrap();
        assert_eq!(preview.path, INTERNAL);
        assert_eq!(preview.body, json!({"body": "note", "public": false}));

        let requests = server.received_requests().await.unwrap();
        assert!(
            requests.iter().all(|r| r.method.as_str() == "GET"),
            "{requests:?}"
        );
    }

    #[tokio::test]
    async fn a_bulk_edit_that_adds_comments_is_checked() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "1", "key": "SD-1",
                 "fields": {"project": {"projectTypeKey": "service_desk"}}},
                {"id": "2", "key": "CS-1",
                 "fields": {"project": {"projectTypeKey": "customer_service"}}},
            ]})))
            .expect(2)
            .mount(&server)
            .await;
        let client = client(&server);
        let keys = ["SD-1", "CS-1"].map(String::from);
        let edits = json!({"richTextFields": [{"fieldId": "comment"}]});
        for (caller, names) in [
            (Caller::Cli, "jira comment add --internal"),
            (Caller::Mcp, "`jira_comment`"),
        ] {
            let (result, warned) =
                warnings::collect(check_bulk_comment(&client, &keys, &edits, &[], caller)).await;
            result.unwrap();
            let [customers, unrecognised] = warned.as_slice() else {
                panic!("{warned:?}")
            };
            assert!(
                customers.contains("1 issue of a Jira Service Management"),
                "{customers}"
            );
            assert!(customers.contains("(SD-1)"), "{customers}");
            assert!(customers.contains(names), "{customers}");
            assert!(unrecognised.contains("(CS-1)"), "{unrecognised}");
        }
    }

    #[tokio::test]
    async fn a_bulk_comment_with_no_customers_is_not_warned_of() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"issues": [
                {"id": "1", "key": "SD-1",
                 "fields": {"project": {"projectTypeKey": "software"}}},
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        let edits = json!({"richTextFields": [{"fieldId": "comment"}]});
        let (result, warned) = warnings::collect(check_bulk_comment(
            &client(&server),
            &["SD-1".to_string()],
            &edits,
            &[],
            Caller::Cli,
        ))
        .await;
        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn a_bulk_edit_without_comments_reads_nothing() {
        let server = MockServer::start().await;
        let edits = json!({"labelsFields": [{"fieldId": "labels"}]});
        check_bulk_comment(
            &client(&server),
            &["SD-1".to_string()],
            &edits,
            &["labels".to_string()],
            Caller::Cli,
        )
        .await
        .unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_bulk_comment_is_not_sent_when_the_projects_cannot_be_read() {
        let server = MockServer::start().await;
        let edits = json!({"richTextFields": [{"fieldId": "comment"}]});
        let err = check_bulk_comment(
            &client(&server),
            &["SD-1".to_string()],
            &edits,
            &[],
            Caller::Cli,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("nothing was sent"), "{err:#}");
    }
}
