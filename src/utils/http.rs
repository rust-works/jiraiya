//! Shared HTTP helpers for the REST clients.
//!
//! [`send_with_retry`] is the driver behind the Atlassian client; it retries a
//! 429, and a 503 (or, for a read, a 502 or 504) carrying `Retry-After`.
//! It rebuilds the request per attempt, logs every attempt, also one whose
//! future is dropped before it finishes, and on a retryable response waits per
//! `Retry-After`, then `X-RateLimit-Reset`, then jittered exponential backoff,
//! never longer than [`max_retry_wait`]: a `Retry-After` asking for more is
//! not waited for.
//! Once a stop is requested ([`interrupt`]), a request that changes the site
//! is not sent again, and the wait before it ends there
//! (rust-works/jiraiya#624).
//! Consolidating the previously per-verb loops also unified the
//! `X-RateLimit-Reset` awareness (#1152).

use std::future::Future;
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use reqwest::{Method, RequestBuilder, Response, ResponseBuilderExt as _};

use crate::atlassian::interrupt;
use crate::utils::terminal::safe_eprintln;

/// Default timeout for just the connect phase (TCP + TLS handshake) of a
/// REST client request. Overridable via
/// [`CONNECT_TIMEOUT_ENV_VAR`].
///
/// Deliberately short and independent of [`DEFAULT_READ_TIMEOUT`]: a
/// connection either establishes quickly or something is actually wrong
/// (DNS, network, a dead host), unlike a slow-but-progressing large
/// download, which is [`DEFAULT_READ_TIMEOUT`]'s concern instead.
pub(crate) const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Default timeout for each individual read operation of a REST client
/// response body. Overridable via
/// [`READ_TIMEOUT_ENV_VAR`].
///
/// `reqwest`'s `read_timeout` resets on every successful read rather than
/// imposing one fixed deadline on the whole response — the right shape for a
/// large download. A single caller downloading tens of megabytes alone
/// finishes in seconds, but several downloading concurrently divide the
/// available bandwidth, and a fixed
/// *total* deadline can trip even though every read is still making
/// progress — the failure mode a total `.timeout()` (the previous, single-
/// knob design) couldn't distinguish from an actually-stalled connection
/// (#1502 follow-up).
pub(crate) const DEFAULT_READ_TIMEOUT: Duration = Duration::from_secs(120);

/// Env var overriding [`DEFAULT_CONNECT_TIMEOUT`]. Value is whole seconds;
/// a missing, non-numeric, or non-positive value falls back to the default.
pub(crate) const CONNECT_TIMEOUT_ENV_VAR: &str = "JIRAIYA_HTTP_CONNECT_TIMEOUT_SECS";

/// Env var overriding [`DEFAULT_READ_TIMEOUT`]. Value is whole seconds; a
/// missing, non-numeric, or non-positive value falls back to the default.
///
pub(crate) const READ_TIMEOUT_ENV_VAR: &str = "JIRAIYA_HTTP_READ_TIMEOUT_SECS";

/// Resolves the connect-phase timeout, honouring [`CONNECT_TIMEOUT_ENV_VAR`].
///
/// Reads through the settings helper so the override can also come from a
/// `settings.json` `env` bundle.
pub(crate) fn connect_timeout() -> Duration {
    duration_from_secs(
        crate::utils::settings::get_env_var(CONNECT_TIMEOUT_ENV_VAR).ok(),
        DEFAULT_CONNECT_TIMEOUT,
    )
}

/// Resolves the per-read timeout, honouring [`READ_TIMEOUT_ENV_VAR`]. See
/// [`connect_timeout`] for the settings-helper rationale.
pub(crate) fn read_timeout() -> Duration {
    duration_from_secs(
        crate::utils::settings::get_env_var(READ_TIMEOUT_ENV_VAR).ok(),
        DEFAULT_READ_TIMEOUT,
    )
}

/// Parses a whole-seconds timeout override, falling back to `default` for
/// an absent, non-numeric, or non-positive value.
///
/// A 0-second (or negative) timeout would abort every request/read
/// immediately, so it is treated as unset rather than honoured. Pure so it
/// is unit-testable without mutating the process environment; shared by
/// [`connect_timeout`] and [`read_timeout`] since both need the identical
/// parse-or-fall-back rule, just against different defaults. `pub(crate)`
/// rather than private: `drive::lease::ledger::default_lock_wait_timeout`
/// needs the identical rule for its own env override and reuses this
/// rather than re-deriving it.
pub(crate) fn duration_from_secs(raw: Option<String>, default: Duration) -> Duration {
    raw.and_then(|v| v.parse::<u64>().ok())
        .filter(|&secs| secs > 0)
        .map_or(default, Duration::from_secs)
}

/// Env var overriding [`DEFAULT_MAX_RETRY_WAIT`]. Value is whole seconds; a
/// missing, non-numeric, or non-positive value falls back to the default.
pub(crate) const MAX_RETRY_WAIT_ENV_VAR: &str = "JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS";

/// The longest a request waits before one retry. A server whose
/// `Retry-After` asks for longer is not waited for, so an interactive command
/// or an MCP tool call does not hang: a 429 fails with
/// [`RetryError::WaitTooLong`], and a 5xx is returned as it came. A wait for
/// `X-RateLimit-Reset`, or a backoff, is cut to this limit. Atlassian's
/// sample client caps its waits at 30 s.
pub(crate) const DEFAULT_MAX_RETRY_WAIT: Duration = Duration::from_secs(60);

/// Resolves the retry-wait limit, honouring [`MAX_RETRY_WAIT_ENV_VAR`]. See
/// [`connect_timeout`] for the settings-helper rationale.
pub(crate) fn max_retry_wait() -> Duration {
    duration_from_secs(
        crate::utils::settings::get_env_var(MAX_RETRY_WAIT_ENV_VAR).ok(),
        DEFAULT_MAX_RETRY_WAIT,
    )
}

/// Maximum number of retries on a retryable response (attempts =
/// `MAX_RETRIES` + 1).
const MAX_RETRIES: u32 = 3;

/// Base (seconds) for exponential backoff when neither `Retry-After` nor
/// `X-RateLimit-Reset` gives a wait: `DEFAULT_RETRY_DELAY_SECS ^ (attempt + 1)`,
/// times a [jitter](JITTER) factor.
const DEFAULT_RETRY_DELAY_SECS: u64 = 2;

/// The range of the random factor applied to a backoff delay, so that
/// requests limited at the same moment do not all retry at the same moment.
/// Atlassian recommends 0.7 to 1.3.
const JITTER: std::ops::RangeInclusive<f64> = 0.7..=1.3;

/// Why a retried request produced no response to return.
#[derive(Debug)]
pub(crate) enum RetryError {
    /// The request could not be built, so that attempt was not sent.
    Build(anyhow::Error),
    /// Sending it failed: no response arrived.
    Send(reqwest::Error),
    /// A response arrived, and reading its body then failed.
    Read {
        /// The status of the response.
        status: u16,
        /// Why its body could not be read.
        error: reqwest::Error,
    },
    /// The server asked to wait longer than the limit before retrying.
    WaitTooLong(WaitTooLong),
    /// A stop was requested before a request that changes the site could be
    /// sent again.
    NotResent(NotResent),
}

impl From<reqwest::Error> for RetryError {
    fn from(error: reqwest::Error) -> Self {
        Self::Send(error)
    }
}

/// A 429 whose server asked for a longer wait than [`max_retry_wait`] allows.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error(
    "HTTP {status}: the server asked to wait {}s before retrying, longer than the {}s limit. \
     Try again later, or raise {MAX_RETRY_WAIT_ENV_VAR}",
    requested.as_secs_f64().ceil(),
    limit.as_secs()
)]
pub(crate) struct WaitTooLong {
    /// The status of the response that asked for the wait.
    pub(crate) status: u16,
    /// How long the server asked to wait.
    pub(crate) requested: Duration,
    /// The limit it exceeded.
    pub(crate) limit: Duration,
}

/// A request that changes the site, answered with a status worth retrying,
/// and not sent again because a stop was requested ([`interrupt`]): it could
/// otherwise reach the site long after its caller cancelled it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("HTTP {status}: the request was cancelled, so jiraiya did not send it again")]
pub(crate) struct NotResent {
    /// The status of the response that would have been retried.
    pub(crate) status: u16,
}

/// Whether the log callback is shown each attempt's bodies. Capturing them
/// costs something: the request body is copied, and a successful response's
/// body is read in full before the response is returned (rust-works/jiraiya#150).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Capture {
    /// Show the request and response bodies.
    pub(crate) bodies: bool,
}

/// The body of a request as the log callback sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SentBody<'a> {
    /// A body held in memory, such as JSON.
    Bytes(&'a [u8]),
    /// A body streamed while it is sent, such as a multipart upload, which
    /// is not held anywhere to show.
    Streamed,
}

/// Why an attempt failed, as the log callback sees it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum AttemptError<'a> {
    /// The request could not be built, so it was not sent: a multipart form
    /// whose file cannot be read, for example.
    Build(&'a anyhow::Error),
    /// reqwest could not make the request (an invalid URL), send it, or read
    /// its response.
    Send(&'a reqwest::Error),
    /// The future sending it was dropped before it finished, as when an MCP
    /// call is cancelled (rust-works/jiraiya#583). The request may or may not
    /// have reached the server.
    Abandoned,
}

/// What the request log says of an [`AttemptError::Abandoned`] attempt.
pub(crate) const ABANDONED: &str = "abandoned before the response was complete";

impl std::fmt::Display for AttemptError<'_> {
    /// A build error is written with its context chain, so the record keeps
    /// the cause (`Failed to open <path>: No such file or directory`), not
    /// only the outermost context.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Build(error) => write!(f, "{error:#}"),
            Self::Send(error) => error.fmt(f),
            Self::Abandoned => f.write_str(ABANDONED),
        }
    }
}

/// What the log callback is told about one attempt. Each part is present when
/// the attempt got far enough to have it; bodies only when the [`Capture`]
/// asked for them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Attempt<'a> {
    /// When the request was sent.
    pub(crate) started: Instant,
    /// The response status, if a response arrived.
    pub(crate) status: Option<u16>,
    /// Why building the request, sending it or reading its response failed,
    /// or that it was abandoned.
    pub(crate) error: Option<AttemptError<'a>>,
    /// The request headers as built, credentials included: redact them.
    pub(crate) request_headers: Option<&'a HeaderMap>,
    /// The request body, when it had one.
    pub(crate) request_body: Option<SentBody<'a>>,
    /// The response headers.
    pub(crate) response_headers: Option<&'a HeaderMap>,
    /// The response body.
    pub(crate) response_body: Option<&'a [u8]>,
}

/// Drives an Atlassian request through the shared retry loop.
///
/// Retries what [`is_transient`] recognises: a 429, and a 503 (or, for a
/// read, a 502 or 504) carrying `Retry-After`.
pub(crate) async fn send_with_retry<B, L>(
    build: B,
    capture: Capture,
    log: L,
) -> Result<Response, RetryError>
where
    B: Fn() -> reqwest::RequestBuilder + Send + Sync,
    L: Fn(&Attempt<'_>) + Send + Sync,
{
    retry_loop(
        || std::future::ready(Ok(build())),
        capture,
        log,
        is_transient,
    )
    .await
}

/// [`send_with_retry`] for a request that has to be made afresh,
/// asynchronously, for each attempt, as a multipart body streamed from a file
/// does.
pub(crate) async fn send_with_retry_rebuilt<B, F, L>(
    build: B,
    capture: Capture,
    log: L,
) -> Result<Response, RetryError>
where
    B: Fn() -> F + Send + Sync,
    F: Future<Output = anyhow::Result<RequestBuilder>> + Send,
    L: Fn(&Attempt<'_>) + Send + Sync,
{
    retry_loop(build, capture, log, is_transient).await
}

/// Whether Atlassian's answer is worth retrying, when it says when to retry
/// (`Retry-After` in seconds) for a 5xx:
///
/// - a 429, for any method: the request was not processed;
/// - a 503 for an idempotent method, which can be repeated safely;
/// - a 502 or 504 only for a safe (read-only) method: a gateway reports these
///   when it lost touch with a server that may already have applied a PUT or
///   DELETE, and repeating one would then fail on its own effect (a
///   Confluence version conflict, a deleted page not found).
fn is_transient(method: &Method, status: u16, headers: &HeaderMap, _body: &[u8]) -> bool {
    let says_when = || retry_after(headers).is_some();
    match status {
        429 => true,
        503 => method.is_idempotent() && says_when(),
        502 | 504 => method.is_safe() && says_when(),
        _ => false,
    }
}

/// A request body copied for the log before sending consumes it.
enum CopiedBody {
    /// A body held in memory.
    Bytes(Vec<u8>),
    /// A streamed body, which has nothing to copy.
    Streamed,
}

/// The parts of a request kept for the log before sending consumes it.
#[derive(Default)]
struct SentParts {
    /// The headers, unless the request could not be built.
    headers: Option<HeaderMap>,
    /// The body, when bodies are captured and the request has one.
    body: Option<CopiedBody>,
}

impl SentParts {
    /// Copies the headers, and the body if `capture` asks for it, out of
    /// `request`.
    fn of(request: &reqwest::Request, capture: Capture) -> Self {
        let body = request.body().filter(|_| capture.bodies).map(|body| {
            body.as_bytes().map_or(CopiedBody::Streamed, |bytes| {
                CopiedBody::Bytes(bytes.to_vec())
            })
        });
        Self {
            headers: Some(request.headers().clone()),
            body,
        }
    }

    /// An attempt carrying these parts, with nothing yet known of the answer.
    fn attempt(&self, started: Instant) -> Attempt<'_> {
        Attempt {
            started,
            status: None,
            error: None,
            request_headers: self.headers.as_ref(),
            request_body: self.body.as_ref().map(|body| match body {
                CopiedBody::Bytes(bytes) => SentBody::Bytes(bytes),
                CopiedBody::Streamed => SentBody::Streamed,
            }),
            response_headers: None,
            response_body: None,
        }
    }
}

/// Logs an attempt that is not yet logged as [`AttemptError::Abandoned`] if it
/// is dropped before [`Self::finished`]: nothing else runs when the future
/// around a request is dropped.
struct LogIfAbandoned<'a, L: Fn(&Attempt<'_>)> {
    log: &'a L,
    attempt: Option<Attempt<'a>>,
}

impl<'a, L: Fn(&Attempt<'_>)> LogIfAbandoned<'a, L> {
    /// Watches over `attempt`, as much as is known of it.
    fn new(log: &'a L, attempt: Attempt<'a>) -> Self {
        Self {
            log,
            attempt: Some(attempt),
        }
    }

    /// The wait is over, so the caller logs what came of it.
    fn finished(mut self) {
        self.attempt = None;
    }
}

impl<L: Fn(&Attempt<'_>)> Drop for LogIfAbandoned<'_, L> {
    fn drop(&mut self) {
        if let Some(attempt) = self.attempt.take() {
            (self.log)(&Attempt {
                error: Some(AttemptError::Abandoned),
                ..attempt
            });
        }
    }
}

/// The loop behind [`send_with_retry`] and [`send_with_retry_rebuilt`], and
/// the one place a REST request is sent.
///
/// `build` is called once per attempt to produce a fresh [`RequestBuilder`],
/// so bodies are always replayable; `log` is told about every attempt for
/// the request log, with its headers, as soon as they arrive; when `capture`
/// asks for bodies, only once the response body has been read, with both
/// bodies. If this future is dropped while an attempt not yet logged is
/// waited for, it is logged as [`AttemptError::Abandoned`]. A request that
/// cannot be built is logged with its error and returned as
/// [`RetryError::Build`], unsent.
/// Transport errors are returned to the caller without retry. A successful
/// response is returned untouched, without ever reading its body, unless
/// `capture` asks for bodies. Otherwise the body is buffered once (every
/// caller reads a non-2xx body downstream anyway); a non-success response's
/// method, status, headers and body go to `is_retryable`, and a `true`
/// verdict below the retry ceiling waits per [`retry_wait`] and retries,
/// unless the server asks for too long a wait (then a 429 fails with
/// [`RetryError::WaitTooLong`]). A request other than a read is not sent
/// again once a stop is requested ([`wait_to_resend`]): it fails with
/// [`RetryError::NotResent`]. A buffered response is reconstructed from
/// its captured status, version, headers, URL, and body and returned —
/// callers see an ordinary [`Response`] whose body reads exactly as it would
/// have unbuffered.
async fn retry_loop<B, F, L, P>(
    build: B,
    capture: Capture,
    log: L,
    is_retryable: P,
) -> Result<Response, RetryError>
where
    B: Fn() -> F + Send + Sync,
    F: Future<Output = anyhow::Result<RequestBuilder>> + Send,
    L: Fn(&Attempt<'_>) + Send + Sync,
    P: Fn(&Method, u16, &HeaderMap, &[u8]) -> bool + Send + Sync,
{
    let mut attempt = 0;
    // The status of the answer this attempt is a retry after.
    let mut retried_after = None;
    loop {
        let building = Instant::now();
        let builder = match build().await {
            Ok(builder) => builder,
            Err(error) => {
                log(&Attempt {
                    error: Some(AttemptError::Build(&error)),
                    ..SentParts::default().attempt(building)
                });
                return Err(RetryError::Build(error));
            }
        };
        // Split the request to learn its method, then send it as built.
        let (client, request) = builder.build_split();
        let method = request
            .as_ref()
            .map_or(Method::GET, |request| request.method().clone());
        let sent = request
            .as_ref()
            .map(|request| SentParts::of(request, capture))
            .unwrap_or_default();
        // A stop can also be requested while a request is built again, as a
        // multipart form is, which reads its file.
        if let Some(status) = retried_after.filter(|_| !method.is_safe() && interrupt::requested())
        {
            return Err(RetryError::NotResent(NotResent { status }));
        }
        let started = Instant::now();
        let unanswered = LogIfAbandoned::new(&log, sent.attempt(started));
        let result = match request {
            Ok(request) => RequestBuilder::from_parts(client, request).send().await,
            Err(error) => Err(error),
        };
        unanswered.finished();
        let response = match result {
            Ok(response) => response,
            Err(error) => {
                log(&Attempt {
                    error: Some(AttemptError::Send(&error)),
                    ..sent.attempt(started)
                });
                return Err(error.into());
            }
        };
        let status = response.status();
        // Without bodies to capture, the attempt is logged as soon as its
        // headers arrive, so its elapsed time never includes reading a body.
        if !capture.bodies {
            log(&Attempt {
                status: Some(status.as_u16()),
                response_headers: Some(response.headers()),
                ..sent.attempt(started)
            });
            if status.is_success() {
                return Ok(response);
            }
        }

        let version = response.version();
        let url = response.url().clone();
        let headers = response.headers().clone();
        let answered = Attempt {
            status: Some(status.as_u16()),
            response_headers: Some(&headers),
            ..sent.attempt(started)
        };
        // With bodies captured, the attempt is logged only once the body is
        // read; without, it already has been.
        let unread = capture.bodies.then(|| LogIfAbandoned::new(&log, answered));
        let body = response.bytes().await;
        if let Some(unread) = unread {
            unread.finished();
        }
        let body = match body {
            Ok(body) => body,
            Err(error) => {
                if capture.bodies {
                    log(&Attempt {
                        error: Some(AttemptError::Send(&error)),
                        ..answered
                    });
                }
                return Err(RetryError::Read {
                    status: status.as_u16(),
                    error,
                });
            }
        };
        if capture.bodies {
            log(&Attempt {
                response_body: Some(&body),
                ..answered
            });
        }

        if !status.is_success()
            && is_retryable(&method, status.as_u16(), &headers, &body)
            && attempt < MAX_RETRIES
        {
            let wait = retry_wait(
                &headers,
                attempt,
                jiff::Timestamp::now(),
                rand::random_range(JITTER),
                max_retry_wait(),
            );
            match wait {
                Ok(delay) => {
                    let notice = retry_notice(status, delay, attempt);
                    wait_to_resend(&method, status.as_u16(), delay, &notice)
                        .await
                        .map_err(RetryError::NotResent)?;
                    attempt += 1;
                    retried_after = Some(status.as_u16());
                    continue;
                }
                // A rate limit is reported with the wait it asks for. A 5xx is
                // returned as it came, for the caller's own diagnosis.
                Err((requested, limit)) if status.as_u16() == 429 => {
                    return Err(RetryError::WaitTooLong(WaitTooLong {
                        status: status.as_u16(),
                        requested,
                        limit,
                    }));
                }
                Err(_) => {}
            }
        }

        return Ok(rebuild_response(status, version, url, &headers, body));
    }
}

/// Prints `notice` and waits `delay` before a `method` request answered
/// `status` is sent again.
///
/// A GET (any safe method) is waited for whatever happens: a change that runs
/// to its end may need it, and a call that changes nothing is dropped whole
/// once cancelled. Any other request, a search sent as a POST among them, is
/// given up as soon as a stop is requested ([`interrupt`]), with no wait if it
/// already has been.
async fn wait_to_resend(
    method: &Method,
    status: u16,
    delay: Duration,
    notice: &str,
) -> Result<(), NotResent> {
    if method.is_safe() {
        safe_eprintln!("{notice}");
        tokio::time::sleep(delay).await;
        return Ok(());
    }
    if interrupt::requested() {
        return Err(NotResent { status });
    }
    safe_eprintln!("{notice}");
    // `biased`, so that a stop requested as the wait ends still wins.
    tokio::select! {
        biased;
        () = interrupt::until_requested() => Err(NotResent { status }),
        () = tokio::time::sleep(delay) => Ok(()),
    }
}

/// A [`Response`] made from the parts of one whose body was already read, so
/// that the caller reads `body` exactly as it would have read the original.
fn rebuild_response(
    status: reqwest::StatusCode,
    version: reqwest::Version,
    url: reqwest::Url,
    headers: &HeaderMap,
    body: impl Into<reqwest::Body>,
) -> Response {
    let mut builder = http::Response::builder()
        .status(status)
        .version(version)
        .url(url);
    if let Some(header_map) = builder.headers_mut() {
        header_map.extend(
            headers
                .iter()
                .map(|(name, value)| (name.clone(), value.clone())),
        );
    }
    // Rebuilding from status/version/headers/url the HTTP library already
    // parsed successfully out of a real response cannot fail.
    #[allow(clippy::expect_used)]
    let rebuilt = builder
        .body(body)
        .expect("rebuilding a response from its own already-valid parts cannot fail");
    Response::from(rebuilt)
}

/// How long to wait before retry `attempt` (0-based), or, when `Retry-After`
/// asks for longer than `limit`, `Err((requested, limit))`.
///
/// Consults, in order: `Retry-After` (seconds), then `X-RateLimit-Reset` (an
/// RFC 3339 timestamp, waited for until `now` reaches it), then exponential
/// backoff (`DEFAULT_RETRY_DELAY_SECS ^ (attempt + 1)` seconds times
/// `jitter`). A wait the server asked for is used as given; only the computed
/// backoff is jittered. Only `Retry-After` can exceed `limit`: the time to
/// `X-RateLimit-Reset` depends on the local clock, which may be wrong, and
/// the backoff is ours, so both are cut to `limit` instead. Pure, so the
/// clock and the random factor are the caller's.
fn retry_wait(
    headers: &HeaderMap,
    attempt: u32,
    now: jiff::Timestamp,
    jitter: f64,
    limit: Duration,
) -> Result<Duration, (Duration, Duration)> {
    if let Some(requested) = retry_after(headers) {
        return if requested > limit {
            Err((requested, limit))
        } else {
            Ok(requested)
        };
    }
    if let Some(until_reset) = rate_limit_reset(headers, now) {
        return Ok(until_reset.min(limit));
    }
    let backoff = DEFAULT_RETRY_DELAY_SECS.saturating_pow(attempt + 1) as f64 * jitter;
    Ok(Duration::try_from_secs_f64(backoff).map_or(limit, |delay| delay.min(limit)))
}

/// `Retry-After` as a whole number of seconds, if it is one. The HTTP-date
/// form is not read: Atlassian sends seconds.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    header_str(headers, "Retry-After")
        .and_then(|value| value.trim().parse::<u64>().ok())
        .map(Duration::from_secs)
}

/// The time until `X-RateLimit-Reset`, an RFC 3339 timestamp such as
/// `2025-10-08T15:00:00Z`. Anything else, including a number or a time that
/// has already passed, is ignored.
fn rate_limit_reset(headers: &HeaderMap, now: jiff::Timestamp) -> Option<Duration> {
    let reset = header_str(headers, "X-RateLimit-Reset")?
        .trim()
        .parse::<jiff::Timestamp>()
        .ok()?;
    Duration::try_from(reset.duration_since(now))
        .ok()
        .filter(|wait| !wait.is_zero())
}

/// The stderr notice printed before waiting to retry. `attempt` is the
/// 0-based retry count the loop keeps; the notice shows it 1-based.
fn retry_notice(status: reqwest::StatusCode, delay: Duration, attempt: u32) -> String {
    let attempt_number = attempt + 1;
    let reason = match status.as_u16() {
        429 => "Rate limited",
        _ => status.canonical_reason().unwrap_or("Server error"),
    };
    let status = status.as_u16();
    // Tenths of a second: a jittered backoff is rarely a whole number.
    let tenths = (delay.as_millis() + 50) / 100;
    let seconds = if tenths.is_multiple_of(10) {
        format!("{}", tenths / 10)
    } else {
        format!("{}.{}", tenths / 10, tenths % 10)
    };
    format!("{reason} ({status}). Retrying in {seconds}s (attempt {attempt_number})...")
}

/// A header's value as text, if present and visible ASCII.
fn header_str<'h>(headers: &'h HeaderMap, name: &str) -> Option<&'h str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;
    use crate::atlassian::interrupt::test_support::cancelled;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio_util::sync::CancellationToken;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    // ── duration_from_secs ───────────────────────────────────────────────

    #[test]
    fn duration_from_secs_parses_valid_override() {
        assert_eq!(
            duration_from_secs(Some("45".to_string()), DEFAULT_CONNECT_TIMEOUT),
            Duration::from_secs(45)
        );
    }

    #[test]
    fn duration_from_secs_falls_back_for_absent_zero_or_garbage() {
        for raw in [
            None,
            Some(String::new()),
            Some("0".to_string()),
            Some("abc".to_string()),
            Some("-5".to_string()),
        ] {
            assert_eq!(
                duration_from_secs(raw.clone(), DEFAULT_READ_TIMEOUT),
                DEFAULT_READ_TIMEOUT,
                "expected default for {raw:?}"
            );
        }
    }

    #[test]
    fn connect_and_read_timeouts_default_to_documented_values_when_unset() {
        // Both resolvers read through `settings::get_env_var`, which also
        // consults `settings.json` — so this only pins the *default*
        // behaviour, not full isolation from the process environment (no
        // per-module env mutex, per STYLE-0028); it's the fixed 10s/120s
        // values themselves that matter here, not the env-reading path.
        assert_eq!(DEFAULT_CONNECT_TIMEOUT, Duration::from_secs(10));
        assert_eq!(DEFAULT_READ_TIMEOUT, Duration::from_secs(120));
    }

    // ── the retry loop ───────────────────────────────────────────────────

    /// Mounts `first` for the first request to GET-or-`verb` `/x` and 200 for
    /// the rest.
    async fn once_then_ok(verb: &str, first: ResponseTemplate) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(method(verb))
            .and(path("/x"))
            .respond_with(first)
            .up_to_n_times(1)
            .with_priority(1)
            .mount(&server)
            .await;
        Mock::given(method(verb))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(200))
            .with_priority(2)
            .mount(&server)
            .await;
        server
    }

    async fn requests(server: &MockServer) -> usize {
        server.received_requests().await.unwrap().len()
    }

    #[tokio::test]
    async fn retries_429_then_succeeds_and_logs_each_attempt() {
        let server = once_then_ok(
            "GET",
            ResponseTemplate::new(429).append_header("Retry-After", "0"),
        )
        .await;

        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let calls = AtomicUsize::new(0);
        let resp = send_with_retry(
            || client.get(&url),
            Capture::default(),
            |_a| {
                calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        // Logged both the 429 attempt and the successful retry.
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn returns_429_after_max_retries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let calls = AtomicUsize::new(0);
        let resp = send_with_retry(
            || client.get(&url),
            Capture::default(),
            |_a| {
                calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await
        .unwrap();
        assert_eq!(resp.status().as_u16(), 429);
        assert_eq!(calls.load(Ordering::SeqCst), (MAX_RETRIES + 1) as usize);
    }

    #[tokio::test]
    async fn a_post_is_retried_on_429() {
        let server = once_then_ok(
            "POST",
            ResponseTemplate::new(429).append_header("Retry-After", "0"),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(|| client.post(&url).body("b"), Capture::default(), |_a| {})
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(requests(&server).await, 2);
    }

    /// rust-works/jiraiya#624: once its call is cancelled, a write is not
    /// sent again, and no wait is started for it.
    #[tokio::test]
    async fn a_write_already_cancelled_is_not_sent_again() {
        for (verb, status) in [
            ("POST", 429),
            ("PUT", 429),
            ("PATCH", 429),
            ("DELETE", 429),
            ("PUT", 503),
        ] {
            let server = once_then_ok(
                verb,
                ResponseTemplate::new(status).append_header("Retry-After", "45"),
            )
            .await;
            let client = reqwest::Client::new();
            let url = format!("{}/x", server.uri());
            let method = Method::from_bytes(verb.as_bytes()).unwrap();
            let error = interrupt::scope(
                cancelled(),
                send_with_retry(
                    || client.request(method.clone(), &url),
                    Capture::default(),
                    |_a| {},
                ),
            )
            .await
            .unwrap_err();
            let wanted = RetryError::NotResent(NotResent { status });
            assert_eq!(format!("{error:?}"), format!("{wanted:?}"), "{verb}");
            assert_eq!(requests(&server).await, 1, "{verb}");
        }
    }

    /// rust-works/jiraiya#624: a cancel during the wait ends it, and the
    /// write is not sent again.
    #[tokio::test]
    async fn a_write_cancelled_during_the_wait_gives_it_up() {
        let server = once_then_ok(
            "POST",
            ResponseTemplate::new(429).append_header("Retry-After", "45"),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let token = CancellationToken::new();
        let answered = tokio::sync::Notify::new();
        // With bodies captured, the attempt is logged once its body is read,
        // and the wait starts with nothing awaited in between.
        let sending = interrupt::scope(
            token.clone(),
            send_with_retry(
                || client.post(&url),
                Capture { bodies: true },
                |_a| answered.notify_one(),
            ),
        );
        let started = Instant::now();
        let (result, ()) = tokio::join!(sending, async {
            answered.notified().await;
            token.cancel();
        });
        let wanted = RetryError::NotResent(NotResent { status: 429 });
        assert_eq!(format!("{:?}", result.unwrap_err()), format!("{wanted:?}"));
        assert!(started.elapsed() < Duration::from_secs(45));
        assert_eq!(requests(&server).await, 1);
    }

    /// rust-works/jiraiya#624: a cancel that arrives while the request is
    /// built for its retry, after the wait, still stops it.
    #[tokio::test]
    async fn a_write_cancelled_while_it_is_built_again_is_not_sent() {
        let server = once_then_ok(
            "POST",
            ResponseTemplate::new(429).append_header("Retry-After", "0"),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let token = CancellationToken::new();
        let built = AtomicUsize::new(0);
        let sending = send_with_retry_rebuilt(
            || {
                if built.fetch_add(1, Ordering::SeqCst) == 1 {
                    token.cancel();
                }
                std::future::ready(Ok(client.post(&url)))
            },
            Capture::default(),
            |_a| {},
        );
        let error = interrupt::scope(token.clone(), sending).await.unwrap_err();
        let wanted = RetryError::NotResent(NotResent { status: 429 });
        assert_eq!(format!("{error:?}"), format!("{wanted:?}"));
        assert_eq!(requests(&server).await, 1);
    }

    /// A change that runs to its end may still need a read, so a cancel
    /// leaves a read's retries as they are (rust-works/jiraiya#624).
    #[tokio::test]
    async fn a_cancelled_read_is_still_retried() {
        let server = once_then_ok(
            "GET",
            ResponseTemplate::new(429).append_header("Retry-After", "0"),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let response = interrupt::scope(
            cancelled(),
            send_with_retry(|| client.get(&url), Capture::default(), |_a| {}),
        )
        .await
        .unwrap();
        assert_eq!(response.status().as_u16(), 200);
        assert_eq!(requests(&server).await, 2);
    }

    #[test]
    fn a_request_not_sent_again_names_the_status_and_why() {
        assert_eq!(
            NotResent { status: 429 }.to_string(),
            "HTTP 429: the request was cancelled, so jiraiya did not send it again"
        );
    }

    /// The paused clock jumps over the wait, so the test checks the virtual
    /// time that passed instead of sleeping. A plain client has no timeouts
    /// for the jump to trip.
    #[tokio::test(start_paused = true)]
    async fn an_idempotent_request_waits_out_a_503_with_retry_after() {
        for verb in ["GET", "PUT", "DELETE"] {
            let server = once_then_ok(
                verb,
                ResponseTemplate::new(503).append_header("Retry-After", "30"),
            )
            .await;
            let client = reqwest::Client::new();
            let url = format!("{}/x", server.uri());
            let method = Method::from_bytes(verb.as_bytes()).unwrap();
            let started = tokio::time::Instant::now();
            let resp = send_with_retry(
                || client.request(method.clone(), &url),
                Capture::default(),
                |_a| {},
            )
            .await
            .unwrap();
            assert_eq!(resp.status().as_u16(), 200, "{verb}");
            assert_eq!(requests(&server).await, 2, "{verb}");
            assert!(started.elapsed() >= Duration::from_secs(30), "{verb}");
        }
    }

    #[tokio::test]
    async fn a_read_is_retried_on_a_gateway_error_with_retry_after() {
        for status in [502, 504] {
            let server = once_then_ok(
                "GET",
                ResponseTemplate::new(status).append_header("Retry-After", "0"),
            )
            .await;
            let client = reqwest::Client::new();
            let url = format!("{}/x", server.uri());
            let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
                .await
                .unwrap();
            assert_eq!(resp.status().as_u16(), 200, "{status}");
            assert_eq!(requests(&server).await, 2, "{status}");
        }
    }

    #[tokio::test]
    async fn a_5xx_is_not_retried_for_a_post_a_gateway_error_on_a_write_or_without_retry_after() {
        for (verb, response) in [
            (
                "POST",
                ResponseTemplate::new(503).append_header("Retry-After", "0"),
            ),
            (
                "PUT",
                ResponseTemplate::new(504).append_header("Retry-After", "0"),
            ),
            (
                "DELETE",
                ResponseTemplate::new(502).append_header("Retry-After", "0"),
            ),
            ("GET", ResponseTemplate::new(503)),
            (
                "GET",
                ResponseTemplate::new(500).append_header("Retry-After", "0"),
            ),
        ] {
            let server = once_then_ok(verb, response).await;
            let client = reqwest::Client::new();
            let url = format!("{}/x", server.uri());
            let method = Method::from_bytes(verb.as_bytes()).unwrap();
            let resp = send_with_retry(
                || client.request(method.clone(), &url),
                Capture::default(),
                |_a| {},
            )
            .await
            .unwrap();
            assert!(resp.status().is_server_error(), "{verb}");
            assert_eq!(requests(&server).await, 1, "{verb}");
        }
    }

    /// The limit can be overridden in `settings.json`, so the test asks for
    /// one second more than whatever it is.
    #[tokio::test(start_paused = true)]
    async fn a_rate_limit_asking_for_longer_than_the_limit_fails_at_once() {
        let limit = max_retry_wait();
        let asked = limit.as_secs() + 1;
        let server = once_then_ok(
            "GET",
            ResponseTemplate::new(429).append_header("Retry-After", asked.to_string()),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let error = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap_err();
        // `RetryError` holds errors that cannot be compared, so compare the
        // debug forms rather than adding a branch no passing run takes.
        let wanted = RetryError::WaitTooLong(WaitTooLong {
            status: 429,
            requested: Duration::from_secs(asked),
            limit,
        });
        assert_eq!(format!("{error:?}"), format!("{wanted:?}"));
        assert_eq!(requests(&server).await, 1);
    }

    #[test]
    fn wait_too_long_names_the_status_the_wait_and_the_limit() {
        let wait = WaitTooLong {
            status: 429,
            requested: Duration::from_hours(24),
            limit: DEFAULT_MAX_RETRY_WAIT,
        };
        assert_eq!(
            wait.to_string(),
            "HTTP 429: the server asked to wait 86400s before retrying, longer than the 60s \
             limit. Try again later, or raise JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS"
        );
    }

    /// A 5xx asking for too long a wait is returned as it came, so the
    /// caller's diagnosis of the response (such as a site that is not there)
    /// still applies.
    #[tokio::test(start_paused = true)]
    async fn an_unavailable_server_asking_for_longer_than_the_limit_is_returned() {
        let asked = max_retry_wait().as_secs() + 1;
        let server = once_then_ok(
            "GET",
            ResponseTemplate::new(503)
                .append_header("Retry-After", asked.to_string())
                .set_body_string("Site temporarily unavailable"),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 503);
        assert_eq!(resp.text().await.unwrap(), "Site temporarily unavailable");
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn honours_an_x_ratelimit_reset_timestamp() {
        let reset = jiff::Timestamp::now() + jiff::SignedDuration::from_secs(20);
        let server = once_then_ok(
            "GET",
            ResponseTemplate::new(429).append_header("X-RateLimit-Reset", reset.to_string()),
        )
        .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let started = tokio::time::Instant::now();
        let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        // Up to 20 s (the wall clock moved a little before the wait began),
        // more than the 2.6 s the longest first backoff could be.
        assert!(started.elapsed() >= Duration::from_secs(15));
    }

    #[tokio::test]
    async fn does_not_retry_non_429() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(500))
            .expect(1)
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 500);
    }

    #[tokio::test]
    async fn transport_error_is_returned_without_retry() {
        // Port 1 refuses immediately; the send fails at the transport layer.
        let client = reqwest::Client::builder()
            .timeout(Duration::from_millis(200))
            .build()
            .unwrap();
        let url = "http://127.0.0.1:1/x".to_string();
        let calls = AtomicUsize::new(0);
        let result = send_with_retry(
            || client.get(&url),
            Capture::default(),
            |_a| {
                calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert!(matches!(result, Err(RetryError::Send(_))), "{result:?}");
        // A transport error is not retried.
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn a_request_that_cannot_be_built_is_logged_and_not_retried() {
        let client = reqwest::Client::new();
        let calls = AtomicUsize::new(0);
        let result = send_with_retry(
            || client.get("not a url"),
            Capture::default(),
            |_a| {
                calls.fetch_add(1, Ordering::SeqCst);
            },
        )
        .await;
        assert!(matches!(result, Err(RetryError::Send(_))), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn preserves_headers_and_body_through_reconstruction_on_give_up() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(
                ResponseTemplate::new(429)
                    .append_header("Retry-After", "0")
                    .append_header("X-RateLimit-Remaining", "0")
                    .set_body_string("too many requests"),
            )
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 429);
        assert_eq!(resp.headers().get("X-RateLimit-Remaining").unwrap(), "0");
        let body = resp.text().await.unwrap();
        assert_eq!(body, "too many requests");
    }

    #[tokio::test]
    async fn preserves_body_on_first_attempt_give_up() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/x"))
            .respond_with(ResponseTemplate::new(403).set_body_string("insufficientPermissions"))
            .expect(1)
            .mount(&server)
            .await;

        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let resp = send_with_retry(|| client.get(&url), Capture::default(), |_a| {})
            .await
            .unwrap();
        let body = resp.text().await.unwrap();
        assert_eq!(body, "insufficientPermissions");
    }

    // ── is_transient ─────────────────────────────────────────────────────

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(*name, value.parse().unwrap());
        }
        map
    }

    #[test]
    fn a_429_is_transient_for_every_method() {
        for method in [Method::GET, Method::POST, Method::PUT, Method::DELETE] {
            assert!(
                is_transient(&method, 429, &HeaderMap::new(), b""),
                "{method}"
            );
        }
    }

    #[test]
    fn a_5xx_is_transient_only_with_retry_after_and_a_method_safe_to_repeat() {
        let after = headers(&[("Retry-After", "5")]);
        let none = HeaderMap::new();
        for method in [Method::GET, Method::HEAD, Method::PUT, Method::DELETE] {
            assert!(is_transient(&method, 503, &after, b""), "{method}");
            assert!(!is_transient(&method, 503, &none, b""), "{method}");
        }
        for status in [502, 504] {
            for method in [Method::GET, Method::HEAD, Method::OPTIONS] {
                assert!(
                    is_transient(&method, status, &after, b""),
                    "{method} {status}"
                );
                assert!(
                    !is_transient(&method, status, &none, b""),
                    "{method} {status}"
                );
            }
            for method in [Method::PUT, Method::DELETE] {
                assert!(
                    !is_transient(&method, status, &after, b""),
                    "{method} {status}"
                );
            }
        }
        for status in [502, 503, 504] {
            assert!(
                !is_transient(&Method::POST, status, &after, b""),
                "{status}"
            );
            assert!(
                !is_transient(&Method::PATCH, status, &after, b""),
                "{status}"
            );
        }
        let date = headers(&[("Retry-After", "Wed, 21 Oct 2015 07:28:00 GMT")]);
        assert!(!is_transient(&Method::GET, 503, &date, b""));
        for status in [400, 401, 403, 404, 500, 501] {
            assert!(!is_transient(&Method::GET, status, &after, b""), "{status}");
        }
    }

    // ── retry_wait ───────────────────────────────────────────────────────

    fn now() -> jiff::Timestamp {
        "2025-10-08T14:59:30Z".parse().unwrap()
    }

    const LIMIT: Duration = DEFAULT_MAX_RETRY_WAIT;

    #[test]
    fn retry_after_is_waited_as_given_up_to_the_limit() {
        let wait =
            |value: &str| retry_wait(&headers(&[("Retry-After", value)]), 2, now(), 1.3, LIMIT);
        assert_eq!(wait("0"), Ok(Duration::ZERO));
        assert_eq!(wait(" 7 "), Ok(Duration::from_secs(7)));
        assert_eq!(wait("60"), Ok(LIMIT));
        assert_eq!(wait("61"), Err((Duration::from_secs(61), LIMIT)));
        assert_eq!(wait("86400"), Err((Duration::from_hours(24), LIMIT)));
    }

    #[test]
    fn retry_after_comes_before_x_ratelimit_reset() {
        let both = headers(&[
            ("Retry-After", "3"),
            ("X-RateLimit-Reset", "2025-10-08T15:00:00Z"),
        ]);
        assert_eq!(
            retry_wait(&both, 0, now(), 1.0, LIMIT),
            Ok(Duration::from_secs(3))
        );
    }

    #[test]
    fn x_ratelimit_reset_is_a_timestamp_waited_for_and_cut_to_the_limit() {
        let wait = |value: &str| {
            retry_wait(
                &headers(&[("X-RateLimit-Reset", value)]),
                0,
                now(),
                1.0,
                LIMIT,
            )
        };
        assert_eq!(wait("2025-10-08T15:00:00Z"), Ok(Duration::from_secs(30)));
        assert_eq!(
            wait("2025-10-08T15:00:00.250+00:00"),
            Ok(Duration::from_millis(30_250))
        );
        // Measured on the local clock, which may be wrong: cut, not refused.
        assert_eq!(wait("2025-10-08T15:05:00Z"), Ok(LIMIT));
    }

    #[test]
    fn x_ratelimit_reset_that_is_not_a_future_timestamp_falls_back_to_backoff() {
        // Backoff for the first retry with no jitter: 2 s.
        let backoff = Ok(Duration::from_secs(2));
        for value in [
            "0",
            "30",
            "1759935600",
            "soon",
            "2025-10-08T14:59:30Z",
            "2025-10-08T14:00:00Z",
        ] {
            let map = headers(&[("X-RateLimit-Reset", value)]);
            assert_eq!(retry_wait(&map, 0, now(), 1.0, LIMIT), backoff, "{value}");
        }
    }

    #[test]
    fn backoff_doubles_per_attempt_and_is_jittered() {
        let none = HeaderMap::new();
        let wait = |attempt, jitter| retry_wait(&none, attempt, now(), jitter, LIMIT).unwrap();
        assert_eq!(wait(0, 1.0), Duration::from_secs(2));
        assert_eq!(wait(1, 1.0), Duration::from_secs(4));
        assert_eq!(wait(2, 1.0), Duration::from_secs(8));
        assert_eq!(wait(0, 0.7), Duration::from_millis(1400));
        assert_eq!(wait(2, 1.3), Duration::from_millis(10_400));
    }

    #[test]
    fn backoff_is_clamped_to_the_limit_rather_than_refused() {
        let limit = Duration::from_secs(3);
        assert_eq!(
            retry_wait(&HeaderMap::new(), 2, now(), 1.3, limit),
            Ok(limit)
        );
    }

    #[test]
    fn jitter_stays_within_atlassians_range() {
        for _ in 0..1000 {
            let factor: f64 = rand::random_range(JITTER);
            assert!((0.7..=1.3).contains(&factor), "{factor}");
        }
    }

    #[test]
    fn the_retry_wait_limit_defaults_to_a_minute() {
        assert_eq!(DEFAULT_MAX_RETRY_WAIT, Duration::from_secs(60));
        assert_eq!(MAX_RETRY_WAIT_ENV_VAR, "JIRAIYA_HTTP_MAX_RETRY_WAIT_SECS");
    }

    // ── retry_notice ─────────────────────────────────────────────────────

    #[test]
    fn retry_notice_names_the_reason_the_delay_and_the_attempt_counted_from_one() {
        let status = |code| reqwest::StatusCode::from_u16(code).unwrap();
        assert_eq!(
            retry_notice(status(429), Duration::from_secs(4), 1),
            "Rate limited (429). Retrying in 4s (attempt 2)..."
        );
        assert_eq!(
            retry_notice(status(503), Duration::from_millis(2_640), 0),
            "Service Unavailable (503). Retrying in 2.6s (attempt 1)..."
        );
        assert_eq!(
            retry_notice(status(504), Duration::from_millis(9_970), 2),
            "Gateway Timeout (504). Retrying in 10s (attempt 3)..."
        );
    }

    // ── what the log is shown (rust-works/jiraiya#150) ─────────────────────────────────────

    /// What one attempt showed the log, owned so a test can keep it.
    #[derive(Debug, Default, Clone, PartialEq)]
    struct Seen {
        status: Option<u16>,
        error: bool,
        request_header: Option<String>,
        request_body: Option<String>,
        response_header: Option<String>,
        response_body: Option<Vec<u8>>,
    }

    impl Seen {
        fn of(attempt: &Attempt<'_>) -> Self {
            let header = |headers: Option<&HeaderMap>, name: &str| {
                headers
                    .and_then(|headers| header_str(headers, name))
                    .map(str::to_string)
            };
            Self {
                status: attempt.status,
                error: attempt.error.is_some(),
                request_header: header(attempt.request_headers, "x-sent"),
                request_body: attempt.request_body.map(|body| match body {
                    SentBody::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
                    SentBody::Streamed => "(streamed)".to_string(),
                }),
                response_header: header(attempt.response_headers, "x-answer"),
                response_body: attempt.response_body.map(<[u8]>::to_vec),
            }
        }
    }

    /// A server answering `/x` with `status`, a header and a body.
    async fn answering(status: u16) -> MockServer {
        let server = MockServer::start().await;
        Mock::given(path("/x"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("x-answer", "yes")
                    .set_body_string("answer"),
            )
            .mount(&server)
            .await;
        server
    }

    #[tokio::test]
    async fn captured_bodies_reach_the_log_and_the_caller_still_reads_the_body() {
        let server = answering(200).await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let seen = std::sync::Mutex::new(Vec::new());
        let resp = send_with_retry(
            || client.post(&url).header("x-sent", "1").body("question"),
            Capture { bodies: true },
            |attempt| seen.lock().unwrap().push(Seen::of(attempt)),
        )
        .await
        .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(resp.headers()["x-answer"], "yes");
        assert_eq!(resp.text().await.unwrap(), "answer");
        assert_eq!(
            seen.into_inner().unwrap(),
            [Seen {
                status: Some(200),
                error: false,
                request_header: Some("1".to_string()),
                request_body: Some("question".to_string()),
                response_header: Some("yes".to_string()),
                response_body: Some(b"answer".to_vec()),
            }]
        );
    }

    #[tokio::test]
    async fn without_capture_the_log_sees_headers_but_no_bodies() {
        for status in [200, 404] {
            let server = answering(status).await;
            let client = reqwest::Client::new();
            let url = format!("{}/x", server.uri());
            let seen = std::sync::Mutex::new(Vec::new());
            let resp = send_with_retry(
                || client.post(&url).header("x-sent", "1").body("question"),
                Capture::default(),
                |attempt| seen.lock().unwrap().push(Seen::of(attempt)),
            )
            .await
            .unwrap();
            assert_eq!(resp.text().await.unwrap(), "answer");
            assert_eq!(
                seen.into_inner().unwrap(),
                [Seen {
                    status: Some(status),
                    request_header: Some("1".to_string()),
                    response_header: Some("yes".to_string()),
                    ..Seen::default()
                }],
                "{status}"
            );
        }
    }

    #[tokio::test]
    async fn a_streamed_request_body_is_shown_as_streamed() {
        let server = answering(201).await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let seen = std::sync::Mutex::new(Vec::new());
        send_with_retry_rebuilt(
            || async {
                let chunks: Vec<Result<&'static [u8], std::io::Error>> = vec![Ok(b"part")];
                Ok(client
                    .post(&url)
                    .body(reqwest::Body::wrap_stream(futures::stream::iter(chunks))))
            },
            Capture { bodies: true },
            |attempt| seen.lock().unwrap().push(Seen::of(attempt)),
        )
        .await
        .unwrap();
        let seen = seen.into_inner().unwrap();
        assert_eq!(seen.len(), 1);
        assert_eq!(seen[0].request_body.as_deref(), Some("(streamed)"));
        assert_eq!(seen[0].response_body.as_deref(), Some(&b"answer"[..]));
    }

    /// A body cut short after its headers is a read error, which is returned,
    /// and logged with the status that came before it when bodies are
    /// captured.
    ///
    /// The server is one-shot: it accepts a single connection. It is awaited
    /// only once it has finished, because a client that never reached the
    /// listener (as when the machine runs out of local ports) would leave it
    /// waiting forever for an accept that never comes
    /// (rust-works/jiraiya#435). The whole test is bounded too, so any other
    /// stall fails it rather than hanging it.
    #[tokio::test]
    async fn a_body_that_fails_to_read_is_logged_with_its_status() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        let test = async {
            for (status, capture) in [(200, true), (404, false)] {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let url = format!("http://{}/x", listener.local_addr().unwrap());
                let server = tokio::spawn(async move {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = [0u8; 1024];
                    let _ = socket.read(&mut request).await.unwrap();
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 100\r\n\r\nshort");
                    socket.write_all(head.as_bytes()).await.unwrap();
                });
                let client = reqwest::Client::new();
                let seen = std::sync::Mutex::new(Vec::new());
                let result = send_with_retry(
                    || client.get(&url),
                    Capture { bodies: capture },
                    |attempt| seen.lock().unwrap().push(Seen::of(attempt)),
                )
                .await;
                // The body ends only when the server closes the connection,
                // which is the end of its task, so a client that read it has
                // let the server finish. A server that panicked has finished
                // too, and is awaited here to report its panic.
                assert!(
                    server.is_finished(),
                    "the client never reached the server: {result:?}"
                );
                server.await.unwrap();
                assert!(
                    matches!(&result, Err(RetryError::Read { status: read, .. }) if *read == status),
                    "{result:?}"
                );
                let seen = seen.into_inner().unwrap();
                assert_eq!(seen.len(), 1, "{seen:?}");
                assert_eq!(seen[0].status, Some(status));
                // Without capture the attempt was logged before the body was
                // read, so only a captured read shows the error.
                assert_eq!(seen[0].error, capture);
                assert_eq!(seen[0].response_body, None);
            }
        };
        tokio::time::timeout(Duration::from_secs(30), test)
            .await
            .expect("the test timed out");
    }

    // ── an abandoned attempt (rust-works/jiraiya#583) ───────────────────

    /// What one attempt showed the log: its status and its error's text.
    fn status_and_error(attempt: &Attempt<'_>) -> (Option<u16>, Option<String>) {
        (attempt.status, attempt.error.map(|error| error.to_string()))
    }

    #[tokio::test]
    async fn an_attempt_dropped_before_its_response_is_logged_as_abandoned() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(120)))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let seen = std::sync::Mutex::new(Vec::new());
        let sending = send_with_retry(
            || client.get(server.uri()).header("x-sent", "yes"),
            Capture::default(),
            |attempt| {
                let header = attempt
                    .request_headers
                    .and_then(|headers| header_str(headers, "x-sent"))
                    .map(str::to_string);
                seen.lock()
                    .unwrap()
                    .push((status_and_error(attempt), header));
            },
        );
        // The timeout polls the request before it looks at the time.
        let dropped = tokio::time::timeout(Duration::from_millis(50), sending).await;
        assert!(dropped.is_err(), "{dropped:?}");
        assert_eq!(
            seen.into_inner().unwrap(),
            [((None, Some(ABANDONED.to_string())), Some("yes".to_string()))]
        );
    }

    /// With bodies captured, an attempt is not logged until its body is read,
    /// so one dropped meanwhile is abandoned, with its status. Without, it was
    /// logged when its headers arrived, and is not logged again.
    #[tokio::test]
    async fn an_attempt_dropped_while_its_body_is_read_is_logged_once() {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};

        for (status, capture, error) in [(200, true, Some(ABANDONED)), (404, false, None)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/x", listener.local_addr().unwrap());
            // Sends part of each body and holds the connection open.
            let server = tokio::spawn(async move {
                loop {
                    let (mut socket, _) = listener.accept().await.unwrap();
                    let mut request = [0u8; 1024];
                    let _ = socket.read(&mut request).await.unwrap();
                    let head = format!("HTTP/1.1 {status} X\r\ncontent-length: 100\r\n\r\nshort");
                    socket.write_all(head.as_bytes()).await.unwrap();
                    tokio::spawn(async move {
                        let _open = socket;
                        std::future::pending::<()>().await;
                    });
                }
            });
            let client = reqwest::Client::new();
            // How long it takes the headers to arrive is not observable, so
            // the request is given longer until it has had them.
            let mut wait = Duration::from_millis(100);
            loop {
                let seen = std::sync::Mutex::new(Vec::new());
                let sending = send_with_retry(
                    || client.get(&url),
                    Capture { bodies: capture },
                    |attempt| seen.lock().unwrap().push(status_and_error(attempt)),
                );
                let dropped = tokio::time::timeout(wait, sending).await;
                assert!(dropped.is_err(), "{dropped:?}");
                let seen = seen.into_inner().unwrap();
                assert_eq!(seen.len(), 1, "{seen:?}");
                if seen[0].0.is_some() {
                    assert_eq!(seen[0], (Some(status), error.map(str::to_string)));
                    break;
                }
                wait *= 2;
                assert!(wait < Duration::from_secs(60), "no headers arrived");
            }
            server.abort();
        }
    }

    #[tokio::test]
    async fn a_request_dropped_while_it_waits_to_retry_is_logged_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "30"))
            .mount(&server)
            .await;
        for bodies in [false, true] {
            let client = reqwest::Client::new();
            let seen = std::sync::Mutex::new(Vec::new());
            let logged = tokio::sync::Notify::new();
            let sending = send_with_retry(
                || client.get(server.uri()),
                Capture { bodies },
                |attempt| {
                    seen.lock().unwrap().push(status_and_error(attempt));
                    logged.notify_one();
                },
            );
            // Dropped once the answer is logged, which is as the wait starts.
            tokio::select! {
                biased;
                result = sending => panic!("finished first: {result:?}"),
                () = logged.notified() => {}
            }
            assert_eq!(seen.into_inner().unwrap(), [(Some(429), None)]);
        }
    }

    // ── a form that cannot be built (rust-works/jiraiya#239) ────────────────────

    /// How [`unreadable_file`] reads in the log: its context, then its cause.
    const UNREADABLE: &str = "Failed to open /no/such/file: entity not found";

    /// A build error, with the context a form builder adds over the OS error.
    fn unreadable_file() -> anyhow::Error {
        anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::NotFound))
            .context("Failed to open /no/such/file")
    }

    #[tokio::test]
    async fn a_form_that_cannot_be_built_is_logged_with_its_error_and_not_sent() {
        let server = answering(201).await;
        let seen = std::sync::Mutex::new(Vec::new());
        let result = send_with_retry_rebuilt(
            || async { Err::<RequestBuilder, _>(unreadable_file()) },
            Capture { bodies: true },
            |attempt| {
                assert!(attempt.request_headers.is_none());
                assert!(attempt.request_body.is_none());
                assert!(attempt.response_headers.is_none());
                assert!(attempt.response_body.is_none());
                seen.lock().unwrap().push(status_and_error(attempt));
            },
        )
        .await;
        assert!(
            matches!(&result, Err(RetryError::Build(error)) if format!("{error:#}") == UNREADABLE),
            "{result:?}"
        );
        assert_eq!(
            seen.into_inner().unwrap(),
            [(None, Some(UNREADABLE.to_string()))]
        );
        assert_eq!(requests(&server).await, 0);
    }

    #[tokio::test]
    async fn a_retry_whose_form_cannot_be_built_is_logged_after_the_attempt_before_it() {
        let server = MockServer::start().await;
        Mock::given(path("/x"))
            .respond_with(ResponseTemplate::new(429).append_header("Retry-After", "0"))
            .mount(&server)
            .await;
        let client = reqwest::Client::new();
        let url = format!("{}/x", server.uri());
        let builds = AtomicUsize::new(0);
        let seen = std::sync::Mutex::new(Vec::new());
        let result = send_with_retry_rebuilt(
            || {
                let first = builds.fetch_add(1, Ordering::SeqCst) == 0;
                let request = client.post(&url);
                async move {
                    if first {
                        Ok(request)
                    } else {
                        Err(unreadable_file())
                    }
                }
            },
            Capture::default(),
            |attempt| seen.lock().unwrap().push(status_and_error(attempt)),
        )
        .await;
        assert!(matches!(result, Err(RetryError::Build(_))), "{result:?}");
        assert_eq!(
            seen.into_inner().unwrap(),
            [(Some(429), None), (None, Some(UNREADABLE.to_string())),]
        );
        assert_eq!(requests(&server).await, 1);
    }

    #[tokio::test]
    async fn a_send_error_reads_as_reqwest_wrote_it() {
        // A port that was just free, so nothing is listening on it.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x", listener.local_addr().unwrap());
        drop(listener);
        let error = reqwest::Client::new().get(&url).send().await.unwrap_err();
        assert!(error.is_connect(), "{error:?}");
        assert_eq!(AttemptError::Send(&error).to_string(), error.to_string());
    }
}
