//! Refuses a component or version ID that is none of the project's before a
//! write (issue #576).
//!
//! A screen can leave out an archived version, so an all-digit ID it does not
//! list is sent as written. Jira refuses one that belongs to another project,
//! or to nothing (`Version id '10000' is not valid`, seen live), but only on
//! the write itself, which a dry run does not make. So such an ID is looked
//! for among the project's own components or versions, archived ones
//! included, and refused when it is not there. One that is there is still sent
//! for Jira to judge.
//!
//! The check only ever adds a refusal Jira would make: when the project or its
//! list cannot be read, the ID is sent as written, with a warning.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};

use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::Named;
use crate::atlassian::jira_bulk_edit::issue_project;
use crate::atlassian::jira_types::EditMeta;

/// How the project written to is known.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteTarget<'a> {
    /// A new issue, in the project of this key or ID.
    Project(&'a str),
    /// A change of the issue of this key or ID, whose project is read.
    Issue(&'a str),
}

/// A component or version ID the screen does not list, and the field that
/// sends it.
struct Unlisted<'a> {
    field_id: &'a str,
    field_name: &'a str,
    named: Named,
    id: &'a str,
}

/// Checks every component and version ID in `fields`, API values keyed by
/// field ID as resolved against `screen`, that `screen` does not list. Nothing
/// is read when it lists them all.
///
/// # Errors
///
/// When the project of `target` has no component or version of such an ID.
pub(crate) async fn check_unlisted_ids(
    client: &AtlassianClient,
    target: WriteTarget<'_>,
    screen: &EditMeta,
    fields: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    let unlisted = unlisted_ids(screen, fields);
    if unlisted.is_empty() {
        return Ok(());
    }
    let project = match target {
        WriteTarget::Project(project) => project.to_string(),
        WriteTarget::Issue(key) => match issue_project(client, key).await {
            Ok(project) => project,
            Err(err) => {
                tracing::warn!("IDs not checked: the project of {key} was not read: {err:#}");
                return Ok(());
            }
        },
    };
    let components = if unlisted.iter().any(|u| u.named == Named::Component) {
        match client.get_project_components(&project).await {
            Ok(components) => Some(components.into_iter().map(|c| c.id).collect()),
            Err(err) => {
                tracing::warn!(
                    "IDs not checked: the components of {project} were not read: {err:#}"
                );
                None
            }
        }
    } else {
        None
    };
    let versions = if unlisted.iter().any(|u| u.named == Named::Version) {
        match client.get_project_versions(&project, None, None).await {
            Ok(list) => Some(list.versions.into_iter().map(|v| v.id).collect()),
            Err(err) => {
                tracing::warn!("IDs not checked: the versions of {project} were not read: {err:#}");
                None
            }
        }
    } else {
        None
    };
    refuse_foreign(&project, &unlisted, components.as_ref(), versions.as_ref())
}

/// The component and version IDs in `fields` that their field of `screen`
/// does not list.
fn unlisted_ids<'a>(
    screen: &'a EditMeta,
    fields: &'a BTreeMap<String, serde_json::Value>,
) -> Vec<Unlisted<'a>> {
    let mut unlisted = Vec::new();
    for (field_id, value) in fields {
        let Some(field) = screen.fields.get(field_id) else {
            continue;
        };
        let Some(named) = Named::of(field) else {
            continue;
        };
        // One `{"id"}` for a version picker, a list of them otherwise.
        let items = match value {
            serde_json::Value::Array(items) => items.as_slice(),
            one => std::slice::from_ref(one),
        };
        for id in items.iter().filter_map(|item| item.get("id")?.as_str()) {
            if !field.allowed_options.iter().any(|option| option.id == id) {
                unlisted.push(Unlisted {
                    field_id,
                    field_name: &field.name,
                    named,
                    id,
                });
            }
        }
    }
    unlisted
}

/// Refuses those of `unlisted` that are not among the IDs `project` has. A
/// list that is `None` was not read, and refuses nothing.
fn refuse_foreign(
    project: &str,
    unlisted: &[Unlisted<'_>],
    components: Option<&BTreeSet<String>>,
    versions: Option<&BTreeSet<String>>,
) -> Result<()> {
    for one in unlisted {
        let (known, command, tool) = match one.named {
            Named::Component => (components, "component", "jira_component_list"),
            Named::Version => (versions, "version", "jira_version_list"),
        };
        if known.is_some_and(|known| !known.contains(one.id)) {
            let noun = one.named.noun();
            bail!(
                "Field '{}' ({}): project {project} has no {noun} with the ID {}, so Jira would \
                 refuse it. Digits the screen lists no name for are read as an ID; \
                 `jira {command} list --project {project}` (MCP: `{tool}`) lists the project's \
                 {noun}s and their IDs",
                one.field_name,
                one.field_id,
                one.id
            );
        }
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use serde_json::json;
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::*;
    use crate::atlassian::jira_bulk::BulkFieldOption;
    use crate::atlassian::jira_types::{EditMetaField, EditMetaSchema};

    fn field(name: &str, kind: &str, items: Option<&str>, listed: &[&str]) -> EditMetaField {
        EditMetaField {
            name: name.to_string(),
            schema: EditMetaSchema {
                kind: kind.to_string(),
                custom: None,
                items: items.map(str::to_string),
                system: None,
            },
            allowed_values: Vec::new(),
            allowed_options: listed
                .iter()
                .map(|id| BulkFieldOption {
                    id: (*id).to_string(),
                    name: format!("name {id}"),
                })
                .collect(),
            required: false,
            has_default: false,
        }
    }

    fn screen() -> EditMeta {
        EditMeta {
            fields: [
                (
                    "components",
                    field("Components", "array", Some("component"), &["20"]),
                ),
                (
                    "fixVersions",
                    field("Fix versions", "array", Some("version"), &["11"]),
                ),
                ("customfield_1", field("Target", "version", None, &["11"])),
                ("labels", field("Labels", "array", Some("string"), &[])),
            ]
            .into_iter()
            .map(|(id, field)| (id.to_string(), field))
            .collect(),
        }
    }

    fn fields(value: serde_json::Value) -> BTreeMap<String, serde_json::Value> {
        serde_json::from_value(value).unwrap()
    }

    async fn mount(server: &MockServer, route: &str, response: ResponseTemplate, reads: u64) {
        Mock::given(method("GET"))
            .and(path(route))
            .respond_with(response)
            .expect(reads)
            .mount(server)
            .await;
    }

    fn ok(body: serde_json::Value) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(body)
    }

    fn versions() -> serde_json::Value {
        json!([
            {"id": "10", "name": "0.9", "released": true, "archived": true},
            {"id": "11", "name": "1.0", "released": false, "archived": false}
        ])
    }

    fn client(server: &MockServer) -> AtlassianClient {
        AtlassianClient::new(&server.uri(), "u@t.com", "tok").unwrap()
    }

    async fn check(
        server: &MockServer,
        target: WriteTarget<'_>,
        value: serde_json::Value,
    ) -> Result<()> {
        check_unlisted_ids(&client(server), target, &screen(), &fields(value)).await
    }

    #[tokio::test]
    async fn nothing_is_read_when_the_screen_lists_every_id() {
        let server = MockServer::start().await;
        let value = json!({
            "components": [{"id": "20"}],
            "fixVersions": [],
            "customfield_1": null,
            "labels": ["99"],
            "unknown": {"id": "99"}
        });

        check(&server, WriteTarget::Issue("P-1"), value)
            .await
            .unwrap();

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_archived_version_of_the_project_is_left_to_jira() {
        let server = MockServer::start().await;
        mount(&server, "/rest/api/3/project/P/versions", ok(versions()), 1).await;

        let value =
            json!({"fixVersions": [{"id": "11"}, {"id": "10"}], "customfield_1": {"id": "10"}});

        check(&server, WriteTarget::Project("P"), value)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn an_id_the_project_lacks_is_refused() {
        for (value, field, noun) in [
            (
                json!({"fixVersions": [{"id": "99"}]}),
                "'Fix versions' (fixVersions)",
                "version",
            ),
            (
                json!({"customfield_1": {"id": "99"}}),
                "'Target' (customfield_1)",
                "version",
            ),
            (
                json!({"components": [{"id": "20"}, {"id": "99"}]}),
                "'Components' (components)",
                "component",
            ),
        ] {
            let server = MockServer::start().await;
            let (route, body) = if noun == "version" {
                ("/rest/api/3/project/P/versions", versions())
            } else {
                (
                    "/rest/api/3/project/P/components",
                    json!([{"id": "20", "name": "Backend"}]),
                )
            };
            mount(&server, route, ok(body), 1).await;

            let err = check(&server, WriteTarget::Project("P"), value)
                .await
                .unwrap_err()
                .to_string();

            assert!(err.contains(field), "{err}");
            assert!(
                err.contains(&format!("project P has no {noun} with the ID 99")),
                "{err}"
            );
            assert!(
                err.contains(&format!("jira {noun} list --project P")),
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn the_project_of_a_changed_issue_is_read() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/OLD-1"))
            .and(query_param("fields", "project"))
            .respond_with(ok(
                json!({"id": "1", "key": "P-9", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        mount(&server, "/rest/api/3/project/P/versions", ok(versions()), 1).await;

        let err = check(
            &server,
            WriteTarget::Issue("OLD-1"),
            json!({"fixVersions": [{"id": "99"}]}),
        )
        .await
        .unwrap_err();

        assert!(
            err.to_string().contains("project P has no version"),
            "{err}"
        );
    }

    #[test]
    fn what_cannot_be_read_refuses_nothing_and_is_warned_of() {
        let value = || json!({"components": [{"id": "99"}], "fixVersions": [{"id": "99"}]});

        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap();
            runtime.block_on(async {
                // The issue's project.
                let server = MockServer::start().await;
                let gone = ResponseTemplate::new(404);
                mount(&server, "/rest/api/3/issue/P-1", gone, 1).await;
                check(&server, WriteTarget::Issue("P-1"), value())
                    .await
                    .unwrap();

                // The project's lists.
                let server = MockServer::start().await;
                for route in [
                    "/rest/api/3/project/P/components",
                    "/rest/api/3/project/P/versions",
                ] {
                    mount(&server, route, ResponseTemplate::new(403), 1).await;
                }
                check(&server, WriteTarget::Project("P"), value())
                    .await
                    .unwrap();
            });
        });

        for unread in [
            "the project of P-1",
            "the components of P",
            "the versions of P",
        ] {
            assert!(logs.contains(unread), "{logs}");
        }
    }
}
