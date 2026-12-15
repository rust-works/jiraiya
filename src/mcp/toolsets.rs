//! Which of the server's tools a session sees and can call
//! (rust-works/jiraiya#441): read-only mode, toolsets, and allow and deny
//! lists of tool names.
//!
//! The selection is read once, at startup, from the `JIRAIYA_MCP_*`
//! variables and the `mcp` section of `settings.json`
//! ([`ToolSelection::resolve`]). [`JiraiyaServer::with_tool_selection`]
//! removes every tool it hides from the router, so a hidden tool is neither
//! listed nor dispatched, and keeps the reason each one is hidden so a call to
//! it is refused with that reason ([`ToolAccess::refusal`]) instead of being
//! answered as an unknown tool.
//!
//! [`JiraiyaServer::with_tool_selection`]: super::server::JiraiyaServer::with_tool_selection

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::{OsStr, OsString};

use anyhow::{bail, Result};
use serde::Serialize;

use crate::utils::env::EnvSource;
use crate::utils::settings::{selection_key_meant_by, McpSettings};

/// Turns read-only mode on or off; overrides `mcp.read_only`.
pub const READ_ONLY_ENV: &str = "JIRAIYA_MCP_READ_ONLY";
/// Comma-separated toolsets to expose; overrides `mcp.toolsets`.
pub const TOOLSETS_ENV: &str = "JIRAIYA_MCP_TOOLSETS";
/// Comma-separated tools to expose; overrides `mcp.enabled_tools`.
pub const ENABLED_TOOLS_ENV: &str = "JIRAIYA_MCP_ENABLED_TOOLS";
/// Comma-separated tools to hide; overrides `mcp.disabled_tools`.
pub const DISABLED_TOOLS_ENV: &str = "JIRAIYA_MCP_DISABLED_TOOLS";
/// The variables that choose which tools the server exposes.
const SELECTION_ENVS: [&str; 4] = [
    READ_ONLY_ENV,
    TOOLSETS_ENV,
    ENABLED_TOOLS_ENV,
    DISABLED_TOOLS_ENV,
];

/// A named group of tools that can be exposed together.
#[derive(Debug, Clone, Copy)]
pub struct Toolset {
    /// The name the `toolsets` setting selects it by.
    pub name: &'static str,
    /// What its tools do, for the docs and error messages.
    pub description: &'static str,
    /// Its tools, by name.
    pub tools: &'static [&'static str],
}

/// The toolsets that group the tools of one family.
///
/// Every tool the server registers is in at least one; a test enforces it,
/// so a new tool must be added here. The umbrella toolsets in [`UMBRELLAS`]
/// are made of these.
pub const TOOLSETS: &[Toolset] = &[
    Toolset {
        name: "jira-core",
        description: "Read, search, create, write, edit, assign, transition, comment on, label and delete issues",
        tools: &[
            "jira_read",
            "jira_read_to_file",
            "jira_read_many",
            "jira_search",
            "jira_pick",
            "jira_create",
            "jira_clone",
            "jira_write",
            "jira_patch",
            "jira_edit",
            "jira_edit_meta",
            "jira_transition",
            "jira_transition_list",
            "jira_comment",
            "jira_comment_read",
            "jira_comment_edit",
            "jira_comment_patch",
            "jira_comment_delete",
            "jira_delete",
            "jira_changelog",
            "jira_changelog_many",
            "jira_time_in_status",
            "jira_dev",
            "jira_label_list",
            "jira_label_add",
            "jira_label_remove",
            "jira_notify",
            "jira_assign",
            "jira_permissions",
        ],
    },
    Toolset {
        name: "jira-jql",
        description: "Check JQL queries and look up their fields, functions and values",
        tools: &[
            "jira_jql_check",
            "jira_jql_fields",
            "jira_jql_functions",
            "jira_jql_suggest",
        ],
    },
    Toolset {
        name: "jira-properties",
        description: "Entity properties on issues, projects, comments and users",
        tools: &[
            "jira_property_list",
            "jira_property_get",
            "jira_property_set",
            "jira_property_delete",
        ],
    },
    Toolset {
        name: "jira-users",
        description: "Find Jira users, groups and who can be assigned",
        tools: &[
            "jira_user_search",
            "jira_user_get",
            "jira_user_assignable",
            "jira_group_search",
            "jira_group_members",
        ],
    },
    Toolset {
        name: "jira-agile",
        description: "Boards, epics, sprints, the backlog and ranking",
        tools: &[
            "jira_board_list",
            "jira_board_issues",
            "jira_board_backlog",
            "jira_board_config",
            "jira_board_compare",
            "jira_board_epics",
            "jira_board_add",
            "jira_board_create",
            "jira_board_delete",
            "jira_board_quick_filters",
            "jira_board_versions",
            "jira_board_projects",
            "jira_epic_progress",
            "jira_backlog_add",
            "jira_issue_rank",
            "jira_sprint_read",
            "jira_sprint_list",
            "jira_sprint_issues",
            "jira_sprint_add",
            "jira_sprint_create",
            "jira_sprint_update",
            "jira_sprint_delete",
            "jira_sprint_close",
            "jira_sprint_swap",
            "jira_sprint_report",
        ],
    },
    Toolset {
        name: "jira-forms",
        description: "Forms (Jira Forms, ProForma) on issues",
        tools: &[
            "jira_form_list",
            "jira_form_get",
            "jira_form_answer",
            "jira_form_submit",
            "jira_form_reopen",
        ],
    },
    Toolset {
        name: "jira-links",
        description: "Issue links, remote links and parents",
        tools: &[
            "jira_link_list",
            "jira_link_types",
            "jira_link_create",
            "jira_link_remove",
            "jira_link_parent",
            "jira_link_remote_list",
            "jira_link_remote_create",
            "jira_link_remote_delete",
            "jira_link_confluence",
        ],
    },
    Toolset {
        name: "jira-attachments",
        description: "Issue attachments",
        tools: &[
            "jira_attachment_list",
            "jira_attachment_download",
            "jira_attachment_images",
            "jira_attachment_upload",
            "jira_attachment_delete",
        ],
    },
    Toolset {
        name: "jira-worklogs",
        description: "Work logged on issues",
        tools: &[
            "jira_worklog_list",
            "jira_worklog_timesheet",
            "jira_worklog_add",
            "jira_worklog_update",
            "jira_worklog_delete",
        ],
    },
    Toolset {
        name: "jira-watchers",
        description: "Issue watchers and votes",
        tools: &[
            "jira_watcher_list",
            "jira_watcher_add",
            "jira_watcher_remove",
            "jira_vote_list",
            "jira_vote_add",
            "jira_vote_remove",
        ],
    },
    Toolset {
        name: "jira-projects",
        description: "Projects, roles, schemes, workflows, screens, issue types, statuses, fields, field contexts and schemes, priorities and resolutions",
        tools: &[
            "jira_project_list",
            "jira_project_read",
            "jira_project_issue_types",
            "jira_project_statuses",
            "jira_project_create_meta",
            "jira_project_roles",
            "jira_project_role_get",
            "jira_priority_list",
            "jira_resolution_list",
            "jira_field_list",
            "jira_field_options",
            "jira_field_context_list",
            "jira_field_scheme_list",
            "jira_field_scheme_get",
            "jira_workflow_list",
            "jira_workflow_get",
            "jira_workflow_export",
            "jira_workflow_export_to_file",
            "jira_workflow_capabilities",
            "jira_screen_list",
            "jira_screen_get",
            "jira_screen_available_fields",
            "jira_screen_scheme_list",
            "jira_issue_type_screen_scheme_list",
            "jira_issue_type_screen_scheme_get",
            "jira_project_schemes",
            "jira_workflow_scheme_list",
            "jira_workflow_scheme_get",
        ],
    },
    Toolset {
        name: "jira-admin",
        description: "Project create, update, delete, archive and restore; issue archiving and export; versions and components; writing workflows, screens and their schemes; custom fields, their contexts and options, and field schemes",
        tools: &[
            "jira_version_list",
            "jira_version_get",
            "jira_version_related_work",
            "jira_version_release_notes",
            "jira_version_create",
            "jira_version_edit",
            "jira_version_rename",
            "jira_version_release",
            "jira_version_unrelease",
            "jira_version_archive",
            "jira_version_unarchive",
            "jira_version_merge",
            "jira_version_delete",
            "jira_component_list",
            "jira_component_create",
            "jira_component_update",
            "jira_component_delete",
            "jira_project_create",
            "jira_project_update",
            "jira_project_delete",
            "jira_project_restore",
            "jira_workflow_copy",
            "jira_workflow_create",
            "jira_workflow_update",
            "jira_workflow_validate",
            "jira_workflow_delete",
            "jira_screen_create",
            "jira_screen_copy",
            "jira_screen_update",
            "jira_screen_delete",
            "jira_screen_tab_add",
            "jira_screen_tab_rename",
            "jira_screen_tab_move",
            "jira_screen_tab_delete",
            "jira_screen_field_add",
            "jira_screen_field_remove",
            "jira_screen_field_move",
            "jira_screen_scheme_create",
            "jira_screen_scheme_update",
            "jira_screen_scheme_delete",
            "jira_issue_type_screen_scheme_create",
            "jira_issue_type_screen_scheme_update",
            "jira_issue_type_screen_scheme_set_default",
            "jira_issue_type_screen_scheme_map",
            "jira_issue_type_screen_scheme_unmap",
            "jira_issue_type_screen_scheme_delete",
            "jira_issue_type_screen_scheme_assign",
            "jira_project_archive",
            "jira_archive",
            "jira_unarchive",
            "jira_archive_status",
            "jira_export_archived",
            "jira_workflow_scheme_create",
            "jira_workflow_scheme_update",
            "jira_workflow_scheme_delete",
            "jira_workflow_scheme_assign",
            "jira_field_list",
            "jira_field_options",
            "jira_field_context_list",
            "jira_field_scheme_list",
            "jira_field_scheme_get",
            "jira_field_create",
            "jira_field_update",
            "jira_field_trash",
            "jira_field_restore",
            "jira_field_context_create",
            "jira_field_context_update",
            "jira_field_context_delete",
            "jira_field_context_add_project",
            "jira_field_context_remove_project",
            "jira_field_option_add",
            "jira_field_option_update",
            "jira_field_option_delete",
            "jira_field_associate",
            "jira_field_scheme_clone",
            "jira_field_scheme_assign",
            "jira_field_scheme_set",
            "jira_field_scheme_remove_field",
        ],
    },
    Toolset {
        name: "jira-filters",
        description: "Saved filters and their sharing",
        tools: &[
            "jira_filter_list",
            "jira_filter_get",
            "jira_filter_create",
            "jira_filter_update",
            "jira_filter_delete",
            "jira_filter_favourite",
            "jira_filter_share_list",
            "jira_filter_share_add",
            "jira_filter_share_remove",
            "jira_filter_share_default",
        ],
    },
    Toolset {
        name: "jira-dashboards",
        description: "Dashboards and their gadgets",
        tools: &[
            "jira_dashboard_list",
            "jira_dashboard_get",
            "jira_dashboard_gadgets",
        ],
    },
    Toolset {
        name: "jira-bulk",
        description: "Create, move, transition, edit, watch and delete many issues at once",
        tools: &[
            "jira_bulk_create",
            "jira_move",
            "jira_bulk_transition",
            "jira_bulk_transition_list",
            "jira_bulk_edit",
            "jira_bulk_fields",
            "jira_bulk_delete",
            "jira_bulk_watch",
            "jira_bulk_unwatch",
            "jira_bulk_status",
        ],
    },
    Toolset {
        name: "confluence-pages",
        description: "Read, search, create, write, move, copy, publish, archive, restore and delete pages, their statuses and their versions",
        tools: &[
            "confluence_read",
            "confluence_read_to_file",
            "confluence_search",
            "confluence_create",
            "confluence_write",
            "confluence_patch",
            "confluence_delete",
            "confluence_publish",
            "confluence_restore",
            "confluence_set_owner",
            "confluence_move",
            "confluence_copy",
            "confluence_long_task_status",
            "confluence_archive",
            "confluence_status_get",
            "confluence_status_list",
            "confluence_status_set",
            "confluence_status_clear",
            "confluence_children",
            "confluence_history",
            "confluence_compare",
            "confluence_compare_section",
            "confluence_download",
            "confluence_push",
        ],
    },
    Toolset {
        name: "confluence-blogs",
        description: "Blog posts",
        tools: &[
            "confluence_blog_list",
            "confluence_blog_read",
            "confluence_blog_read_to_file",
            "confluence_blog_create",
            "confluence_blog_write",
            "confluence_blog_patch",
            "confluence_blog_delete",
            "confluence_blog_publish",
            "confluence_blog_restore",
        ],
    },
    Toolset {
        name: "confluence-comments",
        description: "Footer and inline comments",
        tools: &[
            "confluence_comment_list",
            "confluence_comment_replies",
            "confluence_comment_audit",
            "confluence_comment_add",
            "confluence_comment_add_inline",
            "confluence_comment_reply",
            "confluence_comment_edit",
            "confluence_comment_reanchor",
            "confluence_comment_resolve",
            "confluence_comment_reopen",
            "confluence_comment_delete",
        ],
    },
    Toolset {
        name: "confluence-labels",
        description: "Page and blog post labels",
        tools: &[
            "confluence_label_list",
            "confluence_label_add",
            "confluence_label_remove",
        ],
    },
    Toolset {
        name: "confluence-attachments",
        description: "Page and blog post attachments",
        tools: &[
            "confluence_attachment_list",
            "confluence_attachment_download",
            "confluence_attachment_upload",
            "confluence_attachment_update",
            "confluence_attachment_delete",
            "confluence_attachment_restore",
        ],
    },
    Toolset {
        name: "confluence-folders",
        description: "Folders",
        tools: &[
            "confluence_folder_get",
            "confluence_folder_create",
            "confluence_folder_delete",
            "confluence_folder_restore",
        ],
    },
    Toolset {
        name: "confluence-whiteboards",
        description: "Whiteboards",
        tools: &[
            "confluence_whiteboard_create",
            "confluence_whiteboard_get",
            "confluence_whiteboard_delete",
        ],
    },
    Toolset {
        name: "confluence-databases",
        description: "Databases",
        tools: &[
            "confluence_database_create",
            "confluence_database_get",
            "confluence_database_delete",
        ],
    },
    Toolset {
        name: "confluence-smart-links",
        description: "Smart Links (embeds) in the content tree",
        tools: &[
            "confluence_smart_link_create",
            "confluence_smart_link_get",
            "confluence_smart_link_delete",
        ],
    },
    Toolset {
        name: "confluence-spaces",
        description: "Spaces and their pages",
        tools: &[
            "confluence_space_list",
            "confluence_space_get",
            "confluence_space_pages",
            "confluence_space_create",
            "confluence_space_update",
            "confluence_space_delete",
        ],
    },
    Toolset {
        name: "confluence-users",
        description: "Find Confluence users and groups",
        tools: &[
            "confluence_user_search",
            "confluence_user_get",
            "confluence_group_search",
        ],
    },
    Toolset {
        name: "confluence-tasks",
        description: "Inline tasks",
        tools: &[
            "confluence_task_list",
            "confluence_task_get",
            "confluence_task_update",
        ],
    },
    Toolset {
        name: "confluence-watchers",
        description: "Page and space watching",
        tools: &[
            "confluence_watcher_list",
            "confluence_watcher_status",
            "confluence_watcher_add",
            "confluence_watcher_remove",
        ],
    },
    Toolset {
        name: "confluence-restrictions",
        description: "Page view and edit restrictions, general access, specific access and permitted operations",
        tools: &[
            "confluence_restriction_get",
            "confluence_restriction_grant",
            "confluence_restriction_revoke",
            "confluence_access_get",
            "confluence_access_set",
            "confluence_access_grant",
            "confluence_access_revoke",
            "confluence_permissions",
        ],
    },
    Toolset {
        name: "confluence-bulk",
        description: "One change to every page a CQL query matches",
        tools: &[
            "confluence_bulk_label_add",
            "confluence_bulk_label_remove",
            "confluence_bulk_move",
            "confluence_bulk_delete",
            "confluence_bulk_restrict",
            "confluence_bulk_watch",
            "confluence_bulk_unwatch",
        ],
    },
    Toolset {
        name: "confluence-analytics",
        description: "Page view counts, likes, and finding stale pages",
        tools: &["confluence_views", "confluence_likes", "confluence_stale_pages"],
    },
    Toolset {
        name: "confluence-templates",
        description: "Page templates",
        tools: &[
            "confluence_template_list",
            "confluence_template_read",
            "confluence_template_create",
            "confluence_template_update",
            "confluence_template_delete",
        ],
    },
    Toolset {
        name: "confluence-properties",
        description: "Content and space properties on pages, blog posts, comments and spaces",
        tools: &[
            "confluence_property_list",
            "confluence_property_get",
            "confluence_property_set",
            "confluence_property_delete",
        ],
    },
    Toolset {
        name: "atlassian",
        description: "Cross-product search and activity reports, offline JFM and ADF conversion, and the credential status",
        tools: &[
            "atlassian_search",
            "atlassian_activity",
            "atlassian_convert",
            "atlassian_auth_status",
        ],
    },
    Toolset {
        name: "log",
        description: "Search the local request log",
        tools: &["log_search"],
    },
];

/// The umbrella toolsets: each is every toolset in [`TOOLSETS`] whose name
/// starts with its name and a hyphen, so `jira` is every `jira-*` toolset.
pub const UMBRELLAS: &[(&str, &str)] = &[
    ("jira", "Every Jira toolset"),
    ("confluence", "Every Confluence toolset"),
];

/// The tools of the toolset `name`, an umbrella or one of [`TOOLSETS`];
/// `None` for a name that is neither. A tool may be in several toolsets; an
/// umbrella lists it once.
#[must_use]
pub fn toolset_tools(name: &str) -> Option<Vec<&'static str>> {
    if let Some(toolset) = TOOLSETS.iter().find(|toolset| toolset.name == name) {
        return Some(toolset.tools.to_vec());
    }
    if UMBRELLAS.iter().any(|(umbrella, _)| *umbrella == name) {
        let prefix = format!("{name}-");
        let mut seen = BTreeSet::new();
        return Some(
            TOOLSETS
                .iter()
                .filter(|toolset| toolset.name.starts_with(&prefix))
                .flat_map(|toolset| toolset.tools.iter().copied())
                .filter(|tool| seen.insert(*tool))
                .collect(),
        );
    }
    None
}

/// Every toolset name, umbrellas first, for an error message.
fn toolset_names() -> Vec<&'static str> {
    UMBRELLAS
        .iter()
        .map(|(name, _)| *name)
        .chain(TOOLSETS.iter().map(|toolset| toolset.name))
        .collect()
}

/// Which tools the server exposes: the configuration of read-only mode,
/// toolsets, and the allow and deny lists, as [`ToolSelection::resolve`]
/// reads it. The default selects every tool.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ToolSelection {
    /// Expose only the tools annotated `readOnlyHint: true`.
    pub read_only: bool,
    /// Toolsets to expose; `None` when not configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub toolsets: Option<Vec<String>>,
    /// Tools to expose in addition to the toolsets; `None` when not
    /// configured.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled_tools: Option<Vec<String>>,
    /// Tools to hide.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub disabled_tools: Vec<String>,
}

/// Why a tool is hidden. A tool can be hidden for more than one reason.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Hidden {
    /// It is named by `disabled_tools`.
    pub disabled: bool,
    /// Toolsets or enabled tools are configured and do not include it.
    pub not_selected: bool,
    /// Read-only mode is on and it is not annotated read-only.
    pub not_read_only: bool,
}

impl ToolSelection {
    /// Reads the selection from the `JIRAIYA_MCP_*` variables in `env` and
    /// the `mcp` section of `settings.json`. A variable that is set and not
    /// blank overrides the setting. A list is comma-separated; one that is
    /// given but empty selects nothing.
    ///
    /// # Errors
    ///
    /// When `JIRAIYA_MCP_READ_ONLY` is not a boolean, or the `mcp` section
    /// has a key that looks like a misspelt selection key (such as
    /// `readonly`), which would otherwise leave every tool exposed. Names are
    /// checked against the tools by [`Self::hidden_tools`].
    pub fn resolve(env: &impl EnvSource, settings: &McpSettings) -> Result<Self> {
        let read_only = match non_blank(env, READ_ONLY_ENV) {
            Some(value) => parse_bool(READ_ONLY_ENV, &value)?,
            None => settings.read_only.unwrap_or(false),
        };
        let list = |key: &str, setting: Option<&Vec<String>>| {
            let values: Vec<String> = match non_blank(env, key) {
                Some(value) => value.split(',').map(str::to_string).collect(),
                None => setting?.clone(),
            };
            Some(
                values
                    .iter()
                    .map(|value| value.trim())
                    .filter(|value| !value.is_empty())
                    .map(str::to_string)
                    .collect(),
            )
        };
        for key in settings.other.keys() {
            if let Some(meant) = selection_key_meant_by(key) {
                bail!(
                    "settings.json mcp.{key} is not a setting; did you mean mcp.{meant}? \
                     (rust-works/jiraiya#441)"
                );
            }
        }
        Ok(Self {
            read_only,
            toolsets: list(TOOLSETS_ENV, settings.toolsets.as_ref()),
            enabled_tools: list(ENABLED_TOOLS_ENV, settings.enabled_tools.as_ref()),
            disabled_tools: list(DISABLED_TOOLS_ENV, settings.disabled_tools.as_ref())
                .unwrap_or_default(),
        })
    }

    /// Whether this selects every tool: nothing is configured.
    #[must_use]
    pub fn is_default(&self) -> bool {
        *self == Self::default()
    }

    /// The tools this selection hides, among `tools` (each tool's name and
    /// whether it is annotated read-only), with why.
    ///
    /// # Errors
    ///
    /// When a toolset or tool name it lists is not one of them, so a typo
    /// cannot leave a tool exposed that was meant to be hidden.
    pub fn hidden_tools(&self, tools: &[(String, bool)]) -> Result<BTreeMap<String, Hidden>> {
        let known: BTreeSet<&str> = tools.iter().map(|(name, _)| name.as_str()).collect();
        let check_tools = |key: &str, names: &[String]| -> Result<()> {
            let unknown: Vec<&str> = names
                .iter()
                .map(String::as_str)
                .filter(|name| !known.contains(name))
                .collect();
            if !unknown.is_empty() {
                bail!(
                    "{key} names unknown tools: {}; see the tools/list of a server \
                     without a tool selection, or docs/mcp.md",
                    unknown.join(", ")
                );
            }
            Ok(())
        };

        let mut selected: Option<BTreeSet<&str>> = None;
        if let Some(toolsets) = &self.toolsets {
            let unknown: Vec<&str> = toolsets
                .iter()
                .map(String::as_str)
                .filter(|name| toolset_tools(name).is_none())
                .collect();
            if !unknown.is_empty() {
                bail!(
                    "{TOOLSETS_ENV} / mcp.toolsets names unknown toolsets: {}; the toolsets are {}",
                    unknown.join(", "),
                    toolset_names().join(", ")
                );
            }
            let members = selected.get_or_insert_with(BTreeSet::new);
            for name in toolsets {
                members.extend(toolset_tools(name).unwrap_or_default());
            }
        }
        if let Some(enabled) = &self.enabled_tools {
            check_tools(&format!("{ENABLED_TOOLS_ENV} / mcp.enabled_tools"), enabled)?;
            selected
                .get_or_insert_with(BTreeSet::new)
                .extend(enabled.iter().map(String::as_str));
        }
        check_tools(
            &format!("{DISABLED_TOOLS_ENV} / mcp.disabled_tools"),
            &self.disabled_tools,
        )?;

        Ok(tools
            .iter()
            .filter_map(|(name, read_only)| {
                let hidden = Hidden {
                    disabled: self.disabled_tools.contains(name),
                    not_selected: selected
                        .as_ref()
                        .is_some_and(|selected| !selected.contains(name.as_str())),
                    not_read_only: self.read_only && !read_only,
                };
                (hidden != Hidden::default()).then(|| (name.clone(), hidden))
            })
            .collect())
    }
}

/// Refuses a variable meant to select tools that would not be read.
///
/// `variables` is the server's environment, as `(name, value)` pairs.
/// [`ToolSelection::resolve`] sees nothing of such a variable, which would
/// leave exposed a tool it was meant to hide (rust-works/jiraiya#588). A blank
/// variable counts as unset. Any other `JIRAIYA_MCP_*` variable that does not
/// look like a selection variable is ignored.
///
/// # Errors
///
/// When a variable is a misspelling of a selection variable, matched as a
/// misspelt `mcp` key is; is the `_FILE`, `_COMMAND` or `_ENV` form of one,
/// which only the credentials have; or is a selection variable whose value is
/// not UTF-8, which would read as unset.
pub fn check_selection_variables(
    variables: impl IntoIterator<Item = (OsString, OsString)>,
) -> Result<()> {
    variables
        .into_iter()
        .try_for_each(|(name, value)| check_selection_variable(&name, &value))
        .map_err(|e| e.context("Invalid MCP tool selection"))
}

/// [`check_selection_variables`] for one variable. No error repeats a value.
fn check_selection_variable(name: &OsStr, value: &OsStr) -> Result<()> {
    // A name that is not UTF-8 is no spelling of a selection variable.
    let Some(name) = name.to_str() else {
        return Ok(());
    };
    let upper = name.to_ascii_uppercase();
    let Some(suffix) = upper.strip_prefix("JIRAIYA_MCP_") else {
        return Ok(());
    };
    if value.to_str().is_some_and(|value| value.trim().is_empty()) {
        return Ok(());
    }
    // Windows reads a variable whatever its case.
    let read = SELECTION_ENVS
        .iter()
        .any(|known| *known == name || (cfg!(windows) && known.eq_ignore_ascii_case(name)));
    if read {
        if value.to_str().is_none() {
            bail!("{name} is not valid UTF-8");
        }
        return Ok(());
    }
    let key = ["_FILE", "_COMMAND", "_ENV"]
        .iter()
        .find_map(|companion| suffix.strip_suffix(companion))
        .unwrap_or(suffix);
    if let Some(meant) = selection_key_meant_by(key) {
        bail!(
            "{name} is not a variable the server reads; did you mean JIRAIYA_MCP_{}? \
             (rust-works/jiraiya#588)",
            meant.to_ascii_uppercase()
        );
    }
    Ok(())
}

/// `key`'s value in `env`, unless it is unset or blank.
fn non_blank(env: &impl EnvSource, key: &str) -> Option<String> {
    env.var(key).filter(|value| !value.trim().is_empty())
}

/// Parses a boolean variable: `1`, `true` or `yes` and `0`, `false` or `no`,
/// in any case. Anything else is an error rather than `false`, so a typo
/// cannot turn read-only mode off.
fn parse_bool(key: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => bail!("{key}={value:?} is not a boolean (expected 1/true/yes or 0/false/no)"),
    }
}

/// The selection a server was built with and the tools it hides, shared by
/// every clone of the server.
#[derive(Debug, Clone, Default)]
pub struct ToolAccess {
    /// The configuration the server was built with.
    pub selection: ToolSelection,
    /// The tools it hides, with why.
    pub hidden: BTreeMap<String, Hidden>,
    /// How many tools the server has before any is hidden.
    pub total: usize,
}

/// The selection as `atlassian_auth_status` reports it: the configuration
/// and how many of the tools it exposes.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct ToolSelectionStatus {
    /// The configuration.
    #[serde(flatten)]
    pub selection: ToolSelection,
    /// How many tools the server lists.
    pub exposed: usize,
    /// How many tools it has.
    pub total: usize,
}

impl ToolAccess {
    /// Why a call to `tool` is refused: `None` unless the selection hides it.
    #[must_use]
    pub fn refusal(&self, tool: &str) -> Option<String> {
        let hidden = self.hidden.get(tool)?;
        let mut reasons = Vec::new();
        if hidden.disabled {
            reasons.push(format!(
                "it is disabled ({DISABLED_TOOLS_ENV} / mcp.disabled_tools)"
            ));
        }
        if hidden.not_selected {
            let mut chosen = Vec::new();
            if let Some(toolsets) = &self.selection.toolsets {
                chosen.push(format!("toolsets {}", toolsets.join(", ")));
            }
            if let Some(enabled) = &self.selection.enabled_tools {
                chosen.push(format!("enabled tools {}", enabled.join(", ")));
            }
            reasons.push(format!(
                "it is not among the selected {} ({TOOLSETS_ENV}, {ENABLED_TOOLS_ENV} / \
                 mcp.toolsets, mcp.enabled_tools)",
                chosen.join(" or ")
            ));
        }
        if hidden.not_read_only {
            reasons.push(format!(
                "the server is in read-only mode ({READ_ONLY_ENV} / mcp.read_only), which \
                 exposes only read-only tools"
            ));
        }
        Some(format!(
            "tool \"{tool}\" is not available on this server: {}",
            reasons.join("; and ")
        ))
    }

    /// Why a read of the resource `uri` is refused: `None` unless it is a
    /// `jira://` or `confluence://` resource and the selection hides the tool
    /// it stands in for: `jira_read`, `confluence_read`, or
    /// `confluence_blog_read` for a blog post. Without that, a server that
    /// hides every Jira tool could still read an issue.
    #[must_use]
    pub fn resource_refusal(&self, uri: &str) -> Option<String> {
        let tool = if uri.starts_with("jira://") {
            "jira_read"
        } else if uri.starts_with("confluence://blogpost/") {
            "confluence_blog_read"
        } else if uri.starts_with("confluence://") {
            "confluence_read"
        } else {
            return None;
        };
        let refusal = self.refusal(tool)?;
        Some(format!(
            "resource \"{uri}\" is not available on this server, as {tool} is not. {refusal}"
        ))
    }

    /// The selection and the tool counts, for `atlassian_auth_status`;
    /// `None` when nothing is configured, so its output is as before.
    #[must_use]
    pub fn status(&self) -> Option<ToolSelectionStatus> {
        (!self.selection.is_default()).then(|| ToolSelectionStatus {
            selection: self.selection.clone(),
            exposed: self.total - self.hidden.len(),
            total: self.total,
        })
    }

    /// A sentence on the selection for the server's instructions; `None`
    /// when nothing is configured.
    #[must_use]
    pub fn instructions(&self) -> Option<String> {
        let status = self.status()?;
        let mut parts = Vec::new();
        if status.selection.read_only {
            parts.push("read-only mode".to_string());
        }
        if let Some(toolsets) = &status.selection.toolsets {
            parts.push(if toolsets.is_empty() {
                "no toolsets".to_string()
            } else {
                format!("toolsets {}", toolsets.join(", "))
            });
        }
        // Counts, not names: the instructions reach every session, and the
        // lists can be long. `atlassian_auth_status` gives the names.
        if let Some(enabled) = &status.selection.enabled_tools {
            parts.push(format!("enabled tools: {}", enabled.len()));
        }
        if !status.selection.disabled_tools.is_empty() {
            parts.push(format!(
                "disabled tools: {}",
                status.selection.disabled_tools.len()
            ));
        }
        Some(format!(
            "This server exposes {} of its {} tools ({}); a call to any other is refused.",
            status.exposed,
            status.total,
            parts.join("; ")
        ))
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_string()).collect()
    }

    /// A small stand-in for the router's tools: (name, read-only).
    fn tools() -> Vec<(String, bool)> {
        [
            ("jira_read", true),
            ("jira_create", false),
            ("jira_delete", false),
            ("jira_user_get", true),
            ("confluence_read", true),
            ("confluence_write", false),
            ("log_search", true),
        ]
        .into_iter()
        .map(|(name, read_only)| (name.to_string(), read_only))
        .collect()
    }

    fn hidden_names(selection: &ToolSelection) -> Vec<String> {
        selection
            .hidden_tools(&tools())
            .unwrap()
            .into_keys()
            .collect()
    }

    #[test]
    fn nothing_configured_selects_every_tool() {
        let selection = ToolSelection::resolve(&MapEnv::new(), &McpSettings::default()).unwrap();
        assert!(selection.is_default());
        assert!(hidden_names(&selection).is_empty());
        let access = ToolAccess {
            selection,
            hidden: BTreeMap::new(),
            total: 7,
        };
        assert_eq!(access.status(), None);
        assert_eq!(access.instructions(), None);
        assert_eq!(access.refusal("jira_create"), None);
    }

    #[test]
    fn settings_configure_the_selection() {
        let settings = McpSettings {
            read_only: Some(true),
            toolsets: Some(strings(&["jira-core"])),
            enabled_tools: Some(strings(&[" confluence_read "])),
            disabled_tools: Some(strings(&["jira_delete", ""])),
            ..McpSettings::default()
        };
        let selection = ToolSelection::resolve(&MapEnv::new(), &settings).unwrap();
        assert_eq!(
            selection,
            ToolSelection {
                read_only: true,
                toolsets: Some(strings(&["jira-core"])),
                enabled_tools: Some(strings(&["confluence_read"])),
                disabled_tools: strings(&["jira_delete"]),
            }
        );
    }

    #[test]
    fn a_variable_overrides_its_setting_and_a_blank_one_does_not() {
        let settings = McpSettings {
            read_only: Some(true),
            toolsets: Some(strings(&["jira-core"])),
            enabled_tools: Some(strings(&["confluence_read"])),
            disabled_tools: Some(strings(&["jira_delete"])),
            ..McpSettings::default()
        };
        let env = MapEnv::new()
            .with(READ_ONLY_ENV, "No")
            .with(TOOLSETS_ENV, "jira-users, log,")
            .with(ENABLED_TOOLS_ENV, "  ")
            .with(DISABLED_TOOLS_ENV, "jira_create");
        let selection = ToolSelection::resolve(&env, &settings).unwrap();
        assert_eq!(
            selection,
            ToolSelection {
                read_only: false,
                toolsets: Some(strings(&["jira-users", "log"])),
                enabled_tools: Some(strings(&["confluence_read"])),
                disabled_tools: strings(&["jira_create"]),
            }
        );
    }

    #[test]
    fn a_given_empty_list_selects_nothing() {
        let settings = McpSettings {
            toolsets: Some(Vec::new()),
            ..McpSettings::default()
        };
        let env = MapEnv::new()
            .with(ENABLED_TOOLS_ENV, ", ")
            .with(DISABLED_TOOLS_ENV, ",");
        let selection = ToolSelection::resolve(&env, &settings).unwrap();
        assert_eq!(
            selection,
            ToolSelection {
                read_only: false,
                toolsets: Some(Vec::new()),
                enabled_tools: Some(Vec::new()),
                disabled_tools: Vec::new(),
            }
        );
        assert_eq!(hidden_names(&selection).len(), tools().len());
        let access = ToolAccess {
            hidden: selection.hidden_tools(&tools()).unwrap(),
            selection,
            total: tools().len(),
        };
        assert_eq!(
            access.instructions().unwrap(),
            "This server exposes 0 of its 7 tools (no toolsets; enabled tools: 0); a call \
             to any other is refused."
        );
    }

    #[test]
    fn a_misspelt_selection_key_is_refused() {
        for (key, meant) in [
            ("readonly", "read_only"),
            ("readOnly", "read_only"),
            ("read-only", "read_only"),
            ("toolset", "toolsets"),
            ("enabledTools", "enabled_tools"),
            ("allowed_tools", "enabled_tools"),
            ("deny_tools", "disabled_tools"),
        ] {
            let settings: McpSettings =
                serde_json::from_value(serde_json::json!({ key: true })).unwrap();
            let err = ToolSelection::resolve(&MapEnv::new(), &settings).unwrap_err();
            assert_eq!(
                err.to_string(),
                format!(
                    "settings.json mcp.{key} is not a setting; did you mean mcp.{meant}? \
                     (rust-works/jiraiya#441)"
                )
            );
        }
        // Other unknown keys, such as omni-dev's legacy `default_model`, are
        // still ignored.
        let settings: McpSettings =
            serde_json::from_value(serde_json::json!({"default_model": "x", "reads": 1})).unwrap();
        assert!(ToolSelection::resolve(&MapEnv::new(), &settings)
            .unwrap()
            .is_default());
    }

    /// rust-works/jiraiya#588: a variable meant to select tools that the
    /// server would not read stops it.
    #[test]
    fn check_selection_variables_refuses_what_would_not_be_read() {
        let check = |name: &str, value: &str| {
            check_selection_variables([(OsString::from(name), OsString::from(value))])
        };
        for (name, meant) in [
            ("JIRAIYA_MCP_READONLY", READ_ONLY_ENV),
            ("JIRAIYA_MCP_READ_ONLY_MODE", READ_ONLY_ENV),
            ("JIRAIYA_MCP_TOOLSET", TOOLSETS_ENV),
            ("JIRAIYA_MCP_TOOLS", ENABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_ALLOWED_TOOLS", ENABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_DISABLED_TOOL", DISABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_DISABLE_TOOLS", DISABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_BLOCK_TOOLS", DISABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_ENABLE_TOOLS", ENABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_READ_ONLY_FILE", READ_ONLY_ENV),
            ("JIRAIYA_MCP_TOOLSETS_COMMAND", TOOLSETS_ENV),
            ("JIRAIYA_MCP_ENABLED_TOOLS_ENV", ENABLED_TOOLS_ENV),
            ("JIRAIYA_MCP_DENY_TOOLS_FILE", DISABLED_TOOLS_ENV),
        ] {
            let err = check(name, "sekrit").unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "Invalid MCP tool selection: {name} is not a variable the server reads; \
                     did you mean {meant}? (rust-works/jiraiya#588)"
                )
            );
            // Blank counts as unset.
            check(name, " ").unwrap();
        }
        // Unix reads a variable by its exact case only.
        #[cfg(unix)]
        assert!(check("jiraiya_mcp_read_only", "1").is_err());
        for name in SELECTION_ENVS {
            check(name, "anything").unwrap();
        }
        for name in [
            "JIRAIYA_MCP_BIN",
            "JIRAIYA_MCP_LOG_FILE",
            "JIRAIYA_PROFILE",
            "RUST_LOG",
        ] {
            check(name, "x").unwrap();
        }
    }

    /// rust-works/jiraiya#588: a selection variable that is not UTF-8 reads as
    /// unset, so it stops the server.
    #[cfg(unix)]
    #[test]
    fn check_selection_variables_refuses_a_value_that_is_not_utf8() {
        use std::os::unix::ffi::OsStringExt;

        let bytes = || OsString::from_vec(b"sekrit\xff".to_vec());
        for name in SELECTION_ENVS {
            let err = check_selection_variables([(name.into(), bytes())]).unwrap_err();
            assert_eq!(
                format!("{err:#}"),
                format!("Invalid MCP tool selection: {name} is not valid UTF-8")
            );
        }
        // Neither another variable's value nor such a name is a selection.
        check_selection_variables([("JIRAIYA_MCP_BIN".into(), bytes()), (bytes(), "1".into())])
            .unwrap();
    }

    #[test]
    fn read_only_accepts_booleans_and_refuses_anything_else() {
        for (value, expected) in [
            ("1", true),
            ("TRUE", true),
            (" yes ", true),
            ("0", false),
            ("false", false),
            ("No", false),
        ] {
            let env = MapEnv::new().with(READ_ONLY_ENV, value);
            let selection = ToolSelection::resolve(&env, &McpSettings::default()).unwrap();
            assert_eq!(selection.read_only, expected, "{value}");
        }
        let env = MapEnv::new().with(READ_ONLY_ENV, "treu");
        let err = ToolSelection::resolve(&env, &McpSettings::default()).unwrap_err();
        assert_eq!(
            err.to_string(),
            "JIRAIYA_MCP_READ_ONLY=\"treu\" is not a boolean (expected 1/true/yes or 0/false/no)"
        );
    }

    #[test]
    fn read_only_hides_every_tool_not_annotated_read_only() {
        let selection = ToolSelection {
            read_only: true,
            ..ToolSelection::default()
        };
        assert_eq!(
            hidden_names(&selection),
            ["confluence_write", "jira_create", "jira_delete"]
        );
    }

    #[test]
    fn toolsets_and_enabled_tools_are_a_union() {
        let selection = ToolSelection {
            toolsets: Some(strings(&["jira-users"])),
            enabled_tools: Some(strings(&["log_search"])),
            ..ToolSelection::default()
        };
        assert_eq!(
            hidden_names(&selection),
            [
                "confluence_read",
                "confluence_write",
                "jira_create",
                "jira_delete",
                "jira_read"
            ]
        );
        let only_enabled = ToolSelection {
            enabled_tools: Some(strings(&["jira_read"])),
            ..ToolSelection::default()
        };
        assert_eq!(hidden_names(&only_enabled).len(), tools().len() - 1);
    }

    #[test]
    fn an_umbrella_toolset_is_its_family() {
        let selection = ToolSelection {
            toolsets: Some(strings(&["confluence"])),
            ..ToolSelection::default()
        };
        assert_eq!(
            hidden_names(&selection),
            [
                "jira_create",
                "jira_delete",
                "jira_read",
                "jira_user_get",
                "log_search"
            ]
        );
        let jira = toolset_tools("jira").unwrap();
        assert!(jira.contains(&"jira_read") && jira.contains(&"jira_filter_share_add"));
        assert!(jira.iter().all(|tool| tool.starts_with("jira_")));
    }

    #[test]
    fn disabled_tools_and_read_only_apply_after_the_selection() {
        let selection = ToolSelection {
            read_only: true,
            toolsets: Some(strings(&["jira-core"])),
            enabled_tools: Some(strings(&["confluence_write", "confluence_read"])),
            disabled_tools: strings(&["jira_read"]),
        };
        let hidden = selection.hidden_tools(&tools()).unwrap();
        let exposed: Vec<String> = tools()
            .into_iter()
            .map(|(name, _)| name)
            .filter(|name| !hidden.contains_key(name))
            .collect();
        // jira_read is disabled, the write tools are not read-only, and the
        // rest are not selected.
        assert_eq!(exposed, ["confluence_read"], "{hidden:?}");
        assert_eq!(
            hidden["jira_read"],
            Hidden {
                disabled: true,
                not_selected: false,
                not_read_only: false
            }
        );
        assert_eq!(
            hidden["confluence_write"],
            Hidden {
                disabled: false,
                not_selected: false,
                not_read_only: true
            }
        );
    }

    #[test]
    fn unknown_names_are_refused() {
        let unknown_toolset = ToolSelection {
            toolsets: Some(strings(&["jira-core", "jira-everything"])),
            ..ToolSelection::default()
        };
        let err = unknown_toolset.hidden_tools(&tools()).unwrap_err();
        let message = err.to_string();
        assert!(
            message.starts_with(
                "JIRAIYA_MCP_TOOLSETS / mcp.toolsets names unknown toolsets: jira-everything; \
                 the toolsets are jira, confluence, jira-core,"
            ),
            "{message}"
        );

        for selection in [
            ToolSelection {
                enabled_tools: Some(strings(&["jira_raed"])),
                ..ToolSelection::default()
            },
            ToolSelection {
                disabled_tools: strings(&["jira_raed"]),
                ..ToolSelection::default()
            },
        ] {
            let message = selection.hidden_tools(&tools()).unwrap_err().to_string();
            assert!(
                message.contains("names unknown tools: jira_raed;"),
                "{message}"
            );
        }
    }

    #[test]
    fn a_refusal_names_every_reason() {
        let selection = ToolSelection {
            read_only: true,
            toolsets: Some(strings(&["jira-users"])),
            enabled_tools: Some(strings(&["log_search"])),
            disabled_tools: strings(&["jira_delete"]),
        };
        let hidden = selection.hidden_tools(&tools()).unwrap();
        let access = ToolAccess {
            selection,
            hidden,
            total: tools().len(),
        };
        assert_eq!(
            access.refusal("jira_delete").unwrap(),
            "tool \"jira_delete\" is not available on this server: it is disabled \
             (JIRAIYA_MCP_DISABLED_TOOLS / mcp.disabled_tools); and it is not among the \
             selected toolsets jira-users or enabled tools log_search (JIRAIYA_MCP_TOOLSETS, \
             JIRAIYA_MCP_ENABLED_TOOLS / mcp.toolsets, mcp.enabled_tools); and the server is \
             in read-only mode (JIRAIYA_MCP_READ_ONLY / mcp.read_only), which exposes only \
             read-only tools"
        );
        assert_eq!(access.refusal("jira_user_get"), None);
        assert_eq!(access.refusal("no_such_tool"), None);

        let status = access.status().unwrap();
        assert_eq!((status.exposed, status.total), (2, 7));
        assert_eq!(
            serde_norway::to_string(&status).unwrap(),
            "read_only: true\ntoolsets:\n- jira-users\nenabled_tools:\n- log_search\n\
             disabled_tools:\n- jira_delete\nexposed: 2\ntotal: 7\n"
        );
        assert_eq!(
            access.instructions().unwrap(),
            "This server exposes 2 of its 7 tools (read-only mode; toolsets jira-users; \
             enabled tools: 1; disabled tools: 1); a call to any other is refused."
        );
    }

    /// With only an allow list, the refusal names just that list.
    #[test]
    fn a_refusal_outside_an_allow_list_names_it() {
        let selection = ToolSelection {
            enabled_tools: Some(strings(&["jira_read"])),
            ..ToolSelection::default()
        };
        let access = ToolAccess {
            hidden: selection.hidden_tools(&tools()).unwrap(),
            selection,
            total: tools().len(),
        };
        assert_eq!(
            access.refusal("log_search").unwrap(),
            "tool \"log_search\" is not available on this server: it is not among the \
             selected enabled tools jira_read (JIRAIYA_MCP_TOOLSETS, \
             JIRAIYA_MCP_ENABLED_TOOLS / mcp.toolsets, mcp.enabled_tools)"
        );
    }

    /// A `jira://` or `confluence://` resource follows the read tool it
    /// stands in for; `jiraiya://` resources are always served.
    #[test]
    fn a_resource_follows_its_read_tool() {
        let selection = ToolSelection {
            toolsets: Some(strings(&["confluence"])),
            ..ToolSelection::default()
        };
        let access = ToolAccess {
            hidden: selection.hidden_tools(&tools()).unwrap(),
            selection,
            total: tools().len(),
        };
        let refusal = access.resource_refusal("jira://issue/PROJ-1").unwrap();
        assert!(
            refusal.starts_with(
                "resource \"jira://issue/PROJ-1\" is not available on this server, as \
                 jira_read is not. tool \"jira_read\" is not available"
            ),
            "{refusal}"
        );
        assert_eq!(access.resource_refusal("confluence://page/123456"), None);
        assert_eq!(access.resource_refusal("confluence://blogpost/777"), None);
        assert_eq!(access.resource_refusal("jiraiya://specs/jfm"), None);
        assert_eq!(
            ToolAccess::default().resource_refusal("jira://issue/PROJ-1"),
            None
        );
    }

    /// A blog post resource follows `confluence_blog_read`, not the page tool.
    #[test]
    fn a_blog_post_resource_follows_the_blog_read_tool() {
        let mut tools = tools();
        tools.push(("confluence_blog_read".to_string(), true));
        let access = |toolset: &str| {
            let selection = ToolSelection {
                toolsets: Some(strings(&[toolset])),
                ..ToolSelection::default()
            };
            ToolAccess {
                hidden: selection.hidden_tools(&tools).unwrap(),
                selection,
                total: tools.len(),
            }
        };

        let pages = access("confluence-pages");
        assert_eq!(pages.resource_refusal("confluence://page/1"), None);
        let refusal = pages.resource_refusal("confluence://blogpost/1").unwrap();
        assert!(
            refusal.contains("as confluence_blog_read is not"),
            "{refusal}"
        );

        let blogs = access("confluence-blogs");
        assert_eq!(blogs.resource_refusal("confluence://blogpost/1"), None);
        let refusal = blogs.resource_refusal("confluence://page/1").unwrap();
        assert!(refusal.contains("as confluence_read is not"), "{refusal}");
    }

    #[test]
    fn every_toolset_name_is_unique_and_every_toolset_has_tools() {
        let mut names = BTreeSet::new();
        for name in toolset_names() {
            assert!(names.insert(name), "{name} is defined twice");
        }
        for toolset in TOOLSETS {
            assert!(!toolset.tools.is_empty(), "{} is empty", toolset.name);
            assert!(!toolset.description.is_empty(), "{}", toolset.name);
        }
        for (umbrella, _) in UMBRELLAS {
            assert!(!toolset_tools(umbrella).unwrap().is_empty(), "{umbrella}");
        }
        assert_eq!(toolset_tools("nope"), None);
    }
}
