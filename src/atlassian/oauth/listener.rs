//! The loopback listener that receives the browser's redirect.
//!
//! It binds `127.0.0.1` only. It answers `GET /callback` and nothing else;
//! requests for anything else (a browser's `/favicon.ico`, a probe) get a 404
//! and do not end the login. A redirect whose `state` is not the one sent is
//! refused and ignored, so a request forged by another page cannot cancel or
//! complete a login. The first redirect with the right `state` ends the wait:
//! the authorization code is single use and the listener is closed after it.
//!
//! The pages it serves are fixed text; nothing from the request is put in
//! them.

use std::time::Duration;

use anyhow::{Context, Result};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use url::Url;

use super::CALLBACK_PATH;
use crate::utils::secret::Secret;

/// The most of a request that is read; a redirect's request line and headers
/// are far shorter.
const MAX_REQUEST_BYTES: usize = 16 * 1024;

/// How long one connection may take to send its request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// What the browser's redirect said.
#[derive(Debug, PartialEq, Eq)]
pub enum Callback {
    /// The user approved: the authorization code.
    Code(Secret),
    /// The authorization server sent the user back with an error, such as
    /// `access_denied` when consent was refused.
    Failed {
        /// The `error` code.
        error: String,
        /// The `error_description`, if any.
        description: Option<String>,
    },
}

/// A bound loopback socket waiting for the redirect.
#[derive(Debug)]
pub struct CallbackListener {
    listener: TcpListener,
    port: u16,
}

impl CallbackListener {
    /// Binds `127.0.0.1:port` (port 0 chooses a free one).
    ///
    /// # Errors
    ///
    /// The port is in use or cannot be bound.
    pub async fn bind(port: u16) -> Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port))
            .await
            .with_context(|| {
                format!(
                    "Cannot listen on 127.0.0.1:{port} for the sign-in redirect; is another \
                     login running, or is the port in use? Choose another with `--port` (or \
                     JIRAIYA_OAUTH_REDIRECT_PORT) and register that callback URL in your app"
                )
            })?;
        let port = listener
            .local_addr()
            .context("Cannot read the port the listener is bound to")?
            .port();
        Ok(Self { listener, port })
    }

    /// The port bound.
    #[must_use]
    pub const fn port(&self) -> u16 {
        self.port
    }

    /// The callback URL registered with the app for this port.
    #[must_use]
    pub fn redirect_uri(&self) -> String {
        format!("http://localhost:{}{CALLBACK_PATH}", self.port)
    }

    /// Waits up to `timeout` for the redirect carrying `state`.
    ///
    /// # Errors
    ///
    /// No valid redirect arrived in time.
    pub async fn wait(self, state: &str, timeout: Duration) -> Result<Callback> {
        let (sender, mut receiver) = mpsc::channel::<Callback>(1);
        let port = self.port;
        let state = state.to_string();
        let accept = async {
            loop {
                let Ok((stream, _)) = self.listener.accept().await else {
                    // Out of descriptors, say: do not spin until something frees.
                    tokio::time::sleep(Duration::from_millis(50)).await; // patchcov: coverage ignore-line reason="accept fails only when the process is out of descriptors, which a test cannot arrange without breaking the others"
                    continue;
                };
                let sender = sender.clone();
                let state = state.clone();
                // Each connection is read on its own and given up after
                // `REQUEST_TIMEOUT`, so idle ones cannot hold the real
                // redirect back (a cap on them would let them).
                tokio::spawn(async move {
                    if let Some(callback) = serve(stream, port, &state).await {
                        // The receiver is gone once a callback was taken.
                        let _ = sender.send(callback).await;
                    }
                });
            }
        };
        tokio::select! {
            () = accept => unreachable!("the accept loop does not end"),
            received = receiver.recv() => {
                received.context("The sign-in listener stopped before a redirect arrived")
            }
            () = tokio::time::sleep(timeout) => anyhow::bail!(
                "Timed out after {} seconds waiting for the browser to return from Atlassian; \
                 run `jiraiya login` again",
                timeout.as_secs()
            ),
        }
    }
}

/// Reads one request from `stream`, answers it, and returns the callback it
/// carried when it was a valid one.
async fn serve(mut stream: TcpStream, port: u16, state: &str) -> Option<Callback> {
    let request = tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut stream))
        .await
        .ok()??;
    let (status, page, callback) = match judge(&request, port, state) {
        Judgement::Callback(callback) => {
            let page = if matches!(callback, Callback::Code(_)) {
                SIGNED_IN
            } else {
                NOT_SIGNED_IN
            };
            (200, page, Some(callback))
        }
        Judgement::Refused(status) => (status, REFUSED, None),
    };
    let _ = write_response(&mut stream, status, page).await;
    callback
}

/// Reads up to the end of the request's headers.
async fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut buffer = Vec::new();
    let mut chunk = [0u8; 2048];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.windows(4).any(|w| w == b"\r\n\r\n") {
            return String::from_utf8(buffer).ok();
        }
        if buffer.len() > MAX_REQUEST_BYTES {
            return None;
        }
    }
}

/// What a request was judged to be.
#[derive(Debug, PartialEq, Eq)]
enum Judgement {
    /// A redirect with the expected `state`.
    Callback(Callback),
    /// Anything else, answered with this status.
    Refused(u16),
}

/// Decides what a request is.
fn judge(request: &str, port: u16, state: &str) -> Judgement {
    let mut lines = request.split("\r\n");
    let mut parts = lines.next().unwrap_or_default().split(' ');
    let (Some(method), Some(target), Some(version), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Judgement::Refused(400);
    };
    if !version.starts_with("HTTP/1.") {
        return Judgement::Refused(400);
    }
    // A page of another origin that resolves its own name to 127.0.0.1 sends
    // its own `Host`; only the names this listener was given are answered.
    let host = lines
        .take_while(|line| !line.is_empty())
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("host").then(|| value.trim())
        })
        .unwrap_or_default()
        .to_ascii_lowercase();
    if host != format!("localhost:{port}") && host != format!("127.0.0.1:{port}") {
        return Judgement::Refused(400);
    }
    if !target.starts_with('/') {
        return Judgement::Refused(400);
    }
    let Ok(url) = Url::parse(&format!("http://localhost{target}")) else {
        return Judgement::Refused(400); // patchcov: coverage ignore-line reason="defensive: a target that starts with a slash always parses after a fixed host"
    };
    if url.path() != CALLBACK_PATH {
        return Judgement::Refused(404);
    }
    if method != "GET" {
        return Judgement::Refused(405);
    }
    let param = |name: &str| {
        url.query_pairs()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.into_owned())
    };
    // Compared whole, in constant time in the common length.
    let matches = param("state").is_some_and(|given| same(given.as_bytes(), state.as_bytes()));
    if !matches {
        return Judgement::Refused(400);
    }
    match (param("code"), param("error")) {
        (_, Some(error)) => Judgement::Callback(Callback::Failed {
            error,
            description: param("error_description"),
        }),
        (Some(code), None) if !code.is_empty() => Judgement::Callback(Callback::Code(code.into())),
        _ => Judgement::Refused(400),
    }
}

/// Whether two byte strings are equal, without stopping at the first
/// difference.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

/// Writes a complete HTTP response and closes the connection.
async fn write_response(stream: &mut TcpStream, status: u16, page: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        404 => "Not Found",
        405 => "Method Not Allowed",
        _ => "Bad Request",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: text/html; charset=utf-8\r\n\
         Content-Length: {}\r\nCache-Control: no-store\r\nReferrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'\r\nX-Content-Type-Options: nosniff\r\n\
         Connection: close\r\n\r\n{page}",
        page.len()
    );
    stream.write_all(response.as_bytes()).await?;
    stream.shutdown().await
}

/// The page after a successful sign-in.
const SIGNED_IN: &str = "<!doctype html><meta charset=utf-8><title>jiraiya</title>\
<p>Signed in. You can close this window and return to the terminal.</p>";

/// The page after the authorization server sent the user back with an error.
const NOT_SIGNED_IN: &str = "<!doctype html><meta charset=utf-8><title>jiraiya</title>\
<p>Sign-in did not complete. Return to the terminal for the reason.</p>";

/// The page for a request that is not the expected redirect.
const REFUSED: &str = "<!doctype html><meta charset=utf-8><title>jiraiya</title>\
<p>This is not the sign-in redirect jiraiya is waiting for.</p>";

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    const STATE: &str = "s3cret-state";

    fn request(target: &str, host: &str) -> String {
        format!("GET {target} HTTP/1.1\r\nHost: {host}\r\nAccept: */*\r\n\r\n")
    }

    #[test]
    fn a_redirect_with_the_state_carries_the_code() {
        let judged = judge(
            &request(
                &format!("/callback?code=abc%20123&state={STATE}"),
                "localhost:8976",
            ),
            8976,
            STATE,
        );
        assert_eq!(
            judged,
            Judgement::Callback(Callback::Code("abc 123".into()))
        );
    }

    #[test]
    fn consent_refused_is_a_failure_with_the_servers_words() {
        let target =
            format!("/callback?error=access_denied&error_description=User+denied&state={STATE}");
        assert_eq!(
            judge(&request(&target, "127.0.0.1:8976"), 8976, STATE),
            Judgement::Callback(Callback::Failed {
                error: "access_denied".to_string(),
                description: Some("User denied".to_string()),
            })
        );
    }

    #[test]
    fn a_wrong_or_missing_state_is_refused_even_with_an_error() {
        for target in [
            "/callback?code=abc&state=other",
            "/callback?code=abc",
            "/callback?error=access_denied",
            "/callback?error=access_denied&state=",
            "/callback?code=abc&state=s3cret-statex",
        ] {
            assert_eq!(
                judge(&request(target, "localhost:8976"), 8976, STATE),
                Judgement::Refused(400),
                "{target}"
            );
        }
    }

    #[test]
    fn a_redirect_without_a_code_or_error_is_refused() {
        for target in [
            format!("/callback?state={STATE}"),
            format!("/callback?code=&state={STATE}"),
        ] {
            assert_eq!(
                judge(&request(&target, "localhost:8976"), 8976, STATE),
                Judgement::Refused(400)
            );
        }
    }

    #[test]
    fn other_paths_and_methods_are_refused_without_ending_the_login() {
        assert_eq!(
            judge(&request("/favicon.ico", "localhost:8976"), 8976, STATE),
            Judgement::Refused(404)
        );
        assert_eq!(
            judge(
                &request(
                    &format!("/callback/x?code=a&state={STATE}"),
                    "localhost:8976"
                ),
                8976,
                STATE
            ),
            Judgement::Refused(404)
        );
        let post =
            format!("POST /callback?code=a&state={STATE} HTTP/1.1\r\nHost: localhost:8976\r\n\r\n");
        assert_eq!(judge(&post, 8976, STATE), Judgement::Refused(405));
    }

    #[test]
    fn only_the_listeners_own_names_are_answered() {
        let target = format!("/callback?code=a&state={STATE}");
        for host in [
            "evil.example:8976",
            "localhost:9999",
            "localhost",
            "",
            "[::1]:8976",
        ] {
            assert_eq!(
                judge(&request(&target, host), 8976, STATE),
                Judgement::Refused(400),
                "{host:?}"
            );
        }
        assert_eq!(
            judge(&format!("GET {target} HTTP/1.1\r\n\r\n"), 8976, STATE),
            Judgement::Refused(400)
        );
    }

    #[test]
    fn a_malformed_request_line_is_refused() {
        for raw in [
            "",
            "GET\r\n\r\n",
            "GET /callback\r\n\r\n",
            "GET /callback HTTP/2\r\nHost: localhost:8976\r\n\r\n",
            "GET /callback HTTP/1.1 extra\r\nHost: localhost:8976\r\n\r\n",
            "GET http://[bad HTTP/1.1\r\nHost: localhost:8976\r\n\r\n",
        ] {
            assert_eq!(judge(raw, 8976, STATE), Judgement::Refused(400), "{raw:?}");
        }
    }

    #[test]
    fn comparing_states_looks_at_every_byte() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }

    async fn get(port: u16, target: &str, host: &str) -> String {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        stream
            .write_all(request(target, host).as_bytes())
            .await
            .unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        answer
    }

    #[tokio::test]
    async fn the_listener_ignores_strays_and_returns_the_first_valid_redirect() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        assert_eq!(
            listener.redirect_uri(),
            format!("http://localhost:{port}/callback")
        );
        let host = format!("localhost:{port}");
        let waiting = tokio::spawn(listener.wait(STATE, Duration::from_secs(10)));

        let stray = get(port, "/favicon.ico", &host).await;
        assert!(stray.starts_with("HTTP/1.1 404"), "{stray}");
        let forged = get(port, "/callback?code=evil&state=wrong", &host).await;
        assert!(forged.starts_with("HTTP/1.1 400"), "{forged}");
        assert!(!forged.contains("evil"), "nothing of the request is echoed");

        let real = get(port, &format!("/callback?code=real&state={STATE}"), &host).await;
        assert!(real.starts_with("HTTP/1.1 200"), "{real}");
        assert!(real.contains("Signed in"));
        assert!(real.contains("Content-Security-Policy"));
        assert_eq!(
            waiting.await.unwrap().unwrap(),
            Callback::Code("real".into())
        );
    }

    #[tokio::test]
    async fn a_refusal_of_consent_is_answered_with_its_own_page() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        let waiting = tokio::spawn(listener.wait(STATE, Duration::from_secs(10)));
        let answer = get(
            port,
            &format!("/callback?error=access_denied&state={STATE}"),
            &format!("localhost:{port}"),
        )
        .await;
        assert!(answer.contains("did not complete"), "{answer}");
        assert!(matches!(
            waiting.await.unwrap().unwrap(),
            Callback::Failed { .. }
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn the_wait_times_out() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let error = listener
            .wait(STATE, Duration::from_secs(300))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("Timed out after 300 seconds"));
    }

    #[tokio::test]
    async fn a_port_in_use_is_named_with_the_way_out() {
        let first = CallbackListener::bind(0).await.unwrap();
        let error = CallbackListener::bind(first.port()).await.unwrap_err();
        let text = format!("{error:#}");
        assert!(text.contains("--port"), "{text}");
        assert!(text.contains("JIRAIYA_OAUTH_REDIRECT_PORT"), "{text}");
    }

    #[tokio::test]
    async fn idle_connections_do_not_hold_the_real_redirect_back() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        let waiting = tokio::spawn(listener.wait(STATE, Duration::from_secs(10)));
        let mut idle = Vec::new();
        for _ in 0..40 {
            idle.push(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        }
        let real = get(
            port,
            &format!("/callback?code=ok&state={STATE}"),
            &format!("localhost:{port}"),
        )
        .await;
        assert!(real.starts_with("HTTP/1.1 200"), "{real}");
        assert!(waiting.await.unwrap().is_ok());
        assert_eq!(idle.len(), 40, "the idle connections were open throughout");
    }

    #[tokio::test]
    async fn the_listener_binds_loopback_only() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let address = listener.listener.local_addr().unwrap();
        assert!(address.ip().is_loopback());
    }

    #[tokio::test]
    async fn a_request_that_never_ends_or_is_too_long_gets_no_answer() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        let waiting = tokio::spawn(listener.wait(STATE, Duration::from_secs(10)));
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let long = format!("GET /{} HTTP/1.1\r\n", "a".repeat(MAX_REQUEST_BYTES + 10));
        let _ = stream.write_all(long.as_bytes()).await;
        let mut answer = String::new();
        let _ = stream.read_to_string(&mut answer).await;
        assert!(answer.is_empty(), "{answer}");
        // The listener still serves the real redirect.
        let real = get(
            port,
            &format!("/callback?code=ok&state={STATE}"),
            &format!("localhost:{port}"),
        )
        .await;
        assert!(real.starts_with("HTTP/1.1 200"));
        assert!(waiting.await.unwrap().is_ok());
    }

    #[tokio::test]
    async fn a_connection_that_closes_unanswered_and_a_post_are_survived() {
        let listener = CallbackListener::bind(0).await.unwrap();
        let port = listener.port();
        let waiting = tokio::spawn(listener.wait(STATE, Duration::from_secs(10)));
        // Closes without sending anything.
        drop(TcpStream::connect(("127.0.0.1", port)).await.unwrap());
        // A POST to the callback path is answered 405 and ignored.
        let mut stream = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        let post = format!(
            "POST /callback?code=x&state={STATE} HTTP/1.1\r\nHost: localhost:{port}\r\n\r\n"
        );
        stream.write_all(post.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        assert!(
            answer.starts_with("HTTP/1.1 405 Method Not Allowed"),
            "{answer}"
        );
        assert!(!waiting.is_finished());
        let real = get(
            port,
            &format!("/callback?code=ok&state={STATE}"),
            &format!("localhost:{port}"),
        )
        .await;
        assert!(real.starts_with("HTTP/1.1 200"));
        assert!(waiting.await.unwrap().is_ok());
    }
}
