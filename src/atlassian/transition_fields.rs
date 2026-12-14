//! Resolves `execute --set-field`/`--resolution` inputs against a transition's
//! screen metadata into a JIRA transition `fields` payload, and reports whether
//! a comment goes in the transition request.
//!
//! Transition-screen fields come back in the same [`EditMeta`] shape as the
//! editmeta used by `jira write`, so scalar resolution reuses that of
//! [`resolve_custom_fields`](crate::atlassian::custom_fields::resolve_custom_fields),
//! but for how a user is named, which follows the site.

use std::collections::BTreeMap;

use anyhow::{bail, Result};

use crate::atlassian::custom_fields::{resolve_custom_fields_for, UnknownFieldError};
use crate::atlassian::jira_deployment::JiraUserId;
use crate::atlassian::jira_types::{EditMeta, JiraTransition};

/// The outcome of resolving transition-screen inputs.
#[derive(Debug)]
pub struct ResolvedTransitionFields {
    /// API-shaped `fields` payload keyed by stable JIRA field id, ready to be
    /// sent in the transition body. Empty when no field inputs were supplied.
    pub fields: BTreeMap<String, serde_json::Value>,

    /// Whether a comment goes in the transition request (`update.comment`,
    /// one atomic request) rather than as a separate comment post: the
    /// transition has a screen, or its screen lists a `comment` field.
    ///
    /// Jira Cloud never lists `comment` among a screen's fields (Comment is
    /// not a field a screen can hold), yet takes `update.comment` on any
    /// transition with a screen, so `hasScreen` decides, whatever fields
    /// the screen lists. A transition without a screen drops a comment sent
    /// in it, so that one is posted separately.
    pub comment_on_screen: bool,
}

/// Resolves `--set-field` scalars and an optional `--resolution` against the
/// screen [`EditMeta`] of `transition`, before anything is sent.
///
/// `editmeta` is `None` when Jira lists no fields for the transition. Then any
/// field or resolution is refused, since the transition cannot carry them;
/// the error suggests `edit_hint` (the caller's way to set fields, e.g.
/// ``"`jira write --set-field`"``) before or after the transition.
///
/// `scalars` are name→YAML-value pairs (as parsed by
/// [`parse_set_field`](crate::atlassian::custom_fields::parse_set_field)); they
/// are dispatched by schema exactly as `jira write` does, and an unknown name
/// lists the transition's screen fields. `resolution`, when supplied, must be
/// a field of the screen and, when the screen lists the allowed resolutions,
/// one of them (matched ignoring case and sent in the screen's spelling). It
/// is sent as the standard system shape `{"name": <value>}`, and collides
/// (hard error) with a `--set-field resolution=…` targeting the same field id.
///
/// A user-valued field takes account IDs, as on Jira Cloud.
pub fn resolve_transition_fields(
    scalars: &BTreeMap<String, serde_norway::Value>,
    resolution: Option<&str>,
    transition: &JiraTransition,
    editmeta: Option<&EditMeta>,
    edit_hint: &str,
) -> Result<ResolvedTransitionFields> {
    resolve_transition_fields_for(
        scalars,
        resolution,
        transition,
        editmeta,
        edit_hint,
        JiraUserId::AccountId,
    )
}

/// [`resolve_transition_fields`] for a site that names users as `users` says:
/// by account ID on Jira Cloud, by user name on Server and Data Center.
pub(crate) fn resolve_transition_fields_for(
    scalars: &BTreeMap<String, serde_norway::Value>,
    resolution: Option<&str>,
    transition: &JiraTransition,
    editmeta: Option<&EditMeta>,
    edit_hint: &str,
    users: JiraUserId,
) -> Result<ResolvedTransitionFields> {
    let name = &transition.name;
    let has_screen = transition.has_screen == Some(true);
    let Some(editmeta) = editmeta.filter(|meta| !meta.fields.is_empty()) else {
        if !scalars.is_empty() || resolution.is_some() {
            let why = if has_screen {
                "has no fields on its screen"
            } else {
                "has no screen"
            };
            bail!(
                "Transition \"{name}\" {why}, so it cannot set fields or a resolution; set them \
                 with {edit_hint} before or after the transition"
            );
        }
        return Ok(ResolvedTransitionFields {
            fields: BTreeMap::new(),
            comment_on_screen: has_screen,
        });
    };

    let mut fields = resolve_custom_fields_for(scalars, &[], editmeta, users).map_err(|err| {
        UnknownFieldError::on_screen(err, &format!("the screen of transition \"{name}\""))
    })?;

    if let Some(value) = resolution {
        if fields.contains_key("resolution") {
            bail!("`--resolution` collides with `--set-field resolution=…`; supply only one");
        }
        let value = check_resolution(value, name, editmeta)?;
        fields.insert(
            "resolution".to_string(),
            serde_json::json!({ "name": value }),
        );
    }

    let comment_on_screen = has_screen || editmeta.fields.contains_key("comment");

    Ok(ResolvedTransitionFields {
        fields,
        comment_on_screen,
    })
}

/// Checks a resolution name against the screen of transition `name`, and
/// returns it in the screen's spelling.
///
/// The screen must have a `resolution` field. When it lists the allowed
/// resolutions, `value` must be one of them, ignoring case (a case-only match
/// must be unique); otherwise it is passed through for Jira to check.
fn check_resolution<'a>(value: &'a str, name: &str, editmeta: &'a EditMeta) -> Result<&'a str> {
    let Some(field) = editmeta.fields.get("resolution") else {
        bail!("Transition \"{name}\" cannot set a resolution: its screen has no Resolution field");
    };
    if field.allowed_values.is_empty() {
        return Ok(value);
    }
    if let Some(exact) = field.allowed_values.iter().find(|v| *v == value) {
        return Ok(exact);
    }
    let lower = value.to_lowercase();
    let folded: Vec<_> = field
        .allowed_values
        .iter()
        .filter(|v| v.to_lowercase() == lower)
        .collect();
    match folded.as_slice() {
        [one] => Ok(one),
        [] => bail!(
            "Resolution '{value}' is not allowed by transition \"{name}\". Allowed resolutions: {}",
            field.allowed_values.join(", ")
        ),
        several => bail!(
            "Resolution '{value}' matches {} on transition \"{name}\" when case is ignored; \
             give the exact spelling",
            several
                .iter()
                .map(|v| v.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::jira_types::{EditMetaField, EditMetaSchema};

    /// Builds an [`EditMeta`] from `(id, name, kind, custom)` tuples.
    fn meta(entries: &[(&str, &str, &str, Option<&str>)]) -> EditMeta {
        let mut fields = BTreeMap::new();
        for (id, name, kind, custom) in entries {
            fields.insert(
                (*id).to_string(),
                EditMetaField {
                    name: (*name).to_string(),
                    schema: EditMetaSchema {
                        kind: (*kind).to_string(),
                        custom: custom.map(str::to_string),
                        ..EditMetaSchema::default()
                    },
                    allowed_values: Vec::new(),
                    allowed_options: Vec::new(),
                    cascading_options: Vec::new(),
                    required: false,
                    has_default: false,
                },
            );
        }
        EditMeta { fields }
    }

    /// A screen with a Resolution field that allows `allowed`.
    fn resolution_meta(allowed: &[&str]) -> EditMeta {
        let mut editmeta = meta(&[("resolution", "Resolution", "resolution", None)]);
        editmeta
            .fields
            .get_mut("resolution")
            .unwrap()
            .allowed_values = allowed.iter().map(|v| (*v).to_string()).collect();
        editmeta
    }

    /// A transition named `name`, with Jira's `hasScreen` flag.
    fn transition(name: &str, has_screen: Option<bool>) -> JiraTransition {
        JiraTransition {
            id: "21".to_string(),
            name: name.to_string(),
            to_status: None,
            has_screen,
            fields: vec![],
        }
    }

    /// Calls [`resolve_transition_fields`] with the CLI's edit hint.
    fn resolve(
        scalars: &BTreeMap<String, serde_norway::Value>,
        resolution: Option<&str>,
        transition: &JiraTransition,
        editmeta: Option<&EditMeta>,
    ) -> Result<ResolvedTransitionFields> {
        resolve_transition_fields(
            scalars,
            resolution,
            transition,
            editmeta,
            "`jira write --set-field`",
        )
    }

    fn done() -> JiraTransition {
        transition("Done", Some(true))
    }

    fn scalar(name: &str, value: &str) -> BTreeMap<String, serde_norway::Value> {
        let mut m = BTreeMap::new();
        m.insert(
            name.to_string(),
            serde_norway::Value::String(value.to_string()),
        );
        m
    }

    #[test]
    fn resolution_becomes_name_shape() {
        let editmeta = meta(&[("resolution", "Resolution", "resolution", None)]);
        let resolved = resolve(&BTreeMap::new(), Some("Fixed"), &done(), Some(&editmeta)).unwrap();
        assert_eq!(
            resolved.fields.get("resolution"),
            Some(&serde_json::json!({ "name": "Fixed" }))
        );
    }

    #[test]
    fn set_field_resolves_against_screen_metadata() {
        // A free-text custom field on the transition screen passes through.
        let editmeta = meta(&[("customfield_100", "Reason", "string", None)]);
        let resolved =
            resolve(&scalar("Reason", "because"), None, &done(), Some(&editmeta)).unwrap();
        assert_eq!(
            resolved.fields.get("customfield_100"),
            Some(&serde_json::json!("because"))
        );
    }

    #[test]
    fn resolution_collides_with_set_field_resolution() {
        // Use an `option`-kind field at id `resolution` so the `--set-field`
        // path resolves successfully and the collision guard is what fires
        // (JIRA's real `resolution` type isn't scalar-resolvable, but a
        // caller could still target the `resolution` id via `--set-field`).
        let editmeta = meta(&[("resolution", "Resolution", "option", None)]);
        let err = resolve(
            &scalar("resolution", "Done"),
            Some("Fixed"),
            &done(),
            Some(&editmeta),
        )
        .unwrap_err();
        assert!(err.to_string().contains("collides"));
    }

    /// Whether a comment goes in `transition`, whose screen lists `editmeta`.
    fn comment_on_screen(transition: &JiraTransition, editmeta: Option<&EditMeta>) -> bool {
        resolve(&BTreeMap::new(), None, transition, editmeta)
            .unwrap()
            .comment_on_screen
    }

    #[test]
    fn a_transition_with_a_screen_takes_the_comment() {
        // Jira Cloud never lists `comment` among a screen's fields.
        let fields = meta(&[("resolution", "Resolution", "resolution", None)]);
        assert!(comment_on_screen(&done(), Some(&fields)));
        // A screen with no fields listed, either way Jira can say so.
        assert!(comment_on_screen(&done(), None));
        assert!(comment_on_screen(&done(), Some(&EditMeta::default())));
    }

    #[test]
    fn a_listed_comment_field_takes_the_comment() {
        let with = meta(&[("comment", "Comment", "comment", None)]);
        assert!(comment_on_screen(&transition("Resolve", None), Some(&with)));
    }

    #[test]
    fn a_transition_without_a_screen_does_not_take_the_comment() {
        let fields = meta(&[("resolution", "Resolution", "resolution", None)]);
        for has_screen in [Some(false), None] {
            let screenless = transition("In Progress", has_screen);
            assert!(!comment_on_screen(&screenless, Some(&fields)));
            assert!(!comment_on_screen(&screenless, None));
        }
    }

    #[test]
    fn empty_inputs_yield_empty_fields() {
        let editmeta = meta(&[("resolution", "Resolution", "resolution", None)]);
        let resolved = resolve(&BTreeMap::new(), None, &done(), Some(&editmeta)).unwrap();
        assert!(resolved.fields.is_empty());
    }

    #[test]
    fn unknown_set_field_names_the_transition_and_lists_its_fields() {
        let editmeta = meta(&[("customfield_100", "Reason", "string", None)]);
        let err = resolve(&scalar("Nonexistent", "x"), None, &done(), Some(&editmeta)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Unknown custom field 'Nonexistent'. Fields on the screen of transition \"Done\":\n  \
             customfield_100  Reason"
        );
    }

    #[test]
    fn other_set_field_errors_are_unchanged() {
        // A number for a rich-text field is a known field with a bad value:
        // its own error comes through, not the unknown-field one.
        let editmeta = meta(&[(
            "customfield_100",
            "Notes",
            "string",
            Some(crate::atlassian::jira_types::TEXTAREA_CUSTOM_TYPE),
        )]);
        let scalars =
            BTreeMap::from([("Notes".to_string(), serde_norway::Value::Number(3.into()))]);
        let err = resolve(&scalars, None, &done(), Some(&editmeta)).unwrap_err();
        assert!(err.to_string().contains("is a rich-text field"), "{err}");
    }

    #[test]
    fn screenless_transition_refuses_a_field() {
        let err = resolve(
            &scalar("Story point estimate", "3"),
            None,
            &transition("In Progress", None),
            None,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "Transition \"In Progress\" has no screen, so it cannot set fields or a resolution; \
             set them with `jira write --set-field` before or after the transition"
        );
    }

    #[test]
    fn screenless_transition_refuses_a_resolution() {
        let err = resolve(
            &BTreeMap::new(),
            Some("Done"),
            &transition("In Progress", Some(false)),
            Some(&EditMeta::default()),
        )
        .unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Transition \"In Progress\" has no screen,"),
            "{err}"
        );
    }

    #[test]
    fn screen_without_fields_says_so() {
        let err = resolve(&BTreeMap::new(), Some("Done"), &done(), None).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("Transition \"Done\" has no fields on its screen,"),
            "{err}"
        );
    }

    #[test]
    fn screenless_transition_with_nothing_to_set_resolves_empty() {
        let resolved = resolve(
            &BTreeMap::new(),
            None,
            &transition("In Progress", None),
            None,
        )
        .unwrap();
        assert!(resolved.fields.is_empty());
        assert!(!resolved.comment_on_screen);
    }

    #[test]
    fn resolution_needs_a_resolution_field_on_the_screen() {
        let editmeta = meta(&[("comment", "Comment", "comment", None)]);
        let err = resolve(&BTreeMap::new(), Some("Done"), &done(), Some(&editmeta)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Transition \"Done\" cannot set a resolution: its screen has no Resolution field"
        );
    }

    #[test]
    fn resolution_outside_the_allowed_values_is_refused() {
        let editmeta = resolution_meta(&["Done", "Won't Do"]);
        let err = resolve(&BTreeMap::new(), Some("Fixed"), &done(), Some(&editmeta)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Resolution 'Fixed' is not allowed by transition \"Done\". Allowed resolutions: \
             Done, Won't Do"
        );
    }

    #[test]
    fn resolution_is_matched_ignoring_case_and_sent_as_listed() {
        let editmeta = resolution_meta(&["Done", "Won't Do"]);
        let resolved =
            resolve(&BTreeMap::new(), Some("won't do"), &done(), Some(&editmeta)).unwrap();
        assert_eq!(
            resolved.fields.get("resolution"),
            Some(&serde_json::json!({ "name": "Won't Do" }))
        );
    }

    #[test]
    fn resolution_with_an_exact_match_is_sent_as_given() {
        let editmeta = resolution_meta(&["Done", "DONE"]);
        let resolved = resolve(&BTreeMap::new(), Some("DONE"), &done(), Some(&editmeta)).unwrap();
        assert_eq!(
            resolved.fields.get("resolution"),
            Some(&serde_json::json!({ "name": "DONE" }))
        );
    }

    #[test]
    fn resolution_matching_several_names_by_case_is_refused() {
        let editmeta = resolution_meta(&["Done", "DONE"]);
        let err = resolve(&BTreeMap::new(), Some("done"), &done(), Some(&editmeta)).unwrap_err();
        assert_eq!(
            err.to_string(),
            "Resolution 'done' matches Done, DONE on transition \"Done\" when case is ignored; \
             give the exact spelling"
        );
    }

    #[test]
    fn resolution_case_folding_covers_non_ascii_letters() {
        let editmeta = resolution_meta(&["Résolu"]);
        let resolved = resolve(&BTreeMap::new(), Some("RÉSOLU"), &done(), Some(&editmeta)).unwrap();
        assert_eq!(
            resolved.fields.get("resolution"),
            Some(&serde_json::json!({ "name": "Résolu" }))
        );
    }
}
