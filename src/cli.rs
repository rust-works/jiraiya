//! CLI interface for jiraiya.

use anyhow::Result;
use clap::{Parser, Subcommand};

pub mod atlassian;
pub mod completions;
pub(crate) mod confirm;
pub(crate) mod editor;
pub mod format;
pub mod help;
pub mod log;
pub mod resources;

/// Top-level clap-derived CLI struct; the library entry point for embedding
/// jiraiya programmatically.
///
/// The only global flag is `--profile`, the one flag every credentialed
/// command reads; it is propagated to `JIRAIYA_PROFILE` before dispatching to
/// a [`Commands`] variant. Every other flag is declared only on the commands
/// that read it (#1778).
#[derive(Parser)]
#[command(name = "jiraiya")]
#[command(
    about = "CLI and MCP server for Jira and Confluence, reading and writing them as JFM markdown.",
    long_about = None
)]
// `-V` shows the bare crate version; `--version` adds git provenance (commit,
// date, dirty flag) so a local/unreleased build is identifiable (#1374).
#[command(version = crate::VERSION, long_version = crate::build_info::long_version())]
pub struct Cli {
    /// Selects a named credential/config profile from
    /// `~/.jiraiya/settings.json` (AWS-CLI style).
    ///
    /// When set, the profile's `env` bundle replaces the base `env` map in the
    /// settings-fallback chain (process env still wins); the base map is not
    /// consulted. Overrides `JIRAIYA_PROFILE`. An unknown name is a hard error
    /// listing the known profiles.
    #[arg(long, global = true, value_name = "NAME")]
    pub profile: Option<String>,

    /// The main command to execute.
    #[command(subcommand)]
    pub command: Commands,
}

/// Top-level subcommand dispatch enum.
///
/// Each variant wraps the subcommand-specific argument struct (e.g.
/// [`atlassian::jira::JiraCommand`], [`log::LogCommand`]);
/// follow the variant's payload type for the per-command argument surface.
#[derive(Subcommand)]
pub enum Commands {
    /// JIRA issue management, search, agile boards, and more.
    Jira(atlassian::jira::JiraCommand),
    /// Confluence page management, search, and more.
    Confluence(atlassian::confluence::ConfluenceCommand),
    /// Converts between JFM markdown and ADF JSON.
    Convert(atlassian::convert::ConvertCommand),
    /// Manages Atlassian Cloud credentials.
    Auth(atlassian::auth::AuthCommand),
    /// Search the local invocation + HTTP request log.
    Log(log::LogCommand),
    /// Embedded reference resources (specs, etc.).
    Resources(resources::ResourcesCommand),
    /// Generates shell completion scripts.
    #[command(hide = true)]
    Completions(completions::CompletionsCommand),
    /// Displays comprehensive help for all commands.
    #[command(name = "help-all")]
    HelpAll(help::HelpCommand),
}

impl Cli {
    /// Forwards `--profile` to the env var the settings readers discover the
    /// active profile from. Extracted so it can be unit-tested without
    /// invoking a real subcommand.
    fn propagate_profile_flag(&self) {
        // The flag beats the env var: setting JIRAIYA_PROFILE here means the
        // settings readers (which discover the active profile from that env
        // var) pick up the flag. When the flag is absent we leave any existing
        // JIRAIYA_PROFILE untouched, so the env-var path still works.
        if let Some(profile) = &self.profile {
            std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, profile);
        }
    }

    /// Validates the active profile (resolved from `env`) against the settings
    /// produced by `load_settings`. The loader is invoked only when a profile is
    /// actually active, so a no-profile invocation reads no disk. Pure over its
    /// inputs — unit-tested with a `MapEnv` and a constructed `Settings` rather
    /// than the process environment and `~/.jiraiya/settings.json`.
    fn validate_active_profile<E, F>(env: &E, load_settings: F) -> Result<()>
    where
        E: crate::utils::env::EnvSource,
        F: FnOnce() -> crate::utils::settings::Settings,
    {
        match crate::utils::settings::active_profile_from(env) {
            Some(name) => load_settings().validate_profile(&name),
            None => Ok(()),
        }
    }

    /// Thin disk boundary for [`Self::validate_active_profile`]: loads
    /// `~/.jiraiya/settings.json`, degrading to defaults when it is absent
    /// (silently) or unreadable/unparseable (with a warning) rather than
    /// failing (an unreadable settings file must not block commands that use
    /// no profile). A named function so it can be unit-tested directly instead
    /// of as an inline closure.
    fn load_settings_or_default() -> crate::utils::settings::Settings {
        crate::utils::settings::Settings::load_or_warn_default()
    }

    /// Executes the CLI command.
    pub async fn execute(self) -> Result<()> {
        self.propagate_profile_flag();

        // Validate the selected profile once, before dispatch, so a typo fails
        // fast rather than silently falling back to base credentials. The loader
        // runs only when a profile is active, so a no-profile invocation pays no
        // extra disk I/O.
        Self::validate_active_profile(
            &crate::utils::env::SystemEnv,
            Self::load_settings_or_default,
        )?;

        // What a conversion drops is printed as a `warning:` line (issue #162).
        crate::atlassian::warnings::print_to_stderr(self.command.dispatch()).await
    }
}

impl Commands {
    /// Runs the selected command. Split from [`Cli::execute`] so dispatch can
    /// be tested without the process-global profile check in front of it.
    async fn dispatch(self) -> Result<()> {
        match self {
            Self::Jira(cmd) => cmd.execute().await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Confluence(cmd) => cmd.execute().await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Convert(cmd) => cmd.execute(),
            Self::Auth(cmd) => cmd.execute().await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Log(log_cmd) => log_cmd.execute(),
            Self::Resources(resources_cmd) => resources_cmd.execute(),
            Self::Completions(completions_cmd) => completions_cmd.execute(),
            Self::HelpAll(help_cmd) => help_cmd.execute(),
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    // ── global arg-id collision tests (#1420) ──

    /// Pins which leaf commands accept each scoped flag (#1778). Every flag
    /// except `--profile` is declared only on the commands that read it, so a
    /// new command can only gain one on purpose — and a flag that silently
    /// spreads to a command that ignores it fails here.
    #[test]
    fn scoped_flags_are_accepted_only_by_their_readers() {
        use clap::CommandFactory;

        fn leaves(cmd: &clap::Command, path: &str, out: &mut Vec<(String, Vec<String>)>) {
            let subs: Vec<_> = cmd
                .get_subcommands()
                .filter(|s| s.get_name() != "help")
                .collect();
            if subs.is_empty() {
                let longs = cmd
                    .get_arguments()
                    .filter_map(|a| a.get_long().map(str::to_string))
                    .collect();
                out.push((path.to_string(), longs));
            }
            for sub in subs {
                leaves(sub, &format!("{path} {}", sub.get_name()), out);
            }
        }

        // `build` propagates every (subtree-)global arg into its descendants,
        // so each leaf's argument list is exactly what it accepts.
        let mut cmd = Cli::command();
        cmd.build();
        let mut all = Vec::new();
        leaves(&cmd, "jiraiya", &mut all);

        let under = |path: &str, owners: &[&str]| {
            owners.iter().any(|o| {
                let o = format!("jiraiya {o}");
                path == o || path.starts_with(&format!("{o} "))
            })
        };
        let expected: [(&str, Vec<&str>); 1] =
            [("instance", vec!["jira", "confluence", "auth status"])];

        for (flag, owners) in &expected {
            let mut matched = 0;
            for (path, longs) in &all {
                let accepts = longs.iter().any(|l| l == flag);
                let should = under(path, owners);
                assert_eq!(
                    accepts,
                    should,
                    "`{path}` {} `--{flag}`, but the placement table says it {}",
                    if accepts { "accepts" } else { "rejects" },
                    if should {
                        "reads it"
                    } else {
                        "does not read it"
                    },
                );
                matched += usize::from(accepts);
            }
            assert!(matched > 0, "no command accepts `--{flag}`");
        }

        // `--profile` stays global: every leaf accepts it.
        for (path, longs) in &all {
            assert!(
                longs.iter().any(|l| l == "profile"),
                "`{path}` should accept the global `--profile`"
            );
        }

        // Every `global = true` flag declared anywhere in the (un-built) tree,
        // pinned by the exact node that declares it — so a new global, under
        // any name, cannot appear without being added here on purpose.
        use std::collections::BTreeSet;
        fn declared_globals(cmd: &clap::Command, path: &str, out: &mut BTreeSet<String>) {
            for arg in cmd.get_arguments().filter(|a| a.is_global_set()) {
                let long = arg.get_long().unwrap_or_else(|| arg.get_id().as_str());
                out.insert(format!("{path} --{long}"));
            }
            for sub in cmd.get_subcommands() {
                declared_globals(sub, &format!("{path} {}", sub.get_name()), out);
            }
        }
        let mut declared = BTreeSet::new();
        declared_globals(&Cli::command(), "jiraiya", &mut declared);
        let expected_globals: BTreeSet<String> = [
            "jiraiya --profile",
            "jiraiya jira --instance",
            "jiraiya confluence --instance",
            "jiraiya auth status --instance",
        ]
        .into_iter()
        .map(str::to_string)
        .collect();
        assert_eq!(
            declared, expected_globals,
            "the set of `global = true` flags changed — apply the placement rule \
             (#1778) and update this list"
        );
    }

    /// Generalises the #1420 audit: no subcommand anywhere in the tree may
    /// define an arg whose id collides with a root `global = true` arg. The
    /// failure mode is silent at parse time and only surfaces as a downcast
    /// panic when the global is read, so it is worth pinning structurally.
    ///
    /// Walks the **un-built** `Command`: `Command::build` propagates the globals
    /// into every subcommand, which would make the check vacuously pass.
    #[test]
    fn no_subcommand_arg_shadows_a_global_arg_id() {
        use clap::CommandFactory;
        use std::collections::HashSet;

        // A global arg isn't only declared at the root (`--profile`,
        // `--instance`, …) — a subcommand can scope its own `global = true`
        // arg to just its subtree (e.g. `jira`'s `--instance`, inherited by
        // every `jira` subcommand but not by sibling top-level commands
        // like `log`). So globals accumulate as the walk descends,
        // not just once at the root.
        //
        // Two distinct clap failure modes share this same root cause and
        // are both checked here:
        // - id collision: a subcommand-local arg id equal to an inherited
        //   global's id silently shadows it at read time instead of
        //   erroring (#1420).
        // - long-flag collision: two args bound to the same `--flag`
        //   string on one effective command is a hard clap panic
        //   ("Long option names must be unique for each argument") — this
        //   is the *actual* constraint; a differently-named id with the
        //   same `long` still collides.
        fn walk(
            cmd: &clap::Command,
            inherited_ids: &HashSet<String>,
            inherited_longs: &HashSet<String>,
            path: &str,
        ) {
            let mut ids = inherited_ids.clone();
            let mut longs = inherited_longs.clone();
            for arg in cmd.get_arguments().filter(|a| a.is_global_set()) {
                ids.insert(arg.get_id().as_str().to_string());
                if let Some(long) = arg.get_long() {
                    longs.insert(long.to_string());
                }
            }

            for sub in cmd.get_subcommands() {
                let sub_path = format!("{path} {}", sub.get_name());
                for arg in sub.get_arguments() {
                    let id = arg.get_id().as_str();
                    assert!(
                        !ids.contains(id),
                        "`{sub_path}` defines an arg with id `{id}`, which is an \
                         inherited global arg id — clap propagates globals by id, \
                         so this shadows the global and panics when it is read \
                         (#1420). Rename the subcommand-local field.",
                    );
                    if let Some(long) = arg.get_long() {
                        assert!(
                            !longs.contains(long),
                            "`{sub_path}` defines `--{long}`, already an inherited \
                             global flag — clap rejects two args on the same \
                             command sharing a long flag name (issue #1500). \
                             Rename the subcommand-local flag.",
                        );
                    }
                }
                walk(sub, &ids, &longs, &sub_path);
            }
        }

        let cmd = Cli::command();
        let root_globals: HashSet<String> = cmd
            .get_arguments()
            .filter(|a| a.is_global_set())
            .map(|a| a.get_id().as_str().to_string())
            .collect();
        assert!(
            !root_globals.is_empty(),
            "expected the root command to declare global args"
        );
        walk(&cmd, &HashSet::new(), &HashSet::new(), "jiraiya");
    }

    // ── propagate_profile_flag() tests ──
    //
    // These tests mutate `JIRAIYA_PROFILE`, which `execute()` reads (via
    // `validate_active_profile`). Every test that reaches `execute()` or loads
    // settings holds `HOME_ENV_MUTEX`, so these serialise on the same mutex —
    // otherwise a profile set here makes a concurrent test fail with "unknown
    // profile".

    const PROFILE_VAR: &str = "JIRAIYA_PROFILE";

    /// Locks the shared mutex and snapshots/restores every env var
    /// `propagate_profile_flag` may touch.
    struct ProfileEnvGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        saved: [(&'static str, Option<String>); 1],
    }

    impl ProfileEnvGuard {
        fn new() -> Self {
            let lock = crate::test_support::HOME_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let names = [PROFILE_VAR];
            let saved = names.map(|n| (n, std::env::var(n).ok()));
            for (n, _) in &saved {
                std::env::remove_var(n);
            }
            Self { _lock: lock, saved }
        }
    }

    impl Drop for ProfileEnvGuard {
        fn drop(&mut self) {
            for (n, value) in &self.saved {
                match value {
                    Some(v) => std::env::set_var(n, v),
                    None => std::env::remove_var(n),
                }
            }
        }
    }

    fn cli_with_defaults() -> Cli {
        Cli::try_parse_from(["jiraiya", "help-all"]).unwrap()
    }

    #[test]
    fn propagate_profile_flag_defaults_set_nothing() {
        let _g = ProfileEnvGuard::new();
        cli_with_defaults().propagate_profile_flag();
        assert!(std::env::var(PROFILE_VAR).is_err());
    }

    #[test]
    fn parses_profile_flag() {
        let cli = Cli::try_parse_from(["jiraiya", "--profile", "work", "help-all"]).unwrap();
        assert_eq!(cli.profile.as_deref(), Some("work"));
    }

    #[test]
    fn profile_absent_is_none() {
        let cli = Cli::try_parse_from(["jiraiya", "help-all"]).unwrap();
        assert!(cli.profile.is_none());
    }

    #[test]
    fn propagate_profile_flag_sets_profile() {
        let _g = ProfileEnvGuard::new();
        let mut cli = cli_with_defaults();
        cli.profile = Some("work".to_string());
        cli.propagate_profile_flag();
        assert_eq!(std::env::var(PROFILE_VAR).ok().as_deref(), Some("work"));
    }

    #[test]
    fn propagate_profile_flag_profile_flag_beats_env_var() {
        let _g = ProfileEnvGuard::new();
        std::env::set_var(PROFILE_VAR, "personal");
        let mut cli = cli_with_defaults();
        cli.profile = Some("work".to_string());
        cli.propagate_profile_flag();
        assert_eq!(std::env::var(PROFILE_VAR).ok().as_deref(), Some("work"));
    }

    #[test]
    fn propagate_profile_flag_absent_profile_leaves_env_var() {
        let _g = ProfileEnvGuard::new();
        std::env::set_var(PROFILE_VAR, "personal");
        cli_with_defaults().propagate_profile_flag();
        assert_eq!(std::env::var(PROFILE_VAR).ok().as_deref(), Some("personal"));
    }

    // ── validate_active_profile() seam (pure: MapEnv + injected settings loader,
    // no process env, no disk) ──

    #[test]
    fn validate_active_profile_ok_and_skips_load_when_no_profile() {
        use crate::test_support::env::MapEnv;
        let env = MapEnv::new();
        let result = Cli::validate_active_profile(&env, || panic!("must not load settings"));
        assert!(result.is_ok());
    }

    #[test]
    fn validate_active_profile_ok_for_known_profile() {
        use crate::test_support::env::MapEnv;
        use crate::utils::settings::{Profile, Settings};
        let env = MapEnv::new().with(PROFILE_VAR, "work");
        let settings = Settings {
            profiles: std::iter::once(("work".to_string(), Profile::default())).collect(),
            ..Default::default()
        };
        assert!(Cli::validate_active_profile(&env, || settings).is_ok());
    }

    #[test]
    fn validate_active_profile_errors_for_unknown_profile() {
        use crate::test_support::env::MapEnv;
        use crate::utils::settings::Settings;
        let env = MapEnv::new().with(PROFILE_VAR, "wrok");
        let err = Cli::validate_active_profile(&env, Settings::default)
            .unwrap_err()
            .to_string();
        assert!(err.contains("unknown profile 'wrok'"));
    }

    #[test]
    fn load_settings_or_default_never_panics() {
        // The disk boundary must degrade to defaults rather than panic when
        // `~/.jiraiya/settings.json` is absent or unreadable. Exercises the
        // production loader directly, no process env or fixture required.
        let _settings = Cli::load_settings_or_default();
    }
}
