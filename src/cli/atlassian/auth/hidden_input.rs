//! Hides what is typed at a secret prompt on a Unix terminal, and puts the
//! terminal back on every way out of the prompt, Ctrl-C included.

use std::io::{self, IsTerminal, Write};
use std::os::fd::{AsFd, OwnedFd};
use std::sync::{Arc, Mutex, PoisonError};

use nix::sys::termios::{tcgetattr, tcsetattr, LocalFlags, SetArg, Termios};

/// The exit status a shell reports for a command ended by Ctrl-C (128 + SIGINT).
const INTERRUPTED_EXIT_CODE: i32 = 130;

/// Turns off a terminal's echo until dropped.
pub(super) struct HiddenInput {
    terminal: Arc<HiddenTerminal>,
}

/// A terminal whose echo is off, and the settings to put back.
struct HiddenTerminal {
    fd: OwnedFd,
    /// `None` once put back, so the terminal is restored at most once whether
    /// the prompt ends or is interrupted.
    original: Mutex<Option<Termios>>,
}

impl HiddenTerminal {
    /// Puts back the saved settings; `false` if they were already put back.
    fn restore(&self) -> bool {
        let original = self
            .original
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        original.is_some_and(|original| {
            let _ = tcsetattr(&self.fd, SetArg::TCSANOW, &original);
            true
        })
    }
}

impl HiddenInput {
    /// Hides standard input when it is a terminal. Ctrl-C while it is hidden
    /// puts the terminal back and ends the command with exit status 130, since
    /// the default action would end it with echo still off.
    pub(super) fn start() -> Option<Self> {
        let stdin = io::stdin();
        if !stdin.is_terminal() {
            return None;
        }
        Self::hide(stdin.as_fd().try_clone_to_owned().ok()?, watch_interrupt)
    }

    /// Turns off the echo of the terminal `fd`, after handing its saved
    /// settings to `watch`, so no interrupt finds echo off with nothing to
    /// restore it. `None` if `fd` is not a terminal.
    fn hide(fd: OwnedFd, watch: impl FnOnce(Arc<HiddenTerminal>)) -> Option<Self> {
        let original = tcgetattr(&fd).ok()?;
        let mut hidden = original.clone();
        hidden.local_flags.remove(LocalFlags::ECHO);
        let terminal = Arc::new(HiddenTerminal {
            fd,
            original: Mutex::new(Some(original)),
        });
        watch(Arc::clone(&terminal));
        {
            // Held while echo goes off, so an interrupt either finds it off
            // and turns it back on, or has already ended the prompt.
            let mut original = terminal
                .original
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if original.is_none() {
                return None;
            }
            if tcsetattr(&terminal.fd, SetArg::TCSANOW, &hidden).is_err() {
                // patchcov: coverage ignore reason="tcsetattr fails only after tcgetattr succeeded on the same terminal, if it is hung up in between; a test cannot provoke that portably"
                // Nothing to put back on an interrupt either.
                original.take();
                return None;
                // patchcov: coverage end
            }
        }
        Some(Self { terminal })
    }
}

impl Drop for HiddenInput {
    fn drop(&mut self) {
        if self.terminal.restore() {
            // The Enter that ended the secret was not echoed either.
            new_line();
        }
    }
}

/// Ends the command on SIGINT, putting `terminal` back first if it is still
/// hidden.
///
/// A task on the command's tokio runtime does the work, so it runs on an
/// ordinary thread rather than in a signal handler, and no `unsafe` is
/// needed. Tokio keeps its SIGINT handler for the rest of the process, so the
/// task outlives the prompt: a later Ctrl-C must still end the command. Without
/// a runtime the prompt still hides its input, and `Drop` restores it on
/// every exit but an interrupt.
fn watch_interrupt(terminal: Arc<HiddenTerminal>) {
    use tokio::signal::unix::{signal, SignalKind};

    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Ok(mut interrupts) = signal(SignalKind::interrupt()) else {
        return; // patchcov: coverage ignore-line reason="registering SIGINT with tokio fails only if the OS refuses the handler, which a test cannot provoke"
    };
    runtime.spawn(async move {
        if interrupts.recv().await.is_some() {
            std::process::exit(interrupted(&terminal));
            // patchcov: coverage ignore reason="unreachable: process::exit above does not return; llvm-cov counts the closing braces after it as never run"
        }
    });
    // patchcov: coverage end
}

/// What Ctrl-C does: puts the terminal back if the prompt is still open and
/// returns the exit status to end the command with.
fn interrupted(terminal: &HiddenTerminal) -> i32 {
    if terminal.restore() {
        // Move off the prompt line, as the hidden Enter would have.
        new_line();
    }
    INTERRUPTED_EXIT_CODE
}

/// Ends the prompt line. A closed stdout is ignored: on an interrupt a panic
/// here would stop the command from exiting, and the signal would be lost.
fn new_line() {
    let _ = writeln!(io::stdout());
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::*;

    use nix::pty::openpty;

    /// A pseudo-terminal: the slave the prompt hides, and a second handle on
    /// it to observe its settings (the master is kept open so it stays usable).
    fn terminal() -> (OwnedFd, OwnedFd, OwnedFd) {
        let pty = openpty(None, None).unwrap();
        let observer = pty.slave.try_clone().unwrap();
        (pty.master, pty.slave, observer)
    }

    fn echoes(fd: &OwnedFd) -> bool {
        tcgetattr(fd)
            .unwrap()
            .local_flags
            .contains(LocalFlags::ECHO)
    }

    #[test]
    fn hides_echo_until_dropped() {
        let (_master, slave, observer) = terminal();
        assert!(echoes(&observer));

        let hidden = HiddenInput::hide(slave, |_| {}).unwrap();
        assert!(!echoes(&observer));

        drop(hidden);
        assert!(echoes(&observer));
    }

    #[test]
    fn watcher_gets_the_terminal_before_echo_goes_off() {
        let (_master, slave, observer) = terminal();
        let mut watched = None;
        let hidden = HiddenInput::hide(slave, |terminal| {
            assert!(echoes(&observer), "echo was off before the watcher was set");
            watched = Some(terminal);
        })
        .unwrap();
        assert!(Arc::ptr_eq(&watched.unwrap(), &hidden.terminal));
    }

    #[test]
    fn an_interrupt_restores_the_terminal_once_and_exits_130() {
        let (_master, slave, observer) = terminal();
        let mut watched = None;
        let hidden = HiddenInput::hide(slave, |terminal| watched = Some(terminal)).unwrap();
        let terminal = watched.unwrap();

        assert_eq!(interrupted(&terminal), 130);
        assert!(echoes(&observer));

        // Neither the prompt's own exit nor a second interrupt touches the
        // terminal again: echo turned off afterwards by someone else stays off.
        let mut later = tcgetattr(&observer).unwrap();
        later.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&observer, SetArg::TCSANOW, &later).unwrap();
        drop(hidden);
        assert_eq!(interrupted(&terminal), 130);
        assert!(!echoes(&observer));
    }

    #[test]
    fn an_interrupt_after_the_prompt_leaves_the_terminal_alone() {
        let (_master, slave, observer) = terminal();
        let mut watched = None;
        let hidden = HiddenInput::hide(slave, |terminal| watched = Some(terminal)).unwrap();
        drop(hidden);
        assert!(echoes(&observer));

        let mut later = tcgetattr(&observer).unwrap();
        later.local_flags.remove(LocalFlags::ECHO);
        tcsetattr(&observer, SetArg::TCSANOW, &later).unwrap();
        assert_eq!(interrupted(&watched.unwrap()), 130);
        assert!(!echoes(&observer));
    }

    #[test]
    fn an_interrupt_before_echo_goes_off_leaves_it_on() {
        let (_master, slave, observer) = terminal();
        let hidden = HiddenInput::hide(slave, |terminal| {
            assert_eq!(interrupted(&terminal), 130);
        });
        assert!(hidden.is_none());
        assert!(echoes(&observer));
    }

    #[test]
    fn a_file_is_not_hidden() {
        let file = tempfile::tempfile().unwrap();
        let mut watched = false;
        assert!(HiddenInput::hide(file.into(), |_| watched = true).is_none());
        assert!(!watched);
    }

    #[test]
    fn without_a_runtime_nothing_watches_for_interrupts() {
        // Outside a tokio runtime no SIGINT handler is installed (installing
        // one here would swallow Ctrl-C for the rest of the test run).
        let (_master, slave, _observer) = terminal();
        let terminal = Arc::new(HiddenTerminal {
            fd: slave,
            original: Mutex::new(None),
        });
        watch_interrupt(Arc::clone(&terminal));
        assert_eq!(Arc::strong_count(&terminal), 1);
    }
}
