//! Jira's Team field (rust-works/jiraiya#516).
//!
//! The field takes a team's ID as a bare string: Jira refuses an object, a
//! name, and an ID written in upper case (all seen live), so an ID is sent in
//! lower case. A screen lists no
//! teams for it, so a name is looked up among the field's JQL suggestions,
//! which need no more than the `read:jira-work` scope and no organisation ID.
//! [`offer_teams`] lists what they give on the screen, for [`team_value`] to
//! pick from.
//!
//! A sub-task has its parent's team: Jira refuses an edit of its field, and
//! on a create takes any value and ignores it (all seen live).

use std::borrow::Cow;
use std::collections::BTreeMap;

use anyhow::{anyhow, bail, Context, Result};
use serde_norway::Value as Yaml;

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{clears, flow_collection, mapping_text, name_or_id_text};
use crate::atlassian::jira_bulk::BulkFieldOption;
use crate::atlassian::jira_types::{EditMeta, EditMetaField};
use crate::atlassian::jira_write::{matching_ids, truncate};

/// The schema `custom` type of Jira's Team field.
pub(crate) const TEAM_CUSTOM_TYPE: &str =
    "com.atlassian.jira.plugin.system.customfieldtypes:atlassian-team";

/// How many values Jira documents that it suggests for a field by default.
const DEFAULT_SUGGESTIONS: usize = 15;

/// The most values Jira documents that it can be asked to suggest.
const MOST_SUGGESTIONS: usize = 50;

/// Whether Jira may have left teams out of a list of `count`.
///
/// It gives them in no documented order and says nothing of any it leaves out.
/// For teams it was seen to give all of 57, so a count of neither documented
/// size, and below the larger, is taken as the whole.
fn may_be_cut(count: usize) -> bool {
    count == DEFAULT_SUGGESTIONS || count >= MOST_SUGGESTIONS
}

/// Whether `field` is Jira's Team field.
pub(crate) fn is_team_field(field: &EditMetaField) -> bool {
    field.schema.custom.as_deref() == Some(TEAM_CUSTOM_TYPE)
}

/// Whether `text` is shaped like a team ID: a UUID, which may be followed by
/// `-` and digits.
pub(crate) fn is_team_id(text: &str) -> bool {
    let mut parts = text.split('-');
    let uuid = [8, 4, 4, 4, 12].iter().all(|length| {
        parts.next().is_some_and(|part| {
            part.len() == *length && part.bytes().all(|b| b.is_ascii_hexdigit())
        })
    });
    uuid && match (parts.next(), parts.next()) {
        (None, _) => true,
        (Some(suffix), None) => !suffix.is_empty() && suffix.bytes().all(|b| b.is_ascii_digit()),
        (Some(_), Some(_)) => false,
    }
}

/// `id` as Jira takes it: in lower case, where it is shaped like a team ID.
pub(crate) fn as_sent(id: &str) -> String {
    if is_team_id(id) {
        id.to_ascii_lowercase()
    } else {
        id.to_string()
    }
}

/// How a value names a team.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Given {
    /// By its ID.
    Id(String),
    /// By its name, to be looked up.
    Name(String),
}

/// The team `value` names for the field named `field`, or `None` when it
/// clears the field.
///
/// The value is a team's ID or name, or a mapping with an `id` or a `name`, as
/// a read gives. A mapping's `id` decides: team names need not be unique.
fn given(value: &Yaml, field: &str) -> Result<Option<Given>> {
    if clears(value) {
        return Ok(None);
    }
    // A mapping written as text, as `--set-field` gives it.
    let written = match value {
        Yaml::String(s) => flow_collection(s).filter(Yaml::is_mapping),
        _ => None,
    };
    let expected = || anyhow!("expected a team's ID or name for team field '{field}'");
    Ok(Some(match written.as_ref().unwrap_or(value) {
        Yaml::Mapping(mapping) => {
            if let Some(id) = mapping_text(mapping, "id", field)? {
                Given::Id(as_sent(&id))
            } else {
                Given::Name(mapping_text(mapping, "name", field)?.ok_or_else(expected)?)
            }
        }
        other => {
            let text = name_or_id_text(other, field)?.ok_or_else(expected)?;
            if is_team_id(&text) {
                Given::Id(as_sent(&text))
            } else {
                Given::Name(text)
            }
        }
    }))
}

/// A Team field's value: the team's ID as a string, or `null` to clear it.
///
/// An ID is sent [`as_sent`], for Jira to check. A name is picked from the
/// teams [`offer_teams`] listed on the field: by exact name, or else by name in
/// any case. It is refused when the list [`may_be_cut`], since a team left out
/// of it may have the name.
pub(crate) fn team_value(
    value: &Yaml,
    field: &EditMetaField,
    id: &str,
) -> Result<serde_json::Value> {
    Ok(match given(value, &field.name)? {
        None => serde_json::Value::Null,
        Some(Given::Id(team)) => serde_json::Value::String(team),
        Some(Given::Name(name)) => {
            serde_json::Value::String(offered_team(&name, field, id)?.to_string())
        }
    })
}

/// The ID of the team called `name` among those offered on `field`.
fn offered_team<'a>(name: &str, field: &'a EditMetaField, id: &str) -> Result<&'a str> {
    let teams = &field.allowed_options;
    let mut matches: Vec<&BulkFieldOption> = teams.iter().filter(|t| t.name == name).collect();
    if matches.is_empty() {
        matches = teams
            .iter()
            .filter(|t| t.name.eq_ignore_ascii_case(name))
            .collect();
    }
    let list = |teams: &mut dyn Iterator<Item = &BulkFieldOption>| {
        teams
            .map(|t| format!("\"{}\" (id: {})", t.name, t.id))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let cut = may_be_cut(teams.len());
    match matches.as_slice() {
        [only] if !cut => Ok(&only.id),
        [] => {
            let suggested = if teams.is_empty() {
                String::new()
            } else {
                let more = if cut {
                    " (not all of them, perhaps)"
                } else {
                    ""
                };
                format!(". Jira suggests{more}: {}", list(&mut teams.iter()))
            };
            let number = id.strip_prefix("customfield_").unwrap_or(id);
            bail!(
                "Field '{}' ({id}): no team called \"{name}\" was found; give the team's ID, or \
                 its whole name (`jira jql suggest 'cf[{number}]' TEXT`, MCP: `jira_jql_suggest`, \
                 lists teams){suggested}",
                field.name
            )
        }
        [_] => bail!(
            "Field '{}' ({id}): Jira suggests {} teams for \"{name}\" and may have left some out, \
             another of the name among them; give the team's ID. Suggested by that name: {}",
            field.name,
            teams.len(),
            list(&mut matches.iter().copied())
        ),
        several => bail!(
            "Field '{}' ({id}): more than one team is called \"{name}\": {}; give the team's ID",
            field.name,
            list(&mut several.iter().copied())
        ),
    }
}

/// `screen`, listing on each Team field that `scalars` give a team by name the
/// teams Jira suggests for that name. Reads nothing for any other value.
///
/// # Errors
///
/// When the teams cannot be looked up.
pub(crate) async fn offer_teams<'a>(
    client: &AtlassianClient,
    scalars: &BTreeMap<String, Yaml>,
    screen: &'a EditMeta,
) -> Result<Cow<'a, EditMeta>> {
    let mut offered = Cow::Borrowed(screen);
    for (key, value) in scalars {
        let [id] = matching_ids(screen, key)[..] else {
            continue;
        };
        let Some(field) = screen.fields.get(id).filter(|f| is_team_field(f)) else {
            continue;
        };
        // A value that cannot be read is the resolver's to refuse.
        let Ok(Some(Given::Name(name))) = given(value, &field.name) else {
            continue;
        };
        let Some(number) = id.strip_prefix("customfield_") else {
            continue;
        };
        let teams = client
            .get_jql_suggestions(&format!("cf[{number}]"), Some(&name))
            .await
            .with_context(|| {
                format!(
                    "The team \"{name}\" was not looked up for field '{}' ({id}); give the \
                     team's ID",
                    field.name
                )
            })?;
        if let Some(field) = offered.to_mut().fields.get_mut(id) {
            field.allowed_options = teams
                .into_iter()
                .map(|team| BulkFieldOption {
                    id: team.value,
                    name: team.display_name,
                })
                .collect();
        }
    }
    Ok(offered)
}

/// Whether `value` names the team `held`, a field's current value, by its ID,
/// or by its whole name where it gives no ID.
pub(crate) fn names_held_team(value: &Yaml, held: &serde_json::Value) -> bool {
    let is = |key: &str, text: &str| {
        held.get(key)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|held| held == text)
    };
    match given(value, "") {
        Ok(Some(Given::Id(id))) => is("id", &id),
        Ok(Some(Given::Name(name))) => is("name", &name),
        Ok(None) => held.is_null(),
        Err(_) => false,
    }
}

/// The `name` a mapping with an `id` gives beside it, where it is not the name
/// of `held`, so that the `id` deciding drops it.
pub(crate) fn unused_name<'a>(value: &'a Yaml, held: &serde_json::Value) -> Option<&'a str> {
    let mapping = value.as_mapping()?;
    mapping.get("id")?;
    let name = mapping.get("name")?.as_str()?;
    let held = held.get("name")?.as_str()?;
    (name != held).then_some(name)
}

/// A team in a preview: its name, cut short, and its whole ID.
fn label(name: Option<&str>, id: &str) -> String {
    match name {
        Some(name) => format!("\"{}\" (id: {id})", truncate(name.to_string())),
        None => id.to_string(),
    }
}

/// The [`label`] of the team `held`, a field's current value.
fn labelled(held: &serde_json::Value) -> Option<String> {
    let text = |key: &str| held.get(key).and_then(serde_json::Value::as_str);
    Some(label(text("name"), text("id")?))
}

/// The [`label`] of `raw`, a value of a field whose type is not known, when it
/// is shaped like a team as a read gives one; `None` for anything else.
pub(crate) fn held_team_label(raw: &serde_json::Value) -> Option<String> {
    for flag in ["isShared", "isVisible"] {
        raw.get(flag)?.as_bool()?;
    }
    raw.get("name")?.as_str()?;
    labelled(raw)
}

/// What a change from the team `held` to `sent`, the ID that `value` came to,
/// is shown as: each team by its ID, with its name where one is known.
pub(crate) fn change_preview(
    held: Option<&serde_json::Value>,
    value: &Yaml,
    sent: &serde_json::Value,
) -> (String, String) {
    let none = || "(none)".to_string();
    let to = sent.as_str().map(|id| match given(value, "") {
        Ok(Some(Given::Name(name))) => label(Some(&name), id),
        _ => label(None, id),
    });
    (
        held.and_then(labelled).unwrap_or_else(none),
        to.unwrap_or_else(none),
    )
}

/// Whether `value` gives a team by its ID, which is one of the organisation of
/// the site it was read from.
pub(crate) fn gives_team_id(value: &Yaml) -> bool {
    matches!(given(value, ""), Ok(Some(Given::Id(_))))
}

/// The warning that the document's `name`, a team given by ID in a document of
/// another site, is not set.
pub(crate) fn other_sites_team_warning(name: &str) -> String {
    format!(
        "`{name}` was not set: the document gives the team by ID and its `instance` is another \
         site, which may be of another organisation; give the team's name in the document, or \
         its ID with `--set-field` (MCP: the tool's field parameter)"
    )
}

/// The warning that a team given for a sub-task is not applied.
pub(crate) const INHERITED_TEAM_WARNING: &str =
    "the team given for the new sub-task is not applied: a sub-task has its parent's team, and \
     Jira ignores any other";

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod test_support {
    /// An invented team ID.
    pub(crate) const TEAM_ID: &str = "00000000-0000-4000-8000-00000000000a";

    /// Another.
    pub(crate) const OTHER_ID: &str = "00000000-0000-4000-8000-00000000000b";

    /// A screen's descriptor of a Team field, as Jira gives it.
    pub(crate) fn team_meta() -> serde_json::Value {
        serde_json::json!({
            "name": "Team",
            "schema": {"type": "team", "custom": super::TEAM_CUSTOM_TYPE},
            "operations": ["set"],
        })
    }

    /// A team as a read of an issue gives it.
    pub(crate) fn team_read(id: &str, name: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": name,
            "avatarUrl": "https://example.invalid/a.svg",
            "isVisible": true,
            "isVerified": false,
            "title": name,
            "isShared": true,
        })
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::test_support::{team_read, OTHER_ID, TEAM_ID};
    use super::*;
    use crate::atlassian::custom_fields::{accepts_document_value, resolve_custom_fields};
    use crate::atlassian::jira_types::EditMetaSchema;
    use crate::atlassian::jql_reference::test_support::mount_suggestions;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn screen() -> EditMeta {
        EditMeta {
            fields: BTreeMap::from([(
                "customfield_10500".to_string(),
                EditMetaField {
                    name: "Team".to_string(),
                    schema: EditMetaSchema {
                        kind: "team".to_string(),
                        custom: Some(TEAM_CUSTOM_TYPE.to_string()),
                        items: None,
                        system: None,
                    },
                    allowed_values: Vec::new(),
                    allowed_options: Vec::new(),
                    cascading_options: Vec::new(),
                    required: false,
                    has_default: false,
                },
            )]),
        }
    }

    fn yaml(text: &str) -> Yaml {
        Yaml::from(text)
    }

    fn scalars(value: Yaml) -> BTreeMap<String, Yaml> {
        BTreeMap::from([("Team".to_string(), value)])
    }

    /// Resolves `value` for the Team field against `screen`.
    fn resolve(value: Yaml, screen: &EditMeta) -> Result<serde_json::Value> {
        let mut fields = resolve_custom_fields(&scalars(value), &[], screen)?;
        Ok(fields.remove("customfield_10500").unwrap())
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap()
    }

    #[test]
    fn a_team_id_is_a_uuid_with_an_optional_number() {
        assert!(is_team_id(TEAM_ID));
        assert!(is_team_id(&format!("{TEAM_ID}-129")));
        assert!(is_team_id(&TEAM_ID.to_uppercase()));
        assert!(!is_team_id(&format!("{TEAM_ID}-")));
        assert!(!is_team_id(&format!("{TEAM_ID}-1-2")));
        assert!(!is_team_id(&format!("{TEAM_ID}-x")));
        assert!(!is_team_id("00000000-0000-4000-8000-00000000000g"));
        assert!(!is_team_id("Platform"));
        assert!(!is_team_id(""));
    }

    #[test]
    fn an_id_is_sent_as_a_string_and_an_empty_value_as_null() {
        let sent = resolve(yaml(&format!("  {TEAM_ID} ")), &screen()).unwrap();
        assert_eq!(sent, serde_json::json!(TEAM_ID));
        for empty in [Yaml::Null, yaml(""), yaml("  ")] {
            assert!(resolve(empty, &screen()).unwrap().is_null());
        }
    }

    #[test]
    fn a_mapping_a_read_gives_is_sent_as_its_id() {
        let read: Yaml = serde_norway::to_value(team_read(TEAM_ID, "Platform")).unwrap();
        assert_eq!(
            resolve(read, &screen()).unwrap(),
            serde_json::json!(TEAM_ID)
        );
        // Written as text, as `--set-field` gives it, and not UUID shaped.
        let sent = resolve(yaml("{id: legacy-7, name: Platform}"), &screen()).unwrap();
        assert_eq!(sent, serde_json::json!("legacy-7"));
    }

    #[test]
    fn a_value_that_names_no_team_is_refused() {
        for bad in [
            yaml("{title: Platform}"),
            Yaml::Bool(true),
            Yaml::Sequence(vec![yaml(TEAM_ID)]),
        ] {
            let err = resolve(bad, &screen()).unwrap_err();
            assert!(
                format!("{err:#}").contains("a team's ID or name"),
                "{err:#}"
            );
        }
    }

    #[test]
    fn a_document_can_hold_a_team() {
        assert!(accepts_document_value(
            &screen().fields["customfield_10500"]
        ));
    }

    #[tokio::test]
    async fn a_name_is_picked_from_the_suggestions_for_it() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/jql/autocompletedata/suggestions"))
            .and(query_param("fieldName", "cf[10500]"))
            .and(query_param("fieldValue", "platform ops"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(serde_json::json!({"results": [
                    {"value": OTHER_ID, "displayName": "<b>Platform</b> <b>Ops</b> EU"},
                    {"value": TEAM_ID, "displayName": "<b>Platform Ops</b>"},
                ]})),
            )
            .expect(1)
            .mount(&server)
            .await;
        let screen = screen();
        let offered = offer_teams(&client(&server), &scalars(yaml("platform ops")), &screen)
            .await
            .unwrap();
        let sent = resolve(yaml("platform ops"), &offered).unwrap();
        assert_eq!(sent, serde_json::json!(TEAM_ID));
    }

    #[tokio::test]
    async fn an_exact_name_is_preferred_to_one_in_another_case() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([
                {"value": OTHER_ID, "displayName": "OPS"},
                {"value": TEAM_ID, "displayName": "Ops"},
            ]),
        )
        .await;
        let screen = screen();
        let offered = offer_teams(&client(&server), &scalars(yaml("Ops")), &screen)
            .await
            .unwrap();
        assert_eq!(
            resolve(yaml("Ops"), &offered).unwrap(),
            serde_json::json!(TEAM_ID)
        );
    }

    /// The answer to `asked` among `count` suggestions, one of them `offered_as`.
    async fn picked_among(
        count: usize,
        asked: &str,
        offered_as: &str,
    ) -> Result<serde_json::Value> {
        let server = MockServer::start().await;
        let mut results: Vec<_> = (1..count)
            .map(|i| serde_json::json!({"value": OTHER_ID, "displayName": format!("Ops {i}")}))
            .collect();
        results.push(serde_json::json!({"value": TEAM_ID, "displayName": offered_as}));
        mount_suggestions(&server, results.into()).await;
        let screen = screen();
        let offered = offer_teams(&client(&server), &scalars(yaml(asked)), &screen)
            .await
            .unwrap();
        resolve(yaml(asked), &offered)
    }

    #[tokio::test]
    async fn a_list_that_may_be_cut_refuses_a_name_it_holds_once() {
        // The team meant may be one of those left out.
        for count in [15, 50, 57] {
            for offered_as in ["Ops", "OPS"] {
                let said = format!(
                    "{:#}",
                    picked_among(count, "Ops", offered_as).await.unwrap_err()
                );
                let expected = format!("Jira suggests {count} teams for \"Ops\" and may have");
                assert!(said.contains(&expected), "{said}");
                assert!(said.contains("give the team's ID"), "{said}");
                assert!(said.contains(TEAM_ID), "{said}");
            }
        }
    }

    #[tokio::test]
    async fn a_list_of_no_documented_size_is_taken_as_whole() {
        for count in [1, 14, 16, 49] {
            let sent = picked_among(count, "Ops", "Ops").await.unwrap();
            assert_eq!(sent, serde_json::json!(TEAM_ID), "{count}");
        }
    }

    #[test]
    fn an_id_is_sent_and_compared_in_lower_case() {
        let upper = TEAM_ID.to_uppercase();
        for value in [upper.clone(), format!("{{id: {upper}}}")] {
            let sent = resolve(yaml(&value), &screen()).unwrap();
            assert_eq!(sent, serde_json::json!(TEAM_ID), "{value}");
            assert!(names_held_team(&yaml(&value), &team_read(TEAM_ID, "Ops")));
        }
        // An ID of another shape is left as it is.
        assert_eq!(as_sent("Legacy-7"), "Legacy-7");
    }

    #[test]
    fn only_a_read_team_is_labelled_without_its_field() {
        let held = team_read(TEAM_ID, "Platform");
        assert_eq!(
            held_team_label(&held).unwrap(),
            format!("\"Platform\" (id: {TEAM_ID})")
        );
        let long = team_read(TEAM_ID, &"x".repeat(200));
        assert!(held_team_label(&long)
            .unwrap()
            .ends_with(&format!("(id: {TEAM_ID})")));
        for other in [
            serde_json::json!({"id": "1", "name": "Ops"}),
            serde_json::json!({"value": "Ops", "id": "1"}),
            serde_json::json!("Ops"),
        ] {
            assert_eq!(held_team_label(&other), None, "{other}");
        }
    }

    #[tokio::test]
    async fn a_name_two_teams_have_is_refused_with_their_ids() {
        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([
                {"value": TEAM_ID, "displayName": "Ops"},
                {"value": OTHER_ID, "displayName": "Ops"},
            ]),
        )
        .await;
        let screen = screen();
        let offered = offer_teams(&client(&server), &scalars(yaml("Ops")), &screen)
            .await
            .unwrap();
        let said = format!("{:#}", resolve(yaml("Ops"), &offered).unwrap_err());
        assert!(said.contains("more than one team"), "{said}");
        assert!(said.contains(TEAM_ID) && said.contains(OTHER_ID), "{said}");
    }

    #[tokio::test]
    async fn a_name_not_suggested_is_refused_with_those_that_are() {
        for (count, cut) in [(1, false), (DEFAULT_SUGGESTIONS, true)] {
            let server = MockServer::start().await;
            let results: Vec<_> = (0..count)
                .map(|i| serde_json::json!({"value": TEAM_ID, "displayName": format!("Ops {i}")}))
                .collect();
            mount_suggestions(&server, results.into()).await;
            let screen = screen();
            let offered = offer_teams(&client(&server), &scalars(yaml("Ops")), &screen)
                .await
                .unwrap();
            let said = format!("{:#}", resolve(yaml("Ops"), &offered).unwrap_err());
            assert!(said.contains("no team called \"Ops\""), "{said}");
            assert!(said.contains("cf[10500]"), "{said}");
            assert!(said.contains("\"Ops 0\""), "{said}");
            assert_eq!(said.contains("not all of them"), cut, "{said}");
        }
    }

    #[test]
    fn a_name_with_no_suggestion_is_refused() {
        let said = format!("{:#}", resolve(yaml("Ops"), &screen()).unwrap_err());
        assert!(said.contains("no team called \"Ops\""), "{said}");
        assert!(!said.contains("Jira suggests"), "{said}");
    }

    #[tokio::test]
    async fn nothing_is_read_for_an_id_an_empty_value_or_another_field() {
        let server = MockServer::start().await;
        let screen = screen();
        for value in [yaml(TEAM_ID), Yaml::Null, Yaml::Bool(true)] {
            let offered = offer_teams(&client(&server), &scalars(value), &screen)
                .await
                .unwrap();
            assert!(matches!(offered, Cow::Borrowed(_)));
        }
        let other = BTreeMap::from([("Summary".to_string(), yaml("Ops"))]);
        offer_teams(&client(&server), &other, &screen)
            .await
            .unwrap();
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_failed_lookup_is_an_error() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(403))
            .mount(&server)
            .await;
        let screen = screen();
        let err = offer_teams(&client(&server), &scalars(yaml("Ops")), &screen)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("was not looked up"), "{err:#}");
    }

    #[test]
    fn a_change_is_shown_by_each_teams_name_and_id() {
        let held = team_read(TEAM_ID, "Platform");
        let sent = serde_json::json!(OTHER_ID);
        let (from, to) = change_preview(Some(&held), &yaml("Ops"), &sent);
        assert_eq!(from, format!("\"Platform\" (id: {TEAM_ID})"));
        assert_eq!(to, format!("\"Ops\" (id: {OTHER_ID})"));
        let (from, to) = change_preview(None, &yaml(OTHER_ID), &sent);
        assert_eq!((from.as_str(), to.as_str()), ("(none)", OTHER_ID));
        let (_, to) = change_preview(Some(&held), &Yaml::Null, &serde_json::Value::Null);
        assert_eq!(to, "(none)");
    }

    #[test]
    fn the_held_team_is_known_by_its_id_or_whole_name() {
        let held = team_read(TEAM_ID, "Platform");
        assert!(names_held_team(&yaml(TEAM_ID), &held));
        assert!(names_held_team(&yaml("Platform"), &held));
        assert!(!names_held_team(&yaml("platform"), &held));
        assert!(!names_held_team(&yaml(OTHER_ID), &held));
        assert!(!names_held_team(&Yaml::Null, &held));
        let renamed: Yaml =
            serde_norway::to_value(serde_json::json!({"id": TEAM_ID, "name": "Old"})).unwrap();
        assert!(names_held_team(&renamed, &held));
        assert_eq!(unused_name(&renamed, &held), Some("Old"));
        assert_eq!(unused_name(&yaml(TEAM_ID), &held), None);
    }
}
