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
//! a held one out as done, and keeps the version, so that is warned of. So is a
//! bulk edit that sets, clears or removes either field of issues that hold one
//! it would not take away ([`warn_of_bulk_kept_versions`]). A version picker
//! custom field takes an archived version like any other.
//!
//! A screen that leaves out the archived version an issue holds cannot name it
//! either, so a value an edit screen refuses is looked up among those too
//! ([`resolve_naming_held`]). Naming any other archived version stays refused,
//! and the refusal says that it is archived ([`saying_archived`]).
//!
//! A bulk edit given by field name is refused an archived version in
//! [`crate::atlassian::jira_bulk_edit`]; one written as Jira's
//! `editedFieldsInput` is refused one it sets or adds here
//! ([`refuse_bulk_archived`]).
//!
//! The check only ever adds a refusal Jira would make: when the project, its
//! list or the issue cannot be read, the value is sent as written, with a
//! warning.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{resolve_custom_fields, Named};
use crate::atlassian::jira_bulk::{describe_keys, issue_count, BulkFieldOption};
use crate::atlassian::jira_bulk_edit::issue_project;
use crate::atlassian::jira_bulk_read::field_of;
use crate::atlassian::jira_types::{EditMeta, JiraProjectVersion};
use crate::atlassian::jira_write::matching_ids;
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
#[derive(Debug, Deserialize)]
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

/// `screen`, with the archived ones of `held`, the versions an issue holds in
/// the field `field_id`, added to those that field offers. Jira's edit screens
/// leave them out of Fix versions and Affects versions. `None` when that adds
/// nothing, as for any other field.
fn offering(screen: &EditMeta, field_id: &str, held: &[HeldVersion]) -> Option<EditMeta> {
    if !ARCHIVE_BOUND.contains(&field_id) {
        return None;
    }
    let field = screen.fields.get(field_id)?;
    let unlisted: Vec<BulkFieldOption> = held
        .iter()
        .filter(|h| h.archived && !field.allowed_options.iter().any(|o| o.id == h.id))
        .map(|h| BulkFieldOption {
            id: h.id.clone(),
            name: h.name.clone(),
        })
        .collect();
    if unlisted.is_empty() {
        return None;
    }
    let mut wider = screen.clone();
    wider
        .fields
        .get_mut(field_id)?
        .allowed_options
        .extend(unlisted);
    Some(wider)
}

/// [`offering`] for `values`, the field `field_id` of an issue as read. A
/// value that is no list of versions holds none.
pub(crate) fn offering_held(
    screen: &EditMeta,
    field_id: &str,
    values: &[serde_json::Value],
) -> Option<EditMeta> {
    let held: Vec<HeldVersion> = values
        .iter()
        .filter_map(|value| Vec::<HeldVersion>::deserialize(value).ok())
        .flatten()
        .collect();
    offering(screen, field_id, &held)
}

/// Whether `name`, an entry's key, names a field of [`ARCHIVE_BOUND`] on
/// `screen`.
fn names_archive_bound(screen: &EditMeta, name: &str) -> bool {
    matching_ids(screen, name)
        .iter()
        .any(|id| ARCHIVE_BOUND.contains(id))
}

/// Resolves `scalars` against `screen`, the edit screen of the issue `key`, as
/// [`resolve_custom_fields`] does. When a value is refused and `scalars` set
/// Fix versions or Affects versions, the issue is read, and the values are
/// resolved again with the archived versions it holds there offered too, so
/// that an edit can name one it keeps. A refusal that stands says when it is of
/// an archived version ([`saying_archived`]).
///
/// # Errors
///
/// As [`resolve_custom_fields`].
pub(crate) async fn resolve_naming_held(
    client: &AtlassianClient,
    key: &str,
    scalars: &BTreeMap<String, serde_norway::Value>,
    screen: &EditMeta,
) -> Result<BTreeMap<String, serde_json::Value>> {
    let refused = match resolve_custom_fields(scalars, &[], screen) {
        Ok(resolved) => return Ok(resolved),
        Err(err) => err,
    };
    if !scalars.keys().any(|name| names_archive_bound(screen, name)) {
        return Err(refused);
    }
    let held = match held_versions(client, key).await {
        Ok(held) => held,
        Err(err) => {
            warnings::report(format!(
                "archived versions not looked up: {key} was not read: {err:#}"
            ));
            return Err(refused);
        }
    };
    let mut wider = None;
    for (field_id, held) in &held {
        wider = offering(wider.as_ref().unwrap_or(screen), field_id, held).or(wider);
    }
    let (screen, refused) = match &wider {
        Some(wider) => match resolve_custom_fields(scalars, &[], wider) {
            Ok(resolved) => return Ok(resolved),
            Err(err) => (wider, err),
        },
        None => (screen, refused),
    };
    let target = WriteTarget::Issue(key);
    Err(saying_archived(client, target, scalars, screen, refused).await)
}

/// The versions of the project of the issue `key`, archived ones included.
async fn versions_beside(client: &AtlassianClient, key: &str) -> Result<Vec<JiraProjectVersion>> {
    let project = issue_project(client, key)
        .await
        .with_context(|| format!("the project of {key} was not read"))?;
    versions_in(client, &project).await
}

/// The versions of `project`, archived ones included.
async fn versions_in(client: &AtlassianClient, project: &str) -> Result<Vec<JiraProjectVersion>> {
    let list = client
        .get_project_versions(project, None, None)
        .await
        .with_context(|| format!("the versions of {project} were not read"))?;
    Ok(list.versions)
}

/// `refused`, the refusal [`resolve_custom_fields`] gave `scalars` against
/// `screen`, saying so first when what it refused is an archived version named
/// for Fix versions or Affects versions, which the screens leave out. The
/// project of `target` is read only for a refusal of one of those two fields.
/// It stays a refusal either way.
pub(crate) async fn saying_archived(
    client: &AtlassianClient,
    target: WriteTarget<'_>,
    scalars: &BTreeMap<String, serde_norway::Value>,
    screen: &EditMeta,
    refused: anyhow::Error,
) -> anyhow::Error {
    // The entry of either field that was refused with these very words.
    let said = format!("{refused:#}");
    let entry = scalars
        .iter()
        .filter(|(name, _)| names_archive_bound(screen, name))
        .map(|(name, value)| BTreeMap::from([(name.clone(), value.clone())]))
        .find(|one| {
            resolve_custom_fields(one, &[], screen).is_err_and(|err| format!("{err:#}") == said)
        });
    let Some(entry) = entry else {
        return refused;
    };
    let versions = match target {
        WriteTarget::Project(project) => versions_in(client, project).await,
        WriteTarget::Issue(key) | WriteTarget::Transition(key) => {
            versions_beside(client, key).await
        }
    };
    let versions = match versions {
        Ok(versions) => versions,
        Err(err) => {
            warnings::report(format!("archived versions not looked up: {err:#}"));
            return refused;
        }
    };
    // Offered under a marked ID, so that a version found by its name is told
    // from an ID written out beside it, which was not what got refused.
    const BY_NAME: &str = "archived:";
    let mut wider = screen.clone();
    for field_id in ARCHIVE_BOUND {
        if let Some(field) = wider.fields.get_mut(field_id) {
            let unlisted: Vec<BulkFieldOption> = versions
                .iter()
                .filter(|v| v.archived && !field.allowed_options.iter().any(|o| o.id == v.id))
                .map(|v| BulkFieldOption {
                    id: format!("{BY_NAME}{}", v.id),
                    name: v.name.clone(),
                })
                .collect();
            field.allowed_options.extend(unlisted);
        }
    }
    // With the archived versions offered the entry, one field, resolves only
    // if they are all it lacked.
    let named = resolve_custom_fields(&entry, &[], &wider)
        .ok()
        .and_then(|resolved| {
            let (field_id, value) = resolved.into_iter().next()?;
            let id = value
                .as_array()?
                .iter()
                .find_map(|item| item.get("id")?.as_str()?.strip_prefix(BY_NAME))?;
            let version = versions.iter().find(|v| v.id == id)?;
            let name = &screen.fields.get(&field_id)?.name;
            Some((field_id, name, version))
        });
    let Some((field_id, name, version)) = named else {
        return refused;
    };
    let id = &version.id;
    let restore = format!("`jira version unarchive {id}` (MCP: `jira_version_unarchive`)");
    let remedy = if matches!(target, WriteTarget::Project(_)) {
        format!(
            "Give the field without it (on a clone, with `--set-field` or `--subtask-field`; \
             MCP: `custom_fields` or `subtask_custom_fields`), or restore it with {restore}"
        )
    } else {
        format!("{restore} restores it")
    };
    refused.context(format!(
        "Field '{name}' ({field_id}): the version {:?} (ID {id}) is archived, which is why the \
         screen does not offer it. {remedy}",
        version.name
    ))
}

/// The versions a bulk edit takes out of a field of [`ARCHIVE_BOUND`], were
/// they not archived.
#[derive(Debug)]
enum Takes {
    /// Every version but these: a replacement of the list, or its emptying.
    AllBut(BTreeSet<String>),
    /// These: a removal.
    These(BTreeSet<String>),
}

impl Takes {
    fn takes(&self, id: &str) -> bool {
        match self {
            Self::AllBut(ids) => !ids.contains(id),
            Self::These(ids) => ids.contains(id),
        }
    }
}

/// An entry of a bulk edit's `multipleVersionPickerFields` for a field of
/// [`ARCHIVE_BOUND`].
struct BulkVersions<'a> {
    field: &'static str,
    /// `ADD`, `REMOVE`, `REPLACE` or `REMOVE_ALL`.
    operation: &'a str,
    ids: BTreeSet<String>,
}

/// The entries of `edits`, a bulk edit's `editedFieldsInput`, for the fields of
/// [`ARCHIVE_BOUND`] that `actions` (its `selectedActions`) names.
fn bulk_versions<'a>(
    edits: &'a serde_json::Value,
    actions: &'a [String],
) -> impl Iterator<Item = BulkVersions<'a>> {
    edits
        .get("multipleVersionPickerFields")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(move |entry| {
            let field = entry.get("fieldId")?.as_str()?;
            let field = ARCHIVE_BOUND.into_iter().find(|id| *id == field)?;
            if !actions.iter().any(|action| action == field) {
                return None;
            }
            // An ID is text here, but edits written by hand may give a number.
            let ids = entry
                .get("versions")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|version| match version.get("versionId")? {
                    serde_json::Value::String(id) => Some(id.clone()),
                    serde_json::Value::Number(id) => Some(id.to_string()),
                    _ => None,
                })
                .collect();
            Some(BulkVersions {
                field,
                operation: entry.get("bulkEditMultiSelectFieldOption")?.as_str()?,
                ids,
            })
        })
}

/// What `edits`, a bulk edit's `editedFieldsInput`, takes out of the fields of
/// [`ARCHIVE_BOUND`] that `actions` (its `selectedActions`) names. An addition
/// takes nothing out.
fn bulk_takes(edits: &serde_json::Value, actions: &[String]) -> Vec<(&'static str, Takes)> {
    bulk_versions(edits, actions)
        .filter_map(|entry| {
            let takes = match entry.operation {
                "REPLACE" => Takes::AllBut(entry.ids),
                "REMOVE_ALL" => Takes::AllBut(BTreeSet::new()),
                "REMOVE" => Takes::These(entry.ids),
                _ => return None,
            };
            Some((entry.field, takes))
        })
        .collect()
}

/// What Jira calls the field of [`ARCHIVE_BOUND`] with the ID `id`.
fn archive_bound_name(id: &str) -> &'static str {
    if id == "versions" {
        "Affects versions"
    } else {
        "Fix versions"
    }
}

/// Refuses `edits` and `actions`, a bulk edit's `editedFieldsInput` and
/// `selectedActions` as written by hand, when they set or add an archived
/// version in Fix versions or Affects versions: Jira refuses the whole edit
/// (seen live on Cloud). A removal is left to Jira, which in a company-managed
/// project completes the task and keeps the version, so it is warned of instead
/// ([`warn_of_bulk_kept_versions`]).
///
/// Only such an edit reads anything: the project of the first of `keys`, the
/// issues edited (Jira bulk edits versions only on issues of one project), and
/// its versions. When either cannot be read, the edit goes on with a warning.
///
/// # Errors
///
/// When the edit sets or adds an archived version of that project.
pub(crate) async fn refuse_bulk_archived(
    client: &AtlassianClient,
    keys: &[String],
    edits: &serde_json::Value,
    actions: &[String],
) -> Result<()> {
    let given: Vec<BulkVersions<'_>> = bulk_versions(edits, actions)
        .filter(|entry| matches!(entry.operation, "ADD" | "REPLACE") && !entry.ids.is_empty())
        .collect();
    let Some(first) = keys.first().filter(|_| !given.is_empty()) else {
        return Ok(());
    };
    let versions = match versions_beside(client, first).await {
        Ok(versions) => versions,
        Err(err) => {
            warnings::report(format!("archived versions not checked: {err:#}"));
            return Ok(());
        }
    };
    for entry in &given {
        let found = versions
            .iter()
            .find(|v| v.archived && entry.ids.contains(&v.id));
        if let Some(version) = found {
            let verb = if entry.operation == "ADD" {
                "add to"
            } else {
                "set"
            };
            bail!(
                "Cannot {verb} field \"{}\" ({}) in a bulk edit: the version {:?} (ID {id}) is \
                 archived, and Jira refuses an edit that sets or adds an archived version there. \
                 `jira version unarchive {id}` (MCP: `jira_version_unarchive`) restores it",
                archive_bound_name(entry.field),
                entry.field,
                version.name,
                id = version.id
            );
        }
    }
    Ok(())
}

/// An archived version, by the field it is held in and its ID, with its name
/// and the keys of the issues that keep it.
type Kept = BTreeMap<(&'static str, String), (String, Vec<String>)>;

/// The archived versions the issues `keys` hold that `takes` would take out,
/// were they not archived. Keys that name no issue Jira returns are warned of,
/// as not checked.
async fn kept_versions(
    client: &AtlassianClient,
    keys: &[String],
    takes: &[(&'static str, Takes)],
) -> Result<Kept> {
    // Edits written by hand can name a field twice; it is read once.
    let fields: BTreeSet<&'static str> = takes.iter().map(|(field, _)| *field).collect();
    let asked: Vec<String> = fields.iter().map(ToString::to_string).collect();
    let read = client.read_current_issues(keys, &asked).await?;
    if !read.missing.is_empty() {
        warnings::report(format!(
            "archived versions not checked: {} could not be read",
            describe_keys(&read.missing)
        ));
    }
    let mut kept = Kept::new();
    for mut issue in read.issues {
        for &field in &fields {
            let held: Option<Vec<HeldVersion>> = field_of(&mut issue, field)?;
            for version in held.into_iter().flatten().filter(|v| {
                v.archived
                    && takes
                        .iter()
                        .any(|(of, takes)| *of == field && takes.takes(&v.id))
            }) {
                kept.entry((field, version.id))
                    .or_insert_with(|| (version.name, Vec::new()))
                    .1
                    .push(issue.key.clone());
            }
        }
    }
    Ok(kept)
}

/// Warns of each archived version that the issues `keys` would keep through a
/// bulk edit of `edits` and `actions` (its `editedFieldsInput` and
/// `selectedActions`) that sets, clears or removes Fix versions or Affects
/// versions: Jira does not remove it, and a company-managed project reports the
/// task as complete (seen live on Cloud). The issues are read only for such an
/// edit, and one that cannot be read is warned of, not refused.
pub(crate) async fn warn_of_bulk_kept_versions(
    client: &AtlassianClient,
    keys: &[String],
    edits: &serde_json::Value,
    actions: &[String],
) {
    let takes = bulk_takes(edits, actions);
    if takes.is_empty() {
        return;
    }
    let kept = match kept_versions(client, keys, &takes).await {
        Ok(kept) => kept,
        Err(err) => {
            warnings::report(format!(
                "archived versions not checked: the issues were not read: {err:#}"
            ));
            return;
        }
    };
    for ((field, id), (name, issues)) in kept {
        let field = archive_bound_name(field);
        warnings::report(format!(
            "{field} keeps the archived version {name:?} (ID {id}) on {} ({}): Jira does not \
             remove it, though a company-managed project reports such a bulk edit as complete. To \
             remove it, restore it first with `jira version unarchive {id}` (MCP: \
             `jira_version_unarchive`)",
            issue_count(issues.len()),
            describe_keys(&issues)
        ));
    }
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
    use wiremock::matchers::{body_json, method, path, query_param};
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

    // ── bulk edits (rust-works/jiraiya#754) ───────────────────

    fn strings(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_string()).collect()
    }

    fn version_edit(field: &str, option: &str, ids: &[&str]) -> serde_json::Value {
        let versions: Vec<_> = ids.iter().map(|id| json!({"versionId": id})).collect();
        json!({"fieldId": field, "bulkEditMultiSelectFieldOption": option, "versions": versions})
    }

    fn bulk(entries: &[serde_json::Value]) -> serde_json::Value {
        json!({"multipleVersionPickerFields": entries})
    }

    /// Mounts one bulk read of `fields` of `P-1`, `P-2` and `P-3`: the first
    /// two hold the archived version 10 in Fix versions, the second also in
    /// Affects versions, and the third holds no archived one.
    async fn mount_bulk_holders(server: &MockServer, fields: &[&str]) {
        let archived = json!({"id": "10", "name": "0.9", "archived": true});
        let current = json!({"id": "11", "name": "1.0", "archived": false});
        let issue = |n: u32, fix: serde_json::Value, affects: serde_json::Value| {
            json!({"id": n.to_string(), "key": format!("P-{n}"),
                "fields": {"fixVersions": fix, "versions": affects}})
        };
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["P-1", "P-2", "P-3"],
                "fields": fields,
            })))
            .respond_with(ok(json!({"issues": [
                issue(1, json!([archived, current]), json!([])),
                issue(2, json!([archived]), json!([archived])),
                issue(3, json!([current]), serde_json::Value::Null),
            ]})))
            .expect(1)
            .mount(server)
            .await;
    }

    async fn bulk_warnings(
        server: &MockServer,
        edits: serde_json::Value,
        actions: &[&str],
    ) -> Vec<String> {
        let client = client(server);
        let keys = strings(&["P-1", "P-2", "P-3"]);
        let actions = strings(actions);
        warnings::collect(warn_of_bulk_kept_versions(&client, &keys, &edits, &actions))
            .await
            .1
    }

    #[tokio::test]
    async fn a_bulk_edit_that_sets_clears_or_removes_is_warned_of_what_stays() {
        for (option, ids) in [
            ("REPLACE", &["11"][..]),
            ("REMOVE_ALL", &[][..]),
            ("REMOVE", &["10", "11"][..]),
        ] {
            let server = MockServer::start().await;
            mount_bulk_holders(&server, &["fixVersions"]).await;

            let edits = bulk(&[version_edit("fixVersions", option, ids)]);
            let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

            assert_eq!(warned.len(), 1, "{option}: {warned:?}");
            assert!(
                warned[0].starts_with(
                    "Fix versions keeps the archived version \"0.9\" (ID 10) on 2 issues \
                     (P-1, P-2): Jira does not remove it"
                ),
                "{warned:?}"
            );
            assert!(
                warned[0].contains("jira version unarchive 10"),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_bulk_edit_of_both_fields_reads_once_and_warns_of_each() {
        let server = MockServer::start().await;
        mount_bulk_holders(&server, &["fixVersions", "versions"]).await;

        // A hand-written edit may give an ID as a number.
        let edits = bulk(&[
            json!({"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REMOVE",
                "versions": [{"versionId": 10}]}),
            version_edit("versions", "REMOVE_ALL", &[]),
        ]);
        let warned = bulk_warnings(&server, edits, &["fixVersions", "versions"]).await;

        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(
            warned[0].starts_with("Fix versions keeps") && warned[0].contains("(P-1, P-2)"),
            "{warned:?}"
        );
        assert!(
            warned[1].starts_with(
                "Affects versions keeps the archived version \"0.9\" (ID 10) on 1 issue (P-2)"
            ),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn a_bulk_edit_that_leaves_the_archived_version_alone_is_not_warned_of() {
        for (option, ids) in [("REPLACE", &["10"][..]), ("REMOVE", &["11"][..])] {
            let server = MockServer::start().await;
            mount_bulk_holders(&server, &["fixVersions"]).await;

            let edits = bulk(&[version_edit("fixVersions", option, ids)]);
            let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

            assert!(warned.is_empty(), "{option}: {warned:?}");
        }
    }

    #[tokio::test]
    async fn a_bulk_edit_that_takes_nothing_out_reads_nothing() {
        let server = MockServer::start().await;
        let all = &["fixVersions", "versions", "customfield_1", "components"][..];

        for (edits, actions) in [
            (bulk(&[version_edit("fixVersions", "ADD", &["11"])]), all),
            (
                bulk(&[version_edit("customfield_1", "REMOVE_ALL", &[])]),
                all,
            ),
            // The field is not one the edit changes.
            (
                bulk(&[version_edit("fixVersions", "REMOVE_ALL", &[])]),
                &["labels"][..],
            ),
            (bulk(&[json!({"fieldId": "fixVersions"})]), all),
            (bulk(&[json!({})]), all),
            (json!({"priority": {"priorityId": "1"}}), all),
        ] {
            let warned = bulk_warnings(&server, edits, actions).await;
            assert!(warned.is_empty(), "{warned:?}");
        }

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[test]
    fn a_removal_takes_the_ids_it_can_read() {
        let edits = bulk(&[json!({"fieldId": "versions",
            "bulkEditMultiSelectFieldOption": "REMOVE",
            "versions": [{"versionId": "10"}, {"versionId": 11}, {"versionId": null}, {}]})]);

        let takes = bulk_takes(&edits, &strings(&["versions"]));

        assert!(matches!(
            takes.as_slice(),
            [("versions", Takes::These(ids))] if ids.iter().eq(["10", "11"])
        ));
    }

    #[tokio::test]
    async fn a_field_named_twice_is_checked_for_each_of_its_entries() {
        let server = MockServer::start().await;
        mount_bulk_holders(&server, &["fixVersions"]).await;

        let edits = bulk(&[
            version_edit("fixVersions", "REMOVE", &["11"]),
            version_edit("fixVersions", "REMOVE", &["10"]),
        ]);
        let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(warned[0].contains("on 2 issues (P-1, P-2)"), "{warned:?}");
    }

    #[tokio::test]
    async fn an_issue_jira_does_not_return_is_warned_of_as_not_checked() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ok(json!({"issues": [
                {"id": "1", "key": "P-1", "fields": {"fixVersions": [
                    {"id": "10", "name": "0.9", "archived": true}
                ]}},
                {"id": "3", "key": "P-3", "fields": {}}
            ]})))
            .expect(1)
            .mount(&server)
            .await;
        mount(
            &server,
            "/rest/api/3/issue/P-2",
            ResponseTemplate::new(404),
            1,
        )
        .await;

        let edits = bulk(&[version_edit("fixVersions", "REMOVE_ALL", &[])]);
        let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

        assert_eq!(warned.len(), 2, "{warned:?}");
        assert_eq!(
            warned[0],
            "archived versions not checked: P-2 could not be read"
        );
        assert!(warned[1].contains("on 1 issue (P-1)"), "{warned:?}");
    }

    #[tokio::test]
    async fn issues_a_bulk_edit_cannot_read_are_warned_of() {
        for response in [
            ResponseTemplate::new(403),
            ok(json!({"issues": [
                {"id": "1", "key": "P-1", "fields": {"fixVersions": "x"}},
                {"id": "2", "key": "P-2", "fields": {}},
                {"id": "3", "key": "P-3", "fields": {}}
            ]})),
        ] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;

            let edits = bulk(&[version_edit("fixVersions", "REMOVE_ALL", &[])]);
            let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with("archived versions not checked: the issues were not read"),
                "{warned:?}"
            );
        }
    }

    // ── naming a held archived version (rust-works/jiraiya#754)

    fn scalars(yaml: &str) -> BTreeMap<String, serde_norway::Value> {
        serde_norway::from_str(yaml).unwrap()
    }

    /// Resolves `yaml` on the edit screen of `P-1`.
    async fn name(
        server: &MockServer,
        yaml: &str,
    ) -> (Result<BTreeMap<String, serde_json::Value>>, Vec<String>) {
        warnings::collect(resolve_naming_held(
            &client(server),
            "P-1",
            &scalars(yaml),
            &screen(),
        ))
        .await
    }

    #[tokio::test]
    async fn an_edit_names_an_archived_version_the_issue_holds() {
        for field in ["Fix versions", "fixVersions"] {
            let server = MockServer::start().await;
            mount_holder(&server, 0).await;

            // `name 11` is listed by the screen; `0.9` only by the issue.
            let yaml = format!("{field}: [name 11, '0.9']");
            let (resolved, warned) = name(&server, &yaml).await;

            assert_eq!(
                resolved.unwrap(),
                fields(json!({"fixVersions": [{"id": "11"}, {"id": "10"}]}))
            );
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_value_the_screen_takes_reads_nothing() {
        let server = MockServer::start().await;

        let (resolved, _) = name(&server, "Fix versions: [name 11]").await;
        resolved.unwrap();
        // Refused, but no field that holds what the screen leaves out.
        let (refused, _) = name(&server, "Components: [Gone]").await;
        refused.unwrap_err();

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_name_the_issue_does_not_hold_there_stays_refused() {
        for (yaml, offered, archived) in [
            // Held in Fix versions only, so not offered for Affects versions.
            (
                "Affects versions: ['0.9']",
                "\"0.9\" is not one of its options: \"name 11\" (id: 11)",
                true,
            ),
            // The refusal lists what can be named now.
            (
                "Fix versions: [Gone]",
                "\"Gone\" is not one of its options: \"name 11\" (id: 11), \"0.9\" (id: 10)",
                false,
            ),
        ] {
            let server = MockServer::start().await;
            // The project and its versions, to tell whether it is archived.
            mount_holder(&server, 1).await;

            let (resolved, _) = name(&server, yaml).await;

            let err = format!("{:#}", resolved.unwrap_err());
            assert!(err.contains(offered), "{err}");
            assert!(!err.contains("Give the field without it"), "{err}");
            assert_eq!(
                err.starts_with(
                    "Field 'Affects versions' (versions): the version \"0.9\" (ID 10) is archived"
                ),
                archived,
                "{err}"
            );
        }
    }

    #[tokio::test]
    async fn a_name_is_refused_when_the_issue_cannot_be_read() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/issue/P-1",
            ResponseTemplate::new(404),
            1,
        )
        .await;

        let (resolved, warned) = name(&server, "Fix versions: ['0.9']").await;

        let err = format!("{:#}", resolved.unwrap_err());
        assert!(err.contains("\"0.9\" is not one of its options"), "{err}");
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("archived versions not looked up: P-1 was not read"),
            "{warned:?}"
        );
    }

    #[test]
    fn only_the_archived_versions_a_screen_leaves_out_are_offered() {
        let values = [json!([
            {"id": "10", "name": "0.9", "archived": true},
            {"id": "11", "name": "1.0", "archived": true},
            {"id": "12", "name": "2.0", "archived": false}
        ])];

        let wider = offering_held(&screen(), "fixVersions", &values).unwrap();
        let ids: Vec<&str> = wider.fields["fixVersions"]
            .allowed_options
            .iter()
            .map(|o| o.id.as_str())
            .collect();
        assert_eq!(ids, ["11", "10"]);

        assert!(offering_held(&screen(), "customfield_1", &values).is_none());
        assert!(offering_held(&screen(), "fixVersions", &[json!("text")]).is_none());
        assert!(offering_held(&EditMeta::default(), "fixVersions", &values).is_none());
    }

    // ── saying a refused name is archived (rust-works/jiraiya#760)

    /// Refuses `yaml` on the screen of a new issue of `P` and explains it.
    /// Returns the refusal as it was, as it comes out, and the warnings.
    async fn explain(server: &MockServer, yaml: &str) -> (String, String, Vec<String>) {
        let scalars = scalars(yaml);
        let refused = resolve_custom_fields(&scalars, &[], &screen()).unwrap_err();
        let before = format!("{refused:#}");
        let client = client(server);
        let target = WriteTarget::Project("P");
        let (err, warned) = warnings::collect(saying_archived(
            &client,
            target,
            &scalars,
            &screen(),
            refused,
        ))
        .await;
        (before, format!("{err:#}"), warned)
    }

    #[tokio::test]
    async fn a_refusal_of_an_archived_name_says_it_is_archived() {
        for (id, field) in [
            ("fixVersions", "Fix versions"),
            ("versions", "Affects versions"),
        ] {
            let server = MockServer::start().await;
            mount(&server, "/rest/api/3/project/P/versions", ok(versions()), 1).await;

            let (before, after, warned) =
                explain(&server, &format!("{field}: [name 11, '0.9']")).await;

            assert!(
                after.starts_with(&format!(
                    "Field '{field}' ({id}): the version \"0.9\" (ID 10) is archived, which is \
                     why the screen does not offer it"
                )),
                "{after}"
            );
            assert!(after.contains("Give the field without it"), "{after}");
            assert!(after.contains("jira version unarchive 10"), "{after}");
            assert!(after.ends_with(&before), "{after}");
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_refusal_names_the_archived_version_given_by_name_not_an_id_beside_it() {
        let server = MockServer::start().await;
        let listed = ok(json!([
            {"id": "9", "name": "0.8", "released": true, "archived": true},
            {"id": "10", "name": "0.9", "released": true, "archived": true}
        ]));
        mount(&server, "/rest/api/3/project/P/versions", listed, 1).await;

        // The ID 9 is taken as written; only the name is refused.
        let (_, after, _) = explain(&server, "Fix versions: ['9', '0.9']").await;

        assert!(
            after.starts_with("Field 'Fix versions' (fixVersions): the version \"0.9\" (ID 10)"),
            "{after}"
        );
    }

    #[tokio::test]
    async fn a_refusal_that_archiving_does_not_explain_is_left_as_it_was() {
        for (yaml, reads) in [
            // No archived version of that name.
            ("Fix versions: [Gone]", 1),
            // One is, but not all that was refused.
            ("Fix versions: ['0.9', Gone]", 1),
            // Another field was refused, whatever Fix versions holds.
            ("Components: [Gone]", 0),
            ("Components: [Gone]\nFix versions: ['0.9']", 0),
            // A version picker takes archived versions where its screen lists them.
            ("Target: Gone", 0),
        ] {
            let server = MockServer::start().await;
            mount(
                &server,
                "/rest/api/3/project/P/versions",
                ok(versions()),
                reads,
            )
            .await;

            let (before, after, warned) = explain(&server, yaml).await;

            assert_eq!(after, before, "{yaml}");
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_refusal_stands_when_the_versions_cannot_be_read() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/project/P/versions",
            ResponseTemplate::new(403),
            1,
        )
        .await;

        let (before, after, warned) = explain(&server, "Fix versions: ['0.9']").await;

        assert_eq!(after, before);
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0]
                .starts_with("archived versions not looked up: the versions of P were not read"),
            "{warned:?}"
        );
    }

    // ── a bulk edit written by hand (rust-works/jiraiya#760)

    /// Mounts the reads of the project of `P-1` and of its versions.
    async fn mount_bulk_project(server: &MockServer, reads: u64) {
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/P-1"))
            .and(query_param("fields", "project"))
            .respond_with(ok(
                json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}}),
            ))
            .expect(reads)
            .mount(server)
            .await;
        mount(
            server,
            "/rest/api/3/project/P/versions",
            ok(versions()),
            reads,
        )
        .await;
    }

    async fn bulk_check(
        server: &MockServer,
        edits: serde_json::Value,
        actions: &[&str],
    ) -> (Result<()>, Vec<String>) {
        let client = client(server);
        let keys = strings(&["P-1", "P-2"]);
        let actions = strings(actions);
        warnings::collect(refuse_bulk_archived(&client, &keys, &edits, &actions)).await
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_that_sets_or_adds_an_archived_version_is_refused() {
        for (id, name) in [
            ("fixVersions", "Fix versions"),
            ("versions", "Affects versions"),
        ] {
            for (option, verb) in [("ADD", "add to"), ("REPLACE", "set")] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;

                let edits = bulk(&[version_edit(id, option, &["11", "10"])]);
                let (result, warned) = bulk_check(&server, edits, &[id]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!(
                        "Cannot {verb} field \"{name}\" ({id}) in a bulk edit: the version \
                         \"0.9\" (ID 10) is archived"
                    )),
                    "{err}"
                );
                assert!(err.contains("jira version unarchive 10"), "{err}");
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn every_entry_of_a_hand_written_bulk_edit_is_checked() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;

        // An ID written as a number, in the second entry.
        let edits = bulk(&[
            version_edit("fixVersions", "ADD", &["11"]),
            json!({"fieldId": "versions", "bulkEditMultiSelectFieldOption": "REPLACE",
                "versions": [{"versionId": 10}]}),
        ]);
        let (result, _) = bulk_check(&server, edits, &["fixVersions", "versions"]).await;

        let err = result.unwrap_err().to_string();
        assert!(err.contains("\"Affects versions\""), "{err}");
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_of_other_versions_goes_ahead() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;

        // One the project lacks is left to Jira.
        let edits = bulk(&[version_edit("fixVersions", "REPLACE", &["11", "99"])]);
        let (result, warned) = bulk_check(&server, edits, &["fixVersions"]).await;

        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_that_sets_and_adds_no_bound_version_reads_nothing() {
        let server = MockServer::start().await;
        for (edits, actions) in [
            // Jira completes a removal, and it is warned of elsewhere.
            (
                bulk(&[version_edit("fixVersions", "REMOVE", &["10"])]),
                "fixVersions",
            ),
            (
                bulk(&[version_edit("fixVersions", "REMOVE_ALL", &[])]),
                "fixVersions",
            ),
            (
                bulk(&[version_edit("fixVersions", "REPLACE", &[])]),
                "fixVersions",
            ),
            // A multi-version picker custom field, and a version picker.
            (
                bulk(&[version_edit("customfield_1", "ADD", &["10"])]),
                "customfield_1",
            ),
            (
                json!({"singleVersionPickerFields": [
                    {"fieldId": "customfield_1", "version": {"versionId": "10"}}
                ]}),
                "customfield_1",
            ),
            // An entry `selectedActions` does not name.
            (
                bulk(&[version_edit("fixVersions", "ADD", &["10"])]),
                "labels",
            ),
        ] {
            let (result, warned) = bulk_check(&server, edits, &[actions]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{warned:?}");
        }

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_goes_ahead_with_a_warning_when_nothing_can_be_read() {
        for (project, warning) in [
            (
                false,
                "archived versions not checked: the project of P-1 was not read",
            ),
            (
                true,
                "archived versions not checked: the versions of P were not read",
            ),
        ] {
            let server = MockServer::start().await;
            if project {
                mount(
                    &server,
                    "/rest/api/3/issue/P-1",
                    ok(json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}})),
                    1,
                )
                .await;
                mount(
                    &server,
                    "/rest/api/3/project/P/versions",
                    ResponseTemplate::new(403),
                    1,
                )
                .await;
            } else {
                mount(
                    &server,
                    "/rest/api/3/issue/P-1",
                    ResponseTemplate::new(404),
                    1,
                )
                .await;
            }

            let edits = bulk(&[version_edit("fixVersions", "ADD", &["10"])]);
            let (result, warned) = bulk_check(&server, edits, &["fixVersions"]).await;

            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(warned[0].starts_with(warning), "{warned:?}");
        }
    }
}
