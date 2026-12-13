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
#[cfg(test)]
mod long_help_guard;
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
    /// When set, the credential variables (`ATLASSIAN_*`, `JIRAIYA_INSTANCE`,
    /// `JIRAIYA_ALLOW_INSECURE_HTTP`) come only from the profile's `env` map:
    /// the process environment and the base `env` map are ignored for them, so
    /// one site's token is never paired with another site. `--instance` may
    /// still pick the site, but only the profile's own (or, for a Cloud API
    /// token, another Cloud site). Overrides `JIRAIYA_PROFILE`, which selects a
    /// profile the same way when the flag is absent. An unknown name is a hard
    /// error listing the known profiles.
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
    /// Searches Jira issues and Confluence content in one call (mirrors the `atlassian_search` MCP tool).
    ///
    /// Queries Jira (`text ~`) and Confluence (`siteSearch ~`) concurrently and
    /// merges the results, returning each hit's source, type, ID, title, URL,
    /// excerpt and last-updated date. Use `--source` to narrow to one product,
    /// `--project` or `--space` to scope within Jira or Confluence, and
    /// `--sort date` to sort newest first across both products.
    Search(atlassian::search::SearchCommand),
    /// Generates a standup / user activity report across Jira and Confluence (mirrors the `atlassian_activity` MCP tool).
    ///
    /// Summarizes Jira issues the user changed or created (enriched with field
    /// changelogs via bulk fetch), Jira worklogs with total time spent, and
    /// Confluence content the user contributed to inside a time window
    /// (default: last `1d`). Use `--since` / `--until` to adjust the window,
    /// `--source` to narrow to one product, `--account-id` to report on
    /// another user, and `--project` or `--space` to scope within Jira or
    /// Confluence.
    #[command(visible_alias = "standup")]
    Activity(atlassian::activity::ActivityCommand),
    /// Converts between JFM markdown and ADF JSON.
    Convert(atlassian::convert::ConvertCommand),
    /// Signs in to Atlassian Cloud with OAuth 2.0 in the browser.
    ///
    /// Needs an OAuth app of your own (see `docs/oauth.md`): its client ID and
    /// secret come from `JIRAIYA_OAUTH_CLIENT_ID` and `JIRAIYA_OAUTH_CLIENT_SECRET`
    /// (the secret also as `_FILE`, `_COMMAND` or `_ENV`), and its callback URL
    /// must be `http://localhost:<port>/callback`. The tokens are saved to
    /// settings.json, in the selected profile's `env` map, and replace an API token,
    /// a PAT or an earlier OAuth login there. A replaced OAuth login is then revoked
    /// at Atlassian, as far as that works.
    Login(atlassian::login::LoginCommand),
    /// Signs out: removes the stored credentials, revoking an OAuth login.
    Logout(atlassian::auth::LogoutCommand),
    /// Manages Atlassian Cloud credentials.
    Auth(atlassian::auth::AuthCommand),
    /// Search the local invocation + HTTP request log.
    ///
    /// With no subcommand, the flags below search the log; the `prune` subcommand
    /// trims the log to bound its on-disk growth.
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

    /// The selection `--profile` (or, without it, `JIRAIYA_PROFILE` in `env`)
    /// makes for this invocation, with the command's `--instance`; `None`
    /// when neither names a profile (an empty `JIRAIYA_PROFILE` names none).
    ///
    /// It is run as the MCP server runs a tool call's `profile` and `instance`
    /// (rust-works/jiraiya#405, following rust-works/jiraiya#176): the profile
    /// reads its credential variables from its own `env` map alone, and an
    /// instance must be the site of those credentials. `JIRAIYA_PROFILE`
    /// selects exactly as `--profile` does (rust-works/jiraiya#415). Without a
    /// profile, credentials resolve as before, the process environment first.
    fn call_target(
        &self,
        env: &impl crate::utils::env::EnvSource,
    ) -> Option<crate::atlassian::auth::CallTarget> {
        let profile = self
            .profile
            .clone()
            .or_else(|| crate::utils::settings::active_profile_from(env))?;
        Some(crate::atlassian::auth::CallTarget {
            profile: Some(profile),
            // A blank `--instance` is ignored, as without a profile.
            instance: self
                .command
                .instance_flag()
                .map(str::trim)
                .filter(|url| !url.is_empty())
                .map(str::to_owned),
            // So `auth status` names `--instance`, not a tool call's
            // parameter (rust-works/jiraiya#421).
            instance_origin: crate::atlassian::auth::InstanceOrigin::CliFlag,
        })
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

        // A selected profile answers the credential variables itself
        // (rust-works/jiraiya#405, rust-works/jiraiya#415):
        // `auth::load_credentials` honours the selection for every command
        // run inside it.
        let target = self.call_target(&crate::utils::env::SystemEnv);

        // The keys and IDs given as URLs must be on the site the command
        // goes to, which loading credentials checks (rust-works/jiraiya#440).
        let pasted = atlassian::pasted_url::take_parsed_urls();

        // What a conversion drops is printed as a `warning:` line (issue #162).
        let run = Box::pin(crate::atlassian::pasted_url::with_pasted_urls(
            pasted,
            crate::atlassian::warnings::print_to_stderr(self.command.dispatch()),
        ));
        match target {
            Some(target) => crate::atlassian::auth::with_call_target(target, run).await,
            None => run.await,
        }
    }
}

/// Boxes a subcommand's execution future in a non-inlined frame so
/// [`Commands::dispatch`] does not reserve stack space for every top-level
/// subcommand's future at once in unoptimized debug builds (which otherwise
/// exceeds Windows' 1 MiB default main-thread stack).
#[inline(never)]
fn box_exec<C, F>(
    cmd: C,
    run: fn(C) -> F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>
where
    F: std::future::Future<Output = Result<()>> + Send + 'static,
{
    Box::pin(run(cmd))
}

impl Commands {
    /// The `--instance` flag of the commands that take one (`jira`,
    /// `confluence`, `search`, `activity` and `auth status`), if it was given.
    fn instance_flag(&self) -> Option<&str> {
        let instance = match self {
            Self::Jira(cmd) => &cmd.instance,
            Self::Confluence(cmd) => &cmd.instance,
            Self::Search(cmd) => &cmd.instance,
            Self::Activity(cmd) => &cmd.instance,
            Self::Auth(atlassian::auth::AuthCommand {
                command: atlassian::auth::AuthSubcommands::Status(cmd),
            }) => &cmd.instance,
            _ => return None,
        };
        instance.instance.as_deref()
    }

    /// Runs the selected command. Split from [`Cli::execute`] so dispatch can
    /// be tested without the process-global profile check in front of it.
    async fn dispatch(self) -> Result<()> {
        use atlassian::activity::ActivityCommand;
        use atlassian::auth::{AuthCommand, LogoutCommand};
        use atlassian::confluence::ConfluenceCommand;
        use atlassian::jira::JiraCommand;
        use atlassian::login::LoginCommand;
        use atlassian::search::SearchCommand;
        match self {
            Self::Jira(cmd) => box_exec(cmd, JiraCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Confluence(cmd) => box_exec(cmd, ConfluenceCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Search(cmd) => box_exec(cmd, SearchCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Activity(cmd) => box_exec(cmd, ActivityCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Convert(cmd) => cmd.execute(),
            Self::Login(cmd) => box_exec(cmd, LoginCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Logout(cmd) => box_exec(cmd, LogoutCommand::run).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
            Self::Auth(cmd) => box_exec(cmd, AuthCommand::execute).await, // patchcov: coverage ignore-line reason="process-bound: the command opens a real network connection, or reads the real stdin and credentials, so a test cannot dispatch it; each command is covered through its own run_* seams"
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
        let expected: [(&str, Vec<&str>); 1] = [(
            "instance",
            vec!["jira", "confluence", "search", "activity", "auth status"],
        )];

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
            "jiraiya search --instance",
            "jiraiya activity --instance",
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

    /// Every listing that takes `-o table` takes `csv` and `plain`: each
    /// `--output` with named formats offers the whole shared set, and each
    /// `list` or `search` command has it, so a new listing cannot be missed.
    #[test]
    fn every_listing_takes_every_output_format() {
        use crate::cli::format::OutputFormat;
        use clap::{CommandFactory, ValueEnum};

        // `log` prints records as lines, in formats of its own.
        const OWN_FORMATS: [&str; 1] = ["jiraiya log"];
        // Prints the ids of the embedded resources, one per line.
        const UNFORMATTED: [&str; 1] = ["jiraiya resources list"];

        /// Every command's path, whether it runs something, and the formats
        /// its `-o`/`--output` names, if it has that flag.
        fn walk(
            cmd: &clap::Command,
            path: &str,
            out: &mut Vec<(String, bool, Option<Vec<String>>)>,
        ) {
            let formats = cmd
                .get_arguments()
                .filter(|a| a.get_long() == Some("output") || a.get_short() == Some('o'))
                .map(|a| {
                    a.get_possible_values()
                        .iter()
                        .map(|v| v.get_name().to_string())
                        .collect::<Vec<_>>()
                })
                .find(|values| !values.is_empty());
            let subcommands: Vec<_> = cmd
                .get_subcommands()
                .filter(|s| s.get_name() != "help")
                .collect();
            out.push((path.to_string(), subcommands.is_empty(), formats));
            for sub in subcommands {
                walk(sub, &format!("{path} {}", sub.get_name()), out);
            }
        }

        let shared: Vec<String> = OutputFormat::value_variants()
            .iter()
            .filter_map(ValueEnum::to_possible_value)
            .map(|v| v.get_name().to_string())
            .collect();
        for format in ["table", "csv", "plain"] {
            assert!(shared.iter().any(|f| f == format), "no `{format}` format");
        }

        let mut cmd = Cli::command();
        cmd.build();
        let mut all = Vec::new();
        walk(&cmd, "jiraiya", &mut all);

        let mut listings = 0;
        for (path, leaf, formats) in &all {
            if OWN_FORMATS.contains(&path.as_str()) {
                continue;
            }
            if let Some(formats) = formats {
                assert_eq!(
                    formats, &shared,
                    "`{path} --output` should take the shared output formats"
                );
                listings += 1;
            }
            let lists = path.ends_with(" list") || path.ends_with(" search");
            if *leaf && lists && !UNFORMATTED.contains(&path.as_str()) {
                assert!(
                    formats.is_some(),
                    "`{path}` lists something, so it should take `-o`"
                );
            }
        }
        assert!(listings >= 60, "only {listings} commands take `-o`");
        for exception in OWN_FORMATS.iter().chain(&UNFORMATTED) {
            assert!(
                all.iter().any(|(path, _, _)| path == exception),
                "`{exception}` is no longer a command"
            );
        }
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
        _lock: crate::test_support::EnvLock,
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

    // ── `--profile` reads only its own credentials (rust-works/jiraiya#405) ──

    fn call_target_of(argv: &[&str]) -> Option<crate::atlassian::auth::CallTarget> {
        Cli::try_parse_from(argv)
            .unwrap()
            .call_target(&crate::test_support::env::MapEnv::new())
    }

    #[test]
    fn only_profile_makes_a_selection_and_it_carries_the_commands_instance() {
        use crate::atlassian::auth::{CallTarget, InstanceOrigin};
        let url = "https://x.atlassian.net";
        let selected = |instance: Option<&str>| {
            Some(CallTarget {
                profile: Some("work".to_string()),
                instance: instance.map(str::to_owned),
                instance_origin: InstanceOrigin::CliFlag,
            })
        };
        assert_eq!(call_target_of(&["jiraiya", "help-all"]), None);
        assert_eq!(
            call_target_of(&["jiraiya", "jira", "--instance", url, "read", "K-1"]),
            None
        );
        for (argv, instance) in [
            (&["jiraiya", "--profile", "work", "help-all"][..], None),
            (&["jiraiya", "--profile", "work", "auth", "logout"], None),
            (
                &["jiraiya", "--profile", "work", "jira", "read", "K-1"],
                None,
            ),
            (
                &[
                    "jiraiya",
                    "--profile",
                    "work",
                    "jira",
                    "--instance",
                    url,
                    "read",
                    "K-1",
                ],
                Some(url),
            ),
            (
                &[
                    "jiraiya",
                    "confluence",
                    "read",
                    "1",
                    "--instance",
                    url,
                    "--profile",
                    "work",
                ],
                Some(url),
            ),
            (
                &[
                    "jiraiya",
                    "--profile",
                    "work",
                    "search",
                    "auth",
                    "--instance",
                    url,
                ],
                Some(url),
            ),
            (
                &[
                    "jiraiya",
                    "--profile",
                    "work",
                    "activity",
                    "--since",
                    "2d",
                    "--instance",
                    url,
                ],
                Some(url),
            ),
            (
                &["jiraiya", "--profile", "work", "standup", "--instance", url],
                Some(url),
            ),
            (
                &[
                    "jiraiya",
                    "--profile",
                    "work",
                    "auth",
                    "status",
                    "--instance",
                    url,
                ],
                Some(url),
            ),
            (
                &[
                    "jiraiya",
                    "--profile",
                    "work",
                    "jira",
                    "--instance",
                    " ",
                    "read",
                    "K-1",
                ],
                None,
            ),
        ] {
            assert_eq!(call_target_of(argv), selected(instance), "{argv:?}");
        }
    }

    /// `login` and `logout` are top-level commands (rust-works/jiraiya#606) whose
    /// only global flag is `--profile`: they have no `--instance`.
    #[test]
    fn login_and_logout_are_top_level_commands_that_take_only_the_profile_flag() {
        assert!(matches!(
            Cli::try_parse_from(["jiraiya", "login", "--no-browser", "--port", "9000"])
                .unwrap()
                .command,
            Commands::Login(_)
        ));
        assert!(matches!(
            Cli::try_parse_from(["jiraiya", "logout"]).unwrap().command,
            Commands::Logout(_)
        ));
        for argv in [
            &["jiraiya", "--profile", "work", "login"][..],
            &["jiraiya", "login", "--profile", "work"],
            &["jiraiya", "logout", "--profile", "work"],
        ] {
            let target = call_target_of(argv).unwrap();
            assert_eq!(target.profile.as_deref(), Some("work"), "{argv:?}");
            assert_eq!(target.instance, None, "{argv:?}");
        }
        assert_eq!(call_target_of(&["jiraiya", "login"]), None);
        assert!(
            Cli::try_parse_from(["jiraiya", "login", "--instance", "https://x.atlassian.net"])
                .is_err()
        );
        assert!(Cli::try_parse_from([
            "jiraiya",
            "logout",
            "--instance",
            "https://x.atlassian.net"
        ])
        .is_err());
    }

    #[test]
    fn jiraiya_profile_selects_as_the_flag_does_and_the_flag_wins() {
        use crate::atlassian::auth::{CallTarget, InstanceOrigin};
        use crate::test_support::env::MapEnv;
        let target_in =
            |argv: &[&str], env: &MapEnv| Cli::try_parse_from(argv).unwrap().call_target(env);
        let url = "https://x.atlassian.net";
        let env = MapEnv::new().with(crate::utils::settings::PROFILE_ENV_VAR, "work");
        assert_eq!(
            target_in(&["jiraiya", "jira", "--instance", url, "read", "K-1"], &env),
            Some(CallTarget {
                profile: Some("work".to_string()),
                instance: Some(url.to_string()),
                instance_origin: InstanceOrigin::CliFlag,
            })
        );
        assert_eq!(
            target_in(&["jiraiya", "--profile", "oss", "help-all"], &env),
            Some(CallTarget {
                profile: Some("oss".to_string()),
                instance: None,
                instance_origin: InstanceOrigin::CliFlag,
            })
        );
        // An empty `JIRAIYA_PROFILE` selects nothing.
        let empty = MapEnv::new().with(crate::utils::settings::PROFILE_ENV_VAR, "");
        assert_eq!(target_in(&["jiraiya", "help-all"], &empty), None);
    }

    /// A `myself` response naming a user, as `auth status` expects.
    fn myself() -> wiremock::ResponseTemplate {
        wiremock::ResponseTemplate::new(200)
            .set_body_json(serde_json::json!({"accountId": "1", "displayName": "U"}))
    }

    /// The `Authorization` headers a mock site received, in order.
    async fn authorizations(server: &wiremock::MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap_or_default()
            .iter()
            .map(|request| {
                request
                    .headers
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_string()
            })
            .collect()
    }

    fn basic(email: &str, token: &str) -> String {
        use base64::Engine;
        let encoded = base64::engine::general_purpose::STANDARD.encode(format!("{email}:{token}"));
        format!("Basic {encoded}")
    }

    async fn run(argv: &[&str]) -> Result<()> {
        Cli::try_parse_from(argv).unwrap().execute().await
    }

    /// Site A is the process environment's: its instance, email and token,
    /// and `JIRAIYA_INSTANCE`. Site B is profile `work`'s. `--profile work`
    /// must send B's credentials to B and nothing to A; a profile without a
    /// token must not borrow A's.
    #[tokio::test]
    async fn profile_flag_ignores_the_process_credentials_and_instance() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let site_a = MockServer::start().await;
        let site_b = MockServer::start().await;
        for site in [&site_a, &site_b] {
            Mock::given(method("GET"))
                .and(path("/rest/api/3/myself"))
                .respond_with(myself())
                .mount(site)
                .await;
        }

        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&site_a.uri());
        std::env::set_var(
            crate::atlassian::auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            site_a.uri(),
        );
        let settings = serde_json::json!({"profiles": {
            "work": {"env": {
                "ATLASSIAN_INSTANCE_URL": site_b.uri(),
                "ATLASSIAN_EMAIL": "work@example.com",
                "ATLASSIAN_API_TOKEN": "work-token"}},
            "bare": {"env": {"ATLASSIAN_INSTANCE_URL": site_b.uri()}}
        }});
        let dir = home.path().join(".jiraiya");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();

        // The profile's own site and credentials, despite the process ones.
        run(&["jiraiya", "--profile", "work", "auth", "status"])
            .await
            .unwrap();
        // `--instance` naming the profile's own site is allowed.
        let own = format!("{}/", site_b.uri());
        run(&[
            "jiraiya",
            "--profile",
            "work",
            "auth",
            "status",
            "--instance",
            &own,
        ])
        .await
        .unwrap();
        // The exported token is not lent to a profile that has none.
        let bare = run(&["jiraiya", "--profile", "bare", "auth", "status"]).await;
        let msg = format!("{:#}", bare.unwrap_err());
        assert!(
            msg.contains("Missing: ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN"),
            "{msg}"
        );
        assert!(msg.contains("the profile 'bare' env map in"), "{msg}");
        assert!(!msg.contains("Looked in the process environment"), "{msg}");
        assert!(
            msg.contains("are set in the process environment but ignored"),
            "{msg}"
        );
        // Nor is the profile's token sent to another (self-hosted) site.
        let other = run(&[
            "jiraiya",
            "--profile",
            "work",
            "auth",
            "status",
            "--instance",
            &site_a.uri(),
        ])
        .await;
        let msg = format!("{:#}", other.unwrap_err());
        assert!(msg.contains("is not the site of profile 'work'"), "{msg}");

        let work = basic("work@example.com", "work-token");
        assert_eq!(authorizations(&site_b).await, [work.clone(), work]);
        assert!(authorizations(&site_a).await.is_empty());

        // Without `--profile`, the process environment still decides.
        std::env::remove_var(crate::utils::settings::PROFILE_ENV_VAR);
        run(&["jiraiya", "auth", "status"]).await.unwrap();
        assert_eq!(
            authorizations(&site_a).await,
            [basic("test@example.com", "test-token")]
        );
        drop(guard);
    }

    /// A key given as the issue's URL sends exactly the request the bare key
    /// does, and one for another site sends nothing (rust-works/jiraiya#440).
    #[tokio::test]
    async fn an_issue_url_sends_the_bare_keys_request_and_a_foreign_one_none() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let site = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/rest/api/3/issue/PROJ-1/votes"))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(
                    serde_json::json!({"votes": 0, "hasVoted": false, "voters": []}),
                ),
            )
            .mount(&site)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&site.uri());

        let url = format!("{}/browse/PROJ-1?focusedCommentId=1", site.uri());
        run(&["jiraiya", "jira", "vote", "list", &url])
            .await
            .unwrap();
        run(&["jiraiya", "jira", "vote", "list", "PROJ-1"])
            .await
            .unwrap();
        let requests = site.received_requests().await.unwrap();
        let sent: Vec<_> = requests.iter().map(|r| r.url.to_string()).collect();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0], sent[1]);

        for foreign in [
            "https://other.atlassian.net/browse/PROJ-1".to_string(),
            format!(
                "{}/browse/PROJ-1",
                site.uri().replace("127.0.0.1", "localhost")
            ),
        ] {
            let refused = run(&["jiraiya", "jira", "vote", "list", &foreign]).await;
            let msg = format!("{:#}", refused.unwrap_err());
            assert!(msg.contains("nothing was sent"), "{msg}");
        }
        // A URL that names no issue is refused as the arguments are parsed.
        let error = Cli::try_parse_from(["jiraiya", "jira", "vote", "list", "https://x.example/"])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("names no issue key"), "{error}");
        assert_eq!(site.received_requests().await.unwrap().len(), 2);
        drop(guard);
    }

    /// A dry run that can go on without the site fails, as the command would,
    /// when a key or ID is given as another site's URL, and so does one that
    /// reads nothing. Without credentials there is no site to compare, and it
    /// previews as before (rust-works/jiraiya#720).
    #[tokio::test]
    async fn a_dry_run_refuses_another_sites_url() {
        let site = wiremock::MockServer::start().await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&site.uri());
        let file = |name: &str, text: &str| {
            let path = home.path().join(name);
            std::fs::write(&path, text).unwrap();
            path.to_str().unwrap().to_string()
        };
        let body = file("body.md", "Body\n");
        let adf = file("body.json", r#"{"type":"doc","version":1,"content":[]}"#);
        let jira = file(
            "issue.md",
            &format!(
                "---\ntype: jira\ninstance: {}\nkey: PROJ-1\nsummary: S\n---\n\nBody\n",
                site.uri()
            ),
        );
        let page = file(
            "page.md",
            &format!(
                "---\ntype: confluence\ninstance: {}\ntitle: T\nspace_key: S\n---\n\nBody\n",
                site.uri()
            ),
        );
        let other = "https://other.atlassian.net";
        let issue = format!("{other}/browse/PROJ-1");
        let project = format!("{other}/browse/PROJ");
        let space = format!("{other}/wiki/spaces/S");
        let page_url = format!("{space}/pages/123/T");
        let post_url = format!("{space}/blog/2026/01/31/123/T");
        let account = "123456:00000000-0000-0000-0000-000000000001";

        let commands: [&[&str]; 11] = [
            &[
                "jira",
                "create",
                "--project",
                &project,
                "--summary",
                "S",
                &body,
            ],
            &["jira", "write", &issue, &jira],
            &["jira", "write", &issue, "--format", "adf", &adf],
            &[
                "jira",
                "write",
                &issue,
                "--no-content",
                "--set-field",
                "Labels=a",
            ],
            &[
                "jira",
                "write",
                &issue,
                "--no-content",
                "--assignee",
                account,
            ],
            &[
                "jira",
                "write",
                &issue,
                "--no-content",
                "--reporter",
                account,
            ],
            &[
                "confluence",
                "create",
                "--space",
                &space,
                "--title",
                "T",
                &body,
            ],
            &[
                "confluence",
                "create",
                "--space",
                "S",
                "--parent",
                &page_url,
                "--title",
                "T",
                &body,
            ],
            &[
                "confluence",
                "blog",
                "create",
                "--space",
                &space,
                "--title",
                "T",
                &body,
            ],
            &["confluence", "write", &page_url, &page],
            &[
                "confluence",
                "blog",
                "write",
                &post_url,
                "--format",
                "adf",
                &adf,
            ],
        ];
        for command in commands {
            let args: Vec<&str> = std::iter::once("jiraiya")
                .chain(command.iter().copied())
                .chain(["--dry-run"])
                .collect();
            let msg = format!("{:#}", run(&args).await.unwrap_err());
            assert!(msg.contains("nothing was sent"), "{command:?}: {msg}");
        }
        assert!(site.received_requests().await.unwrap().is_empty());

        for variable in [
            "ATLASSIAN_INSTANCE_URL",
            "ATLASSIAN_EMAIL",
            "ATLASSIAN_API_TOKEN",
        ] {
            std::env::remove_var(variable);
        }
        for command in commands {
            let args: Vec<&str> = std::iter::once("jiraiya")
                .chain(command.iter().copied())
                .chain(["--dry-run"])
                .collect();
            run(&args)
                .await
                .unwrap_or_else(|e| panic!("{command:?}: {e:#}"));
        }
        drop(guard);
    }

    /// A comma in a pasted URL's query adds no item to a list: every
    /// comma-separated argument that takes URLs refuses it
    /// (rust-works/jiraiya#721).
    #[test]
    fn a_comma_in_a_pasted_urls_query_adds_nothing_to_a_list() {
        let issue = "https://example.atlassian.net/browse/PROJ-1?assignee=abc,10005";
        let space = "https://example.atlassian.net/wiki/spaces/ONE?labels=abc,TWO";
        let project = "https://example.atlassian.net/browse/ONE?assignee=abc,TWO";
        for args in [
            [
                "jira",
                "sprint",
                "add",
                "--sprint-id",
                "1",
                "--issues",
                issue,
            ]
            .as_slice(),
            &["jira", "backlog", "add", "--issues", issue],
            &["jira", "board", "add", "--board-id", "1", "--issues", issue],
            &["jira", "rank", "--before", "PROJ-2", "--issues", issue],
            &["jira", "changelog", issue],
            &["jira", "read", issue],
            &["jira", "read", "PROJ-2", issue],
            &["confluence", "space", "list", "--keys", space],
            &["jira", "user", "assignable", "--project", project],
        ] {
            let argv = std::iter::once("jiraiya").chain(args.iter().copied());
            // Empty when the arguments were taken.
            let error = Cli::try_parse_from(argv).err();
            let error = error.map(|e| e.to_string()).unwrap_or_default();
            assert!(error.contains("cannot tell where"), "{args:?}: {error}");
        }
        crate::cli::atlassian::pasted_url::take_parsed_urls();
    }

    /// Filter and project URLs, in a positional argument, a flag, a
    /// comma-separated list and a share target, send exactly the requests the
    /// bare values do, and one for another site sends nothing
    /// (rust-works/jiraiya#524).
    #[tokio::test]
    async fn filter_and_project_urls_send_the_bare_values_requests() {
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let site = MockServer::start().await;
        // Every request is answered alike; what is compared is what was sent.
        Mock::given(wiremock::matchers::any())
            .respond_with(ResponseTemplate::new(404))
            .mount(&site)
            .await;
        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let _home = guard.set_credentials(&site.uri());
        let filter = format!("{}/issues/?filter=10000&jql=text", site.uri());
        let project = format!("{}/jira/software/projects/PROJ/boards/4", site.uri());
        let share = format!("project:{}/browse/PROJ", site.uri());

        let commands: [(&[&str], &[&str]); 5] = [
            (
                &["jira", "filter", "show", &filter],
                &["jira", "filter", "show", "10000"],
            ),
            (
                &["jira", "search", "--filter", &filter],
                &["jira", "search", "--filter", "10000"],
            ),
            (
                &["jira", "project", "statuses", &project],
                &["jira", "project", "statuses", "PROJ"],
            ),
            (
                &["jira", "user", "assignable", "--project", &project],
                &["jira", "user", "assignable", "--project", "PROJ"],
            ),
            (
                &[
                    "jira", "filter", "create", "--name", "n", "--jql", "q", "--share", &share,
                ],
                &[
                    "jira",
                    "filter",
                    "create",
                    "--name",
                    "n",
                    "--jql",
                    "q",
                    "--share",
                    "project:PROJ",
                ],
            ),
        ];
        let mut seen = 0;
        for (with_url, bare) in commands {
            let mut sent = Vec::new();
            for args in [with_url, bare] {
                let args: Vec<&str> = std::iter::once("jiraiya")
                    .chain(args.iter().copied())
                    .collect();
                run(&args).await.unwrap_err();
                let requests = site.received_requests().await.unwrap();
                let new: Vec<_> = requests[seen..]
                    .iter()
                    .map(|r| (r.method.to_string(), r.url.to_string(), r.body.clone()))
                    .collect();
                seen = requests.len();
                assert!(!new.is_empty(), "{args:?}");
                sent.push(new);
            }
            assert_eq!(sent[0], sent[1], "{bare:?}");
        }

        for foreign in [
            [
                "jira",
                "filter",
                "show",
                "https://other.atlassian.net/issues/?filter=10000",
            ]
            .as_slice(),
            &[
                "jira",
                "project",
                "read",
                "https://other.atlassian.net/browse/PROJ",
            ],
            &[
                "jira",
                "filter",
                "create",
                "--name",
                "n",
                "--jql",
                "q",
                "--share",
                "project:https://other.atlassian.net/browse/PROJ",
            ],
        ] {
            let args: Vec<&str> = std::iter::once("jiraiya")
                .chain(foreign.iter().copied())
                .collect();
            let msg = format!("{:#}", run(&args).await.unwrap_err());
            assert!(msg.contains("nothing was sent"), "{msg}");
        }
        assert_eq!(site.received_requests().await.unwrap().len(), seen);
        drop(guard);
    }

    /// `JIRAIYA_PROFILE` selects a profile exactly as `--profile` does
    /// (rust-works/jiraiya#415): site A is the process environment's, site B
    /// profile `work`'s.
    #[tokio::test]
    async fn jiraiya_profile_ignores_the_process_credentials_and_instance() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer};

        let site_a = MockServer::start().await;
        let site_b = MockServer::start().await;
        for site in [&site_a, &site_b] {
            Mock::given(method("GET"))
                .and(path("/rest/api/3/myself"))
                .respond_with(myself())
                .mount(site)
                .await;
        }

        let guard = crate::atlassian::auth::test_util::EnvGuard::take();
        let home = guard.set_credentials(&site_a.uri());
        std::env::set_var(
            crate::atlassian::auth::ATLASSIAN_INSTANCE_OVERRIDE_ENV,
            site_a.uri(),
        );
        let settings = serde_json::json!({"profiles": {
            "work": {"env": {
                "ATLASSIAN_INSTANCE_URL": site_b.uri(),
                "ATLASSIAN_EMAIL": "work@example.com",
                "ATLASSIAN_API_TOKEN": "work-token"}},
            "bare": {"env": {"ATLASSIAN_INSTANCE_URL": site_b.uri()}}
        }});
        let dir = home.path().join(".jiraiya");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("settings.json"), settings.to_string()).unwrap();
        std::env::set_var(crate::utils::settings::PROFILE_ENV_VAR, "work");

        // The profile's own site and credentials, despite the process ones.
        run(&["jiraiya", "auth", "status"]).await.unwrap();
        // `--instance` must be a site of the profile's credentials.
        let other = run(&["jiraiya", "auth", "status", "--instance", &site_a.uri()]).await;
        let msg = format!("{:#}", other.unwrap_err());
        assert!(msg.contains("is not the site of profile 'work'"), "{msg}");
        // `--profile` still wins over `JIRAIYA_PROFILE`, and the exported
        // token is not lent to a profile that has none: the error names it.
        let bare = run(&["jiraiya", "--profile", "bare", "auth", "status"]).await;
        let msg = format!("{:#}", bare.unwrap_err());
        assert!(msg.contains("profile 'bare'"), "{msg}");
        assert!(
            msg.contains("ATLASSIAN_EMAIL and ATLASSIAN_API_TOKEN are set in the process environment but ignored"),
            "{msg}"
        );
        assert!(!msg.contains("test-token"), "{msg}");

        let work = basic("work@example.com", "work-token");
        assert_eq!(authorizations(&site_b).await, [work]);
        assert!(authorizations(&site_a).await.is_empty());
        drop(guard);
    }

    #[test]
    fn load_settings_or_default_never_panics() {
        // The disk boundary must degrade to defaults rather than panic when
        // `~/.jiraiya/settings.json` is absent or unreadable. Exercises the
        // production loader directly, no process env or fixture required.
        let _settings = Cli::load_settings_or_default();
    }

    #[tokio::test]
    async fn dispatch_future_stays_small_via_box_exec() {
        async fn trivial(ok: bool) -> Result<()> {
            if ok {
                Ok(())
            } else {
                anyhow::bail!("failed")
            }
        }
        box_exec(true, trivial).await.unwrap();
        assert!(box_exec(false, trivial).await.is_err());

        let cli = Cli::try_parse_from(["jiraiya", "resources", "list"]).unwrap();
        let dispatch_size = std::mem::size_of_val(&cli.command.dispatch());
        assert!(
            dispatch_size < 4096,
            "Commands::dispatch future grew to {dispatch_size} bytes; keep subcommand dispatch boxed"
        );
    }
}
