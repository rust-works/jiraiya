//! Refuses, before a write, a component or version ID that is none of the
//! project's, and an archived version Jira would not assign (issue #576).
//!
//! A screen can leave out an archived version, so an all-digit ID it does not
//! list is sent as written. Jira refuses one that belongs to another project,
//! or to nothing (`Version id '10000' is not valid`, seen live), but only on
//! the write itself, which a dry run does not make. So such an ID is looked
//! for among the project's own components or versions, archived ones
//! included, and refused when it is not there. One that is there is still sent
//! for Jira to judge.
//!
//! Fix versions and Affects versions are also bound to their archived
//! versions (seen live on Cloud, on a create and an edit). Jira refuses to add
//! one (`Cannot assign issue to versions ... as they have been archived`), but
//! takes a list that keeps one the issue holds. It reports an edit that leaves
//! a held one out as done, and keeps the version, so that is warned of. A
//! version picker custom field takes an archived version like any other.
//!
//! The check only ever adds a refusal Jira would make: when the project, its
//! list or the issue cannot be read, the value is sent as written, with a
//! warning.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Result};

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::Named;
use crate::atlassian::jira_bulk_edit::issue_project;
use crate::atlassian::jira_types::{EditMeta, JiraProjectVersion};
use crate::atlassian::request_url::path_segment;
use crate::atlassian::warnings;

/// The fields Jira neither adds an archived version to nor removes one from.
const ARCHIVE_BOUND: [&str; 2] = ["fixVersions", "versions"];

/// How the project written to is known.
#[derive(Debug, Clone, Copy)]
pub(crate) enum WriteTarget<'a> {
    /// A new issue, in the project of this key or ID.
    Project(&'a str),
    /// A change of the issue of this key or ID, whose project is read.
    Issue(&'a str),
    /// A transition of the issue of this key or ID. How Jira treats an
    /// archived version on a transition screen has not been seen, so only
    /// the ID is checked.
    Transition(&'a str),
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
/// field ID as resolved against `screen`, that `screen` does not list, and
/// what `fields` does to the archived versions of Fix versions and Affects
/// versions. The project is read only for an unlisted ID, and the issue only
/// for a change of one of those two fields.
///
/// # Errors
///
/// When the project of `target` has no component or version of such an ID, or
/// `fields` adds an archived version to Fix versions or Affects versions of a
/// new issue or a change.
pub(crate) async fn check_unlisted_ids(
    client: &AtlassianClient,
    target: WriteTarget<'_>,
    screen: &EditMeta,
    fields: &BTreeMap<String, serde_json::Value>,
) -> Result<()> {
    let unlisted = unlisted_ids(screen, fields);
    let versions = check_in_project(client, target, &unlisted).await?;
    match target {
        WriteTarget::Project(_) => refuse_archived_on_new_issue(&unlisted, &versions),
        WriteTarget::Issue(key) => {
            check_held_versions(client, key, screen, fields, &unlisted, &versions).await
        }
        WriteTarget::Transition(_) => Ok(()),
    }
}

/// Refuses an ID of `unlisted` that the project of `target` lacks. Returns the
/// project's versions, which are none unless an unlisted version ID had them
/// read.
async fn check_in_project(
    client: &AtlassianClient,
    target: WriteTarget<'_>,
    unlisted: &[Unlisted<'_>],
) -> Result<Vec<JiraProjectVersion>> {
    if unlisted.is_empty() {
        return Ok(Vec::new());
    }
    let project = match target {
        WriteTarget::Project(project) => project.to_string(),
        WriteTarget::Issue(key) | WriteTarget::Transition(key) => {
            match issue_project(client, key).await {
                Ok(project) => project,
                Err(err) => {
                    warnings::report(format!(
                        "IDs not checked: the project of {key} was not read: {err:#}"
                    ));
                    return Ok(Vec::new());
                }
            }
        }
    };
    let components = if unlisted.iter().any(|u| u.named == Named::Component) {
        match client.get_project_components(&project).await {
            Ok(components) => Some(components.into_iter().map(|c| c.id).collect()),
            Err(err) => {
                warnings::report(format!(
                    "IDs not checked: the components of {project} were not read: {err:#}"
                ));
                None
            }
        }
    } else {
        None
    };
    let versions = if unlisted.iter().any(|u| u.named == Named::Version) {
        match client.get_project_versions(&project, None, None).await {
            Ok(list) => Some(list.versions),
            Err(err) => {
                warnings::report(format!(
                    "IDs not checked: the versions of {project} were not read: {err:#}"
                ));
                None
            }
        }
    } else {
        None
    };
    let version_ids = versions
        .as_ref()
        .map(|list| list.iter().map(|v| v.id.clone()).collect());
    refuse_foreign(
        &project,
        unlisted,
        components.as_ref(),
        version_ids.as_ref(),
    )?;
    Ok(versions.unwrap_or_default())
}

/// The fields of [`ARCHIVE_BOUND`] among `unlisted` that are sent an archived
/// one of `versions`, with that version.
fn archived_sent<'a>(
    unlisted: &'a [Unlisted<'a>],
    versions: &'a [JiraProjectVersion],
) -> impl Iterator<Item = (&'a Unlisted<'a>, &'a JiraProjectVersion)> {
    unlisted
        .iter()
        .filter(|one| ARCHIVE_BOUND.contains(&one.field_id))
        .filter_map(|one| {
            let version = versions.iter().find(|v| v.archived && v.id == one.id)?;
            Some((one, version))
        })
}

/// Refuses an archived version for Fix versions or Affects versions of a new
/// issue.
fn refuse_archived_on_new_issue(
    unlisted: &[Unlisted<'_>],
    versions: &[JiraProjectVersion],
) -> Result<()> {
    if let Some((one, version)) = archived_sent(unlisted, versions).next() {
        bail!(
            "Field '{}' ({}): the version {:?} (ID {id}) is archived, and Jira refuses an \
             archived version there on a new issue. Give the field without it (on a clone, with \
             `--set-field` or `--subtask-field`; MCP: `custom_fields` or \
             `subtask_custom_fields`), or restore it with `jira version unarchive {id}` (MCP: \
             `jira_version_unarchive`)",
            one.field_name,
            one.field_id,
            version.name,
            id = version.id
        );
    }
    Ok(())
}

/// A version an issue holds in a field.
#[derive(Debug, serde::Deserialize)]
struct HeldVersion {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    archived: bool,
}

/// The versions the issue `key` holds in the [`ARCHIVE_BOUND`] fields, keyed
/// by field ID.
async fn held_versions(
    client: &AtlassianClient,
    key: &str,
) -> Result<BTreeMap<&'static str, Vec<HeldVersion>>> {
    #[derive(serde::Deserialize)]
    struct IssueRaw {
        fields: FieldsRaw,
    }
    #[derive(serde::Deserialize)]
    struct FieldsRaw {
        #[serde(default, rename = "fixVersions")]
        fix_versions: Option<Vec<HeldVersion>>,
        #[serde(default)]
        versions: Option<Vec<HeldVersion>>,
    }
    let url = client.jira_api_url(&format!(
        "issue/{}?fields={}",
        path_segment("issue key", key)?,
        ARCHIVE_BOUND.join(",")
    ));
    let response = client.get_json(&url).await?;
    let issue: IssueRaw = AtlassianClient::parse_json(
        AtlassianClient::ensure_success(response).await?,
        "Failed to parse JIRA issue response",
    )
    .await?;
    let FieldsRaw {
        fix_versions,
        versions,
    } = issue.fields;
    Ok(ARCHIVE_BOUND
        .into_iter()
        .zip([fix_versions, versions])
        .map(|(id, held)| (id, held.unwrap_or_default()))
        .collect())
}

/// Checks what a change of `key` does to the archived versions of Fix versions
/// and Affects versions, when `fields` sets either: refuses one the field does
/// not hold, and warns of a held one left out, which Jira keeps.
async fn check_held_versions(
    client: &AtlassianClient,
    key: &str,
    screen: &EditMeta,
    fields: &BTreeMap<String, serde_json::Value>,
    unlisted: &[Unlisted<'_>],
    versions: &[JiraProjectVersion],
) -> Result<()> {
    let set: Vec<(&str, BTreeSet<&str>)> = ARCHIVE_BOUND
        .into_iter()
        .filter_map(|id| {
            let ids = fields.get(id)?.as_array()?;
            let ids = ids.iter().filter_map(|item| item.get("id")?.as_str());
            Some((id, ids.collect()))
        })
        .collect();
    // Server and Data Center have not been seen.
    if set.is_empty() || client.auth_mode() == AuthMode::Bearer {
        return Ok(());
    }
    let held = match held_versions(client, key).await {
        Ok(held) => held,
        Err(err) => {
            warnings::report(format!(
                "archived versions not checked: {key} was not read: {err:#}"
            ));
            return Ok(());
        }
    };
    let held_in = |field: &str| held.get(field).map_or(&[][..], Vec::as_slice);
    let added = archived_sent(unlisted, versions)
        .find(|(one, version)| !held_in(one.field_id).iter().any(|h| h.id == version.id));
    if let Some((one, version)) = added {
        bail!(
            "Field '{}' ({}): the version {:?} (ID {id}) is archived and {key} does not hold it \
             there, and Jira refuses to add an archived version. `jira version unarchive {id}` \
             (MCP: `jira_version_unarchive`) restores it",
            one.field_name,
            one.field_id,
            version.name,
            id = version.id
        );
    }
    for (field, sent) in &set {
        let name = screen
            .fields
            .get(*field)
            .map_or(*field, |f| f.name.as_str());
        for kept in held_in(field)
            .iter()
            .filter(|h| h.archived && !sent.contains(h.id.as_str()))
        {
            warnings::report(format!(
                "{name} of {key} keeps the archived version {:?} (ID {id}): Jira reports an edit \
                 that leaves it out as done, but does not remove it. To remove it, restore it \
                 first with `jira version unarchive {id}` (MCP: `jira_version_unarchive`)",
                kept.name,
                id = kept.id
            ));
        }
    }
    Ok(())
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
                (
                    "versions",
                    field("Affects versions", "array", Some("version"), &["11"]),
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

        check(&server, WriteTarget::Project("P"), value)
            .await
            .unwrap();

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_version_picker_takes_an_archived_version() {
        let server = MockServer::start().await;
        mount(&server, "/rest/api/3/project/P/versions", ok(versions()), 1).await;

        let value = json!({"customfield_1": {"id": "10"}, "fixVersions": [{"id": "11"}]});

        check(&server, WriteTarget::Project("P"), value)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_new_issue_takes_no_archived_version_in_fix_or_affects_versions() {
        for (id, name) in [
            ("fixVersions", "Fix versions"),
            ("versions", "Affects versions"),
        ] {
            let server = MockServer::start().await;
            mount(&server, "/rest/api/3/project/P/versions", ok(versions()), 1).await;

            let value = json!({id: [{"id": "11"}, {"id": "10"}]});
            let err = check(&server, WriteTarget::Project("P"), value)
                .await
                .unwrap_err()
                .to_string();

            assert!(
                err.starts_with(&format!(
                    "Field '{name}' ({id}): the version \"0.9\" (ID 10) is archived, and Jira \
                     refuses an archived version there on a new issue"
                )),
                "{err}"
            );
            assert!(err.contains("jira version unarchive 10"), "{err}");
        }
    }

    /// Mounts the reads of an edit of `P-1`, whose Fix versions hold the
    /// archived version 10 and whose Affects versions hold nothing.
    async fn mount_holder(server: &MockServer, project_reads: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .and(query_param("fields", "project"))
            .respond_with(ok(
                json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(project_reads)
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .and(query_param("fields", "fixVersions,versions"))
            .respond_with(ok(json!({"id": "1", "key": "P-1", "fields": {
                "fixVersions": [
                    {"id": "10", "name": "0.9", "archived": true},
                    {"id": "11", "name": "1.0", "archived": false}
                ],
                "versions": null
            }})))
            .expect(1)
            .mount(server)
            .await;
        mount(
            server,
            "/rest/api/3/project/P/versions",
            ok(versions()),
            project_reads,
        )
        .await;
    }

    async fn edit(server: &MockServer, value: serde_json::Value) -> (Result<()>, Vec<String>) {
        warnings::collect(check(server, WriteTarget::Issue("P-1"), value)).await
    }

    #[tokio::test]
    async fn an_edit_may_keep_a_held_archived_version() {
        let server = MockServer::start().await;
        mount_holder(&server, 1).await;

        let (result, warned) = edit(&server, json!({"fixVersions": [{"id": "10"}]})).await;

        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn an_edit_adding_an_archived_version_is_refused() {
        let server = MockServer::start().await;
        mount_holder(&server, 1).await;

        // Held in Fix versions, but not where it is added.
        let value = json!({"fixVersions": [{"id": "10"}], "versions": [{"id": "10"}]});
        let (result, warned) = edit(&server, value).await;

        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with(
                "Field 'Affects versions' (versions): the version \"0.9\" (ID 10) is archived \
                 and P-1 does not hold it there"
            ),
            "{err}"
        );
        assert!(err.contains("jira version unarchive 10"), "{err}");
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn an_edit_leaving_out_a_held_archived_version_is_warned_of() {
        for value in [
            json!({"fixVersions": [{"id": "11"}]}),
            json!({"fixVersions": []}),
        ] {
            let server = MockServer::start().await;
            // Every ID is listed, so the project is not read.
            mount_holder(&server, 0).await;

            let (result, warned) = edit(&server, value).await;

            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0]
                    .starts_with("Fix versions of P-1 keeps the archived version \"0.9\" (ID 10)"),
                "{warned:?}"
            );
            assert!(
                warned[0].contains("jira version unarchive 10"),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn an_issue_that_cannot_be_read_gets_the_list_as_written() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/issue/P-1",
            ResponseTemplate::new(404),
            1,
        )
        .await;

        let (result, warned) = edit(&server, json!({"fixVersions": []})).await;

        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("archived versions not checked: P-1 was not read"),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn a_transition_and_a_server_edit_are_not_checked_for_archived_versions() {
        let server = MockServer::start().await;
        let value = json!({"fixVersions": []});

        check(&server, WriteTarget::Transition("P-1"), value.clone())
            .await
            .unwrap();
        check_unlisted_ids(
            &crate::test_support::pat_client(&server.uri()),
            WriteTarget::Issue("P-1"),
            &screen(),
            &fields(value),
        )
        .await
        .unwrap();

        assert!(server.received_requests().await.unwrap().is_empty());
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
                // The issue's project, and the versions it holds.
                let server = MockServer::start().await;
                let gone = ResponseTemplate::new(404);
                mount(&server, "/rest/api/3/issue/P-1", gone, 2).await;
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
