//! CLI command for interactive JIRA issue editing.

use anyhow::Result;
use clap::Parser;

use crate::cli::atlassian::helpers::{create_client, run_jira_edit, NO_NOTIFY_HELP};
use crate::cli::atlassian::pasted_url;

/// Interactive fetch-edit-push cycle for a JIRA issue.
#[derive(Parser)]
pub struct EditCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    #[arg(long, help = NO_NOTIFY_HELP)]
    pub no_notify: bool,
}

impl EditCommand {
    /// Fetches the issue, opens in editor, and pushes changes.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let client = client.with_edit_notifications(!self.no_notify);

        run_jira_edit(&self.key, &client, &instance_url).await
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn edit_command_struct_fields() {
        let cmd = EditCommand {
            key: "PROJ-42".to_string(),
            no_notify: false,
        };
        assert_eq!(cmd.key, "PROJ-42");
    }
}
