//! Granting a view or edit restriction without shutting the caller out of the
//! content (rust-works/jiraiya#469, rust-works/jiraiya#805).
//!
//! `jiraiya confluence restriction grant`, the `confluence_restriction_grant`
//! MCP tool and the bulk restrict ([`super::bulk`]) all decide here what to
//! send, from the restrictions the content has:
//!
//! - Where the operation has no user or group yet, and the one named is not
//!   the caller, the caller is granted it first: a restriction naming only
//!   others would shut the caller out.
//! - Confluence lets someone a view restriction names edit only where an edit
//!   restriction names them too. So the first view restriction on content not
//!   restricted for editing grants the caller `update` before anything else.
//! - A user or group the operation already names is left, with nothing sent.

use anyhow::{bail, Context, Result};

use super::{content_noun, ConfluenceApi, ResolvedRestriction, RestrictionSubject};
use crate::atlassian::confluence_types::{ConfluenceRestrictions, RestrictionReadOptions};
use crate::atlassian::interrupt::{self, Cancelled, NOTHING_SUBMITTED};
use crate::utils::terminal;

/// The user or group a restriction names, and the caller.
#[derive(Debug, Clone)]
pub(super) struct Restriction {
    pub(super) operation: String,
    pub(super) subject: RestrictionSubject,
    /// The caller's account ID.
    caller: String,
}

/// What a grant does with content, by the restrictions it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Grant {
    /// The subject is already named.
    InPlace,
    /// The subject is granted, after what keeps the caller's own access.
    Needed(CallerGrants),
}

/// What the caller is granted before the subject of a restriction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct CallerGrants {
    /// The caller is granted `update` first. Confluence lets someone a view
    /// restriction names edit only where an edit restriction names them too,
    /// so the first view restriction on content would otherwise leave the
    /// caller unable to edit it.
    keep_editing: bool,
    /// The caller is granted the operation before the subject: a restriction
    /// naming only others would shut the caller out.
    caller_first: bool,
}

impl CallerGrants {
    /// Whether the caller is granted anything.
    const fn any(self) -> bool {
        self.keep_editing || self.caller_first
    }

    /// What a dry run says of the grants to the caller.
    pub(super) fn foretold(self, operation: &str) -> Option<String> {
        match (self.keep_editing, self.caller_first) {
            (true, true) => Some(format!(
                "not restricted for {operation} yet, so you are granted it too, and update, so \
                 that you can still edit"
            )),
            (true, false) => Some("you are granted update too, so that you can still edit".into()),
            (false, true) => Some(format!(
                "not restricted for {operation} yet, so you are granted it too"
            )),
            (false, false) => None,
        }
    }

    /// What is said once the caller was granted something as well.
    pub(super) fn granted_too(self) -> Option<String> {
        let said = match (self.keep_editing, self.caller_first) {
            (true, true) => "you were granted it too, and update",
            (true, false) => "you were granted update too",
            (false, true) => "you were granted it too",
            (false, false) => return None,
        };
        Some(said.to_string())
    }
}

impl Restriction {
    /// What granting this does with content that has the restrictions `on`.
    pub(super) fn grant(&self, on: &ConfluenceRestrictions) -> Grant {
        let restricted = |operation: &str| {
            on.restrictions.iter().any(|entry| {
                entry.operation == operation
                    && (!entry.users.is_empty() || !entry.groups.is_empty())
            })
        };
        let in_place = on
            .restrictions
            .iter()
            .filter(|entry| entry.operation == self.operation)
            .any(|entry| match &self.subject {
                RestrictionSubject::User(id) => entry
                    .users
                    .iter()
                    .any(|user| user.account_id.as_deref() == Some(id.as_str())),
                RestrictionSubject::Group(group) => {
                    entry.groups.iter().any(|named| named.id == group.id)
                }
            });
        if in_place {
            return Grant::InPlace;
        }
        let first = !restricted(&self.operation);
        let is_caller = matches!(&self.subject, RestrictionSubject::User(id) if *id == self.caller);
        Grant::Needed(CallerGrants {
            keep_editing: first && self.operation == "read" && !restricted("update"),
            caller_first: first && !is_caller,
        })
    }

    /// The grants to send, as operation and subject: those that keep the
    /// caller's access, then the one asked for.
    fn grants(&self, caller: CallerGrants) -> Vec<(&str, RestrictionSubject)> {
        let me = || RestrictionSubject::User(self.caller.clone());
        let mut grants = Vec::new();
        if caller.keep_editing {
            grants.push(("update", me()));
        }
        if caller.caller_first {
            grants.push((self.operation.as_str(), me()));
        }
        grants.push((self.operation.as_str(), self.subject.clone()));
        grants
    }
}

/// The context of a grant that failed after others to the caller were made on
/// the same content.
#[derive(Debug)]
pub(super) struct HalfGranted(String);

impl std::fmt::Display for HalfGranted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

/// The requests of a grant on one content, in the order to send them, each
/// with its operation. The last is the one asked for.
type Requests = Vec<(String, ResolvedRestriction)>;

/// One grant as read from the site: who it names and what would be sent.
#[derive(Debug, Clone)]
pub struct RestrictionGrantPlan {
    /// The content by its type: `page 123`.
    content: String,
    restriction: Restriction,
    grant: Grant,
    requests: Requests,
}

impl RestrictionGrantPlan {
    /// The content, named by its type: `page 123`, `blog post 456`.
    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    /// The user or group the grant names.
    #[must_use]
    pub fn subject(&self) -> &RestrictionSubject {
        &self.restriction.subject
    }

    /// Whether the restriction already names the subject, so that nothing is
    /// to be sent.
    #[must_use]
    pub fn is_in_place(&self) -> bool {
        self.grant == Grant::InPlace
    }

    /// What a dry run says the caller is granted besides, if anything.
    #[must_use]
    pub fn foretold(&self) -> Option<String> {
        match self.grant {
            Grant::InPlace => None,
            Grant::Needed(caller) => caller.foretold(&self.restriction.operation),
        }
    }

    /// What is said, once the grant is made, of what the caller was granted
    /// besides, if anything.
    #[must_use]
    pub fn granted_too(&self) -> Option<String> {
        match self.grant {
            Grant::InPlace => None,
            Grant::Needed(caller) => caller.granted_too(),
        }
    }

    /// The URLs the grant puts to, in order. None when the subject is already
    /// named.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    pub(crate) fn urls(&self) -> impl Iterator<Item = &str> {
        self.requests.iter().map(|(_, request)| request.url())
    }
}

impl ConfluenceApi {
    /// The restriction of `subject` for `operation`, with the caller read.
    pub(super) async fn named_restriction(
        &self,
        operation: &str,
        subject: RestrictionSubject,
    ) -> Result<Restriction> {
        Ok(Restriction {
            operation: operation.to_string(),
            subject,
            caller: self.current_account_id().await?,
        })
    }

    /// Fails unless the user `restriction` names, when not the caller, can be
    /// looked up. It is asked before the caller is granted anything ahead of
    /// them: an account ID that names nobody would leave content restricted to
    /// the caller.
    pub(super) async fn ensure_user_exists(&self, restriction: &Restriction) -> Result<()> {
        let RestrictionSubject::User(id) = &restriction.subject else {
            return Ok(());
        };
        if *id == restriction.caller {
            return Ok(());
        }
        let user = self
            .client
            .get_confluence_user(id)
            .await
            .context("Failed to look up the user; nothing was changed")?;
        if let Some(why) = user.error {
            bail!("The user {id} cannot be looked up ({why}), so nothing was changed");
        }
        Ok(())
    }

    /// The requests that grant `restriction` on content `id`, with what keeps
    /// the caller's access, all made before any is sent.
    fn grant_requests(
        &self,
        id: &str,
        restriction: &Restriction,
        caller: CallerGrants,
    ) -> Result<Requests> {
        restriction
            .grants(caller)
            .into_iter()
            .map(|(operation, subject)| {
                let request = self.restriction_on(id, operation, subject)?;
                Ok((operation.to_string(), request))
            })
            .collect()
    }

    /// Grants `restriction` on content `id`, after what `caller` says keeps
    /// the caller's access. Returns false, with nothing sent, when the work
    /// was cancelled first.
    pub(super) async fn send_grants(
        &self,
        id: &str,
        restriction: &Restriction,
        caller: CallerGrants,
    ) -> Result<bool> {
        let requests = self.grant_requests(id, restriction, caller)?;
        let asked = format!("the {} restriction", restriction.operation);
        self.send_grant_requests(&requests, &asked).await
    }

    /// Sends `requests` in order, `asked` naming the grant asked for in the
    /// error of one that is sent alone. Returns false, with nothing sent, when
    /// the work was cancelled first.
    ///
    /// # Errors
    ///
    /// At the first grant that fails, with nothing after it sent. The error is
    /// [`HalfGranted`] when grants before it were made.
    async fn send_grant_requests(&self, requests: &Requests, asked: &str) -> Result<bool> {
        if interrupt::requested() {
            return Ok(false);
        }
        let mut made: Vec<&str> = Vec::new();
        for (operation, request) in requests {
            if made.is_empty() {
                self.grant_restriction(request).await.with_context(|| {
                    if requests.len() == 1 {
                        format!("Could not grant {asked}")
                    } else {
                        format!(
                            "Could not grant you the {operation} restriction first, so nothing \
                             else was sent"
                        )
                    }
                })?;
            } else {
                // Once a grant is made, a cancel does not leave it alone on
                // the content.
                interrupt::run_to_end(self.grant_restriction(request))
                    .await
                    .map_err(|error| {
                        let (noun, stays) = if made.len() == 1 {
                            ("restriction", "it stays")
                        } else {
                            ("restrictions", "they stay")
                        };
                        error.context(HalfGranted(format!(
                            "You were granted the {} {noun} first, and {stays}",
                            made.join(" and ")
                        )))
                    })?;
            }
            made.push(operation);
        }
        Ok(true)
    }

    /// Reads what granting a user or group a `read` or `update` restriction on
    /// content `content_id` would send. It changes nothing, and is all a dry
    /// run does.
    ///
    /// The ID, operation and subject are checked and a group looked up, as
    /// [`Self::resolve_restriction`] does, then the caller and the content's
    /// restrictions are read. Where the caller is to be granted ahead of
    /// another user, that user is looked up too.
    ///
    /// # Errors
    ///
    /// When any of those fails: content that is missing or in the trash is
    /// refused as such.
    pub async fn plan_restriction_grant(
        &self,
        content_id: &str,
        operation: &str,
        account_id: Option<&str>,
        group: Option<&str>,
    ) -> Result<RestrictionGrantPlan> {
        let asked = self
            .resolve_restriction(content_id, operation, account_id, group)
            .await?;
        let restriction = self.named_restriction(operation, asked.subject).await?;
        let on = match self
            .get_content_restrictions(content_id, RestrictionReadOptions::default())
            .await
        {
            Ok(on) => on,
            Err(err) => {
                return Err(self
                    .explain_unread_restrictions(err, content_id, "granted")
                    .await)
            }
        };
        let noun = terminal::line(content_noun(on.content_type.as_deref()));
        let grant = restriction.grant(&on);
        let requests = match grant {
            Grant::InPlace => Vec::new(),
            Grant::Needed(caller) => {
                // A grant sent alone leaves nothing behind when the user it
                // names turns out to be nobody.
                if caller.any() {
                    self.ensure_user_exists(&restriction).await?;
                }
                self.grant_requests(content_id, &restriction, caller)?
            }
        };
        Ok(RestrictionGrantPlan {
            content: format!("{noun} {content_id}"),
            restriction,
            grant,
            requests,
        })
    }

    /// Sends the grants of `plan`, in order. A plan whose subject is already
    /// named sends nothing.
    ///
    /// # Errors
    ///
    /// When a grant fails, saying which grants to the caller stay; nothing
    /// after it is sent. When the work is cancelled before the first
    /// ([`Cancelled`]).
    pub async fn apply_restriction_grant(&self, plan: &RestrictionGrantPlan) -> Result<()> {
        if plan.requests.is_empty() {
            return Ok(());
        }
        let asked = format!(
            "the {} restriction on {} to {}",
            plan.restriction.operation,
            plan.content,
            terminal::line(&plan.restriction.subject.label())
        );
        let sent = self
            .send_grant_requests(&plan.requests, &asked)
            .await
            .map_err(|error| {
                // A grant sent alone already says what failed.
                if plan.requests.len() == 1 {
                    return error;
                }
                error.context(format!("Could not grant {asked}"))
            })?;
        if !sent {
            return Err(Cancelled(NOTHING_SUBMITTED.to_string()).into());
        }
        Ok(())
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::super::bulk::test_site::{
        api, mount, mount_people, mount_restrictions, writes, ME, OTHER,
    };
    use super::*;
    use crate::atlassian::interrupt::test_support::{cancelled, CancelOnRequest};

    /// The account IDs and group IDs one operation names.
    type Named = (&'static [&'static str], &'static [&'static str]);

    const NOBODY: Named = (&[], &[]);

    /// The view and edit restrictions content has, the grant of an operation
    /// to a user (or with none the group `devs`), the paths it sends and what
    /// it foretells.
    type Case = (
        Named,
        Named,
        &'static str,
        Option<&'static str>,
        Vec<String>,
        Option<&'static str>,
    );

    fn at(tail: &str) -> String {
        format!("/wiki/rest/api/content/1/restriction/byOperation/{tail}")
    }

    fn me(operation: &str) -> String {
        format!("{}?accountId={ME}", at(&format!("{operation}/user")))
    }

    fn other(operation: &str) -> String {
        format!("{}?accountId={OTHER}", at(&format!("{operation}/user")))
    }

    fn devs(operation: &str) -> String {
        at(&format!("{operation}/byGroupId/g1"))
    }

    /// A site where content `1` has these view and edit restrictions.
    async fn site(read: Named, update: Named) -> MockServer {
        let server = MockServer::start().await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", read, update).await;
        server
    }

    /// Plans granting `operation` on content `1` to the user `account_id`, or
    /// with none to the group `devs`.
    async fn plan(
        server: &MockServer,
        operation: &str,
        account_id: Option<&str>,
    ) -> Result<RestrictionGrantPlan> {
        let group = account_id.is_none().then_some("devs");
        api(server)
            .plan_restriction_grant("1", operation, account_id, group)
            .await
    }

    /// The paths and queries `plan` would put to.
    fn paths(server: &MockServer, plan: &RestrictionGrantPlan) -> Vec<String> {
        plan.urls()
            .map(|url| url.strip_prefix(&server.uri()).unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn what_a_grant_sends_keeps_the_caller_able_to_edit() {
        const TOO_AND_UPDATE: &str = "not restricted for read yet, so you are granted it too, and \
                                      update, so that you can still edit";
        const UPDATE_TOO: &str = "you are granted update too, so that you can still edit";
        const READ_TOO: &str = "not restricted for read yet, so you are granted it too";
        const EDIT_TOO: &str = "not restricted for update yet, so you are granted it too";
        let cases: [Case; 8] = [
            (
                NOBODY,
                NOBODY,
                "read",
                Some(ME),
                vec![me("update"), me("read")],
                Some(UPDATE_TOO),
            ),
            (
                NOBODY,
                NOBODY,
                "read",
                Some(OTHER),
                vec![me("update"), me("read"), other("read")],
                Some(TOO_AND_UPDATE),
            ),
            (
                NOBODY,
                (&[OTHER], &[]),
                "read",
                None,
                vec![me("read"), devs("read")],
                Some(READ_TOO),
            ),
            (
                NOBODY,
                (&[], &["g1"]),
                "read",
                Some(ME),
                vec![me("read")],
                None,
            ),
            // Viewing was restricted before: nothing is added.
            (
                (&[ME], &[]),
                NOBODY,
                "read",
                Some(OTHER),
                vec![other("read")],
                None,
            ),
            (NOBODY, NOBODY, "update", Some(ME), vec![me("update")], None),
            (
                (&[ME], &[]),
                NOBODY,
                "update",
                Some(OTHER),
                vec![me("update"), other("update")],
                Some(EDIT_TOO),
            ),
            (
                NOBODY,
                (&[ME], &[]),
                "update",
                None,
                vec![devs("update")],
                None,
            ),
        ];
        for (read, update, operation, subject, sent, said) in cases {
            let server = site(read, update).await;
            let plan = plan(&server, operation, subject).await.unwrap();
            let case = format!("{operation} to {subject:?}, with {read:?} and {update:?}");
            assert!(!plan.is_in_place(), "{case}");
            assert_eq!(paths(&server, &plan), sent, "{case}");
            assert_eq!(plan.foretold().as_deref(), said, "{case}");
            assert_eq!(plan.content(), "content 1");
            // Planning changes nothing.
            assert!(writes(&server).await.is_empty(), "{case}");
        }
    }

    #[tokio::test]
    async fn applying_a_plan_sends_its_grants_in_order() {
        let server = site(NOBODY, NOBODY).await;
        for tail in ["update/user", "read/user"] {
            mount(&server, "PUT", &at(tail), 200).await;
        }
        let plan = plan(&server, "read", Some(OTHER)).await.unwrap();
        api(&server).apply_restriction_grant(&plan).await.unwrap();
        assert_eq!(
            plan.granted_too().as_deref(),
            Some("you were granted it too, and update")
        );
        assert_eq!(
            writes(&server).await,
            [me("update"), me("read"), other("read")].map(|path| format!("PUT {path}"))
        );
    }

    #[tokio::test]
    async fn a_subject_already_named_is_sent_nothing() {
        for (operation, subject) in [("read", None), ("update", Some(ME))] {
            let server = site((&[], &["g1"]), (&[ME], &[])).await;
            let plan = plan(&server, operation, subject).await.unwrap();
            assert!(plan.is_in_place());
            assert_eq!(plan.foretold(), None);
            assert_eq!(plan.granted_too(), None);
            assert_eq!(plan.urls().count(), 0);
            api(&server).apply_restriction_grant(&plan).await.unwrap();
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn the_content_is_named_by_its_type() {
        let server = MockServer::start().await;
        mount_people(&server).await;
        Mock::given(method("GET"))
            .and(path("/wiki/rest/api/content/1/restriction"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"results": [{
                    "operation": "read",
                    "restrictions": {"user": {"results": []}, "group": {"results": []}},
                    "content": {"type": "blogpost"}
                }]})),
            )
            .mount(&server)
            .await;
        let plan = plan(&server, "read", Some(ME)).await.unwrap();
        assert_eq!(plan.content(), "blog post 1");
    }

    #[tokio::test]
    async fn a_failed_grant_says_what_stays() {
        for (failing, said, sent) in [
            (
                "update",
                "Could not grant the read restriction on content 1 to user \
                 222222222222222222222222: Could not grant you the update restriction first, so \
                 nothing else was sent",
                1,
            ),
            (
                "read",
                "Could not grant the read restriction on content 1 to user \
                 222222222222222222222222: You were granted the update restriction first, and it \
                 stays",
                2,
            ),
        ] {
            let server = site(NOBODY, NOBODY).await;
            for operation in ["update", "read"] {
                let status = if operation == failing { 400 } else { 200 };
                mount(&server, "PUT", &at(&format!("{operation}/user")), status).await;
            }
            let plan = plan(&server, "read", Some(OTHER)).await.unwrap();
            let error = api(&server)
                .apply_restriction_grant(&plan)
                .await
                .unwrap_err();
            let error = format!("{error:#}");
            assert!(error.starts_with(said), "{error}");
            assert!(error.contains("400"), "{error}");
            assert_eq!(writes(&server).await.len(), sent, "{failing}");
        }
    }

    #[tokio::test]
    async fn a_grant_sent_alone_that_fails_says_so_once() {
        let server = site(NOBODY, NOBODY).await;
        mount(&server, "PUT", &at("update/user"), 403).await;
        let plan = plan(&server, "update", Some(ME)).await.unwrap();
        let error = api(&server)
            .apply_restriction_grant(&plan)
            .await
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Could not grant the update restriction on content 1 to user {ME}")
        );
        assert!(format!("{error:#}").contains("403"), "{error:#}");
    }

    /// A site that answers every user lookup with 404, where content `1` has
    /// these view and edit restrictions.
    async fn site_without_the_user(read: Named, update: Named) -> MockServer {
        let server = MockServer::start().await;
        mount(&server, "GET", "/wiki/rest/api/user", 404).await;
        mount_people(&server).await;
        mount_restrictions(&server, "1", read, update).await;
        server
    }

    /// The caller is granted before the user named, so one who cannot be
    /// looked up is refused before anything is granted.
    #[tokio::test]
    async fn a_user_who_cannot_be_looked_up_is_refused_when_the_caller_goes_first() {
        let server = site_without_the_user(NOBODY, NOBODY).await;
        let error = plan(&server, "read", Some(OTHER)).await.unwrap_err();
        assert!(
            error.to_string().contains("cannot be looked up (HTTP 404"),
            "{error}"
        );
        assert!(writes(&server).await.is_empty());
    }

    /// A grant that adds nothing for the caller, or sends nothing, does not
    /// depend on looking the user up.
    #[tokio::test]
    async fn a_user_is_not_looked_up_where_the_caller_is_granted_nothing() {
        for (read, in_place) in [(&[ME][..], false), (&[OTHER][..], true)] {
            let server = MockServer::start().await;
            mount(&server, "GET", "/wiki/rest/api/user", 404).await;
            mount_people(&server).await;
            mount_restrictions(&server, "1", (read, &[]), (&[], &[])).await;
            let plan = plan(&server, "read", Some(OTHER)).await.unwrap();
            assert_eq!(plan.is_in_place(), in_place);
            let looked_up = server
                .received_requests()
                .await
                .unwrap()
                .iter()
                .any(|request| request.url.path() == "/wiki/rest/api/user");
            assert!(!looked_up);
        }
    }

    #[tokio::test]
    async fn content_whose_restrictions_cannot_be_read_is_granted_nothing() {
        // Missing, in the trash, and refused.
        for (status, trashed, said) in [
            (
                404,
                false,
                "Content 1 does not exist, or you cannot see it, so nothing was granted",
            ),
            (
                404,
                true,
                "Page 1 is in the trash, and Confluence does not give the restrictions of trashed \
                 content, so nothing was granted: restore it first",
            ),
            (
                403,
                false,
                "Could not read the restriction on content 1, so nothing was granted",
            ),
        ] {
            let server = MockServer::start().await;
            mount_people(&server).await;
            mount(
                &server,
                "GET",
                "/wiki/rest/api/content/1/restriction",
                status,
            )
            .await;
            if trashed {
                Mock::given(method("GET"))
                    .and(path("/wiki/api/v2/pages/1"))
                    .respond_with(
                        ResponseTemplate::new(200)
                            .set_body_json(json!({"id": "1", "status": "trashed", "spaceId": "5"})),
                    )
                    .mount(&server)
                    .await;
            }
            let error = plan(&server, "read", Some(ME)).await.unwrap_err();
            assert_eq!(error.to_string(), said);
            assert!(writes(&server).await.is_empty());
        }
    }

    #[tokio::test]
    async fn a_grant_cancelled_before_its_first_request_sends_nothing() {
        let server = site(NOBODY, NOBODY).await;
        let plan = plan(&server, "read", Some(ME)).await.unwrap();
        let error = interrupt::scope(cancelled(), api(&server).apply_restriction_grant(&plan))
            .await
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<Cancelled>().unwrap().0,
            NOTHING_SUBMITTED
        );
        assert!(writes(&server).await.is_empty());
    }

    /// Once the caller is granted something, a cancel does not leave it there
    /// without the grant asked for.
    #[tokio::test]
    async fn a_grant_cancelled_after_its_first_request_is_finished() {
        let server = site(NOBODY, NOBODY).await;
        let token = CancellationToken::new();
        Mock::given(method("PUT"))
            .and(path(at("update/user")))
            .and(query_param("accountId", ME))
            .respond_with(CancelOnRequest {
                token: token.clone(),
                response: ResponseTemplate::new(200).set_body_json(json!({})),
            })
            .mount(&server)
            .await;
        mount(&server, "PUT", &at("read/user"), 200).await;
        let plan = plan(&server, "read", Some(ME)).await.unwrap();
        interrupt::scope(token.clone(), api(&server).apply_restriction_grant(&plan))
            .await
            .unwrap();
        assert!(token.is_cancelled());
        assert_eq!(writes(&server).await.len(), 2);
    }
}
