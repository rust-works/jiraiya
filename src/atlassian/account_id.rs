//! The local shape check for Atlassian account IDs.
//!
//! Atlassian documents only that an account ID is 1–128 characters of
//! letters, digits, `-` and `:`, which a display name such as `carol2` also
//! satisfies. The check therefore follows the forms Jira Cloud and Confluence
//! Cloud actually hand out, so that a name given where an account ID belongs
//! is refused before the request, rather than answered by Jira with an error
//! that does not say why:
//!
//! - a number, a colon and a UUID (`123456:00000000-0000-0000-0000-000000000000`),
//!   used by newer Atlassian accounts and by app accounts;
//! - 24 hexadecimal digits (`0123456789abcdef01234567`), used by older
//!   Atlassian accounts and by app accounts;
//! - `qm:` and one or more `:`-separated parts of letters, digits and `-`,
//!   used by Jira Service Management's portal-only customers.

use anyhow::anyhow;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;

/// The longest account ID Atlassian documents.
const MAX_LEN: usize = 128;

/// What an account ID looks like, for the errors that refuse one.
pub(crate) const ACCOUNT_ID_FORMS: &str = "an account ID is a number, a colon and a UUID \
     (`123456:00000000-0000-0000-0000-000000000000`), 24 hexadecimal digits, or `qm:` and a \
     service desk customer's ID";

/// The error a user lookup records for a value that cannot be an account ID,
/// which it does not send.
pub(crate) const NOT_AN_ACCOUNT_ID: &str = "not an account ID, so it was not looked up: an \
     account ID is a number, a colon and a UUID, 24 hexadecimal digits, or `qm:` and a service \
     desk customer's ID";

/// Whether `id` has the shape of an Atlassian account ID: see the
/// [module documentation](self) for the forms.
pub(crate) fn is_account_id(id: &str) -> bool {
    id.len() <= MAX_LEN && (is_prefixed(id) || is_legacy(id) || is_customer(id))
}

/// A number, a colon and a UUID.
fn is_prefixed(id: &str) -> bool {
    id.split_once(':').is_some_and(|(number, uuid)| {
        !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()) && is_uuid(uuid)
    })
}

/// A UUID: hexadecimal digits in groups of 8, 4, 4, 4 and 12, joined by `-`.
fn is_uuid(text: &str) -> bool {
    const GROUPS: [usize; 5] = [8, 4, 4, 4, 12];
    let groups: Vec<&str> = text.split('-').collect();
    groups.len() == GROUPS.len()
        && groups
            .iter()
            .zip(GROUPS)
            .all(|(group, len)| group.len() == len && is_hex(group))
}

/// 24 hexadecimal digits.
fn is_legacy(id: &str) -> bool {
    id.len() == 24 && is_hex(id)
}

/// `qm:` and one or more `:`-separated parts of letters, digits and `-`.
fn is_customer(id: &str) -> bool {
    id.strip_prefix("qm:").is_some_and(|rest| {
        rest.split(':').all(|part| {
            !part.is_empty() && part.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
        })
    })
}

fn is_hex(text: &str) -> bool {
    text.bytes().all(|b| b.is_ascii_hexdigit())
}

impl AtlassianClient {
    /// Whether `id`, given to name a user, can name one on this site: on
    /// Cloud only an account ID can. With a personal access token (Server or
    /// Data Center) there are no account IDs, so anything passes, and the
    /// call itself refuses or takes a user name. Every account-ID input is
    /// checked through here, so this is the one place that decides.
    pub(crate) fn could_name_a_user(&self, id: &str) -> bool {
        match self.auth_mode() {
            AuthMode::Bearer => true,
            AuthMode::Basic | AuthMode::OAuth => is_account_id(id),
        }
    }

    /// Fails unless `id`, given as `what` (such as `--user` or
    /// `` `account_id` ``), [can name a user](Self::could_name_a_user) here.
    pub(crate) fn require_account_id(&self, what: &str, id: &str) -> anyhow::Result<()> {
        if self.could_name_a_user(id) {
            Ok(())
        } else {
            Err(not_an_account_id(what, id))
        }
    }
}

/// The error for `id`, given as `what`, that is not an account ID.
pub(crate) fn not_an_account_id(what: &str, id: &str) -> anyhow::Error {
    anyhow!("{what} {id:?} is not an account ID: {ACCOUNT_ID_FORMS}")
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn accepts_each_form() {
        for id in [
            // A number, a colon and a UUID, whatever the number's length.
            "123456:00000000-0000-0000-0000-00000000000a",
            "1:0123abcd-4567-89ef-0123-456789abcdef",
            "70121:0123ABCD-4567-89EF-0123-456789ABCDEF",
            // 24 hexadecimal digits.
            "0123456789abcdef01234567",
            "0123456789ABCDEF01234567",
            "012345678901234567890123",
            // A service desk customer.
            "qm:00000000-0000-0000-0000-000000000000:00000000-0000-0000-0000-000000000001",
            "qm:Abc0-dEf1-gHi2",
            "qm:x",
        ] {
            assert!(is_account_id(id), "{id} should be an account ID");
        }
    }

    #[test]
    fn refuses_what_cannot_be_one() {
        let long_customer = format!("qm:{}", "a".repeat(MAX_LEN));
        for id in [
            "",
            "carol2",
            "R2-D2",
            "-1",
            "unknown",
            "Alice Smith",
            "alice@example.com",
            // A UUID alone, or with a prefix that is not a number.
            "00000000-0000-0000-0000-00000000000a",
            ":00000000-0000-0000-0000-00000000000a",
            "abc:00000000-0000-0000-0000-00000000000a",
            // A UUID with a group of the wrong length, or not hexadecimal.
            "123456:00000000-0000-0000-0000-0000000000",
            "123456:00000000-0000-0000-0000-00000000000g",
            "123456:00000000-0000-0000-0000-00000000000a-0",
            // 23, 25 or 24 characters that are not all hexadecimal.
            "0123456789abcdef0123456",
            "0123456789abcdef012345678",
            "0123456789abcdef0123456g",
            // `qm:` alone, with an empty part, or with another character.
            "qm:",
            "qm::x",
            "qm:x:",
            "qm:a_b",
            "QM:x",
            long_customer.as_str(),
            // Surrounding or inner whitespace.
            " 0123456789abcdef01234567",
            "123456: 00000000-0000-0000-0000-00000000000a",
        ] {
            assert!(!is_account_id(id), "{id:?} should not be an account ID");
        }
    }

    /// The message an input refused as `what` gives for `id`.
    fn refusal(what: &str, id: &str) -> String {
        format!("{what} {id:?} is not an account ID: {ACCOUNT_ID_FORMS}")
    }

    /// Every client call that takes an account ID from the user refuses a
    /// value that cannot be one before sending anything (issue #384).
    #[tokio::test]
    async fn account_id_inputs_are_checked_before_any_request() {
        use crate::atlassian::confluence_api::ConfluenceApi;
        use crate::atlassian::confluence_types::WatchTarget;
        use crate::atlassian::jira_filter::FilterListScope;
        use crate::atlassian::jira_filter_share::FilterShareSpec;

        let server = wiremock::MockServer::start().await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let name = "Alice Smith";
        let err = |result: anyhow::Result<()>| result.unwrap_err().to_string();

        assert_eq!(
            err(client.add_watcher_if_absent("PROJ-1", name).await.map(drop)),
            refusal("The watcher", name)
        );
        assert_eq!(
            err(client
                .remove_watcher_if_present("PROJ-1", name)
                .await
                .map(drop)),
            refusal("The watcher", name)
        );
        // A user lookup keeps going, with a stub for the value.
        let ids = [name.to_string()];
        let jira = client.get_jira_users(&ids).await.unwrap().users;
        assert_eq!(jira.len(), 1);
        assert_eq!(jira[0].account_id, name);
        assert_eq!(jira[0].error.as_deref(), Some(NOT_AN_ACCOUNT_ID));
        let confluence = client.get_confluence_users(&ids).await.unwrap().users;
        assert_eq!(confluence.len(), 1);
        assert_eq!(confluence[0].account_id, name);
        assert_eq!(confluence[0].error.as_deref(), Some(NOT_AN_ACCOUNT_ID));
        let owner = FilterListScope::Search {
            name: None,
            owner_account_id: Some(name.to_string()),
        };
        assert_eq!(
            err(client.get_filters(&owner, 10).await.map(drop)),
            refusal("The filter owner", name)
        );
        let share = FilterShareSpec::User(name.to_string());
        assert_eq!(
            err(client
                .add_filter_share_permission("300", &share)
                .await
                .map(drop)),
            refusal("The user to share with", name)
        );
        let api = ConfluenceApi::new(
            AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap(),
        );
        let page = WatchTarget::Content("12345");
        assert_eq!(
            err(api.watch_status(page, Some(name)).await.map(drop)),
            refusal("The watcher", name)
        );
        assert_eq!(
            err(api.add_watcher(page, Some(name)).await),
            refusal("The watcher", name)
        );
        assert_eq!(
            err(api.remove_watcher(page, Some(name)).await),
            refusal("The watcher", name)
        );
        assert_eq!(
            err(api
                .grant_content_restriction("12345", "read", Some(name), None)
                .await
                .map(drop)),
            refusal("The user", name)
        );
        assert_eq!(
            err(api
                .revoke_content_restriction("12345", "read", Some(name), None)
                .await
                .map(drop)),
            refusal("The user", name)
        );
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_user_lookup_sends_the_account_ids_and_stubs_the_rest() {
        const ID: &str = "0123456789abcdef01234567";
        let server = wiremock::MockServer::start().await;
        for path in ["/rest/api/3/user", "/wiki/rest/api/user"] {
            wiremock::Mock::given(wiremock::matchers::method("GET"))
                .and(wiremock::matchers::path(path))
                .and(wiremock::matchers::query_param("accountId", ID))
                .respond_with(
                    wiremock::ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"accountId": ID, "displayName": "Alice"}),
                    ),
                )
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let ids = ["carol2".to_string(), ID.to_string()];
        let jira = client.get_jira_users(&ids).await.unwrap().users;
        assert_eq!(jira[0].error.as_deref(), Some(NOT_AN_ACCOUNT_ID));
        assert_eq!(jira[1].display_name.as_deref(), Some("Alice"));
        assert!(jira[1].error.is_none());
        let confluence = client.get_confluence_users(&ids).await.unwrap().users;
        assert_eq!(confluence[0].error.as_deref(), Some(NOT_AN_ACCOUNT_ID));
        assert_eq!(confluence[1].display_name.as_deref(), Some("Alice"));
    }

    #[test]
    fn the_client_check_is_left_to_the_call_with_a_pat() {
        let client =
            AtlassianClient::new("https://example.atlassian.net", "u@t.com", "tok").unwrap();
        assert_eq!(
            client
                .require_account_id("--account-id", "jsmith")
                .unwrap_err()
                .to_string(),
            refusal("--account-id", "jsmith")
        );
        client
            .require_account_id("--account-id", "0123456789abcdef01234567")
            .unwrap();
        let pat = AtlassianClient::with_auth(
            "https://jira.example.com",
            &crate::atlassian::auth::AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap();
        pat.require_account_id("--account-id", "jsmith").unwrap();
    }

    #[test]
    fn not_an_account_id_names_the_value_and_the_forms() {
        let err = not_an_account_id("--user", "Alice").to_string();
        assert!(
            err.starts_with("--user \"Alice\" is not an account ID: "),
            "{err}"
        );
        assert!(err.contains(ACCOUNT_ID_FORMS), "{err}");
    }
}
