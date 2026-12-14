//! How jiraiya names and looks up a user on Confluence Server and Data Center.
//!
//! They have no account IDs: a user has a user name and a user key, and the
//! v1 API takes either (`username=` or `key=`). Wherever a command takes an
//! account ID on Confluence Cloud, it takes a user name there, or `key:` and a
//! user key. Atlassian's Confluence Server REST reference describes both
//! parameters for `GET /rest/api/user` and the watch endpoints.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::atlassian::client::{user_lookup_error, AtlassianClient};
use crate::atlassian::confluence_types::ConfluenceUserRecord;
use crate::atlassian::error::AtlassianError;

/// What names a user there, for the errors that refuse a blank value.
pub(crate) const SERVER_DC_USER_FORMS: &str = "a user name, or `key:` and a user key";

/// What precedes a user key, to tell it from a user name.
const KEY_PREFIX: &str = "key:";

/// A user as a caller names one on Server and Data Center.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ServerDcUser<'a> {
    /// By user name.
    Name(&'a str),
    /// By user key, given as `key:<key>`.
    Key(&'a str),
}

impl<'a> ServerDcUser<'a> {
    /// Reads `value`, or `None` when it names nobody: a blank name or key must
    /// not be sent, since a request without a user acts on the caller.
    pub(crate) fn parse(value: &'a str) -> Option<Self> {
        let value = value.trim();
        let (user, named) = match value.strip_prefix(KEY_PREFIX) {
            Some(key) => (Self::Key(key.trim()), key.trim()),
            None => (Self::Name(value), value),
        };
        (!named.is_empty()).then_some(user)
    }

    /// The query parameter that names the user, and its value, not yet
    /// encoded.
    pub(crate) fn param(self) -> (&'static str, &'a str) {
        match self {
            Self::Name(name) => ("username", name),
            Self::Key(key) => ("key", key),
        }
    }
}

/// A user as `GET /rest/api/user` answers.
#[derive(Deserialize)]
struct ServerDcUserEntry {
    #[serde(default)]
    username: Option<String>,
    #[serde(rename = "userKey", default)]
    user_key: Option<String>,
    #[serde(rename = "displayName", default)]
    display_name: Option<String>,
}

impl AtlassianClient {
    /// [`Self::get_confluence_user`] on Server and Data Center:
    /// `GET /rest/api/user?username=` (or `?key=`). As on Cloud, only a `401`
    /// is an error; any other failure is a record with `error` set.
    pub(crate) async fn server_dc_confluence_user(
        &self,
        value: &str,
    ) -> Result<ConfluenceUserRecord> {
        let Some(user) = ServerDcUser::parse(value) else {
            return Ok(failed_lookup(
                None,
                format!("nothing to look up: give {SERVER_DC_USER_FORMS}"),
            ));
        };
        let url =
            reqwest::Url::parse_with_params(&self.confluence_rest_url("user"), &[user.param()])
                .context("Failed to build Confluence user get URL")?;

        let response = self.get_json(url.as_str()).await?;
        let status = response.status();

        if status.is_success() {
            let entry: ServerDcUserEntry = response
                .json()
                .await
                .context("Failed to parse Confluence user get response")?;
            if entry.username.is_none() && entry.user_key.is_none() {
                return Ok(failed_lookup(
                    Some(user),
                    "Confluence answered without a user name or key".to_string(),
                ));
            }
            return Ok(ConfluenceUserRecord {
                account_id: String::new(),
                name: entry.username,
                key: entry.user_key,
                display_name: entry.display_name,
                email: None,
                account_type: None,
                active: None,
                error: None,
            });
        }

        let code = status.as_u16();
        let body = response.text().await.unwrap_or_default();
        if code == 401 {
            return Err(AtlassianError::ApiRequestFailed { status: code, body }.into());
        }
        Ok(failed_lookup(Some(user), user_lookup_error(code, &body)))
    }
}

/// The record of a lookup of `user` that found nobody, for `error`.
fn failed_lookup(user: Option<ServerDcUser<'_>>, error: String) -> ConfluenceUserRecord {
    let (name, key) = match user {
        Some(ServerDcUser::Name(name)) => (Some(name.to_string()), None),
        Some(ServerDcUser::Key(key)) => (None, Some(key.to_string())),
        None => (None, None),
    };
    ConfluenceUserRecord {
        account_id: String::new(),
        name,
        key,
        display_name: None,
        email: None,
        account_type: None,
        active: None,
        error: Some(error),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::auth::AtlassianAuth;

    /// A PAT client for `server`, under a context path.
    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &format!("{}/confluence", server.uri()),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    /// The user object of the Server REST reference's example.
    fn joe() -> serde_json::Value {
        json!({
            "type": "known",
            "username": "jsmith",
            "userKey": "402880824ff933a4014ff9345d7c0002",
            "profilePicture": {"path": "/a.png", "width": 48, "height": 48, "isDefault": true},
            "displayName": "Joe Smith",
            "_links": {"base": "http://myhost:8080/confluence", "context": "/confluence"},
            "_expandable": {"status": ""}
        })
    }

    #[test]
    fn reads_a_name_or_a_key_and_refuses_a_blank_one() {
        assert_eq!(
            ServerDcUser::parse(" jsmith "),
            Some(ServerDcUser::Name("jsmith"))
        );
        assert_eq!(
            ServerDcUser::parse("key: abc "),
            Some(ServerDcUser::Key("abc"))
        );
        for blank in ["", " ", "key:", "key: "] {
            assert_eq!(ServerDcUser::parse(blank), None, "{blank:?}");
        }
    }

    #[tokio::test]
    async fn looks_users_up_by_name_and_by_key() {
        let server = MockServer::start().await;
        for (param, value) in [
            ("username", "jsmith"),
            ("key", "402880824ff933a4014ff9345d7c0002"),
        ] {
            Mock::given(method("GET"))
                .and(path("/confluence/rest/api/user"))
                .and(query_param(param, value))
                .respond_with(ResponseTemplate::new(200).set_body_json(joe()))
                .expect(1)
                .mount(&server)
                .await;
        }
        let ids = [
            "jsmith".to_string(),
            "key:402880824ff933a4014ff9345d7c0002".to_string(),
        ];
        let users = client(&server)
            .get_confluence_users(&ids)
            .await
            .unwrap()
            .users;
        assert_eq!(users.len(), 2);
        for user in users {
            assert_eq!(user.id(), "jsmith");
            assert_eq!(
                serde_json::to_value(&user).unwrap(),
                json!({
                    "name": "jsmith",
                    "key": "402880824ff933a4014ff9345d7c0002",
                    "display_name": "Joe Smith"
                })
            );
        }
    }

    #[tokio::test]
    async fn a_failed_look_up_is_a_record_that_echoes_the_name_or_key() {
        let server = MockServer::start().await;
        Mock::given(query_param("username", "ghost"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(query_param("key", "hidden"))
            .respond_with(ResponseTemplate::new(403).set_body_string("no permission"))
            .mount(&server)
            .await;
        // An anonymous user has neither a name nor a key.
        Mock::given(query_param("username", "anon"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({"type": "anonymous"})))
            .mount(&server)
            .await;
        let client = client(&server);
        let ids = ["ghost", "key:hidden", "anon", " "].map(String::from);
        let users = client.get_confluence_users(&ids).await.unwrap().users;
        let found: Vec<(String, String)> = users
            .iter()
            .map(|u| (u.id().into_owned(), u.error.clone().unwrap()))
            .collect();
        assert_eq!(found[0], ("ghost".into(), "HTTP 404".into()));
        assert_eq!(
            found[1],
            ("key:hidden".into(), "HTTP 403: no permission".into())
        );
        assert_eq!(found[2].0, "anon");
        assert!(
            found[2].1.contains("without a user name or key"),
            "{found:?}"
        );
        assert_eq!(found[3].0, "");
        assert!(found[3].1.contains("nothing to look up"), "{found:?}");
        // The blank one sent nothing.
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn a_rejected_token_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(401))
            .mount(&server)
            .await;
        let error = client(&server)
            .get_confluence_user("jsmith")
            .await
            .unwrap_err();
        assert!(error.to_string().contains("401"), "{error:#}");
    }
}
