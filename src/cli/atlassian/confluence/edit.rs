//! CLI command for interactive Confluence page editing.

use anyhow::Result;
use clap::Parser;

use crate::atlassian::confluence_api::ConfluenceApi;
use crate::atlassian::confluence_types::ConfluenceContentType;
use crate::atlassian::confluence_write::check_version_message;
use crate::cli::atlassian::helpers::{create_client, run_edit, UPLOAD_IMAGES_EDIT_HELP};
use crate::cli::atlassian::pasted_url;

/// Interactive fetch-edit-push cycle for a Confluence page.
#[derive(Parser)]
pub struct EditCommand {
    /// Confluence page ID (e.g., 12345678). Also takes its URL.
    #[arg(value_parser = pasted_url::page_id)]
    pub id: String,

    /// A message to store with the new version, which `confluence history`
    /// shows. Nothing is sent, the message included, when the edit changes
    /// neither the title nor the body. A draft keeps no message.
    #[arg(long, value_name = "TEXT")]
    pub message: Option<String>,

    #[arg(long, help = UPLOAD_IMAGES_EDIT_HELP)]
    pub upload_images: bool,
}

impl EditCommand {
    /// Fetches the page, opens in editor, and pushes changes.
    pub async fn execute(self) -> Result<()> {
        check_version_message(self.message.as_deref())?;
        let (client, instance_url) = create_client()?;
        let api = ConfluenceApi::new(client);

        run_edit(
            &api,
            ConfluenceContentType::Page,
            &self.id,
            self.message,
            &instance_url,
            self.upload_images,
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
            message: None,
            id: "12345".to_string(),
            upload_images: false,
        };
        assert_eq!(cmd.id, "12345");
    }

    #[tokio::test]
    async fn execute_reads_the_page_with_the_environments_credentials() {
        use crate::test_support::atlassian_env::AtlassianEnvGuard;
        let server = wiremock::MockServer::start().await;
        crate::test_support::mount_content_in(&server, ConfluenceContentType::Page, "trashed")
            .await;
        let _env = AtlassianEnvGuard::new(&server.uri(), "u@t.com", "tok");
        let err = EditCommand {
            message: None,
            id: "777".to_string(),
            upload_images: false,
        }
        .execute()
        .await
        .unwrap_err();
        assert!(err.to_string().starts_with("Page 777 is trashed"), "{err}");
    }

    #[tokio::test]
    async fn a_blank_message_is_refused_before_any_credential_is_needed() {
        // Issue rust-works/jiraiya#509.
        let cmd = EditCommand {
            id: "12345".to_string(),
            message: Some("  ".to_string()),
            upload_images: false,
        };
        let err = cmd.execute().await.unwrap_err();
        assert!(err.to_string().contains("is blank"), "{err}");
    }
}
