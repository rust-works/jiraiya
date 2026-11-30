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

/// Who asked for a write: the CLI or an MCP client. Errors that say how to
/// fix what Jira did name the caller's own commands or tools, since an MCP
/// client cannot run a CLI command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Caller {
    /// The `jiraiya` CLI.
    Cli,
    /// A client of the `jiraiya-mcp` server. Only the MCP tools, built with
    /// the `mcp` feature, construct it.
    #[cfg_attr(not(feature = "mcp"), allow(dead_code))]
    Mcp,
}

impl Caller {
    /// `cli` for the CLI, `mcp` for an MCP client.
    pub(crate) fn either<'a>(self, cli: &'a str, mcp: &'a str) -> &'a str {
        match self {
            Self::Cli => cli,
            Self::Mcp => mcp,
        }
    }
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
    /// The item's name, as errors spell it.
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

    /// The command or tool that edits the item.
    fn edit(self, caller: Caller) -> &'static str {
        match self {
            Self::Comment => caller.either("`jira comment edit`", "`jira_comment_edit`"),
            Self::Worklog => caller.either("`jira worklog edit`", "`jira_worklog_update`"),
        }
    }

    /// The command or tool that deletes the item.
    fn delete(self, caller: Caller) -> &'static str {
        match self {
            Self::Comment => caller.either("`jira comment delete`", "`jira_comment_delete`"),
            Self::Worklog => caller.either("`jira worklog delete`", "`jira_worklog_delete`"),
        }
    }

    /// How to restrict the item, or delete it, after Jira dropped or changed
    /// the restriction asked for.
    fn restrict_hint(self, caller: Caller) -> String {
        let (edit, delete) = (self.edit(caller), self.delete(caller));
        let with = caller.either("", " (`visibility`)");
        format!("Restrict it with {edit}{with} or remove it with {delete}")
    }

    /// How to clear the item's restriction, or delete it, after Jira kept a
    /// restriction asked to be removed.
    fn clear_hint(self, caller: Caller) -> String {
        let (name, delete) = (self.name(), self.delete(caller));
        let edit = match caller {
            Caller::Cli => format!("`jira {name} edit --clear-visibility`"),
            Caller::Mcp => format!("{} (`clear_visibility: true`)", self.edit(caller)),
        };
        format!("Try clearing it again with {edit} or delete the {name} with {delete}")
    }
}

/// Checks that the restriction Jira reports on an item it just added or
/// updated (`applied`) is the `change` asked for; `done` says what Jira did
/// (`"added comment 10010 to PROJ-123"`), and `caller` says whose commands
/// or tools the error names as the fix.
///
/// A restriction asked for but missing leaves the item visible to everyone
/// who can see the issue, one other than asked for (compared with
/// [`JiraReportedVisibility::may_be`]) may show it to the wrong people, and
/// one asked to be removed but still there hides it from them; each is an
/// error. No change asked for always passes.
pub(crate) fn check_visibility_applied(
    item: RestrictedItem,
    caller: Caller,
    done: &str,
    applied: Option<&JiraReportedVisibility>,
    change: Option<&JiraVisibilityChange>,
) -> Result<()> {
    let verb = item.verb();
    match (change, applied) {
        (Some(JiraVisibilityChange::Restrict(requested)), None) => anyhow::bail!(
            "Jira {done} but did not restrict it to {requested}, so everyone who can see the \
             issue can {verb} it. {fix}",
            fix = item.restrict_hint(caller)
        ),
        (Some(JiraVisibilityChange::Restrict(requested)), Some(applied))
            if !applied.may_be(requested) =>
        {
            anyhow::bail!(
                "Jira {done} but restricted it to {applied}, not {requested}, so people it was \
                 meant to be hidden from may {verb} it. {fix}",
                fix = item.restrict_hint(caller)
            )
        }
        (Some(JiraVisibilityChange::Remove), Some(kept)) => {
            anyhow::bail!(
                "Jira {done} but kept its restriction to {kept}, so only they can {verb} it. \
                 {fix}",
                fix = item.clear_hint(caller)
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
            Caller::Cli,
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
             Administrators, so only they can read it. Try clearing it again with `jira comment \
             edit --clear-visibility` or delete the comment with `jira comment delete`"
        );
    }

    /// The check's error for `item`, written for `caller`, after Jira
    /// applied `applied` instead of `change`.
    fn mismatch(
        item: RestrictedItem,
        caller: Caller,
        applied: Option<&JiraReportedVisibility>,
        change: &JiraVisibilityChange,
    ) -> String {
        check_visibility_applied(item, caller, "updated it", applied, Some(change))
            .unwrap_err()
            .to_string()
    }

    #[test]
    fn a_worklog_is_seen_and_fixed_with_the_worklog_commands() {
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        let err = check_visibility_applied(
            RestrictedItem::Worklog,
            Caller::Cli,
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
        assert!(mismatch(
            RestrictedItem::Worklog,
            Caller::Cli,
            Some(&reported_role("Developers")),
            &JiraVisibilityChange::Remove
        )
        .ends_with(
            "so only they can see it. Try clearing it again with `jira worklog edit \
                 --clear-visibility` or delete the worklog with `jira worklog delete`"
        ));
    }

    #[test]
    fn mcp_callers_are_pointed_at_the_comment_tools() {
        let developers = reported_role("Developers");
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        let fix = "Restrict it with `jira_comment_edit` (`visibility`) or remove it with \
                   `jira_comment_delete`";
        for applied in [None, Some(&developers)] {
            let err = mismatch(RestrictedItem::Comment, Caller::Mcp, applied, &restrict);
            assert!(err.ends_with(&format!("read it. {fix}")), "{err}");
        }
        assert_eq!(
            mismatch(
                RestrictedItem::Comment,
                Caller::Mcp,
                Some(&developers),
                &JiraVisibilityChange::Remove
            ),
            "Jira updated it but kept its restriction to role Developers, so only they can read \
             it. Try clearing it again with `jira_comment_edit` (`clear_visibility: true`) or \
             delete the comment with `jira_comment_delete`"
        );
    }

    #[test]
    fn mcp_callers_are_pointed_at_the_worklog_tools() {
        let developers = reported_role("Developers");
        let restrict = JiraVisibilityChange::Restrict(role("Administrators"));
        let fix = "Restrict it with `jira_worklog_update` (`visibility`) or remove it with \
                   `jira_worklog_delete`";
        for applied in [None, Some(&developers)] {
            let err = mismatch(RestrictedItem::Worklog, Caller::Mcp, applied, &restrict);
            assert!(err.ends_with(&format!("see it. {fix}")), "{err}");
        }
        assert_eq!(
            mismatch(
                RestrictedItem::Worklog,
                Caller::Mcp,
                Some(&developers),
                &JiraVisibilityChange::Remove
            ),
            "Jira updated it but kept its restriction to role Developers, so only they can see \
             it. Try clearing it again with `jira_worklog_update` (`clear_visibility: true`) or \
             delete the worklog with `jira_worklog_delete`"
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
