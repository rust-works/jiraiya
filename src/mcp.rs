//! MCP (Model Context Protocol) server implementation.
//!
//! Exposes jiraiya's business logic to AI assistants via the MCP protocol.
//! See [ADR-0002](../docs/adrs/adr-0002.md) for the architectural decision
//! behind the second-binary approach.

pub mod atlassian_activity_tools;
pub mod atlassian_search_tools;
pub mod atlassian_tools;
pub mod call_target;
pub mod cancel;
pub mod catalogue_cache;
pub mod config_tools;
pub mod confluence_analytics_tools;
pub mod confluence_blog_tools;
pub mod confluence_bulk_tools;
pub mod confluence_content_item_tools;
pub mod confluence_property_tools;
pub mod confluence_push_tools;
pub mod confluence_space_tools;
pub mod confluence_state_tools;
pub(crate) mod confluence_storage;
pub mod confluence_template_tools;
pub mod confluence_tools;
pub mod content_input;
pub mod dry_run;
pub mod error;
pub mod jira_archive_tools;
pub mod jira_board_tools;
pub mod jira_bulk_tools;
pub mod jira_clone_tools;
pub mod jira_core_tools;
pub mod jira_dashboard_tools;
pub mod jira_epic_tools;
pub mod jira_field_tools;
pub mod jira_filter_share_tools;
pub mod jira_filter_tools;
pub mod jira_form_tools;
pub mod jira_group_role_tools;
pub mod jira_jql_tools;
pub mod jira_project_tools;
pub mod jira_property_tools;
pub mod jira_scheme_tools;
pub mod jira_screen_tools;
pub mod jira_sprint_report_tools;
pub mod jira_time_in_status_tools;
pub mod jira_timesheet_tools;
pub mod jira_tools;
pub(crate) mod jira_wiki;
pub mod jira_workflow_scheme_write_tools;
pub mod jira_workflow_screen_tools;
pub mod jira_workflow_write_tools;
pub mod local_path;
pub mod log_tools;
pub mod output_file;
pub mod params_check;
pub mod pasted_url;
pub mod patch_tools;
pub mod prompts;
pub mod resources;
pub mod runtime;
pub mod server;
pub mod toolsets;
pub mod truncate;
pub mod validate;
mod warnings_yaml;

pub use cancel::{cancellable, cancelled_error, spawn_blocking_cancellable};
pub use catalogue_cache::CatalogueCache;
pub use error::tool_error;
pub use resources::{ResourceFormat, ResourceUri, UriParseError};
pub use runtime::{
    build_server, feature_flags, log_server_selection, log_startup_event, serve_server, serve_with,
    try_init_tracing, write_error_chain,
};
pub use server::JiraiyaServer;
pub use toolsets::check_selection_variables;
pub use truncate::{truncate_response, DEFAULT_MAX_RESPONSE_BYTES};
