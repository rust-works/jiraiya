//! The visibility flags shared by the commands that write a comment or a
//! worklog: one argument group, the same rules for every item.
//!
//! The flags' help names the item through [`type_help`] and [`clear_help`],
//! applied with `#[command(mut_arg(..))]` on each command, so a command's help
//! says "Restricts the comment" or "Restricts the worklog" while the group and
//! its checks stay in one place. [`check_visibility_applied`] is the one check,
//! shared by every comment and worklog write, that Jira applied the
//! restriction asked for.

use anyhow::Result;
use clap::{Arg, Args, ValueEnum};

use crate::atlassian::jira_types::{
    JiraReportedVisibility, JiraVisibility, JiraVisibilityChange, JiraVisibilityType,
};

/// Restricts an item to a group or project role: a name goes out as `value`,
/// a group ID as `identifier`, and a role is given by name only.
#[derive(Args, Debug, Default)]
pub struct VisibilityArgs {
    /// Restricts the item to a group or project role. Pair with
    /// `--visibility-value` or `--visibility-id`.
    #[arg(long, value_enum, requires = "visibility_target")]
    pub visibility_type: Option<CliVisibilityType>,

    /// Group or project role name. Pair with `--visibility-type`.
    #[arg(long, group = "visibility_target", requires = "visibility_type")]
    pub visibility_value: Option<String>,

    /// Group ID, instead of a name (Atlassian prefers IDs for groups). Pair
    /// with `--visibility-type group`.
    #[arg(long, group = "visibility_target", requires = "visibility_type")]
    pub visibility_id: Option<String>,
}

impl VisibilityArgs {
    /// The restriction the flags ask for on `item` (named in errors), or
    /// `None` when they ask for none. Clap guarantees a type comes with
    /// exactly one of a name or an ID; [`JiraVisibility::from_parts`] refuses
    /// a blank one and a role given by ID.
    pub fn into_visibility(self, item: &str) -> Result<Option<JiraVisibility>> {
        self.visibility_type
            .map(|ty| {
                JiraVisibility::from_parts(
                    item,
                    ty.into(),
                    self.visibility_value,
                    self.visibility_id,
                )
            })
            .transpose()
    }
}

/// The visibility flags of an edit: a new restriction, or
/// `--clear-visibility` to remove the current one.
#[derive(Args, Debug, Default)]
pub struct VisibilityEditArgs {
    /// The restriction to set.
    #[command(flatten)]
    pub restrict: VisibilityArgs,

    /// Removes the item's restriction, so everyone who can see the issue can
    /// see it.
    #[arg(
        long,
        conflicts_with_all = ["visibility_type", "visibility_value", "visibility_id"]
    )]
    pub clear_visibility: bool,
}

impl VisibilityEditArgs {
    /// The change the flags ask for on `item`, or `None` to keep the current
    /// restriction.
    pub fn into_change(self, item: &str) -> Result<Option<JiraVisibilityChange>> {
        if self.clear_visibility {
            return Ok(Some(JiraVisibilityChange::Remove));
        }
        Ok(self
            .restrict
            .into_visibility(item)?
            .map(JiraVisibilityChange::Restrict))
    }
}

/// Visibility restriction kind for the CLI.
#[derive(Copy, Clone, Debug, ValueEnum)]
pub enum CliVisibilityType {
    /// Restrict to a JIRA group.
    Group,
    /// Restrict to a project role.
    Role,
}

impl From<CliVisibilityType> for JiraVisibilityType {
    fn from(value: CliVisibilityType) -> Self {
        match value {
            CliVisibilityType::Group => Self::Group,
            CliVisibilityType::Role => Self::Role,
        }
    }
}

/// The help of `--visibility-type` on a command that writes `item`.
pub(crate) fn type_help(item: &str) -> impl FnOnce(Arg) -> Arg {
    let help = format!(
        "Restricts the {item} to a group or project role. Pair with `--visibility-value` or \
         `--visibility-id`"
    );
    move |arg| arg.help(help)
}

/// The help of `--clear-visibility` on a command that edits `item`.
pub(crate) fn clear_help(item: &str) -> impl FnOnce(Arg) -> Arg {
    let help = format!(
        "Removes the {item}'s restriction, so everyone who can see the issue can see it. \
         Conflicts with `--visibility-type`"
    );
    move |arg| arg.help(help)
}

/// An item whose restriction [`check_visibility_applied`] checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RestrictedItem {
    /// An issue comment, which people read.
    Comment,
    /// A worklog, which people see.
    Worklog,
}

impl RestrictedItem {
    /// The item's name, as the `jira <item> edit` and `delete` commands
    /// spell it.
    fn name(self) -> &'static str {
        match self {
            Self::Comment => "comment",
            Self::Worklog => "worklog",
        }
    }

    /// What people who may not see the item would otherwise do with it.
    fn verb(self) -> &'static str {
        match self {
            Self::Comment => "read",
            Self::Worklog => "see",
        }
    }
}

/// Checks that the restriction Jira reports on an item it just added or
/// updated (`applied`) is the `change` asked for; `done` says what Jira did
/// (`"added comment 10010 to PROJ-123"`).
///
/// A restriction asked for but missing leaves the item visible to everyone
/// who can see the issue, one other than asked for (compared with
/// [`JiraReportedVisibility::may_be`]) may show it to the wrong people, and
/// one asked to be removed but still there hides it from them; each is an
/// error. No change asked for always passes.
pub(crate) fn check_visibility_applied(
    item: RestrictedItem,
    done: &str,
    applied: Option<&JiraReportedVisibility>,
    change: Option<&JiraVisibilityChange>,
) -> Result<()> {
    let (name, verb) = (item.name(), item.verb());
    let fix = format!("Restrict it with `jira {name} edit` or remove it with `jira {name} delete`");
    match (change, applied) {
        (Some(JiraVisibilityChange::Restrict(requested)), None) => anyhow::bail!(
            "Jira {done} but did not restrict it to {requested}, so everyone who can see the \
             issue can {verb} it. {fix}"
        ),
        (Some(JiraVisibilityChange::Restrict(requested)), Some(applied))
            if !applied.may_be(requested) =>
        {
            anyhow::bail!(
                "Jira {done} but restricted it to {applied}, not {requested}, so people it was \
                 meant to be hidden from may {verb} it. {fix}"
            )
        }
        (Some(JiraVisibilityChange::Remove), Some(kept)) => {
            anyhow::bail!(
                "Jira {done} but kept its restriction to {kept}, so only they can {verb} it"
            )
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use clap::Parser;

    use super::*;
    use crate::atlassian::jira_types::JiraVisibilityTarget;

    /// A command with both groups, its help naming the item as the real
    /// commands do.
    #[derive(Parser, Debug)]
    #[command(
        mut_arg("visibility_type", type_help("widget")),
        mut_arg("clear_visibility", clear_help("widget"))
    )]
    struct Edit {
        #[command(flatten)]
        visibility: VisibilityEditArgs,
    }

    fn change(args: &[&str]) -> Result<Option<JiraVisibilityChange>> {
        let parsed = Edit::try_parse_from(std::iter::once("edit").chain(args.iter().copied()))?;
        parsed.visibility.into_change("widget")
    }

    #[test]
    fn no_flags_keep_the_restriction() {
        assert_eq!(change(&[]).unwrap(), None);
    }

    #[test]
    fn clear_visibility_removes_it() {
        assert_eq!(
            change(&["--clear-visibility"]).unwrap(),
            Some(JiraVisibilityChange::Remove)
        );
    }

    #[test]
    fn a_type_and_a_target_restrict_it() {
        let restricted = change(&["--visibility-type", "group", "--visibility-id", "0000"])
            .unwrap()
            .unwrap();
        assert_eq!(
            restricted,
            JiraVisibilityChange::Restrict(JiraVisibility {
                ty: JiraVisibilityType::Group,
                target: JiraVisibilityTarget::Id("0000".to_string()),
            })
        );
    }

    #[test]
    fn clear_visibility_conflicts_with_a_restriction() {
        for flag in [
            ["--visibility-type", "role"],
            ["--visibility-value", "Developers"],
            ["--visibility-id", "0000"],
        ] {
            let mut args = vec!["--clear-visibility"];
            args.extend(flag);
            let err = change(&args).unwrap_err().to_string();
            assert!(err.contains("cannot be used with"), "{err}");
        }
    }

    #[test]
    fn errors_name_the_item() {
        let err = change(&["--visibility-type", "role", "--visibility-value", ""])
            .unwrap_err()
            .to_string();
        assert_eq!(err, "the role to restrict the widget to is blank");
    }

    #[test]
    fn the_help_names_the_item() {
        use clap::CommandFactory;
        let help = Edit::command().render_help().to_string();
        assert!(
            help.contains("Restricts the widget to a group or project role"),
            "{help}"
        );
        assert!(help.contains("Removes the widget's restriction"), "{help}");
    }

    fn role(name: &str) -> JiraVisibility {
        JiraVisibility {
            ty: JiraVisibilityType::Role,
            target: JiraVisibilityTarget::Name(name.to_string()),
        }
    }

    fn reported_role(name: &str) -> JiraReportedVisibility {
        JiraReportedVisibility {
            ty: "role".to_string(),
            value: Some(name.to_string()),
            identifier: Some(name.to_string()),
        }
    }

    /// The check's verdict on a comment Jira reported with `applied` after
    /// `change` was asked for.
    fn check_comment(
        applied: Option<&JiraReportedVisibility>,
        change: Option<&JiraVisibilityChange>,
    ) -> Result<()> {
        check_visibility_applied(
            RestrictedItem::Comment,
            "updated comment 10010 on PROJ-1",
            applied,
            change,
        )
    }

    #[test]
    fn the_change_asked_for_passes() {
        let admins = reported_role("Administrators");
        let restrict = JiraVisibilityChange::Restrict(role("administrators"));
        let remove = JiraVisibilityChange::Remove;
        // No change asked for keeps whatever Jira reports.
        check_comment(None, None).unwrap();
        check_comment(Some(&admins), None).unwrap();
        // The change applied; names compare without regard to case.
        check_comment(Some(&admins), Some(&restrict)).unwrap();
        check_comment(None, Some(&remove)).unwrap();
    }

    #[test]
    fn a_restriction_jira_dropped_is_an_error() {
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        assert_eq!(
            check_comment(None, Some(&restrict))
                .unwrap_err()
                .to_string(),
            "Jira updated comment 10010 on PROJ-1 but did not restrict it to role \
             Administrators, so everyone who can see the issue can read it. Restrict it with \
             `jira comment edit` or remove it with `jira comment delete`"
        );
    }

    #[test]
    fn a_different_restriction_is_an_error() {
        let developers = reported_role("Developers");
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        assert_eq!(
            check_comment(Some(&developers), Some(&restrict))
                .unwrap_err()
                .to_string(),
            "Jira updated comment 10010 on PROJ-1 but restricted it to role Developers, not \
             role Administrators, so people it was meant to be hidden from may read it. \
             Restrict it with `jira comment edit` or remove it with `jira comment delete`"
        );
    }

    #[test]
    fn a_kept_restriction_is_an_error() {
        let admins = reported_role("Administrators");
        assert_eq!(
            check_comment(Some(&admins), Some(&JiraVisibilityChange::Remove))
                .unwrap_err()
                .to_string(),
            "Jira updated comment 10010 on PROJ-1 but kept its restriction to role \
             Administrators, so only they can read it"
        );
    }

    #[test]
    fn a_worklog_is_seen_and_fixed_with_the_worklog_commands() {
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        let err = check_visibility_applied(
            RestrictedItem::Worklog,
            "added worklog 10010 to PROJ-1",
            Some(&reported_role("Developers")),
            Some(&restrict),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            err,
            "Jira added worklog 10010 to PROJ-1 but restricted it to role Developers, not role \
             Administrators, so people it was meant to be hidden from may see it. Restrict it \
             with `jira worklog edit` or remove it with `jira worklog delete`"
        );
    }

    #[test]
    fn cli_visibility_type_maps_to_jira() {
        assert_eq!(
            JiraVisibilityType::from(CliVisibilityType::Group),
            JiraVisibilityType::Group
        );
        assert_eq!(
            JiraVisibilityType::from(CliVisibilityType::Role),
            JiraVisibilityType::Role
        );
    }
}
