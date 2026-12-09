//! Append-only, local invocation + HTTP request log (`log.jsonl`).
//!
//! Every `jiraiya` invocation appends one `kind: "invocation"` line; every
//! outbound HTTP request made by one of the integration clients appends one
//! `kind: "http"` line correlated to it by a shared `invocation_id`. The log
//! is **local-machine state** written under the platform state/data directory
//! (`0700` dir / `0600` file, the same posture as [`crate::utils::fs`]).
//!
//! Design invariants:
//!
//! - **Best effort.** [`record`] swallows every error (logging only at
//!   `tracing::debug`); a logging failure can never change the program's exit
//!   code. Honors `JIRAIYA_LOG_DISABLE=1` for an absolute opt-out of this
//!   log only.
//! - **No secrets.** Auth headers/tokens are never written; only a non-secret
//!   `auth_principal` identity is kept. Headers are redacted centrally
//!   ([`redact_headers`]), secret-bearing URL query/fragment parameter values
//!   (`&`- or `;`-separated, also inside a nested URL, raw or percent-encoded)
//!   and userinfo passwords are redacted (`redact_url`) before writing, in a
//!   URL field and in any URL an error's text, a header value or a JSON string
//!   value names (`redact_urls_in_text`), and request/response bodies
//!   are opt-in via `JIRAIYA_LOG_BODIES=1`, with secret-looking JSON values
//!   redacted, every other body text given the URL redaction, and each body
//!   cut to [`MAX_LOGGED_BODY_BYTES`].
//! - **Never from unit tests.** Under `cfg(test)` [`record`] keeps records in
//!   memory instead of writing the file, so the test suite cannot reach the
//!   developer's real log (rust-works/jiraiya#225).
//! - **Forward compatible.** A single [`LogRecord`] is used for both writing
//!   and reading: every field is `#[serde(default)]`, and every optional field
//!   is `skip_serializing_if`, so a newer reader never chokes on an older line
//!   and an older reader never chokes on a newer one.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::utils::env::{non_empty_var, truthy_var, EnvSource, SystemEnv};

/// Default log file name under the runtime directory.
const LOG_FILE_NAME: &str = "log.jsonl";

/// Number of rotated log files kept by default when
/// [`JIRAIYA_LOG_MAX_SIZE`](rotation_config) enables rotation but
/// `JIRAIYA_LOG_KEEP_FILES` is unset. (Rotation on write is unix-only.)
#[cfg(unix)]
const DEFAULT_KEEP_FILES: u32 = 3;

/// Which kind of record a line holds. Unknown future kinds deserialize to
/// [`RecordKind::Unknown`] rather than failing the read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum RecordKind {
    /// One per process invocation (or per MCP tool call).
    #[default]
    Invocation,
    /// One per outbound HTTP request.
    Http,
    /// A kind written by a newer version that this reader does not know.
    #[serde(other)]
    Unknown,
}

impl RecordKind {
    /// Stable lowercase name, used for display and JSON map keys (matches the
    /// `serde(rename_all = "lowercase")` wire form).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Invocation => "invocation",
            Self::Http => "http",
            Self::Unknown => "unknown",
        }
    }
}

/// What drove an invocation. Unknown future sources deserialize to
/// [`Source::Unknown`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Source {
    /// A direct `jiraiya` CLI invocation.
    #[default]
    Cli,
    /// An `jiraiya-mcp` tool call.
    Mcp,
    /// A source written by a newer version that this reader does not know.
    #[serde(other)]
    Unknown,
}

/// One line of the log. Used for both writing and reading; every field is
/// `#[serde(default)]` (tolerant reads) and every optional field is
/// `skip_serializing_if` (compact, forward-compatible writes).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LogRecord {
    // --- Core fields (present on every record) ---
    /// Per-record, time-sortable id (see [`new_id`]).
    #[serde(default)]
    pub id: String,
    /// Shared by an invocation record and every HTTP record it spawned.
    #[serde(default)]
    pub invocation_id: String,
    /// Discriminates the record type.
    #[serde(default)]
    pub kind: RecordKind,
    /// RFC3339 timestamp with milliseconds.
    #[serde(default)]
    pub timestamp: String,
    /// Host the record was written on.
    #[serde(default)]
    pub hostname: String,
    /// Writing process id.
    #[serde(default)]
    pub pid: u32,
    /// `jiraiya` version that wrote the record.
    #[serde(default)]
    pub jiraiya_version: String,
    /// Working directory at write time.
    #[serde(default)]
    pub cwd: String,
    /// OS user that owns the process.
    #[serde(default)]
    pub system_user: String,

    // --- `kind: "invocation"` fields ---
    /// Resolved clap subcommand path, e.g. `["jira","read"]`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command: Vec<String>,
    /// Full argv.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub command_line: Vec<String>,
    /// Process exit code (0 success, 1 error — matches `die`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    /// Wall time of the whole invocation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Whitelisted, non-secret `JIRAIYA_*` env snapshot.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    /// What drove the run (`cli`/`mcp`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<Source>,
    /// When `source = mcp`, the tool name that drove the run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mcp_tool: Option<String>,
    /// When `source = mcp`, the scrubbed arguments passed to the tool call.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub mcp_arguments: BTreeMap<String, serde_json::Value>,

    // --- `kind: "http"` fields ---
    /// Coarse service tag (`jira`/`confluence`/…) for fast filtering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub service: Option<String>,
    /// HTTP method.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub method: Option<String>,
    /// Request URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// Response status; absent on a network/transport error.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status_code: Option<u16>,
    /// Elapsed time of the request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<u64>,
    /// Non-secret identity actually used (token id / OAuth principal) — never
    /// the secret itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth_principal: Option<String>,
    /// Redacted request headers (only when `JIRAIYA_LOG_HEADERS=1`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub request_headers: BTreeMap<String, String>,
    /// Redacted response headers (only when `JIRAIYA_LOG_HEADERS=1`).
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub response_headers: BTreeMap<String, String>,
    /// Request body (only when `JIRAIYA_LOG_BODIES=1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub request_body: Option<String>,
    /// Response body (only when `JIRAIYA_LOG_BODIES=1`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub response_body: Option<String>,
    /// Free-form correlation tags.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub context: BTreeMap<String, String>,

    // --- shared optional ---
    /// Top-level error chain (invocation) or per-request error (http).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl LogRecord {
    /// Builds a record carrying only the always-present core fields.
    fn new(kind: RecordKind, invocation_id: String) -> Self {
        Self {
            id: new_id(),
            invocation_id,
            kind,
            timestamp: now_rfc3339_millis(),
            hostname: hostname(),
            pid: std::process::id(),
            jiraiya_version: crate::VERSION.to_string(),
            cwd: cwd(),
            system_user: system_user(),
            ..Self::default()
        }
    }
}

/// The per-invocation context every record is stamped with.
///
/// Held once per process in `GLOBAL` (CLI) and overridden per task in
/// [`CTX`] (the multiplexed MCP server), so HTTP records can find their parent
/// invocation without threading state through every call site.
#[derive(Debug, Clone)]
pub struct RequestLogContext {
    /// Shared id linking an invocation to the HTTP it spawned.
    pub invocation_id: String,
    /// What drove the run.
    pub source: Source,
    /// MCP tool name when `source = mcp`.
    pub mcp_tool: Option<String>,
}

impl Default for RequestLogContext {
    fn default() -> Self {
        Self::cli()
    }
}

impl RequestLogContext {
    /// A CLI context with a freshly minted invocation id.
    pub fn cli() -> Self {
        Self {
            invocation_id: new_id(),
            source: Source::Cli,
            mcp_tool: None,
        }
    }

    /// An MCP context for a single tool call.
    pub fn mcp(tool: impl Into<String>) -> Self {
        Self {
            invocation_id: new_id(),
            source: Source::Mcp,
            mcp_tool: Some(tool.into()),
        }
    }
}

static GLOBAL: OnceLock<RequestLogContext> = OnceLock::new();

tokio::task_local! {
    /// Per-task context override, set around each MCP tool dispatch.
    pub static CTX: RequestLogContext;
}

/// Installs the process-global context. The first call wins (the CLI
/// shell sets it once, very early); later calls are ignored.
pub fn set_global(ctx: RequestLogContext) {
    let _ = GLOBAL.set(ctx);
}

/// Resolves the active context: task-local override first, then the
/// process-global default, then a synthesized fallback.
pub fn current_context() -> RequestLogContext {
    if let Ok(ctx) = CTX.try_with(RequestLogContext::clone) {
        return ctx;
    }
    if let Some(ctx) = GLOBAL.get() {
        return ctx.clone();
    }
    RequestLogContext::default()
}

/// Runs `future` in the context active where this is called, for work handed
/// to another task.
///
/// [`CTX`] is task-local, so a task started with `tokio::spawn` does not
/// inherit it, and the HTTP it sends would not be linked to the MCP tool call
/// that caused it (rust-works/jiraiya#406). Wrap a future in this before
/// handing it to `tokio::spawn`. This is a plain function, not `async`, so
/// the context is resolved on the spawning task, not when the new task first
/// polls the future.
pub fn with_current_context<F: std::future::Future>(
    future: F,
) -> tokio::task::futures::TaskLocalFuture<RequestLogContext, F> {
    CTX.scope(current_context(), future)
}

/// Whether logging is disabled entirely (`JIRAIYA_LOG_DISABLE=1`).
pub fn disabled() -> bool {
    disabled_with(&SystemEnv)
}

/// [`disabled`], reading through an injected [`EnvSource`] (STYLE-0028).
fn disabled_with(env: &impl EnvSource) -> bool {
    truthy_var(env, "JIRAIYA_LOG_DISABLE")
}

/// Whether request/response bodies may be recorded (`JIRAIYA_LOG_BODIES=1`).
pub fn bodies_enabled() -> bool {
    bodies_enabled_with(&SystemEnv)
}

/// [`bodies_enabled`], reading through an injected [`EnvSource`] (STYLE-0028).
fn bodies_enabled_with(env: &impl EnvSource) -> bool {
    truthy_var(env, "JIRAIYA_LOG_BODIES")
}

/// Whether (redacted) headers may be recorded (`JIRAIYA_LOG_HEADERS=1`), read
/// through an injected [`EnvSource`] (STYLE-0028).
fn headers_enabled_with(env: &impl EnvSource) -> bool {
    truthy_var(env, "JIRAIYA_LOG_HEADERS")
}

/// The default location of an jiraiya runtime file: `state_dir` (falling
/// back to `data_dir`) joined with `jiraiya/<component>`. `pub(crate)`
/// rather than private so other runtime files can resolve their location the
/// same way and share this rather than re-deriving it.
pub(crate) fn jiraiya_state_subpath(component: &str) -> Option<PathBuf> {
    let base = dirs::state_dir().or_else(dirs::data_dir)?;
    Some(base.join("jiraiya").join(component))
}

/// Resolves the log file path: `JIRAIYA_LOG_FILE` override, else
/// `state_dir` (falling back to `data_dir`) joined with `jiraiya/log.jsonl`.
pub fn log_file_path() -> Option<PathBuf> {
    log_file_path_with(&SystemEnv)
}

/// [`log_file_path`], reading through an injected [`EnvSource`]
/// (STYLE-0028). `pub(crate)` rather than private: `cli::log`'s
/// `LogCommand::resolve_path_with` needs it for its own env-injected test.
pub(crate) fn log_file_path_with(env: &impl EnvSource) -> Option<PathBuf> {
    non_empty_var(env, "JIRAIYA_LOG_FILE")
        .map(PathBuf::from)
        .or_else(|| jiraiya_state_subpath(LOG_FILE_NAME))
}

/// Appends one record. Best effort: every error is swallowed (logged at
/// `tracing::debug`) so logging can never affect the caller's exit code.
///
/// Unit tests never write a log file (rust-works/jiraiya#225): under `cfg(test)` the record
/// goes to the in-memory `test_sink` instead, so a test run against mock
/// servers cannot reach the developer's real log.
pub fn record(entry: &LogRecord) {
    record_with(&SystemEnv, entry);
}

/// [`record`], reading `JIRAIYA_LOG_DISABLE` and the log file's location
/// through an injected [`EnvSource`] (STYLE-0028).
fn record_with(env: &impl EnvSource, entry: &LogRecord) {
    if disabled_with(env) {
        return;
    }
    #[cfg(test)]
    test_sink::push(entry);
    #[cfg(not(test))]
    if let Err(e) = try_record(env, entry) {
        tracing::debug!("request_log: failed to append record: {e}");
    }
}

/// The fallible append used by [`record`], to the file `env` resolves; all
/// errors flow back to be swallowed.
fn try_record(env: &impl EnvSource, entry: &LogRecord) -> anyhow::Result<()> {
    use anyhow::Context;

    let path = log_file_path_with(env).context("could not resolve the log file path")?;
    append_record_to(&path, entry, append_line)
}

/// Where [`record`] puts records in unit tests, which must never write the
/// on-disk log (rust-works/jiraiya#225). Tests read back their own records by invocation id.
#[cfg(test)]
pub(crate) mod test_sink {
    use std::sync::{Mutex, PoisonError};

    use super::LogRecord;

    /// Every record written by this test process.
    static RECORDS: Mutex<Vec<LogRecord>> = Mutex::new(Vec::new());

    /// Keeps `entry`.
    pub(crate) fn push(entry: &LogRecord) {
        RECORDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(entry.clone());
    }

    /// The records written so far under `invocation_id`, in order.
    pub(crate) fn records_for(invocation_id: &str) -> Vec<LogRecord> {
        RECORDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|entry| entry.invocation_id == invocation_id)
            .cloned()
            .collect()
    }

    /// The records written so far that `keep` accepts, in order, whatever
    /// invocation each was linked to.
    #[cfg(feature = "mcp")]
    pub(crate) fn records_matching(keep: impl Fn(&LogRecord) -> bool) -> Vec<LogRecord> {
        RECORDS
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .filter(|entry| keep(entry))
            .cloned()
            .collect()
    }
}

/// Serializes `entry` and appends it to `path` via `append`, creating a
/// missing `0700` parent directory first. [`try_record`] passes
/// [`append_line`], which opts into rotation when configured.
fn append_record_to(
    path: &Path,
    entry: &LogRecord,
    append: fn(&Path, &str) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    use anyhow::Context;

    // Only create and tighten the parent when it's missing — re-`chmod`ing an
    // existing dir (e.g. a user-chosen JIRAIYA_LOG_FILE location, or a shared
    // temp dir) is both wrong and may fail; the file itself is always 0600.
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            crate::utils::fs::ensure_dir_0700(parent)?;
        }
    }
    let mut line = serde_json::to_string(entry).context("failed to serialize record")?;
    line.push('\n');
    append(path, &line)?;
    Ok(())
}

/// Appends a single line with `O_APPEND | O_CREATE`, creating the file `0600`.
/// A pre-existing looser-perm file (an older version's, or a user-set
/// `JIRAIYA_LOG_FILE` target) is re-tightened to `0600` on every open, via
/// the handle so there is no path race (#1139).
/// When bodies are enabled (lines may exceed the atomic-write size) an advisory
/// exclusive lock guards the write; the common no-body path relies on
/// `O_APPEND` single-write atomicity and takes no lock.
///
/// `log.jsonl`'s own writer — opts into size-capped rotation
/// ([`rotation_config`]) when configured.
#[cfg(unix)]
fn append_line(path: &std::path::Path, line: &str) -> anyhow::Result<()> {
    // Opt-in size-capped rotation takes over the write: it must stat, maybe
    // rotate, then open a fresh file, all under a stable-path lock (#1121).
    if let Some(cfg) = rotation_config() {
        return append_with_rotation(path, line, &cfg);
    }
    append_line_no_rotation(path, line)
}

/// The same append as [`append_line`], minus the `JIRAIYA_LOG_MAX_SIZE`
/// rotation check — used by [`append_line`] itself once rotation is confirmed
/// inactive, and by the rotation path once it holds the lock.
#[cfg(unix)]
fn append_line_no_rotation(path: &std::path::Path, line: &str) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    crate::utils::fs::ensure_handle_0600(&file)?;

    if bodies_enabled() {
        match nix::fcntl::Flock::lock(file, nix::fcntl::FlockArg::LockExclusive) {
            Ok(mut guard) => guard.write_all(line.as_bytes())?,
            Err((mut file, _)) => file.write_all(line.as_bytes())?, // patchcov: coverage ignore-line reason="a blocking flock only fails on EINTR/ENOLCK, which a test cannot provoke; the fallback writes unlocked, as the best-effort contract requires"
        }
    } else {
        let mut file = file;
        file.write_all(line.as_bytes())?;
    }
    Ok(())
}

/// Non-unix fallback: `O_APPEND | O_CREATE` single write, no advisory lock and
/// no mode tightening (those are unix concepts). Size-capped rotation is a
/// unix-only feature and is not applied here.
#[cfg(not(unix))]
fn append_line(path: &std::path::Path, line: &str) -> anyhow::Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(path)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

// --- Size management: rotation on write + `jiraiya log prune` ---
//
// The log is default-on for every invocation and every outbound request, so on
// an active machine it would otherwise grow without bound (#1121). Two bounds
// are offered, both opt-in:
//
//   * Automatic size-capped rotation on write, gated on `JIRAIYA_LOG_MAX_SIZE`
//     (+ `JIRAIYA_LOG_KEEP_FILES`) — numbered `log.jsonl.1`, `.2`, … files.
//   * The explicit `jiraiya log prune` command (age- and/or size-based), which
//     rewrites the file in place via a same-dir temp file + atomic rename.

/// Returns `path` with `suffix` appended to its final component (kept in the
/// same directory), e.g. `…/log.jsonl` + `.1` → `…/log.jsonl.1`.
fn sibling(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

/// Parses a human byte size: a number (with optional decimal) and an optional
/// unit suffix — `b` (bytes, the default), `k`/`kb`/`kib`, `m`/`mb`/`mib`,
/// `g`/`gb`/`gib` (case-insensitive, all binary/1024-based).
pub(crate) fn parse_size(s: &str) -> anyhow::Result<u64> {
    use anyhow::Context as _;

    let lower = s.trim().to_ascii_lowercase();
    if lower.is_empty() {
        anyhow::bail!("empty size (expected e.g. 10mb, 512kb, 1048576)");
    }
    let split = lower
        .find(|c: char| !c.is_ascii_digit() && c != '.')
        .unwrap_or(lower.len());
    let (num, unit) = lower.split_at(split);
    let value: f64 = num
        .parse()
        .with_context(|| format!("invalid size number: {s}"))?;
    if !value.is_finite() || value < 0.0 {
        anyhow::bail!("invalid size: {s}");
    }
    let mult: u64 = match unit.trim() {
        "" | "b" => 1,
        "k" | "kb" | "kib" => 1024,
        "m" | "mb" | "mib" => 1024 * 1024,
        "g" | "gb" | "gib" => 1024 * 1024 * 1024,
        other => anyhow::bail!("invalid size unit: {other} (use b, kb, mb, or gb)"),
    };
    Ok((value * mult as f64) as u64)
}

/// Resolved rotation policy from the environment. `None` means rotation is off
/// (the default): `JIRAIYA_LOG_MAX_SIZE` unset, empty, invalid, or `0`.
/// Rotation on write is a unix-only feature.
#[cfg(unix)]
struct RotationConfig {
    /// Rotate before an append that would push the file past this many bytes.
    max_size: u64,
    /// Number of rotated `log.jsonl.N` files to retain.
    keep_files: u32,
}

/// Reads the rotation policy from `JIRAIYA_LOG_MAX_SIZE` /
/// `JIRAIYA_LOG_KEEP_FILES`. A set-but-invalid `JIRAIYA_LOG_MAX_SIZE` logs at
/// debug and disables rotation rather than failing the write.
#[cfg(unix)]
fn rotation_config() -> Option<RotationConfig> {
    let raw = std::env::var("JIRAIYA_LOG_MAX_SIZE").ok()?;
    if raw.trim().is_empty() {
        return None;
    }
    let max_size = match parse_size(&raw) {
        Ok(0) => return None,
        Ok(n) => n,
        Err(e) => {
            tracing::debug!("request_log: ignoring invalid JIRAIYA_LOG_MAX_SIZE: {e}");
            return None;
        }
    };
    let keep_files = std::env::var("JIRAIYA_LOG_KEEP_FILES")
        .ok()
        .and_then(|v| v.trim().parse::<u32>().ok())
        .unwrap_or(DEFAULT_KEEP_FILES);
    Some(RotationConfig {
        max_size,
        keep_files,
    })
}

/// Rotates `log.jsonl` → `log.jsonl.1`, shifting existing numbered files up and
/// dropping any beyond `keep_files` (`keep_files == 0` simply discards the
/// current file). Rotated files inherit the `0600` mode of their source.
///
/// Only renames: a file keeps its `(device, inode)` as it moves up.
#[cfg(unix)]
pub(crate) fn rotate(path: &Path, keep_files: u32) -> anyhow::Result<()> {
    if keep_files == 0 {
        // Retain no history: dropping the current file lets the caller start a
        // fresh one on the following append.
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    // Drop the oldest retained file, then shift .(N-1) → .N … .1 → .2.
    let _ = std::fs::remove_file(sibling(path, &format!(".{keep_files}")));
    for i in (1..keep_files).rev() {
        let from = sibling(path, &format!(".{i}"));
        if from.exists() {
            std::fs::rename(&from, sibling(path, &format!(".{}", i + 1)))?;
        }
    }
    std::fs::rename(path, sibling(path, ".1"))?;
    Ok(())
}

/// Size-capped append (unix): under an exclusive lock on a stable `<log>.lock`
/// file — so all rotation-aware writers serialize on an inode that is never
/// itself rotated — stat the log, rotate if this line would push a non-empty
/// file past the cap, then append to the (possibly fresh) file. A rotation
/// failure is logged at debug and the line is still appended (best effort).
#[cfg(unix)]
fn append_with_rotation(path: &Path, line: &str, cfg: &RotationConfig) -> anyhow::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    let lock_path = sibling(path, ".lock");
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .mode(0o600)
        .open(&lock_path)?;
    crate::utils::fs::ensure_handle_0600(&lock_file)?;
    // Hold the lock for the whole check-rotate-append. If the lock cannot be
    // taken, fall through unlocked rather than dropping the record.
    let _guard = nix::fcntl::Flock::lock(lock_file, nix::fcntl::FlockArg::LockExclusive).ok();

    let current = std::fs::metadata(path).map_or(0, |m| m.len());
    if current > 0 && current.saturating_add(line.len() as u64) > cfg.max_size {
        if let Err(e) = rotate(path, cfg.keep_files) {
            tracing::debug!("request_log: rotation failed, appending without rotating: {e}");
        }
    }

    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)?;
    crate::utils::fs::ensure_handle_0600(&file)?;
    file.write_all(line.as_bytes())?;
    Ok(())
}

/// Options controlling [`prune`].
pub struct PruneOptions {
    /// Drop records whose timestamp is strictly older than this cutoff. A
    /// record with a missing/unparseable timestamp (or a malformed line) is
    /// conservatively kept.
    pub older_than: Option<Timestamp>,
    /// After age pruning, drop the oldest records until the file is at most
    /// this many bytes. At least the single most recent record is always kept.
    pub max_size: Option<u64>,
    /// Compute and report the outcome without modifying the file.
    pub dry_run: bool,
}

/// What a [`prune`] run did (or, when `dry_run`, would do).
pub struct PruneOutcome {
    /// Records removed.
    pub removed: usize,
    /// Records retained.
    pub kept: usize,
    /// File size before.
    pub bytes_before: u64,
    /// File size after (the size the retained records occupy).
    pub bytes_after: u64,
}

/// Prunes the log at `path` by age and/or size, rewriting it in place.
///
/// Non-empty lines are retained by two successive filters: age (`older_than`)
/// then size (`max_size`, keeping the most recent records that fit). The kept
/// lines are written to a same-directory temp file (`0600` on unix) and
/// atomically renamed over the original, so a reader never sees a half-written
/// file. A missing log is a no-op; a no-change prune skips the rewrite (leaving
/// the file's inode — and any concurrent appends — untouched).
pub fn prune(path: &Path, opts: &PruneOptions) -> anyhow::Result<PruneOutcome> {
    use anyhow::Context as _;

    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(PruneOutcome {
                removed: 0,
                kept: 0,
                bytes_before: 0,
                bytes_after: 0,
            });
        }
        Err(e) => return Err(e).context("failed to read the log file"),
    };
    let bytes_before = data.len() as u64;
    let text = String::from_utf8_lossy(&data);

    // Every non-empty line, then the subset passing the age filter (both in
    // original — chronological — order).
    let all: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
    let aged: Vec<&str> = all
        .iter()
        .copied()
        .filter(|line| keep_by_age(line, opts.older_than))
        .collect();

    let kept: &[&str] = match opts.max_size {
        None => &aged,
        Some(max) => keep_by_size(&aged, max),
    };

    let bytes_after: u64 = kept.iter().map(|l| l.len() as u64 + 1).sum();
    let outcome = PruneOutcome {
        removed: all.len() - kept.len(),
        kept: kept.len(),
        bytes_before,
        bytes_after,
    };

    if !opts.dry_run && outcome.removed > 0 {
        rewrite_atomically(path, kept)?;
    }
    Ok(outcome)
}

/// Whether a raw line survives the age filter. Absent filter keeps everything;
/// an undateable or malformed line is conservatively kept.
fn keep_by_age(line: &str, older_than: Option<Timestamp>) -> bool {
    let Some(cutoff) = older_than else {
        return true;
    };
    match serde_json::from_str::<LogRecord>(line) {
        Ok(rec) => match rec.timestamp.parse::<Timestamp>() {
            Ok(ts) => ts >= cutoff,
            Err(_) => true,
        },
        Err(_) => true,
    }
}

/// Longest suffix of `lines` whose bytes (each line + its newline) fit in `max`,
/// but never fewer than the single most recent line.
fn keep_by_size<'a>(lines: &'a [&'a str], max: u64) -> &'a [&'a str] {
    let mut acc = 0u64;
    let mut start = lines.len();
    for (i, line) in lines.iter().enumerate().rev() {
        acc += line.len() as u64 + 1;
        if acc > max {
            break;
        }
        start = i;
    }
    if start == lines.len() && !lines.is_empty() {
        start = lines.len() - 1; // keep at least the most recent record
    }
    &lines[start..]
}

/// Writes `lines` (each newline-terminated) to a same-directory temp file and
/// atomically renames it over `path`, preserving the `0600` posture on unix.
fn rewrite_atomically(path: &Path, lines: &[&str]) -> anyhow::Result<()> {
    let tmp = sibling(path, &format!(".prune.{}.tmp", std::process::id()));
    let result = (|| -> anyhow::Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        #[cfg(unix)]
        crate::utils::fs::ensure_handle_0600(&file)?;
        for line in lines {
            file.write_all(line.as_bytes())?;
            file.write_all(b"\n")?;
        }
        file.flush()?;
        std::fs::rename(&tmp, path)?;
        Ok(())
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// The outcome of an invocation, recorded once after `cli.execute()` returns.
#[derive(Debug, Clone)]
pub struct InvocationOutcome {
    /// Resolved clap subcommand path.
    pub command: Vec<String>,
    /// Full argv.
    pub command_line: Vec<String>,
    /// Raw MCP tool arguments (scrubbed, redacted and bounded before writing).
    pub mcp_arguments: BTreeMap<String, serde_json::Value>,
    /// Process exit code.
    pub exit_code: i32,
    /// Rendered error chain, when the command failed.
    pub error: Option<String>,
    /// Wall time of the whole invocation.
    pub duration: Duration,
    /// Non-secret correlation tags, such as the profile and instance an MCP
    /// tool call selected (issue rust-works/jiraiya#176). Values that are URLs are redacted
    /// like every other URL in the log.
    pub context: BTreeMap<String, String>,
}

/// Appends one `kind: "invocation"` record from the active context.
pub fn record_invocation(outcome: InvocationOutcome) {
    record_invocation_in(&SystemEnv, outcome, std::env::vars());
}

/// [`record_invocation`], reading `JIRAIYA_LOG_DISABLE` and
/// `JIRAIYA_LOG_BODIES` through `env` (STYLE-0028) and taking the environment
/// snapshot as `vars`, so a test can supply log flags and `JIRAIYA_*`
/// variables without changing the process's own.
fn record_invocation_in(
    env: &impl EnvSource,
    outcome: InvocationOutcome,
    vars: impl Iterator<Item = (String, String)>,
) {
    if disabled_with(env) {
        return;
    }
    let ctx = current_context();
    let mut rec = LogRecord::new(RecordKind::Invocation, ctx.invocation_id);
    rec.source = Some(ctx.source);
    rec.mcp_tool = ctx.mcp_tool;
    rec.command = outcome.command;
    rec.command_line = scrub_argv(&outcome.command_line);
    rec.mcp_arguments = scrub_mcp_arguments(&outcome.mcp_arguments, bodies_enabled_with(env));
    rec.exit_code = Some(outcome.exit_code);
    rec.error = outcome.error.as_deref().map(redact_urls_in_text);
    rec.duration_ms = Some(outcome.duration.as_millis() as u64);
    rec.env = scrub_env(vars);
    rec.context = outcome
        .context
        .into_iter()
        .map(|(key, value)| (key, redact_url(&value)))
        .collect();
    record_with(env, &rec);
}

/// Optional, non-secret extras for an HTTP record. Bodies/headers are gated,
/// redacted and bounded centrally in [`record_http_with`], so callers may pass
/// them freely.
#[derive(Debug, Clone, Default)]
pub struct HttpExtra {
    /// Non-secret identity used (never the secret).
    pub auth_principal: Option<String>,
    /// Raw request headers (redacted + gated before writing); see
    /// [`header_fields`].
    pub request_headers: BTreeMap<String, String>,
    /// Raw response headers (redacted + gated before writing).
    pub response_headers: BTreeMap<String, String>,
    /// Request body as text (redacted, bounded + gated before writing); see
    /// [`body_text`].
    pub request_body: Option<String>,
    /// Response body as text (redacted, bounded + gated before writing).
    pub response_body: Option<String>,
    /// Free-form correlation tags.
    pub context: BTreeMap<String, String>,
}

/// Appends one `kind: "http"` record with extra, non-secret fields.
///
/// Headers and bodies are dropped unless their opt-in env var is set, headers
/// are always redacted, bodies are redacted and bounded (`apply_extra`),
/// and URL query/fragment values under secret-looking keys are replaced with
/// `REDACTED`, in `url` (`redact_url`) and in any URL `error` names
/// (`redact_urls_in_text`) — so no secret can be written here under any
/// caller.
#[allow(clippy::too_many_arguments)]
pub fn record_http_with(
    service: &str,
    method: &str,
    url: &str,
    started: Instant,
    status: Option<u16>,
    error: Option<&str>,
    extra: HttpExtra,
) {
    record_http_in(
        &SystemEnv, service, method, url, started, status, error, extra,
    );
}

/// [`record_http_with`], reading every log variable (`JIRAIYA_LOG_DISABLE`,
/// the header and body gates, the log file) through `env` (STYLE-0028), so a
/// test can switch headers and bodies on without changing the process
/// environment.
#[allow(clippy::too_many_arguments)]
fn record_http_in(
    env: &impl EnvSource,
    service: &str,
    method: &str,
    url: &str,
    started: Instant,
    status: Option<u16>,
    error: Option<&str>,
    extra: HttpExtra,
) {
    if disabled_with(env) {
        return;
    }
    let ctx = current_context();
    let mut rec = LogRecord::new(RecordKind::Http, ctx.invocation_id);
    rec.source = Some(ctx.source);
    rec.mcp_tool = ctx.mcp_tool;
    rec.service = Some(service.to_string());
    rec.method = Some(method.to_string());
    rec.url = Some(redact_url(url));
    rec.status_code = status;
    rec.elapsed_ms = Some(started.elapsed().as_millis() as u64);
    rec.error = error.map(redact_urls_in_text);
    apply_extra(&mut rec, extra, env);
    record_with(env, &rec);
}

/// Copies `extra` onto `rec`: the principal and context always; the headers,
/// redacted, only with `JIRAIYA_LOG_HEADERS`; the bodies, redacted and
/// bounded, only with `JIRAIYA_LOG_BODIES`. Reads the gates through `env`
/// (STYLE-0028).
fn apply_extra(rec: &mut LogRecord, extra: HttpExtra, env: &impl EnvSource) {
    rec.auth_principal = extra.auth_principal;
    rec.context = extra.context;
    if headers_enabled_with(env) {
        rec.request_headers = redact_headers(&extra.request_headers);
        rec.response_headers = redact_headers(&extra.response_headers);
    }
    if bodies_enabled_with(env) {
        rec.request_body = extra.request_body.map(|body| bound_body(redact_body(body)));
        rec.response_body = extra
            .response_body
            .map(|body| bound_body(redact_body(body)));
    }
}

/// The most of a body a record keeps, in bytes. A longer body is cut, with a
/// note of its full size.
pub const MAX_LOGGED_BODY_BYTES: usize = 64 * 1024;

/// What a record shows for a body streamed while it was sent (a multipart
/// upload), which is not held anywhere to record.
pub const STREAMED_BODY: &str = "<streamed body, not recorded>";

/// The largest body a record is made from. A bigger one is summarised rather
/// than copied and parsed for redaction, which would cost memory and time in
/// proportion to it for a record that keeps only [`MAX_LOGGED_BODY_BYTES`].
const MAX_RECORDABLE_BODY_BYTES: usize = 4 * 1024 * 1024;

/// The text a record keeps for a body sent or received with `content_type`.
///
/// A text body (`text/*`, JSON, XML, form data, or no type at all when the
/// bytes are UTF-8) is kept as text, to be redacted and bounded centrally;
/// form data has its secret-looking values redacted here, by the URL query
/// rules. Any other body, such as a downloaded attachment, or one over 4 MiB,
/// is summarised by its size and type and never stored.
pub fn body_text(bytes: &[u8], content_type: Option<&str>) -> String {
    let summary = |why: &str| {
        format!(
            "<{} bytes of {}, {why}>",
            bytes.len(),
            content_type.unwrap_or("binary data")
        )
    };
    if bytes.len() > MAX_RECORDABLE_BODY_BYTES {
        return summary("too large to record");
    }
    let essence = content_type.map(content_type_essence);
    let text = match essence.as_deref() {
        Some(essence) if !is_text_type(essence) => None,
        _ => std::str::from_utf8(bytes).ok(),
    };
    match text {
        Some(text) if essence.as_deref() == Some(FORM_TYPE) => redact_pairs(text, 0),
        Some(text) => text.to_string(),
        None => summary("not recorded"),
    }
}

/// The media type of a form body, whose pairs [`body_text`] redacts.
const FORM_TYPE: &str = "application/x-www-form-urlencoded";

/// A `Content-Type` without its parameters, lowercased.
fn content_type_essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// Whether a `Content-Type` essence names text that may be recorded.
fn is_text_type(essence: &str) -> bool {
    essence.starts_with("text/")
        || essence.ends_with("/json")
        || essence.ends_with("+json")
        || essence.ends_with("/xml")
        || essence.ends_with("+xml")
        || essence == FORM_TYPE
}

/// Replaces, in a JSON body, the value of every key that looks secret-bearing
/// with `REDACTED`, at any depth, and gives every other string, value or key,
/// the URL redaction ([`redact_urls_in_text`]). A body that is not JSON (an
/// HTML or XML page, plain text, a form) gets the URL redaction as a whole.
/// A body with nothing to redact is returned unchanged.
fn redact_body(body: String) -> String {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(&body) else {
        return redact_urls_in_text(&body);
    };
    if !redact_json(&mut value) {
        return body;
    }
    serde_json::to_string(&value).unwrap_or(body)
}

/// Redacts secret-looking keys of `value` in place, and secret-bearing URL
/// parameters in its other strings, keys included (rust-works/jiraiya#298),
/// reporting whether anything was.
fn redact_json(value: &mut serde_json::Value) -> bool {
    match value {
        serde_json::Value::Object(map) => {
            // A key can name a URL too. The keys are redacted before the
            // values are looked at, so the secret-key rule sees the redacted
            // key. The map is rebuilt only when a key changes.
            let mut redacted = map.keys().any(|key| redact_urls_in_text(key) != *key);
            if redacted {
                *map = std::mem::take(map)
                    .into_iter()
                    .map(|(key, field)| (redact_urls_in_text(&key), field))
                    .collect();
            }
            for (key, field) in map.iter_mut() {
                if sensitive_body_key(key) {
                    *field = serde_json::Value::String("REDACTED".to_string());
                    redacted = true;
                } else {
                    redacted |= redact_json(field);
                }
            }
            redacted
        }
        serde_json::Value::Array(items) => items
            .iter_mut()
            .fold(false, |redacted, item| redact_json(item) | redacted),
        serde_json::Value::String(text) => {
            let redacted = redact_urls_in_text(text);
            let changed = redacted != *text;
            *text = redacted;
            changed
        }
        _ => false,
    }
}

/// Whether a JSON key looks secret-bearing: by the URL query rules
/// ([`sensitive_query_key`]), or naming an authorization, cookie or
/// credential.
fn sensitive_body_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    sensitive_query_key(&lower)
        || ["authorization", "cookie", "credential"]
            .iter()
            .any(|word| lower.contains(word))
}

/// Cuts `text` to `max_bytes` at a UTF-8 character boundary, noting the full
/// byte size, or returns it whole when it fits.
fn truncate_utf8(text: String, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = max_bytes;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!(
        "{}…[truncated: {} bytes in total]",
        &text[..end],
        text.len()
    )
}

/// Cuts `body` to [`MAX_LOGGED_BODY_BYTES`] at a character boundary, noting
/// the full size, or returns it whole when it fits.
fn bound_body(body: String) -> String {
    truncate_utf8(body, MAX_LOGGED_BODY_BYTES)
}

/// The headers of `headers` as name/value text for [`HttpExtra`].
///
/// A repeated header's values are joined with `, `, and a value marked
/// sensitive (as the `Authorization` the clients send is) is replaced with
/// `REDACTED`, whatever its name. [`redact_headers`] then redacts by name as
/// well.
pub fn header_fields(headers: &reqwest::header::HeaderMap) -> BTreeMap<String, String> {
    let mut fields: BTreeMap<String, String> = BTreeMap::new();
    for (name, value) in headers {
        let text = if value.is_sensitive() {
            "REDACTED".to_string()
        } else {
            String::from_utf8_lossy(value.as_bytes()).into_owned()
        };
        fields
            .entry(name.as_str().to_string())
            .and_modify(|joined| {
                joined.push_str(", ");
                joined.push_str(&text);
            })
            .or_insert(text);
    }
    fields
}

/// Header names whose values must never be written (compared lowercased).
const SENSITIVE_HEADERS: &[&str] = &[
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "api-key",
    "dd-api-key",
    "dd-application-key",
    "x-datadog-api-key",
    "x-datadog-application-key",
    "x-omni-bridge",
    "x-omni-bridge-target",
];

/// Substrings that mark a header name as secret-bearing (compared lowercased),
/// guarding against off-list auth headers (e.g. `x-auth-token`,
/// `x-goog-api-key`). False positives redact harmlessly.
const SENSITIVE_HEADER_MARKERS: &[&str] = &[
    "auth",
    "token",
    "secret",
    "key",
    "cookie",
    "password",
    "session",
    "signature",
    "credential",
];

/// Whether a header name is secret-bearing (in [`SENSITIVE_HEADERS`] or
/// containing any [`SENSITIVE_HEADER_MARKERS`] substring, case-insensitive).
fn is_sensitive_header_name(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    SENSITIVE_HEADERS.contains(&lower.as_str())
        || SENSITIVE_HEADER_MARKERS
            .iter()
            .any(|marker| lower.contains(marker))
}

/// Replaces sensitive header values with `REDACTED`, and gives the others the
/// URL redaction.
///
/// A header is sensitive when its lowercased name is in `SENSITIVE_HEADERS`
/// or contains any `SENSITIVE_HEADER_MARKERS` substring. Any other value
/// goes through `redact_urls_in_text`, so a secret-bearing parameter in a
/// URL it names (a `Location`, `Referer` or `Link`, or an off-list header) is
/// replaced with `REDACTED` (rust-works/jiraiya#298). Every header is scanned,
/// not a list of URL-bearing names, and a value with nothing to redact is
/// kept byte-for-byte.
pub fn redact_headers(headers: &BTreeMap<String, String>) -> BTreeMap<String, String> {
    headers
        .iter()
        .map(|(name, value)| {
            (
                name.clone(),
                if is_sensitive_header_name(name) {
                    "REDACTED".to_string()
                } else {
                    redact_urls_in_text(value)
                },
            )
        })
        .collect()
}

/// Flag-name segments marking a long flag's value as secret-bearing — the argv
/// counterpart of [`SECRETISH`]. Matched per `-`/`_`-separated segment of the
/// flag name so `--api-key` is caught but a name like `--keyword` is not.
const SECRETISH_FLAG_WORDS: &[&str] = &["token", "secret", "password", "passwd", "key"];

/// True when the long flag `--<name>` takes a secret-bearing value. Flags whose
/// last segment is `file` or `path` carry paths, not secrets, and are exempt
/// (e.g. `--token-file`).
fn is_secretish_flag(name: &str) -> bool {
    let segments: Vec<String> = name
        .split(['-', '_'])
        .map(str::to_ascii_lowercase)
        .collect();
    let takes_path = matches!(segments.last().map(String::as_str), Some("file" | "path"));
    !takes_path
        && segments
            .iter()
            .any(|segment| SECRETISH_FLAG_WORDS.contains(&segment.as_str()))
}

/// Scrubs one `--header` value (`Name: Value`): values whose header name is
/// sensitive ([`is_sensitive_header_name`]) are redacted keeping the name,
/// other headers pass through (`None`), and a value with no colon is redacted
/// wholesale.
fn scrub_header_arg(value: &str) -> Option<String> {
    let Some((name, _)) = value.split_once(':') else {
        return Some("REDACTED".to_string());
    };
    is_sensitive_header_name(name.trim()).then(|| format!("{}: REDACTED", name.trim()))
}

/// Returns the scrubbed replacement for the value of flag `--<name>`, or
/// `None` when the value is safe to log verbatim. `--body` keeps `@file`
/// references (a path, not a secret).
fn scrub_flag_value(name: &str, value: &str) -> Option<String> {
    match name {
        "header" => scrub_header_arg(value),
        "body" => (!value.starts_with('@')).then(|| "REDACTED".to_string()),
        "find" | "replacement" => Some("REDACTED".to_string()),
        _ if is_secretish_flag(name) => Some("REDACTED".to_string()),
        _ => None,
    }
}

/// Scrubs secret-bearing values out of a raw argv before it is logged. Two
/// write-side layers, so the on-disk line is clean and every reader/format is
/// covered with no reader changes:
///
/// 1. [`scrub_flag_secrets`] — flag-aware whole-value redaction (`--header`/
///    `--body` plus any [`is_secretish_flag`] name, in both `--flag value` and
///    `--flag=value` forms).
/// 2. [`redact_url`] over every resulting element — a secret-bearing query or
///    fragment parameter on a URL argument (most naturally
///    `--url /path?access_token=…`, which no flag-name rule catches) has its
///    value redacted, while benign argv passes through byte-identical (#1162).
fn scrub_argv(argv: &[String]) -> Vec<String> {
    scrub_flag_secrets(argv)
        .iter()
        .map(|arg| redact_url(arg))
        .collect()
}

/// Flag-aware first layer of [`scrub_argv`]: redacts secret-bearing flag values
/// (`--header`/`--body` plus any [`is_secretish_flag`] name, in both
/// `--flag value` and `--flag=value` forms). Everything else passes through to
/// the URL layer.
fn scrub_flag_secrets(argv: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(argv.len());
    let mut i = 0;
    while i < argv.len() {
        let arg = &argv[i];
        i += 1;
        let Some(flag_body) = arg.strip_prefix("--") else {
            out.push(arg.clone());
            continue;
        };
        if let Some((name, value)) = flag_body.split_once('=') {
            match scrub_flag_value(name, value) {
                Some(scrubbed) => out.push(format!("--{name}={scrubbed}")),
                None => out.push(arg.clone()),
            }
        } else {
            out.push(arg.clone());
            let takes_secret_value =
                matches!(flag_body, "header" | "body" | "find" | "replacement")
                    || is_secretish_flag(flag_body);
            if takes_secret_value {
                if let Some(value) = argv.get(i) {
                    i += 1;
                    out.push(scrub_flag_value(flag_body, value).unwrap_or_else(|| value.clone()));
                }
            }
        }
    }
    out
}

/// Maximum bytes kept for a single non-omitted MCP argument string when
/// `JIRAIYA_LOG_BODIES` is off.
const MAX_LOGGED_ARG_STRING_BYTES: usize = 512;

/// Maximum entries kept in an MCP argument array or object when
/// `JIRAIYA_LOG_BODIES` is off.
const MAX_LOGGED_ARG_ITEMS: usize = 50;

/// Maximum nesting depth walked in MCP arguments when `JIRAIYA_LOG_BODIES` is
/// off; deeper containers are summarized as omitted.
const MAX_LOGGED_ARG_DEPTH: usize = 6;

/// Word segments that always mark an MCP argument key as secret-bearing
/// (unless the key ends in `file`/`path`).
const SECRETISH_ARG_WORDS: &[&str] = &["token", "secret", "password", "passwd", "apikey", "pat"];

/// Companion segments that make a `*_key` argument name secret-bearing
/// (e.g. `api_key`, `private_key`, `signing_key`), without catching Atlassian
/// identifiers such as `key`, `space_key` or `property_key`.
const SECRET_KEY_QUALIFIERS: &[&str] = &[
    "api",
    "private",
    "secret",
    "access",
    "auth",
    "signing",
    "session",
    "ssh",
    "encryption",
    "master",
    "client",
];

/// Argument keys whose values hold site content or user prose and are omitted
/// by default (kept, still secret-redacted, with `JIRAIYA_LOG_BODIES=1`).
const CONTENT_ARG_KEYS: &[&str] = &[
    "anchor_text",
    "body",
    "comment",
    "content",
    "description",
    "document",
    "edits",
    "find",
    "message",
    "replace",
    "replacement",
    "subject",
    "version_message",
];

/// Argument keys whose JSON object values map field/variable names to
/// arbitrary written content: by default the keys are kept and each non-null
/// value is omitted (or redacted when its key is secret-bearing). `fields` is
/// only treated this way when its value is an object; read/search tools pass
/// an array of field names, which is kept.
const CONTENT_MAP_ARG_KEYS: &[&str] = &[
    "add_fields",
    "custom_fields",
    "fields",
    "remove_fields",
    "set_fields",
    "subtask_custom_fields",
    "subtask_fields",
    "variables",
];

/// Splits a parameter or JSON key into lowercased word segments across `-`,
/// `_`, `.`, space, and camelCase boundaries (so `privateKey`, `private_key`,
/// `private.key`, and `Private Key` all yield `["private", "key"]`).
fn key_word_segments(key: &str) -> Vec<String> {
    let mut segments = Vec::new();
    for part in key.split(['-', '_', '.', ' ']) {
        if part.is_empty() {
            continue;
        }
        let chars: Vec<char> = part.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let prev = chars[i - 1];
            let curr = chars[i];
            let next = chars.get(i + 1).copied();
            let starts_word = (curr.is_uppercase()
                && (prev.is_lowercase() || prev.is_ascii_digit()))
                || (curr.is_uppercase()
                    && prev.is_uppercase()
                    && next.is_some_and(char::is_lowercase));
            if starts_word {
                let word: String = chars[start..i].iter().collect();
                segments.push(word.to_ascii_lowercase());
                start = i;
            }
        }
        let tail: String = chars[start..].iter().collect();
        segments.push(tail.to_ascii_lowercase());
    }
    segments
}

/// Whether an MCP argument or nested JSON key looks secret-bearing.
///
/// Covers [`sensitive_body_key`] plus segmented forms (snake/kebab/dot/space/
/// camelCase) while keeping Atlassian identifier keys (`key`, `space_key`,
/// `property_key`, `template_key`, `current_issue_key`) intact and exempting
/// path-bearing `*_file`/`*_path` names unless matched by
/// [`sensitive_body_key`].
fn sensitive_mcp_arg_key(key: &str, segments: &[String]) -> bool {
    if sensitive_body_key(key) {
        return true;
    }
    let takes_path = matches!(segments.last().map(String::as_str), Some("file" | "path"));
    if takes_path {
        return false;
    }
    segments
        .iter()
        .any(|seg| SECRETISH_ARG_WORDS.contains(&seg.as_str()))
        || (segments.iter().any(|seg| seg == "key")
            && segments
                .iter()
                .any(|seg| SECRET_KEY_QUALIFIERS.contains(&seg.as_str())))
}

/// Whether `normalized` (lowercased snake-case join of [`key_word_segments`])
/// at nesting `depth` holds site content omitted by default. Top-level `value`
/// (entity property payloads) is omitted; nested `value` (such as
/// `visibility.value`) is kept.
fn is_content_arg_key(normalized: &str, depth: usize) -> bool {
    CONTENT_ARG_KEYS.contains(&normalized) || (depth == 0 && normalized == "value")
}

/// Whether `normalized` (lowercased snake-case join of [`key_word_segments`])
/// names a field/variable write map whose object values are omitted by default
/// while keeping the map's keys.
fn is_content_map_arg_key(normalized: &str) -> bool {
    CONTENT_MAP_ARG_KEYS.contains(&normalized)
}

/// Compact O(1) placeholder for a non-null omitted MCP argument value.
fn omitted_summary(value: &serde_json::Value) -> serde_json::Value {
    let summary = match value {
        serde_json::Value::String(s) => format!("<{} bytes, omitted>", s.len()),
        serde_json::Value::Object(map) => format!("<object ({} keys), omitted>", map.len()),
        serde_json::Value::Array(items) => format!("<array ({} items), omitted>", items.len()),
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => "<omitted>".to_string(),
        serde_json::Value::Null => return serde_json::Value::Null,
    };
    serde_json::Value::String(summary)
}

/// Scrubs a single kept MCP argument string: rejects multi-megabyte values
/// before scanning, redacts URLs, and truncates to the active byte limit.
fn scrub_mcp_string(text: &str, bodies_enabled: bool) -> serde_json::Value {
    if text.len() > MAX_RECORDABLE_BODY_BYTES {
        return serde_json::Value::String(format!("<{} bytes, too large to record>", text.len()));
    }
    let redacted = redact_urls_in_text(text);
    let limit = if bodies_enabled {
        MAX_LOGGED_BODY_BYTES
    } else {
        MAX_LOGGED_ARG_STRING_BYTES
    };
    serde_json::Value::String(truncate_utf8(redacted, limit))
}

/// Scrubs one key/value pair of an MCP arguments object at nesting `depth`.
fn scrub_mcp_entry(
    raw_key: &str,
    value: &serde_json::Value,
    depth: usize,
    bodies_enabled: bool,
) -> (String, serde_json::Value) {
    if raw_key.len() > MAX_RECORDABLE_BODY_BYTES {
        return (
            format!("<{} bytes, too large to record>", raw_key.len()),
            serde_json::Value::String("REDACTED".to_string()),
        );
    }
    let redacted_key = redact_urls_in_text(raw_key);
    let segments = key_word_segments(&redacted_key);
    let bounded_key = if bodies_enabled {
        truncate_utf8(redacted_key.clone(), MAX_LOGGED_BODY_BYTES)
    } else {
        truncate_utf8(redacted_key.clone(), MAX_LOGGED_ARG_STRING_BYTES)
    };
    if sensitive_mcp_arg_key(&redacted_key, &segments) {
        return (
            bounded_key,
            serde_json::Value::String("REDACTED".to_string()),
        );
    }
    if redacted_key.eq_ignore_ascii_case("header") {
        if let serde_json::Value::String(text) = value {
            if text.len() > MAX_RECORDABLE_BODY_BYTES {
                return (
                    bounded_key,
                    serde_json::Value::String(format!(
                        "<{} bytes, too large to record>",
                        text.len()
                    )),
                );
            }
            let scrubbed = scrub_header_arg(text);
            let next = scrubbed.as_deref().unwrap_or(text.as_str());
            return (bounded_key, scrub_mcp_string(next, bodies_enabled));
        }
    }
    if !bodies_enabled {
        let normalized = segments.join("_");
        if is_content_arg_key(&normalized, depth) {
            return (bounded_key, omitted_summary(value));
        }
        if is_content_map_arg_key(&normalized) {
            if let serde_json::Value::Object(map) = value {
                if depth + 1 >= MAX_LOGGED_ARG_DEPTH {
                    return (bounded_key, omitted_summary(value));
                }
                return (bounded_key, scrub_mcp_content_map(map));
            }
        }
    }
    (
        bounded_key,
        scrub_mcp_value(value, depth + 1, bodies_enabled),
    )
}

/// Scrubs a write-payload map (e.g. `fields`, `custom_fields`, `variables`)
/// when `JIRAIYA_LOG_BODIES` is off: keeps the URL-redacted keys, redacts
/// secret-bearing keys, and summarizes all other non-null values as omitted.
fn scrub_mcp_content_map(map: &serde_json::Map<String, serde_json::Value>) -> serde_json::Value {
    let mut out = serde_json::Map::new();
    for (raw_key, value) in map.iter().take(MAX_LOGGED_ARG_ITEMS) {
        if raw_key.len() > MAX_RECORDABLE_BODY_BYTES {
            out.insert(
                format!("<{} bytes, too large to record>", raw_key.len()),
                serde_json::Value::String("REDACTED".to_string()),
            );
            continue;
        }
        let redacted_key = redact_urls_in_text(raw_key);
        let segments = key_word_segments(&redacted_key);
        let bounded_key = truncate_utf8(redacted_key.clone(), MAX_LOGGED_ARG_STRING_BYTES);
        let scrubbed = if sensitive_mcp_arg_key(&redacted_key, &segments) {
            serde_json::Value::String("REDACTED".to_string())
        } else {
            omitted_summary(value)
        };
        out.insert(bounded_key, scrubbed);
    }
    if map.len() > MAX_LOGGED_ARG_ITEMS {
        out.insert(
            "…".to_string(),
            serde_json::Value::String(format!("[truncated: {} keys in total]", map.len())),
        );
    }
    serde_json::Value::Object(out)
}

/// Scrubs a single MCP argument value at nesting `depth`.
fn scrub_mcp_value(
    value: &serde_json::Value,
    depth: usize,
    bodies_enabled: bool,
) -> serde_json::Value {
    match value {
        serde_json::Value::String(text) => scrub_mcp_string(text, bodies_enabled),
        serde_json::Value::Array(items) => {
            if !bodies_enabled && depth >= MAX_LOGGED_ARG_DEPTH {
                return omitted_summary(value);
            }
            let limit = if bodies_enabled {
                items.len()
            } else {
                MAX_LOGGED_ARG_ITEMS
            };
            let mut out: Vec<serde_json::Value> = items
                .iter()
                .take(limit)
                .map(|item| scrub_mcp_value(item, depth + 1, bodies_enabled))
                .collect();
            if !bodies_enabled && items.len() > MAX_LOGGED_ARG_ITEMS {
                out.push(serde_json::Value::String(format!(
                    "…[truncated: {} items in total]",
                    items.len()
                )));
            }
            serde_json::Value::Array(out)
        }
        serde_json::Value::Object(map) => {
            if !bodies_enabled && depth >= MAX_LOGGED_ARG_DEPTH {
                return omitted_summary(value);
            }
            let limit = if bodies_enabled {
                map.len()
            } else {
                MAX_LOGGED_ARG_ITEMS
            };
            let mut out = serde_json::Map::new();
            for (raw_key, val) in map.iter().take(limit) {
                let (k, v) = scrub_mcp_entry(raw_key, val, depth, bodies_enabled);
                out.insert(k, v);
            }
            if !bodies_enabled && map.len() > MAX_LOGGED_ARG_ITEMS {
                out.insert(
                    "…".to_string(),
                    serde_json::Value::String(format!("[truncated: {} keys in total]", map.len())),
                );
            }
            serde_json::Value::Object(out)
        }
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) | serde_json::Value::Null => {
            value.clone()
        }
    }
}

/// Scrubs an MCP tool call's arguments before writing them to an invocation
/// record: always redacts secret-bearing keys and secret URL parameters; by
/// default omits content-bearing values and bounds string/collection sizes;
/// when `bodies_enabled` (`JIRAIYA_LOG_BODIES=1`), keeps content-bearing
/// values redacted and bounded to [`MAX_LOGGED_BODY_BYTES`].
fn scrub_mcp_arguments(
    arguments: &BTreeMap<String, serde_json::Value>,
    bodies_enabled: bool,
) -> BTreeMap<String, serde_json::Value> {
    let limit = if bodies_enabled {
        arguments.len()
    } else {
        MAX_LOGGED_ARG_ITEMS
    };
    let mut out = BTreeMap::new();
    for (raw_key, value) in arguments.iter().take(limit) {
        let (k, v) = scrub_mcp_entry(raw_key, value, 0, bodies_enabled);
        out.insert(k, v);
    }
    if !bodies_enabled && arguments.len() > MAX_LOGGED_ARG_ITEMS {
        out.insert(
            "…".to_string(),
            serde_json::Value::String(format!("[truncated: {} keys in total]", arguments.len())),
        );
    }
    out
}

/// Query/fragment keys that are secrets outright (compared decoded + lowercased).
const SENSITIVE_QUERY_KEYS: &[&str] = &["sig", "sas", "jwt", "auth"];

/// Key suffixes marking the open-ended secret families (`access_token`,
/// `client_secret`, `api_key`, …).
const SENSITIVE_QUERY_KEY_SUFFIXES: &[&str] = &[
    "token",
    "secret",
    "password",
    "passwd",
    "signature",
    "apikey",
    "api_key",
    "api-key",
];

/// Key prefixes for cloud-storage signed-URL parameter families.
const SENSITIVE_QUERY_KEY_PREFIXES: &[&str] = &["x-amz-", "x-goog-"];

/// Returns whether a decoded query/fragment key looks secret-bearing.
fn sensitive_query_key(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    SENSITIVE_QUERY_KEYS.contains(&key.as_str())
        || SENSITIVE_QUERY_KEY_SUFFIXES
            .iter()
            .any(|suffix| key.ends_with(suffix))
        || SENSITIVE_QUERY_KEY_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

/// Returns whether a raw (still percent-encoded) query/fragment key looks
/// secret-bearing.
///
/// Decodes only the key (handles `access%5Ftoken` and `+`). A key that holds a
/// `?` or `#` is matched by its last part too: in free text the URL can start
/// after one (`mean?https://h/p?sig=…`), which leaves the URL glued to the key
/// (rust-works/jiraiya#272).
fn sensitive_raw_key(raw_key: &str) -> bool {
    url::form_urlencoded::parse(raw_key.as_bytes())
        .next()
        .is_some_and(|(key, _)| {
            let last = key.rsplit(['?', '#']).next().unwrap_or(&key);
            sensitive_query_key(&key) || sensitive_query_key(last)
        })
}

/// How deep the URL redaction descends into parameter values. Stepping into a
/// value is one level, and percent-decoding one is another, so this allows
/// eight percent-encoded nestings. Past it, a value that could still hide a
/// secret is redacted whole ([`redact_value`]), so a pathologically nested URL
/// can neither exhaust the stack nor carry a secret through
/// (rust-works/jiraiya#285).
const MAX_REDACT_DEPTH: usize = 16;

/// Rewrites one `&`-separated pair list at nesting `depth`, replacing the
/// values of secret-bearing keys with `REDACTED`, scrubbing the other values
/// for nested URLs ([`redact_value`]), and passing everything else through
/// byte-verbatim.
fn redact_pairs(pairs: &str, depth: usize) -> String {
    let mut out = String::with_capacity(pairs.len());
    for (i, segment) in pairs.split('&').enumerate() {
        if i > 0 {
            out.push('&');
        }
        redact_segment(segment, depth, &mut out);
    }
    out
}

/// Appends one `&` segment to `out`, walked as `;`-separated parameters
/// (`a=1;token=s3cret`, rust-works/jiraiya#285). A non-secret parameter keeps
/// its key and has its value scrubbed by [`redact_value`]. The value of the
/// first secret-bearing key is redacted to the end of the segment, so a `;`
/// inside a secret (`token=a;b`) can never expose its tail.
fn redact_segment(segment: &str, depth: usize, out: &mut String) {
    for (i, param) in segment.split(';').enumerate() {
        if i > 0 {
            out.push(';');
        }
        match param.split_once('=') {
            Some((raw_key, _)) if sensitive_raw_key(raw_key) => {
                out.push_str(raw_key);
                out.push_str("=REDACTED");
                return;
            }
            Some((raw_key, value)) => {
                out.push_str(raw_key);
                out.push('=');
                out.push_str(&redact_value(value, depth + 1));
            }
            // A bare parameter has no value, but may itself be an encoded
            // URL (`/redirect?https%3A%2F%2F…`).
            None => out.push_str(&redact_value(param, depth + 1)),
        }
    }
}

/// Scrubs a non-secret parameter value (or a bare parameter) at nesting
/// `depth` for a URL nested in it, raw or percent-encoded
/// (rust-works/jiraiya#285), by [`redact_url_at`] one level down. A value with
/// nothing to redact comes back byte-identical.
fn redact_value(value: &str, depth: usize) -> String {
    if depth > MAX_REDACT_DEPTH {
        // Too deep to look inside: anything that could hold a query, an
        // encoding or a userinfo password is dropped rather than kept unseen.
        return if value.contains(['?', '#', '%', '@']) {
            "REDACTED".to_string()
        } else {
            value.to_string()
        };
    }
    redact_url_at(value, depth)
}

/// Scrubs text that may be percent-encoded: the part of a nested value before
/// any raw `?` or `#`. Holding `%`, it is decoded and redacted one level
/// deeper, as a URL (`https%3A%2F%2Fx%2Fcb%3Faccess_token%3D…`) or, with an
/// `=` but no `?` or `#`, as a parameter list (`state=a%3D1%26token%3D…`). It
/// is re-encoded only when that changed something; otherwise it comes back
/// byte-identical, its spelling kept.
fn redact_encoded(text: &str, depth: usize) -> String {
    if text.contains('%') {
        let decoded = percent_decode_form(text);
        // A `%` that decodes to nothing new (`100%zz`) has nothing to unwrap.
        if decoded != text {
            let inner = if decoded.contains(['?', '#']) || !decoded.contains('=') {
                redact_value(&decoded, depth + 1)
            } else {
                redact_pairs(&redact_userinfo(&decoded), depth + 1)
            };
            if inner != decoded {
                return url::form_urlencoded::byte_serialize(inner.as_bytes()).collect();
            }
        }
    }
    text.to_string()
}

/// Decodes a query value by the form rules [`body_text`] and the key matching
/// also follow: `+` is a space, `%XX` a byte. Invalid UTF-8 is replaced, which
/// only shows when the value is re-encoded after a redaction.
fn percent_decode_form(value: &str) -> String {
    percent_encoding::percent_decode_str(&value.replace('+', " "))
        .decode_utf8_lossy()
        .into_owned()
}

/// Replaces the password of every `scheme://user:password@host` the text holds
/// with `REDACTED`, keeping the user name and host (rust-works/jiraiya#285).
/// Every `://` is checked, so a URL nested in a query value or glued to prose
/// is covered too. See [`password_span`] for where a password lies.
fn redact_userinfo(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find("://") {
        let (head, after) = rest.split_at(at + "://".len());
        out.push_str(head);
        rest = match password_span(after) {
            Some((colon, at)) => {
                out.push_str(&after[..colon]);
                out.push_str(":REDACTED");
                &after[at..]
            }
            // Rescan from the authority, which may itself start a URL.
            None => after,
        };
    }
    out.push_str(rest);
    out
}

/// Where a userinfo password lies in `after`, the text following a `://`: the
/// index of the `:` before it and of the `@` after it. `None` when there is no
/// non-empty password.
///
/// The authority runs to the next `/`, `?`, `#` or whitespace. When it holds
/// an `@`, the userinfo is everything before its last `@` (so a password may
/// hold a raw `@`), and the password follows the userinfo's first `:`. When
/// it holds none, a password with a raw `/`, `?` or `#` in it
/// (`user:pa#ss@host`) still ends at the next `@` in the same word, unless the
/// `:` starts a port (only digits follow it) or the host is an IPv6 literal.
fn password_span(after: &str) -> Option<(usize, usize)> {
    let word = &after[..after.find(char::is_whitespace).unwrap_or(after.len())];
    let end = word.find(['/', '?', '#']).unwrap_or(word.len());
    let authority = &word[..end];
    let (colon, at) = if let Some(at) = authority.rfind('@') {
        (authority[..at].find(':')?, at)
    } else {
        let colon = authority.find(':')?;
        if authority.starts_with('[') || authority[colon + 1..].bytes().all(|b| b.is_ascii_digit())
        {
            return None;
        }
        (colon, end + word[end..].find('@')?)
    };
    (colon + 1 < at).then_some((colon, at))
}

/// Redacts secret-bearing query and fragment parameter values in a URL,
/// preserving scheme, host, path, and all parameter keys so `--url` substring
/// filtering stays useful. Handles relative URLs (e.g. `/api/foo?sig=…`), so this never requires the
/// input to parse as an absolute [`url::Url`]. Parameters may be separated by
/// `&` or `;`, a URL nested in a parameter value (raw or percent-encoded) is
/// redacted too, and so is a userinfo password (`https://user:REDACTED@host`,
/// rust-works/jiraiya#285).
fn redact_url(url: &str) -> String {
    redact_url_at(url, 0)
}

/// [`redact_url`] at nesting `depth` (see [`MAX_REDACT_DEPTH`]).
fn redact_url_at(url: &str, depth: usize) -> String {
    let url = redact_userinfo(url);
    let (rest, fragment) = url
        .split_once('#')
        .map_or((url.as_str(), None), |(rest, fragment)| {
            (rest, Some(fragment))
        });
    let (prefix, query) = rest
        .split_once('?')
        .map_or((rest, None), |(prefix, query)| (prefix, Some(query)));
    // Inside a value, the part before any raw `?` or `#` (all of a value with
    // neither) may be percent-encoded. At the top level it is the logged URL's
    // own scheme, host and path, kept as written so `--url` filtering works.
    let mut out = if depth > 0 {
        redact_encoded(prefix, depth)
    } else {
        prefix.to_string()
    };
    if let Some(query) = query {
        out.push('?');
        out.push_str(&redact_pairs(query, depth));
    }
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(&redact_pairs(fragment, depth));
    }
    out
}

/// Punctuation that can close a URL quoted in prose, as reqwest's
/// `error sending request for url (…)` does. [`redact_urls_in_text`] keeps it
/// out of the URL it redacts, so the text around the URL survives.
const CLOSING_PUNCTUATION: &[char] = &[')', ']', '}', '>', '"', '\'', ',', '.', ':', ';'];

/// Runs [`redact_url`] over every whitespace-separated word of free text, such
/// as an error message, so a secret-bearing query or fragment value in a URL
/// the text names is replaced with `REDACTED` (rust-works/jiraiya#272).
/// reqwest's send errors name the full request URL. Punctuation closing a word
/// is set aside first and put back after, so `(https://h/p?token=x): cause`
/// becomes `(https://h/p?token=REDACTED): cause`. Text with no secret-bearing
/// parameter comes out byte-identical.
fn redact_urls_in_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for piece in text.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end_matches(char::is_whitespace);
        let url = word.trim_end_matches(CLOSING_PUNCTUATION);
        out.push_str(&redact_url(url));
        out.push_str(&piece[url.len()..]);
    }
    out
}

/// A time-sortable id: 13-digit zero-padded epoch-millis, a dash, then 16 hex.
///
/// Lexical order ≈ chronological order, which is all the reader needs.
pub fn new_id() -> String {
    let millis = jiff::Timestamp::now().as_millisecond().max(0);
    let suffix = rand::random::<u64>();
    format!("{millis:013}-{suffix:016x}")
}

/// Current time as RFC3339 with millisecond precision, in UTC.
fn now_rfc3339_millis() -> String {
    crate::utils::time::rfc3339_millis(Timestamp::now())
}

/// Best-effort current working directory.
fn cwd() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_default()
}

/// Best-effort OS username (`$USER`, then the passwd entry for the euid).
fn system_user() -> String {
    if let Ok(user) = std::env::var("USER") {
        if !user.is_empty() {
            return user;
        }
    }
    #[cfg(unix)]
    {
        if let Ok(Some(user)) = nix::unistd::User::from_uid(nix::unistd::geteuid()) {
            return user.name;
        }
    }
    String::new()
}

/// Best-effort hostname (`gethostname`, then `$HOSTNAME`, then empty).
fn hostname() -> String {
    #[cfg(unix)]
    {
        if let Ok(name) = nix::unistd::gethostname() {
            if let Some(name) = name.to_str() {
                if !name.is_empty() {
                    return name.to_string();
                }
            }
        }
    }
    std::env::var("HOSTNAME").unwrap_or_default()
}

/// Names matching these substrings have their env values redacted, guarding
/// against any future secret-bearing `JIRAIYA_*` var.
const SECRETISH: &[&str] = &["TOKEN", "SECRET", "KEY", "PASSWORD", "PASSWD"];

/// Keeps the `JIRAIYA_*` entries of `vars`, redacting the value of a
/// secret-looking name outright and scrubbing the secret query parameters of
/// any other value with [`redact_url`], the same scrub argv gets. A flag such
/// as `--instance` is forwarded into an `JIRAIYA_*` variable, so without the
/// second step a secret the argv scrub removed would reach the log here.
fn scrub_env(vars: impl Iterator<Item = (String, String)>) -> BTreeMap<String, String> {
    vars.filter(|(k, _)| k.starts_with("JIRAIYA_"))
        .map(|(k, v)| {
            let secretish = SECRETISH.iter().any(|needle| k.contains(needle));
            let value = if secretish {
                "REDACTED".to_string()
            } else {
                redact_url(&v)
            };
            (k, value)
        })
        .collect()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    #[test]
    fn optional_fields_are_skipped_when_empty() {
        let rec = LogRecord::new(RecordKind::Invocation, "i".to_string());
        let line = serde_json::to_string(&rec).unwrap();
        // Empty collections / None options must not appear on the wire.
        assert!(!line.contains("status_code"));
        assert!(!line.contains("request_headers"));
        assert!(!line.contains("\"env\""));
    }

    #[test]
    fn env_snapshot_scrubs_url_query_secrets_from_forwarded_flags() {
        let vars = [
            (
                "JIRAIYA_INSTANCE",
                "https://example.invalid/?access_token=hunter2&page=3",
            ),
            ("JIRAIYA_API_TOKEN", "sekret"),
            ("JIRAIYA_LOG_FILE", "/tmp/log.jsonl"),
            ("UNRELATED", "https://example.invalid/?token=x"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()));
        let env = scrub_env(vars);
        assert_eq!(
            env["JIRAIYA_INSTANCE"],
            "https://example.invalid/?access_token=REDACTED&page=3"
        );
        assert_eq!(env["JIRAIYA_API_TOKEN"], "REDACTED");
        assert_eq!(env["JIRAIYA_LOG_FILE"], "/tmp/log.jsonl");
        assert!(!env.contains_key("UNRELATED"));
    }

    #[test]
    fn record_timestamps_are_utc_millis() {
        // `ts` is part of the on-disk log format and what `--since`/`--until`
        // compare against (#2257).
        let form = regex::Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap();
        for _ in 0..100 {
            let ts = now_rfc3339_millis();
            assert!(form.is_match(&ts), "{ts}");
        }
    }

    #[test]
    fn record_round_trips_through_json() {
        let mut rec = LogRecord::new(RecordKind::Http, "inv-1".to_string());
        rec.service = Some("jira".to_string());
        rec.method = Some("GET".to_string());
        rec.url = Some("https://example.atlassian.net/rest/api/3/issue/X-1".to_string());
        rec.status_code = Some(200);
        rec.elapsed_ms = Some(42);

        let line = serde_json::to_string(&rec).unwrap();
        let back: LogRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(back.invocation_id, "inv-1");
        assert_eq!(back.kind, RecordKind::Http);
        assert_eq!(back.service.as_deref(), Some("jira"));
        assert_eq!(back.status_code, Some(200));
    }

    #[test]
    fn reader_tolerates_unknown_fields() {
        let line = r#"{"id":"x","invocation_id":"i","kind":"http","method":"GET",
            "future_field":{"nested":true},"another":42}"#;
        let rec: LogRecord = serde_json::from_str(line).unwrap();
        assert_eq!(rec.kind, RecordKind::Http);
        assert_eq!(rec.method.as_deref(), Some("GET"));
    }

    #[test]
    fn reader_tolerates_missing_newer_fields() {
        // An "old" line with only a couple of fields present.
        let line = r#"{"kind":"invocation","command":["git","view"]}"#;
        let rec: LogRecord = serde_json::from_str(line).unwrap();
        assert_eq!(rec.kind, RecordKind::Invocation);
        assert_eq!(rec.command, vec!["git", "view"]);
        assert!(rec.status_code.is_none());
        assert!(rec.id.is_empty());
    }

    #[test]
    fn unknown_kind_and_source_do_not_fail() {
        let line = r#"{"kind":"telemetry","source":"webhook"}"#;
        let rec: LogRecord = serde_json::from_str(line).unwrap();
        assert_eq!(rec.kind, RecordKind::Unknown);
        assert_eq!(rec.source, Some(Source::Unknown));
    }

    #[test]
    fn ids_are_time_sortable() {
        let a = new_id();
        std::thread::sleep(std::time::Duration::from_millis(2));
        let b = new_id();
        assert!(a < b, "{a} should sort before {b}");
    }

    #[test]
    fn sensitive_headers_are_redacted() {
        let mut headers = BTreeMap::new();
        headers.insert("Authorization".to_string(), "Bearer secret".to_string());
        headers.insert("X-Api-Key".to_string(), "abc123".to_string());
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let out = redact_headers(&headers);
        assert_eq!(out["Authorization"], "REDACTED");
        assert_eq!(out["X-Api-Key"], "REDACTED");
        assert_eq!(out["Content-Type"], "application/json");
    }

    fn argv(args: &[&str]) -> Vec<String> {
        args.iter().copied().map(String::from).collect()
    }

    #[test]
    fn scrub_argv_redacts_sensitive_header_in_both_forms() {
        let out = scrub_argv(&argv(&[
            "jiraiya",
            "--header",
            "Authorization: Bearer sekret",
            "--header=Cookie: session=abc",
        ]));
        assert_eq!(
            out,
            argv(&[
                "jiraiya",
                "--header",
                "Authorization: REDACTED",
                "--header=Cookie: REDACTED",
            ])
        );
    }

    #[test]
    fn scrub_argv_keeps_non_sensitive_headers() {
        let input = argv(&["jiraiya", "--header", "Content-Type: application/json"]);
        assert_eq!(scrub_argv(&input), input);
    }

    #[test]
    fn scrub_argv_redacts_colonless_header_wholesale() {
        let out = scrub_argv(&argv(&["jiraiya", "--header", "sekret"]));
        assert_eq!(out, argv(&["jiraiya", "--header", "REDACTED"]));
    }

    #[test]
    fn scrub_argv_redacts_inline_body_but_keeps_at_file() {
        let out = scrub_argv(&argv(&["jiraiya", "--body", r#"{"secret":1}"#]));
        assert_eq!(out, argv(&["jiraiya", "--body", "REDACTED"]));

        let file_form = argv(&["jiraiya", "--body", "@payload.json"]);
        assert_eq!(scrub_argv(&file_form), file_form);

        let out = scrub_argv(&argv(&["jiraiya", "--body=sekret"]));
        assert_eq!(out, argv(&["jiraiya", "--body=REDACTED"]));
    }

    #[test]
    fn scrub_argv_redacts_find_replace_content_in_both_flag_forms() {
        let out = scrub_argv(&argv(&[
            "jiraiya",
            "--find",
            "customer@example.com",
            "--replacement=redacted",
        ]));
        assert_eq!(
            out,
            argv(&["jiraiya", "--find", "REDACTED", "--replacement=REDACTED",])
        );
    }

    #[test]
    fn scrub_argv_redacts_secretish_flag_values() {
        let out = scrub_argv(&argv(&["jiraiya", "--api-key", "abc", "--auth-token=xyz"]));
        assert_eq!(
            out,
            argv(&["jiraiya", "--api-key", "REDACTED", "--auth-token=REDACTED"])
        );
    }

    #[test]
    fn scrub_argv_exempts_path_flags_and_positionals() {
        let input = argv(&["jiraiya", "--token-file", "/tmp/t", "PROJ-123"]);
        assert_eq!(scrub_argv(&input), input);
    }

    #[test]
    fn scrub_argv_redacts_secret_bearing_url_query_in_both_forms() {
        // `--url` is not a secret-ish flag name, so its value is caught by the
        // redact_url layer, not the flag layer (#1162). Both argv shapes plus a
        // bare positional URL are covered; the benign `page` param survives.
        let space = scrub_argv(&argv(&[
            "jiraiya",
            "browser",
            "bridge",
            "request",
            "--url",
            "/api/export?access_token=hunter2&sig=deadbeef&page=3",
        ]));
        assert_eq!(
            *space.last().unwrap(),
            "/api/export?access_token=REDACTED&sig=REDACTED&page=3"
        );

        let eq_form = scrub_argv(&argv(&[
            "jiraiya",
            "--url=/api/export?access_token=hunter2&page=3",
        ]));
        assert_eq!(
            *eq_form.last().unwrap(),
            "--url=/api/export?access_token=REDACTED&page=3"
        );

        let positional = scrub_argv(&argv(&["jiraiya", "https://h/cb#id_token=xyz"]));
        assert_eq!(
            *positional.last().unwrap(),
            "https://h/cb#id_token=REDACTED"
        );
    }

    #[test]
    fn scrub_argv_leaves_benign_argv_byte_identical() {
        let input = argv(&[
            "jiraiya",
            "browser",
            "bridge",
            "request",
            "--control-port",
            "19998",
            "--url",
            "/api/export?page=3&sort=asc",
        ]);
        assert_eq!(scrub_argv(&input), input);
    }

    #[test]
    fn scrub_argv_handles_trailing_flag_without_value() {
        let input = argv(&["jiraiya", "--body"]);
        assert_eq!(scrub_argv(&input), input);
    }

    #[cfg(unix)]
    #[test]
    fn append_line_creates_file_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        append_line(&path, "{\"kind\":\"http\"}\n").unwrap();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "{\"kind\":\"http\"}\n"
        );
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn append_line_retightens_preexisting_loose_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(&path, "old\n").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        append_line(&path, "new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "old\nnew\n");
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn url_without_query_is_unchanged() {
        assert_eq!(redact_url("https://h/p"), "https://h/p");
        assert_eq!(redact_url("/relative/p"), "/relative/p");
    }

    #[test]
    fn benign_query_is_byte_identical() {
        let url = "https://h/p?q=a%20b&page=2&&x=y+z&keyword=k&sort_key=s&token_type=bearer";
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn sensitive_query_values_are_redacted() {
        let url = "https://h/p?token=a&access_token=b&client_secret=c&api_key=d&x=1";
        assert_eq!(
            redact_url(url),
            "https://h/p?token=REDACTED&access_token=REDACTED&client_secret=REDACTED\
             &api_key=REDACTED&x=1"
        );
    }

    #[test]
    fn presigned_s3_query_is_redacted() {
        let url = "https://bucket.s3.amazonaws.com/key?X-Amz-Algorithm=AWS4-HMAC-SHA256\
                   &X-Amz-Credential=AKIA%2F20260703%2Fus-east-1%2Fs3%2Faws4_request\
                   &X-Amz-Date=20260703T000000Z&X-Amz-Expires=3600\
                   &X-Amz-SignedHeaders=host&X-Amz-Signature=deadbeef";
        assert_eq!(
            redact_url(url),
            "https://bucket.s3.amazonaws.com/key?X-Amz-Algorithm=REDACTED\
             &X-Amz-Credential=REDACTED&X-Amz-Date=REDACTED&X-Amz-Expires=REDACTED\
             &X-Amz-SignedHeaders=REDACTED&X-Amz-Signature=REDACTED"
        );
    }

    #[test]
    fn key_matching_is_case_insensitive() {
        assert_eq!(
            redact_url("/p?TOKEN=x&Api_Key=y&X-Amz-Signature=z"),
            "/p?TOKEN=REDACTED&Api_Key=REDACTED&X-Amz-Signature=REDACTED"
        );
    }

    #[test]
    fn repeated_sensitive_keys_are_each_redacted() {
        assert_eq!(redact_url("/p?sig=a&sig=b"), "/p?sig=REDACTED&sig=REDACTED");
    }

    #[test]
    fn valueless_key_is_left_alone() {
        assert_eq!(redact_url("/p?token"), "/p?token");
        assert_eq!(redact_url("/p?token="), "/p?token=REDACTED");
    }

    #[test]
    fn relative_url_query_is_redacted() {
        assert_eq!(
            redact_url("/api/foo?sig=abc&x=y"),
            "/api/foo?sig=REDACTED&x=y"
        );
    }

    #[test]
    fn fragment_credentials_are_redacted() {
        assert_eq!(
            redact_url("https://h/cb#access_token=xyz&token_type=bearer"),
            "https://h/cb#access_token=REDACTED&token_type=bearer"
        );
    }

    #[test]
    fn query_and_fragment_are_scrubbed_independently() {
        assert_eq!(
            redact_url("/p?sig=a#id_token=b"),
            "/p?sig=REDACTED#id_token=REDACTED"
        );
    }

    #[test]
    fn question_mark_in_fragment_is_not_parsed_as_query() {
        // The fragment is split off before the query, so `?` inside it never
        // starts a query; the pseudo-key `frag?token` still redacts via the
        // suffix rule (over-redaction in the safe direction).
        assert_eq!(
            redact_url("https://h/p#frag?token=x"),
            "https://h/p#frag?token=REDACTED"
        );
    }

    #[test]
    fn encoded_sensitive_key_is_decoded_before_matching() {
        assert_eq!(
            redact_url("/p?access%5Ftoken=v"),
            "/p?access%5Ftoken=REDACTED"
        );
    }

    #[test]
    fn empty_query_is_unchanged() {
        assert_eq!(redact_url("https://h/p?"), "https://h/p?");
        assert_eq!(redact_url("https://h/p?#f"), "https://h/p?#f");
    }

    // --- rust-works/jiraiya#272: URLs named in error text ---

    #[test]
    fn a_send_error_has_its_url_redacted_and_its_cause_kept() {
        assert_eq!(
            redact_urls_in_text(
                "error sending request for url (https://h/p?a=1&token=s3cret): \
                 client error (Connect): tcp connect error: Connection refused"
            ),
            "error sending request for url (https://h/p?a=1&token=REDACTED): \
             client error (Connect): tcp connect error: Connection refused"
        );
    }

    #[test]
    fn every_url_in_a_text_is_redacted() {
        assert_eq!(
            redact_urls_in_text(
                "GET \"https://h/a?sig=x\", then\n<https://h/cb#access_token=y>; \
                 /rest/b?x-amz-signature=z."
            ),
            "GET \"https://h/a?sig=REDACTED\", then\n<https://h/cb#access_token=REDACTED>; \
             /rest/b?x-amz-signature=REDACTED."
        );
    }

    #[test]
    fn a_url_after_a_question_mark_or_hash_in_the_same_word_is_redacted() {
        assert_eq!(
            redact_urls_in_text("mean?https://h/p?sig=s3cret"),
            "mean?https://h/p?sig=REDACTED"
        );
        assert_eq!(
            redact_urls_in_text("see #1(https://h/p?x-amz-credential=s3cret)."),
            "see #1(https://h/p?x-amz-credential=REDACTED)."
        );
        // The whole key still counts, as before.
        assert_eq!(redact_url("/p?x-amz-a?b=s3cret"), "/p?x-amz-a?b=REDACTED");
    }

    #[test]
    fn text_with_nothing_to_redact_is_unchanged() {
        for text in [
            "",
            "  ",
            "Failed to open /tmp/a b.txt: No such file or directory",
            "HTTP 404 for https://h/rest/api/3/issue/PROJ-1?expand=names (see #272)",
            "Did you mean this?  Try again.\r\n\tdone ",
            "token=abc outside a query",
        ] {
            assert_eq!(redact_urls_in_text(text), text);
        }
    }

    // --- rust-works/jiraiya#285: `;` parameters, nested URLs, userinfo ---

    #[test]
    fn semicolon_separated_parameters_are_redacted() {
        assert_eq!(
            redact_url("https://h/p?a=1;token=s3cret"),
            "https://h/p?a=1;token=REDACTED"
        );
        assert_eq!(
            redact_url("/p?a=1;sig=x&b=2;api_key=y"),
            "/p?a=1;sig=REDACTED&b=2;api_key=REDACTED"
        );
        assert_eq!(
            redact_url("https://h/cb#state=s;access_token=x"),
            "https://h/cb#state=s;access_token=REDACTED"
        );
    }

    #[test]
    fn a_secret_value_runs_to_the_next_ampersand_past_any_semicolon() {
        assert_eq!(redact_url("/p?token=a;b"), "/p?token=REDACTED");
        assert_eq!(
            redact_url("/p?token=a;b&page=2"),
            "/p?token=REDACTED&page=2"
        );
        // What follows a secret in the same `&` segment goes with it.
        assert_eq!(
            redact_url("/p?a=1;token=x;page=2&b=3"),
            "/p?a=1;token=REDACTED&b=3"
        );
    }

    #[test]
    fn a_url_nested_raw_in_a_value_is_redacted() {
        assert_eq!(
            redact_url("https://h/login?next=https://x/cb?access_token=s3cret"),
            "https://h/login?next=https://x/cb?access_token=REDACTED"
        );
        assert_eq!(
            redact_url("/p?next=/cb#id_token=s3cret&page=2"),
            "/p?next=/cb#id_token=REDACTED&page=2"
        );
    }

    #[test]
    fn a_percent_encoded_url_in_a_value_is_redacted() {
        assert_eq!(
            redact_url("https://h/login?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3Ds3cret&page=2"),
            "https://h/login?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3DREDACTED&page=2"
        );
        assert_eq!(
            redact_url("/p?redirect=https%3A%2F%2Fx%2Fcb%23id_token%3Ds3cret"),
            "/p?redirect=https%3A%2F%2Fx%2Fcb%23id_token%3DREDACTED"
        );
        assert_eq!(
            redact_url("/p?next=%2Fcb%3Fa%3D1%3Btoken%3Ds3cret"),
            "/p?next=%2Fcb%3Fa%3D1%3Btoken%3DREDACTED"
        );
    }

    #[test]
    fn an_encoded_url_before_a_raw_question_mark_or_hash_is_redacted() {
        assert_eq!(
            redact_url("/p?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3Ds3cret?"),
            "/p?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3DREDACTED?"
        );
        assert_eq!(
            redact_url("/cb#state=%2Fx%3Fsig%3Ds3cret#top"),
            "/cb#state=%2Fx%3Fsig%3DREDACTED#top"
        );
    }

    #[test]
    fn an_encoded_url_as_a_bare_parameter_is_redacted() {
        assert_eq!(
            redact_url("https://h/redirect?https%3A%2F%2Fx%2Fcb%3Faccess_token%3Ds3cret"),
            "https://h/redirect?https%3A%2F%2Fx%2Fcb%3Faccess_token%3DREDACTED"
        );
    }

    #[test]
    fn an_encoded_parameter_list_in_a_value_is_redacted() {
        assert_eq!(
            redact_url("/p?state=a%3D1%26token%3Ds3cret&page=2"),
            "/p?state=a%3D1%26token%3DREDACTED&page=2"
        );
        assert_eq!(
            redact_url("/p?state=a%3Dhttps%3A%2F%2Fu%3Apw%40h"),
            "/p?state=a%3Dhttps%3A%2F%2Fu%3AREDACTED%40h"
        );
    }

    #[test]
    fn the_top_level_path_is_kept_as_written() {
        // Only a nested value is decoded: the logged URL's own path stays
        // searchable, as before.
        let url = "https://h/x%3Ftoken%3Dabc/y?page=2";
        assert_eq!(redact_url(url), url);
    }

    #[test]
    fn a_doubly_encoded_url_in_a_value_is_redacted() {
        assert_eq!(
            redact_url("/p?next=https%253A%252F%252Fx%252Fcb%253Fsig%253Ds3cret"),
            "/p?next=https%253A%252F%252Fx%252Fcb%253Fsig%253DREDACTED"
        );
    }

    #[test]
    fn nested_values_with_nothing_to_redact_are_byte_identical() {
        for url in [
            "/p?next=https%3A%2F%2Fx%2Fcb%3Fpage%3D2",
            "/p?next=https%3a%2f%2fx%2fcb%3fpage%3d2&sort=asc",
            "/p?next=https://x/cb?page=2;sort=asc#top",
            "/p?q=a;b&jql=project%20%3D%20PROJ;x",
            "/p;matrix=1?x=y;;z",
            "/p?q=100%zz&r=%ff%fe&s=a+b%20c",
            "/p?email=a@b.c&next=%40home",
            "/p?;&=;",
        ] {
            assert_eq!(redact_url(url), url);
        }
    }

    #[test]
    fn a_userinfo_password_is_redacted() {
        assert_eq!(
            redact_url("https://user:s3cret@example.com/x"),
            "https://user:REDACTED@example.com/x"
        );
        // A raw `@` in the password: the host follows the last one.
        assert_eq!(
            redact_url("https://user:p@ss@h/x?y=1"),
            "https://user:REDACTED@h/x?y=1"
        );
        assert_eq!(redact_url("ftp://u:pw@h"), "ftp://u:REDACTED@h");
        assert_eq!(
            redact_url("https://u:pw@h:8443?x=1"),
            "https://u:REDACTED@h:8443?x=1"
        );
        // A URL that only starts inside the authority of another.
        assert_eq!(redact_url("a://b://u:p@h"), "a://b://u:REDACTED@h");
    }

    #[test]
    fn a_userinfo_password_with_a_raw_slash_question_mark_or_hash_is_redacted() {
        assert_eq!(
            redact_url("https://bob:pa#ss@h/x"),
            "https://bob:REDACTED@h/x"
        );
        assert_eq!(redact_url("https://bob:p/w@h"), "https://bob:REDACTED@h");
        assert_eq!(
            redact_url("https://bob:p?w@h/x?y=1"),
            "https://bob:REDACTED@h/x?y=1"
        );
    }

    #[test]
    fn a_userinfo_password_in_a_nested_url_is_redacted() {
        assert_eq!(
            redact_url("/p?next=https://u:pw@x/cb"),
            "/p?next=https://u:REDACTED@x/cb"
        );
        assert_eq!(
            redact_url("/p?next=https%3A%2F%2Fu%3Apw%40x%2Fcb"),
            "/p?next=https%3A%2F%2Fu%3AREDACTED%40x%2Fcb"
        );
        assert_eq!(
            redact_urls_in_text("mean?https://u:pw@h/p, or (https://u:pw@h/q): cause"),
            "mean?https://u:REDACTED@h/p, or (https://u:REDACTED@h/q): cause"
        );
    }

    #[test]
    fn urls_without_a_userinfo_password_are_unchanged() {
        for url in [
            "https://user@h/x",
            "https://h:8080/x",
            "https://[::1]:8080/x",
            "https://u:@h/x",
            "https://h/x@y:z",
            "https://h?x=u:p@h",
            "https://h:8080/p?email=a@b",
            "https://h:/p?email=a@b",
            "https://[::1]:8080/p?email=a@b",
            "https://h/p?e=a:b@c",
            "mailto:user@example.com",
            "git@github.com:org/repo.git",
            "see https://h and a:b@c",
            "://",
        ] {
            assert_eq!(redact_url(url), url);
        }
    }

    /// `url` percent-encoded `times` times over.
    fn encoded(url: &str, times: usize) -> String {
        (0..times).fold(url.to_string(), |url, _| {
            url::form_urlencoded::byte_serialize(url.as_bytes()).collect()
        })
    }

    #[test]
    fn encoding_is_followed_down_to_the_depth_bound() {
        let secret = "https://x/cb?sig=s3cret";
        // Fifteen decodings take the value to the deepest level looked into.
        let deepest = redact_url(&format!("/p?next={}", encoded(secret, 15)));
        assert_eq!(
            deepest,
            format!("/p?next={}", encoded("https://x/cb?sig=REDACTED", 15))
        );
        // One more, and the value is redacted whole rather than kept unseen.
        assert_eq!(
            redact_url(&format!("/p?next={}", encoded(secret, 16))),
            "/p?next=REDACTED"
        );
    }

    #[test]
    fn deep_raw_nesting_stops_at_the_depth_bound() {
        // Far deeper than any stack could recurse: the bound stops it.
        let url = format!("/p{}", "?n=/q".repeat(100_000));
        assert_eq!(
            redact_url(&url),
            format!("/p{}?n=REDACTED", "?n=/q".repeat(16))
        );
        // A plain value past the bound has nothing to hide and is kept.
        let plain = format!("/p{}?n=v", "?n=/q".repeat(16));
        assert_eq!(redact_url(&plain), plain);
    }

    #[test]
    fn form_bodies_have_secrets_in_encoded_nested_urls_redacted() {
        assert_eq!(
            body_text(
                b"grant_type=code&redirect_uri=https%3A%2F%2Fx%2Fcb%3Fstate%3D1%26token%3Ds3cret",
                Some("application/x-www-form-urlencoded"),
            ),
            "grant_type=code&redirect_uri=https%3A%2F%2Fx%2Fcb%3Fstate%3D1%26token%3DREDACTED"
        );
    }

    #[test]
    fn parse_size_handles_units_and_bare_bytes() {
        assert_eq!(parse_size("1048576").unwrap(), 1024 * 1024);
        assert_eq!(parse_size("512b").unwrap(), 512);
        assert_eq!(parse_size("10kb").unwrap(), 10 * 1024);
        assert_eq!(parse_size("2K").unwrap(), 2 * 1024);
        assert_eq!(parse_size("3mb").unwrap(), 3 * 1024 * 1024);
        assert_eq!(parse_size("1gb").unwrap(), 1024 * 1024 * 1024);
        assert_eq!(parse_size("1.5mb").unwrap(), (1.5 * 1024.0 * 1024.0) as u64);
        assert_eq!(parse_size(" 4mib ").unwrap(), 4 * 1024 * 1024);
    }

    #[test]
    fn parse_size_rejects_garbage() {
        assert!(parse_size("").is_err());
        assert!(parse_size("mb").is_err());
        assert!(parse_size("10tb").is_err());
        assert!(parse_size("-5mb").is_err());
    }

    #[test]
    fn sibling_appends_to_final_component() {
        let base = Path::new("/tmp/omni/log.jsonl");
        assert_eq!(sibling(base, ".1"), Path::new("/tmp/omni/log.jsonl.1"));
        assert_eq!(
            sibling(base, ".lock"),
            Path::new("/tmp/omni/log.jsonl.lock")
        );
    }

    #[test]
    fn keep_by_size_keeps_most_recent_that_fit() {
        // Four 10-byte lines (11 bytes on disk each with the newline).
        let lines = ["aaaaaaaaaa", "bbbbbbbbbb", "cccccccccc", "dddddddddd"];
        let refs: Vec<&str> = lines.to_vec();

        // Budget for exactly two lines (22 bytes) keeps the last two.
        assert_eq!(keep_by_size(&refs, 22), &["cccccccccc", "dddddddddd"]);
        // A budget smaller than one line still keeps the single most recent.
        assert_eq!(keep_by_size(&refs, 1), &["dddddddddd"]);
        // A generous budget keeps everything.
        assert_eq!(keep_by_size(&refs, 10_000), &refs[..]);
        // Empty input yields empty output (no panic).
        assert!(keep_by_size(&[], 100).is_empty());
    }

    #[test]
    fn keep_by_age_is_conservative_on_undateable_lines() {
        let cutoff = "2026-06-01T00:00:00.000Z"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let old = r#"{"kind":"http","timestamp":"2026-01-01T00:00:00.000Z"}"#;
        let new = r#"{"kind":"http","timestamp":"2026-12-01T00:00:00.000Z"}"#;
        let undated = r#"{"kind":"http"}"#;
        let malformed = "not json at all";

        assert!(!keep_by_age(old, Some(cutoff)));
        assert!(keep_by_age(new, Some(cutoff)));
        assert!(keep_by_age(undated, Some(cutoff)), "undated is kept");
        assert!(keep_by_age(malformed, Some(cutoff)), "malformed is kept");
        assert!(keep_by_age(old, None), "no filter keeps everything");
    }

    fn http_line(id: &str, ts: &str) -> String {
        format!(r#"{{"id":"{id}","kind":"http","timestamp":"{ts}"}}"#)
    }

    #[test]
    fn prune_by_age_drops_old_records_and_rewrites_atomically() {
        #[cfg(unix)]
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let body = format!(
            "{}\n{}\n{}\n",
            http_line("1", "2026-01-01T00:00:00.000Z"),
            http_line("2", "2026-06-15T00:00:00.000Z"),
            http_line("3", "2026-12-31T00:00:00.000Z"),
        );
        std::fs::write(&path, &body).unwrap();
        #[cfg(unix)]
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();

        let cutoff = "2026-06-01T00:00:00.000Z"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let outcome = prune(
            &path,
            &PruneOptions {
                older_than: Some(cutoff),
                max_size: None,
                dry_run: false,
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.kept, 2);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(!contents.contains(r#""id":"1""#));
        assert!(contents.contains(r#""id":"2""#));
        assert!(contents.contains(r#""id":"3""#));
        // The atomic rewrite lands a fresh 0600 file regardless of the old mode.
        #[cfg(unix)]
        assert_eq!(
            std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }

    #[test]
    fn prune_dry_run_reports_without_modifying() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let body = format!(
            "{}\n{}\n",
            http_line("1", "2026-01-01T00:00:00.000Z"),
            http_line("2", "2026-12-31T00:00:00.000Z"),
        );
        std::fs::write(&path, &body).unwrap();

        let cutoff = "2026-06-01T00:00:00.000Z"
            .parse::<jiff::Timestamp>()
            .unwrap();
        let outcome = prune(
            &path,
            &PruneOptions {
                older_than: Some(cutoff),
                max_size: None,
                dry_run: true,
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        // File is untouched by a dry run.
        assert_eq!(std::fs::read_to_string(&path).unwrap(), body);
    }

    #[test]
    fn prune_by_size_keeps_the_newest_that_fit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let l1 = http_line("1", "2026-01-01T00:00:00.000Z");
        let l2 = http_line("2", "2026-06-15T00:00:00.000Z");
        let l3 = http_line("3", "2026-12-31T00:00:00.000Z");
        std::fs::write(&path, format!("{l1}\n{l2}\n{l3}\n")).unwrap();

        // Budget that fits only the last two lines.
        let budget = (l2.len() + 1 + l3.len() + 1) as u64;
        let outcome = prune(
            &path,
            &PruneOptions {
                older_than: None,
                max_size: Some(budget),
                dry_run: false,
            },
        )
        .unwrap();

        assert_eq!(outcome.removed, 1);
        assert_eq!(outcome.kept, 2);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(!contents.contains(r#""id":"1""#));
        assert!(contents.contains(r#""id":"3""#));
    }

    #[test]
    fn prune_missing_file_is_a_noop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("absent.jsonl");
        let outcome = prune(
            &path,
            &PruneOptions {
                older_than: None,
                max_size: Some(1),
                dry_run: false,
            },
        )
        .unwrap();
        assert_eq!(outcome.removed, 0);
        assert_eq!(outcome.kept, 0);
        assert!(!path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn rotation_shifts_numbered_files_and_drops_the_oldest() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        // A tiny cap so every second short line rotates.
        let cfg = RotationConfig {
            max_size: 20,
            keep_files: 2,
        };

        let line = "0123456789012345\n"; // 17 bytes
        for _ in 0..4 {
            append_with_rotation(&path, line, &cfg).unwrap();
        }

        // The live file plus at most keep_files (2) rotated files exist; a .3
        // must never appear.
        assert!(path.exists());
        assert!(sibling(&path, ".1").exists());
        assert!(sibling(&path, ".2").exists());
        assert!(!sibling(&path, ".3").exists());
        // Rotated files keep the 0600 posture.
        assert_eq!(
            std::fs::metadata(sibling(&path, ".1"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[cfg(unix)]
    #[test]
    fn rotation_keep_zero_discards_on_overflow() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        let cfg = RotationConfig {
            max_size: 20,
            keep_files: 0,
        };
        let line = "0123456789012345\n"; // 17 bytes
        append_with_rotation(&path, line, &cfg).unwrap();
        append_with_rotation(&path, line, &cfg).unwrap();
        // No .1 is retained; only the current (single-line) file survives.
        assert!(!sibling(&path, ".1").exists());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), line);
    }

    #[test]
    fn parse_size_rejects_overflow_to_infinity() {
        // A number too large for f64 parses to a non-finite value, not a size.
        assert!(parse_size(&"9".repeat(400)).is_err());
    }

    // --- same_file / normalize / lexically_normalize (issue #1694) ---

    #[test]
    fn prune_surfaces_a_read_error() {
        // Reading a directory as the log yields an error other than NotFound,
        // which prune propagates rather than treating as an empty log.
        let dir = tempfile::tempdir().unwrap();
        let result = prune(
            dir.path(),
            &PruneOptions {
                older_than: None,
                max_size: Some(1),
                dry_run: false,
            },
        );
        assert!(result.is_err());
    }

    #[cfg(unix)]
    #[test]
    fn append_with_rotation_appends_even_when_rotate_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        // Seed a file already over the cap so the next write attempts to rotate.
        std::fs::write(&path, "0123456789012345\n").unwrap();
        // Make the rotation target a directory so `rename(log, log.1)` fails.
        std::fs::create_dir(sibling(&path, ".1")).unwrap();
        let cfg = RotationConfig {
            max_size: 5,
            keep_files: 1,
        };
        // Rotation fails, but the line is still appended (best effort).
        append_with_rotation(&path, "new-line\n", &cfg).unwrap();
        assert!(
            std::fs::read_to_string(&path).unwrap().contains("new-line"),
            "the record is appended despite the rotation failure"
        );
    }

    #[test]
    fn prune_cleans_up_temp_on_rewrite_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("log.jsonl");
        std::fs::write(
            &path,
            format!(
                "{}\n{}\n",
                http_line("a", "2999-01-01T00:00:00.000Z"),
                http_line("b", "2999-01-01T00:00:00.000Z"),
            ),
        )
        .unwrap();
        // Pre-create the exact temp path (same-process pid) as a directory so
        // the atomic rewrite's open fails, exercising the cleanup path.
        let tmp = sibling(&path, &format!(".prune.{}.tmp", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();

        let result = prune(
            &path,
            &PruneOptions {
                older_than: None,
                max_size: Some(1),
                dry_run: false,
            },
        );
        assert!(result.is_err(), "a failing rewrite surfaces as an error");
        let _ = std::fs::remove_dir(&tmp);
    }

    // --- rust-works/jiraiya#406: work handed to another task keeps the context ---

    /// The context is the one where `with_current_context` is called, not the
    /// one (if any) where its future is polled, which for a spawned task has
    /// no `CTX` at all.
    #[tokio::test]
    async fn with_current_context_keeps_the_callers_context() {
        let ctx = RequestLogContext::mcp("carry-test");
        let id = ctx.invocation_id.clone();
        let carried = CTX.sync_scope(ctx, || {
            with_current_context(async { current_context().invocation_id })
        });
        assert!(CTX.try_with(|_| ()).is_err(), "awaited outside any scope");
        assert_eq!(carried.await, id);

        let other = RequestLogContext::mcp("other");
        let carried = CTX.sync_scope(RequestLogContext::mcp("carry-test"), || {
            with_current_context(async { current_context().mcp_tool })
        });
        let tool = CTX.scope(other, carried).await;
        assert_eq!(tool.as_deref(), Some("carry-test"));
    }

    // --- rust-works/jiraiya#225: unit tests never write the on-disk log ---

    #[test]
    fn records_in_unit_tests_go_to_the_sink_not_a_file() {
        let ctx = RequestLogContext::mcp("sink-test");
        let id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_invocation(InvocationOutcome {
                command: vec!["jira".to_string(), "read".to_string()],
                command_line: vec!["jiraiya".to_string()],
                mcp_arguments: BTreeMap::new(),
                exit_code: 0,
                error: None,
                duration: Duration::from_millis(3),
                context: BTreeMap::from([
                    ("profile".to_string(), "work".to_string()),
                    (
                        "instance".to_string(),
                        "https://example.atlassian.net?token=x".to_string(),
                    ),
                ]),
            });
            record_http_with(
                "jira",
                "GET",
                "https://example.atlassian.net/rest/api/3/myself?token=x",
                Instant::now(),
                Some(200),
                None,
                HttpExtra {
                    auth_principal: Some("user@example.com".to_string()),
                    ..HttpExtra::default()
                },
            );
        });
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 2, "{records:?}");
        assert_eq!(records[0].kind, RecordKind::Invocation);
        assert_eq!(records[0].mcp_tool.as_deref(), Some("sink-test"));
        // Issue rust-works/jiraiya#176: the tags an MCP call adds, with URLs redacted.
        assert_eq!(records[0].context["profile"], "work");
        assert_eq!(
            records[0].context["instance"],
            "https://example.atlassian.net?token=REDACTED"
        );
        assert_eq!(records[1].kind, RecordKind::Http);
        assert_eq!(
            records[1].url.as_deref(),
            Some("https://example.atlassian.net/rest/api/3/myself?token=REDACTED")
        );
        assert_eq!(
            records[1].auth_principal.as_deref(),
            Some("user@example.com")
        );
    }

    #[test]
    fn errors_naming_a_secret_url_are_recorded_redacted() {
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();
        let failure =
            "error sending request for url (https://example.atlassian.net/p?api_key=s3cret)";
        CTX.sync_scope(ctx, || {
            record_http_with(
                "jira",
                "GET",
                "https://example.atlassian.net/p?api_key=s3cret",
                Instant::now(),
                None,
                Some(failure),
                HttpExtra::default(),
            );
            record_invocation(InvocationOutcome {
                command: vec!["jira".to_string(), "read".to_string()],
                command_line: vec!["jiraiya".to_string()],
                mcp_arguments: BTreeMap::new(),
                exit_code: 1,
                error: Some(format!("Failed to read the issue: {failure}")),
                duration: Duration::from_millis(3),
                context: BTreeMap::new(),
            });
        });
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 2, "{records:?}");
        let redacted =
            "error sending request for url (https://example.atlassian.net/p?api_key=REDACTED)";
        assert_eq!(records[0].kind, RecordKind::Http);
        assert_eq!(records[0].error.as_deref(), Some(redacted));
        assert_eq!(records[1].kind, RecordKind::Invocation);
        assert_eq!(
            records[1].error.as_deref(),
            Some(format!("Failed to read the issue: {redacted}").as_str())
        );
        for record in &records {
            let line = serde_json::to_string(record).unwrap();
            assert!(!line.contains("s3cret"), "{line}");
        }
    }

    #[test]
    fn every_url_field_redacts_semicolon_nested_and_userinfo_secrets() {
        // rust-works/jiraiya#285: each form, in `url`, argv, env and `error`.
        let cases = [
            (
                "https://example.atlassian.net/p?a=1;token=s3cret-a",
                "https://example.atlassian.net/p?a=1;token=REDACTED",
            ),
            (
                "https://example.atlassian.net/p?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3Ds3cret-b",
                "https://example.atlassian.net/p?next=https%3A%2F%2Fx%2Fcb%3Faccess_token%3DREDACTED",
            ),
            (
                "https://user:s3cret-c@example.atlassian.net/p",
                "https://user:REDACTED@example.atlassian.net/p",
            ),
        ];
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            for (url, _) in cases {
                record_http_with(
                    "jira",
                    "GET",
                    url,
                    Instant::now(),
                    None,
                    Some(&format!("error sending request for url ({url})")),
                    HttpExtra::default(),
                );
            }
            record_invocation_in(
                &crate::test_support::env::MapEnv::new(),
                InvocationOutcome {
                    command: vec!["jira".to_string(), "read".to_string()],
                    command_line: argv(&[
                        "jiraiya",
                        "--instance",
                        cases[0].0,
                        &format!("--url={}", cases[1].0),
                        cases[2].0,
                    ]),
                    mcp_arguments: BTreeMap::new(),
                    exit_code: 1,
                    error: Some(format!(
                        "Failed: {}, then {}; then {}.",
                        cases[0].0, cases[1].0, cases[2].0
                    )),
                    duration: Duration::from_millis(3),
                    context: BTreeMap::new(),
                },
                [
                    ("JIRAIYA_A", cases[0].0),
                    ("JIRAIYA_B", cases[1].0),
                    ("JIRAIYA_C", cases[2].0),
                ]
                .into_iter()
                .map(|(k, v)| (k.to_string(), v.to_string())),
            );
        });
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 4, "{records:?}");
        for (record, (_, redacted)) in records.iter().zip(cases) {
            assert_eq!(record.kind, RecordKind::Http);
            assert_eq!(record.url.as_deref(), Some(redacted));
            assert_eq!(
                record.error.as_deref(),
                Some(format!("error sending request for url ({redacted})").as_str())
            );
        }
        let invocation = &records[3];
        assert_eq!(invocation.kind, RecordKind::Invocation);
        assert_eq!(
            invocation.command_line,
            argv(&[
                "jiraiya",
                "--instance",
                cases[0].1,
                &format!("--url={}", cases[1].1),
                cases[2].1,
            ])
        );
        assert_eq!(
            invocation.error.as_deref(),
            Some(
                format!(
                    "Failed: {}, then {}; then {}.",
                    cases[0].1, cases[1].1, cases[2].1
                )
                .as_str()
            )
        );
        assert_eq!(
            invocation.env,
            BTreeMap::from([
                ("JIRAIYA_A".to_string(), cases[0].1.to_string()),
                ("JIRAIYA_B".to_string(), cases[1].1.to_string()),
                ("JIRAIYA_C".to_string(), cases[2].1.to_string()),
            ])
        );
        for record in &records {
            let line = serde_json::to_string(record).unwrap();
            assert!(!line.contains("s3cret"), "{line}");
        }
    }

    #[test]
    fn try_record_appends_to_the_file_the_env_names() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("log.jsonl");
        let env = crate::test_support::env::MapEnv::new()
            .with("JIRAIYA_LOG_FILE", path.to_str().unwrap());
        let rec = LogRecord::new(RecordKind::Http, "file-test".to_string());
        try_record(&env, &rec).unwrap();
        try_record(&env, &rec).unwrap();
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        let back: LogRecord = serde_json::from_str(contents.lines().next().unwrap()).unwrap();
        assert_eq!(back.invocation_id, "file-test");
    }

    // --- rust-works/jiraiya#150: headers, bodies and the principal ---

    /// An extra carrying every optional field, including an `Authorization`
    /// header and a JSON body with a secret in it.
    fn full_extra() -> HttpExtra {
        HttpExtra {
            auth_principal: Some("user@example.com".to_string()),
            request_headers: BTreeMap::from([
                ("authorization".to_string(), "Basic c2VjcmV0".to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ]),
            response_headers: BTreeMap::from([
                ("set-cookie".to_string(), "session=abc".to_string()),
                ("x-arequestid".to_string(), "42".to_string()),
            ]),
            request_body: Some(r#"{"fields":{"summary":"S"},"apiToken":"hunter2"}"#.to_string()),
            response_body: Some(r#"{"key":"PROJ-1"}"#.to_string()),
            context: BTreeMap::from([("tag".to_string(), "t".to_string())]),
        }
    }

    #[test]
    fn extras_without_the_variables_keep_only_principal_and_context() {
        let mut rec = LogRecord::default();
        apply_extra(
            &mut rec,
            full_extra(),
            &crate::test_support::env::MapEnv::new(),
        );
        assert_eq!(rec.auth_principal.as_deref(), Some("user@example.com"));
        assert_eq!(rec.context["tag"], "t");
        assert!(rec.request_headers.is_empty());
        assert!(rec.response_headers.is_empty());
        assert!(rec.request_body.is_none());
        assert!(rec.response_body.is_none());
        let line = serde_json::to_string(&rec).unwrap();
        assert!(
            !line.contains("hunter2") && !line.contains("c2VjcmV0"),
            "{line}"
        );
    }

    #[test]
    fn headers_are_recorded_redacted_only_with_log_headers() {
        let mut rec = LogRecord::default();
        let env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_HEADERS", "1");
        apply_extra(&mut rec, full_extra(), &env);
        assert_eq!(rec.request_headers["authorization"], "REDACTED");
        assert_eq!(rec.request_headers["content-type"], "application/json");
        assert_eq!(rec.response_headers["set-cookie"], "REDACTED");
        assert_eq!(rec.response_headers["x-arequestid"], "42");
        assert!(rec.request_body.is_none() && rec.response_body.is_none());
    }

    #[test]
    fn bodies_are_recorded_redacted_only_with_log_bodies() {
        let mut rec = LogRecord::default();
        let env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_BODIES", "yes");
        apply_extra(&mut rec, full_extra(), &env);
        let request: serde_json::Value =
            serde_json::from_str(rec.request_body.as_deref().unwrap()).unwrap();
        assert_eq!(request["apiToken"], "REDACTED");
        assert_eq!(request["fields"]["summary"], "S");
        assert_eq!(rec.response_body.as_deref(), Some(r#"{"key":"PROJ-1"}"#));
        assert!(rec.request_headers.is_empty() && rec.response_headers.is_empty());
    }

    #[test]
    fn json_bodies_have_secret_values_redacted_at_any_depth() {
        let body = r#"{"a":[{"password":"p","x":1},{"Authorization":"Bearer t"}],
            "nested":{"client_secret":{"deep":"s"},"sessionCookie":"c","credentials":["k"]},
            "key":"PROJ-1","author":"me","nextPageToken":"n"}"#;
        let out: serde_json::Value = serde_json::from_str(&redact_body(body.to_string())).unwrap();
        assert_eq!(out["a"][0]["password"], "REDACTED");
        assert_eq!(out["a"][0]["x"], 1);
        assert_eq!(out["a"][1]["Authorization"], "REDACTED");
        assert_eq!(out["nested"]["client_secret"], "REDACTED");
        assert_eq!(out["nested"]["sessionCookie"], "REDACTED");
        assert_eq!(out["nested"]["credentials"], "REDACTED");
        // An issue key or an author is not a secret; a page token is redacted
        // by the same suffix rule as a URL query, in the safe direction.
        assert_eq!(out["key"], "PROJ-1");
        assert_eq!(out["author"], "me");
        assert_eq!(out["nextPageToken"], "REDACTED");
    }

    #[test]
    fn bodies_without_secrets_or_not_json_are_kept_byte_for_byte() {
        let spaced = "{ \"key\" : \"PROJ-1\" }";
        assert_eq!(redact_body(spaced.to_string()), spaced);
        let text = "token=abc is not JSON";
        assert_eq!(redact_body(text.to_string()), text);
        assert_eq!(redact_body("[1,2]".to_string()), "[1,2]");
    }

    #[test]
    fn long_bodies_are_cut_at_a_character_boundary() {
        let short = "x".repeat(MAX_LOGGED_BODY_BYTES);
        assert_eq!(bound_body(short.clone()), short);

        // `é` is two bytes, so the limit falls inside one of them.
        let long = format!("x{}", "é".repeat(MAX_LOGGED_BODY_BYTES));
        let total = long.len();
        let cut = bound_body(long);
        let (kept, note) = cut.split_once('…').unwrap();
        assert_eq!(kept.len(), MAX_LOGGED_BODY_BYTES - 1);
        assert_eq!(note, format!("[truncated: {total} bytes in total]"));
    }

    #[test]
    fn body_text_keeps_text_and_summarises_the_rest() {
        assert_eq!(
            body_text(br#"{"a":1}"#, Some("application/json")),
            r#"{"a":1}"#
        );
        assert_eq!(
            body_text(b"<p/>", Some("application/xhtml+xml; charset=utf-8")),
            "<p/>"
        );
        assert_eq!(
            body_text(
                b"a=1&client_secret=s&refresh_token=t",
                Some("application/x-www-form-urlencoded; charset=utf-8")
            ),
            "a=1&client_secret=REDACTED&refresh_token=REDACTED"
        );
        assert_eq!(body_text(b"hi", Some("Text/Plain")), "hi");
        assert_eq!(body_text(b"<x/>", Some("application/xml")), "<x/>");
        assert_eq!(body_text(b"{}", Some("application/vnd.api+json")), "{}");
        assert_eq!(body_text(b"plain", None), "plain");
        assert_eq!(
            body_text(b"\x89PNG", Some("image/png")),
            "<4 bytes of image/png, not recorded>"
        );
        assert_eq!(
            body_text(b"\xff\xfe", None),
            "<2 bytes of binary data, not recorded>"
        );
        let huge = vec![b'x'; MAX_RECORDABLE_BODY_BYTES + 1];
        assert_eq!(
            body_text(&huge, Some("application/json")),
            format!(
                "<{} bytes of application/json, too large to record>",
                huge.len()
            )
        );
        assert_eq!(body_text(&huge[1..], None).len(), MAX_RECORDABLE_BODY_BYTES);
        // Text that is not UTF-8 is not recorded either.
        assert_eq!(
            body_text(b"\xff", Some("text/plain")),
            "<1 bytes of text/plain, not recorded>"
        );
    }

    #[test]
    fn header_fields_join_repeats_and_redact_sensitive_values() {
        use reqwest::header::{HeaderMap, HeaderValue};
        let mut headers = HeaderMap::new();
        headers.append("accept", HeaderValue::from_static("a/b"));
        headers.append("accept", HeaderValue::from_static("c/d"));
        let mut secret = HeaderValue::from_static("hidden");
        secret.set_sensitive(true);
        headers.append("x-benign-name", secret);
        let fields = header_fields(&headers);
        assert_eq!(fields["accept"], "a/b, c/d");
        assert_eq!(fields["x-benign-name"], "REDACTED");
    }

    // --- rust-works/jiraiya#298: URLs inside header values and JSON strings ---

    #[test]
    fn header_values_have_their_urls_redacted() {
        let headers = BTreeMap::from([
            (
                "Location".to_string(),
                "https://example.atlassian.net/cb?state=1&access_token=s3cret".to_string(),
            ),
            (
                "content-location".to_string(),
                "/rest/api/3/x?api_key=s3cret".to_string(),
            ),
            (
                "Referer".to_string(),
                "https://example.atlassian.net/p#id_token=s3cret".to_string(),
            ),
            (
                "Link".to_string(),
                r#"<https://example.atlassian.net/n?page=2>; rel="next", <https://example.atlassian.net/l?sig=s3cret>; rel="last""#
                    .to_string(),
            ),
            (
                "X-Redirect-To".to_string(),
                "https://example.com/?client_secret=s3cret".to_string(),
            ),
            (
                "X-Auth-Url".to_string(),
                "https://example.com/?page=1".to_string(),
            ),
        ]);
        let out = redact_headers(&headers);
        assert_eq!(
            out["Location"],
            "https://example.atlassian.net/cb?state=1&access_token=REDACTED"
        );
        assert_eq!(out["content-location"], "/rest/api/3/x?api_key=REDACTED");
        assert_eq!(
            out["Referer"],
            "https://example.atlassian.net/p#id_token=REDACTED"
        );
        assert_eq!(
            out["Link"],
            r#"<https://example.atlassian.net/n?page=2>; rel="next", <https://example.atlassian.net/l?sig=REDACTED>; rel="last""#
        );
        assert_eq!(
            out["X-Redirect-To"],
            "https://example.com/?client_secret=REDACTED"
        );
        // A header redacted by name is still replaced whole.
        assert_eq!(out["X-Auth-Url"], "REDACTED");
    }

    #[test]
    fn header_values_and_json_strings_get_the_nested_and_userinfo_rules() {
        // The rules of rust-works/jiraiya#285 reach these fields too.
        let headers = BTreeMap::from([
            (
                "location".to_string(),
                "https://example.com/authorize?redirect_uri=https%3A%2F%2Fexample.atlassian.net%2Fcb%3Faccess_token%3Ds3cret"
                    .to_string(),
            ),
            (
                "referer".to_string(),
                "https://user:s3cret@proxy.example.com/x?a=1;token=s3cret".to_string(),
            ),
        ]);
        let out = redact_headers(&headers);
        assert_eq!(
            out["location"],
            "https://example.com/authorize?redirect_uri=https%3A%2F%2Fexample.atlassian.net%2Fcb%3Faccess_token%3DREDACTED"
        );
        assert_eq!(
            out["referer"],
            "https://user:REDACTED@proxy.example.com/x?a=1;token=REDACTED"
        );
        let body = r#"{"next":"https://example.com/?next=https://example.atlassian.net/cb?token=s3cret","proxy":"https://user:s3cret@proxy.example.com/"}"#;
        assert_eq!(
            redact_body(body.to_string()),
            r#"{"next":"https://example.com/?next=https://example.atlassian.net/cb?token=REDACTED","proxy":"https://user:REDACTED@proxy.example.com/"}"#
        );
    }

    #[test]
    fn header_values_with_nothing_to_redact_are_byte_identical() {
        let headers = BTreeMap::from([
            (
                "content-type".to_string(),
                "multipart/form-data; boundary=a?b#c".to_string(),
            ),
            (
                "location".to_string(),
                "https://example.atlassian.net/browse/PROJ-1?focusedId=2#comment-3".to_string(),
            ),
            (
                "link".to_string(),
                r#"<https://example.atlassian.net/n?page=2&limit=50>; rel="next""#.to_string(),
            ),
            ("retry-after".to_string(), "  30 ".to_string()),
            ("x-empty".to_string(), String::new()),
        ]);
        assert_eq!(redact_headers(&headers), headers);
    }

    #[test]
    fn json_string_values_have_their_urls_redacted() {
        let body = r#"{"next":"https://example.atlassian.net/cb?token=s3cret",
            "links":["https://example.atlassian.net/a?page=1","/b#access_token=s3cret"],
            "deep":{"text":"see https://example.atlassian.net/c?sig=s3cret, then retry"},
            "client_secret":"https://example.atlassian.net/?x=1","n":1,"ok":true,"none":null}"#;
        let out: serde_json::Value = serde_json::from_str(&redact_body(body.to_string())).unwrap();
        assert_eq!(
            out["next"],
            "https://example.atlassian.net/cb?token=REDACTED"
        );
        assert_eq!(out["links"][0], "https://example.atlassian.net/a?page=1");
        assert_eq!(out["links"][1], "/b#access_token=REDACTED");
        assert_eq!(
            out["deep"]["text"],
            "see https://example.atlassian.net/c?sig=REDACTED, then retry"
        );
        // A secret-looking key is still replaced whole.
        assert_eq!(out["client_secret"], "REDACTED");
        assert_eq!(out["n"], 1);
        assert_eq!(out["ok"], true);
        assert!(out["none"].is_null());

        // A body that is a single JSON string is redacted the same way.
        assert_eq!(
            redact_body(r#""https://example.atlassian.net/?jwt=s3cret""#.to_string()),
            r#""https://example.atlassian.net/?jwt=REDACTED""#
        );
    }

    #[test]
    fn json_keys_naming_a_url_are_redacted() {
        let body = r#"{"https://example.atlassian.net/x?token=s3cret":{"status":200},
            "https://example.atlassian.net/y?page=1":"https://example.atlassian.net/z?sig=s3cret"}"#;
        let out: serde_json::Value = serde_json::from_str(&redact_body(body.to_string())).unwrap();
        assert_eq!(
            out,
            serde_json::json!({
                "https://example.atlassian.net/x?token=REDACTED": {"status": 200},
                "https://example.atlassian.net/y?page=1": "https://example.atlassian.net/z?sig=REDACTED",
            })
        );
    }

    #[test]
    fn text_bodies_that_are_not_json_have_their_urls_redacted() {
        let html = "<html><body><a href=\"https://example.atlassian.net/cb?access_token=s3cret\">here</a>\n</body></html>";
        // A secret's value runs to the next `&`, so the markup glued to it is
        // redacted with it: lossy, but nothing of the secret is kept.
        assert_eq!(
            redact_body(html.to_string()),
            "<html><body><a href=\"https://example.atlassian.net/cb?access_token=REDACTED>\n</body></html>"
        );
        let text = "Moved to https://example.atlassian.net/cb#id_token=s3cret.";
        assert_eq!(
            redact_body(text.to_string()),
            "Moved to https://example.atlassian.net/cb#id_token=REDACTED."
        );
        let benign =
            "<p>See https://example.atlassian.net/browse/PROJ-1?focusedId=2 &amp; more</p>\n";
        assert_eq!(redact_body(benign.to_string()), benign);
    }

    #[test]
    fn json_bodies_whose_urls_have_nothing_to_redact_are_byte_identical() {
        let body = "{ \"self\" : \"https://example.atlassian.net/rest/api/3/issue/1?expand=names\",\n  \"links\": [ \"/wiki/x#heading\", \"plain text?\" ] }";
        assert_eq!(redact_body(body.to_string()), body);
    }

    #[test]
    fn logged_headers_and_bodies_have_their_urls_redacted_in_the_record() {
        let env = crate::test_support::env::MapEnv::new()
            .with("JIRAIYA_LOG_HEADERS", "1")
            .with("JIRAIYA_LOG_BODIES", "1");
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_http_in(
                &env,
                "jira",
                "POST",
                "https://example.atlassian.net/rest/api/3/search/jql",
                Instant::now(),
                Some(302),
                None,
                HttpExtra {
                    request_headers: BTreeMap::from([(
                        "referer".to_string(),
                        "https://example.atlassian.net/p?access_token=s3cret".to_string(),
                    )]),
                    response_headers: BTreeMap::from([
                        (
                            "location".to_string(),
                            "https://example.atlassian.net/cb?code=1&access_token=s3cret"
                                .to_string(),
                        ),
                        ("x-arequestid".to_string(), "42".to_string()),
                    ]),
                    request_body: Some(
                        r#"{"jql":"project = PROJ","nextPageToken":"s3cret"}"#.to_string(),
                    ),
                    response_body: Some(
                        r#"{"next":"https://example.atlassian.net/cb?token=s3cret","total":1}"#
                            .to_string(),
                    ),
                    ..HttpExtra::default()
                },
            );
        });
        let records = test_sink::records_for(&id);
        assert_eq!(records.len(), 1, "{records:?}");
        let rec = &records[0];
        assert_eq!(
            rec.request_headers["referer"],
            "https://example.atlassian.net/p?access_token=REDACTED"
        );
        assert_eq!(
            rec.response_headers["location"],
            "https://example.atlassian.net/cb?code=1&access_token=REDACTED"
        );
        assert_eq!(rec.response_headers["x-arequestid"], "42");
        assert_eq!(
            rec.request_body.as_deref(),
            Some(r#"{"jql":"project = PROJ","nextPageToken":"REDACTED"}"#)
        );
        assert_eq!(
            rec.response_body.as_deref(),
            Some(r#"{"next":"https://example.atlassian.net/cb?token=REDACTED","total":1}"#)
        );
        let line = serde_json::to_string(rec).unwrap();
        assert!(!line.contains("s3cret"), "{line}");
    }

    #[test]
    fn record_with_writes_nothing_when_the_log_is_disabled() {
        let env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_DISABLE", "1");
        let id = "record-with-disabled".to_string();
        record_with(&env, &LogRecord::new(RecordKind::Http, id.clone()));
        assert!(test_sink::records_for(&id).is_empty());
        record_with(
            &crate::test_support::env::MapEnv::new(),
            &LogRecord::new(RecordKind::Http, id.clone()),
        );
        assert_eq!(test_sink::records_for(&id).len(), 1);
    }

    #[test]
    fn record_http_in_writes_nothing_when_the_log_is_disabled() {
        let env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_DISABLE", "1");
        let ctx = RequestLogContext::cli();
        let id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_http_in(
                &env,
                "jira",
                "GET",
                "https://example.atlassian.net/",
                Instant::now(),
                Some(200),
                None,
                HttpExtra::default(),
            );
        });
        assert!(test_sink::records_for(&id).is_empty());
    }

    // --- rust-works/jiraiya#863: MCP tool arguments on invocation records ---

    fn args_map(value: serde_json::Value) -> BTreeMap<String, serde_json::Value> {
        value
            .as_object()
            .unwrap()
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect()
    }

    #[test]
    fn mcp_arguments_is_skipped_when_empty_and_round_trips_when_present() {
        let empty = LogRecord::new(RecordKind::Invocation, "i".to_string());
        let line = serde_json::to_string(&empty).unwrap();
        assert!(!line.contains("mcp_arguments"), "{line}");

        let mut rec = LogRecord::new(RecordKind::Invocation, "i".to_string());
        rec.mcp_arguments = args_map(serde_json::json!({
            "key": "PROJ-1",
            "confirm": true,
            "expected_count": 3,
        }));
        let line = serde_json::to_string(&rec).unwrap();
        let back: LogRecord = serde_json::from_str(&line).unwrap();
        assert_eq!(back.mcp_arguments, rec.mcp_arguments);
    }

    #[test]
    fn scrub_mcp_arguments_keeps_identifiers_flags_and_read_fields() {
        let input = args_map(serde_json::json!({
            "key": "PROJ-123",
            "id": "456789",
            "space_key": "ENG",
            "property_key": "my.prop",
            "template_key": "tpl-1",
            "current_issue_key": "PROJ-100",
            "jql": "project = PROJ AND status != Done",
            "confirm": true,
            "dry_run": false,
            "expected_count": 5,
            "profile": "work",
            "instance": "https://example.atlassian.net",
            "content_path": "/tmp/page.md",
            "fields": ["summary", "status"],
            "visibility": {"type": "role", "value": "Developers"},
            "private": true,
            "general_access": "read",
        }));
        assert_eq!(scrub_mcp_arguments(&input, false), input);
    }

    #[test]
    fn scrub_mcp_arguments_redacts_secrets_and_urls_with_or_without_bodies() {
        let input = args_map(serde_json::json!({
            "key": "https://user:s3cret-a@example.atlassian.net/browse/PROJ-1?access_token=s3cret-b&page=2",
            "api_token": "s3cret-c",
            "client_secret": "s3cret-d",
            "password": "s3cret-e",
            "passwd": "s3cret-f",
            "private_key": "s3cret-g",
            "privateKey": "s3cret-h",
            "apiKey": "s3cret-i",
            "accessToken": "s3cret-j",
            "oauth2Token": "s3cret-k",
            "x-amz-signature": "s3cret-l",
            "authorization": "Bearer s3cret-m",
            "cookie": "sid=s3cret-n",
            "credential": "s3cret-o",
            "auth": "s3cret-p",
            "jwt": "s3cret-q",
            "sas": "s3cret-r",
            "sig": "s3cret-s",
            "secret_note": "s3cret-t",
            "token_value": "s3cret-u",
            "token_file": "/tmp/my-token.txt",
            "header": "Authorization: Bearer s3cret-v",
            "https://example.invalid/?token=s3cret-w": "ok",
            "nested": {
                "signing_key": "s3cret-x",
                "url": "https://example.invalid/p?a=1;token=s3cret-y"
            }
        }));

        for bodies_enabled in [false, true] {
            let out = scrub_mcp_arguments(&input, bodies_enabled);
            let serialized = serde_json::to_string(&out).unwrap();
            assert!(
                !serialized.contains("s3cret"),
                "bodies_enabled={bodies_enabled}: {serialized}"
            );
            assert_eq!(
                out["key"],
                "https://user:REDACTED@example.atlassian.net/browse/PROJ-1?access_token=REDACTED&page=2"
            );
            for secret_key in [
                "api_token",
                "client_secret",
                "password",
                "passwd",
                "private_key",
                "privateKey",
                "apiKey",
                "accessToken",
                "oauth2Token",
                "x-amz-signature",
                "authorization",
                "cookie",
                "credential",
                "auth",
                "jwt",
                "sas",
                "sig",
                "secret_note",
                "token_value",
            ] {
                assert_eq!(
                    out[secret_key], "REDACTED",
                    "key={secret_key}, bodies_enabled={bodies_enabled}"
                );
            }
            assert_eq!(out["token_file"], "/tmp/my-token.txt");
            assert_eq!(out["header"], "Authorization: REDACTED");
            assert_eq!(out["https://example.invalid/?token=REDACTED"], "ok");
            assert_eq!(out["nested"]["signing_key"], "REDACTED");
            assert_eq!(
                out["nested"]["url"],
                "https://example.invalid/p?a=1;token=REDACTED"
            );
        }

        // Non-sensitive and colonless header strings mirror CLI argv scrubbing.
        let ok_header = args_map(serde_json::json!({
            "header": "Content-Type: application/json"
        }));
        assert_eq!(
            scrub_mcp_arguments(&ok_header, false)["header"],
            "Content-Type: application/json"
        );
        let bare_header = args_map(serde_json::json!({"header": "no-colon-secret"}));
        assert_eq!(
            scrub_mcp_arguments(&bare_header, false)["header"],
            "REDACTED"
        );
    }

    #[test]
    fn scrub_mcp_arguments_omits_content_and_write_maps_by_default() {
        let input = args_map(serde_json::json!({
            "id": "12345",
            "body": "Private comment text",
            "content": "# Page body\nConfidential",
            "document": "---\ntitle: X\n---\nSecret",
            "description": "Issue details",
            "comment": "Transition note",
            "find": "customer@example.com",
            "replace": "redacted@example.com",
            "replacement": "other",
            "anchor_text": "quoted page text",
            "subject": "Notification subject",
            "message": "Restore note",
            "version_message": "Edited section",
            "edits": {"priority": {"priorityId": "2"}},
            "value": {"secret_field": "abc", "count": 2},
            "fields": {
                "Priority": "High",
                "Labels": ["a", "b"],
                "Acceptance Criteria": "Sensitive spec",
                "Cleared": null,
                "api_token": "s3cret"
            },
            "custom_fields": {"Team": "Core", "score": 5},
            "set_fields": {"Summary": "New"},
            "variables": {"owner": "Alice"},
            "issues": [
                {
                    "project": "PROJ",
                    "issue_type": "Bug",
                    "summary": "Login fails",
                    "description": "Stack trace...",
                    "custom_fields": {"Region": "APAC"}
                }
            ]
        }));

        let out = scrub_mcp_arguments(&input, false);
        assert_eq!(out["id"], "12345");
        assert_eq!(out["body"], "<20 bytes, omitted>");
        assert_eq!(out["content"], "<24 bytes, omitted>");
        assert_eq!(out["document"], "<23 bytes, omitted>");
        assert_eq!(out["description"], "<13 bytes, omitted>");
        assert_eq!(out["comment"], "<15 bytes, omitted>");
        assert_eq!(out["find"], "<20 bytes, omitted>");
        assert_eq!(out["replace"], "<20 bytes, omitted>");
        assert_eq!(out["replacement"], "<5 bytes, omitted>");
        assert_eq!(out["anchor_text"], "<16 bytes, omitted>");
        assert_eq!(out["subject"], "<20 bytes, omitted>");
        assert_eq!(out["message"], "<12 bytes, omitted>");
        assert_eq!(out["version_message"], "<14 bytes, omitted>");
        assert_eq!(out["edits"], "<object (1 keys), omitted>");
        assert_eq!(out["value"], "<object (2 keys), omitted>");
        assert_eq!(
            out["fields"],
            serde_json::json!({
                "Priority": "<4 bytes, omitted>",
                "Labels": "<array (2 items), omitted>",
                "Acceptance Criteria": "<14 bytes, omitted>",
                "Cleared": null,
                "api_token": "REDACTED"
            })
        );
        assert_eq!(
            out["custom_fields"],
            serde_json::json!({"Team": "<4 bytes, omitted>", "score": "<omitted>"})
        );
        assert_eq!(
            out["set_fields"],
            serde_json::json!({"Summary": "<3 bytes, omitted>"})
        );
        assert_eq!(
            out["variables"],
            serde_json::json!({"owner": "<5 bytes, omitted>"})
        );
        assert_eq!(
            out["issues"],
            serde_json::json!([{
                "project": "PROJ",
                "issue_type": "Bug",
                "summary": "Login fails",
                "description": "<14 bytes, omitted>",
                "custom_fields": {"Region": "<4 bytes, omitted>"}
            }])
        );

        // Null on a content key stays null rather than turning into a placeholder.
        let with_null = args_map(serde_json::json!({"body": null, "value": [1, 2, 3]}));
        let scrubbed_null = scrub_mcp_arguments(&with_null, false);
        assert_eq!(scrubbed_null["body"], serde_json::Value::Null);
        assert_eq!(scrubbed_null["value"], "<array (3 items), omitted>");
    }

    #[test]
    fn scrub_mcp_arguments_keeps_content_redacted_when_bodies_enabled() {
        let long_body = "x".repeat(MAX_LOGGED_BODY_BYTES + 100);
        let input = args_map(serde_json::json!({
            "content": "See https://example.invalid/?token=s3cret-1",
            "body": long_body,
            "value": {"api_key": "s3cret-2", "note": "kept"},
            "fields": {"Acceptance Criteria": "Ship it", "password": "s3cret-3"}
        }));

        let out = scrub_mcp_arguments(&input, true);
        let serialized = serde_json::to_string(&out).unwrap();
        assert!(!serialized.contains("s3cret"), "{serialized}");
        assert_eq!(
            out["content"],
            "See https://example.invalid/?token=REDACTED"
        );
        assert!(out["body"].as_str().unwrap().ends_with(&format!(
            "…[truncated: {} bytes in total]",
            MAX_LOGGED_BODY_BYTES + 100
        )));
        assert_eq!(
            out["value"],
            serde_json::json!({"api_key": "REDACTED", "note": "kept"})
        );
        assert_eq!(
            out["fields"],
            serde_json::json!({"Acceptance Criteria": "Ship it", "password": "REDACTED"})
        );
    }

    #[test]
    fn scrub_mcp_arguments_bounds_strings_collections_depth_and_oversize_values() {
        // Multibyte UTF-8 right across the 512-byte boundary.
        let multibyte = "é".repeat(300); // 600 bytes (2 bytes per char)
                                         // A URL secret positioned past byte 500 must be redacted BEFORE truncation.
        let url_near_cap = format!(
            "{} https://user:s3cret-boundary@example.invalid/?token=s3cret-tail",
            "a".repeat(500)
        );
        let huge = "z".repeat(MAX_RECORDABLE_BODY_BYTES + 1);
        let many_items: Vec<i32> = (0..60).collect();
        let mut many_keys = serde_json::Map::new();
        for i in 0..60 {
            many_keys.insert(format!("k{i:02}"), serde_json::json!(i));
        }
        let deep = serde_json::json!({"a": {"b": {"c": {"d": {"e": {"f": {"g": "too-deep"}}}}}}});

        let input = args_map(serde_json::json!({
            "title": multibyte,
            "jql": url_near_cap,
            "huge": huge,
            "header": huge,
            "keys": many_items,
            "bag": many_keys,
            "fields": many_keys,
            "deep": deep,
        }));

        let out = scrub_mcp_arguments(&input, false);
        let serialized = serde_json::to_string(&out).unwrap();
        assert!(!serialized.contains("s3cret"), "{serialized}");
        assert!(!serialized.contains("too-deep"), "{serialized}");

        let title = out["title"].as_str().unwrap();
        assert!(
            title.ends_with("…[truncated: 600 bytes in total]"),
            "{title}"
        );

        assert_eq!(
            out["huge"],
            format!(
                "<{} bytes, too large to record>",
                MAX_RECORDABLE_BODY_BYTES + 1
            )
        );
        assert_eq!(
            out["header"],
            format!(
                "<{} bytes, too large to record>",
                MAX_RECORDABLE_BODY_BYTES + 1
            )
        );

        let keys = out["keys"].as_array().unwrap();
        assert_eq!(keys.len(), MAX_LOGGED_ARG_ITEMS + 1);
        assert_eq!(keys.last().unwrap(), "…[truncated: 60 items in total]");

        let bag = out["bag"].as_object().unwrap();
        assert_eq!(bag.len(), MAX_LOGGED_ARG_ITEMS + 1);
        assert_eq!(bag["…"], "[truncated: 60 keys in total]");

        let fields = out["fields"].as_object().unwrap();
        assert_eq!(fields.len(), MAX_LOGGED_ARG_ITEMS + 1);
        assert_eq!(fields["…"], "[truncated: 60 keys in total]");

        assert_eq!(
            out["deep"]["a"]["b"]["c"]["d"]["e"],
            "<object (1 keys), omitted>"
        );

        // Deep array past depth bound and top-level map > MAX_LOGGED_ARG_ITEMS.
        let deep_array = serde_json::json!([[[[[[["too-deep-array"]]]]]]]);
        let mut wide = BTreeMap::new();
        for i in 0..60 {
            wide.insert(format!("arg_{i:02}"), serde_json::json!(i));
        }
        wide.insert("a_arr".to_string(), deep_array);
        let wide_out = scrub_mcp_arguments(&wide, false);
        assert_eq!(wide_out.len(), MAX_LOGGED_ARG_ITEMS + 1);
        assert_eq!(wide_out["…"], "[truncated: 61 keys in total]");
        assert_eq!(
            wide_out["a_arr"][0][0][0][0][0],
            "<array (1 items), omitted>"
        );
    }

    #[test]
    fn scrub_mcp_arguments_catches_spaced_dotted_pat_header_camel_content_and_oversized_keys() {
        let input = args_map(serde_json::json!({
            "API Key": "s3cret-space-1",
            "Secret Value": "s3cret-space-2",
            "Token ID": "s3cret-space-3",
            "Password Hash": "s3cret-space-4",
            "api.key": "s3cret-dot-1",
            "ssh.key": "s3cret-dot-2",
            "private.key": "s3cret-dot-3",
            "token.value": "s3cret-dot-4",
            "pat": "s3cret-pat-1",
            "atlassian_pat": "s3cret-pat-2",
            "jiraPat": "s3cret-pat-3",
            "path": "/tmp/ok",
            "patch": "ok",
            "pattern": "*.md",
            "header": "X-Auth-Token: s3cret-hdr",
            "anchorText": "Quoted page excerpt",
            "versionMessage": "Refusal camelCase typo",
            "customFields": {"API Key": "s3cret-cf", "Team": "Core"},
            "custom-fields": {"Note": "Kebab typo"},
            "fields": {"API Key": "s3cret-fld", "ssh.key": "s3cret-ssh", "Priority": "High"},
            "deep_map": {"a": {"b": {"c": {"d": {"fields": {"k": "v"}}}}}},
        }));

        let out = scrub_mcp_arguments(&input, false);
        let serialized = serde_json::to_string(&out).unwrap();
        assert!(!serialized.contains("s3cret"), "{serialized}");

        for secret_key in [
            "API Key",
            "Secret Value",
            "Token ID",
            "Password Hash",
            "api.key",
            "ssh.key",
            "private.key",
            "token.value",
            "pat",
            "atlassian_pat",
            "jiraPat",
        ] {
            assert_eq!(out[secret_key], "REDACTED", "key={secret_key}");
        }
        assert_eq!(out["path"], "/tmp/ok");
        assert_eq!(out["patch"], "ok");
        assert_eq!(out["pattern"], "*.md");
        assert_eq!(out["header"], "X-Auth-Token: REDACTED");
        assert_eq!(out["anchorText"], "<19 bytes, omitted>");
        assert_eq!(out["versionMessage"], "<22 bytes, omitted>");
        assert_eq!(
            out["customFields"],
            serde_json::json!({"API Key": "REDACTED", "Team": "<4 bytes, omitted>"})
        );
        assert_eq!(
            out["custom-fields"],
            serde_json::json!({"Note": "<10 bytes, omitted>"})
        );
        assert_eq!(
            out["fields"],
            serde_json::json!({
                "API Key": "REDACTED",
                "ssh.key": "REDACTED",
                "Priority": "<4 bytes, omitted>",
            })
        );
        assert_eq!(
            out["deep_map"]["a"]["b"]["c"]["d"]["fields"],
            "<object (1 keys), omitted>"
        );

        // Oversized (> 4 MiB) object keys fail closed without scanning.
        let huge_key = "k".repeat(MAX_RECORDABLE_BODY_BYTES + 1);
        let huge_key_label = format!("<{} bytes, too large to record>", huge_key.len());
        let mut huge_nested = serde_json::Map::new();
        huge_nested.insert(huge_key.clone(), serde_json::json!("s3cret-nested"));
        let mut huge_input = BTreeMap::new();
        huge_input.insert(huge_key, serde_json::json!("s3cret-top"));
        huge_input.insert("fields".to_string(), serde_json::Value::Object(huge_nested));

        let huge_out = scrub_mcp_arguments(&huge_input, false);
        assert_eq!(huge_out[&huge_key_label], "REDACTED");
        assert_eq!(huge_out["fields"][&huge_key_label], "REDACTED");
        assert!(!serde_json::to_string(&huge_out).unwrap().contains("s3cret"));
    }

    #[test]
    fn record_invocation_in_respects_disable_and_bodies_env_flags() {
        let disabled_env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_DISABLE", "1");
        let ctx = RequestLogContext::mcp("confluence_write");
        let disabled_id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_invocation_in(
                &disabled_env,
                InvocationOutcome {
                    command: vec!["confluence_write".to_string()],
                    command_line: Vec::new(),
                    mcp_arguments: args_map(serde_json::json!({"id": "1", "content": "secret"})),
                    exit_code: 0,
                    error: None,
                    duration: Duration::from_millis(1),
                    context: BTreeMap::new(),
                },
                std::iter::empty(),
            );
        });
        assert!(test_sink::records_for(&disabled_id).is_empty());

        let sample_args = || {
            args_map(serde_json::json!({
                "id": "123",
                "dry_run": true,
                "content": "Page body https://h/?token=s3cret-1",
                "api_token": "s3cret-2"
            }))
        };

        // Default: bodies off.
        let default_env = crate::test_support::env::MapEnv::new();
        let ctx = RequestLogContext::mcp("confluence_write");
        let default_id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_invocation_in(
                &default_env,
                InvocationOutcome {
                    command: vec!["confluence_write".to_string()],
                    command_line: Vec::new(),
                    mcp_arguments: sample_args(),
                    exit_code: 0,
                    error: None,
                    duration: Duration::from_millis(2),
                    context: BTreeMap::new(),
                },
                std::iter::empty(),
            );
        });
        let rec = &test_sink::records_for(&default_id)[0];
        assert_eq!(rec.mcp_arguments["id"], "123");
        assert_eq!(rec.mcp_arguments["dry_run"], true);
        assert_eq!(rec.mcp_arguments["content"], "<35 bytes, omitted>");
        assert_eq!(rec.mcp_arguments["api_token"], "REDACTED");

        // Opt-in: JIRAIYA_LOG_BODIES=1 keeps content (still redacted).
        let bodies_env = crate::test_support::env::MapEnv::new().with("JIRAIYA_LOG_BODIES", "1");
        let ctx = RequestLogContext::mcp("confluence_write");
        let bodies_id = ctx.invocation_id.clone();
        CTX.sync_scope(ctx, || {
            record_invocation_in(
                &bodies_env,
                InvocationOutcome {
                    command: vec!["confluence_write".to_string()],
                    command_line: Vec::new(),
                    mcp_arguments: sample_args(),
                    exit_code: 0,
                    error: None,
                    duration: Duration::from_millis(2),
                    context: BTreeMap::new(),
                },
                std::iter::empty(),
            );
        });
        let rec = &test_sink::records_for(&bodies_id)[0];
        assert_eq!(
            rec.mcp_arguments["content"],
            "Page body https://h/?token=REDACTED"
        );
        assert_eq!(rec.mcp_arguments["api_token"], "REDACTED");
    }
}
