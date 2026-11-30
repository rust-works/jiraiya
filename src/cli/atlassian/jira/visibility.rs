//! The visibility flags shared by the commands that write a comment or a
//! worklog: one argument group, the same rules for every item.
//!
//! The flags' help names the item through [`type_help`] and [`clear_help`],
//! applied with `#[command(mut_arg(..))]` on each command, so a command's help
//! says "Restricts the comment" or "Restricts the worklog" while the group and
//! its checks stay in one place.

use anyhow::Result;
use clap::{Arg, Args, ValueEnum};

use crate::atlassian::jira_types::{JiraVisibility, JiraVisibilityChange, JiraVisibilityType};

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
