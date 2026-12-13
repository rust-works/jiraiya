//! Environment-variable dependency-injection seam.
//!
//! Production code reads the process environment only through an
//! [`EnvSource`]. The real implementation, [`SystemEnv`], delegates to
//! [`std::env::var`]; tests inject a pure in-memory fake
//! (`crate::test_support::env::MapEnv`) instead of mutating the
//! process-global environment.
//!
//! This removes the shared mutable global that the cross-module test race
//! (issue #821) and the per-module env mutexes (#950, #1030) were fighting
//! over: a test that constructs its own [`EnvSource`] never touches process
//! env, so it needs no lock and runs fully in parallel. See
//! [STYLE-0028](../../docs/STYLE_GUIDE.md).
//!
//! `EnvSource` abstracts the **raw** environment only. The
//! settings.json fallback layer composes on top of it — see
//! [`crate::utils::settings`].

/// The names of one secret's four spellings: `NAME`, `NAME_FILE`,
/// `NAME_COMMAND` and `NAME_ENV` ([`crate::utils::secret_env`] builds them).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SecretKeys<'a> {
    /// The variable holding the secret itself.
    pub value: &'a str,
    /// The variable naming a file that holds it.
    pub file: &'a str,
    /// The variable naming a command that prints it.
    pub command: &'a str,
    /// The variable naming another environment variable that holds it.
    pub env: &'a str,
}

impl SecretKeys<'_> {
    /// Looks each of the four names up with `get`.
    pub fn read(&self, mut get: impl FnMut(&str) -> Option<String>) -> SecretSources {
        SecretSources {
            value: get(self.value),
            file: get(self.file),
            command: get(self.command),
            env: get(self.env),
        }
    }
}

/// The values of one secret's four spellings ([`SecretKeys`]), read from a
/// single layer by [`EnvSource::var_sources`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SecretSources {
    /// `NAME`: the secret itself.
    pub value: Option<String>,
    /// `NAME_FILE`: a path to a file holding it.
    pub file: Option<String>,
    /// `NAME_COMMAND`: a command that prints it.
    pub command: Option<String>,
    /// `NAME_ENV`: the name of another environment variable holding it.
    pub env: Option<String>,
}

impl SecretSources {
    /// Whether any member is present, even as an empty value (which still
    /// claims its layer, so an exported `NAME=` neutralises the ones below).
    #[must_use]
    pub fn any_present(&self) -> bool {
        self.value.is_some() || self.file.is_some() || self.command.is_some() || self.env.is_some()
    }
}

/// A read-only view of environment variables.
///
/// Implemented by [`SystemEnv`] (the real process environment) in production
/// and by an in-memory map in tests, so env-parsing boundaries can be tested
/// without mutating the process-global environment.
pub trait EnvSource {
    /// Returns the value of `key`, or `None` if it is unset (or, for the
    /// process environment, not valid Unicode).
    fn var(&self, key: &str) -> Option<String>;

    /// Returns the first set value among `keys`, in order.
    fn var_any(&self, keys: &[&str]) -> Option<String> {
        keys.iter().find_map(|k| self.var(k))
    }

    /// Returns the four spellings of one secret **from the same layer**, for
    /// the secret resolver ([`crate::utils::secret_env`]).
    ///
    /// A single-layer source returns all four lookups. A layered source
    /// (settings.json's [`SettingsEnv`](crate::utils::settings::SettingsEnv))
    /// overrides this to return them from the highest-precedence layer that
    /// sets any member, so a conflict is only ever detected within one layer.
    fn var_sources(&self, keys: &SecretKeys<'_>) -> SecretSources {
        keys.read(|key| self.var(key))
    }

    /// Returns `key` as set **in the same layer** as `anchor`, for two values
    /// that are only meaningful together (an OAuth login's cloud ID and the
    /// site it is for).
    ///
    /// A single-layer source is one lookup. A layered source reads `key` from
    /// the layer that supplies `anchor`, and no other.
    fn var_beside(&self, _anchor: &str, key: &str) -> Option<String> {
        self.var(key)
    }

    /// Returns `key` from the **process environment** alone, skipping any
    /// settings.json layer: where a `NAME_ENV` companion's named variable is
    /// read (rust-works/jiraiya#421).
    ///
    /// A single-layer source is the process environment (or a test's stand-in
    /// for it), so the default is [`var`](Self::var). The settings-backed
    /// sources override it.
    fn process_var(&self, key: &str) -> Option<String> {
        self.var(key)
    }
}

/// The real process environment, backed by [`std::env::var`].
///
/// This is the production [`EnvSource`]; pass `&SystemEnv` from the thin
/// env-resolving wrapper that fronts each boundary seam.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemEnv;

impl EnvSource for SystemEnv {
    fn var(&self, key: &str) -> Option<String> {
        #[cfg(test)]
        crate::test_support::check_env_read(key);
        std::env::var(key).ok()
    }
}

/// `&T` is an `EnvSource` whenever `T` is, so callers can pass `&SystemEnv`
/// or `&map_env` to functions taking `&impl EnvSource` without ceremony.
impl<T: EnvSource + ?Sized> EnvSource for &T {
    fn var(&self, key: &str) -> Option<String> {
        (**self).var(key)
    }

    fn var_sources(&self, keys: &SecretKeys<'_>) -> SecretSources {
        (**self).var_sources(keys)
    }

    fn var_beside(&self, anchor: &str, key: &str) -> Option<String> {
        (**self).var_beside(anchor, key)
    }

    fn process_var(&self, key: &str) -> Option<String> {
        (**self).process_var(key)
    }
}

/// Returns `var`'s value when it is set and non-empty.
///
/// The docs promise resolution "stopping at the first non-empty value", and
/// treating `VAR=` as unset lets users neutralise an exported variable for a
/// single invocation.
pub(crate) fn non_empty_var(env: &impl EnvSource, key: &str) -> Option<String> {
    env.var(key).filter(|v| !v.is_empty())
}

/// Parses `key`'s value as a truthy boolean: `1`, `true`, or `yes` (trimmed,
/// case-insensitive) is `true`; `0`, `false`, or `no` is `false`; unset or
/// empty is `false` with no warning (the ordinary "not set" case). Anything
/// else — a typo like `treu` — is also treated as `false`, but logs a
/// warning first: a silently-discarded, unrecognized value is exactly the
/// broken-configuration case docs/STYLE_GUIDE.md's silent-discard rule
/// warns against (issue #1677 review finding).
pub(crate) fn truthy_var(env: &impl EnvSource, key: &str) -> bool {
    let Some(raw) = non_empty_var(env, key) else {
        return false;
    };
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" => true,
        "0" | "false" | "no" => false,
        _ => {
            tracing::warn!(
                "{key}={raw:?} is not a recognized boolean (expected 1/true/yes or \
                 0/false/no); treating it as unset"
            );
            false
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use crate::test_support::env::MapEnv;
    use crate::test_support::{is_developer_var, HOME_ENV_MUTEX};

    /// The guard of rust-works/jiraiya#879. It fails a test that reads a
    /// credential without the env lock whether or not one is exported, so CI,
    /// which exports none, catches it too.
    #[test]
    #[should_panic(expected = "without holding the env lock")]
    fn a_test_cannot_read_a_credential_without_the_env_lock() {
        let _ = SystemEnv.var("ATLASSIAN_API_TOKEN");
    }

    #[test]
    fn a_test_reads_the_process_environment_under_the_env_lock() {
        let _lock = HOME_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(SystemEnv.var("ATLASSIAN_NEVER_SET"), None);

        // As may a Tokio worker the test started.
        let read = std::thread::Builder::new()
            .name("tokio-rt-worker".to_string())
            .spawn(|| SystemEnv.var("ATLASSIAN_NEVER_SET"))
            .unwrap()
            .join();
        assert_eq!(read.unwrap(), None);
    }

    /// In a spawned task a panic would leave the test waiting on it, so the
    /// process stops instead. The test runs itself in a child process to see
    /// that.
    #[tokio::test]
    async fn an_unlocked_read_in_a_spawned_task_ends_the_test_process() {
        const CHILD: &str = "JIRAIYA_TEST_UNLOCKED_READ_IN_TASK";
        if std::env::var_os(CHILD).is_some() {
            let _ = tokio::spawn(async { SystemEnv.var("ATLASSIAN_API_TOKEN") }).await;
            return;
        }

        // A test's thread is named for it.
        let name = std::thread::current().name().unwrap().to_string();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &name])
            .env(CHILD, "1")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{stderr}");
        assert!(stderr.contains("without holding the env lock"), "{stderr}");
    }

    /// `build.rs` gives the test process `JIRAIYA_GIT_SHA`, which stands here
    /// for a variable the developer exports.
    #[test]
    fn a_test_process_keeps_none_of_the_developers_variables() {
        let _lock = HOME_ENV_MUTEX
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(std::env::var_os("JIRAIYA_GIT_SHA"), None);
    }

    #[test]
    fn the_variables_removed_from_a_test_process_are_the_developers() {
        for name in ["ATLASSIAN_PAT", "Atlassian_Email", "JIRAIYA_PROFILE"] {
            assert!(is_developer_var(name), "{name}");
        }
        for name in ["HOME", "PATH", "JIRAIYA_TEST_TIMEOUT_SCALE"] {
            assert!(!is_developer_var(name), "{name}");
        }
    }

    #[test]
    fn map_env_returns_inserted_values_and_none_otherwise() {
        let env = MapEnv::new().with("FEATURE_FLAG", "true");
        assert_eq!(env.var("FEATURE_FLAG").as_deref(), Some("true"));
        assert_eq!(env.var("MISSING"), None);
    }

    #[test]
    fn var_any_returns_first_set_key() {
        let env = MapEnv::new().with("PRIMARY_KEY", "k");
        assert_eq!(
            env.var_any(&["LEGACY_KEY", "PRIMARY_KEY"]).as_deref(),
            Some("k")
        );
        assert_eq!(env.var_any(&["A", "B"]), None);
    }

    #[test]
    fn reference_forwards_to_inner_source() {
        let env = MapEnv::new().with("K", "v");
        fn read(src: &impl EnvSource) -> Option<String> {
            src.var("K")
        }
        // &MapEnv must itself satisfy `impl EnvSource`.
        assert_eq!(read(&&env).as_deref(), Some("v"));
    }

    #[test]
    fn reference_forwards_var_sources_and_process_var_to_inner_source() {
        let env = MapEnv::new()
            .with("K", "v")
            .with("K_FILE", "f")
            .with("K_COMMAND", "c")
            .with("K_ENV", "e");
        let keys = SecretKeys {
            value: "K",
            file: "K_FILE",
            command: "K_COMMAND",
            env: "K_ENV",
        };
        fn read(src: &impl EnvSource, keys: &SecretKeys<'_>) -> (SecretSources, Option<String>) {
            (src.var_sources(keys), src.process_var("K"))
        }
        // &MapEnv's var_sources and process_var must also forward, not just var.
        let (sources, process) = read(&&env, &keys);
        assert_eq!(
            sources,
            SecretSources {
                value: Some("v".to_string()),
                file: Some("f".to_string()),
                command: Some("c".to_string()),
                env: Some("e".to_string()),
            }
        );
        assert!(sources.any_present());
        assert!(!SecretSources::default().any_present());
        assert_eq!(process.as_deref(), Some("v"));
    }

    #[test]
    fn truthy_var_parses_truthy_and_falsy_values_case_insensitively() {
        for v in ["1", "true", "TRUE", "yes", "YES"] {
            assert!(truthy_var(&MapEnv::new().with("FLAG", v), "FLAG"), "{v:?}");
        }
        for v in ["0", "false", "FALSE", "no", "NO"] {
            assert!(!truthy_var(&MapEnv::new().with("FLAG", v), "FLAG"), "{v:?}");
        }
    }

    #[test]
    fn truthy_var_treats_unset_as_false() {
        assert!(!truthy_var(&MapEnv::new(), "FLAG"));
    }

    #[test]
    fn truthy_var_treats_unrecognized_value_as_false() {
        assert!(!truthy_var(&MapEnv::new().with("FLAG", "treu"), "FLAG"));
    }
}
