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
//! it would not take away ([`check_bulk_held_versions`]). A version picker
//! custom field takes an archived version like any other.
//!
//! A screen that leaves out the archived version an issue holds cannot name it
//! either, so a value an edit screen refuses is looked up among those too
//! ([`resolve_naming_held`]). Naming any other archived version stays refused,
//! and the refusal says that it is archived ([`saying_archived`]).
//!
//! A bulk edit given by field name is refused an archived version in
//! [`crate::atlassian::jira_bulk_edit`]; one written as Jira's
//! `editedFieldsInput` is refused here one it sets or adds ([`check_bulk_ids`])
//! or removes when none of the issues holds it ([`check_bulk_held_versions`]),
//! along with the component and version IDs Jira would not take. Jira reads
//! those differently from the ones above (seen live): it refuses a version ID that is none of the
//! project's wherever Fix versions or Affects versions are given it, but drops
//! a component ID that no component has, if another one given is good, and
//! does the same in the list of versions it is given for a version picker
//! custom field.
//!
//! A removal from a custom field that picks a single version never removes
//! what it lists: Jira sets the field to that (seen live). Such a removal in a
//! raw bulk edit is refused too.
//!
//! But for that, which Jira would carry out, the check only ever adds a
//! refusal Jira would make. When the project, its list, the fields or an issue
//! cannot be read, the value is sent as written, with a warning.

use std::collections::{BTreeMap, BTreeSet};

use anyhow::{bail, Context, Result};
use serde::Deserialize;
use tokio::sync::OnceCell;

use crate::atlassian::auth::AuthMode;
use crate::atlassian::client::AtlassianClient;
use crate::atlassian::custom_fields::{resolve_custom_fields, resolve_custom_fields_over, Named};
use crate::atlassian::jira_bulk::{describe_keys, issue_count, BulkFieldOption};
use crate::atlassian::jira_bulk_edit::issue_project;
use crate::atlassian::jira_bulk_read::field_of;
use crate::atlassian::jira_team::offer_teams;
use crate::atlassian::jira_types::{EditMeta, JiraField, JiraProjectVersion};
use crate::atlassian::jira_write::matching_ids;
use crate::atlassian::request_url::path_segment;
use crate::atlassian::warnings;

/// The fields Jira neither adds an archived version to nor removes one from.
const ARCHIVE_BOUND: [&str; 2] = ["fixVersions", "versions"];

/// The type of the version picker custom field that takes one version.
const SINGLE_VERSION_PICKER: &str = "com.atlassian.jira.plugin.system.customfieldtypes:version";

/// The types of the version picker custom fields, which take one version or
/// several.
const VERSION_PICKERS: [&str; 2] = [
    SINGLE_VERSION_PICKER,
    "com.atlassian.jira.plugin.system.customfieldtypes:multiversion",
];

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
/// an archived version ([`saying_archived`]). A team given by name is looked up
/// ([`offer_teams`]).
///
/// It is for a write over the issue, so the caller must check any
/// `attachment:` image ([`resolve_custom_fields_over`]).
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
    let teams = offer_teams(client, scalars, screen).await?;
    let screen = &*teams;
    let refused = match resolve_custom_fields_over(scalars, &[], screen) {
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
        Some(wider) => match resolve_custom_fields_over(scalars, &[], wider) {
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

/// The entry of a bulk edit that gives a field its versions.
struct BulkVersions<'a> {
    /// A field of [`ARCHIVE_BOUND`] or a custom field.
    field: &'a str,
    /// `ADD`, `REMOVE`, `REPLACE` or `REMOVE_ALL`. `None` for the one version
    /// a `singleVersionPickerFields` entry gives a custom field.
    operation: Option<&'a str>,
    /// As written, but for a number, which is given as [`number_in`] reads it.
    ids: BTreeSet<String>,
}

/// `id` without the `+` and the leading zeros Jira reads it without, when it is
/// a whole number written in digits.
fn number_in(id: &str) -> Option<&str> {
    let digits = id.strip_prefix('+').unwrap_or(id);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let trimmed = digits.trim_start_matches('0');
    Some(if trimmed.is_empty() { "0" } else { trimmed })
}

/// Whether `value`, given for an ID, is a name instead: it has a letter, in any
/// script.
fn is_name(value: &str) -> bool {
    value.chars().any(char::is_alphabetic)
}

/// Whether `id`, a version ID given in a bulk edit, is looked for among the
/// project's: a number or a name. Any other spelling is left to Jira, which
/// takes some (a blank beside a good ID, `-1` for none).
fn is_checked(id: &str) -> bool {
    number_in(id).is_some() || is_name(id)
}

/// Whether `value`, given for a version ID, is a whole number as Jira reads
/// one: digits of any script, with or without a sign (seen live on Cloud).
fn is_whole_number(value: &str) -> bool {
    let digits = value.strip_prefix(['+', '-']).unwrap_or(value);
    !digits.is_empty() && digits.chars().all(char::is_numeric)
}

/// Whether `id` is a whole number below zero, such as `-1`.
fn is_negative(id: &str) -> bool {
    id.starts_with('-') && is_whole_number(id)
}

/// Whether `id` is no name, no number and not blank: `1.0`, or a number with a
/// space beside it. Jira reads no version in it (seen live on Cloud).
fn is_misspelt(id: &str) -> bool {
    !id.trim().is_empty() && !is_name(id) && !is_whole_number(id)
}

/// Whether `id` cannot name a version of a version picker of one version:
/// blank, negative or misspelt. Jira refuses such a value beside an unknown ID
/// there, as it refuses the unknown ID alone (seen live on Cloud).
fn is_no_version(id: &str) -> bool {
    id.trim().is_empty() || is_negative(id) || is_misspelt(id)
}

/// Whether `ids` give no version to a version picker of one version, and hold
/// more than blanks: each is one [`is_no_version`] picks, and one is negative
/// or misspelt.
fn gives_no_version(ids: &BTreeSet<String>) -> bool {
    ids.iter().all(|id| is_no_version(id)) && ids.iter().any(|id| !id.trim().is_empty())
}

/// The options Jira takes in a `bulkEditMultiSelectFieldOption`, in the order
/// that a number given for one counts them (seen live on Cloud).
const MULTI_SELECT_OPTIONS: [&str; 4] = ["ADD", "REMOVE", "REPLACE", "REMOVE_ALL"];

/// Refuses `entry`, of the list `list` of a bulk edit, unless its option is one
/// of [`MULTI_SELECT_OPTIONS`] by name and it has the list `values`. Jira also
/// takes a number for the option, which the checks here do not read.
fn check_multi_select_entry(list: &str, entry: &serde_json::Value, values: &str) -> Result<()> {
    let key = "bulkEditMultiSelectFieldOption";
    let names = MULTI_SELECT_OPTIONS.join("`, `");
    match entry.get(key) {
        Some(serde_json::Value::String(option))
            if MULTI_SELECT_OPTIONS.contains(&option.as_str()) => {}
        None | Some(serde_json::Value::Null) => bail!(
            "An entry of `{list}` has no `{key}`, and Jira refuses a bulk edit with such an \
             entry. Give one of `{names}`"
        ),
        Some(option) => {
            let read_as = option
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .and_then(|n| MULTI_SELECT_OPTIONS.get(n));
            if let Some(name) = read_as {
                bail!(
                    "An entry of `{list}` gives the number {option} as its `{key}`. Jira takes it \
                     for `{name}`, but jiraiya's checks do not read it: give the name"
                );
            }
            bail!(
                "An entry of `{list}` gives {option} as its `{key}`, and Jira takes only `{names}`"
            );
        }
    }
    if entry.get(values).is_none_or(serde_json::Value::is_null) {
        bail!(
            "An entry of `{list}` has no `{values}`, and Jira refuses a bulk edit with such an \
             entry. `REMOVE_ALL` takes an empty list"
        );
    }
    Ok(())
}

/// Refuses a version or component entry of `edits`, a bulk edit's
/// `editedFieldsInput`, that Jira refuses however good the rest is, whether or
/// not `selectedActions` names its field and whether or not a later entry
/// replaces it (seen live on Cloud).
///
/// # Errors
///
/// When an entry lacks its option, its list, its `version` or a `componentId`,
/// or gives an option that is not the name of one.
fn check_bulk_shapes(edits: &serde_json::Value) -> Result<()> {
    let entries = |list: &str| {
        edits
            .get(list)
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
    };
    let list = "multipleVersionPickerFields";
    for entry in entries(list) {
        check_multi_select_entry(list, entry, "versions")?;
    }
    let list = "singleVersionPickerFields";
    for entry in entries(list) {
        if entry.get("version").is_none_or(serde_json::Value::is_null) {
            bail!(
                "An entry of `{list}` has no `version`, and Jira refuses a bulk edit with such an \
                 entry"
            );
        }
    }
    let list = "multiselectComponents";
    if let Some(entry) = edits.get(list).filter(|entry| entry.is_object()) {
        check_multi_select_entry(list, entry, "components")?;
        let components = entry
            .get("components")
            .and_then(serde_json::Value::as_array);
        let without_id =
            components
                .into_iter()
                .flatten()
                .any(|component| match component.get("componentId") {
                    None | Some(serde_json::Value::Null) => true,
                    Some(serde_json::Value::String(id)) => id.trim().is_empty(),
                    Some(_) => false,
                });
        if without_id {
            bail!(
                "A component in `{list}` has no `componentId`, or a blank one, and Jira refuses a \
                 bulk edit that lists such a component"
            );
        }
    }
    Ok(())
}

/// Refuses an `ADD`, `REMOVE` or `REPLACE` that gives Fix versions, Affects
/// versions or Components no value, among `versions`, the entries of `edits`
/// that Jira applies, and its components. Jira refuses the edit; only
/// `REMOVE_ALL` takes an empty list (seen live on Cloud).
///
/// # Errors
///
/// When an entry gives no value.
fn check_bulk_has_values(
    edits: &serde_json::Value,
    actions: &[String],
    versions: &[BulkVersions<'_>],
) -> Result<()> {
    let empty = versions.iter().find(|entry| {
        ARCHIVE_BOUND.contains(&entry.field)
            && entry.operation != Some("REMOVE_ALL")
            && !entry
                .ids
                .iter()
                .any(|id| is_name(id) || is_whole_number(id))
    });
    if let Some(entry) = empty {
        bail!(
            "Cannot change field \"{}\" ({}) in a bulk edit: its entry gives no version ID, and \
             Jira refuses such an edit. To empty the field, give `REMOVE_ALL` with an empty \
             `versions` list in `multipleVersionPickerFields`",
            archive_bound_name(entry.field),
            entry.field
        );
    }
    let entry = edits.get("multiselectComponents");
    let text = |key: &str| entry?.get(key)?.as_str();
    let lists_none = entry
        .and_then(|entry| entry.get("components")?.as_array())
        .is_some_and(Vec::is_empty);
    if lists_none
        && text("fieldId") == Some("components")
        && text("bulkEditMultiSelectFieldOption") != Some("REMOVE_ALL")
        && actions.iter().any(|action| action == "components")
    {
        bail!(
            "Cannot change field \"Components\" (components) in a bulk edit: its entry lists no \
             component, and Jira refuses such an edit. To empty the field, give `REMOVE_ALL` with \
             an empty `components` list"
        );
    }
    Ok(())
}

/// The last entry of the list `list` of `edits` for the field `field`.
fn last_entry<'a>(
    edits: &'a serde_json::Value,
    list: &str,
    field: &str,
) -> Option<&'a serde_json::Value> {
    edits
        .get(list)?
        .as_array()?
        .iter()
        .rev()
        .find(|entry| entry.get("fieldId").and_then(serde_json::Value::as_str) == Some(field))
}

/// The IDs that `versions`, the version objects of an entry, give.
fn version_ids<'a>(versions: impl IntoIterator<Item = &'a serde_json::Value>) -> BTreeSet<String> {
    versions
        .into_iter()
        // An ID is text here, but edits written by hand may give a number.
        .filter_map(|version| match version.get("versionId")? {
            serde_json::Value::String(id) => Some(id.clone()),
            serde_json::Value::Number(id) => Some(id.to_string()),
            _ => None,
        })
        .map(|id| number_in(&id).map_or_else(|| id.clone(), str::to_string))
        .collect()
}

/// The entries of `edits`, a bulk edit's `editedFieldsInput`, that Jira applies
/// to the fields of [`ARCHIVE_BOUND`] and the custom fields that `actions` (its
/// `selectedActions`) names. For each field that is the last of its
/// `multipleVersionPickerFields` entries or, when it has none there, of its
/// `singleVersionPickerFields` entries, which add to a field of
/// [`ARCHIVE_BOUND`] (all seen live on Cloud). Either list may name a field
/// that takes no version.
fn bulk_versions<'a>(
    edits: &'a serde_json::Value,
    actions: &'a [String],
) -> impl Iterator<Item = BulkVersions<'a>> {
    actions
        .iter()
        .map(String::as_str)
        .filter(|field| ARCHIVE_BOUND.contains(field) || field.starts_with("customfield_"))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(move |field| {
            if let Some(entry) = last_entry(edits, "multipleVersionPickerFields", field) {
                let versions = entry.get("versions").and_then(serde_json::Value::as_array);
                return Some(BulkVersions {
                    field,
                    operation: Some(entry.get("bulkEditMultiSelectFieldOption")?.as_str()?),
                    ids: version_ids(versions.into_iter().flatten()),
                });
            }
            let entry = last_entry(edits, "singleVersionPickerFields", field)?;
            Some(BulkVersions {
                field,
                operation: ARCHIVE_BOUND.contains(&field).then_some("ADD"),
                ids: version_ids(entry.get("version")),
            })
        })
}

/// What `edits`, a bulk edit's `editedFieldsInput`, takes out of the fields of
/// [`ARCHIVE_BOUND`] that `actions` (its `selectedActions`) names. An addition
/// takes nothing out.
fn bulk_takes(edits: &serde_json::Value, actions: &[String]) -> Vec<(&'static str, Takes)> {
    bulk_versions(edits, actions)
        .filter_map(|entry| {
            let field = ARCHIVE_BOUND.into_iter().find(|id| *id == entry.field)?;
            let takes = match entry.operation? {
                "REPLACE" => Takes::AllBut(entry.ids),
                "REMOVE_ALL" => Takes::AllBut(BTreeSet::new()),
                "REMOVE" => Takes::These(entry.ids),
                _ => return None,
            };
            Some((field, takes))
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

/// The component IDs that `edits`, a bulk edit's `editedFieldsInput`, adds,
/// removes or sets, when `actions` (its `selectedActions`) names Components. A
/// number is given as [`number_in`] reads it and a name without the spaces
/// around it; `None` stands for any other value, among them spellings Jira takes
/// (seen live on Cloud). `REMOVE_ALL` gives none: Jira takes it with an ID that
/// no component has.
fn bulk_components(edits: &serde_json::Value, actions: &[String]) -> Vec<Option<String>> {
    let Some(entry) = edits.get("multiselectComponents") else {
        return Vec::new();
    };
    let text = |key: &str| entry.get(key).and_then(serde_json::Value::as_str);
    if text("fieldId") != Some("components")
        || !matches!(
            text("bulkEditMultiSelectFieldOption"),
            Some("ADD" | "REMOVE" | "REPLACE")
        )
        || !actions.iter().any(|action| action == "components")
    {
        return Vec::new();
    }
    entry
        .get("components")
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|component| match component.get("componentId")? {
            serde_json::Value::String(id) => {
                let id = id.trim();
                number_in(id)
                    .or_else(|| is_name(id).then_some(id))
                    .map(str::to_string)
            }
            serde_json::Value::Number(id) => id.as_u64().map(|id| id.to_string()),
            _ => None,
        })
        .collect()
}

/// Refuses a version ID that `given`, the entries of a bulk edit for fields of
/// [`ARCHIVE_BOUND`], name and that is none of `versions`, those of `project`:
/// Jira refuses the whole edit, whatever the operation and however many good
/// IDs stand beside it (seen live on Cloud). Only the values [`is_checked`]
/// picks are looked for. Then refuses an archived version that is set or
/// added.
fn check_bulk_versions(
    project: &str,
    given: &[&BulkVersions<'_>],
    versions: &[JiraProjectVersion],
) -> Result<()> {
    for entry in given {
        let unknown = entry
            .ids
            .iter()
            .find(|id| is_checked(id) && !versions.iter().any(|v| v.id == **id));
        if let Some(id) = unknown {
            bail!(
                "Cannot change field \"{}\" ({}) in a bulk edit: project {project} has no version \
                 with the ID {id:?}, and Jira refuses a bulk edit that gives one. `jira version \
                 list --project {project}` (MCP: `jira_version_list`) lists the project's \
                 versions and their IDs",
                archive_bound_name(entry.field),
                entry.field
            );
        }
        let verb = match entry.operation {
            Some("ADD") => "add to",
            Some("REPLACE") => "set",
            _ => continue,
        };
        let archived = versions
            .iter()
            .find(|v| v.archived && entry.ids.contains(&v.id));
        if let Some(version) = archived {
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

/// What a list of IDs gives that the project lacks, as Jira judges a list in
/// which it ignores an ID that nothing has: the components of a bulk edit, and
/// the versions of a version picker custom field (seen live on Cloud).
enum Unknown<'a> {
    /// A name given for an ID, which Jira refuses.
    Name(&'a str),
    /// Numbers that are none of the project's, and no other value: Jira
    /// refuses the edit. A picker entry that gives no ID is no value; Jira
    /// refuses such a number beside one too.
    Only(String),
    /// Such numbers beside another value. Jira ignores one that nothing has,
    /// and refuses one of another project, which the project's list cannot
    /// tell apart.
    Beside(String),
}

/// What `given`, values given for IDs, hold that `known` does not pick as the
/// project's. A number or a name is `Some`; `None` stands for any other value.
fn unknown_among<'a>(
    given: &[Option<&'a str>],
    known: impl Fn(&str) -> bool,
) -> Option<Unknown<'a>> {
    let unknown: Vec<&str> = given
        .iter()
        .flatten()
        .copied()
        .filter(|id| !known(id))
        .collect();
    if unknown.is_empty() {
        return None;
    }
    if let Some(name) = unknown.iter().copied().find(|id| is_name(id)) {
        return Some(Unknown::Name(name));
    }
    let ids = unknown
        .iter()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>()
        .join(", ");
    Some(if unknown.len() == given.len() {
        Unknown::Only(ids)
    } else {
        Unknown::Beside(ids)
    })
}

/// Checks `given`, the component IDs of a bulk edit as [`bulk_components`]
/// reads them, against `known`, those of `project`, as [`Unknown`] judges
/// them.
fn check_bulk_components(
    project: &str,
    given: &[Option<String>],
    known: &BTreeSet<String>,
) -> Result<()> {
    let given: Vec<Option<&str>> = given.iter().map(Option::as_deref).collect();
    let Some(unknown) = unknown_among(&given, |id| known.contains(id)) else {
        return Ok(());
    };
    let listing = format!(
        "`jira component list --project {project}` (MCP: `jira_component_list`) lists the \
         project's components and their IDs"
    );
    match unknown {
        Unknown::Name(name) => bail!(
            "Cannot change field \"Components\" (components) in a bulk edit: project {project} \
             has no component with the ID {name:?}, and Jira refuses a bulk edit that gives a name \
             for a component ID. {listing}"
        ),
        Unknown::Only(ids) => bail!(
            "Cannot change field \"Components\" (components) in a bulk edit: project {project} \
             has no component with the ID {ids}, and Jira refuses a bulk edit that gives none of \
             the project's. {listing}"
        ),
        Unknown::Beside(ids) => warnings::report(format!(
            "project {project} has no component with the ID {ids}: Jira ignores one that no \
             component has when it can use another value, and refuses the edit for one of another \
             project. {listing}"
        )),
    }
    Ok(())
}

/// The site's fields, read when first asked for and no more than once. A failed
/// read is kept too, as the error it gave.
type SiteFields = OnceCell<std::result::Result<Vec<JiraField>, String>>;

/// The fields of the site of `client`, as `read` holds them.
async fn site_fields<'a>(
    client: &AtlassianClient,
    read: &'a SiteFields,
) -> std::result::Result<&'a [JiraField], &'a str> {
    read.get_or_init(|| async { client.get_fields().await.map_err(|err| format!("{err:#}")) })
        .await
        .as_deref()
        .map_err(String::as_str)
}

/// The field `id` of `fields`, when its type is one of `kinds`.
fn field_of_type<'a>(fields: &'a [JiraField], id: &str, kinds: &[&str]) -> Option<&'a JiraField> {
    fields.iter().find(|field| {
        field.id == id
            && field
                .schema_custom
                .as_deref()
                .is_some_and(|kind| kinds.contains(&kind))
    })
}

/// Whether `entry` is a removal that Jira, were its field a version picker of
/// one version, would not carry out as one: a `REMOVE`, or a `REMOVE_ALL` that
/// lists an ID. A `REMOVE_ALL` whose list gives none, or only blank ones, is
/// the way to empty the field. Any other spelling counts, not only what
/// [`is_checked`] picks: Jira takes some of those, digits of other scripts
/// among them (seen live on Cloud).
fn is_picker_removal(entry: &BulkVersions<'_>) -> bool {
    !ARCHIVE_BOUND.contains(&entry.field)
        && match entry.operation {
            Some("REMOVE") => true,
            Some("REMOVE_ALL") => entry.ids.iter().any(|id| !id.trim().is_empty()),
            _ => false,
        }
}

/// Refuses a removal in `given`, the entries of a bulk edit, from a version
/// picker custom field of one version. Jira does not remove what such an entry
/// lists: it sets the field to it, so a version the issue did not hold is put
/// there. A `REMOVE` that lists nothing asks for an empty field (all seen live
/// on Cloud). The fields are read only for an entry [`is_picker_removal`]
/// picks.
///
/// # Errors
///
/// When an entry is such a removal.
async fn check_picker_removals(
    client: &AtlassianClient,
    given: &[BulkVersions<'_>],
    read: &SiteFields,
) -> Result<()> {
    let removals: Vec<_> = given
        .iter()
        .filter(|entry| is_picker_removal(entry))
        .collect();
    if removals.is_empty() {
        return Ok(());
    }
    let fields = match site_fields(client, read).await {
        Ok(fields) => fields,
        Err(err) => {
            let ids: Vec<&str> = removals.iter().map(|entry| entry.field).collect();
            warnings::report(format!(
                "removals from {} not checked: the fields were not read: {err}. Jira does not \
                 remove a version from a picker of one version: it sets the field to what a \
                 `REMOVE` or `REMOVE_ALL` lists",
                ids.join(", ")
            ));
            return Ok(());
        }
    };
    for entry in removals {
        let Some(field) = field_of_type(fields, entry.field, &[SINGLE_VERSION_PICKER]) else {
            continue;
        };
        let (verb, option) = match entry.operation {
            Some("REMOVE") => ("remove from", "REMOVE"),
            _ => ("clear", "REMOVE_ALL"),
        };
        bail!(
            "Cannot {verb} field \"{}\" ({}) with `{option}` in a bulk edit: it picks a single \
             version, and Jira does not remove what such an entry lists, but sets the field to it, \
             or tries to empty the field when it lists nothing. To ask for an empty field, give \
             `REMOVE_ALL` with an empty `versions` list (Jira refuses that where the field is \
             required); to set a version, give it in `singleVersionPickerFields`",
            field.name,
            field.id
        );
    }
    Ok(())
}

/// Checks `given`, the entries of a bulk edit for custom fields, against
/// `versions`, those of `project`. The fields are read only when an entry gives
/// a number or a name that is none of them, and only a version picker is
/// judged: Jira takes such an entry for some other fields (seen live on Cloud).
///
/// A `singleVersionPickerFields` entry is refused that ID or name. A
/// `multipleVersionPickerFields` entry is judged as [`Unknown`] says, which is
/// more lenient than Jira is with Fix versions (seen live for a picker of one
/// version; one of several has not been observed).
///
/// On a picker of one version, a value [`is_no_version`] picks does not count
/// beside an unknown ID, an entry that gives only misspelt ones is refused,
/// and one that gives only negative numbers is refused where the field is
/// required for the issues `keys` ([`check_required_picker`]).
///
/// # Errors
///
/// When Jira would refuse the edit for one of those entries.
async fn check_bulk_pickers(
    client: &AtlassianClient,
    keys: &[String],
    project: &str,
    given: &[&BulkVersions<'_>],
    versions: &[JiraProjectVersion],
    read: &SiteFields,
) -> Result<()> {
    let known = |id: &str| versions.iter().any(|v| v.id == id);
    let doubted: Vec<_> = given
        .iter()
        .filter(|entry| {
            entry.ids.iter().any(|id| is_checked(id) && !known(id)) || gives_no_version(&entry.ids)
        })
        .collect();
    if doubted.is_empty() {
        return Ok(());
    }
    let fields = match site_fields(client, read).await {
        Ok(fields) => fields,
        Err(err) => {
            let ids: Vec<&str> = doubted.iter().map(|entry| entry.field).collect();
            warnings::report(format!(
                "version IDs of {} not checked: the fields were not read: {err}",
                ids.join(", ")
            ));
            return Ok(());
        }
    };
    for entry in doubted {
        let Some(field) = field_of_type(fields, entry.field, &VERSION_PICKERS) else {
            continue;
        };
        let single = field.schema_custom.as_deref() == Some(SINGLE_VERSION_PICKER);
        let values: Vec<Option<&str>> = entry
            .ids
            .iter()
            .filter(|id| !(single && is_no_version(id)))
            .map(|id| is_checked(id).then_some(id.as_str()))
            .collect();
        if single && values.is_empty() {
            if let Some(id) = entry.ids.iter().find(|id| is_misspelt(id)) {
                bail!(
                    "Cannot change field \"{}\" ({}) in a bulk edit: {id:?} is not a version ID, \
                     and Jira refuses a bulk edit that gives that field only such a value",
                    field.name,
                    field.id
                );
            }
            if let Some(id) = entry.ids.iter().find(|id| is_negative(id)) {
                check_required_picker(client, keys, field, id).await?;
            }
        }
        let Some(unknown) = unknown_among(&values, known) else {
            continue;
        };
        let refused = format!(
            "Cannot change field \"{}\" ({}) in a bulk edit: project {project} has no version \
             with the ID",
            field.name, field.id
        );
        let listing = format!(
            "`jira version list --project {project}` (MCP: `jira_version_list`) lists the \
             project's versions and their IDs"
        );
        match (entry.operation, unknown) {
            (None, Unknown::Name(id)) => {
                bail!("{refused} {id:?}, and Jira refuses a bulk edit that gives one. {listing}")
            }
            (None, Unknown::Only(id) | Unknown::Beside(id)) => {
                bail!("{refused} {id}, and Jira refuses a bulk edit that gives one. {listing}")
            }
            (Some(_), Unknown::Name(name)) => bail!(
                "{refused} {name:?}, and Jira refuses a bulk edit that gives a name for a version \
                 ID. {listing}"
            ),
            (Some(_), Unknown::Only(ids)) => bail!(
                "{refused} {ids}, and Jira refuses a bulk edit that gives that field none of the \
                 project's. {listing}"
            ),
            (Some(_), Unknown::Beside(ids)) => warnings::report(format!(
                "project {project} has no version with the ID {ids}, given for \"{}\" ({}): Jira \
                 ignores one that no version has when it can use another value, and refuses the \
                 edit for one of another project. {listing}",
                field.name, field.id
            )),
        }
    }
    Ok(())
}

/// Refuses `id`, a negative number given to `field`, a version picker of one
/// version, when the field is required for the issues `keys`: Jira refuses it
/// there (seen live on Cloud). Where the field is optional it has not been
/// observed, and is sent.
///
/// # Errors
///
/// When the field is required.
async fn check_required_picker(
    client: &AtlassianClient,
    keys: &[String],
    field: &JiraField,
    id: &str,
) -> Result<()> {
    match client.bulk_editable_fields(keys, Some(&field.name)).await {
        Ok(listed) => {
            if listed.iter().any(|one| one.id == field.id && one.required) {
                bail!(
                    "Cannot change field \"{}\" ({}) in a bulk edit: it is required, and Jira \
                     refuses {id:?} as its version ID",
                    field.name,
                    field.id
                );
            }
        }
        Err(err) => warnings::report(format!(
            "version ID {id:?} of {} not checked: the bulk editable fields were not read: {err:#}",
            field.id
        )),
    }
    Ok(())
}

/// An archived version that a bulk edit written by hand lists for removal from
/// a field of [`ARCHIVE_BOUND`], which Jira takes only when one of the issues
/// holds it there.
#[derive(Debug)]
pub(crate) struct ArchivedRemoval {
    field: &'static str,
    /// Whether the entry that lists it is a `REMOVE_ALL`, not a `REMOVE`.
    clears: bool,
    id: String,
    name: String,
}

/// The archived ones of `versions` that `given`, the entries of a bulk edit,
/// list under `REMOVE` or `REMOVE_ALL` for a field of [`ARCHIVE_BOUND`].
fn archived_removals(
    given: &[&BulkVersions<'_>],
    versions: &[JiraProjectVersion],
) -> Vec<ArchivedRemoval> {
    let mut removals = Vec::new();
    for entry in given {
        let Some(field) = ARCHIVE_BOUND.into_iter().find(|id| *id == entry.field) else {
            continue;
        };
        let clears = match entry.operation {
            Some("REMOVE") => false,
            Some("REMOVE_ALL") => true,
            _ => continue,
        };
        removals.extend(
            versions
                .iter()
                .filter(|v| v.archived && entry.ids.contains(&v.id))
                .map(|version| ArchivedRemoval {
                    field,
                    clears,
                    id: version.id.clone(),
                    name: version.name.clone(),
                }),
        );
    }
    removals
}

/// Why Jira refuses a bulk edit that lists `removal`, an archived version none
/// of the issues holds (seen live on Cloud).
fn refused_removal(removal: &ArchivedRemoval) -> String {
    let (verb, without) = if removal.clears {
        ("clear", "`REMOVE_ALL` needs none")
    } else {
        (
            "remove from",
            "dropping the entry if it lists no other, since Jira refuses an empty `REMOVE`",
        )
    };
    format!(
        "Cannot {verb} field \"{}\" ({}) in a bulk edit: the version {:?} (ID {id}) is archived \
         and none of the issues holds it there, and Jira refuses a bulk edit that lists such a \
         version for removal. Leave it out of the list ({without}), or restore it with `jira \
         version unarchive {id}` (MCP: `jira_version_unarchive`)",
        archive_bound_name(removal.field),
        removal.field,
        removal.name,
        id = removal.id
    )
}

/// Refuses `edits` and `actions`, a bulk edit's `editedFieldsInput` and
/// `selectedActions` as written by hand, when Jira would refuse the whole edit
/// for the shape of a version or component entry ([`check_bulk_shapes`]), for
/// an entry that gives no value ([`check_bulk_has_values`]), or for what they
/// give in Fix versions, Affects versions, Components or a
/// version picker custom field: a version ID that is none of the project's
/// ([`check_bulk_versions`], [`check_bulk_pickers`]), an archived version set
/// or added to Fix versions or Affects versions, a component name, or component
/// IDs of which none is the project's ([`check_bulk_components`]). Refuses too
/// a removal from a picker of one version, which Jira would carry out as
/// something else ([`check_picker_removals`]).
///
/// Returns the archived versions that `edits` removes from Fix versions or
/// Affects versions, which [`check_bulk_held_versions`] judges by what the
/// issues hold.
///
/// A `REMOVE`, or a `REMOVE_ALL` that lists an ID, of a custom field reads the
/// fields. Otherwise only an edit that gives such an ID, or gives a custom
/// field a negative or misspelt one, reads anything: the project of the first
/// of `keys`, the issues edited (Jira bulk edits these fields only on issues of
/// one project), and its versions or components; then the fields, for such a
/// value given to a custom field; then the fields `keys` can be bulk edited in,
/// for a negative number given to a picker of one version. The fields are read
/// once. What cannot be read is warned of, and the edit goes on.
///
/// # Errors
///
/// When Jira would refuse the edit for one of those IDs, or an entry removes
/// from a picker of one version.
pub(crate) async fn check_bulk_ids(
    client: &AtlassianClient,
    keys: &[String],
    edits: &serde_json::Value,
    actions: &[String],
) -> Result<Vec<ArchivedRemoval>> {
    check_bulk_shapes(edits)?;
    let mut removals = Vec::new();
    let mut versions: Vec<BulkVersions<'_>> = bulk_versions(edits, actions).collect();
    check_bulk_has_values(edits, actions, &versions)?;
    let fields = SiteFields::new();
    check_picker_removals(client, &versions, &fields).await?;
    versions.retain(|entry| {
        entry.ids.iter().any(|id| is_checked(id))
            || (!ARCHIVE_BOUND.contains(&entry.field) && gives_no_version(&entry.ids))
    });
    let components = bulk_components(edits, actions);
    let asked = !versions.is_empty() || components.iter().any(Option::is_some);
    let Some(first) = keys.first().filter(|_| asked) else {
        return Ok(removals);
    };
    let project = match issue_project(client, first).await {
        Ok(project) => project,
        Err(err) => {
            warnings::report(format!(
                "IDs not checked: the project of {first} was not read: {err:#}"
            ));
            return Ok(removals);
        }
    };
    if !versions.is_empty() {
        match versions_in(client, &project).await {
            Ok(listed) => {
                let (bound, custom): (Vec<_>, Vec<_>) = versions
                    .iter()
                    .partition(|entry| ARCHIVE_BOUND.contains(&entry.field));
                check_bulk_versions(&project, &bound, &listed)?;
                check_bulk_pickers(client, keys, &project, &custom, &listed, &fields).await?;
                removals = archived_removals(&bound, &listed);
            }
            Err(err) => warnings::report(format!("version IDs not checked: {err:#}")),
        }
    }
    if components.iter().any(Option::is_some) {
        match client.get_project_components(&project).await {
            Ok(listed) => {
                let known = listed.into_iter().map(|c| c.id).collect();
                check_bulk_components(&project, &components, &known)?;
            }
            Err(err) => warnings::report(format!(
                "component IDs not checked: the components of {project} were not read: {err:#}"
            )),
        }
    }
    Ok(removals)
}

/// An archived version, by the field it is held in and its ID, with its name
/// and the keys of the issues that keep it.
type Kept = BTreeMap<(&'static str, String), (String, Vec<String>)>;

/// The archived versions the issues `keys` hold that `takes` would take out,
/// were they not archived, and the keys that name no issue Jira returns.
async fn kept_versions(
    client: &AtlassianClient,
    keys: &[String],
    takes: &[(&'static str, Takes)],
) -> Result<(Kept, Vec<String>)> {
    let fields: BTreeSet<&'static str> = takes.iter().map(|(field, _)| *field).collect();
    let asked: Vec<String> = fields.iter().map(ToString::to_string).collect();
    let read = client.read_current_issues(keys, &asked).await?;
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
    Ok((kept, read.missing))
}

/// Checks what a bulk edit of `edits` and `actions` (its `editedFieldsInput`
/// and `selectedActions`) that sets, clears or removes Fix versions or Affects
/// versions does to the archived versions the issues `keys` hold there.
///
/// Refuses one of `removals`, as [`check_bulk_ids`] returns them, that none of
/// the issues holds in its field: Jira refuses the whole edit. Warns of each
/// archived version the issues would keep: Jira does not remove it, and a
/// company-managed project reports the task as complete (both seen live on
/// Cloud). The issues are read once, and only for such an edit; one that cannot
/// be read is warned of as not checked, and then nothing is refused.
///
/// # Errors
///
/// When Jira would refuse the edit for a removal.
pub(crate) async fn check_bulk_held_versions(
    client: &AtlassianClient,
    keys: &[String],
    edits: &serde_json::Value,
    actions: &[String],
    removals: &[ArchivedRemoval],
) -> Result<()> {
    let takes = bulk_takes(edits, actions);
    if takes.is_empty() {
        return Ok(());
    }
    let (kept, missing) = match kept_versions(client, keys, &takes).await {
        Ok(read) => read,
        Err(err) => {
            warnings::report(format!(
                "archived versions not checked: the issues were not read: {err:#}"
            ));
            return Ok(());
        }
    };
    if !missing.is_empty() {
        warnings::report(format!(
            "archived versions not checked: {} could not be read",
            describe_keys(&missing)
        ));
    } else if let Some(removal) = removals
        .iter()
        .find(|r| !kept.contains_key(&(r.field, r.id.clone())))
    {
        bail!(refused_removal(removal));
    }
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
    Ok(())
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
            cascading_options: Vec::new(),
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
        let (result, warned) = warnings::collect(check_bulk_held_versions(
            &client,
            &keys,
            &edits,
            &actions,
            &[],
        ))
        .await;
        result.unwrap();
        warned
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
    async fn a_field_named_twice_is_warned_of_for_its_last_entry_alone() {
        // rust-works/jiraiya#775: Jira applies only that one.
        for (ids, warnings) in [(["11", "10"], 1), (["10", "11"], 0)] {
            let server = MockServer::start().await;
            mount_bulk_holders(&server, &["fixVersions"]).await;

            let edits = bulk(&ids.map(|id| version_edit("fixVersions", "REMOVE", &[id])));
            let warned = bulk_warnings(&server, edits, &["fixVersions"]).await;

            assert_eq!(warned.len(), warnings, "{warned:?}");
            for warning in warned {
                assert!(warning.contains("on 2 issues (P-1, P-2)"), "{warning}");
            }
        }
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
        warnings::collect(async {
            check_bulk_ids(&client, &keys, &edits, &actions).await?;
            Ok(())
        })
        .await
    }

    /// [`bulk_check`], then the check of what the issues hold, as the callers
    /// run them.
    async fn bulk_checks(
        server: &MockServer,
        edits: serde_json::Value,
        actions: &[&str],
    ) -> (Result<()>, Vec<String>) {
        let client = client(server);
        let keys = strings(&["P-1", "P-2"]);
        let actions = strings(actions);
        warnings::collect(async {
            let removals = check_bulk_ids(&client, &keys, &edits, &actions).await?;
            check_bulk_held_versions(&client, &keys, &edits, &actions, &removals).await
        })
        .await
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
    async fn each_field_of_a_hand_written_bulk_edit_is_checked() {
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
        for edit in [
            version_edit("fixVersions", "REPLACE", &["11"]),
            version_edit("fixVersions", "REMOVE", &["11"]),
            version_edit("fixVersions", "REMOVE_ALL", &["11"]),
            // Spellings of 11 that Jira takes for it.
            version_edit("fixVersions", "ADD", &["011", "+11"]),
            json!({"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "ADD",
                "versions": [{"versionId": 11}, {"versionId": null}, {}]}),
            // Spellings of no number and no name, which are left to Jira.
            version_edit(
                "fixVersions",
                "REPLACE",
                &["11", "", " ", "-1", " 99", "99.0", "\u{ff11}\u{ff11}"],
            ),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;

            let edits = bulk(std::slice::from_ref(&edit));
            let (result, warned) = bulk_check(&server, edits, &["fixVersions"]).await;

            result.unwrap_or_else(|err| panic!("{edit}: {err}"));
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    // ── IDs Jira would refuse (rust-works/jiraiya#775)

    #[tokio::test]
    async fn a_hand_written_bulk_edit_that_gives_an_unknown_version_is_refused() {
        for (id, name) in [
            ("fixVersions", "Fix versions"),
            ("versions", "Affects versions"),
        ] {
            for option in ["ADD", "REMOVE", "REPLACE", "REMOVE_ALL"] {
                // Alone, and beside a good one.
                for ids in [&["99"][..], &["11", "99"]] {
                    let server = MockServer::start().await;
                    mount_bulk_project(&server, 1).await;

                    let edits = bulk(&[version_edit(id, option, ids)]);
                    let (result, warned) = bulk_check(&server, edits, &[id]).await;

                    let err = result.unwrap_err().to_string();
                    assert!(
                        err.starts_with(&format!(
                            "Cannot change field \"{name}\" ({id}) in a bulk edit: project P has \
                             no version with the ID \"99\""
                        )),
                        "{err}"
                    );
                    assert!(err.contains("jira version list --project P"), "{err}");
                    assert!(warned.is_empty(), "{warned:?}");
                }
            }
        }
    }

    #[tokio::test]
    async fn a_version_name_or_another_number_written_for_an_id_is_refused() {
        for (written, shown) in [
            (json!("1.0 final"), "1.0 final"),
            (json!("v1"), "v1"),
            // A name in another script.
            (json!("\u{432}1"), "\u{432}1"),
            (json!("099"), "99"),
            (json!("+99"), "99"),
            (json!(0), "0"),
            (json!("99999999999999999999999"), "99999999999999999999999"),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;

            let edits = bulk(&[json!({"fieldId": "fixVersions",
                "bulkEditMultiSelectFieldOption": "ADD", "versions": [{"versionId": written}]})]);
            let (result, _) = bulk_check(&server, edits, &["fixVersions"]).await;

            let err = result.unwrap_err().to_string();
            assert!(err.contains(&format!("with the ID {shown:?}")), "{err}");
        }
    }

    #[tokio::test]
    async fn an_archived_version_spelled_otherwise_is_refused() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;

        let edits = bulk(&[version_edit("fixVersions", "ADD", &["+010"])]);
        let (result, _) = bulk_check(&server, edits, &["fixVersions"]).await;

        let err = result.unwrap_err().to_string();
        assert!(err.contains("(ID 10) is archived"), "{err}");
    }

    #[tokio::test]
    async fn only_the_last_entry_of_a_version_field_is_checked() {
        // Jira applies no other.
        for first in [
            version_edit("fixVersions", "ADD", &["99"]),
            version_edit("fixVersions", "REPLACE", &["10"]),
        ] {
            let last = version_edit("fixVersions", "ADD", &["11"]);

            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            let edits = bulk(&[first.clone(), last.clone()]);
            let (result, _) = bulk_check(&server, edits, &["fixVersions"]).await;
            result.unwrap();

            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            let (result, _) = bulk_check(&server, bulk(&[last, first]), &["fixVersions"]).await;
            result.unwrap_err();
        }
    }

    /// A bulk edit of Components, by `option`, with the IDs `ids`.
    fn component_edit(option: &str, ids: serde_json::Value) -> serde_json::Value {
        let components: Vec<_> = ids
            .as_array()
            .unwrap()
            .iter()
            .map(|id| json!({"componentId": id}))
            .collect();
        json!({"multiselectComponents": {"fieldId": "components",
            "bulkEditMultiSelectFieldOption": option, "components": components}})
    }

    /// Mounts the reads of the project of `P-1` and of its component `20`.
    async fn mount_bulk_components(server: &MockServer) {
        mount(
            server,
            "/rest/api/3/issue/P-1",
            ok(json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}})),
            1,
        )
        .await;
        mount(
            server,
            "/rest/api/3/project/P/components",
            ok(json!([{"id": "20", "name": "API"}])),
            1,
        )
        .await;
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_that_gives_only_unknown_components_is_refused() {
        for option in ["ADD", "REMOVE", "REPLACE"] {
            let server = MockServer::start().await;
            mount_bulk_components(&server).await;

            let edits = component_edit(option, json!([99, "098", 99]));
            let (result, warned) = bulk_check(&server, edits, &["components"]).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with(
                    "Cannot change field \"Components\" (components) in a bulk edit: project P \
                     has no component with the ID 98, 99,"
                ),
                "{err}"
            );
            assert!(err.contains("jira component list --project P"), "{err}");
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn an_unknown_component_beside_another_value_is_only_warned_of() {
        // Jira takes the edit when no component has the unknown ID, and it
        // reads the other values here in ways of its own.
        for other in [json!(20), json!(20.5), json!(-1)] {
            let server = MockServer::start().await;
            mount_bulk_components(&server).await;

            let edits = component_edit("REPLACE", json!([99, other]));
            let (result, warned) = bulk_check(&server, edits, &["components"]).await;

            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with("project P has no component with the ID 99: Jira ignores"),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_component_name_written_for_an_id_is_refused() {
        // Jira refuses it however many good IDs stand beside it.
        for (ids, name) in [
            (json!(["API"]), "API"),
            (
                json!([20, " \u{430}\u{43f}\u{438} "]),
                "\u{430}\u{43f}\u{438}",
            ),
        ] {
            let server = MockServer::start().await;
            mount_bulk_components(&server).await;

            let edits = component_edit("ADD", ids);
            let (result, warned) = bulk_check(&server, edits, &["components"]).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.contains(&format!(
                    "project P has no component with the ID {name:?}, and Jira refuses a bulk \
                     edit that gives a name"
                )),
                "{err}"
            );
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_of_the_projects_components_goes_ahead() {
        let server = MockServer::start().await;
        mount_bulk_components(&server).await;

        let edits = component_edit("ADD", json!([20, "020", " +20 "]));
        let (result, warned) = bulk_check(&server, edits, &["components"]).await;

        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_that_gives_no_id_to_check_reads_nothing() {
        let server = MockServer::start().await;
        for (edits, actions) in [
            (
                bulk(&[version_edit("fixVersions", "REMOVE_ALL", &[])]),
                "fixVersions",
            ),
            // A custom field given only a blank.
            (
                bulk(&[version_edit("customfield_1", "ADD", &[""])]),
                "customfield_1",
            ),
            // Neither a custom field nor one of Fix and Affects versions,
            // whose entry Jira takes for what it is.
            (single_edit("labels", json!("99")), "labels"),
            (bulk(&[version_edit("labels", "ADD", &["99"])]), "labels"),
            // A custom field `selectedActions` does not name.
            (single_edit("customfield_1", json!("99")), "labels"),
            // An entry `selectedActions` does not name.
            (
                bulk(&[version_edit("fixVersions", "ADD", &["99"])]),
                "labels",
            ),
            (component_edit("ADD", json!([99])), "labels"),
            // Jira takes any component ID that none has here.
            (component_edit("REMOVE_ALL", json!([99])), "components"),
            (component_edit("ADD", json!([-1, "1.5"])), "components"),
            (
                bulk(&[version_edit("fixVersions", "ADD", &["", " ", "-1", "1.0"])]),
                "fixVersions",
            ),
            (
                json!({"multiselectComponents": {"fieldId": "customfield_1",
                    "bulkEditMultiSelectFieldOption": "ADD",
                    "components": [{"componentId": 99}]}}),
                "components",
            ),
        ] {
            let (result, warned) = bulk_check(&server, edits, &[actions]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{warned:?}");
        }

        assert!(server.received_requests().await.unwrap().is_empty());
    }

    /// A bulk edit that adds an archived version and an unknown component.
    fn bad_version_and_component() -> serde_json::Value {
        let mut edits = component_edit("ADD", json!([99]));
        edits["multipleVersionPickerFields"] = json!([version_edit("fixVersions", "ADD", &["10"])]);
        edits
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_goes_ahead_with_a_warning_when_the_project_cannot_be_read() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/issue/P-1",
            ResponseTemplate::new(404),
            1,
        )
        .await;

        let actions = ["fixVersions", "components"];
        let (result, warned) = bulk_check(&server, bad_version_and_component(), &actions).await;

        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("IDs not checked: the project of P-1 was not read"),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn a_list_that_cannot_be_read_does_not_stop_the_other_check() {
        for (read, unread, refusal, warning) in [
            (
                ("components", json!([{"id": "20", "name": "API"}])),
                "versions",
                "Cannot change field \"Components\"",
                "version IDs not checked: the versions of P were not read",
            ),
            (
                ("versions", versions()),
                "components",
                "Cannot add to field \"Fix versions\"",
                "",
            ),
        ] {
            let server = MockServer::start().await;
            mount(
                &server,
                "/rest/api/3/issue/P-1",
                ok(json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}})),
                1,
            )
            .await;
            let route = |list: &str| format!("/rest/api/3/project/P/{list}");
            // The versions are checked first, and a refusal ends the check.
            let reached = u64::from(unread == "versions");
            mount(&server, &route(read.0), ok(read.1), 1).await;
            mount(&server, &route(unread), ResponseTemplate::new(403), reached).await;

            let actions = ["fixVersions", "components"];
            let (result, warned) = bulk_check(&server, bad_version_and_component(), &actions).await;

            let err = result.unwrap_err().to_string();
            assert!(err.starts_with(refusal), "{err}");
            assert_eq!(warned.len(), usize::from(!warning.is_empty()), "{warned:?}");
            assert!(warned.iter().all(|w| w.starts_with(warning)), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_hand_written_bulk_edit_goes_ahead_with_a_warning_when_neither_list_can_be_read() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/issue/P-1",
            ok(json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}})),
            1,
        )
        .await;
        for list in ["versions", "components"] {
            let route = format!("/rest/api/3/project/P/{list}");
            mount(&server, &route, ResponseTemplate::new(403), 1).await;
        }

        let actions = ["fixVersions", "components"];
        let (result, warned) = bulk_check(&server, bad_version_and_component(), &actions).await;

        result.unwrap();
        assert_eq!(warned.len(), 2, "{warned:?}");
        assert!(
            warned[1].starts_with("component IDs not checked: the components of P were not read"),
            "{warned:?}"
        );
    }

    // ── version picker custom fields (rust-works/jiraiya#783)

    /// A bulk edit that gives the field `field` the one version `id`.
    fn single_edit(field: &str, id: serde_json::Value) -> serde_json::Value {
        json!({"singleVersionPickerFields": [{"fieldId": field, "version": {"versionId": id}}]})
    }

    /// Mounts the field list: `customfield_1` picks one version,
    /// `customfield_2` several, and `customfield_3` is a text field.
    async fn mount_fields(server: &MockServer, reads: u64) {
        let custom = |n: u32, name: &str, kind: &str| {
            json!({"id": format!("customfield_{n}"), "name": name, "custom": true, "schema": {
                "type": "any",
                "custom": format!("com.atlassian.jira.plugin.system.customfieldtypes:{kind}"),
            }})
        };
        let listed = ok(json!([
            custom(1, "Target", "version"),
            custom(2, "Found in", "multiversion"),
            custom(3, "Note", "textfield"),
            {"id": "labels", "name": "Labels", "custom": false}
        ]));
        mount(server, "/rest/api/3/field", listed, reads).await;
    }

    const PICKERS: [(&str, &str); 2] = [("customfield_1", "Target"), ("customfield_2", "Found in")];

    #[tokio::test]
    async fn a_single_version_entry_for_a_picker_is_refused_an_unknown_id_or_a_name() {
        for (field, name) in PICKERS {
            for (written, shown) in [
                (json!("99"), "99"),
                (json!("+099"), "99"),
                (json!(99), "99"),
                (json!("1.0 final"), "\"1.0 final\""),
            ] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let edits = single_edit(field, written);
                let (result, warned) = bulk_check(&server, edits, &[field]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!(
                        "Cannot change field \"{name}\" ({field}) in a bulk edit: project P has no \
                         version with the ID {shown}, and Jira refuses a bulk edit that gives one"
                    )),
                    "{err}"
                );
                assert!(err.contains("jira version list --project P"), "{err}");
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_picker_given_the_projects_versions_goes_ahead_without_reading_the_fields() {
        for edits in [
            single_edit("customfield_1", json!("11")),
            // A version picker takes an archived version.
            single_edit("customfield_1", json!("+010")),
            bulk(&[version_edit("customfield_1", "ADD", &["10", "011"])]),
            bulk(&[version_edit("customfield_1", "REPLACE", &["10", "-1"])]),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            mount_fields(&server, 0).await;

            let (result, warned) = bulk_check(&server, edits, &["customfield_1"]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_picker_given_only_unknown_versions_in_a_list_is_refused() {
        for (field, name) in PICKERS {
            // A removal from the picker of one version is refused as such.
            let options: &[&str] = if field == "customfield_1" {
                &["ADD", "REPLACE"]
            } else {
                &["ADD", "REMOVE", "REPLACE", "REMOVE_ALL"]
            };
            for option in options {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let edits = bulk(&[version_edit(field, option, &["99", "098"])]);
                let (result, warned) = bulk_check(&server, edits, &[field]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!(
                        "Cannot change field \"{name}\" ({field}) in a bulk edit: project P has no \
                         version with the ID 98, 99, and Jira refuses a bulk edit that gives that \
                         field none of the project's"
                    )),
                    "{err}"
                );
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_unknown_version_beside_another_value_in_a_pickers_list_is_only_warned_of() {
        for (field, name, other) in [
            ("customfield_1", "Target", "11"),
            ("customfield_1", "Target", "+011"),
            // Digits of another script, which Jira reads as an ID.
            ("customfield_1", "Target", "\u{661}\u{661}"),
            ("customfield_2", "Found in", "11"),
            // Not observed for a picker of several versions.
            ("customfield_2", "Found in", "-1"),
            ("customfield_2", "Found in", ""),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            mount_fields(&server, 1).await;

            let edits = bulk(&[version_edit(field, "REPLACE", &["99", other])]);
            let (result, warned) = bulk_check(&server, edits, &[field]).await;

            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with(&format!(
                    "project P has no version with the ID 99, given for \"{name}\" ({field}): \
                         Jira ignores"
                )),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_picker_of_one_version_is_refused_an_unknown_id_beside_no_version() {
        for other in [
            json!({"versionId": "-1"}),
            json!({"versionId": ""}),
            json!({"versionId": "  "}),
            json!({"versionId": " 11"}),
            json!({"versionId": "1.0"}),
            json!({}),
        ] {
            for option in ["ADD", "REPLACE"] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let versions = json!([{"versionId": "99"}, other]);
                let edits = listed_edit("customfield_1", option, versions);
                let (result, warned) = bulk_check(&server, edits, &["customfield_1"]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(
                        "Cannot change field \"Target\" (customfield_1) in a bulk edit: project P \
                         has no version with the ID 99, and Jira refuses a bulk edit that gives \
                         that field none of the project's"
                    ),
                    "{other} {option}: {err}"
                );
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_picker_of_one_version_is_refused_a_misspelt_id() {
        for written in [
            json!("1.0"),
            json!(1.0),
            json!(" 11"),
            json!("11 "),
            json!("\t11"),
            json!(" -1"),
            json!("--1"),
            json!("+"),
        ] {
            for edits in [
                single_edit("customfield_1", written.clone()),
                listed_edit("customfield_1", "ADD", json!([{"versionId": written}])),
            ] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let (result, warned) = bulk_check(&server, edits.clone(), &["customfield_1"]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(
                        "Cannot change field \"Target\" (customfield_1) in a bulk edit: "
                    ),
                    "{edits}: {err}"
                );
                assert!(err.contains("is not a version ID"), "{edits}: {err}");
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_misspelt_id_beside_a_version_or_in_another_field_goes_ahead() {
        for (field, versions, project, fields) in [
            ("customfield_1", vec![" 11", "11"], 1, 0),
            ("customfield_1", vec!["-1", "11"], 1, 0),
            // Jira refuses a blank only where the field is required.
            ("customfield_1", vec![""], 0, 0),
            ("customfield_2", vec!["1.0"], 1, 1),
            ("customfield_3", vec!["-1"], 1, 1),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, project).await;
            mount_fields(&server, fields).await;

            let edits = bulk(&[version_edit(field, "ADD", &versions)]);
            let (result, warned) = bulk_check(&server, edits.clone(), &[field]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{edits}: {warned:?}");
        }
    }

    /// Mounts the fields `P-1` can be bulk edited in that the search for
    /// `Target` finds: `customfield_1`, required or not, and another that is.
    async fn mount_editable(server: &MockServer, required: bool) {
        let listed = ok(json!({"fields": [
            {"id": "customfield_9", "name": "Target team", "type": "select", "isRequired": true},
            {"id": "customfield_1", "name": "Target", "type": "version", "isRequired": required}
        ]}));
        mount(server, "/rest/api/3/bulk/issues/fields", listed, 1).await;
    }

    #[tokio::test]
    async fn a_required_picker_of_one_version_is_refused_a_negative_id() {
        for (written, required) in [("-1", true), ("-01", true), ("-2", true), ("-1", false)] {
            for edits in [
                single_edit("customfield_1", json!(written)),
                listed_edit("customfield_1", "REPLACE", json!([{"versionId": written}])),
            ] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;
                mount_editable(&server, required).await;

                let (result, warned) = bulk_check(&server, edits.clone(), &["customfield_1"]).await;

                assert!(warned.is_empty(), "{warned:?}");
                if required {
                    let err = result.unwrap_err().to_string();
                    assert!(
                        err.starts_with(&format!(
                            "Cannot change field \"Target\" (customfield_1) in a bulk edit: it is \
                             required, and Jira refuses \"{written}\""
                        )),
                        "{edits}: {err}"
                    );
                } else {
                    result.unwrap();
                }
            }
        }
    }

    #[tokio::test]
    async fn a_negative_id_goes_ahead_with_a_warning_when_requiredness_cannot_be_read() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;
        mount_fields(&server, 1).await;
        let refused = ResponseTemplate::new(403);
        mount(&server, "/rest/api/3/bulk/issues/fields", refused, 1).await;

        let edits = single_edit("customfield_1", json!("-1"));
        let (result, warned) = bulk_check(&server, edits, &["customfield_1"]).await;

        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with(
                "version ID \"-1\" of customfield_1 not checked: the bulk editable fields were \
                 not read"
            ),
            "{warned:?}"
        );
    }

    // ── shapes and empty lists Jira refuses (rust-works/jiraiya#789)

    /// The refusal of `edits` by a check that reads nothing from `client`.
    ///
    /// A table of such cases shares one server. Nothing in it waits on the
    /// runtime, and a server dropped in a loop like that can hang the test.
    async fn refused_unread(
        client: &AtlassianClient,
        edits: &serde_json::Value,
        actions: &[&str],
    ) -> String {
        let keys = strings(&["P-1"]);
        check_bulk_ids(client, &keys, edits, &strings(actions))
            .await
            .unwrap_err()
            .to_string()
    }

    #[tokio::test]
    async fn an_option_that_is_not_a_name_is_refused_before_anything_is_read() {
        let components = |option: &serde_json::Value| {
            json!({"multiselectComponents": {
                "fieldId": "components", "bulkEditMultiSelectFieldOption": option,
                "components": [{"componentId": "99"}]
            }})
        };
        let versions = |option: &serde_json::Value| {
            json!({"multipleVersionPickerFields": [{
                "fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": option,
                "versions": [{"versionId": "99"}]
            }]})
        };
        let server = MockServer::start().await;
        let client = client(&server);
        for (option, refusal) in [
            (json!(0), "gives the number 0 as its"),
            (json!(1), "Jira takes it for `REMOVE`"),
            (json!(2), "Jira takes it for `REPLACE`"),
            (json!(3), "Jira takes it for `REMOVE_ALL`"),
            (json!(4), "gives 4 as its"),
            (json!(-1), "gives -1 as its"),
            (json!(1.0), "gives 1.0 as its"),
            (json!("remove"), "gives \"remove\" as its"),
            (json!(" REMOVE"), "Jira takes only `ADD`"),
            (json!("1"), "Jira takes only"),
            (json!(true), "gives true as its"),
            (json!(null), "has no `bulkEditMultiSelectFieldOption`"),
        ] {
            for (list, edits) in [
                ("multiselectComponents", components(&option)),
                ("multipleVersionPickerFields", versions(&option)),
            ] {
                // Refused whether or not the edit selects the field.
                for actions in [&["fixVersions", "components"][..], &[]] {
                    let err = refused_unread(&client, &edits, actions).await;

                    assert!(err.starts_with(&format!("An entry of `{list}` ")), "{err}");
                    assert!(err.contains(refusal), "{option}: {err}");
                }
            }
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_entry_that_lacks_a_part_is_refused_wherever_it_stands() {
        let good = version_edit("fixVersions", "ADD", &["11"]);
        let without_list =
            json!({"fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "REMOVE_ALL"});
        let component = |listed: serde_json::Value| {
            json!({"multiselectComponents": {
                "fieldId": "components", "bulkEditMultiSelectFieldOption": "REMOVE_ALL",
                "components": listed
            }})
        };
        let server = MockServer::start().await;
        let client = client(&server);
        for (edits, refusal) in [
            (
                json!({"multipleVersionPickerFields": [without_list, good]}),
                "has no `versions`",
            ),
            (
                json!({"multipleVersionPickerFields": [{
                    "fieldId": "fixVersions", "bulkEditMultiSelectFieldOption": "ADD",
                    "versions": null
                }]}),
                "has no `versions`",
            ),
            (
                json!({"singleVersionPickerFields": [{"fieldId": "customfield_1"}]}),
                "has no `version`,",
            ),
            (
                json!({"singleVersionPickerFields": [
                    {"fieldId": "fixVersions", "version": null}
                ]}),
                "has no `version`,",
            ),
            (component(json!(null)), "has no `components`"),
            (component(json!([{}])), "has no `componentId`"),
            (
                component(json!([{"componentId": "11"}, {"componentId": null}])),
                "has no `componentId`",
            ),
            (component(json!([{"componentId": "  "}])), "a blank one"),
        ] {
            let err = refused_unread(&client, &edits, &[]).await;

            assert!(err.contains(refusal), "{edits}: {err}");
        }
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_add_remove_or_replace_that_gives_no_value_is_refused() {
        let nothing = [
            json!([]),
            json!([{}]),
            json!([{"versionId": ""}]),
            json!([{"versionId": "  "}]),
            json!([{"versionId": null}]),
            json!([{"versionId": "1.0"}]),
            json!([{"versionId": " 11"}]),
        ];
        let server = MockServer::start().await;
        let client = client(&server);
        for option in ["ADD", "REMOVE", "REPLACE"] {
            for (field, name) in [
                ("fixVersions", "Fix versions"),
                ("versions", "Affects versions"),
            ] {
                for versions in &nothing {
                    let edits = listed_edit(field, option, versions.clone());
                    let err = refused_unread(&client, &edits, &[field]).await;

                    assert!(
                        err.starts_with(&format!(
                            "Cannot change field \"{name}\" ({field}) in a bulk edit: its entry \
                             gives no version ID"
                        )),
                        "{edits}: {err}"
                    );
                }
            }

            let edits = component_edit(option, json!([]));
            let err = refused_unread(&client, &edits, &["components"]).await;
            assert!(
                err.starts_with("Cannot change field \"Components\" (components)"),
                "{err}"
            );
        }
        let edits = single_edit("fixVersions", json!(""));
        let err = refused_unread(&client, &edits, &["fixVersions"]).await;
        assert!(err.contains("gives no version ID"), "{err}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_empty_list_that_jira_takes_or_does_not_apply_goes_ahead() {
        let empty = |option: &str| version_edit("fixVersions", option, &[]);
        for (edits, actions) in [
            (bulk(&[empty("REMOVE_ALL")]), "fixVersions"),
            (component_edit("REMOVE_ALL", json!([])), "components"),
            // Jira applies nothing for a field the edit does not select.
            (component_edit("ADD", json!([])), "labels"),
            // `-1` asks for an empty field.
            (
                bulk(&[version_edit("fixVersions", "REPLACE", &["-1"])]),
                "fixVersions",
            ),
        ] {
            let server = MockServer::start().await;

            let (result, warned) = bulk_check(&server, edits, &[actions]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{warned:?}");
        }

        // A later entry replaces this one.
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;
        let edits = bulk(&[empty("ADD"), version_edit("fixVersions", "ADD", &["11"])]);
        let (result, warned) = bulk_check(&server, edits, &["fixVersions"]).await;
        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
    }

    #[tokio::test]
    async fn a_name_in_a_pickers_list_is_refused_beside_good_ids() {
        for (field, _) in PICKERS {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            mount_fields(&server, 1).await;

            let edits = bulk(&[version_edit(field, "ADD", &["11", "1.0 final"])]);
            let (result, warned) = bulk_check(&server, edits, &[field]).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.contains(
                    "with the ID \"1.0 final\", and Jira refuses a bulk edit that gives a name"
                ),
                "{err}"
            );
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_custom_field_that_is_no_version_picker_is_left_to_jira() {
        // A text field, and one the field list does not give.
        for field in ["customfield_3", "customfield_4"] {
            for edits in [
                single_edit(field, json!("99")),
                bulk(&[version_edit(field, "ADD", &["99"])]),
            ] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let (result, warned) = bulk_check(&server, edits, &[field]).await;

                result.unwrap();
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn a_picker_goes_ahead_with_a_warning_when_the_fields_cannot_be_read() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;
        mount(&server, "/rest/api/3/field", ResponseTemplate::new(403), 1).await;

        let mut edits = single_edit("customfield_1", json!("99"));
        edits["multipleVersionPickerFields"] =
            json!([version_edit("customfield_2", "ADD", &["99"])]);
        let actions = ["customfield_1", "customfield_2"];
        let (result, warned) = bulk_check(&server, edits, &actions).await;

        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with(
                "version IDs of customfield_1, customfield_2 not checked: the fields were not read"
            ),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn only_the_entry_jira_applies_to_a_picker_is_checked() {
        let one = |id: &str| json!({"fieldId": "customfield_1", "version": {"versionId": id}});
        let singles = |ids: [&str; 2]| json!({"singleVersionPickerFields": ids.map(one)});
        let both = |listed: &str, single: &str| {
            let mut edits = single_edit("customfield_1", json!(single));
            edits["multipleVersionPickerFields"] =
                json!([version_edit("customfield_1", "REPLACE", &[listed])]);
            edits
        };
        for (edits, refused) in [
            // The last of the single entries.
            (singles(["99", "11"]), false),
            (singles(["11", "99"]), true),
            // A list entry, over any single one.
            (both("11", "99"), false),
            (both("99", "11"), true),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            mount_fields(&server, u64::from(refused)).await;

            let (result, warned) = bulk_check(&server, edits.clone(), &["customfield_1"]).await;

            assert_eq!(result.is_err(), refused, "{edits}");
            assert!(warned.is_empty(), "{warned:?}");
        }
    }

    // ── removals from a picker of one version (rust-works/jiraiya#788)

    /// A bulk edit that lists `versions`, as written, for `field` under
    /// `option`.
    fn listed_edit(field: &str, option: &str, versions: serde_json::Value) -> serde_json::Value {
        bulk(&[json!({
            "fieldId": field, "bulkEditMultiSelectFieldOption": option, "versions": versions
        })])
    }

    #[tokio::test]
    async fn a_removal_from_a_picker_of_one_version_is_refused() {
        let id = |id: &str| json!([{"versionId": id}]);
        for (option, verb, versions) in [
            // A version of the project, which an issue may hold or not.
            ("REMOVE", "remove from", id("11")),
            ("REMOVE_ALL", "clear", id("11")),
            // An archived one, which the picker takes.
            ("REMOVE", "remove from", id("10")),
            ("REMOVE_ALL", "clear", id("+010")),
            ("REMOVE_ALL", "clear", json!([{"versionId": 11}])),
            (
                "REMOVE",
                "remove from",
                json!([{"versionId": "11"}, {"versionId": "12"}]),
            ),
            // What Jira would refuse anyway is refused for the same reason.
            ("REMOVE", "remove from", id("99")),
            ("REMOVE_ALL", "clear", id("1.0 final")),
            ("REMOVE", "remove from", id("-1")),
            ("REMOVE_ALL", "clear", id("-1")),
            ("REMOVE_ALL", "clear", id(" 11")),
            // Digits of another script, which Jira reads as the ID.
            ("REMOVE_ALL", "clear", id("\u{661}\u{661}")),
            (
                "REMOVE_ALL",
                "clear",
                json!([{"versionId": ""}, {"versionId": "11"}]),
            ),
            // A `REMOVE` that lists nothing asks for an empty field.
            ("REMOVE", "remove from", json!([])),
            ("REMOVE", "remove from", json!([{}])),
            ("REMOVE", "remove from", id("")),
        ] {
            let server = MockServer::start().await;
            mount_fields(&server, 1).await;

            let edits = listed_edit("customfield_1", option, versions);
            let (result, warned) = bulk_check(&server, edits.clone(), &["customfield_1"]).await;

            let err = result.unwrap_err().to_string();
            assert!(
                err.starts_with(&format!(
                    "Cannot {verb} field \"Target\" (customfield_1) with `{option}` in a bulk \
                     edit: it picks a single version, and Jira does not remove what such an entry \
                     lists, but sets the field to it"
                )),
                "{edits}: {err}"
            );
            assert!(
                err.contains("give `REMOVE_ALL` with an empty `versions` list"),
                "{err}"
            );
            assert!(err.contains("`singleVersionPickerFields`"), "{err}");
            assert!(warned.is_empty(), "{warned:?}");
            // The refusal needs neither the project nor its versions.
            assert_eq!(
                server.received_requests().await.unwrap().len(),
                1,
                "{edits}"
            );
        }
    }

    #[tokio::test]
    async fn a_remove_all_that_lists_no_version_empties_a_picker() {
        for versions in [
            json!([]),
            json!([{}]),
            json!([{"versionId": ""}]),
            json!([{"versionId": null}]),
            // Jira refuses it, and is left to.
            json!([{"versionId": "  "}]),
        ] {
            let server = MockServer::start().await;

            let edits = listed_edit("customfield_1", "REMOVE_ALL", versions);
            let (result, warned) = bulk_check(&server, edits, &["customfield_1"]).await;

            result.unwrap();
            assert!(warned.is_empty(), "{warned:?}");
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }

    #[tokio::test]
    async fn a_removal_from_another_custom_field_goes_ahead() {
        // A picker of several versions, a text field, and one the field list
        // does not give.
        for field in ["customfield_2", "customfield_3", "customfield_4"] {
            for option in ["REMOVE", "REMOVE_ALL"] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;
                mount_fields(&server, 1).await;

                let edits = bulk(&[version_edit(field, option, &["11"])]);
                let (result, warned) = bulk_check(&server, edits, &[field]).await;

                result.unwrap();
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn the_fields_are_read_once_for_a_removal_and_its_ids() {
        let server = MockServer::start().await;
        mount_bulk_project(&server, 1).await;
        mount_fields(&server, 1).await;

        let edits = bulk(&[version_edit("customfield_2", "REMOVE", &["99", "11"])]);
        let (result, warned) = bulk_check(&server, edits, &["customfield_2"]).await;

        result.unwrap();
        assert_eq!(warned.len(), 1, "{warned:?}");
        assert!(
            warned[0].starts_with("project P has no version with the ID 99, given for"),
            "{warned:?}"
        );
    }

    #[tokio::test]
    async fn only_the_removal_jira_applies_to_a_picker_is_refused() {
        let entry = |option: &str| version_edit("customfield_1", option, &["11"]);
        // A `singleVersionPickerFields` entry beside a removal does not apply.
        let mut beside = single_edit("customfield_1", json!("11"));
        beside["multipleVersionPickerFields"] = json!([entry("REMOVE")]);
        for (edits, refused) in [
            (bulk(&[entry("REMOVE"), entry("REPLACE")]), false),
            (bulk(&[entry("REPLACE"), entry("REMOVE")]), true),
            (beside, true),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, u64::from(!refused)).await;
            mount_fields(&server, u64::from(refused)).await;

            let (result, warned) = bulk_check(&server, edits.clone(), &["customfield_1"]).await;

            assert_eq!(result.is_err(), refused, "{edits}");
            assert!(warned.is_empty(), "{warned:?}");
        }

        // Jira applies no entry for a field the edit does not select.
        let server = MockServer::start().await;
        let (result, warned) = bulk_check(&server, bulk(&[entry("REMOVE")]), &[]).await;
        result.unwrap();
        assert!(warned.is_empty(), "{warned:?}");
        assert!(server.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn a_removal_goes_ahead_with_a_warning_when_the_fields_cannot_be_read() {
        let removal = "removals from customfield_1 not checked: the fields were not read";
        // With no ID to check, then with one that is not the project's.
        for (versions, ids) in [(json!([]), false), (json!([{"versionId": "99"}]), true)] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, u64::from(ids)).await;
            mount(&server, "/rest/api/3/field", ResponseTemplate::new(403), 1).await;

            let edits = listed_edit("customfield_1", "REMOVE", versions);
            let (result, warned) = bulk_check(&server, edits, &["customfield_1"]).await;

            result.unwrap();
            assert_eq!(warned.len(), 1 + usize::from(ids), "{warned:?}");
            assert!(warned[0].starts_with(removal), "{warned:?}");
            assert!(
                warned[0].contains("it sets the field to what a `REMOVE` or `REMOVE_ALL` lists"),
                "{warned:?}"
            );
            if ids {
                assert!(
                    warned[1].starts_with("version IDs of customfield_1 not checked"),
                    "{warned:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_single_version_entry_adds_to_fix_or_affects_versions() {
        for (id, name) in [
            ("fixVersions", "Fix versions"),
            ("versions", "Affects versions"),
        ] {
            for (given, refusal) in [
                (
                    "99",
                    format!(
                        "Cannot change field \"{name}\" ({id}) in a bulk edit: project P has no \
                         version with the ID \"99\""
                    ),
                ),
                (
                    "10",
                    format!(
                        "Cannot add to field \"{name}\" ({id}) in a bulk edit: the version \"0.9\" \
                         (ID 10) is archived"
                    ),
                ),
            ] {
                let server = MockServer::start().await;
                mount_bulk_project(&server, 1).await;

                let (result, _) = bulk_check(&server, single_edit(id, json!(given)), &[id]).await;

                let err = result.unwrap_err().to_string();
                assert!(err.starts_with(&refusal), "{err}");
            }

            // An addition takes nothing out, so nothing is warned of.
            let server = MockServer::start().await;
            let warned = bulk_warnings(&server, single_edit(id, json!("11")), &[id]).await;
            assert!(warned.is_empty(), "{warned:?}");
            assert!(server.received_requests().await.unwrap().is_empty());
        }
    }

    // ── removing an archived version (rust-works/jiraiya#784)

    /// Mounts the project reads of `P-1` and one bulk read of Fix versions of
    /// `P-1` and `P-2`, which hold `held` there.
    async fn mount_removal(server: &MockServer, held: [serde_json::Value; 2]) {
        mount_bulk_project(server, 1).await;
        let [first, second] = held;
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .and(body_json(json!({
                "issueIdsOrKeys": ["P-1", "P-2"],
                "fields": ["fixVersions"],
            })))
            .respond_with(ok(json!({"issues": [
                {"id": "1", "key": "P-1", "fields": {"fixVersions": first}},
                {"id": "2", "key": "P-2", "fields": {"fixVersions": second}},
            ]})))
            .expect(1)
            .mount(server)
            .await;
    }

    #[tokio::test]
    async fn removing_an_archived_version_no_issue_holds_is_refused() {
        for (option, verb) in [("REMOVE", "remove from"), ("REMOVE_ALL", "clear")] {
            for ids in [&["10"][..], &["11", "+010"]] {
                let server = MockServer::start().await;
                let current = json!([{"id": "11", "name": "1.0", "archived": false}]);
                mount_removal(&server, [current, json!([])]).await;

                let edits = bulk(&[version_edit("fixVersions", option, ids)]);
                let (result, warned) = bulk_checks(&server, edits, &["fixVersions"]).await;

                let err = result.unwrap_err().to_string();
                assert!(
                    err.starts_with(&format!(
                        "Cannot {verb} field \"Fix versions\" (fixVersions) in a bulk edit: the \
                         version \"0.9\" (ID 10) is archived and none of the issues holds it there"
                    )),
                    "{err}"
                );
                assert!(err.contains("jira version unarchive 10"), "{err}");
                let without = if option == "REMOVE" {
                    "dropping the entry if it lists no other"
                } else {
                    "`REMOVE_ALL` needs none"
                };
                assert!(err.contains(without), "{err}");
                assert!(warned.is_empty(), "{warned:?}");
            }
        }
    }

    #[tokio::test]
    async fn removing_an_archived_version_an_issue_holds_is_left_to_jira() {
        for option in ["REMOVE", "REMOVE_ALL"] {
            let server = MockServer::start().await;
            let archived = json!([{"id": "10", "name": "0.9", "archived": true}]);
            mount_removal(&server, [json!([]), archived]).await;

            let edits = bulk(&[version_edit("fixVersions", option, &["10"])]);
            let (result, warned) = bulk_checks(&server, edits, &["fixVersions"]).await;

            // Read once, to send it and to warn of what stays.
            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(
                warned[0].starts_with(
                    "Fix versions keeps the archived version \"0.9\" (ID 10) on 1 issue (P-2)"
                ),
                "{warned:?}"
            );
        }
    }

    #[tokio::test]
    async fn a_removal_is_refused_when_one_of_its_archived_versions_is_held_nowhere() {
        let server = MockServer::start().await;
        mount(
            &server,
            "/rest/api/3/issue/P-1",
            ok(json!({"id": "1", "key": "P-1", "fields": {"project": {"key": "P"}}})),
            1,
        )
        .await;
        let listed = ok(json!([
            {"id": "9", "name": "0.8", "released": true, "archived": true},
            {"id": "10", "name": "0.9", "released": true, "archived": true}
        ]));
        mount(&server, "/rest/api/3/project/P/versions", listed, 1).await;
        // 10 is held in the other field only.
        Mock::given(method("POST"))
            .and(path("/rest/api/3/issue/bulkfetch"))
            .respond_with(ok(json!({"issues": [{"id": "1", "key": "P-1", "fields": {
                "fixVersions": [{"id": "9", "name": "0.8", "archived": true}],
                "versions": [{"id": "10", "name": "0.9", "archived": true}]
            }}, {"id": "2", "key": "P-2", "fields": {}}]})))
            .expect(1)
            .mount(&server)
            .await;

        let edits = bulk(&[
            version_edit("fixVersions", "REMOVE", &["9", "10"]),
            version_edit("versions", "REMOVE_ALL", &["10"]),
        ]);
        let actions = ["fixVersions", "versions"];
        let (result, _) = bulk_checks(&server, edits, &actions).await;

        let err = result.unwrap_err().to_string();
        assert!(
            err.starts_with(
                "Cannot remove from field \"Fix versions\" (fixVersions) in a bulk edit: the \
                 version \"0.9\" (ID 10)"
            ),
            "{err}"
        );
    }

    #[tokio::test]
    async fn a_removal_goes_ahead_with_a_warning_when_an_issue_cannot_be_read() {
        for (response, warning) in [
            (
                ResponseTemplate::new(403),
                "archived versions not checked: the issues were not read",
            ),
            // `P-2` is neither returned nor found on its own.
            (
                ok(json!({"issues": [{"id": "1", "key": "P-1", "fields": {}}]})),
                "archived versions not checked: P-2 could not be read",
            ),
        ] {
            let server = MockServer::start().await;
            mount_bulk_project(&server, 1).await;
            Mock::given(method("POST"))
                .and(path("/rest/api/3/issue/bulkfetch"))
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("GET"))
                .and(path("/rest/api/3/issue/P-2"))
                .respond_with(ResponseTemplate::new(404))
                .mount(&server)
                .await;

            let edits = bulk(&[version_edit("fixVersions", "REMOVE_ALL", &["10"])]);
            let (result, warned) = bulk_checks(&server, edits, &["fixVersions"]).await;

            result.unwrap();
            assert_eq!(warned.len(), 1, "{warned:?}");
            assert!(warned[0].starts_with(warning), "{warned:?}");
        }
    }

    #[tokio::test]
    async fn a_write_looks_a_team_name_up() {
        // Issue rust-works/jiraiya#516: the path of `jira write --set-field`.
        use crate::atlassian::jira_team::test_support::{team_meta, TEAM_ID};
        use crate::atlassian::jql_reference::test_support::mount_suggestions;

        let server = MockServer::start().await;
        mount_suggestions(
            &server,
            serde_json::json!([{"value": TEAM_ID, "displayName": "Platform"}]),
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/editmeta"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"fields": {"customfield_10500": team_meta()}}),
                ),
            )
            .mount(&server)
            .await;
        let client = AtlassianClient::new(&server.uri(), "user@test.com", "token").unwrap();
        let screen = client.get_editmeta("PROJ-1").await.unwrap();
        let scalars = BTreeMap::from([("Team".to_string(), "Platform".into())]);
        let resolved = resolve_naming_held(&client, "PROJ-1", &scalars, &screen)
            .await
            .unwrap();
        assert_eq!(resolved["customfield_10500"], TEAM_ID);
    }
}
