//! The loopback listener that receives the authorization redirect.
//!
//! The browser is sent back to `http://localhost:<port>/callback?code=...&state=...`
//! once the user has consented. This listens for that one request, and takes
//! care that nothing else can be mistaken for it:
//!
//! - it binds the loopback addresses only, so nothing off the machine can reach
//!   it: `127.0.0.1`, and `[::1]` on the same port, because `localhost` may
//!   resolve to either (a machine without an IPv6 loopback simply has one
//!   listener; one that has it, with the port taken there, is refused, since
//!   the redirect could reach whoever holds it);
//! - it answers only `GET /callback` with a `Host` of `localhost`, `127.0.0.1`
//!   or `[::1]` and its own port, which is what a browser sends and a page
//!   that rebinds a name to loopback does not;
//! - the `state` must be the one this login made, compared in constant time:
//!   a request with another is answered and ignored, and the wait goes on, so
//!   a stray or hostile request cannot end the login;
//! - the first request that passes ends the wait, so a code is taken once.
//!
//! A request whose headers are too large to read is answered with a page that
//! says so, and the wait goes on.
//!
//! The reply is a fixed page that echoes nothing from the request, with headers
//! that stop it being cached, sniffed or framed. Each connection is handled on
//! its own, so a browser's idle speculative connection does not delay the real
//! one.

use std::io;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, Result};
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;

/// The path the redirect arrives on.
pub const CALLBACK_PATH: &str = "/callback";

/// The most of a request that is read. A browser sends every cookie it holds
/// for `localhost`, whatever the port, so other local applications' cookies
/// can make the redirect much larger than its URL.
const MAX_REQUEST_BYTES: usize = 64 * 1024;

/// How much more of a refused, oversized request is taken in and dropped, so
/// that closing the connection does not reset it before the page arrives.
const MAX_DRAINED_BYTES: usize = 1024 * 1024;

/// How long that draining may take.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(1);

/// How long a connection has to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// The page a browser is left on after the redirect arrived. It claims no
/// success: the code is exchanged and the login saved only after it, and the
/// terminal says how that went.
const RETURNED_PAGE: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>jiraiya</title></head><body><h1>Return to the terminal</h1>\
<p>This sign-in step is finished. You can close this tab; jiraiya says in the terminal how the login went.</p>\
</body></html>";

/// The page after the user declined, or Atlassian reported an error.
const DENIED_PAGE: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>jiraiya</title></head><body><h1>Not signed in</h1>\
<p>The login was not completed. Return to the terminal for details.</p>\
</body></html>";

/// The page for a request that is not the redirect.
const REFUSED_PAGE: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>jiraiya</title></head><body><h1>Not the sign-in redirect</h1>\
<p>This address is used only to finish a jiraiya login.</p>\
</body></html>";

/// The page for a request whose headers are too large to read.
const TOO_LARGE_PAGE: &str = "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\">\
<title>jiraiya</title></head><body><h1>Request too large</h1>\
<p>jiraiya could not read this request: the browser sent too much, most likely cookies kept for \
localhost. Delete the cookies for localhost, then reload this page. Or run the login again with \
--no-browser and open the URL in a private window.</p>\
</body></html>";

/// Why the wait for the redirect ended without a code.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum CallbackError {
    /// The redirect carried an error: the user declined consent, or Atlassian
    /// refused the request.
    #[error("the login was not completed: {0}")]
    Denied(String),
    /// Nothing valid arrived in time.
    #[error("no redirect arrived within {0} seconds")]
    TimedOut(u64),
}

/// What one connection came to.
enum Hit {
    /// The redirect, with its authorization code.
    Code(String),
    /// The redirect, carrying an error.
    Denied(String),
    /// Anything else, already answered.
    Ignored,
}

/// The listener for the redirect, bound and not yet waiting.
pub struct CallbackListener {
    listeners: Vec<TcpListener>,
    port: u16,
}

impl CallbackListener {
    /// Binds the loopback addresses at `port`; `0` picks a free port.
    ///
    /// # Errors
    ///
    /// When `127.0.0.1:port` cannot be bound, or `[::1]:port` cannot on a
    /// machine that has an IPv6 loopback; the message explains the usual
    /// cause, a port in use.
    pub async fn bind(port: u16) -> Result<Self> {
        // A port the system picks for `127.0.0.1` may be taken on `[::1]`, so
        // with `0` another is picked; a port asked for is that port or none.
        let attempts = if port == 0 { 8 } else { 1 };
        let mut attempt = 1;
        loop {
            match Self::bind_once(port).await {
                Err(_) if attempt < attempts => attempt += 1,
                result => return result,
            }
        }
    }

    async fn bind_once(port: u16) -> Result<Self> {
        let v4 = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            .await
            .with_context(|| cannot_listen(&format!("127.0.0.1:{port}")))?;
        let port = v4.local_addr()?.port();
        let mut listeners = vec![v4];
        // `localhost` may be `::1` first.
        let v6 = TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, port))).await;
        let has_loopback = match &v6 {
            Ok(_) => true,
            Err(_) => TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)))
                .await
                .is_ok(),
        };
        let v6 = optional_ipv6(v6, has_loopback)
            .with_context(|| cannot_listen(&format!("[::1]:{port}")))?;
        listeners.extend(v6);
        Ok(Self { listeners, port })
    }

    /// The port the listener is on.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// Whether `[::1]` is listened on too.
    #[must_use]
    pub fn has_ipv6(&self) -> bool {
        self.listeners.len() > 1
    }

    /// Waits for the redirect and returns its authorization code.
    ///
    /// # Errors
    ///
    /// [`CallbackError::Denied`] when the redirect carries an error with the
    /// right `state`, and [`CallbackError::TimedOut`] when no valid redirect
    /// arrives within `timeout`.
    pub async fn wait_for_code(
        &self,
        state: &str,
        timeout: Duration,
    ) -> Result<String, CallbackError> {
        let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel::<Hit>();
        let mut connections = JoinSet::new();
        let port = self.port;
        let accepting = async {
            loop {
                let accepts = self
                    .listeners
                    .iter()
                    .map(|listener| Box::pin(listener.accept()));
                let (accepted, _, _) = futures::future::select_all(accepts).await;
                let Ok((stream, _)) = accepted else {
                    // A failed accept (no descriptors left, say) is retried, not
                    // spun on.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let sender = sender.clone();
                let state = state.to_string();
                connections.spawn(async move {
                    let hit = serve(stream, port, &state).await;
                    let _ = sender.send(hit);
                });
            }
        };
        let deciding = async {
            while let Some(hit) = receiver.recv().await {
                match hit {
                    Hit::Code(code) => return Ok(code),
                    Hit::Denied(reason) => return Err(CallbackError::Denied(reason)),
                    Hit::Ignored => {}
                }
            }
            Err(CallbackError::TimedOut(timeout.as_secs()))
        };
        tokio::select! {
            result = deciding => result,
            () = accepting => Err(CallbackError::TimedOut(timeout.as_secs())),
            () = tokio::time::sleep(timeout) => Err(CallbackError::TimedOut(timeout.as_secs())),
        }
    }
}

/// Why `address` could not be listened on, and what to do.
fn cannot_listen(address: &str) -> String {
    format!(
        "cannot listen on {address} for the login redirect; if something else uses that port, \
         pick another with `--port` or JIRAIYA_OAUTH_REDIRECT_PORT and register \
         `http://localhost:<port>/callback` as the app's callback URL"
    )
}

/// What the `[::1]` bind came to: the listener; nothing, on a machine without
/// an IPv6 loopback (`has_loopback` says whether any port can be bound there);
/// or the error, when the loopback is there and this port is not to be had.
fn optional_ipv6<L>(bound: io::Result<L>, has_loopback: bool) -> io::Result<Option<L>> {
    match bound {
        Ok(listener) => Ok(Some(listener)),
        Err(_) if !has_loopback => Ok(None),
        Err(error) => Err(error),
    }
}

/// Reads one request from `stream`, answers it, and says what it was.
async fn serve(mut stream: TcpStream, port: u16, state: &str) -> Hit {
    let request = match tokio::time::timeout(REQUEST_TIMEOUT, read_head(&mut stream)).await {
        Ok(Head::Read(request)) => request,
        Ok(Head::TooLarge) => {
            tracing::warn!(
                "the browser's request was too large to read (more than {MAX_REQUEST_BYTES} \
                 bytes, most likely cookies for localhost); still waiting for the redirect"
            );
            respond(
                &mut stream,
                "431 Request Header Fields Too Large",
                TOO_LARGE_PAGE,
            )
            .await;
            drain(&mut stream).await;
            return Hit::Ignored;
        }
        Ok(Head::Unusable) | Err(_) => return Hit::Ignored,
    };
    let (status, page, hit) = judge(&request, port, state);
    respond(&mut stream, status, page).await;
    hit
}

/// The request line and `Host` header of a request.
struct RequestHead {
    method: String,
    target: String,
    host: Option<String>,
}

/// What reading a request came to.
enum Head {
    /// The request line and `Host` header.
    Read(RequestHead),
    /// The headers did not end within [`MAX_REQUEST_BYTES`].
    TooLarge,
    /// The connection closed, or what it sent is not a request.
    Unusable,
}

/// Reads up to the end of the headers, or gives up.
async fn read_head(stream: &mut TcpStream) -> Head {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0_u8; 4096];
    let mut searched = 0;
    loop {
        let read = match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Head::Unusable,
            Ok(read) => read,
        };
        buffer.extend_from_slice(&chunk[..read]);
        if let Some(end) = buffer[searched..]
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
        {
            buffer.truncate(searched + end);
            break;
        }
        // The end may straddle two reads.
        searched = buffer.len().saturating_sub(3);
        if buffer.len() > MAX_REQUEST_BYTES {
            return Head::TooLarge;
        }
    }
    parse_head(buffer).map_or(Head::Unusable, Head::Read)
}

/// The request line and `Host` header of the headers in `buffer`.
fn parse_head(buffer: Vec<u8>) -> Option<RequestHead> {
    let text = String::from_utf8(buffer).ok()?;
    let mut lines = text.split("\r\n");
    let mut request_line = lines.next()?.split(' ');
    let method = request_line.next()?.to_string();
    let target = request_line.next()?.to_string();
    let host = lines.find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.eq_ignore_ascii_case("host")
            .then(|| value.trim().to_string())
    });
    Some(RequestHead {
        method,
        target,
        host,
    })
}

/// Takes in and drops the rest of a refused request, within bounds.
async fn drain(stream: &mut TcpStream) {
    let mut chunk = [0_u8; 4096];
    let mut drained = 0;
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, async {
        while drained < MAX_DRAINED_BYTES {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(read) => drained += read,
            }
        }
    })
    .await;
}

/// What to answer a request with, and what it amounts to.
fn judge(request: &RequestHead, port: u16, state: &str) -> (&'static str, &'static str, Hit) {
    const REFUSED: &str = "404 Not Found";
    if !host_is_loopback(request.host.as_deref(), port) {
        return ("400 Bad Request", REFUSED_PAGE, Hit::Ignored);
    }
    let (path, query) = request
        .target
        .split_once('?')
        .unwrap_or((request.target.as_str(), ""));
    if path != CALLBACK_PATH {
        return (REFUSED, REFUSED_PAGE, Hit::Ignored);
    }
    if request.method != "GET" {
        return ("405 Method Not Allowed", REFUSED_PAGE, Hit::Ignored);
    }
    let mut code = None;
    let mut error = None;
    let mut description = None;
    let mut got_state = None;
    for (key, value) in url::form_urlencoded::parse(query.as_bytes()) {
        match key.as_ref() {
            "code" => code = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => description = Some(value.into_owned()),
            "state" => got_state = Some(value.into_owned()),
            _ => {}
        }
    }
    if !got_state
        .as_deref()
        .is_some_and(|got| constant_time_eq(got.as_bytes(), state.as_bytes()))
    {
        return ("400 Bad Request", REFUSED_PAGE, Hit::Ignored);
    }
    match (code, error) {
        (_, Some(error)) => (
            "200 OK",
            DENIED_PAGE,
            Hit::Denied(describe_error(&error, description.as_deref())),
        ),
        (Some(code), None) if !code.is_empty() => ("200 OK", RETURNED_PAGE, Hit::Code(code)),
        _ => ("400 Bad Request", REFUSED_PAGE, Hit::Ignored),
    }
}

/// An error redirect as a sentence for the terminal. Both parts come from the
/// query, so only plain characters of a bounded length are kept.
fn describe_error(error: &str, description: Option<&str>) -> String {
    let plain = |text: &str, limit: usize| -> String {
        crate::utils::terminal::line(text)
            .chars()
            .take(limit)
            .collect()
    };
    match description
        .map(|d| plain(d, 200))
        .filter(|d| !d.trim().is_empty())
    {
        Some(description) => format!("{}: {description}", plain(error, 40)),
        None => plain(error, 40),
    }
}

/// Whether `host`, a `Host` header, names this machine's loopback and `port`.
fn host_is_loopback(host: Option<&str>, port: u16) -> bool {
    let Some(host) = host else {
        return false;
    };
    let host = host.to_ascii_lowercase();
    ["localhost", "127.0.0.1", "[::1]"]
        .iter()
        .any(|name| host == format!("{name}:{port}"))
}

/// Compares two byte strings in time that depends on the length only.
fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .fold(0_u8, |difference, (x, y)| difference | (x ^ y))
            == 0
}

/// Writes the response; a connection that has gone is not an error.
async fn respond(stream: &mut TcpStream, status: &str, page: &str) {
    let response = format!(
        "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\n\
         Cache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; frame-ancestors 'none'\r\n\
         X-Frame-Options: DENY\r\nConnection: close\r\n\r\n{page}",
        page.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
    let _ = stream.shutdown().await;
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const STATE: &str = "state-1";

    /// A browser: GETs `target` on `host_port` with the `Host` header given.
    async fn get(addr: &str, host: &str, target: &str) -> (String, String) {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\n\r\n");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        let (head, body) = response.split_once("\r\n\r\n").unwrap();
        (head.to_string(), body.to_string())
    }

    fn status(head: &str) -> &str {
        head.lines().next().unwrap()
    }

    async fn listener() -> (std::sync::Arc<CallbackListener>, String) {
        let listener = CallbackListener::bind(0).await.unwrap();
        let addr = format!("127.0.0.1:{}", listener.port());
        (std::sync::Arc::new(listener), addr)
    }

    fn wait(
        listener: &std::sync::Arc<CallbackListener>,
        seconds: u64,
    ) -> tokio::task::JoinHandle<Result<String, CallbackError>> {
        let listener = std::sync::Arc::clone(listener);
        tokio::spawn(async move {
            listener
                .wait_for_code(STATE, Duration::from_secs(seconds))
                .await
        })
    }

    #[tokio::test]
    async fn the_redirect_with_the_right_state_yields_its_code_and_a_fixed_page() {
        let (listener, addr) = listener().await;
        let port = listener.port();
        let waiting = wait(&listener, 10);
        let (head, body) = get(
            &addr,
            &format!("localhost:{port}"),
            &format!("{CALLBACK_PATH}?code=the-code%2B1&state={STATE}&extra=x"),
        )
        .await;
        assert_eq!(status(&head), "HTTP/1.1 200 OK");
        assert!(body.contains("Return to the terminal"));
        assert!(
            !body.contains("Signed in"),
            "the page claims a success it does not know of"
        );
        // Nothing of the request is reflected.
        assert!(!body.contains("the-code") && !body.contains(STATE));
        for header in [
            "Cache-Control: no-store",
            "X-Content-Type-Options: nosniff",
            "Referrer-Policy: no-referrer",
            "X-Frame-Options: DENY",
        ] {
            assert!(head.contains(header), "{header}: {head}");
        }
        assert!(head.contains("default-src 'none'"));
        assert_eq!(waiting.await.unwrap().unwrap(), "the-code+1");
    }

    #[tokio::test]
    async fn a_wrong_or_missing_state_is_answered_and_ignored_and_the_wait_goes_on() {
        let (listener, addr) = listener().await;
        let port = listener.port();
        let host = format!("localhost:{port}");
        let waiting = wait(&listener, 10);
        for target in [
            format!("{CALLBACK_PATH}?code=evil&state=other"),
            format!("{CALLBACK_PATH}?code=evil"),
            format!("{CALLBACK_PATH}?code=evil&state="),
            format!("{CALLBACK_PATH}?error=access_denied&state=other"),
        ] {
            let (head, _) = get(&addr, &host, &target).await;
            assert_eq!(status(&head), "HTTP/1.1 400 Bad Request", "{target}");
        }
        assert!(!waiting.is_finished());
        get(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=good&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "good");
    }

    #[tokio::test]
    async fn a_redirect_without_a_code_or_an_error_is_ignored() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 10);
        for target in [
            format!("{CALLBACK_PATH}?state={STATE}"),
            format!("{CALLBACK_PATH}?code=&state={STATE}"),
        ] {
            let (head, _) = get(&addr, &host, &target).await;
            assert_eq!(status(&head), "HTTP/1.1 400 Bad Request", "{target}");
        }
        get(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_declined_consent_ends_the_wait_with_a_clean_reason() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 10);
        let (head, body) = get(
            &addr,
            &host,
            &format!(
                "{CALLBACK_PATH}?error=access_denied&error_description=User%20denied%0Aaccess\
                 %1B%5B31m&state={STATE}"
            ),
        )
        .await;
        assert_eq!(status(&head), "HTTP/1.1 200 OK");
        assert!(body.contains("Not signed in"));
        let error = waiting.await.unwrap().unwrap_err();
        assert_eq!(
            error,
            CallbackError::Denied("access_denied: User denied access[31m".to_string())
        );
        assert!(!error.to_string().contains('\u{1b}'));
    }

    #[tokio::test]
    async fn other_requests_are_refused_and_do_not_end_the_wait() {
        let (listener, addr) = listener().await;
        let port = listener.port();
        let waiting = wait(&listener, 10);
        let good = format!("localhost:{port}");
        let (head, _) = get(&addr, &good, "/favicon.ico").await;
        assert_eq!(status(&head), "HTTP/1.1 404 Not Found");
        let (head, _) = get(&addr, &good, "/").await;
        assert_eq!(status(&head), "HTTP/1.1 404 Not Found");
        // A POST of the right path.
        let mut stream = TcpStream::connect(&addr).await.unwrap();
        stream
            .write_all(
                format!(
                    "POST {CALLBACK_PATH}?code=c&state={STATE} HTTP/1.1\r\nHost: {good}\r\n\r\n"
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 405"), "{response}");
        assert!(!waiting.is_finished());
        get(
            &addr,
            &good,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_host_that_is_not_loopback_with_this_port_is_refused() {
        let (listener, addr) = listener().await;
        let port = listener.port();
        let waiting = wait(&listener, 10);
        let target = format!("{CALLBACK_PATH}?code=evil&state={STATE}");
        for host in [
            "evil.example".to_string(),
            format!("evil.example:{port}"),
            format!("localhost:{}", port.wrapping_add(1)),
            "localhost".to_string(),
        ] {
            let (head, _) = get(&addr, &host, &target).await;
            assert_eq!(status(&head), "HTTP/1.1 400 Bad Request", "{host}");
        }
        // No Host header at all.
        let mut stream = TcpStream::connect(&addr).await.unwrap();
        stream
            .write_all(format!("GET {target} HTTP/1.0\r\n\r\n").as_bytes())
            .await
            .unwrap();
        let mut response = String::new();
        stream.read_to_string(&mut response).await.unwrap();
        assert!(response.starts_with("HTTP/1.1 400"), "{response}");
        assert!(!waiting.is_finished());
        for host in [
            format!("LOCALHOST:{port}"),
            format!("127.0.0.1:{port}"),
            format!("[::1]:{port}"),
        ] {
            assert!(host_is_loopback(Some(&host), port), "{host}");
        }
        get(
            &addr,
            &format!("127.0.0.1:{port}"),
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_silent_connection_does_not_hold_up_the_real_one() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 10);
        // A browser's speculative connection: open, nothing sent.
        let _idle = TcpStream::connect(&addr).await.unwrap();
        // A client that sends too much without ending its headers.
        let mut flood = TcpStream::connect(&addr).await.unwrap();
        let _ = flood.write_all(&vec![b'a'; MAX_REQUEST_BYTES + 2048]).await;
        get(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn garbage_that_is_not_http_is_ignored() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 10);
        for bytes in [&b"\xff\xfe\r\n\r\n"[..], b"\r\n\r\n", b"GET\r\n\r\n"] {
            let mut stream = TcpStream::connect(&addr).await.unwrap();
            stream.write_all(bytes).await.unwrap();
            let mut sink = Vec::new();
            let _ = stream.read_to_end(&mut sink).await;
        }
        get(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn the_wait_times_out() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let error = listener
            .wait_for_code(STATE, Duration::from_millis(100))
            .await
            .unwrap_err();
        assert_eq!(error, CallbackError::TimedOut(0));
        assert_eq!(error.to_string(), "no redirect arrived within 0 seconds");
    }

    #[tokio::test]
    async fn the_ipv6_loopback_is_listened_on_when_the_machine_has_it() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        if !listener.has_ipv6() {
            // No IPv6 loopback here: nothing more to check.
            return;
        }
        let listener = std::sync::Arc::new(listener);
        let waiting = wait(&listener, 10);
        let (head, _) = get(
            &format!("[::1]:{port}"),
            &format!("[::1]:{port}"),
            &format!("{CALLBACK_PATH}?code=six&state={STATE}"),
        )
        .await;
        assert_eq!(status(&head), "HTTP/1.1 200 OK");
        assert_eq!(waiting.await.unwrap().unwrap(), "six");
    }

    #[tokio::test]
    async fn a_port_in_use_is_an_error_that_says_what_to_do() {
        let first = CallbackListener::bind(0).await.unwrap();
        let error = format!(
            "{:#}",
            CallbackListener::bind(first.port()).await.err().unwrap()
        );
        assert!(
            error.contains(&format!("127.0.0.1:{}", first.port())),
            "{error}"
        );
        assert!(error.contains("--port"), "{error}");
        assert!(error.contains("JIRAIYA_OAUTH_REDIRECT_PORT"), "{error}");
    }

    #[tokio::test]
    async fn a_port_taken_on_the_ipv6_loopback_alone_is_refused() {
        // Another process listens on `[::1]`, where `localhost` may resolve
        // first, so the redirect and its code would go to it.
        for _ in 0..20 {
            let Ok(other) = std::net::TcpListener::bind(SocketAddr::from((Ipv6Addr::LOCALHOST, 0)))
            else {
                // No IPv6 loopback here: nothing to take.
                return;
            };
            let port = other.local_addr().unwrap().port();
            let error = match CallbackListener::bind(port).await {
                Ok(_) => panic!("bound beside another listener on [::1]:{port}"),
                Err(error) => format!("{error:#}"),
            };
            // The port was picked for `[::1]` alone, and another test may hold
            // it on `127.0.0.1`: that is not the case this one is about.
            if error.contains(&format!("127.0.0.1:{port}")) {
                continue;
            }
            assert!(error.contains(&format!("[::1]:{port}")), "{error}");
            assert!(error.contains("--port"), "{error}");
            assert!(error.contains("JIRAIYA_OAUTH_REDIRECT_PORT"), "{error}");
            return;
        }
        panic!("no port picked for [::1] was free on 127.0.0.1");
    }

    /// The redirect as a browser with a large `localhost` cookie jar sends it.
    async fn get_with_cookies(addr: &str, host: &str, target: &str, cookies: usize) -> String {
        let mut stream = TcpStream::connect(addr).await.unwrap();
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: {host}\r\nCookie: a={}\r\n\r\n",
            "x".repeat(cookies)
        );
        // The listener may answer before it has read everything.
        let _ = stream.write_all(request.as_bytes()).await;
        let mut response = Vec::new();
        let _ = stream.read_to_end(&mut response).await;
        String::from_utf8_lossy(&response).into_owned()
    }

    #[tokio::test]
    async fn a_redirect_with_many_cookies_is_still_taken() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 5);
        let response = get_with_cookies(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
            32 * 1024,
        )
        .await;
        assert!(response.starts_with("HTTP/1.1 200"), "{response}");
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[tokio::test]
    async fn a_request_too_large_to_read_is_answered_with_an_error_page() {
        let (listener, addr) = listener().await;
        let host = format!("localhost:{}", listener.port());
        let waiting = wait(&listener, 10);
        let target = format!("{CALLBACK_PATH}?code=big&state={STATE}");
        let response = get_with_cookies(&addr, &host, &target, 200 * 1024).await;
        assert!(response.starts_with("HTTP/1.1 431"), "{response}");
        assert!(response.contains("cookies"), "{response}");
        assert!(!response.contains("code=big") && !response.contains("xxxx"));
        // The wait goes on: a reload without the cookies finishes the login.
        assert!(!waiting.is_finished());
        get(
            &addr,
            &host,
            &format!("{CALLBACK_PATH}?code=ok&state={STATE}"),
        )
        .await;
        assert_eq!(waiting.await.unwrap().unwrap(), "ok");
    }

    #[test]
    fn only_a_machine_without_an_ipv6_loopback_does_without_it() {
        let taken = || -> io::Result<u8> { Err(io::ErrorKind::AddrInUse.into()) };
        assert_eq!(optional_ipv6(Ok(1_u8), true).unwrap(), Some(1));
        assert_eq!(optional_ipv6(taken(), false).unwrap(), None);
        assert_eq!(
            optional_ipv6(taken(), true).unwrap_err().kind(),
            io::ErrorKind::AddrInUse
        );
    }

    #[test]
    fn constant_time_comparison_and_error_text_helpers() {
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
        assert_eq!(describe_error("e", None), "e");
        assert_eq!(describe_error("e", Some("")), "e");
        assert_eq!(describe_error("é\u{1b}x", Some("\u{1b}")), "éx");
        assert_eq!(
            describe_error(&"e".repeat(100), Some(&"d".repeat(500))).len(),
            40 + 2 + 200
        );
        assert!(!host_is_loopback(None, 80));
    }
}
