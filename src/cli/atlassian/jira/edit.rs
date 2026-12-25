//! CLI command for interactive JIRA issue editing.

use anyhow::Result;
use clap::Parser;

use crate::cli::atlassian::helpers::{
    create_client, run_jira_edit, NO_NOTIFY_UPLOAD_HELP, UPLOAD_IMAGES_EDIT_HELP,
};
use crate::cli::atlassian::pasted_url;

/// Interactive fetch-edit-push cycle for a JIRA issue.
#[derive(Parser)]
pub struct EditCommand {
    /// JIRA issue key (e.g., PROJ-123). Also takes the issue's URL.
    #[arg(value_parser = pasted_url::issue_key)]
    pub key: String,

    #[arg(long, help = UPLOAD_IMAGES_EDIT_HELP)]
    pub upload_images: bool,

    #[arg(long, help = NO_NOTIFY_UPLOAD_HELP)]
    pub no_notify: bool,

    /// Writes your changes over ones made to the same fields while the editor
    /// was open. Without it such an edit is refused, and nothing is written.
    #[arg(long)]
    pub overwrite_changed_fields: bool,
}

impl EditCommand {
    /// Fetches the issue, opens in editor, and pushes changes.
    pub async fn execute(self) -> Result<()> {
        let (client, instance_url) = create_client()?;
        let client = client.with_edit_notifications(!self.no_notify);

        run_jira_edit(
            &self.key,
            &client,
            &instance_url,
            self.upload_images,
            self.overwrite_changed_fields,
        )
        .await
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
            upload_images: false,
            no_notify: false,
            overwrite_changed_fields: false,
        };
        assert_eq!(cmd.key, "PROJ-42");
    }
}
