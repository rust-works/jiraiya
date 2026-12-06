//! Atlassian CLI commands for JIRA and Confluence.

pub mod activity;
pub mod auth;
pub mod confluence;
pub mod convert;
pub(crate) mod edit_session;
pub(crate) mod format;
pub(crate) mod helpers;
pub mod jira;
pub mod login;
pub(crate) mod pasted_url;
pub(crate) mod patch;
pub mod search;
pub(crate) mod section;
pub(crate) mod web;

use clap::Args;

/// `--instance`: per-invocation Atlassian tenant override.
///
/// Scoped to the commands that read Atlassian credentials — subtree-global on
/// `jira` and `confluence`, and a plain flag on `search`, `activity` and `auth status` — per the
/// placement rule (attach a flag to the narrowest node whose subtree reads it). `convert`, `auth login`,
/// and `auth logout` never load credentials, so they reject it (#1778).
#[derive(Args, Debug, Clone, Default)]
pub struct InstanceArg {
    /// Overrides the Atlassian instance URL (e.g.
    /// `https://org.atlassian.net`) for this JIRA/Confluence command.
    ///
    /// Takes precedence over `ATLASSIAN_INSTANCE_URL` / settings.json (email
    /// and API token still come from the environment/settings). Lets a
    /// multi-site user target a specific tenant per invocation. Equivalent to
    /// setting `JIRAIYA_INSTANCE`, except with `--profile`: then
    /// `JIRAIYA_INSTANCE` is ignored, and this URL must be the profile's own
    /// site (or, for a Cloud API token, another Atlassian Cloud site).
    #[arg(long, global = true, value_name = "URL")]
    pub instance: Option<String>,
}

impl InstanceArg {
    /// Forwards `--instance` to the env var that
    /// [`crate::atlassian::auth::load_credentials`] reads (#1117). When absent,
    /// any existing value is left untouched so the env-var path still works.
    pub fn apply(&self) {
        if let Some(instance) = &self.instance {
            std::env::set_var(
                crate::atlassian::auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV,
                instance,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // ── InstanceArg (#1778) ──

    const INSTANCE_VAR: &str = "JIRAIYA_INSTANCE";

    /// Serialises on the shared Atlassian env lock, which the credential-loading
    /// tests that read this variable also hold, and restores
    /// `JIRAIYA_INSTANCE`.
    struct InstanceEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: Option<String>,
    }

    impl InstanceEnvGuard {
        fn new() -> Self {
            let lock = crate::atlassian::auth::test_util::AUTH_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let saved = std::env::var(INSTANCE_VAR).ok();
            std::env::remove_var(INSTANCE_VAR);
            Self { _lock: lock, saved }
        }
    }

    impl Drop for InstanceEnvGuard {
        fn drop(&mut self) {
            match &self.saved {
                Some(v) => std::env::set_var(INSTANCE_VAR, v),
                None => std::env::remove_var(INSTANCE_VAR),
            }
        }
    }

    #[test]
    fn instance_apply_sets_env_var() {
        let _g = InstanceEnvGuard::new();
        InstanceArg {
            instance: Some("https://org.atlassian.net".to_string()),
        }
        .apply();
        assert_eq!(
            std::env::var(INSTANCE_VAR).ok().as_deref(),
            Some("https://org.atlassian.net")
        );
    }

    #[test]
    fn instance_apply_absent_leaves_env_var() {
        let _g = InstanceEnvGuard::new();
        std::env::set_var(INSTANCE_VAR, "https://preset.atlassian.net");
        InstanceArg::default().apply();
        assert_eq!(
            std::env::var(INSTANCE_VAR).ok().as_deref(),
            Some("https://preset.atlassian.net")
        );
    }

    #[test]
    fn instance_parses_on_readers_and_is_rejected_elsewhere() {
        use crate::cli::Cli;
        use clap::Parser;

        let url = "https://x.atlassian.net";
        for argv in [
            &["jiraiya", "jira", "--instance", url, "read", "K-1"][..],
            &["jiraiya", "jira", "read", "K-1", "--instance", url],
            &["jiraiya", "confluence", "--instance", url, "read", "1"],
            &["jiraiya", "search", "query", "--instance", url],
            &["jiraiya", "activity", "--instance", url],
            &["jiraiya", "standup", "--instance", url],
            &["jiraiya", "auth", "status", "--instance", url],
        ] {
            assert!(Cli::try_parse_from(argv).is_ok(), "{argv:?}");
        }
        for argv in [
            &["jiraiya", "--instance", url, "jira", "read", "K-1"][..],
            &["jiraiya", "auth", "login", "--instance", url],
            &["jiraiya", "convert", "to-adf", "--instance", url],
        ] {
            assert!(Cli::try_parse_from(argv).is_err(), "{argv:?}");
        }
    }
}
