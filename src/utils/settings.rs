//! Settings and configuration utilities.
//!
//! This module provides functionality to read settings from $HOME/.jiraiya/settings.json
//! and use them as a fallback for environment variables.
//!
//! It also owns the write side: [`Settings::upsert_env_vars_in`] and
//! [`Settings::remove_env_vars_in`] (plus their base-`env` shorthands
//! [`Settings::upsert_env_vars`] / [`Settings::remove_env_vars`]) are the only
//! production paths that mutate the settings file. Writes target the active
//! profile's `env` when a profile is given, mirroring the read-side isolation
//! of [`Settings::resolve_with`] (issue #1116). Because the `env` maps hold
//! Atlassian credentials, every write is hardened: parent directory
//! `0700`, file `0600`, re-tightened on each write (issue #1128).

use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;

use crate::utils::env::{EnvSource, SecretKeys, SecretSources, SystemEnv};
use crate::utils::secret_env;

/// Where a resolved environment value came from, for provenance reporting
/// (issue #1143).
///
/// An ambient setting — a shell export or a `settings.json` `env` entry — is
/// sticky across invocations, so warnings about security-sensitive values
/// (e.g. the claude-cli escape hatches) name the source to distinguish a
/// deliberate one-off flag from a forgotten persistent setting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EnvValueSource {
    /// Exported into the process environment by a command-line flag during
    /// this invocation (see `AiBackendArgs::apply`).
    CliFlag,
    /// The process environment (a shell export or inherited variable).
    ProcessEnv,
    /// The base `env` map in `$HOME/.jiraiya/settings.json`.
    SettingsEnv,
    /// The named profile's `env` map in `$HOME/.jiraiya/settings.json`.
    SettingsProfile(String),
}

impl fmt::Display for EnvValueSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CliFlag => write!(f, "command-line flag"),
            Self::ProcessEnv => write!(f, "process environment variable (e.g. a shell export)"),
            Self::SettingsEnv => write!(f, "the env map in $HOME/.jiraiya/settings.json"),
            Self::SettingsProfile(name) => {
                write!(
                    f,
                    "the profile '{name}' env map in $HOME/.jiraiya/settings.json"
                )
            }
        }
    }
}

/// Env-var keys that `AiBackendArgs::apply` exported from command-line
/// flags this invocation. Additive-only, written once at startup, so readers
/// can attribute a process-env hit to the flag that set it rather than to an
/// ambient shell export. Not an env-mutation seam: tests exercise the sourced
/// resolvers through their injected `from_cli_flag` parameter instead.
static CLI_FLAG_EXPORTS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Records that `key` was exported into the process environment by a
/// command-line flag, so [`get_env_var_sourced`] reports
/// [`EnvValueSource::CliFlag`] for it instead of
/// [`EnvValueSource::ProcessEnv`].
pub fn note_cli_flag_export(key: &str) {
    // Recover from poisoning rather than losing provenance: the set is
    // insert-only, so a panicked writer cannot leave it inconsistent.
    let mut set = CLI_FLAG_EXPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    set.insert(key.to_string());
}

/// Returns whether `key` was exported by a command-line flag this invocation.
#[must_use]
pub fn exported_by_cli_flag(key: &str) -> bool {
    CLI_FLAG_EXPORTS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .contains(key)
}

/// Environment variable that selects the active profile, mirroring `AWS_PROFILE`.
///
/// Read from the **raw** process environment only (never through the profile
/// fallback, which would be circular); the `--profile` flag propagates its value
/// here in `Cli::propagate_profile_flag`.
pub const PROFILE_ENV_VAR: &str = "JIRAIYA_PROFILE";

/// A named credential/config bundle inside `settings.json` — its own `env` map,
/// selected per invocation via `--profile` / `JIRAIYA_PROFILE`.
#[derive(Debug, Default, Deserialize)]
pub struct Profile {
    /// Environment variable overrides applied when this profile is active.
    #[serde(default)]
    pub env: HashMap<String, String>,
}

/// The `mcp` section of `settings.json` — defaults for the `jiraiya-mcp`
/// server (issue #620).
///
/// Every field is optional; an unset field falls back to the built-in default,
/// so an absent `mcp` block preserves the server's behaviour byte-for-byte. See
/// [`Settings::load_mcp`] for the loader and `crate::mcp` for the wiring.
///
/// Unknown keys are ignored rather than rejected. In particular a legacy
/// `default_model` key (omni-dev's `ai_chat` default, which jiraiya never read)
/// is ignored, so a `settings.json` that still has it, for example one copied
/// from omni-dev's, loads as before.
#[derive(Debug, Default, Deserialize)]
pub struct McpSettings {
    /// Default tracing directive for the server (e.g. `"info"`,
    /// `"jiraiya::mcp=debug"`). `RUST_LOG` overrides this when set; the
    /// built-in fallback is `"warn"`.
    #[serde(default)]
    pub log_level: Option<String>,

    /// Default cap, in bytes, on an MCP tool response before it is truncated.
    /// Falls back to the server's built-in `DEFAULT_MAX_RESPONSE_BYTES`
    /// (100 KB). A value of `0` disables truncation.
    #[serde(default)]
    pub max_response_bytes: Option<usize>,

    /// Exposes only the tools annotated read-only (rust-works/jiraiya#441).
    /// `JIRAIYA_MCP_READ_ONLY` overrides it; unset means `false`.
    #[serde(default)]
    pub read_only: Option<bool>,

    /// The toolsets to expose (rust-works/jiraiya#441); with
    /// [`enabled_tools`](Self::enabled_tools), the union of the two is
    /// exposed. `JIRAIYA_MCP_TOOLSETS` overrides it; unset exposes every tool.
    #[serde(default)]
    pub toolsets: Option<Vec<String>>,

    /// Tools to expose by name, in addition to [`toolsets`](Self::toolsets)
    /// (rust-works/jiraiya#441). `JIRAIYA_MCP_ENABLED_TOOLS` overrides it.
    #[serde(default)]
    pub enabled_tools: Option<Vec<String>>,

    /// Tools to hide by name (rust-works/jiraiya#441).
    /// `JIRAIYA_MCP_DISABLED_TOOLS` overrides it.
    #[serde(default)]
    pub disabled_tools: Option<Vec<String>>,

    /// Every other key in the section, which the server ignores. Kept so the
    /// MCP server can refuse a misspelling of a tool-selection key
    /// (rust-works/jiraiya#441) rather than start with every tool exposed.
    #[serde(flatten)]
    pub other: std::collections::BTreeMap<String, serde_json::Value>,
}

/// The `mcp` keys that choose which tools the MCP server exposes
/// (rust-works/jiraiya#441).
pub const MCP_TOOL_SELECTION_KEYS: [&str; 4] =
    ["read_only", "toolsets", "enabled_tools", "disabled_tools"];

/// The names, folded by [`fold_selection_name`], that are taken to mean a
/// tool-selection key, with that key. The bare `tool` is also taken to mean
/// `enabled_tools`, but only where it is written as a key.
const SELECTION_SPELLINGS: [(&str, &str); 14] = [
    ("readonly", "read_only"),
    ("readonlymode", "read_only"),
    ("toolset", "toolsets"),
    ("enabledtool", "enabled_tools"),
    ("enabletool", "enabled_tools"),
    ("allowedtool", "enabled_tools"),
    ("allowtool", "enabled_tools"),
    ("disabledtool", "disabled_tools"),
    ("disabletool", "disabled_tools"),
    ("deniedtool", "disabled_tools"),
    ("denytool", "disabled_tools"),
    ("blockedtool", "disabled_tools"),
    ("blocktool", "disabled_tools"),
    ("tool", "enabled_tools"),
];

/// `name` without case, `-`, `_` or spaces, as selection names are compared.
fn fold_selection_name(name: &str) -> String {
    name.chars()
        .filter(|c| !matches!(c, '-' | '_' | ' '))
        .map(|c| c.to_ascii_lowercase())
        .collect()
}

/// The selection key that `name`, which need not be one, most likely means:
/// `readOnly`, `read-only` and `toolset` are caught, as are the usual other
/// names for an allow or deny list, with or without a plural `s`. `None` for
/// anything else.
pub(crate) fn selection_key_meant_by(name: &str) -> Option<&'static str> {
    let folded = fold_selection_name(name);
    let folded = folded.strip_suffix('s').unwrap_or(&folded);
    SELECTION_SPELLINGS
        .iter()
        .find(|(spelling, _)| *spelling == folded)
        .map(|(_, key)| *key)
}

/// Settings loaded from $HOME/.jiraiya/settings.json.
#[derive(Debug, Default, Deserialize)]
pub struct Settings {
    /// Environment variable overrides — the default bundle, consulted only when
    /// **no** profile is active.
    #[serde(default)]
    pub env: HashMap<String, String>,

    /// Named profiles. Selecting one replaces the base `env` in the fallback
    /// chain (isolated / AWS-faithful); see [`Settings::resolve_with`].
    #[serde(default)]
    pub profiles: HashMap<String, Profile>,

    /// MCP server defaults (issue #620); an absent block yields
    /// [`McpSettings::default`].
    #[serde(default)]
    pub mcp: McpSettings,
}

/// Returns the active profile name from `raw` (the process environment), or
/// `None` when `JIRAIYA_PROFILE` is unset, empty or blank (as shell and CI
/// templating can leave it).
///
/// Reads the **raw** env only, so it is pure over the injected source and never
/// resolves through the profile fallback.
pub fn active_profile_from<E: EnvSource>(raw: &E) -> Option<String> {
    raw.var(PROFILE_ENV_VAR).filter(|s| !s.trim().is_empty())
}

/// Renders ` (profile '<name>')` for credential-store CLI messages, or the
/// empty string when no profile is active — so `auth login`/`logout` output
/// names the env map it actually wrote to (issue #1116).
#[must_use]
pub fn profile_suffix(profile: Option<&str>) -> String {
    profile.map_or_else(String::new, |name| format!(" (profile '{name}')"))
}

/// An [`EnvSource`] with the settings/profile
/// fallback — the value form of [`get_env_var`].
///
/// Reads the real process environment first, then the active profile's `env`
/// (or the base `env` when no profile is active) in
/// `$HOME/.jiraiya/settings.json`.
///
/// Pass `&SettingsEnv::load()` from a thin production wrapper; tests inject a
/// pure `MapEnv` into the same `*_with(&impl EnvSource, …)` seam instead of
/// mutating the process environment.
#[derive(Debug, Default)]
pub struct SettingsEnv {
    settings: Settings,
    active_profile: Option<String>,
}

impl SettingsEnv {
    /// Loads settings from the default location, falling back to an empty
    /// settings map if they are absent or unreadable (env-only behaviour),
    /// warning first if the file exists but fails to parse (issue #1744).
    /// The active profile is read from `JIRAIYA_PROFILE`.
    pub fn load() -> Self {
        Self::load_with_profile(active_profile_from(&SystemEnv).as_deref())
    }

    /// Like [`load`](Self::load) but with the active profile supplied
    /// explicitly — for tests and embedders that select a profile without
    /// setting `JIRAIYA_PROFILE` in the process environment.
    pub fn load_with_profile(profile: Option<&str>) -> Self {
        Self {
            settings: Settings::load_or_warn_default(),
            active_profile: profile.map(str::to_string),
        }
    }

    /// Wraps an already-loaded [`Settings`], skipping the disk read/parse
    /// [`load`](Self::load)/[`load_with_profile`](Self::load_with_profile)
    /// perform — for callers that already loaded `Settings` and would
    /// otherwise discard it just to re-read the same file a second time
    /// (issue #1533).
    pub fn from_settings(settings: Settings, profile: Option<&str>) -> Self {
        Self {
            settings,
            active_profile: profile.map(str::to_string),
        }
    }
}

impl EnvSource for SettingsEnv {
    fn var(&self, key: &str) -> Option<String> {
        self.settings
            .resolve_with(&SystemEnv, self.active_profile.as_deref(), key)
    }

    fn var_sources(&self, keys: &SecretKeys<'_>) -> SecretSources {
        self.settings
            .resolve_sources_with(&SystemEnv, self.active_profile.as_deref(), keys)
    }

    fn var_beside(&self, anchor: &str, key: &str) -> Option<String> {
        self.settings
            .resolve_beside(&SystemEnv, self.active_profile.as_deref(), anchor, key)
    }

    fn process_var(&self, key: &str) -> Option<String> {
        SystemEnv.var(key)
    }
}

/// A borrowed [`SettingsEnv`]: the settings/profile fallback over an
/// already-loaded [`Settings`], for callers that keep using the `Settings`
/// afterwards.
///
/// Built by [`Settings::env_source`] over the process environment, or by
/// [`Settings::env_source_with`] over an injected one.
///
/// `E` is the raw layer's type: [`SystemEnv`] unless the source was built
/// over an injected environment.
pub struct SettingsEnvRef<'a, E: EnvSource = SystemEnv> {
    settings: &'a Settings,
    /// The raw layer in front of the settings: the process environment in
    /// production, an injected one in a seam (rust-works/jiraiya#429).
    raw: &'a E,
    active_profile: Option<String>,
    /// Whether the process environment is left out for the credential
    /// variables, so only the settings layer answers them (see
    /// [`Settings::profile_env_source`]).
    settings_only: bool,
}

/// The variables a profile selected by an MCP tool call or by `--profile`
/// reads from its own `env` map alone: the credentials, the OAuth app's client
/// ID and secret, the instance and the opt-in that relaxes its validation. jiraiya's other settings, such as the secret
/// helper's timeout, resolve as usual.
fn is_profile_only_key(key: &str) -> bool {
    key.starts_with("ATLASSIAN_")
        || key.starts_with("JIRAIYA_OAUTH_CLIENT_")
        || matches!(key, "JIRAIYA_INSTANCE" | "JIRAIYA_ALLOW_INSECURE_HTTP")
}

/// The empty raw layer of a [`SettingsEnvRef`] that reads settings only, and
/// of any check that must ignore the process environment.
pub(crate) struct NoProcessEnv;

impl EnvSource for NoProcessEnv {
    fn var(&self, _key: &str) -> Option<String> {
        None
    }
}

impl<E: EnvSource> std::fmt::Debug for SettingsEnvRef<'_, E> {
    /// Names the profile only: the settings and the raw layer hold secrets.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SettingsEnvRef")
            .field("active_profile", &self.active_profile)
            .field("settings_only", &self.settings_only)
            .finish_non_exhaustive()
    }
}

impl<E: EnvSource> SettingsEnvRef<'_, E> {
    /// The profile whose `env` map this source reads instead of the base
    /// one, or `None` when no profile is active.
    #[must_use]
    pub fn active_profile(&self) -> Option<&str> {
        self.active_profile.as_deref()
    }
}

impl<E: EnvSource> EnvSource for SettingsEnvRef<'_, E> {
    fn var(&self, key: &str) -> Option<String> {
        let profile = self.active_profile.as_deref();
        if self.settings_only && is_profile_only_key(key) {
            self.settings.resolve_with(&NoProcessEnv, profile, key)
        } else {
            self.settings.resolve_with(self.raw, profile, key)
        }
    }

    fn var_sources(&self, keys: &SecretKeys<'_>) -> SecretSources {
        let profile = self.active_profile.as_deref();
        if self.settings_only && is_profile_only_key(keys.value) {
            self.settings
                .resolve_sources_with(&NoProcessEnv, profile, keys)
        } else {
            self.settings.resolve_sources_with(self.raw, profile, keys)
        }
    }

    fn var_beside(&self, anchor: &str, key: &str) -> Option<String> {
        let profile = self.active_profile.as_deref();
        if self.settings_only && is_profile_only_key(anchor) {
            self.settings
                .resolve_beside(&NoProcessEnv, profile, anchor, key)
        } else {
            self.settings.resolve_beside(self.raw, profile, anchor, key)
        }
    }

    /// The raw layer (the process environment, unless one was injected),
    /// even under a profile: a profile's `NAME_ENV` names a variable the
    /// process environment supplies (rust-works/jiraiya#421).
    fn process_var(&self, key: &str) -> Option<String> {
        self.raw.process_var(key)
    }
}

/// Process-wide de-duplication for [`Settings::load_or_warn_default`]'s
/// warning (issue #1744). Remembers the last failure warned about: a repeat
/// of the same failure is silent, while a successful load forgets it — so a
/// long-lived process (the MCP server) warns afresh if the file is
/// fixed and later broken again, even with an identical error.
struct LoadWarnDedup(Mutex<Option<String>>);

impl LoadWarnDedup {
    const fn new() -> Self {
        Self(Mutex::new(None))
    }

    /// Records one load's outcome (`None` = success, `Some` = the failure's
    /// message) and returns whether that failure should be warned about.
    fn observe(&self, failure: Option<&str>) -> bool {
        let mut last = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match failure {
            None => {
                *last = None;
                false
            }
            Some(message) if last.as_deref() == Some(message) => false,
            Some(message) => {
                *last = Some(message.to_string());
                true
            }
        }
    }
}

static LOAD_WARN_DEDUP: LoadWarnDedup = LoadWarnDedup::new();

/// Warns that settings failed to load and defaults are being used, unless
/// `dedup` has already reported this exact failure. Takes the dedup as a
/// parameter so a test can assert the once-only behaviour on a private one.
///
/// A warning nothing would receive, because no subscriber is installed yet or
/// it filters warnings out, is not counted as reported, so it cannot suppress
/// a later one (rust-works/jiraiya#522).
fn warn_settings_fallback(dedup: &LoadWarnDedup, message: &str) {
    if tracing::enabled!(tracing::Level::WARN) && dedup.observe(Some(message)) {
        tracing::warn!(
            "{message}; falling back to default settings for this invocation — \
             any settings.json configuration is being ignored"
        );
    }
}

/// What is wrong with a settings file's contents, and where, without quoting
/// any of them: the file holds credentials, and serde_json's type errors
/// repeat the offending value (rust-works/jiraiya#522).
fn describe_parse_error(error: &serde_json::Error) -> String {
    use serde_json::error::Category;
    match error.classify() {
        // serde_json's texts for these are fixed.
        Category::Syntax | Category::Eof => error.to_string(),
        // Only the leading words are matched, and none of the text is kept.
        Category::Data | Category::Io => {
            let message = error.to_string();
            let kind = ["invalid type", "invalid value", "duplicate field"]
                .into_iter()
                .find(|kind| message.starts_with(kind))
                .unwrap_or("unexpected data");
            format!("{kind} at line {} column {}", error.line(), error.column())
        }
    }
}

/// The text of the settings file at `path`, or `None` when there is no file.
///
/// Only "not found" is no file (rust-works/jiraiya#588). A file that cannot be
/// read, or whose existence cannot be told (a directory that cannot be
/// searched, a loop of symbolic links), is an error, and so is a symbolic link
/// on the way that leads nowhere: something was set up there. The error never
/// quotes the file.
fn read_settings_file(path: &Path) -> Result<Option<String>> {
    // One read, with no existence check before it that could disagree.
    let error = match fs::read_to_string(path) {
        Ok(content) => return Ok(Some(content)),
        Err(error) => error,
    };
    let error = if error.kind() == io::ErrorKind::NotFound {
        let Some(link) = dangling_link(path) else {
            return Ok(None);
        };
        anyhow!(
            "{} is a symbolic link to something that does not exist",
            link.display()
        )
    } else {
        error.into()
    };
    Err(error.context(format!("Failed to read settings file: {}", path.display())))
}

/// The symbolic link that makes `path`, which was not found, lead nowhere: the
/// deepest entry on the way to it that exists, when that is a link whose target
/// does not.
fn dangling_link(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|entry| entry.symlink_metadata().is_ok())
        .filter(|entry| entry.is_symlink() && !entry.exists())
}

/// Whether the text of a settings file that does not parse may configure the
/// MCP tool selection: it mentions a selection key
/// ([`MCP_TOOL_SELECTION_KEYS`]), a likely misspelling of one
/// ([`SELECTION_SPELLINGS`]) or a `JIRAIYA_MCP_*` variable, in any case and
/// however it is quoted. The text is not JSON, so it cannot be searched by key.
fn may_select_tools(content: &str) -> bool {
    let folded = fold_selection_name(content);
    folded.contains("jiraiyamcp")
        || SELECTION_SPELLINGS.iter().any(|(spelling, _)| {
            folded.match_indices(spelling).any(|(at, _)| {
                // The bare word is too common to count anywhere but as a key.
                *spelling != "tool" || is_key_at(&folded, at, spelling.len())
            })
        })
}

/// Whether the `len` bytes of `text` at `at`, with any plural `s`, are written
/// as a key: a word of their own, before any closing quote and a colon.
fn is_key_at(text: &str, at: usize, len: usize) -> bool {
    let after = &text[at + len..];
    !text[..at].ends_with(|c: char| c.is_ascii_alphanumeric())
        && after
            .strip_prefix('s')
            .unwrap_or(after)
            .trim_start_matches(['"', '\''])
            .trim_start()
            .starts_with(':')
}

/// A tool selection written where the MCP server does not read it
/// (rust-works/jiraiya#601). The paths name keys, never values.
#[derive(Debug)]
enum Misplaced {
    /// A top-level key that is `mcp` but for its case, `-`, `_` or spaces.
    Section(String),
    /// Any other key, and the selection key it means.
    Key(String, &'static str),
}

/// The selection key that `name` means when it is written with its section
/// (`mcp.read_only`, `MCP_READ_ONLY`) or as the variable
/// (`JIRAIYA_MCP_READ_ONLY`).
fn qualified_key_meant_by(name: &str) -> Option<&'static str> {
    let folded = fold_selection_name(name);
    ["jiraiyamcp", "mcp.", "mcp"]
        .into_iter()
        .find_map(|qualifier| folded.strip_prefix(qualifier))
        .and_then(selection_key_meant_by)
}

/// The selection key that `name`, a key the server does not read, means: one of
/// the `mcp` section's own names as written, or a
/// [qualified](qualified_key_meant_by) one. With `loose`, also any spelling
/// [`selection_key_meant_by`] catches.
fn misplaced_key_meant_by(name: &str, loose: bool) -> Option<&'static str> {
    MCP_TOOL_SELECTION_KEYS
        .into_iter()
        .find(|key| *key == name)
        .or_else(|| qualified_key_meant_by(name))
        .or_else(|| selection_key_meant_by(name).filter(|_| loose))
}

/// The path of `key` under `parent`, with control characters escaped.
fn key_path(parent: &str, key: &str) -> String {
    let key = key.escape_debug();
    if parent.is_empty() {
        key.to_string()
    } else {
        format!("{parent}.{key}")
    }
}

/// The first tool selection that `file`, a settings file as plain JSON, holds
/// where the server does not read it. Profile names are the user's to choose,
/// so they are not searched; everything else is, at any depth. A loose spelling
/// counts at the top level, in a profile and anywhere under a name that
/// contains `mcp`: deeper in another section, `tools` is likely to be about
/// something else.
fn find_misplaced_selection(file: &serde_json::Value) -> Option<Misplaced> {
    file.as_object()?.iter().find_map(|(key, value)| {
        let path = key_path("", key);
        match key.as_str() {
            "mcp" => misplaced_in_mcp_section(&path, value),
            "env" => misplaced_in_env_map(&path, value),
            "profiles" => value
                .as_object()?
                .iter()
                .find_map(|(name, profile)| misplaced_in_profile(&key_path(&path, name), profile)),
            _ if fold_selection_name(key) == "mcp" => Some(Misplaced::Section(path)),
            _ => misplaced_at(path, key, value, true, false),
        }
    })
}

/// [`find_misplaced_selection`] for the `mcp` section, at `path`: a qualified
/// name there, or a selection nested under another key. The section's own keys
/// and their misspellings are left to the selection's resolver.
fn misplaced_in_mcp_section(path: &str, section: &serde_json::Value) -> Option<Misplaced> {
    section
        .as_object()?
        .iter()
        .filter(|(key, _)| selection_key_meant_by(key).is_none())
        .find_map(|(key, value)| {
            let path = key_path(path, key);
            match qualified_key_meant_by(key) {
                Some(meant) => Some(Misplaced::Key(path, meant)),
                None => misplaced_under(&path, value, true),
            }
        })
}

/// [`find_misplaced_selection`] for the profile at `path`.
fn misplaced_in_profile(path: &str, profile: &serde_json::Value) -> Option<Misplaced> {
    profile.as_object()?.iter().find_map(|(key, value)| {
        let path = key_path(path, key);
        if key == "env" {
            misplaced_in_env_map(&path, value)
        } else {
            misplaced_at(path, key, value, true, false)
        }
    })
}

/// [`find_misplaced_selection`] for the `env` map at `path`. Its keys are
/// variables, so a loose spelling there may well be another program's;
/// [`Settings::refuse_mcp_variables_in_env_maps`] has already refused the
/// `JIRAIYA_MCP_*` ones. A blank value counts as unset, as there.
fn misplaced_in_env_map(path: &str, env: &serde_json::Value) -> Option<Misplaced> {
    env.as_object()?
        .iter()
        .filter(|(_, value)| !value.as_str().is_some_and(|v| v.trim().is_empty()))
        .find_map(|(key, _)| {
            let meant = misplaced_key_meant_by(key, false)?;
            Some(Misplaced::Key(key_path(path, key), meant))
        })
}

/// [`find_misplaced_selection`] for `key`, at `path`, and what is under it.
/// `loose` is how `key` itself is matched; `under_mcp`, whether a name above it
/// contains `mcp`.
fn misplaced_at(
    path: String,
    key: &str,
    value: &serde_json::Value,
    loose: bool,
    under_mcp: bool,
) -> Option<Misplaced> {
    if let Some(meant) = misplaced_key_meant_by(key, loose) {
        return Some(Misplaced::Key(path, meant));
    }
    let under_mcp = under_mcp || fold_selection_name(key).contains("mcp");
    misplaced_under(&path, value, under_mcp)
}

/// [`find_misplaced_selection`] for the keys inside `value`, at `path`.
fn misplaced_under(path: &str, value: &serde_json::Value, under_mcp: bool) -> Option<Misplaced> {
    match value {
        serde_json::Value::Object(map) => map.iter().find_map(|(key, value)| {
            misplaced_at(key_path(path, key), key, value, under_mcp, under_mcp)
        }),
        serde_json::Value::Array(items) => items
            .iter()
            .enumerate()
            .find_map(|(at, item)| misplaced_under(&format!("{path}[{at}]"), item, under_mcp)),
        _ => None,
    }
}

/// Refuses `content`, the text of a settings file that loads, when it holds a
/// tool selection that loading it ignores, which would leave exposed a tool it
/// was meant to hide (rust-works/jiraiya#601).
fn refuse_misplaced_selection(content: &str) -> Result<()> {
    let file = match serde_json::from_str::<serde_json::Value>(content) {
        Ok(file) => file,
        // Loading skips an unknown key's value without reading it, so a file
        // can load and yet not be searchable: a number out of range there.
        Err(e) if may_select_tools(content) => {
            return Err(anyhow::Error::msg(describe_parse_error(&e)).context(
                "settings.json may configure the MCP tool selection, as it names a selection \
                 key, but cannot be searched for a misplaced one, so the server does not start",
            ))
        }
        Err(_) => return Ok(()),
    };
    match find_misplaced_selection(&file) {
        None => Ok(()),
        Some(Misplaced::Section(path)) => Err(anyhow!(
            "settings.json has a {path} key, which the server does not read, so the server does \
             not start; the section is named mcp, in lower case: rename the key, or move its \
             settings into mcp"
        )),
        Some(Misplaced::Key(path, meant)) => Err(anyhow!(
            "settings.json has {path} where the server does not read it, so the server does not \
             start; set {meant} directly in the top-level mcp section instead, or remove the key"
        )),
    }
}

/// Why the MCP server does not start over a `settings.json` it cannot read.
const UNREADABLE_SETTINGS: &str =
    "settings.json cannot be read, so the MCP tool selection it may configure is unknown and \
     the server does not start";

/// Whether `key` is a registered secret, so it has a `_FILE` companion.
fn is_secret_env_var(key: &str) -> bool {
    secret_env::SECRET_ENV_VARS.contains(&key)
}

/// Refuses to overwrite a registered secret that `env` fetches through its
/// `<NAME>_COMMAND` companion (ADR-0090). Unlike a `_FILE` companion, which a
/// login replaces (ADR-0089), the command names a store the user chose
/// precisely to keep the secret out of settings.json; writing the new value
/// there in plaintext would silently undo that. An empty value counts as
/// unset, as everywhere else.
fn refuse_secret_commands<'a>(
    env: &serde_json::Map<String, serde_json::Value>,
    keys: impl Iterator<Item = &'a str>,
    profile: Option<&str>,
) -> Result<()> {
    for key in keys.filter(|key| is_secret_env_var(key)) {
        let command_var = secret_env::command_var_name(key);
        let set = env
            .get(&command_var)
            .and_then(serde_json::Value::as_str)
            .is_some_and(|v| !v.is_empty());
        if set {
            let map = match profile {
                Some(name) => format!("profiles.{name}.env"),
                None => "env".to_string(),
            };
            anyhow::bail!(
                "{key} is fetched by {command_var} in the {map} map of settings.json, so a login \
                 would replace it with a plaintext value there and nothing was saved; store the \
                 new value in the store {command_var} reads, or remove {command_var} first"
            );
        }
    }
    Ok(())
}

/// How long a settings write waits for another jiraiya process's.
const SETTINGS_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// The lock a settings write holds ([`Settings::lock`]), released when it is
/// dropped. Taking one is the only way to call the `*_locked` writers.
#[derive(Debug)]
pub(crate) struct SettingsLock(#[allow(dead_code)] crate::utils::fs::FileLock);

impl Settings {
    /// Loads settings from the default location.
    pub fn load() -> Result<Self> {
        let settings_path = Self::get_settings_path()?;
        Self::load_from_path(&settings_path)
    }

    /// Loads settings from the default location, warning and falling back to
    /// [`Settings::default`] if the file exists but fails to read or parse —
    /// the disk boundary every non-`Result` call site shares (issue #1744).
    /// A *missing* file is not an error and never warns (see
    /// [`Self::load_from_path`]).
    ///
    /// The warning fires once per distinct failure per process, not once per
    /// call: a single command loads settings several times (client creation,
    /// then each helper), and repeating an identical warning
    /// for every read buried the refusal it explains. A successful load resets
    /// this, so a long-lived process warns again if the file breaks again.
    pub fn load_or_warn_default() -> Self {
        Self::load_or_warn_default_with_failure().0
    }

    /// [`Self::load_or_warn_default`], also returning why the file was
    /// ignored when it was, for a caller that reports it
    /// (rust-works/jiraiya#522).
    #[must_use]
    pub fn load_or_warn_default_with_failure() -> (Self, Option<String>) {
        match Self::load() {
            Ok(settings) => {
                LOAD_WARN_DEDUP.observe(None);
                (settings, None)
            }
            Err(e) => {
                let failure = format!("{e:#}");
                warn_settings_fallback(&LOAD_WARN_DEDUP, &failure);
                (Self::default(), Some(failure))
            }
        }
    }

    /// Loads just the [`mcp`](McpSettings) section, with the same
    /// warn-then-default contract as [`Self::load_or_warn_default`] (issue
    /// #1744): for a setting a running server reads again, such as the
    /// response cap. The server starts through [`Self::load_mcp_checked`].
    pub fn load_mcp() -> McpSettings {
        Self::load_or_warn_default().mcp
    }

    /// Loads the [`mcp`](McpSettings) section for the MCP server, which must
    /// not start with more tools exposed than `settings.json` asks for.
    ///
    /// A missing file gives the defaults. A file that does not parse also
    /// does, unless it mentions a tool-selection key
    /// ([`MCP_TOOL_SELECTION_KEYS`]) or a likely misspelling of one
    /// (rust-works/jiraiya#441). With those defaults comes why the file was
    /// ignored. Nothing is logged here, because the server calls this before it
    /// installs tracing (the log level is in the file): pass the failure to
    /// [`Self::warn_bootstrap_failure`] afterwards (rust-works/jiraiya#522).
    ///
    /// # Errors
    ///
    /// When what the file selects cannot be known (rust-works/jiraiya#588):
    /// there is no home directory to find it in; it exists, or may exist, and
    /// cannot be read; or it is not UTF-8 text. Also when it does not parse and
    /// may select tools, and when an `env` map sets a `JIRAIYA_MCP_*`
    /// variable, which the server does not read from the file. Also when the
    /// file loads but holds a tool selection anywhere else than directly in its
    /// `mcp` section, or a miscased `mcp` (rust-works/jiraiya#601).
    pub fn load_mcp_checked() -> Result<(McpSettings, Option<String>)> {
        Self::load_mcp_checked_at(Self::get_settings_path())
    }

    /// [`Self::load_mcp_checked`] for the settings path `path` resolved to.
    fn load_mcp_checked_at(path: Result<PathBuf>) -> Result<(McpSettings, Option<String>)> {
        let path = path.context(
            "settings.json cannot be looked for, so the MCP tool selection it may configure is \
             unknown and the server does not start; set HOME",
        )?;
        Self::load_mcp_checked_from(&path)
    }

    /// [`Self::load_mcp_checked`] for the settings file at `path`.
    ///
    /// # Errors
    ///
    /// As for [`Self::load_mcp_checked`], a missing home directory apart.
    pub fn load_mcp_checked_from(path: &Path) -> Result<(McpSettings, Option<String>)> {
        let Some(content) = read_settings_file(path).context(UNREADABLE_SETTINGS)? else {
            return Ok((McpSettings::default(), None));
        };
        // JSON has no NUL byte. UTF-16 and UTF-32 text does, between the
        // letters of the key names the search below looks for.
        if content.contains('\0') {
            return Err(anyhow!(
                "{} contains NUL bytes, so it is not UTF-8 text",
                path.display()
            )
            .context(UNREADABLE_SETTINGS));
        }
        match Self::parse(path, &content) {
            Ok(settings) => {
                settings.refuse_mcp_variables_in_env_maps()?;
                refuse_misplaced_selection(&content)?;
                Ok((settings.mcp, None))
            }
            Err(e) if may_select_tools(&content) => Err(e.context(
                "settings.json may configure the MCP tool selection, as it names a selection key, \
                 but cannot be loaded, so the server does not start",
            )),
            Err(e) => Ok((McpSettings::default(), Some(format!("{e:#}")))),
        }
    }

    /// Refuses a `JIRAIYA_MCP_*` variable set in an `env` map, the base one or
    /// a profile's. The server reads its tool selection from the `mcp` section
    /// and its own environment only, so a restriction written there would have
    /// no effect (rust-works/jiraiya#588). A blank value counts as unset.
    fn refuse_mcp_variables_in_env_maps(&self) -> Result<()> {
        let profiles = self.profiles.values().map(|profile| &profile.env);
        // The least name, so the same file always gives the same error.
        let Some(found) = std::iter::once(&self.env)
            .chain(profiles)
            .flatten()
            .filter(|(_, value)| !value.trim().is_empty())
            .map(|(key, _)| key.to_ascii_uppercase())
            .filter(|key| key.starts_with("JIRAIYA_MCP_"))
            .min()
        else {
            return Ok(());
        };
        // Only a selection variable's own name is repeated: it is ours, not
        // something read from the file.
        let (variable, setting) = MCP_TOOL_SELECTION_KEYS
            .iter()
            .map(|key| (format!("JIRAIYA_MCP_{}", key.to_ascii_uppercase()), *key))
            .find(|(variable, _)| *variable == found)
            .map_or_else(
                || ("a JIRAIYA_MCP_ variable".to_string(), "section".to_string()),
                |(variable, key)| (variable, format!("{key} setting")),
            );
        Err(anyhow!(
            "settings.json sets {variable} in an env map, where the server does not read it, so \
             the server does not start; use the mcp {setting} instead, or set the variable in \
             the MCP client's env block"
        ))
    }

    /// Records a bootstrap settings failure after tracing has been installed.
    /// Shares deduplication with later settings reads in the same process.
    pub fn warn_bootstrap_failure(message: &str) {
        warn_settings_fallback(&LOAD_WARN_DEDUP, message);
    }

    /// Loads settings from a specific path.
    ///
    /// # Errors
    ///
    /// When the file exists, or its existence cannot be told, and it cannot be
    /// read or parsed; a symbolic link that leads nowhere is such a file
    /// (rust-works/jiraiya#588). The error names the file and where the problem
    /// is, never any of its contents, which hold credentials.
    pub fn load_from_path<P: AsRef<Path>>(path: P) -> Result<Self> {
        let path = path.as_ref();
        match read_settings_file(path)? {
            Some(content) => Self::parse(path, &content),
            None => Ok(Self::default()),
        }
    }

    /// Parses `content`, the text of the settings file at `path`.
    fn parse(path: &Path, content: &str) -> Result<Self> {
        serde_json::from_str::<Self>(content)
            .map_err(|e| anyhow::Error::msg(describe_parse_error(&e)))
            .with_context(|| format!("Failed to parse settings file: {}", path.display()))
    }

    /// Returns the default settings path.
    ///
    /// A test build looks for it only in a home a test could have made, so
    /// that no test reaches the developer's own settings.
    pub fn get_settings_path() -> Result<PathBuf> {
        let home_dir =
            crate::utils::path::home_dir().context("Failed to determine home directory")?;
        #[cfg(test)]
        let home_dir = crate::test_support::sandboxed_home(home_dir);

        Ok(home_dir.join(".jiraiya").join("settings.json"))
    }

    /// Returns an environment variable with fallback to settings, honouring the
    /// active profile from `JIRAIYA_PROFILE`.
    pub fn get_env_var(&self, key: &str) -> Option<String> {
        self.resolve_with(&SystemEnv, active_profile_from(&SystemEnv).as_deref(), key)
    }

    /// Isolated / AWS-faithful resolution: `raw` (the process environment) wins;
    /// then the active profile's `env` if `active` is set, else the base `env`.
    /// The base map is **not** consulted when a profile is active, so a missing
    /// key fails loud rather than silently reusing a default credential against
    /// the wrong tenant.
    ///
    /// This is the pure seam: production wrappers pass `&SystemEnv`; tests pass
    /// a `MapEnv` and an explicit `active`, mutating no process-global state.
    pub fn resolve_with<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        key: &str,
    ) -> Option<String> {
        self.resolve_with_source(raw, active, key)
            .map(|(value, _)| value)
    }

    /// Resolves the four spellings of one secret (`NAME`, `NAME_FILE`,
    /// `NAME_COMMAND`, `NAME_ENV`) **together from one layer**, for the
    /// secret resolver ([`crate::utils::secret_env`], ADR-0089, ADR-0090,
    /// rust-works/jiraiya#421): the raw environment's if it sets any member
    /// (even to an empty value, which neutralises the lower layers exactly as
    /// [`Settings::resolve_with`] does); otherwise the active profile's `env`
    /// map, or the base `env` map when no profile is active. So `NAME_FILE`
    /// in the process env overrides `NAME` in settings.json, while two
    /// members in one layer are left for the resolver to reject.
    pub fn resolve_sources_with<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        keys: &SecretKeys<'_>,
    ) -> SecretSources {
        let from_raw = keys.read(|key| raw.var(key));
        if from_raw.any_present() {
            return from_raw;
        }
        let layer = match active {
            Some(name) => self.profiles.get(name).map(|p| &p.env),
            None => Some(&self.env),
        };
        layer.map_or_else(SecretSources::default, |env| {
            keys.read(|key| env.get(key).cloned())
        })
    }

    /// An [`EnvSource`] over these settings with the process environment in
    /// front and the active profile read from `JIRAIYA_PROFILE` — the
    /// borrowed form of [`SettingsEnv`], for the secret resolver.
    ///
    /// When `JIRAIYA_PROFILE` selects a profile, this is
    /// [`Settings::profile_env_source`] for it: the credential variables come
    /// from that profile's `env` map alone, as for `--profile`
    /// (rust-works/jiraiya#415).
    #[must_use]
    pub fn env_source(&self) -> SettingsEnvRef<'_> {
        self.env_source_with(&SystemEnv)
    }

    /// [`Settings::env_source`] over the injected environment `raw` instead
    /// of the process one: `raw` is the layer in front of the settings, and
    /// its `JIRAIYA_PROFILE` selects the profile. For the seams that take
    /// their environment as a parameter, so they read no process state
    /// (rust-works/jiraiya#429).
    #[must_use]
    pub fn env_source_with<'a, E: EnvSource>(&'a self, raw: &'a E) -> SettingsEnvRef<'a, E> {
        let active_profile = active_profile_from(raw);
        SettingsEnvRef {
            settings: self,
            raw,
            settings_only: active_profile.is_some(),
            active_profile,
        }
    }

    /// An [`EnvSource`] over `profile`'s `env` map that answers the
    /// credential variables (`ATLASSIAN_*`, `JIRAIYA_INSTANCE`,
    /// `JIRAIYA_ALLOW_INSECURE_HTTP`) from that map **alone**, never from the
    /// process environment; other variables resolve as for `--profile`.
    ///
    /// For a profile an MCP tool call selects (rust-works/jiraiya#176), or
    /// that `--profile` or `JIRAIYA_PROFILE` selects (rust-works/jiraiya#405,
    /// rust-works/jiraiya#415): the process environment configures a default
    /// site, and letting it win would pair that site's credentials or
    /// instance with the selected profile's. Secrets still resolve through
    /// [`secret_env`], so the profile's `_FILE`, `_COMMAND` and `_ENV` forms
    /// work (an `_ENV`'s variable is read from the process environment).
    #[must_use]
    pub fn profile_env_source(&self, profile: &str) -> SettingsEnvRef<'_> {
        self.profile_env_source_with(&SystemEnv, profile)
    }

    /// [`Settings::profile_env_source`] with the injected environment `raw`
    /// in place of the process one, for the variables the profile does not
    /// answer alone (rust-works/jiraiya#429).
    #[must_use]
    pub fn profile_env_source_with<'a, E: EnvSource>(
        &'a self,
        raw: &'a E,
        profile: &str,
    ) -> SettingsEnvRef<'a, E> {
        SettingsEnvRef {
            settings: self,
            raw,
            active_profile: Some(profile.to_string()),
            settings_only: true,
        }
    }

    /// The profile names, sorted.
    #[must_use]
    pub fn profile_names(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self.profiles.keys().map(String::as_str).collect();
        names.sort_unstable();
        names
    }

    /// Every value `key` has in this file: the base `env`, then each profile
    /// in name order. Blank values are skipped.
    #[must_use]
    pub fn values_of(&self, key: &str) -> Vec<&str> {
        let profiles = self
            .profile_names()
            .into_iter()
            .map(|name| &self.profiles[name].env);
        std::iter::once(&self.env)
            .chain(profiles)
            .filter_map(|env| env.get(key).map(String::as_str))
            .filter(|value| !value.trim().is_empty())
            .collect()
    }

    /// `key` from the layer that supplies `anchor`: `raw` when it sets
    /// `anchor`, otherwise the active profile's `env` map, or the base one
    /// ([`EnvSource::var_beside`]).
    fn resolve_beside<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        anchor: &str,
        key: &str,
    ) -> Option<String> {
        if raw.var(anchor).is_some() {
            return raw.var(key);
        }
        let layer = match active {
            Some(name) => self.profiles.get(name).map(|p| &p.env),
            None => Some(&self.env),
        };
        layer.and_then(|env| env.get(key).cloned())
    }

    /// Like [`Settings::resolve_with`], but also reports which layer supplied
    /// the value: the raw process environment, the active profile's `env`, or
    /// the base `env` (issue #1143). Same precedence, same profile isolation.
    ///
    /// A [`EnvValueSource::CliFlag`] attribution is layered on top by
    /// [`get_env_var_sourced`], which knows about flag exports; this resolver
    /// only distinguishes what it can see.
    pub fn resolve_with_source<E: EnvSource>(
        &self,
        raw: &E,
        active: Option<&str>,
        key: &str,
    ) -> Option<(String, EnvValueSource)> {
        if let Some(value) = raw.var(key) {
            return Some((value, EnvValueSource::ProcessEnv));
        }
        match active {
            Some(name) => self
                .profiles
                .get(name)
                .and_then(|p| p.env.get(key).cloned())
                .map(|value| (value, EnvValueSource::SettingsProfile(name.to_string()))),
            None => self
                .env
                .get(key)
                .cloned()
                .map(|value| (value, EnvValueSource::SettingsEnv)),
        }
    }

    /// Merges the given key/value pairs into the base `env` object of the
    /// settings file at `path` — [`Settings::upsert_env_vars_in`] with no
    /// profile.
    pub fn upsert_env_vars(path: &Path, vars: &[(&str, &str)]) -> Result<()> {
        Self::upsert_env_vars_in(path, None, vars)
    }

    /// Merges the given key/value pairs into the `env` object targeted by
    /// `profile` — `profiles.<name>.env` when `Some`, the base `env` when
    /// `None` — creating the file, its parent directory, and any missing
    /// intermediate objects as needed. Writes therefore land where
    /// [`Settings::resolve_with`] will look for them (issue #1116).
    ///
    /// A `profile` absent from the file is created rather than rejected; the
    /// CLI validates the active profile before dispatch, so this only affects
    /// library callers.
    ///
    /// The file is read and written as a generic JSON value, so every other
    /// field (other profiles, unknown keys) is preserved verbatim. Because the
    /// `env` maps hold credentials, the write is hardened: parent directory
    /// `0700`, file `0600` (see `write_settings`).
    pub fn upsert_env_vars_in(
        path: &Path,
        profile: Option<&str>,
        vars: &[(&str, &str)],
    ) -> Result<()> {
        Self::replace_env_vars_in(path, profile, vars, &[])
    }

    /// Replaces keys and removes obsolete credentials in one settings write.
    ///
    /// Preserves unrelated settings, rejects selected secret helpers before any
    /// mutation, and removes obsolete secrets' file, command and env companions.
    pub(crate) fn replace_env_vars_in(
        path: &Path,
        profile: Option<&str>,
        vars: &[(&str, &str)],
        remove: &[&str],
    ) -> Result<()> {
        // A file that cannot be read is reported as that, before the lock
        // asks for the directory.
        read_settings_file(path)?;
        let lock = Self::lock(path)?;
        Self::replace_env_vars_locked(&lock, path, profile, vars, remove)
    }

    /// Takes the lock every jiraiya write of the settings file at `path`
    /// holds while it reads the file, changes it and writes it back, so that
    /// two processes writing at once do not lose one of the changes. A write
    /// that must also do other work between its read and its write (the
    /// OAuth token refresh) takes the lock itself and writes with
    /// [`Settings::replace_env_vars_locked`].
    ///
    /// The lock is on a companion file, `settings.json.lock`, which is not
    /// replaced by a write.
    pub(crate) fn lock(path: &Path) -> Result<SettingsLock> {
        Self::lock_for(path, SETTINGS_LOCK_WAIT)
    }

    /// [`Settings::lock`], waiting up to `wait` for another process's hold.
    pub(crate) fn lock_for(path: &Path, wait: std::time::Duration) -> Result<SettingsLock> {
        let mut name = path
            .file_name()
            .map_or_else(|| "settings.json".into(), std::ffi::OsStr::to_os_string);
        name.push(".lock");
        crate::utils::fs::lock_exclusive(&path.with_file_name(name), wait).map(SettingsLock)
    }

    /// [`Settings::replace_env_vars_in`] for a caller that holds `lock`.
    pub(crate) fn replace_env_vars_locked(
        _lock: &SettingsLock,
        path: &Path,
        profile: Option<&str>,
        vars: &[(&str, &str)],
        remove: &[&str],
    ) -> Result<()> {
        let mut settings_value =
            read_settings_value(path)?.unwrap_or_else(|| serde_json::json!({}));

        let env = ensure_env_object(&mut settings_value, profile)?;
        refuse_secret_commands(env, vars.iter().map(|(key, _)| *key), profile)?;
        for key in remove {
            env.remove(*key);
            if is_secret_env_var(key) {
                env.remove(&secret_env::file_var_name(key));
                env.remove(&secret_env::command_var_name(key));
                env.remove(&secret_env::env_var_name(key));
            }
        }
        for (key, value) in vars {
            env.insert(
                (*key).to_string(),
                serde_json::Value::String((*value).to_string()),
            );
            // A registered secret's `_FILE` or `_ENV` companion in the same
            // map would make every later read a same-layer conflict
            // (ADR-0089, rust-works/jiraiya#421), so the value just written
            // replaces it.
            if is_secret_env_var(key) {
                env.remove(&secret_env::file_var_name(key));
                env.remove(&secret_env::env_var_name(key));
            }
        }

        write_settings(path, &settings_value)
    }

    /// Fails when any of the registered secrets in `keys` is fetched through
    /// a `<NAME>_COMMAND`, either in the `env` object targeted by `profile`
    /// (the check [`Settings::upsert_env_vars_in`] applies before writing) or
    /// in the process environment `raw`, which outranks whatever a login would
    /// write there and would silently shadow it. Exposed so an interactive
    /// login can refuse *before* it spends a browser flow on a token it would
    /// then be unable to use (ADR-0090). A missing file or map passes.
    pub fn ensure_secrets_replaceable(
        path: &Path,
        profile: Option<&str>,
        keys: &[&str],
        raw: &impl EnvSource,
    ) -> Result<()> {
        for key in keys.iter().copied().filter(|key| is_secret_env_var(key)) {
            let command_var = secret_env::command_var_name(key);
            if raw.var(&command_var).is_some_and(|v| !v.is_empty()) {
                anyhow::bail!(
                    "{key} is fetched by {command_var}, which is set in the environment and \
                     would shadow anything a login saved, so nothing was saved; store the new \
                     value in the store {command_var} reads, or unset {command_var} first"
                );
            }
        }
        let Some(mut settings_value) = read_settings_value(path)? else {
            return Ok(());
        };
        match env_object_mut(&mut settings_value, profile) {
            Some(env) => refuse_secret_commands(env, keys.iter().copied(), profile),
            None => Ok(()),
        }
    }

    /// Removes the given keys from the base `env` object of the settings file
    /// at `path` — [`Settings::remove_env_vars_in`] with no profile.
    pub fn remove_env_vars(path: &Path, keys: &[&str]) -> Result<bool> {
        Self::remove_env_vars_in(path, None, keys)
    }

    /// Removes the given keys from the `env` object targeted by `profile`
    /// (`profiles.<name>.env` when `Some`, the base `env` when `None`),
    /// leaving all other settings — including the same keys in other env
    /// maps — intact.
    ///
    /// Returns `true` if any key was present in the targeted map and removed
    /// (the file is rewritten, hardened as in
    /// [`Settings::upsert_env_vars_in`]), `false` when the file did not
    /// exist, the targeted map was absent, or it contained none of the keys
    /// (the file is left untouched).
    pub fn remove_env_vars_in(path: &Path, profile: Option<&str>, keys: &[&str]) -> Result<bool> {
        if read_settings_file(path)?.is_none() {
            return Ok(false);
        }
        let lock = Self::lock(path)?;
        Self::remove_env_vars_locked(&lock, path, profile, keys)
    }

    /// [`Settings::remove_env_vars_in`] for a caller that holds `lock`.
    pub(crate) fn remove_env_vars_locked(
        _lock: &SettingsLock,
        path: &Path,
        profile: Option<&str>,
        keys: &[&str],
    ) -> Result<bool> {
        let Some(mut settings_value) = read_settings_value(path)? else {
            return Ok(false);
        };

        let mut removed = false;
        if let Some(env) = env_object_mut(&mut settings_value, profile) {
            for key in keys {
                if env.remove(*key).is_some() {
                    removed = true;
                }
                // Logging out must not leave a registered secret still
                // resolvable through its `_FILE`, `_COMMAND` or `_ENV`
                // companion (ADR-0089, ADR-0090, rust-works/jiraiya#421).
                if is_secret_env_var(key) {
                    for companion in [
                        secret_env::file_var_name(key),
                        secret_env::command_var_name(key),
                        secret_env::env_var_name(key),
                    ] {
                        if env.remove(&companion).is_some() {
                            removed = true;
                        }
                    }
                }
            }
        }

        if removed {
            write_settings(path, &settings_value)?;
        }
        Ok(removed)
    }

    /// Validates that `name` is a known profile, returning a hard error that
    /// lists the known profiles (sorted) otherwise. Called once at the CLI
    /// boundary so a typo never silently falls back to base credentials.
    pub fn validate_profile(&self, name: &str) -> Result<()> {
        if self.profiles.contains_key(name) {
            return Ok(());
        }
        let known = if self.profiles.is_empty() {
            "(none)".to_string()
        } else {
            self.profile_names().join(", ")
        };
        Err(anyhow::anyhow!(
            "unknown profile '{name}'; known profiles: {known}"
        ))
    }
}

/// Navigates `root` to the env object targeted by `profile` — the base `env`
/// when `None`, `profiles.<name>.env` when `Some`. Thin specialization of
/// [`ensure_object_at`] for the two-level `env`/`profiles.<name>.env` shape.
fn ensure_env_object<'a>(
    root: &'a mut serde_json::Value,
    profile: Option<&str>,
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    match profile {
        Some(name) => ensure_object_at(root, &["profiles", name, "env"]),
        None => ensure_object_at(root, &["env"]),
    }
}

/// Navigates `root` to the env object targeted by `profile`, or `None` when
/// any node on the way is absent or not an object. Thin specialization of
/// [`object_at_mut`] for the two-level `env`/`profiles.<name>.env` shape.
fn env_object_mut<'a>(
    root: &'a mut serde_json::Value,
    profile: Option<&str>,
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    match profile {
        Some(name) => object_at_mut(root, &["profiles", name, "env"]),
        None => object_at_mut(root, &["env"]),
    }
}

/// Navigates `root` through each of `segments` in turn, creating missing
/// intermediate objects and replacing non-object nodes along the way, and
/// returns the object at the end of the path. The creating counterpart of
/// [`object_at_mut`], for upserts. Generalizes what were previously two
/// hardcoded two-level walks (`env`, `profiles.<name>.env`) to an arbitrary
/// depth, so a further settings substructure reuses the same file-handling
/// code rather than duplicating it.
fn ensure_object_at<'a>(
    root: &'a mut serde_json::Value,
    segments: &[&str],
) -> Result<&'a mut serde_json::Map<String, serde_json::Value>> {
    let mut current = root;
    for segment in segments {
        if !current
            .get(*segment)
            .is_some_and(serde_json::Value::is_object)
        {
            current[*segment] = serde_json::json!({});
        }
        current = current
            .get_mut(*segment)
            .context("Internal error: target key missing immediately after being created")?;
    }
    current
        .as_object_mut()
        .context("Internal error: target key is not an object after initialization")
}

/// Navigates `root` through each of `segments` in turn, or returns `None`
/// when any node on the way is absent or not an object. The non-creating
/// counterpart of [`ensure_object_at`], for removals.
fn object_at_mut<'a>(
    root: &'a mut serde_json::Value,
    segments: &[&str],
) -> Option<&'a mut serde_json::Map<String, serde_json::Value>> {
    let mut current = root;
    for segment in segments {
        current = current.get_mut(*segment)?;
    }
    current.as_object_mut()
}

/// Reads and parses the settings file at `path` as a generic JSON value
/// (preserving unknown fields), or `None` when there is no file, as
/// [`read_settings_file`] decides it.
fn read_settings_value(path: &Path) -> Result<Option<serde_json::Value>> {
    read_settings_file(path)?
        .map(|content| {
            serde_json::from_str(&content)
                .with_context(|| format!("Failed to parse {}", path.display()))
        })
        .transpose()
}

/// The single hardened write site for the settings file: creates the parent
/// directory `0700` and replaces the file in one step with a new owner-only
/// (`0600`) one, so there is no window where a fresh file is world-readable
/// and a failed or interrupted write leaves the old file whole (issue #603).
/// A symbolic link at `path` is followed, so the link survives.
fn write_settings(path: &Path, value: &serde_json::Value) -> Result<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            crate::utils::fs::ensure_dir_0700(parent)?;
        }
    }
    let formatted =
        serde_json::to_string_pretty(value).context("Failed to serialize settings JSON")?;
    crate::utils::fs::write_atomic_0600(path, formatted.as_bytes())
        .with_context(|| format!("Failed to write {}", path.display()))
}

/// Returns an environment variable with fallback to settings, honouring the
/// active profile from `JIRAIYA_PROFILE`.
pub fn get_env_var(key: &str) -> Result<String> {
    get_env_var_with(&SystemEnv, Settings::load, key)
}

/// Like [`get_env_var`], but also reports where the value came from.
///
/// The source is a command-line flag export, the process environment, or a
/// settings.json `env` map (issue #1143) — for warnings about
/// security-sensitive values (e.g. the claude-cli escape hatches) that
/// should name their source.
pub fn get_env_var_sourced(key: &str) -> Result<(String, EnvValueSource)> {
    get_env_var_sourced_with(&SystemEnv, Settings::load, exported_by_cli_flag(key), key)
}

/// Pure core of [`get_env_var`]: [`get_env_var_sourced_with`] with the source
/// dropped.
fn get_env_var_with<E, F>(env: &E, load: F, key: &str) -> Result<String>
where
    E: EnvSource,
    F: FnOnce() -> Result<Settings>,
{
    get_env_var_sourced_with(env, load, false, key).map(|(value, _)| value)
}

/// Pure core of [`get_env_var_sourced`]: `env` is the raw source, `load`
/// produces the settings lazily — it is invoked only on a raw-env miss,
/// preserving the no-disk fast path — and `from_cli_flag` says whether a flag
/// exported `key` this invocation (injected so tests never touch the
/// process-global flag registry). Tests inject a `MapEnv` and a closure
/// returning `Ok`/`Err` to cover both the resolved and load-failure branches
/// without touching disk.
fn get_env_var_sourced_with<E, F>(
    env: &E,
    load: F,
    from_cli_flag: bool,
    key: &str,
) -> Result<(String, EnvValueSource)>
where
    E: EnvSource,
    F: FnOnce() -> Result<Settings>,
{
    // A raw process-env hit short-circuits without loading settings from disk.
    // A flag export always lands in the process env, so the flag attribution
    // only ever applies on this branch.
    if let Some(value) = env.var(key) {
        let source = if from_cli_flag {
            EnvValueSource::CliFlag
        } else {
            EnvValueSource::ProcessEnv
        };
        return Ok((value, source));
    }
    match load() {
        Ok(settings) => settings
            .resolve_with_source(env, active_profile_from(env).as_deref(), key)
            .ok_or_else(|| anyhow::anyhow!("Environment variable not found: {key}")),
        Err(err) => {
            // If we couldn't load settings, just return the original env var error
            Err(anyhow::anyhow!("Environment variable not found: {key}").context(err))
        }
    }
}

/// Tries multiple environment variables with fallback to settings.
pub fn get_env_vars(keys: &[&str]) -> Result<String> {
    // patchcov: coverage ignore reason="process-bound: binds the real process env and the settings file on disk; get_env_vars_with is the tested core"
    get_env_vars_with(&SystemEnv, Settings::load, keys)
} // patchcov: coverage end

/// Pure core of [`get_env_vars`]: the first of `keys` that resolves wins.
fn get_env_vars_with<E, F>(env: &E, load: F, keys: &[&str]) -> Result<String>
where
    E: EnvSource,
    F: Fn() -> Result<Settings>,
{
    for key in keys {
        if let Ok(value) = get_env_var_with(env, &load, key) {
            return Ok(value);
        }
    }

    Err(anyhow::anyhow!(
        "None of the environment variables found: {keys:?}"
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {

    use super::*;
    use crate::test_support::env::MapEnv;
    use std::env;
    use std::fs;
    use tempfile::TempDir;

    /// Serialises a test that points `HOME` at a fresh tempdir (so
    /// `Settings::load()` reads a `settings.json` the test wrote) on the
    /// crate-wide [`crate::test_support::HOME_ENV_MUTEX`], and restores `HOME`
    /// and `JIRAIYA_PROFILE` when dropped.
    struct HomeGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
        home: Option<String>,
        profile: Option<String>,
        dir: TempDir,
    }

    impl HomeGuard {
        fn take() -> Self {
            let lock = crate::test_support::HOME_ENV_MUTEX
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let guard = Self {
                _lock: lock,
                home: env::var("HOME").ok(),
                profile: env::var(PROFILE_ENV_VAR).ok(),
                dir: TempDir::new().unwrap(),
            };
            env::set_var("HOME", guard.dir.path());
            env::remove_var(PROFILE_ENV_VAR);
            guard
        }
    }

    impl Drop for HomeGuard {
        fn drop(&mut self) {
            for (key, value) in [("HOME", &self.home), (PROFILE_ENV_VAR, &self.profile)] {
                match value {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
    }

    /// Builds a `Settings` with a base `env` and one profile, for the pure
    /// resolver tests (no disk, no process env).
    fn settings_with_profile() -> Settings {
        let mut base = HashMap::new();
        base.insert("ATLASSIAN_EMAIL".to_string(), "base@x.com".to_string());
        base.insert("SHARED".to_string(), "base-shared".to_string());

        let mut work_env = HashMap::new();
        work_env.insert("ATLASSIAN_EMAIL".to_string(), "me@work.com".to_string());

        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });

        Settings {
            env: base,
            profiles,
            ..Settings::default()
        }
    }

    #[test]
    fn settings_load_from_path() {
        // Create a temporary directory (use current dir to avoid TMPDIR issues in tarpaulin)
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let settings_path = temp_dir.path().join("settings.json");

        // Create a test settings file
        let settings_json = r#"{
            "env": {
                "TEST_VAR": "test_value",
                "CLAUDE_API_KEY": "test_api_key"
            }
        }"#;
        fs::write(&settings_path, settings_json).unwrap();

        // Load settings
        let settings = Settings::load_from_path(&settings_path).unwrap();

        // Check env vars
        assert_eq!(settings.env.get("TEST_VAR").unwrap(), "test_value");
        assert_eq!(settings.env.get("CLAUDE_API_KEY").unwrap(), "test_api_key");
    }

    #[test]
    fn load_warn_dedup_warns_once_per_distinct_failure() {
        let dedup = LoadWarnDedup::new();
        assert!(dedup.observe(Some("broken A")));
        assert!(!dedup.observe(Some("broken A")), "a repeat is silent");
        assert!(dedup.observe(Some("broken B")), "a new failure warns");
        assert!(!dedup.observe(Some("broken B")));
    }

    #[test]
    fn load_warn_dedup_rewarns_after_a_successful_load() {
        // A long-lived process must warn again if the file is fixed and then
        // broken again, even with an identical error message.
        let dedup = LoadWarnDedup::new();
        assert!(dedup.observe(Some("broken")));
        assert!(!dedup.observe(None), "a success never warns");
        assert!(dedup.observe(Some("broken")));
    }

    #[test]
    fn load_or_warn_default_warns_and_falls_back_when_settings_json_fails_to_parse() {
        // The shared loader every non-`Result` call site now uses (issue
        // #1744) — a missing settings.json resolves to defaults with no
        // warning (the ordinary case); this covers "file exists but doesn't
        // parse", which must warn rather than silently drop configuration.
        let guard = HomeGuard::take();
        let settings_dir = guard.dir.path().join(".jiraiya");
        fs::create_dir_all(&settings_dir).unwrap();
        fs::write(settings_dir.join("settings.json"), "{not valid json").unwrap();

        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let settings = Settings::load_or_warn_default();
            assert!(settings.env.is_empty());
            assert!(settings.profiles.is_empty());
        });
        assert!(logs.contains("settings.json"), "{logs}");
    }

    #[test]
    fn a_settings_fallback_is_warned_about_once_per_distinct_failure() {
        let dedup = LoadWarnDedup::new();
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            warn_settings_fallback(&dedup, "broken A");
            warn_settings_fallback(&dedup, "broken A");
            warn_settings_fallback(&dedup, "broken B");
        });
        assert_eq!(logs.matches("broken A").count(), 1, "{logs}");
        assert_eq!(logs.matches("broken B").count(), 1, "{logs}");
        assert!(logs.contains("falling back to default settings"), "{logs}");
    }

    #[test]
    fn a_warning_nothing_receives_does_not_suppress_a_later_one() {
        // rust-works/jiraiya#522: the MCP server read a broken file before it
        // installed tracing, and the dedup then silenced every later read.
        let dedup = LoadWarnDedup::new();
        tracing::subscriber::with_default(tracing::subscriber::NoSubscriber::default(), || {
            warn_settings_fallback(&dedup, "broken");
        });
        let filtered = crate::test_support::capture_at(tracing::Level::ERROR, || {
            warn_settings_fallback(&dedup, "broken");
        });
        assert!(filtered.is_empty(), "{filtered}");
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            warn_settings_fallback(&dedup, "broken");
            warn_settings_fallback(&dedup, "broken");
        });
        assert_eq!(logs.matches("broken").count(), 1, "{logs}");
    }

    /// rust-works/jiraiya#522: the file holds credentials, so a parse error
    /// says what kind of mistake is where, and quotes none of the file.
    #[test]
    fn a_parse_error_names_the_position_without_quoting_the_file() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (contents, expected) in [
            (r#"{ "env": "sekrit" }"#, "invalid type at line 1 column 17"),
            (
                r#"{ "env": { "ATLASSIAN_API_TOKEN": 8675309 } }"#,
                "invalid type at line 1 column 41",
            ),
            (
                r#"{ "profiles": { "work": "sekrit" } }"#,
                "invalid type at line 1 column 32",
            ),
            (r#""sekrit""#, "invalid type at line 1 column 8"),
            (
                r#"{ "mcp": { "max_response_bytes": -8675309 } }"#,
                "invalid value at line 1 column ",
            ),
            (
                // A value that imitates the rest of serde's message.
                r#"{ "env": "sekrit, expected a map at line 9 column 9" }"#,
                "invalid type at line 1 column ",
            ),
            (
                r#"{ "env": {}, "env": { "A": "sekrit" } }"#,
                "duplicate field at line 1 column ",
            ),
            (
                r#"{ "env": { "A": "sekrit" "B": "" } }"#,
                "expected `,` or `}` at line 1 column 26",
            ),
            (
                r#"{ "env": { "A": "sekrit"#,
                "EOF while parsing a string at line 1 column 23",
            ),
        ] {
            fs::write(&path, contents).unwrap();
            let message = format!("{:#}", Settings::load_from_path(&path).unwrap_err());
            let prefix = format!("Failed to parse settings file: {}: ", path.display());
            assert!(message.starts_with(&prefix), "no path in {message}");
            let detail = &message[prefix.len()..];
            assert!(detail.starts_with(expected), "{contents}: {detail}");
            assert!(
                !detail.contains("sekrit") && !detail.contains("8675309"),
                "{contents}: {detail}"
            );
        }
    }

    #[test]
    fn warn_bootstrap_failure_reports_the_failure_it_is_handed() {
        // The bootstrap load in `main` fails before tracing exists, so it hands
        // its error over afterwards. Repeat suppression is asserted above on a
        // private dedup: doing it here would race every parallel test whose
        // successful load resets the process-wide one.
        let message = "Failed to parse settings file: /bootstrap-test/settings.json";
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            Settings::warn_bootstrap_failure(message);
        });
        assert!(logs.contains("/bootstrap-test/settings.json"), "{logs}");
    }

    #[test]
    fn settings_get_env_var() {
        // `get_env_var` reads the process environment, `JIRAIYA_PROFILE`
        // included, which other tests set under this lock; the guard clears
        // it for the test (rust-works/jiraiya#429).
        let _guard = HomeGuard::take();
        // Create a temporary directory (use current dir to avoid TMPDIR issues in tarpaulin)
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let settings_path = temp_dir.path().join("settings.json");

        // Create a test settings file
        let settings_json = r#"{
            "env": {
                "TEST_VAR": "test_value",
                "CLAUDE_API_KEY": "test_api_key"
            }
        }"#;
        fs::write(&settings_path, settings_json).unwrap();

        // Load settings
        let settings = Settings::load_from_path(&settings_path).unwrap();

        // Set actual environment variable
        env::set_var("TEST_VAR_ENV", "env_value");

        // Test precedence - env var should take precedence
        env::set_var("TEST_VAR", "env_override");
        assert_eq!(settings.get_env_var("TEST_VAR").unwrap(), "env_override");

        // Test fallback to settings
        env::remove_var("TEST_VAR"); // Remove from environment
        assert_eq!(settings.get_env_var("TEST_VAR").unwrap(), "test_value");

        // Test actual env var
        assert_eq!(settings.get_env_var("TEST_VAR_ENV").unwrap(), "env_value");

        // Clean up
        env::remove_var("TEST_VAR_ENV");
    }

    // ── profile resolution (pure: MapEnv raw env, explicit active profile) ──

    #[test]
    fn resolve_no_profile_uses_base_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings
                .resolve_with(&raw, None, "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("base@x.com")
        );
    }

    #[test]
    fn resolve_active_profile_uses_profile_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings
                .resolve_with(&raw, Some("work"), "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("me@work.com")
        );
    }

    #[test]
    fn resolve_active_profile_does_not_consult_base() {
        // Isolated / AWS-faithful: a key present only in base is invisible while
        // a profile is active — fail loud rather than reuse a default token.
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(settings.resolve_with(&raw, Some("work"), "SHARED"), None);
    }

    #[test]
    fn resolve_process_env_wins_over_profile_and_base() {
        let settings = settings_with_profile();
        let raw = MapEnv::new().with("ATLASSIAN_EMAIL", "cli@x.com");
        assert_eq!(
            settings
                .resolve_with(&raw, Some("work"), "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("cli@x.com")
        );
        assert_eq!(
            settings
                .resolve_with(&raw, None, "ATLASSIAN_EMAIL")
                .as_deref(),
            Some("cli@x.com")
        );
    }

    #[test]
    fn resolve_unknown_active_profile_yields_none() {
        // An unknown name never falls back to base; validation catches it at the
        // CLI boundary, but the resolver itself stays isolated.
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with(&raw, Some("nope"), "ATLASSIAN_EMAIL"),
            None
        );
    }

    // ── pair resolution (issue #2006: NAME / NAME_FILE per layer) ──

    #[test]
    fn upsert_of_a_secret_replaces_its_file_companion_in_the_same_map() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_PAT_FILE": "/run/k", "OTHER_FILE": "/keep"},
                "profiles": {"work": {"env": {"ATLASSIAN_PAT_FILE": "/w"}}}}"#,
        )
        .unwrap();

        Settings::upsert_env_vars_in(&path, None, &[("ATLASSIAN_PAT", "v")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["ATLASSIAN_PAT"], "v");
        assert!(val["env"].get("ATLASSIAN_PAT_FILE").is_none());
        // Non-secret keys and other maps are untouched.
        assert_eq!(val["env"]["OTHER_FILE"], "/keep");
        assert_eq!(val["profiles"]["work"]["env"]["ATLASSIAN_PAT_FILE"], "/w");
    }

    #[test]
    fn remove_of_a_secret_also_removes_its_file_companion() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"ATLASSIAN_PAT_FILE": "/run/k"}}"#).unwrap();

        assert!(Settings::remove_env_vars_in(&path, None, &["ATLASSIAN_PAT"]).unwrap());
        assert!(read_json(&path)["env"].get("ATLASSIAN_PAT_FILE").is_none());
    }

    #[test]
    fn writes_replace_and_removals_drop_a_secrets_env_companion() {
        // A login replaces an `_ENV` in the map it writes, as it does a
        // `_FILE`; removing the secret (the other mode, or a logout) drops
        // it (rust-works/jiraiya#421).
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_PAT_ENV": "WORK_PAT", "ATLASSIAN_API_TOKEN_ENV": "T",
                        "OTHER_ENV": "keep"},
                "profiles": {"work": {"env": {"ATLASSIAN_PAT_ENV": "W"}}}}"#,
        )
        .unwrap();

        Settings::replace_env_vars_in(
            &path,
            None,
            &[("ATLASSIAN_PAT", "v")],
            &["ATLASSIAN_API_TOKEN"],
        )
        .unwrap();
        let val = read_json(&path);
        assert_eq!(val["env"]["ATLASSIAN_PAT"], "v");
        assert!(val["env"].get("ATLASSIAN_PAT_ENV").is_none());
        assert!(val["env"].get("ATLASSIAN_API_TOKEN_ENV").is_none());
        assert_eq!(val["env"]["OTHER_ENV"], "keep");
        assert_eq!(val["profiles"]["work"]["env"]["ATLASSIAN_PAT_ENV"], "W");

        assert!(Settings::remove_env_vars_in(&path, Some("work"), &["ATLASSIAN_PAT"]).unwrap());
        assert!(read_json(&path)["profiles"]["work"]["env"]
            .get("ATLASSIAN_PAT_ENV")
            .is_none());
    }

    #[test]
    fn a_profiles_env_companion_reads_its_variable_from_the_process() {
        use crate::utils::secret_env::{secret_var, SecretEnvError};
        // `PATH` is set in every test process, so nothing is mutated; a
        // variable only the profile's map sets is not found (#421).
        let process_path = std::env::var("PATH").unwrap();
        let settings: Settings = serde_json::from_str(
            r#"{"profiles": {
                "p": {"env": {"ATLASSIAN_PAT_ENV": "PATH"}},
                "q": {"env": {"ATLASSIAN_PAT_ENV": "JIRAIYA_I421_ONLY_IN_SETTINGS",
                              "JIRAIYA_I421_ONLY_IN_SETTINGS": "from-settings"}}}}"#,
        )
        .unwrap();
        let got = secret_var(&settings.profile_env_source("p"), "ATLASSIAN_PAT")
            .unwrap()
            .unwrap();
        assert_eq!(got.expose_secret(), process_path);
        let err = secret_var(&settings.profile_env_source("q"), "ATLASSIAN_PAT").unwrap_err();
        assert!(matches!(err, SecretEnvError::EnvNameUnset { .. }), "{err}");

        // The owned form reads the process environment too.
        let owned = SettingsEnv::from_settings(settings, Some("p"));
        assert_eq!(owned.process_var("PATH"), Some(process_path));
        assert!(owned
            .var_sources(&SecretKeys {
                value: "ATLASSIAN_PAT",
                file: "ATLASSIAN_PAT_FILE",
                command: "ATLASSIAN_PAT_COMMAND",
                env: "ATLASSIAN_PAT_ENV",
            })
            .env
            .is_some());
    }

    #[test]
    fn upsert_of_a_secret_refuses_when_its_command_is_set_in_the_same_map() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let before = r#"{"env": {"ATLASSIAN_PAT_COMMAND": "op read op://v/dd"},
                "profiles": {"work": {"env": {"ATLASSIAN_PAT_COMMAND": "/w"}}}}"#;
        fs::write(&path, before).unwrap();

        let err = Settings::upsert_env_vars_in(
            &path,
            None,
            &[("EXAMPLE_SETTING", "eu"), ("ATLASSIAN_PAT", "s3cr3t-value")],
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ATLASSIAN_PAT_COMMAND"), "{err}");
        assert!(err.contains("nothing was saved"), "{err}");
        assert!(!err.contains("s3cr3t-value"), "the value leaked: {err}");
        assert!(!err.contains("op read"), "the command leaked: {err}");
        // Nothing was written, not even the non-secret key that came first.
        assert_eq!(fs::read_to_string(&path).unwrap(), before);

        // The profile's map is judged on its own.
        let err = Settings::upsert_env_vars_in(&path, Some("work"), &[("ATLASSIAN_PAT", "v")])
            .unwrap_err()
            .to_string();
        assert!(err.contains("profiles.work.env"), "{err}");
    }

    #[test]
    fn upsert_ignores_an_empty_command_and_other_maps_commands() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_PAT_COMMAND": ""},
                "profiles": {"work": {"env": {"ATLASSIAN_API_TOKEN_COMMAND": "/w"}}}}"#,
        )
        .unwrap();
        Settings::upsert_env_vars_in(&path, None, &[("ATLASSIAN_PAT", "v")]).unwrap();
        assert_eq!(read_json(&path)["env"]["ATLASSIAN_PAT"], "v");
        // A command in another map, or for a non-secret key, never blocks.
        Settings::upsert_env_vars_in(&path, None, &[("ATLASSIAN_API_TOKEN", "v")]).unwrap();
        Settings::upsert_env_vars_in(&path, None, &[("EXAMPLE_SETTING", "eu")]).unwrap();
    }

    /// rust-works/jiraiya#603: a write replaces the file in one step, so a
    /// symbolic link at its path survives, and no temporary file is left.
    #[cfg(unix)]
    #[test]
    fn a_write_follows_a_symlinked_settings_file_and_leaves_no_temporary() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let real = tmp.path().join("dotfiles/settings.json");
        fs::create_dir_all(real.parent().unwrap()).unwrap();
        fs::write(&real, r#"{"env": {"KEEP": "me"}}"#).unwrap();
        let link = tmp.path().join("home/.jiraiya/settings.json");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&real, &link).unwrap();

        Settings::upsert_env_vars_in(&link, None, &[("ATLASSIAN_PAT", "v")]).unwrap();
        Settings::remove_env_vars_in(&link, None, &["KEEP"]).unwrap();

        assert!(fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink());
        let value = read_json(&real);
        assert_eq!(value["env"]["ATLASSIAN_PAT"], "v");
        assert!(value["env"].get("KEEP").is_none());
        assert_eq!(
            fs::metadata(&real).unwrap().permissions().mode() & 0o777,
            0o600
        );
        for dir in [real.parent().unwrap(), link.parent().unwrap()] {
            let leftovers: Vec<_> = fs::read_dir(dir)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .filter(|name| name.ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
        }
    }

    /// rust-works/jiraiya#603: two writers do not lose each other's changes.
    #[test]
    fn concurrent_writers_each_keep_their_own_change() {
        let (_tmp, path) = temp_settings_path();
        let path = std::sync::Arc::new(path);
        let threads: Vec<_> = (0..8)
            .map(|i| {
                let path = std::sync::Arc::clone(&path);
                std::thread::spawn(move || {
                    let key = format!("KEY_{i}");
                    Settings::upsert_env_vars_in(&path, None, &[(key.as_str(), "v")]).unwrap();
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        let value = read_json(&path);
        for i in 0..8 {
            assert_eq!(value["env"][format!("KEY_{i}")], "v", "KEY_{i}");
        }
    }

    #[test]
    fn a_held_lock_blocks_a_second_taker_until_it_is_released() {
        let (_tmp, path) = temp_settings_path();
        let first = Settings::lock(&path).unwrap();
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        assert!(path.with_file_name(format!("{name}.lock")).exists());
        let waiter = std::thread::spawn(move || {
            Settings::lock(&path).map(drop).unwrap();
        });
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert!(!waiter.is_finished());
        drop(first);
        waiter.join().unwrap();
    }

    #[test]
    fn ensure_secrets_replaceable_is_the_same_check_without_writing() {
        let (_tmp, path) = temp_settings_path();
        let none = MapEnv::new();
        // A missing file passes.
        Settings::ensure_secrets_replaceable(&path, None, &["ATLASSIAN_PAT"], &none).unwrap();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"ATLASSIAN_PAT_COMMAND": "/c"}}"#).unwrap();
        assert!(
            Settings::ensure_secrets_replaceable(&path, None, &["ATLASSIAN_PAT"], &none).is_err()
        );
        // Another key, another map, or an absent map passes.
        Settings::ensure_secrets_replaceable(&path, None, &["ATLASSIAN_API_TOKEN"], &none).unwrap();
        Settings::ensure_secrets_replaceable(&path, Some("work"), &["ATLASSIAN_PAT"], &none)
            .unwrap();

        // A command exported in the process environment shadows whatever a
        // login would write, so it is refused even when settings.json is clean.
        let (_tmp2, clean) = temp_settings_path();
        let exported = MapEnv::new().with("ATLASSIAN_PAT_COMMAND", "op read op://v/dd");
        let err = Settings::ensure_secrets_replaceable(&clean, None, &["ATLASSIAN_PAT"], &exported)
            .unwrap_err()
            .to_string();
        assert!(err.contains("set in the environment"), "{err}");
        assert!(!err.contains("op read"), "{err}");
        Settings::ensure_secrets_replaceable(&clean, None, &["ATLASSIAN_API_TOKEN"], &exported)
            .unwrap();
    }

    #[test]
    fn remove_of_a_secret_also_removes_its_command_companion() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"ATLASSIAN_PAT_COMMAND": "/c", "OTHER_COMMAND": "/keep"}}"#,
        )
        .unwrap();

        assert!(Settings::remove_env_vars_in(&path, None, &["ATLASSIAN_PAT"]).unwrap());
        let val = read_json(&path);
        assert!(val["env"].get("ATLASSIAN_PAT_COMMAND").is_none());
        assert_eq!(val["env"]["OTHER_COMMAND"], "/keep");
    }

    fn settings_with_env(base: &[(&str, &str)], work: &[(&str, &str)]) -> Settings {
        let map = |pairs: &[(&str, &str)]| {
            pairs
                .iter()
                .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
                .collect::<HashMap<_, _>>()
        };
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: map(work) });
        Settings {
            env: map(base),
            profiles,
            ..Settings::default()
        }
    }

    /// The four spellings of `K` in these tests.
    const K: SecretKeys<'static> = SecretKeys {
        value: "K",
        file: "K_FILE",
        command: "K_COMMAND",
        env: "K_ENV",
    };

    /// A [`SecretSources`] from `(value, file, command, env)`.
    fn sources(
        value: Option<&str>,
        file: Option<&str>,
        command: Option<&str>,
        env: Option<&str>,
    ) -> SecretSources {
        SecretSources {
            value: value.map(str::to_string),
            file: file.map(str::to_string),
            command: command.map(str::to_string),
            env: env.map(str::to_string),
        }
    }

    #[test]
    fn resolve_sources_takes_the_process_env_layer_over_settings() {
        // `NAME_FILE` in the process env beats `NAME` in settings.json: the
        // layers never mix, so this is not a conflict.
        let settings = settings_with_env(&[("K", "from-settings")], &[]);
        let raw = MapEnv::new().with("K_FILE", "/run/k");
        assert_eq!(
            settings.resolve_sources_with(&raw, None, &K),
            sources(None, Some("/run/k"), None, None)
        );
        // So does `NAME_COMMAND`, over both settings members.
        let settings = settings_with_env(&[("K", "v"), ("K_FILE", "/f")], &[]);
        let raw = MapEnv::new().with("K_COMMAND", "/bin/op");
        assert_eq!(
            settings.resolve_sources_with(&raw, None, &K),
            sources(None, None, Some("/bin/op"), None)
        );
        // And `NAME_ENV` (rust-works/jiraiya#421).
        let raw = MapEnv::new().with("K_ENV", "WORK_K");
        assert_eq!(
            settings.resolve_sources_with(&raw, None, &K),
            sources(None, None, None, Some("WORK_K"))
        );
    }

    #[test]
    fn resolve_sources_falls_back_to_one_settings_layer_together() {
        let settings = settings_with_env(
            &[
                ("K", "v"),
                ("K_FILE", "/f"),
                ("K_COMMAND", "/c"),
                ("K_ENV", "E"),
            ],
            &[("K_FILE", "/w")],
        );
        let raw = MapEnv::new();
        // All four in the base layer come back together (the resolver rejects it).
        assert_eq!(
            settings.resolve_sources_with(&raw, None, &K),
            sources(Some("v"), Some("/f"), Some("/c"), Some("E"))
        );
        // A profile replaces the base layer entirely.
        assert_eq!(
            settings.resolve_sources_with(&raw, Some("work"), &K),
            sources(None, Some("/w"), None, None)
        );
        assert_eq!(
            settings.resolve_sources_with(&raw, Some("nope"), &K),
            SecretSources::default()
        );
    }

    #[test]
    fn resolve_sources_empty_process_env_value_neutralises_settings() {
        // Matches `resolve_with`: an exported `K=` shadows the settings layer.
        let settings = settings_with_env(&[("K", "from-settings")], &[]);
        let raw = MapEnv::new().with("K", "");
        assert_eq!(
            settings.resolve_sources_with(&raw, None, &K),
            sources(Some(""), None, None, None)
        );
    }

    #[test]
    fn secret_resolver_over_settings_layers() {
        use crate::utils::secret_env::{secret_var, SecretEnvError};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("key");
        std::fs::write(&path, "from-file\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        let path = path.to_str().unwrap();

        struct Layered<'a>(&'a Settings, MapEnv);
        impl EnvSource for Layered<'_> {
            fn var(&self, key: &str) -> Option<String> {
                self.0.resolve_with(&self.1, None, key)
            }
            fn var_sources(&self, keys: &SecretKeys<'_>) -> SecretSources {
                self.0.resolve_sources_with(&self.1, None, keys)
            }
        }

        // Env file overrides a settings value.
        let settings = settings_with_env(&[("ATLASSIAN_PAT", "from-settings")], &[]);
        let env = Layered(&settings, MapEnv::new().with("ATLASSIAN_PAT_FILE", path));
        let got = secret_var(&env, "ATLASSIAN_PAT").unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // A settings `_FILE` works on its own.
        let settings = settings_with_env(&[("ATLASSIAN_PAT_FILE", path)], &[]);
        let env = Layered(&settings, MapEnv::new());
        let got = secret_var(&env, "ATLASSIAN_PAT").unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // Both in settings is a conflict.
        let settings =
            settings_with_env(&[("ATLASSIAN_PAT", "v"), ("ATLASSIAN_PAT_FILE", path)], &[]);
        let env = Layered(&settings, MapEnv::new());
        assert!(matches!(
            secret_var(&env, "ATLASSIAN_PAT").unwrap_err(),
            SecretEnvError::Conflict { .. }
        ));
        // secret_var only ever reads var_sources; var itself must still resolve
        // through the same settings/profile chain for other EnvSource callers.
        assert_eq!(env.var("ATLASSIAN_PAT"), Some("v".to_string()));
    }

    #[test]
    fn settings_env_ref_var_falls_back_to_the_settings_layer() {
        // SettingsEnvRef::var is EnvSource's required method; secret_var and
        // secret_var_is_set (its only production callers) read var_sources alone,
        // so this exercises it directly against the same fallback chain
        // SettingsEnv::var uses.
        let settings =
            settings_with_env(&[("JIRAIYA_TEST_SETTINGS_ENV_REF_K", "from-settings")], &[]);
        // An injected, empty environment: the process one would let a test
        // that sets `JIRAIYA_PROFILE` select a profile here
        // (rust-works/jiraiya#429).
        let raw = MapEnv::new();
        let env_ref = settings.env_source_with(&raw);
        assert_eq!(
            env_ref.var("JIRAIYA_TEST_SETTINGS_ENV_REF_K"),
            Some("from-settings".to_string())
        );
        assert_eq!(env_ref.var("JIRAIYA_TEST_SETTINGS_ENV_REF_MISSING"), None);
    }

    #[test]
    fn settings_env_from_settings_wraps_loaded_settings_without_a_disk_read() {
        let mut base = HashMap::new();
        base.insert(
            "JIRAIYA_TEST_FROM_SETTINGS_K".to_string(),
            "from-base".to_string(),
        );
        let mut work_env = HashMap::new();
        work_env.insert(
            "JIRAIYA_TEST_FROM_SETTINGS_K".to_string(),
            "from-work".to_string(),
        );
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });
        let settings = Settings {
            env: base,
            profiles,
            ..Settings::default()
        };

        let no_profile = SettingsEnv::from_settings(settings, None);
        assert_eq!(
            no_profile.var("JIRAIYA_TEST_FROM_SETTINGS_K"),
            Some("from-base".to_string())
        );
        assert_eq!(no_profile.var("JIRAIYA_TEST_FROM_SETTINGS_MISSING"), None);
    }

    #[test]
    fn settings_env_from_settings_honours_the_given_profile() {
        let mut work_env = HashMap::new();
        work_env.insert(
            "JIRAIYA_TEST_FROM_SETTINGS_PROFILE_K".to_string(),
            "from-work".to_string(),
        );
        let mut profiles = HashMap::new();
        profiles.insert("work".to_string(), Profile { env: work_env });
        let settings = Settings {
            profiles,
            ..Settings::default()
        };

        let env = SettingsEnv::from_settings(settings, Some("work"));
        assert_eq!(
            env.var("JIRAIYA_TEST_FROM_SETTINGS_PROFILE_K"),
            Some("from-work".to_string())
        );
    }

    // ── sourced resolution (issue #1143: provenance for warnings) ──

    #[test]
    fn resolve_with_source_process_env_is_process_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new().with("ATLASSIAN_EMAIL", "cli@x.com");
        assert_eq!(
            settings.resolve_with_source(&raw, None, "ATLASSIAN_EMAIL"),
            Some(("cli@x.com".to_string(), EnvValueSource::ProcessEnv))
        );
    }

    #[test]
    fn resolve_with_source_base_env_is_settings_env() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with_source(&raw, None, "ATLASSIAN_EMAIL"),
            Some(("base@x.com".to_string(), EnvValueSource::SettingsEnv))
        );
    }

    #[test]
    fn resolve_with_source_profile_env_names_profile() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(
            settings.resolve_with_source(&raw, Some("work"), "ATLASSIAN_EMAIL"),
            Some((
                "me@work.com".to_string(),
                EnvValueSource::SettingsProfile("work".to_string())
            ))
        );
    }

    #[test]
    fn resolve_with_source_missing_key_is_none() {
        let settings = settings_with_profile();
        let raw = MapEnv::new();
        assert_eq!(settings.resolve_with_source(&raw, None, "MISSING"), None);
    }

    #[test]
    fn env_value_source_display_names_each_layer() {
        assert_eq!(EnvValueSource::CliFlag.to_string(), "command-line flag");
        assert_eq!(
            EnvValueSource::ProcessEnv.to_string(),
            "process environment variable (e.g. a shell export)"
        );
        assert_eq!(
            EnvValueSource::SettingsEnv.to_string(),
            "the env map in $HOME/.jiraiya/settings.json"
        );
        assert_eq!(
            EnvValueSource::SettingsProfile("work".to_string()).to_string(),
            "the profile 'work' env map in $HOME/.jiraiya/settings.json"
        );
    }

    /// rust-works/jiraiya#176: a profile an MCP tool call selects answers its
    /// credential variables itself, while jiraiya's other settings still
    /// come from the raw environment first.
    #[test]
    fn profile_env_source_isolates_only_the_credential_variables() {
        let settings: Settings = serde_json::from_str(
            r#"{"env": {"ATLASSIAN_I176_ONLY_BASE": "base"},
                "profiles": {"p": {"env": {
                    "ATLASSIAN_I176_CRED": "profile",
                    "ATLASSIAN_I176_CRED_FILE": "/profile/file",
                    "JIRAIYA_I176_TUNING": "profile"}}}}"#,
        )
        .unwrap();
        let raw = MapEnv::new()
            .with("ATLASSIAN_I176_CRED", "process")
            .with("JIRAIYA_I176_TUNING", "process");
        let env = settings.profile_env_source_with(&raw, "p");
        assert_eq!(env.var("ATLASSIAN_I176_CRED").as_deref(), Some("profile"));
        assert_eq!(env.var("JIRAIYA_I176_TUNING").as_deref(), Some("process"));
        assert_eq!(env.var("ATLASSIAN_I176_ONLY_BASE"), None);
        assert_eq!(
            env.var_sources(&SecretKeys {
                value: "ATLASSIAN_I176_CRED",
                file: "ATLASSIAN_I176_CRED_FILE",
                command: "ATLASSIAN_I176_CRED_COMMAND",
                env: "ATLASSIAN_I176_CRED_ENV",
            }),
            sources(Some("profile"), Some("/profile/file"), None, None)
        );
        let tuning_sources = env.var_sources(&SecretKeys {
            value: "JIRAIYA_I176_TUNING",
            file: "X_I176_FILE",
            command: "X_I176_CMD",
            env: "X_I176_ENV",
        });
        assert_eq!(tuning_sources.value.as_deref(), Some("process"));
        // The raw layer answers `process_var` even for a credential-shaped
        // name the profile's map also sets (#421).
        assert_eq!(
            env.process_var("ATLASSIAN_I176_CRED").as_deref(),
            Some("process")
        );
        assert_eq!(env.active_profile(), Some("p"));
    }

    /// rust-works/jiraiya#429: an injected environment is the whole raw
    /// layer, `JIRAIYA_PROFILE` included, so a seam handed one reads no
    /// process state.
    #[test]
    fn env_source_with_reads_the_injected_environment_alone() {
        let settings = settings_with_env(
            &[("ATLASSIAN_I429", "base"), ("JIRAIYA_I429", "base")],
            &[("ATLASSIAN_I429", "work"), ("JIRAIYA_I429", "work")],
        );
        // No profile: the raw layer wins over the base `env`.
        let raw = MapEnv::new().with("JIRAIYA_I429", "raw");
        let env = settings.env_source_with(&raw);
        assert_eq!(env.active_profile(), None);
        assert_eq!(env.var("JIRAIYA_I429").as_deref(), Some("raw"));
        assert_eq!(env.var("ATLASSIAN_I429").as_deref(), Some("base"));
        let keys = SecretKeys {
            value: "JIRAIYA_I429",
            file: "JIRAIYA_I429_FILE",
            command: "JIRAIYA_I429_COMMAND",
            env: "JIRAIYA_I429_ENV",
        };
        assert_eq!(env.var_sources(&keys).value.as_deref(), Some("raw"));
        assert_eq!(env.process_var("JIRAIYA_I429").as_deref(), Some("raw"));

        // The injected `JIRAIYA_PROFILE` selects the profile, which then
        // answers its credential variables alone.
        let raw = MapEnv::new()
            .with(PROFILE_ENV_VAR, "work")
            .with("ATLASSIAN_I429", "raw");
        let env = settings.env_source_with(&raw);
        assert_eq!(env.active_profile(), Some("work"));
        assert_eq!(env.var("ATLASSIAN_I429").as_deref(), Some("work"));
        assert_eq!(env.var("JIRAIYA_I429").as_deref(), Some("work"));
    }

    #[test]
    fn a_settings_env_ref_debug_names_its_profile_but_no_value() {
        let settings = settings_with_env(
            &[("ATLASSIAN_API_TOKEN", "base-secret")],
            &[("ATLASSIAN_PAT", "work-secret")],
        );
        let raw = MapEnv::new().with("ATLASSIAN_PAT", "raw-secret");
        let debug = format!("{:?}", settings.profile_env_source_with(&raw, "work"));
        assert_eq!(
            debug,
            r#"SettingsEnvRef { active_profile: Some("work"), settings_only: true, .. }"#
        );
    }

    /// The source built over the process environment can still be held
    /// across an `.await` in a spawned task, as before it took a raw layer.
    #[test]
    fn a_settings_env_ref_over_the_process_environment_is_send_and_sync() {
        fn send_and_sync<T: Send + Sync>(_: &T) {}
        send_and_sync(&Settings::default().env_source());
    }

    #[test]
    fn values_of_lists_a_key_across_the_base_and_every_profile() {
        let settings: Settings = serde_json::from_str(
            r#"{"env": {"K": "base"},
                "profiles": {"b": {"env": {"K": "two"}}, "a": {"env": {"K": " "}},
                             "c": {"env": {}}}}"#,
        )
        .unwrap();
        assert_eq!(settings.profile_names(), ["a", "b", "c"]);
        assert_eq!(settings.values_of("K"), ["base", "two"]);
        assert!(Settings::default().values_of("K").is_empty());
    }

    #[test]
    fn active_profile_from_reads_and_trims_empty() {
        assert_eq!(active_profile_from(&MapEnv::new()), None);
        assert_eq!(
            active_profile_from(&MapEnv::new().with(PROFILE_ENV_VAR, "")),
            None
        );
        assert_eq!(
            active_profile_from(&MapEnv::new().with(PROFILE_ENV_VAR, " \t")),
            None
        );
        assert_eq!(
            active_profile_from(&MapEnv::new().with(PROFILE_ENV_VAR, "work")).as_deref(),
            Some("work")
        );
    }

    #[test]
    fn profile_suffix_names_profile_or_is_empty() {
        assert_eq!(profile_suffix(None), "");
        assert_eq!(profile_suffix(Some("work")), " (profile 'work')");
    }

    #[test]
    fn validate_profile_accepts_known() {
        assert!(settings_with_profile().validate_profile("work").is_ok());
    }

    #[test]
    fn validate_profile_rejects_unknown_and_lists_sorted() {
        let mut settings = settings_with_profile();
        settings
            .profiles
            .insert("personal".to_string(), Profile::default());
        let err = settings.validate_profile("wrok").unwrap_err().to_string();
        assert_eq!(
            err,
            "unknown profile 'wrok'; known profiles: personal, work"
        );
    }

    #[test]
    fn validate_profile_reports_none_when_empty() {
        let settings = Settings::default();
        let err = settings.validate_profile("work").unwrap_err().to_string();
        assert_eq!(err, "unknown profile 'work'; known profiles: (none)");
    }

    #[test]
    fn settings_parse_profiles_from_json() {
        let json = r#"{
            "env": { "BASE": "b" },
            "profiles": {
                "work": { "env": { "ATLASSIAN_EMAIL": "me@work.com" } }
            }
        }"#;
        let settings: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.env.get("BASE").unwrap(), "b");
        assert_eq!(
            settings
                .profiles
                .get("work")
                .unwrap()
                .env
                .get("ATLASSIAN_EMAIL")
                .unwrap(),
            "me@work.com"
        );
    }

    #[test]
    fn settings_without_profiles_key_defaults_empty() {
        let settings: Settings = serde_json::from_str(r#"{ "env": {} }"#).unwrap();
        assert!(settings.profiles.is_empty());
    }

    #[test]
    fn settings_parse_mcp_section_from_json() {
        let json = r#"{
            "mcp": {
                "log_level": "info",
                "max_response_bytes": 204800
            }
        }"#;
        let settings: Settings = serde_json::from_str(json).unwrap();
        assert_eq!(settings.mcp.log_level.as_deref(), Some("info"));
        assert_eq!(settings.mcp.max_response_bytes, Some(204_800));
    }

    #[test]
    fn settings_ignore_legacy_mcp_default_model() {
        // `default_model` was omni-dev's `ai_chat` default and jiraiya never
        // read it. A settings file that still has it must load, with the keys
        // jiraiya does read intact, rather than fail to parse.
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "env": { "ATLASSIAN_EMAIL": "me@example.com" },
                "mcp": {
                    "default_model": "claude-sonnet-4-6",
                    "log_level": "info",
                    "max_response_bytes": 204800
                }
            }"#,
        )
        .unwrap();
        let settings = Settings::load_from_path(&path).unwrap();
        assert_eq!(settings.mcp.log_level.as_deref(), Some("info"));
        assert_eq!(settings.mcp.max_response_bytes, Some(204_800));
        assert_eq!(
            settings.env.get("ATLASSIAN_EMAIL").map(String::as_str),
            Some("me@example.com")
        );
    }

    #[test]
    fn settings_without_mcp_key_defaults_all_none() {
        // An absent `mcp` block must leave every field unset so callers fall
        // back to the built-in defaults (byte-for-byte behaviour, issue #620).
        let settings: Settings = serde_json::from_str(r#"{ "env": {} }"#).unwrap();
        assert!(settings.mcp.log_level.is_none());
        assert!(settings.mcp.max_response_bytes.is_none());
        assert!(settings.mcp.read_only.is_none());
        assert!(settings.mcp.toolsets.is_none());
        assert!(settings.mcp.enabled_tools.is_none());
        assert!(settings.mcp.disabled_tools.is_none());
    }

    /// rust-works/jiraiya#441: a settings file that cannot be loaded stops
    /// the MCP server when it configures the tool selection, and is ignored as
    /// before otherwise.
    #[test]
    fn load_mcp_checked_refuses_a_broken_file_that_selects_tools() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (settings, failure) = Settings::load_mcp_checked_from(&path).unwrap();
        assert!(settings.read_only.is_none());
        assert_eq!(failure, None);

        fs::write(&path, r#"{ "mcp": { "read_only": "true" } }"#).unwrap();
        let err = Settings::load_mcp_checked_from(&path).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("settings.json may configure the MCP tool selection"),
            "{err:#}"
        );

        // Any other broken file: the defaults, and why, with nothing logged
        // yet (rust-works/jiraiya#522).
        fs::write(&path, r#"{ "mcp": { "log_level": 3 } }"#).unwrap();
        let logs = crate::test_support::capture_at(tracing::Level::WARN, || {
            let (settings, failure) = Settings::load_mcp_checked_from(&path).unwrap();
            assert!(settings.log_level.is_none());
            let failure = failure.unwrap();
            assert!(
                failure.contains("settings.json: invalid type at line 1"),
                "{failure}"
            );
        });
        assert!(logs.is_empty(), "{logs}");

        fs::write(&path, r#"{ "mcp": { "read_only": true, "x": 1 } }"#).unwrap();
        let (settings, _) = Settings::load_mcp_checked_from(&path).unwrap();
        assert_eq!(settings.read_only, Some(true));
        assert_eq!(settings.other.keys().collect::<Vec<_>>(), ["x"]);
    }

    #[test]
    fn a_test_build_looks_for_no_settings_in_a_developers_home() {
        let _guard = crate::test_support::HomeGuard::new();
        let own = PathBuf::from(std::env::var_os("HOME").unwrap());
        assert_eq!(
            Settings::get_settings_path().unwrap(),
            own.join(".jiraiya").join("settings.json")
        );

        // The guard puts `HOME` back when it drops. The path must be absolute
        // on every platform, which `/home/...` is not on Windows.
        let developer = Path::new(env!("CARGO_MANIFEST_DIR")).join("home-of-a-developer");
        assert!(developer.is_absolute(), "{developer:?}");
        std::env::set_var("HOME", developer);
        let path = Settings::get_settings_path().unwrap();
        assert!(path.starts_with(std::env::temp_dir()), "{path:?}");
        assert!(!path.exists(), "{path:?}");
    }

    #[test]
    fn load_mcp_checked_without_a_home_directory_is_an_error() {
        let err =
            Settings::load_mcp_checked_at(Err(anyhow::anyhow!("no home directory"))).unwrap_err();
        let message = format!("{err:#}");
        assert!(
            message.starts_with("settings.json cannot be looked for")
                && message.contains("set HOME")
                && message.ends_with("no home directory"),
            "{message}"
        );

        // With one, the path is read.
        let (_tmp, path) = temp_settings_path();
        let (settings, failure) = Settings::load_mcp_checked_at(Ok(path)).unwrap();
        assert!(settings.read_only.is_none() && failure.is_none());
    }

    /// Asserts that every reader and writer takes the settings file at `path`
    /// as a missing one.
    fn assert_missing(path: &Path) {
        assert!(read_settings_file(path).unwrap().is_none(), "{path:?}");
        assert!(Settings::load_from_path(path).unwrap().env.is_empty());
        let (mcp, failure) = Settings::load_mcp_checked_from(path).unwrap();
        assert!(mcp.read_only.is_none() && failure.is_none(), "{path:?}");
        assert!(!Settings::remove_env_vars(path, &["ATLASSIAN_API_TOKEN"]).unwrap());
        Settings::ensure_secrets_replaceable(path, None, &["ATLASSIAN_API_TOKEN"], &MapEnv::new())
            .unwrap();
    }

    /// rust-works/jiraiya#588: only a path that leads to nothing is a missing
    /// file, which every reader and writer takes as empty settings.
    #[test]
    fn a_settings_file_is_missing_only_when_nothing_is_there() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir_all(tmp.path().join("empty/.jiraiya")).unwrap();
        // No home directory on disk, no `.jiraiya`, and an empty one.
        for path in [
            "no-home/.jiraiya/settings.json",
            ".jiraiya/settings.json",
            "empty/.jiraiya/settings.json",
        ] {
            assert_missing(&tmp.path().join(path));
        }
    }

    /// A link that leads to a directory with no settings file in it is no
    /// dangling one.
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_directory_without_a_settings_file_is_a_missing_file() {
        let tmp = TempDir::new().unwrap();
        let linked = tmp.path().join("linked");
        std::os::unix::fs::symlink(tmp.path(), &linked).unwrap();
        assert_missing(&linked.join("settings.json"));
    }

    /// Takes every permission from a path until dropped, so that the temporary
    /// directory can still be removed.
    #[cfg(unix)]
    struct Locked(std::path::PathBuf, fs::Permissions);

    #[cfg(unix)]
    impl Locked {
        /// `None` when the path can still be opened, as it can by root.
        fn new(path: &Path) -> Option<Self> {
            use std::os::unix::fs::PermissionsExt;
            let locked = Self(
                path.to_path_buf(),
                fs::metadata(path).unwrap().permissions(),
            );
            fs::set_permissions(path, fs::Permissions::from_mode(0o000)).unwrap();
            fs::File::open(path).is_err().then_some(locked)
        }
    }

    #[cfg(unix)]
    impl Drop for Locked {
        fn drop(&mut self) {
            let _ = fs::set_permissions(&self.0, self.1.clone());
        }
    }

    /// Asserts that every reader and writer of the settings file at `path`
    /// fails, naming the file and `reason` and quoting nothing in it
    /// (rust-works/jiraiya#588).
    #[cfg(unix)]
    fn assert_unreadable(case: &str, path: &Path, reason: &str) {
        let token = "ATLASSIAN_API_TOKEN";
        let errors = [
            Settings::load_from_path(path).map(drop).unwrap_err(),
            Settings::load_mcp_checked_from(path).map(drop).unwrap_err(),
            Settings::upsert_env_vars(path, &[(token, "new")]).unwrap_err(),
            Settings::remove_env_vars(path, &[token])
                .map(drop)
                .unwrap_err(),
            Settings::ensure_secrets_replaceable(path, None, &[token], &MapEnv::new()).unwrap_err(),
        ];
        for error in &errors {
            let message = format!("{error:#}");
            assert!(
                message.contains(&format!("Failed to read settings file: {}", path.display()))
                    && message.contains(reason),
                "{case}: {message}"
            );
            assert!(!message.contains("sekrit"), "{case}: {message}");
        }
        assert!(
            errors[1].to_string().starts_with(UNREADABLE_SETTINGS),
            "{case}: {:#}",
            errors[1]
        );
    }

    /// rust-works/jiraiya#588: a settings file that exists, or may exist, and
    /// cannot be read is never taken for a missing one.
    #[cfg(unix)]
    #[test]
    fn a_settings_file_that_cannot_be_read_is_an_error() {
        use std::os::unix::fs::symlink;

        let selection = r#"{ "mcp": { "read_only": true }, "env": { "K": "sekrit" } }"#;
        // A home directory under a temporary one, holding a settings file.
        let home = || {
            let tmp = TempDir::new().unwrap();
            let home = tmp.path().join("home");
            let path = home.join(".jiraiya/settings.json");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, selection).unwrap();
            (tmp, home, path)
        };

        // The file, its directory and the home directory without permissions.
        for depth in 0..3 {
            let (_tmp, _home, path) = home();
            let target = path.ancestors().nth(depth).unwrap();
            if let Some(_locked) = Locked::new(target) {
                assert_unreadable(&format!("locked {depth}"), &path, "Permission denied");
            } // patchcov: coverage ignore-line reason="llvm-cov counts this brace as the untaken else, taken only when the tests run as root, which can read anything"
        }

        let (_tmp, _home, path) = home();
        fs::write(
            &path,
            b"{\"mcp\":{\"read_only\":true},\"x\":\"sekrit\xff\"}",
        )
        .unwrap();
        assert_unreadable("not UTF-8", &path, "valid UTF-8");

        let (_tmp, _home, path) = home();
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_unreadable("a directory", &path, "directory");

        let (_tmp, _home, path) = home();
        let dir = path.parent().unwrap();
        fs::remove_dir_all(dir).unwrap();
        fs::write(dir, "sekrit").unwrap();
        assert_unreadable("a file for a directory", &path, "Not a directory");

        let (_tmp, _home, path) = home();
        fs::remove_file(&path).unwrap();
        symlink("settings.json", &path).unwrap();
        assert_unreadable("a loop", &path, "symbolic links");

        // A link that leads nowhere: the file, its directory, the home
        // directory, and the end of a chain of links. The error names the
        // link, and nothing is written through it.
        for depth in 0..3 {
            let (tmp, _home, path) = home();
            let link = path.ancestors().nth(depth).unwrap();
            let gone = tmp.path().join("gone");
            fs::rename(link, tmp.path().join("moved")).unwrap();
            symlink(&gone, link).unwrap();
            let reason = format!(
                "{} is a symbolic link to something that does not exist",
                link.display()
            );
            assert_unreadable(&format!("dangling {depth}"), &path, &reason);
            assert!(!gone.exists(), "{depth}");
        }
        let (tmp, _home, path) = home();
        fs::remove_file(&path).unwrap();
        let middle = tmp.path().join("middle");
        symlink(tmp.path().join("gone"), &middle).unwrap();
        symlink(&middle, &path).unwrap();
        assert_unreadable("a chain", &path, "does not exist");
    }

    /// A file that can be read and is not JSON is left as it was by every
    /// writer, with an error that quotes none of it.
    #[test]
    fn writers_leave_a_file_that_is_not_json_alone() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = r#"{ "env": { "ATLASSIAN_API_TOKEN": "sekrit" "#;
        fs::write(&path, content).unwrap();
        let token = "ATLASSIAN_API_TOKEN";
        for error in [
            Settings::upsert_env_vars(&path, &[(token, "new")]).unwrap_err(),
            Settings::remove_env_vars(&path, &[token])
                .map(drop)
                .unwrap_err(),
            Settings::ensure_secrets_replaceable(&path, None, &[token], &MapEnv::new())
                .unwrap_err(),
        ] {
            let message = format!("{error:#}");
            assert!(
                message.starts_with(&format!("Failed to parse {}: ", path.display())),
                "{message}"
            );
            assert!(!message.contains("sekrit"), "{message}");
        }
        assert_eq!(fs::read_to_string(&path).unwrap(), content);
    }

    /// rust-works/jiraiya#588: UTF-16 without a byte order mark is valid UTF-8
    /// with NUL bytes between the letters, which would hide a key name.
    #[test]
    fn load_mcp_checked_refuses_a_file_with_nul_bytes() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let utf16: Vec<u8> = r#"{"mcp":{"read_only":true},"x":"sekrit"}"#
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        fs::write(&path, utf16).unwrap();
        let message = format!("{:#}", Settings::load_mcp_checked_from(&path).unwrap_err());
        assert!(
            message.starts_with(UNREADABLE_SETTINGS)
                && message.contains(&format!("{} contains NUL bytes", path.display())),
            "{message}"
        );
        assert!(!message.contains("sekrit"), "{message}");
    }

    /// rust-works/jiraiya#588: in a file that does not parse, a selection key
    /// stops the server however it is written; without one, the file is
    /// ignored as before.
    #[test]
    fn load_mcp_checked_refuses_a_broken_file_that_may_select_tools() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for content in [
            "{'mcp':{'read_only':true}}",
            "{mcp: {toolsets: []}}",
            r#"{"mcp":{"readonly":true,}}"#,
            r#"{"mcp":{"READ-ONLY":true,}}"#,
            r#"{"mcp":{"read only":true,}}"#,
            r#"{"mcp":{"toolset":[],}}"#,
            r#"{"mcp":{"enabledTools":[],}}"#,
            r#"{"mcp":{"disabled_tools":[],}}"#,
            r#"{"mcp":{"allowed_tools":[],}}"#,
            r#"{"mcp":{"allow_tools":[],}}"#,
            r#"{"mcp":{"denied_tools":[],}}"#,
            r#"{"mcp":{"deny_tools":[],}}"#,
            r#"{"mcp":{"blocked_tools":[],}}"#,
            r#"{"env":{"JIRAIYA_MCP_READ_ONLY":"1",}}"#,
            r#"{"env":{"JIRAIYA_MCP_TOOLS":"jira_read",}}"#,
            r#"{"mcp":{"disable_tools":[],}}"#,
            r#"{"mcp":{"enable_tools":[],}}"#,
            r#"{"mcp":{"block_tools":[],}}"#,
            r#"{"mcp":{"tools":["jira_read"],}}"#,
            r#"{"mcp":{"Tool" : [],}}"#,
            "{mcp: {tools\n: []}}",
            "{'mcp':{'tools':[]}}",
        ] {
            fs::write(&path, content).unwrap();
            let err = Settings::load_mcp_checked_from(&path).unwrap_err();
            assert!(
                err.to_string()
                    .starts_with("settings.json may configure the MCP tool selection"),
                "{content}: {err:#}"
            );
        }
        for content in [
            "",
            r#"{"mcp":{"read_on"#,
            r#"{"mcp":{"log_level":"info",}}"#,
            r#"{"env":{"ATLASSIAN_API_TOKEN":"sekrit",}}"#,
            // `tool` that is no key of its own.
            r#"{"env":{"JIRAIYA_EDITOR":"/opt/tools/edit","mytools":"x",}}"#,
            r#"{"profiles":{"tooling":{},}}"#,
        ] {
            fs::write(&path, content).unwrap();
            let (settings, failure) = Settings::load_mcp_checked_from(&path).unwrap();
            assert!(settings.read_only.is_none(), "{content}");
            let failure = failure.unwrap();
            assert!(
                failure.starts_with("Failed to parse settings file: ")
                    && !failure.contains("sekrit"),
                "{content}: {failure}"
            );
        }
    }

    /// rust-works/jiraiya#588: the server does not read its selection from an
    /// `env` map, so one that sets it stops the server, naming no more of the
    /// file than a variable of ours.
    #[test]
    fn load_mcp_checked_refuses_a_selection_variable_in_an_env_map() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for (content, named) in [
            (
                r#"{"env":{"JIRAIYA_MCP_READ_ONLY":"sekrit"}}"#,
                "sets JIRAIYA_MCP_READ_ONLY in an env map, where the server does not read it, \
                 so the server does not start; use the mcp read_only setting instead",
            ),
            (
                r#"{"profiles":{"sekrit":{"env":{"jiraiya_mcp_toolsets":"log"}}}}"#,
                "sets JIRAIYA_MCP_TOOLSETS in an env map",
            ),
            (
                r#"{"env":{"JIRAIYA_MCP_SEKRIT":"1"}}"#,
                "sets a JIRAIYA_MCP_ variable in an env map, where the server does not read \
                 it, so the server does not start; use the mcp section instead",
            ),
            // Two of them: always the same one is named.
            (
                r#"{"env":{"JIRAIYA_MCP_TOOLSETS":"log"},
                    "profiles":{"a":{"env":{"JIRAIYA_MCP_DISABLED_TOOLS":"x"}}}}"#,
                "sets JIRAIYA_MCP_DISABLED_TOOLS in an env map",
            ),
        ] {
            fs::write(&path, content).unwrap();
            let message = format!("{:#}", Settings::load_mcp_checked_from(&path).unwrap_err());
            assert!(message.contains(named), "{content}: {message}");
            assert!(!message.to_lowercase().contains("sekrit"), "{message}");
            // Only the server refuses it: the CLI loads the file as before.
            Settings::load_from_path(&path).unwrap();
        }
        // A blank value counts as unset, and other variables are no selection.
        fs::write(
            &path,
            r#"{"env":{"JIRAIYA_MCP_READ_ONLY":" ","JIRAIYA_PROFILE":"x"}}"#,
        )
        .unwrap();
        let (_, failure) = Settings::load_mcp_checked_from(&path).unwrap();
        assert_eq!(failure, None);
    }

    /// rust-works/jiraiya#601: in a file that loads, a tool selection where
    /// the server does not read it stops the server, naming the key and no
    /// value.
    #[test]
    fn load_mcp_checked_refuses_a_misplaced_selection() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let outside = |at: &str, meant: &str| {
            format!(
                "settings.json has {at} where the server does not read it, so the server does not \
                 start; set {meant} directly in the top-level mcp section instead, or remove the key"
            )
        };
        let miscased = |at: &str| {
            format!(
                "settings.json has a {at} key, which the server does not read, so the server does \
                 not start; the section is named mcp, in lower case"
            )
        };
        for (content, named) in [
            // The cases of the issue.
            (r#"{"read_only":true}"#, outside("read_only", "read_only")),
            (r#"{"MCP":{"read_only":true}}"#, miscased("MCP")),
            (
                r#"{"profiles":{"p":{"mcp":{"read_only":true}}}}"#,
                outside("profiles.p.mcp.read_only", "read_only"),
            ),
            (
                r#"{"mcpp":{"read_only":true}}"#,
                outside("mcpp.read_only", "read_only"),
            ),
            // Each selection key, and spellings of them.
            (r#"{"toolsets":["log"]}"#, outside("toolsets", "toolsets")),
            (
                r#"{"enabled_tools":[]}"#,
                outside("enabled_tools", "enabled_tools"),
            ),
            (
                r#"{"disabled_tools":["sekrit"]}"#,
                outside("disabled_tools", "disabled_tools"),
            ),
            (r#"{"readOnly":"sekrit"}"#, outside("readOnly", "read_only")),
            (r#"{"Read-Only":null}"#, outside("Read-Only", "read_only")),
            (r#"{"tools":[]}"#, outside("tools", "enabled_tools")),
            (
                r#"{"blocked_tools":[]}"#,
                outside("blocked_tools", "disabled_tools"),
            ),
            (
                r#"{"JIRAIYA_MCP_READ_ONLY":"1"}"#,
                outside("JIRAIYA_MCP_READ_ONLY", "read_only"),
            ),
            (
                r#"{"mcp.read_only":true}"#,
                outside("mcp.read_only", "read_only"),
            ),
            (r#"{"mcpToolsets":[]}"#, outside("mcpToolsets", "toolsets")),
            // A miscased section, whatever it holds.
            (r#"{"Mcp":{}}"#, miscased("Mcp")),
            (r#"{"m_c_p":{"log_level":"sekrit"}}"#, miscased("m_c_p")),
            // Beside a good one, in a profile, and deeper still.
            (
                r#"{"mcp":{"read_only":true},"disabled_tools":[]}"#,
                outside("disabled_tools", "disabled_tools"),
            ),
            (
                r#"{"profiles":{"p":{"read_only":true}}}"#,
                outside("profiles.p.read_only", "read_only"),
            ),
            (
                r#"{"profiles":{"p":{"MCP":{"toolsets":[]}}}}"#,
                outside("profiles.p.MCP.toolsets", "toolsets"),
            ),
            (
                r#"{"Profiles":{"p":{"mcp":{"read_only":true}}}}"#,
                outside("Profiles.p.mcp.read_only", "read_only"),
            ),
            (
                r#"{"mcpServers":{"jiraiya":{"env":{"JIRAIYA_MCP_TOOLSETS":"sekrit"}}}}"#,
                outside("mcpServers.jiraiya.env.JIRAIYA_MCP_TOOLSETS", "toolsets"),
            ),
            (
                r#"{"servers":[1,[{"read_only":true}]]}"#,
                outside("servers[1][0].read_only", "read_only"),
            ),
            // Loose spellings under a name that contains `mcp`.
            (
                r#"{"mcpp":{"a":[{"readOnly":true}]}}"#,
                outside("mcpp.a[0].readOnly", "read_only"),
            ),
            (
                r#"{"mcpServers":{"jiraiya":{"disabledTools":[]}}}"#,
                outside("mcpServers.jiraiya.disabledTools", "disabled_tools"),
            ),
            (
                r#"{"profiles":{"p":{"tools":[]}}}"#,
                outside("profiles.p.tools", "enabled_tools"),
            ),
            // Inside the section: qualified, or nested under another key.
            (
                r#"{"mcp":{"JIRAIYA_MCP_READ_ONLY":"sekrit"}}"#,
                outside("mcp.JIRAIYA_MCP_READ_ONLY", "read_only"),
            ),
            (
                r#"{"mcp":{"mcp.toolsets":[]}}"#,
                outside("mcp.mcp.toolsets", "toolsets"),
            ),
            (
                r#"{"mcp":{"mcp":{"read_only":true}}}"#,
                outside("mcp.mcp.read_only", "read_only"),
            ),
            (
                r#"{"mcp":{"profiles":{"p":{"readOnly":true}}}}"#,
                outside("mcp.profiles.p.readOnly", "read_only"),
            ),
            // Qualified names in an `env` map.
            (
                r#"{"env":{"mcp.read_only":"sekrit"}}"#,
                outside("env.mcp.read_only", "read_only"),
            ),
            (
                r#"{"profiles":{"p":{"env":{"MCP_TOOLSETS":"log"}}}}"#,
                outside("profiles.p.env.MCP_TOOLSETS", "toolsets"),
            ),
            // The section's own key names in an `env` map.
            (
                r#"{"env":{"read_only":"sekrit"}}"#,
                outside("env.read_only", "read_only"),
            ),
            (
                r#"{"profiles":{"p":{"env":{"disabled_tools":"jira_delete"}}}}"#,
                outside("profiles.p.env.disabled_tools", "disabled_tools"),
            ),
            // A control character in a key is not passed to the terminal.
            (
                r#"{"a\u001b":{"toolsets":[]}}"#,
                outside("a\\u{1b}.toolsets", "toolsets"),
            ),
        ] {
            fs::write(&path, content).unwrap();
            let message = format!("{:#}", Settings::load_mcp_checked_from(&path).unwrap_err());
            assert!(message.starts_with(&named), "{content}: {message}");
            assert!(!message.contains("sekrit"), "{content}: {message}");
            // Only the server refuses it: the CLI loads the file as before.
            Settings::load_from_path(&path).unwrap();
        }
    }

    /// rust-works/jiraiya#601: what is no tool selection is left alone.
    #[test]
    fn load_mcp_checked_allows_keys_that_select_no_tools() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for content in [
            "{}",
            UNMODELLED_BLOCKS_SETTINGS,
            // As copied from omni-dev.
            r#"{"mcp":{"default_model":"m","log_level":"info"},"daemon":{"log_level":"warn"}}"#,
            // Profile names are the user's, whatever they look like.
            r#"{"profiles":{"readonly":{"env":{}},"toolsets":{},"mcp":{},"tools":{}}}"#,
            // Unknown keys and sections that select nothing.
            r#"{"$schema":"read_only","note":["toolsets",{"mytools":1}],"mcpp":{"log_level":"x"}}"#,
            r#"{"profiles":{"p":{"mcp":{"log_level":"debug"},"comment":"read_only"}}}"#,
            r#"{"mcpServers":{"jiraiya":{"command":"jiraiya-mcp","env":{"RUST_LOG":"debug"}}}}"#,
            // A loose spelling deeper in a section that is about something else.
            r#"{"editor":{"ui":{"tools":["vim"]},"readonly":true,"allowedTools":[]}}"#,
            // What the section is read for, and keys in it that select nothing.
            r#"{"mcp":{"read_only":true,"toolsets":["log"],"enabled_tools":[],"disabled_tools":[]}}"#,
            r#"{"mcp":{"max_response_bytes":1,"future":{"log_level":"x"},"mcp_log_level":"x"}}"#,
            // Left to the selection's resolver, which names the key meant.
            r#"{"mcp":{"readOnly":true}}"#,
            // Variables of other programs, and a blank value.
            r#"{"env":{"TOOLS":"x","READ_ONLY":"1","read_only":" "},"profiles":{"p":{"env":{"TOOLSETS":"x"}}}}"#,
            // What loads as an empty `env` map or profile is not searched as one.
            r#"{"profiles":{"p":[]}}"#,
        ] {
            fs::write(&path, content).unwrap();
            let (_, failure) = Settings::load_mcp_checked_from(&path).unwrap();
            assert_eq!(failure, None, "{content}");
        }
    }

    /// rust-works/jiraiya#601: nothing an OAuth login or its app setup keeps
    /// in the file (rust-works/jiraiya#606), nor any form of a secret, is
    /// taken for a misplaced selection.
    #[test]
    fn load_mcp_checked_allows_what_a_login_stores() {
        use crate::atlassian::oauth;

        let env: serde_json::Map<String, serde_json::Value> = oauth::store::LOGIN_KEYS
            .into_iter()
            .chain([
                oauth::CLIENT_ID_VAR,
                crate::atlassian::auth::ATLASSIAN_INSTANCE_URL,
            ])
            .map(str::to_string)
            .chain(secret_env::SECRET_ENV_VARS.iter().flat_map(|name| {
                [
                    (*name).to_string(),
                    secret_env::file_var_name(name),
                    secret_env::command_var_name(name),
                    secret_env::env_var_name(name),
                ]
            }))
            .map(|key| (key, serde_json::Value::from("x")))
            .collect();
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let content = serde_json::json!({
            "env": env,
            "profiles": { "work": { "env": env } },
            "mcp": { "read_only": true },
        });
        fs::write(&path, content.to_string()).unwrap();
        let (settings, _) = Settings::load_mcp_checked_from(&path).unwrap();
        assert_eq!(settings.read_only, Some(true));
    }

    /// rust-works/jiraiya#601: a file that loads but cannot be searched, for a
    /// number out of range under a key loading skips, stops the server only
    /// when it may select tools.
    #[test]
    fn load_mcp_checked_fails_closed_when_it_cannot_search_a_file() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        fs::write(&path, r#"{"x":1e999,"note":"sekrit"}"#).unwrap();
        let (_, failure) = Settings::load_mcp_checked_from(&path).unwrap();
        assert_eq!(failure, None);

        fs::write(&path, r#"{"x":1e999,"mcpp":{"read_only":"sekrit"}}"#).unwrap();
        Settings::load_from_path(&path).unwrap();
        let message = format!("{:#}", Settings::load_mcp_checked_from(&path).unwrap_err());
        assert!(
            message.starts_with("settings.json may configure the MCP tool selection")
                && message.contains("cannot be searched")
                && message.contains("number out of range")
                && !message.contains("sekrit"),
            "{message}"
        );
    }

    #[test]
    fn load_mcp_checked_reads_the_default_location() {
        let guard = HomeGuard::take();
        let dir = guard.dir.path().join(".jiraiya");
        fs::create_dir(&dir).unwrap();
        fs::write(
            dir.join("settings.json"),
            r#"{ "mcp": { "log_level": "trace" } }"#,
        )
        .unwrap();
        let (settings, failure) = Settings::load_mcp_checked().unwrap();
        assert_eq!(settings.log_level.as_deref(), Some("trace"));
        assert_eq!(failure, None);
    }

    #[test]
    fn settings_parse_mcp_tool_selection() {
        // rust-works/jiraiya#441: read-only mode, toolsets and tool lists.
        let settings: Settings = serde_json::from_str(
            r#"{ "mcp": {
                "read_only": true,
                "toolsets": ["jira-core"],
                "enabled_tools": ["confluence_read"],
                "disabled_tools": ["jira_delete"]
            } }"#,
        )
        .unwrap();
        assert_eq!(settings.mcp.read_only, Some(true));
        assert_eq!(settings.mcp.toolsets, Some(vec!["jira-core".to_string()]));
        assert_eq!(
            settings.mcp.enabled_tools,
            Some(vec!["confluence_read".to_string()])
        );
        assert_eq!(
            settings.mcp.disabled_tools,
            Some(vec!["jira_delete".to_string()])
        );
    }

    #[test]
    fn settings_mcp_partial_section_leaves_others_none() {
        // A block that sets only one field leaves the rest at their defaults.
        let settings: Settings =
            serde_json::from_str(r#"{ "mcp": { "log_level": "debug" } }"#).unwrap();
        assert_eq!(settings.mcp.log_level.as_deref(), Some("debug"));
        assert!(settings.mcp.max_response_bytes.is_none());
    }

    // ── free get_env_var seam (pure: injected raw env + lazy settings loader) ──

    #[test]
    fn get_env_var_with_returns_raw_hit_without_loading() {
        let env = MapEnv::new().with("K", "v");
        let value = get_env_var_with(&env, || panic!("must not load settings"), "K").unwrap();
        assert_eq!(value, "v");
    }

    #[test]
    fn get_env_var_with_falls_back_to_base_settings() {
        let settings = settings_with_profile();
        let env = MapEnv::new();
        let value = get_env_var_with(&env, || Ok(settings), "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(value, "base@x.com");
    }

    #[test]
    fn get_env_var_with_honours_active_profile() {
        let settings = settings_with_profile();
        let env = MapEnv::new().with(PROFILE_ENV_VAR, "work");
        let value = get_env_var_with(&env, || Ok(settings), "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(value, "me@work.com");
    }

    #[test]
    fn get_env_var_with_missing_key_is_not_found() {
        let env = MapEnv::new();
        let err = get_env_var_with(&env, || Ok(Settings::default()), "MISSING")
            .unwrap_err()
            .to_string();
        assert!(err.contains("Environment variable not found: MISSING"));
    }

    #[test]
    fn get_env_vars_with_returns_the_first_key_that_resolves() {
        let env = MapEnv::new().with("SECOND", "two").with("THIRD", "three");
        let value = get_env_vars_with(
            &env,
            || Ok(Settings::default()),
            &["FIRST", "SECOND", "THIRD"],
        )
        .unwrap();
        assert_eq!(value, "two");
    }

    #[test]
    fn get_env_vars_with_falls_back_to_settings_for_a_later_key() {
        let env = MapEnv::new();
        let value = get_env_vars_with(
            &env,
            || Ok(settings_with_profile()),
            &["MISSING", "ATLASSIAN_EMAIL"],
        )
        .unwrap();
        assert_eq!(value, "base@x.com");
    }

    #[test]
    fn get_env_vars_with_names_every_key_when_none_resolves() {
        let env = MapEnv::new();
        let err = get_env_vars_with(&env, || Ok(Settings::default()), &["A", "B"])
            .unwrap_err()
            .to_string();
        assert!(err.contains("None of the environment variables found"));
        assert!(err.contains("\"A\"") && err.contains("\"B\""));
    }

    #[test]
    fn get_env_var_with_load_error_maps_to_not_found() {
        let env = MapEnv::new();
        let err =
            get_env_var_with(&env, || Err(anyhow::anyhow!("disk boom")), "MISSING").unwrap_err();
        // The load failure is the top-level context; the not-found error is its
        // source. The full chain (`{:#}`) carries both.
        assert_eq!(err.to_string(), "disk boom");
        let chain = format!("{err:#}");
        assert!(chain.contains("Environment variable not found: MISSING"));
    }

    // ── sourced get_env_var seam (issue #1143) ──

    #[test]
    fn get_env_var_sourced_with_raw_hit_is_process_env() {
        let env = MapEnv::new().with("K", "v");
        let resolved =
            get_env_var_sourced_with(&env, || panic!("must not load settings"), false, "K")
                .unwrap();
        assert_eq!(resolved, ("v".to_string(), EnvValueSource::ProcessEnv));
    }

    #[test]
    fn get_env_var_sourced_with_flag_export_is_cli_flag() {
        let env = MapEnv::new().with("K", "true");
        let resolved =
            get_env_var_sourced_with(&env, || panic!("must not load settings"), true, "K").unwrap();
        assert_eq!(resolved, ("true".to_string(), EnvValueSource::CliFlag));
    }

    #[test]
    fn get_env_var_sourced_with_falls_back_to_settings_sources() {
        let settings = settings_with_profile();
        let env = MapEnv::new();
        let resolved =
            get_env_var_sourced_with(&env, || Ok(settings), false, "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(
            resolved,
            ("base@x.com".to_string(), EnvValueSource::SettingsEnv)
        );

        let settings = settings_with_profile();
        let env = MapEnv::new().with(PROFILE_ENV_VAR, "work");
        let resolved =
            get_env_var_sourced_with(&env, || Ok(settings), false, "ATLASSIAN_EMAIL").unwrap();
        assert_eq!(
            resolved,
            (
                "me@work.com".to_string(),
                EnvValueSource::SettingsProfile("work".to_string())
            )
        );
    }

    #[test]
    fn cli_flag_export_registry_roundtrip() {
        // Unique key: the registry is a process-global, additive-only set, so
        // this test must not share keys with other tests (or production code).
        const KEY: &str = "JIRAIYA_TEST_1143_REGISTRY_ROUNDTRIP";
        assert!(!exported_by_cli_flag(KEY));
        note_cli_flag_export(KEY);
        assert!(exported_by_cli_flag(KEY));
    }

    // ── env-write helpers (injected paths, no HOME mutation — issue #1030) ──

    /// Creates a tempdir under `tmp/` (avoids TMPDIR issues in tarpaulin) and
    /// returns it with a `<dir>/.jiraiya/settings.json` path inside it.
    fn temp_settings_path() -> (TempDir, std::path::PathBuf) {
        let temp_dir = {
            std::fs::create_dir_all("tmp").ok();
            TempDir::new_in("tmp").unwrap()
        };
        let path = temp_dir.path().join(".jiraiya").join("settings.json");
        (temp_dir, path)
    }

    fn read_json(path: &Path) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn upsert_env_vars_creates_file_and_dir_with_secure_permissions() {
        let (_tmp, path) = temp_settings_path();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a"), ("B_KEY", "b")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["A_KEY"], "a");
        assert_eq!(val["env"]["B_KEY"], "b");

        // Credential store hardening (issue #1128): dir 0700, file 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
        }
    }

    /// A settings file carrying blocks no jiraiya type models: nested objects,
    /// lists, and a field inside them nobody declares. jiraiya's writers must
    /// carry them through unchanged, so a future version (or a hand edit) never
    /// loses data to an older one.
    const UNMODELLED_BLOCKS_SETTINGS: &str = r#"{
        "env": {"KEEP": "me"},
        "alpha": {
            "default_account": "work",
            "accounts": {
                "work": {"client_id": "cid", "refresh_token_file": "/secrets/alpha-token", "scope": "alpha.readonly"}
            }
        },
        "beta": {
            "default_account": "work",
            "accounts": {
                "work": {
                    "client_id": "cid",
                    "backup_folder_id": "backup1",
                    "write_permissions": {
                        "rules": [{"folder_id": "f1", "operations": ["rename"]}],
                        "future_field": "not modelled anywhere"
                    }
                }
            }
        },
        "gamma": {"expiry_minutes": 15, "biometrics_only": true},
        "futureproduct": {"nested": {"list": [1, 2, 3]}}
    }"#;

    #[test]
    fn unmodelled_blocks_survive_every_settings_writer() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, UNMODELLED_BLOCKS_SETTINGS).unwrap();
        let original: serde_json::Value = serde_json::from_str(UNMODELLED_BLOCKS_SETTINGS).unwrap();
        let untouched = ["alpha", "beta", "gamma", "futureproduct"];
        let assert_untouched = |step: &str| {
            let now = read_json(&path);
            for key in untouched {
                assert_eq!(now[key], original[key], "{key} changed after {step}");
            }
        };

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();
        assert_untouched("upsert_env_vars");

        Settings::upsert_env_vars_in(&path, Some("work"), &[("B_KEY", "b")]).unwrap();
        assert_untouched("upsert_env_vars_in(profile)");

        assert!(Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
        assert_untouched("remove_env_vars");

        assert!(Settings::remove_env_vars_in(&path, Some("work"), &["B_KEY"]).unwrap());
        assert_untouched("remove_env_vars_in(profile)");

        // The writers did their own job too, so the checks above were not vacuous.
        assert_eq!(read_json(&path)["env"]["KEEP"], "me");
    }

    #[test]
    fn settings_with_a_block_jiraiya_does_not_model_still_load() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, UNMODELLED_BLOCKS_SETTINGS).unwrap();

        let settings = Settings::load_from_path(&path).unwrap();

        assert_eq!(settings.env.get("KEEP").map(String::as_str), Some("me"));
    }

    #[test]
    fn upsert_env_vars_merges_and_preserves_unknown_fields() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {"OTHER_KEY": "keep_me"}, "extra": true}"#).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "new")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["env"]["OTHER_KEY"], "keep_me");
        assert_eq!(val["extra"], true);
        assert_eq!(val["env"]["A_KEY"], "new");
    }

    #[test]
    fn upsert_env_vars_replaces_non_object_env() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": "not-an-object"}"#).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();

        assert_eq!(read_json(&path)["env"]["A_KEY"], "a");
    }

    #[cfg(unix)]
    #[test]
    fn upsert_env_vars_retightens_loose_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"env": {}}"#).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        Settings::upsert_env_vars(&path, &[("A_KEY", "a")]).unwrap();

        let file_mode = fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(file_mode & 0o777, 0o600);
    }

    #[test]
    fn remove_env_vars_removes_listed_keys_and_preserves_rest() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"A_KEY": "a", "B_KEY": "b", "OTHER_KEY": "keep"}, "extra": true}"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars(&path, &["A_KEY", "B_KEY", "ABSENT"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["env"].get("A_KEY").is_none());
        assert!(val["env"].get("B_KEY").is_none());
        assert_eq!(val["env"]["OTHER_KEY"], "keep");
        assert_eq!(val["extra"], true);
    }

    #[test]
    fn remove_env_vars_false_when_file_missing() {
        let (_tmp, path) = temp_settings_path();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
        assert!(!path.exists());
    }

    #[test]
    fn remove_env_vars_false_when_env_missing_or_not_an_object() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // No "env" key at all.
        fs::write(&path, r#"{"extra": true}"#).unwrap();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());

        // "env" present but not an object.
        fs::write(&path, r#"{"env": "not-an-object"}"#).unwrap();
        assert!(!Settings::remove_env_vars(&path, &["A_KEY"]).unwrap());
    }

    #[test]
    fn upsert_env_vars_bare_filename_skips_dir_creation() {
        // A bare relative filename has an empty parent — the dir-creation
        // branch must be skipped, not fail on `create_dir_all("")`.
        let name = format!("tmp-upsert-bare-{}.json", std::process::id());
        let path = Path::new(&name);

        Settings::upsert_env_vars(path, &[("A_KEY", "a")]).unwrap();

        assert_eq!(read_json(path)["env"]["A_KEY"], "a");
        fs::remove_file(path).unwrap();
        // The lock file the write took stays beside the file it guards.
        fs::remove_file(format!("{name}.lock")).unwrap();
    }

    #[test]
    fn remove_env_vars_false_when_keys_absent_leaves_file_untouched() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"env": {"OTHER_KEY": "keep"}}"#;
        fs::write(&path, original).unwrap();

        let removed = Settings::remove_env_vars(&path, &["A_KEY"]).unwrap();
        assert!(!removed);
        // Not rewritten: the raw bytes are exactly as written.
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    // ── profile-targeted env writes (issue #1116) ────────────────────

    #[test]
    fn upsert_env_vars_in_profile_creates_profile_env() {
        let (_tmp, path) = temp_settings_path();

        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "a");
        // The base env map is not touched (read-side isolation mirrored).
        assert!(val.get("env").is_none());

        // Credential store hardening (issue #1128) applies to profile
        // writes too: dir 0700, file 0600.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = fs::metadata(path.parent().unwrap())
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
            let file_mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(file_mode & 0o777, 0o600);
        }
    }

    #[test]
    fn upsert_env_vars_in_profile_preserves_base_and_other_profiles() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "env": {"SHARED": "base"},
                "profiles": {
                    "work": {"env": {"OLD": "keep"}},
                    "home": {"env": {"SHARED": "home"}}
                },
                "extra": true
            }"#,
        )
        .unwrap();

        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();

        let val = read_json(&path);
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "a");
        assert_eq!(val["profiles"]["work"]["env"]["OLD"], "keep");
        assert_eq!(val["profiles"]["home"]["env"]["SHARED"], "home");
        assert_eq!(val["env"]["SHARED"], "base");
        assert_eq!(val["extra"], true);
    }

    #[test]
    fn upsert_env_vars_in_profile_replaces_non_object_nodes() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();

        // "profiles" itself is not an object.
        fs::write(&path, r#"{"profiles": "bogus"}"#).unwrap();
        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();
        assert_eq!(read_json(&path)["profiles"]["work"]["env"]["A_KEY"], "a");

        // The profile node is not an object.
        fs::write(&path, r#"{"profiles": {"work": []}}"#).unwrap();
        Settings::upsert_env_vars_in(&path, Some("work"), &[("A_KEY", "a")]).unwrap();
        assert_eq!(read_json(&path)["profiles"]["work"]["env"]["A_KEY"], "a");
    }

    #[test]
    fn remove_env_vars_in_profile_removes_only_profile_keys() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{
                "env": {"A_KEY": "base"},
                "profiles": {"work": {"env": {"A_KEY": "work", "OTHER": "keep"}}}
            }"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars_in(&path, Some("work"), &["A_KEY"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["profiles"]["work"]["env"].get("A_KEY").is_none());
        assert_eq!(val["profiles"]["work"]["env"]["OTHER"], "keep");
        // The base copy of the same key survives.
        assert_eq!(val["env"]["A_KEY"], "base");
    }

    #[test]
    fn remove_env_vars_in_profile_false_when_profile_missing() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let original = r#"{"env": {"A_KEY": "base"}}"#;
        fs::write(&path, original).unwrap();

        let removed = Settings::remove_env_vars_in(&path, Some("work"), &["A_KEY"]).unwrap();
        assert!(!removed);
        // Not rewritten: the raw bytes are exactly as written.
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    #[test]
    fn remove_env_vars_in_none_targets_base_env() {
        let (_tmp, path) = temp_settings_path();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"env": {"A_KEY": "base"}, "profiles": {"work": {"env": {"A_KEY": "work"}}}}"#,
        )
        .unwrap();

        let removed = Settings::remove_env_vars_in(&path, None, &["A_KEY"]).unwrap();
        assert!(removed);

        let val = read_json(&path);
        assert!(val["env"].get("A_KEY").is_none());
        assert_eq!(val["profiles"]["work"]["env"]["A_KEY"], "work");
    }

    // ── generalized path-segment walkers (issue #1500) ────────────────

    #[test]
    fn ensure_object_at_creates_nested_path_at_arbitrary_depth() {
        let mut root = serde_json::json!({});
        {
            let map = ensure_object_at(&mut root, &["service", "accounts", "work"]).unwrap();
            map.insert("client_id".to_string(), serde_json::json!("id"));
        }
        assert_eq!(root["service"]["accounts"]["work"]["client_id"], "id");
    }

    #[test]
    fn ensure_object_at_replaces_non_object_nodes_along_path() {
        let mut root = serde_json::json!({"service": "bogus"});
        {
            let map = ensure_object_at(&mut root, &["service", "accounts", "work"]).unwrap();
            map.insert("client_id".to_string(), serde_json::json!("id"));
        }
        assert_eq!(root["service"]["accounts"]["work"]["client_id"], "id");
    }

    #[test]
    fn object_at_mut_none_when_any_segment_absent() {
        let mut root = serde_json::json!({"service": {"accounts": {}}});
        assert!(object_at_mut(&mut root, &["service", "accounts", "work"]).is_none());
        assert!(object_at_mut(&mut root, &["missing", "accounts"]).is_none());
    }
}
