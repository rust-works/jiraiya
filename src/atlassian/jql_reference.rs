//! What a JQL query can name, and the values Jira suggests for it.
//!
//! The fields and functions come from `GET /rest/api/3/jql/autocompletedata`,
//! and the values from `GET /rest/api/3/jql/autocompletedata/suggestions`
//! (rust-works/jiraiya#452).
//!
//! Server and Data Center serve both under `/rest/api/2`, with the same
//! parameters and responses.

use std::borrow::Cow;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::request_url::query_value;

/// A field a JQL query can name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JqlField {
    /// The field as a query writes it.
    pub value: String,
    /// The name Jira shows for it.
    pub display_name: String,
    /// The ID Jira gives with a custom field, as a query writes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub custom_field_id: Option<String>,
    /// The data types of what it holds, as Jira names them.
    pub types: Vec<String>,
    /// The operators a query can use on it.
    pub operators: Vec<String>,
    /// Whether `ORDER BY` can name it.
    pub orderable: bool,
    /// Whether its content can be searched.
    pub searchable: bool,
    /// Whether Jira says it has value suggestions
    /// ([`AtlassianClient::get_jql_suggestions`]).
    pub suggestions: bool,
    /// Whether Jira marks it deprecated.
    pub deprecated: bool,
}

/// A function a JQL query can call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JqlFunction {
    /// The function as a query writes it.
    pub value: String,
    /// The name Jira shows for it.
    pub display_name: String,
    /// Whether it returns a list, for `in` and `not in`.
    pub is_list: bool,
    /// The data types it returns, as Jira names them.
    pub types: Vec<String>,
}

/// The fields and functions JQL queries can name, as the signed-in user sees
/// them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct JqlReference {
    /// The fields.
    pub fields: Vec<JqlField>,
    /// The functions.
    pub functions: Vec<JqlFunction>,
}

impl JqlField {
    /// Whether the field or its name contains `search`, in any case. A blank
    /// search matches every field.
    #[must_use]
    pub fn matches(&self, search: &str) -> bool {
        contains_any_case(&[&self.value, &self.display_name], search)
    }
}

impl JqlFunction {
    /// Whether the function or its name contains `search`, in any case. A
    /// blank search matches every function.
    #[must_use]
    pub fn matches(&self, search: &str) -> bool {
        contains_any_case(&[&self.value, &self.display_name], search)
    }
}

/// Whether any of `texts` contains `search`, trimmed, in any case.
fn contains_any_case(texts: &[&str], search: &str) -> bool {
    let needle = search.trim().to_lowercase();
    texts
        .iter()
        .any(|text| text.to_lowercase().contains(&needle))
}

/// A value Jira suggests for a field.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct JqlSuggestion {
    /// The value as a query writes it, quoted where it needs to be.
    pub value: String,
    /// The name Jira shows for it, as plain text.
    pub display_name: String,
}

/// The response of `GET …/jql/autocompletedata`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ReferenceResponse {
    visible_field_names: Vec<FieldEntry>,
    visible_function_names: Vec<FunctionEntry>,
}

/// One field of [`ReferenceResponse`]. Jira sends its flags as the strings
/// `"true"` and `"false"`, and leaves one out for `false`.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FieldEntry {
    value: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    cfid: Option<String>,
    #[serde(default)]
    types: Vec<String>,
    #[serde(default)]
    operators: Vec<String>,
    #[serde(default)]
    orderable: Value,
    #[serde(default)]
    searchable: Value,
    #[serde(default)]
    auto: Value,
    #[serde(default)]
    deprecated: Value,
}

/// One function of [`ReferenceResponse`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FunctionEntry {
    value: String,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    is_list: Value,
    #[serde(default)]
    types: Vec<String>,
}

/// The response of `GET …/jql/autocompletedata/suggestions`.
#[derive(Debug, Deserialize)]
struct SuggestionsResponse {
    results: Vec<SuggestionEntry>,
}

/// One suggestion of [`SuggestionsResponse`].
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SuggestionEntry {
    value: String,
    #[serde(default)]
    display_name: String,
}

/// A field as the suggestions endpoint takes it: without the quotes a query
/// writes round a name, and the backslashes that escape characters inside
/// them. Jira has no suggestions for a name sent quoted.
fn unquoted(field: &str) -> Cow<'_, str> {
    let Some(inner) = ['"', '\''].into_iter().find_map(|quote| {
        field
            .strip_prefix(quote)
            .and_then(|rest| rest.strip_suffix(quote))
    }) else {
        return Cow::Borrowed(field);
    };
    let mut name = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(c) = chars.next() {
        name.push(if c == '\\' {
            chars.next().unwrap_or(c)
        } else {
            c
        });
    }
    Cow::Owned(name)
}

/// Whether `flag` is set, as a string or a boolean.
fn is_set(flag: &Value) -> bool {
    flag.as_bool() == Some(true) || flag.as_str() == Some("true")
}

/// A suggestion's display name as plain text: Jira writes it as HTML, with
/// the text that matched in `<b>` tags.
fn plain_text(html: &str) -> String {
    let text = html.replace("<b>", "").replace("</b>", "");
    let mut plain = String::with_capacity(text.len());
    let mut rest = text.as_str();
    while let Some(at) = rest.find('&') {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some((decoded, length)) = character_reference(rest) {
            plain.push(decoded);
            rest = &rest[length..];
        } else {
            plain.push('&');
            rest = &rest[1..];
        }
    }
    plain.push_str(rest);
    plain
}

/// The character the reference at the start of `text` stands for, and the
/// reference's length: the named ones HTML escaping writes, and the numbered
/// ones.
fn character_reference(text: &str) -> Option<(char, usize)> {
    let body = text.strip_prefix('&')?;
    let (name, _) = body.split_once(';')?;
    let decoded = match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)?
        }
    };
    Some((decoded, name.len() + 2))
}

impl AtlassianClient {
    /// The fields and functions a JQL query can name:
    /// `GET /rest/api/{3,2}/jql/autocompletedata`.
    ///
    /// # Errors
    ///
    /// When the request fails or its response cannot be read.
    pub async fn get_jql_reference(&self) -> Result<JqlReference> {
        let url = self.jira_api_url("jql/autocompletedata");
        let response: ReferenceResponse = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?).await?,
            "Failed to parse JIRA JQL reference data response",
        )
        .await?;
        Ok(JqlReference {
            fields: response
                .visible_field_names
                .into_iter()
                .map(|field| JqlField {
                    orderable: is_set(&field.orderable),
                    searchable: is_set(&field.searchable),
                    suggestions: is_set(&field.auto),
                    deprecated: is_set(&field.deprecated),
                    value: field.value,
                    display_name: field.display_name,
                    custom_field_id: field.cfid,
                    types: field.types,
                    operators: field.operators,
                })
                .collect(),
            functions: response
                .visible_function_names
                .into_iter()
                .map(|function| JqlFunction {
                    is_list: is_set(&function.is_list),
                    value: function.value,
                    display_name: function.display_name,
                    types: function.types,
                })
                .collect(),
        })
    }

    /// The values Jira suggests for `field`, as a query writes it (quoted or
    /// not), narrowed to those matching `text`, trimmed (as Jira matches
    /// it), unless that is blank:
    /// `GET /rest/api/{3,2}/jql/autocompletedata/suggestions`.
    ///
    /// Jira gives only the first few (15 on Jira Cloud) and does not say
    /// whether there are others, and none for a field that offers no
    /// suggestions or that it does not know.
    ///
    /// The endpoint's `predicateName`, `predicateValue` and `maxResults`
    /// parameters are not sent: Jira Cloud did not act on them when tried
    /// (rust-works/jiraiya#452).
    ///
    /// # Errors
    ///
    /// For a blank field, or when the request fails or its response cannot be
    /// read.
    pub async fn get_jql_suggestions(
        &self,
        field: &str,
        text: Option<&str>,
    ) -> Result<Vec<JqlSuggestion>> {
        let field = unquoted(field.trim());
        if field.trim().is_empty() {
            bail!("The field to suggest values for is empty");
        }
        let mut url = format!(
            "{}?fieldName={}",
            self.jira_api_url("jql/autocompletedata/suggestions"),
            query_value(&field)
        );
        if let Some(text) = text.map(str::trim).filter(|text| !text.is_empty()) {
            url.push_str(&format!("&fieldValue={}", query_value(text)));
        }
        let response: SuggestionsResponse = Self::parse_json(
            Self::ensure_success(self.get_json(&url).await?).await?,
            "Failed to parse JIRA JQL suggestions response",
        )
        .await?;
        Ok(response
            .results
            .into_iter()
            .map(|entry| JqlSuggestion {
                display_name: plain_text(&entry.display_name),
                value: entry.value,
            })
            .collect())
    }
}

/// Mocks of the autocomplete endpoints for the tests of the commands and
/// tools that read them.
#[cfg(test)]
pub(crate) mod test_support {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    /// Answers the reference data with two fields and two functions, flags as
    /// Jira writes them: strings, absent when false.
    pub(crate) async fn mount_reference(server: &MockServer) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/jql/autocompletedata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "visibleFieldNames": [
                    {
                        "value": "status",
                        "displayName": "status",
                        "auto": "true",
                        "orderable": "true",
                        "searchable": "true",
                        "operators": ["=", "in"],
                        "types": ["com.atlassian.jira.issue.status.Status"]
                    },
                    {
                        "value": "\"Story Points\"",
                        "displayName": "Story Points - cf[10001]",
                        "cfid": "cf[10001]",
                        "searchable": "true",
                        "deprecated": "true",
                        "operators": ["="],
                        "types": ["java.lang.Number"]
                    }
                ],
                "visibleFunctionNames": [
                    {
                        "value": "currentUser()",
                        "displayName": "currentUser()",
                        "types": ["com.atlassian.jira.user.ApplicationUser"]
                    },
                    {
                        "value": "openSprints()",
                        "displayName": "openSprints()",
                        "isList": "true",
                        "types": ["com.atlassian.greenhopper.service.sprint.Sprint"]
                    }
                ],
                "jqlReservedWords": ["and"]
            })))
            .expect(1)
            .mount(server)
            .await;
    }

    /// Answers the suggestions with `results`, once.
    pub(crate) async fn mount_suggestions(server: &MockServer, results: serde_json::Value) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/jql/autocompletedata/suggestions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": results })),
            )
            .expect(1)
            .mount(server)
            .await;
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::{mount_reference, mount_suggestions};
    use super::*;
    use crate::atlassian::auth::AtlassianAuth;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn cloud(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    fn server_dc(server: &MockServer) -> AtlassianClient {
        AtlassianClient::with_auth(
            &server.uri(),
            &AtlassianAuth::Bearer {
                token: "pat".into(),
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn the_reference_data_reads_jiras_string_flags() {
        let server = MockServer::start().await;
        mount_reference(&server).await;
        let reference = cloud(&server).get_jql_reference().await.unwrap();
        assert_eq!(
            reference.fields[0],
            JqlField {
                value: "status".to_string(),
                display_name: "status".to_string(),
                custom_field_id: None,
                types: vec!["com.atlassian.jira.issue.status.Status".to_string()],
                operators: vec!["=".to_string(), "in".to_string()],
                orderable: true,
                searchable: true,
                suggestions: true,
                deprecated: false,
            }
        );
        let points = &reference.fields[1];
        assert_eq!(points.custom_field_id.as_deref(), Some("cf[10001]"));
        assert!(!points.orderable && !points.suggestions);
        assert!(points.searchable && points.deprecated);
        let lists: Vec<bool> = reference.functions.iter().map(|f| f.is_list).collect();
        assert_eq!(lists, [false, true]);
    }

    #[test]
    fn a_flag_is_set_by_the_string_or_the_boolean() {
        for (flag, set) in [
            (serde_json::json!("true"), true),
            (serde_json::json!(true), true),
            (serde_json::json!("false"), false),
            (serde_json::json!(false), false),
            (serde_json::Value::Null, false),
        ] {
            assert_eq!(is_set(&flag), set, "{flag}");
        }
    }

    #[tokio::test]
    async fn a_search_matches_the_value_or_the_name_in_any_case() {
        let server = MockServer::start().await;
        mount_reference(&server).await;
        let reference = cloud(&server).get_jql_reference().await.unwrap();
        let fields = |search: &str| {
            reference
                .fields
                .iter()
                .filter(|f| f.matches(search))
                .count()
        };
        assert_eq!(fields("STAT"), 1);
        assert_eq!(fields(" cf[10001] "), 1);
        assert_eq!(fields(" "), 2);
        assert_eq!(fields("nothing"), 0);
        assert!(reference.functions[0].matches("currentuser"));
        assert!(!reference.functions[0].matches("sprint"));
    }

    #[tokio::test]
    async fn reference_data_that_cannot_be_read_is_an_error() {
        for (response, cause) in [
            (ResponseTemplate::new(401).set_body_string("no"), "401"),
            (
                ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                "Failed to parse JIRA JQL reference data response",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/jql/autocompletedata"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = cloud(&server).get_jql_reference().await.unwrap_err();
            assert!(format!("{err:#}").contains(cause), "{err:#}");
        }
    }

    /// The query parameters of the one request `server` received.
    async fn sent_query(server: &MockServer) -> Vec<(String, String)> {
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        requests[0]
            .url
            .query_pairs()
            .map(|(name, value)| (name.into_owned(), value.into_owned()))
            .collect()
    }

    #[tokio::test]
    async fn suggestions_name_the_field_and_the_text() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": "\"R&D\"", "displayName": "<b>R&amp;</b>D"}]),
        )
        .await;
        let suggestions = cloud(&server)
            .get_jql_suggestions(" cf[10001] ", Some(" R& "))
            .await
            .unwrap();
        assert_eq!(
            suggestions,
            [JqlSuggestion {
                value: "\"R&D\"".to_string(),
                display_name: "R&D".to_string(),
            }]
        );
        assert_eq!(
            sent_query(&server).await,
            [
                ("fieldName".to_string(), "cf[10001]".to_string()),
                ("fieldValue".to_string(), "R&".to_string()),
            ]
        );
    }

    #[tokio::test]
    async fn blank_text_is_not_sent() {
        for text in [None, Some("  ")] {
            let server = MockServer::start().await;
            mount_suggestions(&server, serde_json::json!([])).await;
            assert!(cloud(&server)
                .get_jql_suggestions("status", text)
                .await
                .unwrap()
                .is_empty());
            assert_eq!(
                sent_query(&server).await,
                [("fieldName".to_string(), "status".to_string())]
            );
        }
    }

    #[tokio::test]
    async fn a_blank_field_is_refused_before_sending() {
        let server = MockServer::start().await;
        for field in [" ", "\"\"", "' '"] {
            let err = cloud(&server)
                .get_jql_suggestions(field, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("empty"), "{field}: {err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_quoted_field_is_sent_by_its_name() {
        let server = MockServer::start().await;
        mount_suggestions(&server, serde_json::json!([])).await;
        cloud(&server)
            .get_jql_suggestions(" \"Story Points\" ", None)
            .await
            .unwrap();
        assert_eq!(
            sent_query(&server).await,
            [("fieldName".to_string(), "Story Points".to_string())]
        );
    }

    #[test]
    fn only_a_pair_of_quotes_is_taken_off_a_field() {
        for (written, name) in [
            ("status", "status"),
            ("cf[10001]", "cf[10001]"),
            ("\"Epic Status\"", "Epic Status"),
            ("'Epic Status'", "Epic Status"),
            (r#""a \"b\" c\\d""#, r#"a "b" c\d"#),
            (r#""ends in\""#, "ends in\\"),
            ("\"open", "\"open"),
            ("'mixed\"", "'mixed\""),
            ("\"", "\""),
            (r#""Name"[Number]"#, r#""Name"[Number]"#),
        ] {
            assert_eq!(unquoted(written), name, "{written}");
        }
    }

    #[tokio::test]
    async fn suggestions_that_cannot_be_read_are_an_error() {
        for (response, cause) in [
            (ResponseTemplate::new(500).set_body_string("down"), "500"),
            (
                ResponseTemplate::new(200).set_body_json(serde_json::json!({})),
                "Failed to parse JIRA JQL suggestions response",
            ),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/jql/autocompletedata/suggestions"))
                .respond_with(response)
                .mount(&server)
                .await;
            let err = cloud(&server)
                .get_jql_suggestions("status", None)
                .await
                .unwrap_err();
            assert!(format!("{err:#}").contains(cause), "{err:#}");
        }
    }

    #[tokio::test]
    async fn server_dc_is_asked_at_its_v2_paths() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/jql/autocompletedata"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "visibleFieldNames": [],
                "visibleFunctionNames": []
            })))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/2/jql/autocompletedata/suggestions"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({ "results": [] })),
            )
            .expect(1)
            .mount(&server)
            .await;
        let client = server_dc(&server);
        assert_eq!(
            client.get_jql_reference().await.unwrap(),
            JqlReference::default()
        );
        assert!(client
            .get_jql_suggestions("status", None)
            .await
            .unwrap()
            .is_empty());
    }

    #[test]
    fn a_display_name_becomes_plain_text() {
        for (html, plain) in [
            ("<b>In</b> Progress", "In Progress"),
            ("Won&#39;t <b>Do</b>", "Won't Do"),
            (
                "a &lt;b&gt; &quot;c&quot; &apos;d&apos; &#x26; &#X41;",
                "a <b> \"c\" 'd' & A",
            ),
            // What is not a reference is kept as it is.
            ("R&D; x & y &", "R&D; x & y &"),
            ("&#zz; &#x110000; &nbsp;", "&#zz; &#x110000; &nbsp;"),
            ("<i>kept</i>", "<i>kept</i>"),
            // Decoded once only.
            ("&amp;lt;", "&lt;"),
            ("é &amp; ü", "é & ü"),
        ] {
            assert_eq!(plain_text(html), plain, "{html}");
        }
    }
}
