//! The one resolver for secret environment variables and their companions.
//!
//! Covers `_FILE` and `_COMMAND` (issues #2006 and #2011,
//! [ADR-0089](../../docs/adrs/adr-0089.md),
//! [ADR-0090](../../docs/adrs/adr-0090.md),
//! [STYLE-0030](../../docs/STYLE_GUIDE.md)), and `_ENV`
//! (rust-works/jiraiya#421).
//!
//! Every secret jiraiya reads from the environment (or the settings.json
//! `env` fallback) is registered in [`SECRET_ENV_VARS`] and read only through
//! [`secret_var`] / [`secret_var_any`]. Each accepts a `<NAME>_FILE` companion
//! naming a file whose contents are the secret — the Docker/Kubernetes secrets
//! convention — so a secret can stay out of `env` listings,
//! `/proc/<pid>/environ`, shell history, child processes, and settings.json.
//! Each also accepts a `<NAME>_COMMAND` companion naming a helper program
//! whose output is the secret, fetched on demand from a store that does not
//! keep it as plaintext on disk — see the `command` submodule for its rules.
//! And each accepts a `<NAME>_ENV` companion naming another environment
//! variable that holds the secret, so a profile in settings.json can take its
//! token from a variable an MCP client injects, without running anything.
//!
//! The rules, each pinned by a test below:
//!
//! - Empty values (`NAME=`, `NAME_FILE=`) count as unset, so an exported
//!   variable can still be neutralised for one invocation.
//! - Two of `NAME`, `NAME_FILE`, `NAME_COMMAND` and `NAME_ENV` set **in the
//!   same layer** is an error naming them: within a layer none takes
//!   precedence. Layers (process env, then the active profile's or base
//!   settings `env`) are resolved four spellings at a time through
//!   [`EnvSource::var_sources`], so the first layer that sets any of them
//!   wins: a `NAME_FILE` in the process env overrides a `NAME` in
//!   settings.json.
//! - Aliases keep their existing precedence: the first name whose triple is
//!   set wins, and a conflict is only ever within one name's triple.
//! - The path must be absolute; symlinks are followed and the **target** must
//!   be a regular file. On Unix it must be either owned by the effective uid
//!   and owner-only (`mode & 0o077 == 0`), or owned by root and not writable
//!   by group or other (`mode & 0o022 == 0`) — the shape of Kubernetes and
//!   Docker Swarm secrets. Windows has no check.
//! - Exactly one trailing `\n` or `\r\n` is trimmed; an empty result is an
//!   error, not "unset".
//! - Errors name variables, paths, modes and uids — never the file's bytes.
//! - `NAME_ENV`'s variable is read from the **process environment** alone,
//!   whichever layer `NAME_ENV` came from ([`EnvSource::process_var`]). It
//!   must be a plain variable name that does not end in `_ENV` and is not a
//!   registered secret or companion (so there are no chains), and it must be
//!   set; empty is an error, not "unset". The name is shown in errors only
//!   when it looks like a variable name, so a secret pasted into `NAME_ENV` by
//!   mistake is never echoed.

use std::fmt;
use std::io::Read;
use std::path::{Path, PathBuf};

use thiserror::Error;

use crate::utils::env::{EnvSource, SecretKeys};
use crate::utils::secret::Secret;

mod command;

pub use command::{TIMEOUT_VAR as COMMAND_TIMEOUT_VAR, TTL_VAR as COMMAND_TTL_VAR};

/// Suffix of the companion variable naming a file that holds the secret.
pub const FILE_SUFFIX: &str = "_FILE";

/// Suffix of the companion variable naming a helper command whose output is
/// the secret (ADR-0090).
pub const COMMAND_SUFFIX: &str = "_COMMAND";

/// Suffix of the companion variable naming another environment variable that
/// holds the secret (rust-works/jiraiya#421).
pub const ENV_SUFFIX: &str = "_ENV";

/// Every secret environment variable jiraiya reads. Each is read only
/// through this module and so always accepts a `<NAME>_FILE` companion.
///
/// The grep guard in this module's tests fails the build if a secret-shaped
/// variable is read anywhere else, or if a new one is neither listed here nor
/// in [`EXEMPT_SECRET_ENV_VARS`].
pub const SECRET_ENV_VARS: &[&str] = &[
    // Atlassian
    "ATLASSIAN_API_TOKEN",
    "ATLASSIAN_PAT",
    // OAuth 2.0 (3LO): the tokens `jiraiya login` stores and the client
    // secret of the user's own app (rust-works/jiraiya#606).
    "ATLASSIAN_OAUTH_ACCESS_TOKEN",
    "ATLASSIAN_OAUTH_REFRESH_TOKEN",
    "JIRAIYA_OAUTH_CLIENT_SECRET",
];

/// Secret-shaped names that are deliberately **not** read through this
/// resolver, each with the reason. Keep this list short: every entry is an
/// exception to STYLE-0030.
pub const EXEMPT_SECRET_ENV_VARS: &[(&str, &str)] = &[];

/// Why a secret could not be resolved. Messages name variables, paths, modes
/// and uids only — never the secret's bytes.
#[derive(Debug, Error)]
pub enum SecretEnvError {
    /// `NAME` and `NAME_FILE` are both set in the same layer.
    #[error("both {name} and {file_var} are set; set only one of them")]
    Conflict {
        /// The variable holding the secret directly.
        name: String,
        /// Its `_FILE` companion.
        file_var: String,
    },

    /// Two or more of `NAME`, `NAME_FILE`, `NAME_COMMAND` and `NAME_ENV`
    /// are set in the same layer, at least one of them the command or the
    /// `_ENV`.
    #[error("{} are set; set only one of them", join_names(set))]
    SourcesConflict {
        /// The variables that are set, in `NAME`, `NAME_FILE`, `NAME_COMMAND`,
        /// `NAME_ENV` order.
        set: Vec<String>,
    },

    /// The `_ENV` value is not a variable name. It is not shown: it may be
    /// the secret itself, pasted into the wrong variable.
    #[error(
        "{env_var} must hold the name of an environment variable (letters, digits and _, \
         not starting with a digit); its value is not shown, in case it is the secret itself"
    )]
    EnvNameInvalid {
        /// The variable naming the other variable.
        env_var: String,
    },

    /// The `_ENV` value names a variable that may not hold the secret: an
    /// `_ENV` (itself or another), or a registered secret or companion.
    #[error("{env_var} names {target}, {reason}")]
    EnvNameRefused {
        /// The variable naming the other variable.
        env_var: String,
        /// The variable it names, as [`EnvTarget`] shows it.
        target: EnvTarget,
        /// Why that variable may not be used.
        reason: &'static str,
    },

    /// The variable `_ENV` names is unset or empty in the process
    /// environment.
    #[error("{env_var} names {target}, which is not set in the process environment")]
    EnvNameUnset {
        /// The variable naming the other variable.
        env_var: String,
        /// The variable it names, as [`EnvTarget`] shows it.
        target: EnvTarget,
    },

    /// The `_COMMAND` value cannot be split into a program and arguments.
    #[error("cannot run the command named by {command_var}: {reason}")]
    CommandSplit {
        /// The variable naming the command.
        command_var: String,
        /// What is wrong with it.
        reason: &'static str,
    },

    /// The command's program could not be started.
    #[error("cannot run {program}, named by {command_var}: {source}{hint}")]
    CommandSpawn {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
        /// A remedy for a program not found, or empty.
        hint: &'static str,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// The command ran but did not exit successfully.
    #[error("{program}, named by {command_var}, failed ({status}){detail}")]
    CommandFailed {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
        /// `exit code N` or the signal that ended it.
        status: String,
        /// Its escaped, truncated standard error as `: <text>`, or empty.
        detail: String,
    },

    /// The command did not finish in time and was killed.
    #[error(
        "{program}, named by {command_var}, did not finish within {secs}s and was killed; \
         raise {COMMAND_TIMEOUT_VAR} if it is waiting for you to approve a prompt"
    )]
    CommandTimedOut {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
        /// The timeout that expired.
        secs: u64,
    },

    /// The command wrote more than the accepted amount to standard output.
    #[error("{program}, named by {command_var}, wrote more than {limit} bytes of output")]
    CommandOutputTooLarge {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
        /// The most output accepted.
        limit: usize,
    },

    /// The command succeeded but wrote nothing (after trimming one newline).
    #[error("{program}, named by {command_var}, printed no secret")]
    CommandEmptyOutput {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
    },

    /// The command's output is not valid UTF-8.
    #[error("the output of {program}, named by {command_var}, is not valid UTF-8")]
    CommandNotUtf8 {
        /// The variable naming the command.
        command_var: String,
        /// The program (`argv[0]`); the arguments are never shown.
        program: String,
    },

    /// The `_FILE` value is not an absolute path.
    #[error("{file_var} must be an absolute path, got '{}'", path.display())]
    RelativePath {
        /// The variable naming the file.
        file_var: String,
        /// The offending path.
        path: PathBuf,
    },

    /// The file could not be opened, inspected, or read.
    #[error("cannot read the secret file {} named by {file_var}: {source}", path.display())]
    Unreadable {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
        /// The underlying I/O error.
        source: std::io::Error,
    },

    /// The path (after following symlinks) is not a regular file.
    #[error("the secret file {} named by {file_var} is not a regular file", path.display())]
    NotAFile {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
    },

    /// The file is empty (after trimming one trailing newline).
    #[error("the secret file {} named by {file_var} is empty", path.display())]
    Empty {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
    },

    /// The file's contents are not valid UTF-8.
    #[error("the secret file {} named by {file_var} is not valid UTF-8", path.display())]
    NotUtf8 {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
    },

    /// A file owned by the current user grants group or other permission
    /// bits.
    #[error(
        "the secret file {path} named by {file_var} has mode {mode}, which grants group or \
         other access; restrict it with `chmod 600 {path}`",
        path = path.display(),
        mode = OctalMode(*mode)
    )]
    LoosePermissions {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
        /// The permission bits found (`st_mode & 0o777`).
        mode: u32,
    },

    /// A root-owned file that group or other users can write.
    #[error(
        "the secret file {path} named by {file_var} is owned by root but has mode {mode}, \
         which lets group or other users write it; remove that with `chmod go-w {path}`",
        path = path.display(),
        mode = OctalMode(*mode)
    )]
    WritableByOthers {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
        /// The permission bits found (`st_mode & 0o777`).
        mode: u32,
    },

    /// The file is owned by neither the current user nor root.
    #[error(
        "the secret file {} named by {file_var} is owned by uid {owner}, which is neither \
         the current user (uid {expected}) nor root; take ownership of it (or copy it) and \
         `chmod 600` it",
        path.display()
    )]
    WrongOwner {
        /// The variable naming the file.
        file_var: String,
        /// The file's path.
        path: PathBuf,
        /// The file's owner uid.
        owner: u32,
        /// The effective uid of this process.
        expected: u32,
    },
}

/// The variable a `NAME_ENV` companion names, as an error message shows it.
///
/// The name is shown only when it looks like a variable name rather than a
/// secret pasted into `NAME_ENV` by mistake: capitals, digits and `_`, not
/// starting with a digit, at most 64 characters, and with an `_` unless it
/// is at most 12 characters (`PATH`, `HOME`). An
/// all-capitals token is long and has no `_`, so it is never echoed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnvTarget(Option<String>);

/// The longest `NAME_ENV` target an error shows.
const MAX_SHOWN_NAME: usize = 64;

/// The longest `NAME_ENV` target without an `_` that an error shows.
const SHORT_NAME: usize = 12;

impl EnvTarget {
    fn of(name: &str) -> Self {
        let capitals = name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
            && name.bytes().next().is_some_and(|b| !b.is_ascii_digit());
        let shaped =
            name.len() <= MAX_SHOWN_NAME && (name.contains('_') || name.len() <= SHORT_NAME);
        Self((capitals && shaped).then(|| name.to_string()))
    }
}

impl fmt::Display for EnvTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Some(name) => f.write_str(name),
            None => f.write_str(
                "a variable whose name is not shown (it does not look like a variable name)",
            ),
        }
    }
}

/// `a, b and c` / `a and b`, for a conflict message.
fn join_names(names: &[String]) -> String {
    match names {
        [] => String::new(),
        [only] => only.clone(),
        [init @ .., last] => format!("{} and {last}", init.join(", ")),
    }
}

/// Formats permission bits as `0644`.
struct OctalMode(u32);

impl fmt::Display for OctalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04o}", self.0)
    }
}

/// Returns `<name>_FILE`.
#[must_use]
pub fn file_var_name(name: &str) -> String {
    format!("{name}{FILE_SUFFIX}")
}

/// Returns `<name>_COMMAND`.
#[must_use]
pub fn command_var_name(name: &str) -> String {
    format!("{name}{COMMAND_SUFFIX}")
}

/// Returns `<name>_ENV`.
#[must_use]
pub fn env_var_name(name: &str) -> String {
    format!("{name}{ENV_SUFFIX}")
}

/// The four spellings of the secret `name`, in the order the resolver reads
/// them: `NAME`, `NAME_FILE`, `NAME_COMMAND` and `NAME_ENV`. For code that
/// copies or removes a secret's configuration without resolving it.
#[must_use]
pub fn spellings(name: &str) -> [String; 4] {
    [
        name.to_string(),
        file_var_name(name),
        command_var_name(name),
        env_var_name(name),
    ]
}

/// The companions of a secret's name, as owned strings: `NAME_FILE`,
/// `NAME_COMMAND` and `NAME_ENV`.
struct Companions {
    file: String,
    command: String,
    env: String,
}

impl Companions {
    fn of(name: &str) -> Self {
        Self {
            file: file_var_name(name),
            command: command_var_name(name),
            env: env_var_name(name),
        }
    }

    fn keys<'a>(&'a self, name: &'a str) -> SecretKeys<'a> {
        SecretKeys {
            value: name,
            file: &self.file,
            command: &self.command,
            env: &self.env,
        }
    }
}

/// Resolves the secret `name` from whichever one of its four spellings is
/// set. `Ok(None)` means none is.
///
/// The spellings are `name` itself, the file its `name_FILE` companion points
/// at, the output of the helper its `name_COMMAND` companion names, and the
/// process environment variable its `name_ENV` companion names.
///
/// # Errors
///
/// See [`SecretEnvError`]: two set in one layer; a `_FILE` that is relative,
/// unreadable, not a regular file, empty, not UTF-8, or neither the current
/// user's and owner-only nor root's and read-only to others; a `_COMMAND`
/// that cannot be split or run, fails, times out, or prints nothing usable;
/// or an `_ENV` that names no usable variable, or one that is not set.
pub fn secret_var(env: &impl EnvSource, name: &str) -> Result<Option<Secret>, SecretEnvError> {
    debug_assert!(
        SECRET_ENV_VARS.contains(&name),
        "{name} must be registered in SECRET_ENV_VARS"
    );
    let names = Companions::of(name);
    let sources = env.var_sources(&names.keys(name));
    let set = |v: Option<String>| v.filter(|v| !v.is_empty());
    let value = set(sources.value);
    let file = set(sources.file);
    let command = set(sources.command);
    let target = set(sources.env);
    match (
        value.as_deref(),
        file.as_deref(),
        command.as_deref(),
        target.as_deref(),
    ) {
        (value, file, None, None) => resolve_secret_pair(name, value, &names.file, file),
        (None, None, Some(command), None) => {
            command::resolve(&names.command, command, command::Limits::from_env(env)).map(Some)
        }
        (None, None, None, Some(target)) => read_env_target(env, &names.env, target).map(Some),
        (value, file, command, target) => Err(SecretEnvError::SourcesConflict {
            set: [
                value.map(|_| name),
                file.map(|_| names.file.as_str()),
                command.map(|_| names.command.as_str()),
                target.map(|_| names.env.as_str()),
            ]
            .into_iter()
            .flatten()
            .map(str::to_string)
            .collect(),
        }),
    }
}

/// Reads the secret from the process environment variable `target`, which
/// the companion `env_var` named, after refusing a name that would chain or
/// that is not a variable name at all.
fn read_env_target(
    env: &impl EnvSource,
    env_var: &str,
    target: &str,
) -> Result<Secret, SecretEnvError> {
    check_env_target(env_var, target)?;
    env.process_var(target)
        .filter(|v| !v.is_empty())
        .map(Secret::new)
        .ok_or_else(|| SecretEnvError::EnvNameUnset {
            env_var: env_var.to_string(),
            target: EnvTarget::of(target),
        })
}

/// Refuses a `NAME_ENV` value that is not a portable variable name, that
/// names an `_ENV` (itself or another, so there are no chains), or that
/// names a registered secret or one of its companions, which the resolver
/// reads itself. Compared without regard to case, as Windows looks variables
/// up.
fn check_env_target(env_var: &str, target: &str) -> Result<(), SecretEnvError> {
    let valid = target
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        && target.bytes().next().is_some_and(|b| !b.is_ascii_digit());
    if !valid {
        return Err(SecretEnvError::EnvNameInvalid {
            env_var: env_var.to_string(),
        });
    }
    let refused = |reason| SecretEnvError::EnvNameRefused {
        env_var: env_var.to_string(),
        target: EnvTarget::of(target),
        reason,
    };
    let upper = target.to_ascii_uppercase();
    if upper.ends_with(ENV_SUFFIX) {
        return Err(refused(
            "which is an _ENV variable itself; name the variable that holds the secret, not \
             another _ENV",
        ));
    }
    let jiraiyas = SECRET_ENV_VARS.iter().any(|name| {
        let names = Companions::of(name);
        [*name, &names.file, &names.command].contains(&upper.as_str())
    });
    if jiraiyas {
        return Err(refused(
            "which is one of jiraiya's own secret variables; name a variable of your own that \
             holds the secret",
        ));
    }
    Ok(())
}

/// Resolves one already-read secret pair: the secret held directly
/// (`value`, labelled `name`) or a path to a file holding it (`file`,
/// labelled `file_var`). `Ok(None)` means neither is set.
///
/// [`secret_var`]'s rules, for a secret that is not an environment variable:
/// a settings.json field with a `<field>_file` companion (STYLE-0030, #2008).
/// No field in jiraiya's own settings is one yet; [`secret_var`] is the
/// production caller, and the function stays public as the seam STYLE-0030
/// names for the first such field. The labels only name the pair in errors, e.g.
/// `section.accounts.work.client_secret`.
///
/// # Errors
///
/// As [`secret_var`].
pub fn resolve_secret_pair(
    name: &str,
    value: Option<&str>,
    file_var: &str,
    file: Option<&str>,
) -> Result<Option<Secret>, SecretEnvError> {
    let value = value.filter(|v| !v.is_empty());
    let file = file.filter(|v| !v.is_empty());
    match (value, file) {
        (Some(_), Some(_)) => Err(SecretEnvError::Conflict {
            name: name.to_string(),
            file_var: file_var.to_string(),
        }),
        (Some(value), None) => Ok(Some(Secret::new(value))),
        (None, Some(path)) => read_secret_file(file_var, Path::new(path)).map(Some),
        (None, None) => Ok(None),
    }
}

/// [`secret_var`] over aliases in precedence order: the first name whose
/// pair is set wins. A conflict is only ever within one name's pair.
///
/// # Errors
///
/// As [`secret_var`], for the first name whose pair is set.
pub fn secret_var_any(
    env: &impl EnvSource,
    names: &[&str],
) -> Result<Option<Secret>, SecretEnvError> {
    for name in names {
        if let Some(secret) = secret_var(env, name)? {
            return Ok(Some(secret));
        }
    }
    Ok(None)
}

/// Whether any of `name`, `name_FILE`, `name_COMMAND` or `name_ENV` is set
/// (non-empty).
///
/// Reads no file, runs no command and reads no variable an `_ENV` names — a
/// status report must never prompt. For presence-only reports such as
/// `auth status`.
#[must_use]
pub fn secret_var_is_set(env: &impl EnvSource, name: &str) -> bool {
    debug_assert!(
        SECRET_ENV_VARS.contains(&name),
        "{name} must be registered in SECRET_ENV_VARS"
    );
    let names = Companions::of(name);
    let sources = env.var_sources(&names.keys(name));
    let set = |v: Option<String>| v.is_some_and(|v| !v.is_empty());
    set(sources.value) || set(sources.file) || set(sources.command) || set(sources.env)
}

/// The names of `name`, `name_FILE`, `name_COMMAND` and `name_ENV` that `env`
/// sets (non-empty), in that order. Reads no file, runs no command and reads
/// no variable an `_ENV` names.
///
/// For naming a variable that is set but ignored, such as an exported token
/// while a profile is selected (rust-works/jiraiya#415).
#[must_use]
pub fn secret_vars_set(env: &impl EnvSource, name: &str) -> Vec<String> {
    debug_assert!(
        SECRET_ENV_VARS.contains(&name),
        "{name} must be registered in SECRET_ENV_VARS"
    );
    let names = Companions::of(name);
    [name.to_string(), names.file, names.command, names.env]
        .into_iter()
        .filter(|key| env.var(key).is_some_and(|v| !v.is_empty()))
        .collect()
}

/// Reads a secret from `path`, which the variable `file_var` named.
///
/// Checks the path is absolute, follows symlinks, requires a regular file
/// that is either the current user's and owner-only or root's and not
/// writable by others (Unix), and trims exactly one trailing newline.
///
/// # Errors
///
/// See [`SecretEnvError`].
pub fn read_secret_file(file_var: &str, path: &Path) -> Result<Secret, SecretEnvError> {
    if !path.is_absolute() {
        return Err(SecretEnvError::RelativePath {
            file_var: file_var.to_string(),
            path: path.to_path_buf(),
        });
    }
    let unreadable = |source| SecretEnvError::Unreadable {
        file_var: file_var.to_string(),
        path: path.to_path_buf(),
        source,
    };
    // Stat before opening so a FIFO or device never blocks the open, then
    // re-check the opened handle so the checks apply to what is actually read.
    check_metadata(
        file_var,
        path,
        &std::fs::metadata(path).map_err(unreadable)?,
    )?;
    let mut file = std::fs::File::open(path).map_err(unreadable)?;
    check_metadata(file_var, path, &file.metadata().map_err(unreadable)?)?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).map_err(unreadable)?;
    let mut text = String::from_utf8(bytes).map_err(|_| SecretEnvError::NotUtf8 {
        file_var: file_var.to_string(),
        path: path.to_path_buf(),
    })?;
    trim_one_newline(&mut text);
    if text.is_empty() {
        return Err(SecretEnvError::Empty {
            file_var: file_var.to_string(),
            path: path.to_path_buf(),
        });
    }
    Ok(Secret::new(text))
}

/// Removes exactly one trailing `\n` or `\r\n`, and nothing else: secrets may
/// legitimately contain other whitespace.
fn trim_one_newline(text: &mut String) {
    if text.ends_with("\r\n") {
        text.truncate(text.len() - 2);
    } else if text.ends_with('\n') {
        text.truncate(text.len() - 1);
    }
}

/// Requires a regular file and, on Unix, passes [`check_unix_security`].
fn check_metadata(
    file_var: &str,
    path: &Path,
    metadata: &std::fs::Metadata,
) -> Result<(), SecretEnvError> {
    if !metadata.is_file() {
        return Err(SecretEnvError::NotAFile {
            file_var: file_var.to_string(),
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        check_unix_security(
            file_var,
            path,
            metadata.mode(),
            metadata.uid(),
            nix::unistd::geteuid().as_raw(),
        )?;
    }
    Ok(())
}

/// The uid of `root`, whose read-only files are accepted as secrets.
#[cfg(unix)]
const ROOT_UID: u32 = 0;

/// The pure half of [`check_metadata`]'s Unix check, so the root-owned and
/// wrong-owner cases are testable without root.
///
/// - A **root-owned** file is accepted when no group or other user can write
///   it (`mode & 0o022 == 0`). Group and other *read* is allowed, because
///   that is how Kubernetes (`fsGroup`, default `0644`) and Docker Swarm
///   (`0444`) project secrets. Only root could have put it there, so a
///   same-user process can't have planted or swapped it.
/// - A file **owned by the effective uid** must be owner-only
///   (`mode & 0o077 == 0`): on a workstation there is no reason for anyone
///   else to see it.
/// - Any other owner is refused.
#[cfg(unix)]
fn check_unix_security(
    file_var: &str,
    path: &Path,
    mode: u32,
    owner: u32,
    euid: u32,
) -> Result<(), SecretEnvError> {
    let mode = mode & 0o777;
    if owner == ROOT_UID {
        if mode & 0o022 != 0 {
            return Err(SecretEnvError::WritableByOthers {
                file_var: file_var.to_string(),
                path: path.to_path_buf(),
                mode,
            });
        }
        return Ok(());
    }
    if owner != euid {
        return Err(SecretEnvError::WrongOwner {
            file_var: file_var.to_string(),
            path: path.to_path_buf(),
            owner,
            expected: euid,
        });
    }
    if mode & 0o077 != 0 {
        return Err(SecretEnvError::LoosePermissions {
            file_var: file_var.to_string(),
            path: path.to_path_buf(),
            mode,
        });
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
pub(crate) mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;

    const NAME: &str = "ATLASSIAN_PAT";
    const FILE_VAR: &str = "ATLASSIAN_PAT_FILE";
    const SECRET_BYTES: &str = "sekret-bytes-never-logged";

    /// Writes `contents` to a fresh file with `mode` in its own temp dir.
    fn secret_file(contents: &[u8], mode: u32) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("secret");
        std::fs::write(&path, contents).unwrap();
        set_mode(&path, mode);
        (dir, path)
    }

    #[cfg(unix)]
    fn set_mode(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[cfg(not(unix))]
    fn set_mode(_path: &Path, _mode: u32) {}

    fn env_with_file(path: &Path) -> MapEnv {
        MapEnv::new().with(FILE_VAR, path.to_str().unwrap())
    }

    fn resolve(env: &MapEnv) -> Result<Option<String>, SecretEnvError> {
        secret_var(env, NAME).map(|s| s.map(|s| s.expose_secret().to_string()))
    }

    #[test]
    fn only_the_variable_is_used_verbatim() {
        let env = MapEnv::new().with(NAME, " value with spaces \n");
        assert_eq!(
            resolve(&env).unwrap().as_deref(),
            Some(" value with spaces \n")
        );
    }

    #[test]
    fn only_the_file_is_read() {
        let (_dir, path) = secret_file(b"from-file\n", 0o600);
        assert_eq!(
            resolve(&env_with_file(&path)).unwrap().as_deref(),
            Some("from-file")
        );
    }

    #[test]
    fn neither_set_is_none() {
        assert!(resolve(&MapEnv::new()).unwrap().is_none());
    }

    #[test]
    fn empty_values_count_as_unset() {
        let env = MapEnv::new().with(NAME, "").with(FILE_VAR, "");
        assert!(resolve(&env).unwrap().is_none());
        assert!(!secret_var_is_set(&env, NAME));
        // An empty NAME does not conflict with a set NAME_FILE.
        let (_dir, path) = secret_file(b"f", 0o600);
        let env = env_with_file(&path).with(NAME, "");
        assert_eq!(resolve(&env).unwrap().as_deref(), Some("f"));
    }

    #[test]
    fn both_set_is_a_conflict_naming_both() {
        let (_dir, path) = secret_file(b"f", 0o600);
        let env = env_with_file(&path).with(NAME, "v");
        let err = resolve(&env).unwrap_err();
        assert!(matches!(err, SecretEnvError::Conflict { .. }));
        let msg = err.to_string();
        assert!(msg.contains(NAME) && msg.contains(FILE_VAR), "{msg}");
    }

    #[test]
    fn empty_file_is_an_error_not_unset() {
        for contents in [&b""[..], b"\n", b"\r\n"] {
            let (_dir, path) = secret_file(contents, 0o600);
            let err = resolve(&env_with_file(&path)).unwrap_err();
            assert!(matches!(err, SecretEnvError::Empty { .. }), "{contents:?}");
        }
    }

    #[test]
    fn missing_file_is_unreadable_and_names_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent");
        let err = resolve(&env_with_file(&path)).unwrap_err();
        assert!(matches!(err, SecretEnvError::Unreadable { .. }));
        assert!(err.to_string().contains(path.to_str().unwrap()));
        assert!(err.to_string().contains(FILE_VAR));
    }

    #[test]
    fn a_directory_is_not_a_file() {
        let dir = tempfile::tempdir().unwrap();
        let err = resolve(&env_with_file(dir.path())).unwrap_err();
        assert!(matches!(err, SecretEnvError::NotAFile { .. }));
    }

    #[test]
    fn relative_path_is_rejected() {
        let env = MapEnv::new().with(FILE_VAR, "secrets/key");
        let err = resolve(&env).unwrap_err();
        assert!(matches!(err, SecretEnvError::RelativePath { .. }));
        assert!(err.to_string().contains("absolute"));
    }

    #[test]
    fn trims_exactly_one_trailing_crlf() {
        let (_dir, path) = secret_file(b"crlf\r\n", 0o600);
        assert_eq!(
            resolve(&env_with_file(&path)).unwrap().as_deref(),
            Some("crlf")
        );
    }

    #[test]
    fn trims_only_one_newline_and_keeps_other_whitespace() {
        let (_dir, path) = secret_file(b"  in ner \t\n\n", 0o600);
        assert_eq!(
            resolve(&env_with_file(&path)).unwrap().as_deref(),
            Some("  in ner \t\n")
        );
    }

    #[test]
    fn non_utf8_is_rejected() {
        let (_dir, path) = secret_file(&[0xff, 0xfe, b'x'], 0o600);
        let err = resolve(&env_with_file(&path)).unwrap_err();
        assert!(matches!(err, SecretEnvError::NotUtf8 { .. }));
    }

    #[cfg(unix)]
    #[test]
    fn mode_0600_and_0400_are_accepted() {
        for mode in [0o600, 0o400] {
            let (_dir, path) = secret_file(b"ok", mode);
            assert_eq!(
                resolve(&env_with_file(&path)).unwrap().as_deref(),
                Some("ok")
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn mode_0644_is_rejected_with_the_mode_and_the_fix() {
        let (_dir, path) = secret_file(SECRET_BYTES.as_bytes(), 0o644);
        let err = resolve(&env_with_file(&path)).unwrap_err();
        assert!(matches!(
            err,
            SecretEnvError::LoosePermissions { mode: 0o644, .. }
        ));
        let msg = err.to_string();
        assert!(msg.contains("0644"), "{msg}");
        assert!(
            msg.contains(&format!("chmod 600 {}", path.display())),
            "{msg}"
        );
        assert!(!msg.contains(SECRET_BYTES), "{msg}");
    }

    #[cfg(unix)]
    #[test]
    fn any_group_or_other_bit_is_rejected() {
        for mode in [0o640, 0o604, 0o610, 0o601] {
            let (_dir, path) = secret_file(b"x", mode);
            // patchcov: coverage ignore reason="the loop above runs this 4 times and every mode fails the same way; verified locally that llvm-cov still reports 0 hits on the matches!( line — a region-attribution artifact on the nested assert!/matches! macro call, not an untested path"
            assert!(
                matches!(
                    resolve(&env_with_file(&path)).unwrap_err(),
                    SecretEnvError::LoosePermissions { .. }
                ),
                "{mode:o}"
            );
            // patchcov: coverage end
        }
    }

    #[cfg(unix)]
    #[test]
    fn another_users_file_is_rejected_by_the_pure_check() {
        let path = Path::new("/home/other/key");
        let err = check_unix_security(FILE_VAR, path, 0o100_600, 502, 501).unwrap_err();
        assert!(matches!(
            err,
            SecretEnvError::WrongOwner {
                owner: 502,
                expected: 501,
                ..
            }
        ));
        let msg = err.to_string();
        assert!(msg.contains("uid 502") && msg.contains("uid 501"), "{msg}");
        // The file type bits are masked off before the mode check.
        assert!(check_unix_security(FILE_VAR, path, 0o100_600, 501, 501).is_ok());
    }

    /// Container secrets are root-owned and often group/world-readable:
    /// Kubernetes projects `0644` (or `0440` with `fsGroup`), Docker Swarm
    /// `0444`. They are accepted whether the process runs as root or not.
    #[cfg(unix)]
    #[test]
    fn root_owned_read_only_secrets_are_accepted() {
        let path = Path::new("/run/secrets/key");
        for mode in [0o100_400, 0o100_440, 0o100_444, 0o100_600, 0o100_644] {
            for euid in [0, 501] {
                assert!(
                    check_unix_security(FILE_VAR, path, mode, ROOT_UID, euid).is_ok(),
                    "mode {mode:o} euid {euid}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn root_owned_secrets_writable_by_others_are_rejected() {
        let path = Path::new("/run/secrets/key");
        for mode in [0o100_664, 0o100_646, 0o100_666, 0o100_620] {
            let err = check_unix_security(FILE_VAR, path, mode, ROOT_UID, 501).unwrap_err();
            assert!(
                matches!(err, SecretEnvError::WritableByOthers { .. }),
                "mode {mode:o}"
            );
            let msg = err.to_string();
            assert!(msg.contains("chmod go-w /run/secrets/key"), "{msg}");
        }
    }

    /// Running as root doesn't loosen the rule for root's own files beyond
    /// the container shape: still no group/other write.
    #[cfg(unix)]
    #[test]
    fn root_process_still_rejects_group_writable_root_files() {
        let path = Path::new("/run/secrets/key");
        assert!(matches!(
            check_unix_security(FILE_VAR, path, 0o100_660, ROOT_UID, ROOT_UID).unwrap_err(),
            SecretEnvError::WritableByOthers { .. }
        ));
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_followed_and_the_target_is_checked() {
        let (dir, target) = secret_file(b"via-link\n", 0o600);
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert_eq!(
            resolve(&env_with_file(&link)).unwrap().as_deref(),
            Some("via-link")
        );

        set_mode(&target, 0o644);
        assert!(matches!(
            resolve(&env_with_file(&link)).unwrap_err(),
            SecretEnvError::LoosePermissions { mode: 0o644, .. }
        ));
    }

    #[test]
    fn no_error_message_contains_the_secret_bytes() {
        let (_dir, path) = secret_file(SECRET_BYTES.as_bytes(), 0o600);
        let env = env_with_file(&path).with(NAME, SECRET_BYTES);
        let err = resolve(&env).unwrap_err();
        assert!(!err.to_string().contains(SECRET_BYTES));
        assert!(!format!("{err:?}").contains(SECRET_BYTES));
    }

    #[test]
    fn aliases_keep_precedence_and_only_conflict_within_a_pair() {
        let (_dir, path) = secret_file(b"from-file", 0o600);
        let names = ["ATLASSIAN_PAT", "ATLASSIAN_API_TOKEN"];

        // A_FILE with B set: A wins, no conflict.
        let env = MapEnv::new()
            .with("ATLASSIAN_PAT_FILE", path.to_str().unwrap())
            .with("ATLASSIAN_API_TOKEN", "b");
        let got = secret_var_any(&env, &names).unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // Only the lower-precedence alias's file is set.
        let env = MapEnv::new().with("ATLASSIAN_API_TOKEN_FILE", path.to_str().unwrap());
        let got = secret_var_any(&env, &names).unwrap().unwrap();
        assert_eq!(got.expose_secret(), "from-file");

        // A conflict within the winning pair is still an error.
        let env = MapEnv::new()
            .with("ATLASSIAN_PAT", "a")
            .with("ATLASSIAN_PAT_FILE", path.to_str().unwrap());
        assert!(matches!(
            secret_var_any(&env, &names).unwrap_err(),
            SecretEnvError::Conflict { .. }
        ));

        assert!(secret_var_any(&MapEnv::new(), &names).unwrap().is_none());
    }

    #[test]
    fn is_set_does_not_read_the_file() {
        let env = MapEnv::new().with(FILE_VAR, "/definitely/not/there");
        assert!(secret_var_is_set(&env, NAME));
        assert!(secret_var_is_set(&MapEnv::new().with(NAME, "v"), NAME));
        assert!(!secret_var_is_set(&MapEnv::new(), NAME));
    }

    // ── `_COMMAND` (#2011, ADR-0090) ──

    const COMMAND_VAR: &str = "ATLASSIAN_PAT_COMMAND";

    /// Zero disables the cache, so a test never sees another's result.
    ///
    /// Unix only, like its callers: they run Unix programs (`/usr/bin/printf`,
    /// `/bin/sh`).
    #[cfg(unix)]
    fn command_env(command: &str) -> MapEnv {
        MapEnv::new()
            .with(COMMAND_VAR, command)
            .with(COMMAND_TTL_VAR, "0")
    }

    #[cfg(unix)]
    #[test]
    fn only_the_command_is_run() {
        let env = command_env("/usr/bin/printf %s from-command");
        assert_eq!(resolve(&env).unwrap().as_deref(), Some("from-command"));
    }

    #[test]
    fn is_set_counts_a_command_without_running_it() {
        // Would fail if run: the program does not exist.
        let env = MapEnv::new().with(COMMAND_VAR, "/definitely/not/there");
        assert!(secret_var_is_set(&env, NAME));
        assert!(!secret_var_is_set(
            &MapEnv::new().with(COMMAND_VAR, ""),
            NAME
        ));
    }

    #[test]
    fn vars_set_names_each_set_form_without_reading_or_running_it() {
        let env = MapEnv::new()
            .with(NAME, "")
            .with(FILE_VAR, "/definitely/not/there")
            .with(COMMAND_VAR, "/definitely/not/there");
        assert_eq!(secret_vars_set(&env, NAME), [FILE_VAR, COMMAND_VAR]);
        assert_eq!(
            secret_vars_set(&MapEnv::new().with(NAME, "v"), NAME),
            [NAME]
        );
        assert!(secret_vars_set(&MapEnv::new(), NAME).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn is_set_never_spawns_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let env = command_env(&format!("/usr/bin/touch {}", marker.display()));
        assert!(secret_var_is_set(&env, NAME));
        assert!(!marker.exists(), "a status check ran the helper");
    }

    #[test]
    fn an_empty_command_counts_as_unset() {
        let env = MapEnv::new().with(COMMAND_VAR, "").with(NAME, "direct");
        assert_eq!(resolve(&env).unwrap().as_deref(), Some("direct"));
        assert_eq!(resolve(&MapEnv::new().with(COMMAND_VAR, "")).unwrap(), None);
    }

    #[test]
    fn a_command_with_either_other_source_is_a_conflict_naming_every_one_set() {
        let (_tmp, path) = secret_file(b"x\n", 0o600);
        let file = path.to_str().unwrap();
        let cases: [(MapEnv, &str); 3] = [
            (
                MapEnv::new().with(NAME, "v").with(COMMAND_VAR, "/bin/true"),
                "ATLASSIAN_PAT and ATLASSIAN_PAT_COMMAND are set",
            ),
            (
                MapEnv::new()
                    .with(FILE_VAR, file)
                    .with(COMMAND_VAR, "/bin/true"),
                "ATLASSIAN_PAT_FILE and ATLASSIAN_PAT_COMMAND are set",
            ),
            (
                MapEnv::new()
                    .with(NAME, "v")
                    .with(FILE_VAR, file)
                    .with(COMMAND_VAR, "/bin/true"),
                "ATLASSIAN_PAT, ATLASSIAN_PAT_FILE and ATLASSIAN_PAT_COMMAND are set",
            ),
        ];
        for (env, expected) in cases {
            let err = resolve(&env).unwrap_err();
            assert!(
                matches!(err, SecretEnvError::SourcesConflict { .. }),
                "{err}"
            );
            assert!(err.to_string().starts_with(expected), "{err}");
            assert!(err.to_string().ends_with("set only one of them"), "{err}");
        }
    }

    #[test]
    fn a_conflict_never_runs_the_command() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let env = MapEnv::new()
            .with(NAME, "v")
            .with(COMMAND_VAR, &format!("/usr/bin/touch {}", marker.display()));
        assert!(resolve(&env).is_err());
        assert!(!marker.exists());
    }

    #[cfg(unix)]
    #[test]
    fn aliases_keep_precedence_across_commands() {
        let names = ["ATLASSIAN_PAT", "ATLASSIAN_API_TOKEN"];
        let env = MapEnv::new()
            .with("ATLASSIAN_PAT_COMMAND", "/usr/bin/printf %s first")
            .with("ATLASSIAN_API_TOKEN", "second")
            .with(COMMAND_TTL_VAR, "0");
        assert_eq!(
            secret_var_any(&env, &names)
                .unwrap()
                .unwrap()
                .expose_secret(),
            "first"
        );
        // A conflict within the winning name is still an error; the later
        // alias is never consulted.
        let env = MapEnv::new()
            .with("ATLASSIAN_PAT", "a")
            .with("ATLASSIAN_PAT_COMMAND", "/bin/true")
            .with("ATLASSIAN_API_TOKEN", "b");
        assert!(secret_var_any(&env, &names).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_command_reports_the_variable_and_never_the_arguments() {
        let env = command_env("/bin/sh -c 'exit 7' --token=hunter2");
        let err = resolve(&env).unwrap_err();
        let text = err.to_string();
        assert!(text.contains(COMMAND_VAR), "{text}");
        assert!(text.contains("exit code 7"), "{text}");
        assert!(!text.contains("hunter2"), "{text}");
    }

    #[test]
    #[cfg(unix)]
    fn the_command_knobs_are_read_through_the_env_source() {
        // A 1s timeout from the MapEnv, not the process environment.
        let env = MapEnv::new()
            .with(COMMAND_VAR, "/bin/sleep 5")
            .with(COMMAND_TIMEOUT_VAR, "1")
            .with(COMMAND_TTL_VAR, "0");
        let err = resolve(&env).unwrap_err();
        assert!(
            matches!(err, SecretEnvError::CommandTimedOut { .. }),
            "{err}"
        );
    }

    // ── `_ENV` (rust-works/jiraiya#421) ──

    const ENV_VAR: &str = "ATLASSIAN_PAT_ENV";

    /// A process environment holding `WORK_PAT` and a layer naming it, the
    /// same `MapEnv` standing in for both.
    fn env_env(target: &str) -> MapEnv {
        MapEnv::new()
            .with(ENV_VAR, target)
            .with("WORK_PAT", "from-work-pat")
    }

    #[test]
    fn only_the_env_companion_reads_the_variable_it_names() {
        for name in SECRET_ENV_VARS {
            let env = MapEnv::new()
                .with(&env_var_name(name), "WORK_SECRET")
                .with("WORK_SECRET", "s3cret");
            let got = secret_var(&env, name).unwrap().unwrap();
            assert_eq!(got.expose_secret(), "s3cret", "{name}");
        }
        assert_eq!(
            resolve(&env_env("WORK_PAT")).unwrap().unwrap(),
            "from-work-pat"
        );
    }

    #[test]
    fn the_env_target_is_read_verbatim() {
        // No newline is trimmed: the variable holds the secret as it is.
        let env = MapEnv::new()
            .with(ENV_VAR, "WORK_PAT")
            .with("WORK_PAT", " spaced\n");
        assert_eq!(resolve(&env).unwrap().unwrap(), " spaced\n");
    }

    #[test]
    fn the_env_target_comes_from_the_process_environment_alone() {
        // A source whose settings layer sets the target, while the process
        // environment does not: the target is not found.
        struct SettingsOnlyTarget;
        impl EnvSource for SettingsOnlyTarget {
            fn var(&self, key: &str) -> Option<String> {
                match key {
                    ENV_VAR => Some("WORK_PAT".to_string()),
                    "WORK_PAT" => Some("from-settings".to_string()),
                    _ => None,
                }
            }
            fn process_var(&self, _key: &str) -> Option<String> {
                None
            }
        }
        // The settings layer does hold the target; it is just not read.
        assert_eq!(
            SettingsOnlyTarget.var("WORK_PAT").as_deref(),
            Some("from-settings")
        );
        let err = secret_var(&SettingsOnlyTarget, NAME).unwrap_err();
        assert!(matches!(err, SecretEnvError::EnvNameUnset { .. }), "{err}");
        assert_eq!(
            err.to_string(),
            "ATLASSIAN_PAT_ENV names WORK_PAT, which is not set in the process environment"
        );
    }

    #[test]
    fn an_unset_or_empty_target_is_an_error_not_unset() {
        for env in [
            MapEnv::new().with(ENV_VAR, "WORK_PAT"),
            MapEnv::new().with(ENV_VAR, "WORK_PAT").with("WORK_PAT", ""),
        ] {
            let err = resolve(&env).unwrap_err();
            assert!(matches!(err, SecretEnvError::EnvNameUnset { .. }), "{err}");
        }
    }

    #[test]
    fn an_empty_env_companion_counts_as_unset() {
        let env = MapEnv::new().with(ENV_VAR, "").with(NAME, "v");
        assert_eq!(resolve(&env).unwrap().as_deref(), Some("v"));
    }

    #[test]
    fn an_env_with_any_other_source_is_a_conflict_naming_every_one_set() {
        let (_dir, path) = secret_file(b"from-file", 0o600);
        let file = path.to_str().unwrap();
        let cases: [(MapEnv, &str); 4] = [
            (
                env_env("WORK_PAT").with(NAME, "v"),
                "ATLASSIAN_PAT and ATLASSIAN_PAT_ENV are set",
            ),
            (
                env_env("WORK_PAT").with(FILE_VAR, file),
                "ATLASSIAN_PAT_FILE and ATLASSIAN_PAT_ENV are set",
            ),
            (
                env_env("WORK_PAT").with(COMMAND_VAR, "/bin/true"),
                "ATLASSIAN_PAT_COMMAND and ATLASSIAN_PAT_ENV are set",
            ),
            (
                env_env("WORK_PAT")
                    .with(NAME, "v")
                    .with(FILE_VAR, file)
                    .with(COMMAND_VAR, "/bin/true"),
                "ATLASSIAN_PAT, ATLASSIAN_PAT_FILE, ATLASSIAN_PAT_COMMAND and ATLASSIAN_PAT_ENV \
                 are set",
            ),
        ];
        for (env, expected) in cases {
            let err = resolve(&env).unwrap_err();
            assert!(
                matches!(err, SecretEnvError::SourcesConflict { .. }),
                "{err}"
            );
            assert!(err.to_string().starts_with(expected), "{err}");
            assert!(!err.to_string().contains("from-work-pat"), "{err}");
        }
    }

    #[test]
    fn an_env_naming_an_env_or_a_jiraiya_secret_is_refused() {
        let chains = [
            ("ATLASSIAN_PAT_ENV", "is an _ENV variable itself"),
            ("WORK_PAT_ENV", "is an _ENV variable itself"),
            ("work_pat_env", "is an _ENV variable itself"),
            ("ATLASSIAN_API_TOKEN_ENV", "is an _ENV variable itself"),
            ("ATLASSIAN_PAT", "one of jiraiya's own secret variables"),
            (
                "ATLASSIAN_PAT_FILE",
                "one of jiraiya's own secret variables",
            ),
            (
                "ATLASSIAN_PAT_COMMAND",
                "one of jiraiya's own secret variables",
            ),
            (
                "ATLASSIAN_API_TOKEN",
                "one of jiraiya's own secret variables",
            ),
            (
                "atlassian_api_token",
                "one of jiraiya's own secret variables",
            ),
        ];
        for (target, reason) in chains {
            // A settings layer naming the variable, and a process environment
            // where every variable is set, so only the refusal can stop it.
            struct Chain<'a>(&'a str);
            impl EnvSource for Chain<'_> {
                fn var(&self, key: &str) -> Option<String> {
                    (key == ENV_VAR).then(|| self.0.to_string())
                }
                fn process_var(&self, _key: &str) -> Option<String> {
                    Some("chained".to_string())
                }
            }
            // The named variable would be found, were it not refused.
            assert!(Chain(target).process_var(target).is_some());
            let err = secret_var(&Chain(target), NAME).unwrap_err();
            assert!(
                matches!(err, SecretEnvError::EnvNameRefused { .. }),
                "{target}: {err}"
            );
            let text = err.to_string();
            assert!(text.starts_with("ATLASSIAN_PAT_ENV names "), "{text}");
            assert!(text.contains(reason), "{target}: {text}");
            assert!(!text.contains("chained"), "{text}");
        }
    }

    #[test]
    fn an_env_that_is_not_a_variable_name_is_refused_without_echoing_it() {
        for value in ["ATATT3x-pasted=token", "9LIVES", "has space", "a.b", "é"] {
            let env = MapEnv::new().with(ENV_VAR, value).with(value, "x");
            let err = resolve(&env).unwrap_err();
            assert!(
                matches!(err, SecretEnvError::EnvNameInvalid { .. }),
                "{err}"
            );
            let text = err.to_string();
            assert!(
                text.starts_with("ATLASSIAN_PAT_ENV must hold the name"),
                "{text}"
            );
            assert!(!text.contains(value), "{text}");
        }
    }

    #[test]
    fn a_target_not_in_capitals_is_never_shown() {
        // A secret that happens to look like a variable name, pasted into
        // `_ENV` by mistake, is not echoed back.
        let env = MapEnv::new().with(ENV_VAR, "pAsTeDsEcReT0123");
        let text = resolve(&env).unwrap_err().to_string();
        assert!(!text.contains("pAsTeDsEcReT0123"), "{text}");
        assert!(
            text.contains("a variable whose name is not shown"),
            "{text}"
        );
        assert_eq!(EnvTarget::of("WORK_PAT").to_string(), "WORK_PAT");
        assert_eq!(EnvTarget::of("_X1").to_string(), "_X1");
        assert_eq!(EnvTarget::of("PATH").to_string(), "PATH");
        assert_eq!(EnvTarget::of("Work_Pat"), EnvTarget(None));
        assert_eq!(EnvTarget::of("1X"), EnvTarget(None));
        assert_eq!(EnvTarget::of(""), EnvTarget(None));
        // An all-capitals token: long with no `_`, or simply too long.
        assert_eq!(EnvTarget::of("JBSWY3DPEHPK3PXPJBSWY3DP"), EnvTarget(None));
        assert_eq!(EnvTarget::of(&"A_".repeat(40)), EnvTarget(None));
        let env = MapEnv::new().with(ENV_VAR, "JBSWY3DPEHPK3PXPJBSWY3DP");
        let text = resolve(&env).unwrap_err().to_string();
        assert!(!text.contains("JBSWY3DPEHPK3PXP"), "{text}");
    }

    #[test]
    fn is_set_and_vars_set_count_an_env_without_reading_its_target() {
        // The target is unset, so reading it would fail; presence still counts.
        let env = MapEnv::new().with(ENV_VAR, "WORK_PAT");
        assert!(secret_var_is_set(&env, NAME));
        assert_eq!(secret_vars_set(&env, NAME), [ENV_VAR]);
        assert!(!secret_var_is_set(&MapEnv::new().with(ENV_VAR, ""), NAME));
    }

    #[test]
    fn join_names_handles_every_arity() {
        let names = |v: &[&str]| v.iter().map(ToString::to_string).collect::<Vec<_>>();
        assert_eq!(join_names(&[]), "");
        assert_eq!(join_names(&names(&["A"])), "A");
        assert_eq!(join_names(&names(&["A", "B"])), "A and B");
        assert_eq!(join_names(&names(&["A", "B", "C"])), "A, B and C");
    }

    #[test]
    fn registry_and_exemptions_are_disjoint_and_unique() {
        let mut seen = std::collections::BTreeSet::new();
        for name in SECRET_ENV_VARS
            .iter()
            .chain(EXEMPT_SECRET_ENV_VARS.iter().map(|(n, _)| n))
        {
            assert!(seen.insert(*name), "{name} is listed twice");
            assert!(!name.ends_with(FILE_SUFFIX), "{name}");
            assert!(!name.ends_with(COMMAND_SUFFIX), "{name}");
            assert!(!name.ends_with(ENV_SUFFIX), "{name}");
        }
    }

    // ── Grep guards (STYLE-0030) ──

    /// One production source file: its path relative to `src/` and its text
    /// with inline `#[cfg(test)] mod … { … }` blocks and comment lines removed.
    pub(crate) struct Source {
        pub(crate) rel: String,
        pub(crate) code: String,
    }

    /// Every production source file, for guards over the source text.
    pub(crate) fn production_sources() -> Vec<Source> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    walk(&path, out);
                } else if path.extension().is_some_and(|e| e == "rs") {
                    out.push(path);
                }
            }
        }
        let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        walk(&src, &mut files);
        files
            .into_iter()
            .filter_map(|path| {
                let rel = path
                    .strip_prefix(&src)
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/");
                let name = path.file_name().unwrap().to_string_lossy();
                let is_test_file = rel == "test_support.rs"
                    || name == "tests.rs"
                    || name.ends_with("_tests.rs")
                    || rel.contains("/tests/");
                if is_test_file {
                    return None;
                }
                let text = std::fs::read_to_string(&path).unwrap();
                let code = strip_test_modules(&rel, &text)
                    .lines()
                    .filter(|l| !l.trim_start().starts_with("//"))
                    .collect::<Vec<_>>()
                    .join("\n");
                Some(Source { rel, code })
            })
            .collect()
    }

    /// Removes each `#[cfg(test)]`-gated `mod name { … }` block, matching
    /// braces with [`matching_brace`] so braces inside strings, chars and
    /// comments don't count. Panics on a block that never closes, so a lexer
    /// gap fails loudly instead of silently hiding the rest of the file.
    fn strip_test_modules(rel: &str, text: &str) -> String {
        let mut out = String::new();
        let mut rest = text;
        while let Some(at) = rest.find("#[cfg(test)]") {
            out.push_str(&rest[..at]);
            let after = &rest[at..];
            let brace = after.find('{');
            let semi = after.find(';');
            // Skip any further attributes, then look for `mod …`.
            let mut item = after["#[cfg(test)]".len()..].trim_start();
            while item.starts_with("#[") {
                item = after_attribute(item).trim_start();
            }
            let is_mod_block = (item.starts_with("mod ") || item.starts_with("pub(crate) mod "))
                && brace.is_some_and(|b| semi.is_none_or(|s| b < s));
            if !is_mod_block {
                out.push_str("#[cfg(test)]");
                rest = &after["#[cfg(test)]".len()..];
                continue;
            }
            let start = brace.unwrap();
            let end = matching_brace(&after[start..])
                .unwrap_or_else(|| panic!("{rel}: unbalanced #[cfg(test)] module"));
            rest = &after[start + end + 1..];
        }
        out.push_str(rest);
        out
    }

    /// What follows the attribute `text` starts with, which may take several
    /// lines: the text after the `]` that closes its `[`.
    fn after_attribute(text: &str) -> &str {
        let mut depth = 0usize;
        for (at, c) in text.char_indices() {
            match c {
                '[' => depth += 1,
                ']' if depth == 1 => return &text[at + 1..],
                ']' => depth = depth.saturating_sub(1),
                _ => {}
            }
        }
        ""
    }

    /// Byte offset of the `}` closing the `{` that `text` starts with,
    /// skipping string, raw-string, char and byte literals and comments.
    /// Lifetimes (`'a`) are told apart from char literals by the closing `'`.
    fn matching_brace(text: &str) -> Option<usize> {
        let b = text.as_bytes();
        let mut depth = 0usize;
        let mut i = 0;
        while i < b.len() {
            match b[i] {
                b'/' if b.get(i + 1) == Some(&b'/') => {
                    i = text[i..].find('\n').map_or(b.len(), |n| i + n);
                    continue;
                }
                b'/' if b.get(i + 1) == Some(&b'*') => {
                    i = text[i + 2..].find("*/").map_or(b.len(), |n| i + 2 + n + 2);
                    continue;
                }
                b'r' if !is_ident_byte(b, i) && matches!(b.get(i + 1), Some(b'"' | b'#')) => {
                    let hashes = b[i + 1..].iter().take_while(|&&c| c == b'#').count();
                    if b.get(i + 1 + hashes) == Some(&b'"') {
                        let close = format!("\"{}", "#".repeat(hashes));
                        let body = i + 2 + hashes;
                        i = text[body..]
                            .find(&close)
                            .map_or(b.len(), |n| body + n + close.len());
                        continue;
                    }
                }
                b'"' => {
                    i += 1;
                    while i < b.len() && b[i] != b'"' {
                        i += if b[i] == b'\\' { 2 } else { 1 };
                    }
                }
                b'\'' => {
                    // A char literal: '\x…' or a single (possibly multi-byte)
                    // char followed by a closing quote. Otherwise a lifetime.
                    if b.get(i + 1) == Some(&b'\\') {
                        if let Some(n) = text[i + 2..].find('\'') {
                            i += 2 + n;
                        }
                    } else if let Some(c) = text[i + 1..].chars().next() {
                        if text[i + 1 + c.len_utf8()..].starts_with('\'') {
                            i += 1 + c.len_utf8();
                        }
                    } // patchcov: coverage ignore-line reason="exercised by strip_test_modules_ignores_braces_in_literals_and_comments's '{' char literal; verified locally that llvm-cov still reports 0 hits — a region-attribution artifact on this closing brace, not an untested path"
                }
                b'{' => depth += 1,
                b'}' => {
                    depth = depth.checked_sub(1)?;
                    if depth == 0 {
                        return Some(i);
                    }
                }
                _ => {}
            }
            i += 1;
        }
        None
    }

    /// Whether the byte before `i` continues an identifier (so an `r` there
    /// is not a raw-string prefix).
    fn is_ident_byte(b: &[u8], i: usize) -> bool {
        i > 0 && (b[i - 1].is_ascii_alphanumeric() || b[i - 1] == b'_')
    }

    /// Every `"UPPER_SNAKE"` string literal in `code`.
    fn env_like_literals(code: &str) -> Vec<String> {
        let re = regex::Regex::new(r#""([A-Z][A-Z0-9]*(?:_[A-Z0-9]+)+)""#).unwrap();
        re.captures_iter(code).map(|c| c[1].to_string()).collect()
    }

    fn is_secret_shaped(name: &str) -> bool {
        [
            "_API_KEY",
            "_APP_KEY",
            "_TOKEN",
            "_SECRET",
            "_PRIVATE_KEY",
            "_PASSWORD",
            "_PASSPHRASE",
            "_CREDENTIALS",
        ]
        .iter()
        .any(|s| name.ends_with(s))
    }

    fn is_known(name: &str) -> bool {
        SECRET_ENV_VARS.contains(&name) || EXEMPT_SECRET_ENV_VARS.iter().any(|(n, _)| *n == name)
    }

    /// (a) A new secret-shaped variable must be registered (and so read
    /// through the resolver) or exempted with a reason.
    #[test]
    fn every_secret_shaped_literal_is_registered_or_exempt() {
        let mut unknown = Vec::new();
        for source in production_sources() {
            for name in env_like_literals(&source.code) {
                if is_secret_shaped(&name) && !is_known(&name) {
                    unknown.push(format!("{}: {name}", source.rel)); // patchcov: coverage ignore-line reason="only runs if an unregistered secret-shaped literal exists; the assert below that unknown is empty is this test's whole point, so a passing run never takes this branch"
                }
            }
        }
        assert!(
            unknown.is_empty(),
            "secret-shaped variables must be added to SECRET_ENV_VARS (and read via \
             secret_var) or to EXEMPT_SECRET_ENV_VARS with a reason (STYLE-0030): \
             {unknown:#?}"
        );
    }

    /// (b) No registered secret is read through a plain env accessor outside
    /// this module — neither by literal nor through a `const` bound to one.
    #[test]
    fn registered_secrets_are_never_read_through_plain_accessors() {
        let sources = production_sources();
        let const_re =
            regex::Regex::new(r#"const ([A-Z][A-Z0-9_]*): &str = "([A-Z0-9_]+)";"#).unwrap();
        // Every spelling that denotes a registered secret: the literal, and
        // every const ident bound to it anywhere in the crate.
        let mut spellings: Vec<(String, &str)> = SECRET_ENV_VARS
            .iter()
            .map(|n| (format!("\"{n}\""), *n))
            .collect();
        for source in &sources {
            for c in const_re.captures_iter(&source.code) {
                if let Some(name) = SECRET_ENV_VARS.iter().find(|n| **n == &c[2]) {
                    spellings.push((c[1].to_string(), name));
                }
            }
        }
        let ident_re = |s: &str| regex::Regex::new(&format!(r"\b{}\b", regex::escape(s))).unwrap();
        let spelling_res: Vec<_> = spellings
            .iter()
            .map(|(s, n)| {
                let re = if s.starts_with('"') {
                    regex::Regex::new(&regex::escape(s)).unwrap()
                } else {
                    ident_re(s)
                };
                (re, *n)
            })
            .collect();
        let call_re = regex::Regex::new(
            r"(?:\.var|\bvar_any|\bget_env_var|\bnon_empty_var|\benv::var|\bvar_os|\btruthy_var)\s*\(",
        )
        .unwrap();

        let mut offenders = Vec::new();
        for source in &sources {
            if source.rel == "utils/secret_env.rs" {
                continue;
            }
            for m in call_re.find_iter(&source.code) {
                let args = balanced_args(&source.code[m.end()..]);
                for (re, name) in &spelling_res {
                    if re.is_match(args) {
                        // patchcov: coverage ignore reason="only runs if a registered secret is read through a plain accessor outside this module; offenders.is_empty() below is this test's whole point"
                        offenders.push(format!("{}: `{}…` reads {name}", source.rel, m.as_str()));
                        // patchcov: coverage end
                    }
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "registered secrets must be read through utils::secret_env (STYLE-0030): \
             {offenders:#?}"
        );
    }

    /// The text up to the `)` closing a call whose `(` was just consumed.
    fn balanced_args(after_paren: &str) -> &str {
        let mut depth = 1usize;
        for (i, c) in after_paren.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => {
                    depth -= 1;
                    if depth == 0 {
                        return &after_paren[..i];
                    }
                }
                _ => {}
            }
        }
        after_paren
    }

    /// (c) No registered `<NAME>_FILE`, `<NAME>_COMMAND` or `<NAME>_ENV` collides with a
    /// variable that already means something else: the companion names must
    /// not appear as literals anywhere in production code (they are only ever
    /// built by [`file_var_name`], [`command_var_name`] and [`env_var_name`]).
    #[test]
    fn no_registered_file_companion_collides_with_an_existing_variable() {
        let companions: Vec<String> = SECRET_ENV_VARS
            .iter()
            .flat_map(|n| [file_var_name(n), command_var_name(n), env_var_name(n)])
            .collect();
        let mut collisions = Vec::new();
        for source in production_sources() {
            for name in env_like_literals(&source.code) {
                if companions.contains(&name) {
                    collisions.push(format!("{}: {name}", source.rel)); // patchcov: coverage ignore-line reason="only runs if a _FILE companion collides with an existing variable; collisions.is_empty() below is this test's whole point"
                }
            }
        }
        assert!(
            collisions.is_empty(),
            "a registered secret's _FILE or _COMMAND companion is already a variable with \
             another meaning; rename it or exempt the secret (ADR-0089, ADR-0090): \
             {collisions:#?}"
        );
    }

    /// (d) Only the resolver and the settings writers know how a `_COMMAND` companion is spelled: everything else reaches a
    /// helper through [`secret_var`], so no call site can run one itself or
    /// skip the timeout, the cap, or the cache (ADR-0090).
    #[test]
    fn only_the_resolver_writers_and_scrub_name_command_companions() {
        const ALLOWED: [&str; 3] = [
            "utils/secret_env.rs",
            "utils/secret_env/command.rs",
            "utils/settings.rs",
        ];
        let mut strays = Vec::new();
        for source in production_sources() {
            let mentions =
                source.code.contains("command_var_name(") || source.code.contains("COMMAND_SUFFIX");
            if mentions && !ALLOWED.contains(&source.rel.as_str()) {
                strays.push(source.rel); // patchcov: coverage ignore-line reason="only runs if a stray file names the companion; strays.is_empty() below is this test's whole point"
            }
        }
        assert!(
            strays.is_empty(),
            "read secrets through secret_var, not by naming their _COMMAND companion \
             (ADR-0090): {strays:?}"
        );
    }

    /// Self-check for the guards' source stripping: test modules go, the
    /// production code around them stays.
    #[test]
    fn strip_test_modules_removes_only_test_blocks() {
        let text = "fn a() {}\n#[cfg(test)]\nfn helper() {}\n#[cfg(test)]\n\
                    #[allow(x)]\nmod tests {\n fn t() { if x { } }\n}\nfn b() {}\n";
        let stripped = strip_test_modules("t.rs", text);
        assert!(stripped.contains("fn a()"));
        assert!(stripped.contains("fn helper()"));
        assert!(stripped.contains("fn b()"));
        assert!(!stripped.contains("fn t()"));
    }

    /// Self-check: an attribute of several lines between the gate and the
    /// module, as `cargo fmt` writes a long `allow`, does not keep the
    /// module in.
    #[test]
    fn strip_test_modules_skips_an_attribute_of_several_lines() {
        let text =
            "#[cfg(test)]\n#[allow(\n    clippy::unwrap_used,\n    clippy::expect_used\n)]\n\
                    mod tests {\n fn t() {}\n}\nfn b() {}\n";
        let stripped = strip_test_modules("t.rs", text);
        assert!(!stripped.contains("fn t()"), "{stripped}");
        assert!(stripped.contains("fn b()"), "{stripped}");
        assert_eq!(after_attribute("#[doc = a[0]] rest"), " rest");
        assert_eq!(after_attribute("#[never closed"), "");
    }

    /// Self-check: braces inside strings, chars and comments inside a test
    /// module don't end it early or keep it open, so code after it is seen.
    #[test]
    fn strip_test_modules_ignores_braces_in_literals_and_comments() {
        let text = "#[cfg(test)]\nmod tests {\n let a = '{'; let b = \"}}\\\"{\";\n \
                    let c = r#\"{\"#; // }\n /* { */ fn f<'a>(x: &'a str) {}\n}\nfn after() {}\n";
        let stripped = strip_test_modules("t.rs", text);
        assert!(stripped.contains("fn after()"), "{stripped}");
        assert!(!stripped.contains("fn f<"), "{stripped}");
    }

    /// Self-check: an unclosed `{` (a malformed test module) has no matching
    /// brace, rather than looping forever or panicking itself — the panic on
    /// `None` belongs to `strip_test_modules`'s caller, not this scanner.
    #[test]
    fn matching_brace_returns_none_when_unclosed() {
        assert_eq!(matching_brace("{ fn f() { }"), None);
    }

    /// Self-check: nested parens are depth-counted rather than stopping at
    /// the first `)`, and text with no closing paren at all is returned
    /// unchanged (the caller's regex match is always balanced Rust source in
    /// practice, but the helper must still degrade rather than panic).
    #[test]
    fn balanced_args_counts_nested_parens_and_degrades_when_unclosed() {
        assert_eq!(balanced_args("f(x), y) rest"), "f(x), y");
        assert_eq!(balanced_args("no closing paren"), "no closing paren");
    }

    // ── resolve_secret_pair (#2008) ──────────────────────────────────────

    #[test]
    fn resolve_secret_pair_uses_the_given_labels_in_a_conflict() {
        let err = resolve_secret_pair(
            "section.accounts.work.client_secret",
            Some("v"),
            "section.accounts.work.client_secret_file",
            Some("/x"),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "both section.accounts.work.client_secret and \
             section.accounts.work.client_secret_file are set; set only one of them"
        );
    }

    #[test]
    fn resolve_secret_pair_treats_empty_members_as_unset() {
        assert!(resolve_secret_pair("a", Some(""), "a_file", Some(""))
            .unwrap()
            .is_none());
        let resolved = resolve_secret_pair("a", Some("v"), "a_file", Some("")).unwrap();
        assert_eq!(resolved.unwrap().expose_secret(), "v");
    }

    /// Self-check: the guards see the real read sites (so an empty scan
    /// can't pass vacuously).
    #[test]
    fn guards_scan_the_real_read_sites() {
        let sources = production_sources();
        let all: Vec<String> = sources
            .iter()
            .flat_map(|s| env_like_literals(&s.code))
            .collect();
        for name in ["ATLASSIAN_API_TOKEN", "ATLASSIAN_PAT"] {
            assert!(all.iter().any(|n| n == name), "{name} not found");
        }
    }
}
