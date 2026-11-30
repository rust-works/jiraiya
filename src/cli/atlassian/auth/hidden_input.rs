//! Hides what is typed at a secret prompt on a terminal (a Unix tty or a
//! Windows console), and puts the terminal back on every way out of the
//! prompt, Ctrl-C included.
//!
//! The guard here is the same on every platform; [`Echo`] is the seam to the
//! operating system, implemented by `tty` (termios) and `console` (the
//! Windows console mode).

use std::io::{self, IsTerminal, Write};
use std::sync::{Arc, Mutex, PoisonError};

#[cfg(windows)]
mod console;
#[cfg(unix)]
mod tty;

#[cfg(windows)]
use console as platform;
#[cfg(unix)]
use tty as platform;

/// A terminal whose echo can be read, turned off and put back.
pub(super) trait Echo: Send + Sync + 'static {
    /// The terminal's settings, saved to be put back.
    type Settings: Send + 'static;

    /// The current settings, or `None` if this is not a terminal.
    fn settings(&self) -> Option<Self::Settings>;

    /// `settings` with echo turned off.
    fn without_echo(settings: &Self::Settings) -> Self::Settings;

    /// Applies `settings`; `false` if the terminal refused them.
    fn apply(&self, settings: &Self::Settings) -> bool;
}

/// Hides standard input when it is a terminal, until the returned guard is
/// dropped. Ctrl-C (or Ctrl-Break on Windows) while it is hidden puts the
/// terminal back and ends the command, since the default action would end it
/// with echo still off: with status 130 on Unix, and `STATUS_CONTROL_C_EXIT`
/// on Windows.
pub(super) fn hide_stdin() -> Option<HiddenInput<impl Echo>> {
    if !io::stdin().is_terminal() {
        return None;
    }
    HiddenInput::hide(platform::stdin()?, watch_interrupt)
}

/// Turns off a terminal's echo until dropped.
pub(super) struct HiddenInput<T: Echo> {
    terminal: Arc<HiddenTerminal<T>>,
}

/// A terminal whose echo is off, and the settings to put back.
struct HiddenTerminal<T: Echo> {
    terminal: T,
    /// `None` once put back, so the terminal is restored at most once whether
    /// the prompt ends or is interrupted.
    original: Mutex<Option<T::Settings>>,
}

impl<T: Echo> HiddenTerminal<T> {
    /// Puts back the saved settings; `false` if they were already put back.
    fn restore(&self) -> bool {
        let original = self
            .original
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        original.is_some_and(|original| {
            let _ = self.terminal.apply(&original);
            true
        })
    }
}

impl<T: Echo> HiddenInput<T> {
    /// Turns off the echo of `terminal`, after handing its saved settings to
    /// `watch`, so no interrupt finds echo off with nothing to restore it.
    /// `None` if `terminal` is not a terminal or refuses the change.
    fn hide(terminal: T, watch: impl FnOnce(Arc<HiddenTerminal<T>>)) -> Option<Self> {
        let original = terminal.settings()?;
        let hidden = T::without_echo(&original);
        let terminal = Arc::new(HiddenTerminal {
            terminal,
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
            if !terminal.terminal.apply(&hidden) {
                // Nothing to put back on an interrupt either.
                original.take();
                return None;
            }
        }
        Some(Self { terminal })
    }
}

impl<T: Echo> Drop for HiddenInput<T> {
    fn drop(&mut self) {
        if self.terminal.restore() {
            // The Enter that ended the secret was not echoed either.
            new_line();
        }
    }
}

/// Ends the command on Ctrl-C (and Ctrl-Break on Windows), putting
/// `terminal` back first if it is still hidden.
///
/// A task on the command's tokio runtime does the work, so it runs on an
/// ordinary thread rather than in a signal or console control handler, and no
/// `unsafe` is needed. Tokio keeps its handler for the rest of the process, so
/// the task outlives the prompt: a later Ctrl-C must still end the command.
/// Without a runtime the prompt still hides its input, and `Drop` restores it
/// on every exit but an interrupt.
fn watch_interrupt<T: Echo>(terminal: Arc<HiddenTerminal<T>>) {
    let Ok(runtime) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let Ok(mut interrupts) = platform::interrupts() else {
        return; // patchcov: coverage ignore-line reason="registering the Ctrl-C handler with tokio fails only if the OS refuses it, which a test cannot provoke"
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
fn interrupted<T: Echo>(terminal: &HiddenTerminal<T>) -> i32 {
    if terminal.restore() {
        // Move off the prompt line, as the hidden Enter would have.
        new_line();
    }
    platform::INTERRUPTED_EXIT_CODE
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

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    /// A terminal that only records its echo, shared with the test through
    /// clones, and can be told to refuse a change.
    #[derive(Clone, Default)]
    struct FakeTerminal {
        /// `None`: not a terminal.
        echo: Arc<Mutex<Option<bool>>>,
        refuse: Arc<AtomicBool>,
        applied: Arc<AtomicUsize>,
    }

    impl FakeTerminal {
        fn echoing() -> Self {
            let terminal = Self::default();
            *terminal.echo.lock().unwrap() = Some(true);
            terminal
        }

        fn echoes(&self) -> bool {
            self.echo.lock().unwrap().unwrap()
        }

        /// Turns echo off behind the guard's back, as another program might.
        fn set_echo(&self, echo: bool) {
            *self.echo.lock().unwrap() = Some(echo);
        }
    }

    impl Echo for FakeTerminal {
        type Settings = bool;

        fn settings(&self) -> Option<bool> {
            *self.echo.lock().unwrap()
        }

        fn without_echo(_: &bool) -> bool {
            false
        }

        fn apply(&self, echo: &bool) -> bool {
            if self.refuse.load(Ordering::SeqCst) {
                return false;
            }
            self.applied.fetch_add(1, Ordering::SeqCst);
            self.set_echo(*echo);
            true
        }
    }

    #[test]
    fn hides_echo_until_dropped() {
        let terminal = FakeTerminal::echoing();
        let hidden = HiddenInput::hide(terminal.clone(), |_| {}).unwrap();
        assert!(!terminal.echoes());

        drop(hidden);
        assert!(terminal.echoes());
        assert_eq!(terminal.applied.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn watcher_gets_the_terminal_before_echo_goes_off() {
        let terminal = FakeTerminal::echoing();
        let mut watched = None;
        let hidden = HiddenInput::hide(terminal.clone(), |hidden| {
            assert!(terminal.echoes(), "echo was off before the watcher was set");
            watched = Some(hidden);
        })
        .unwrap();
        assert!(Arc::ptr_eq(&watched.unwrap(), &hidden.terminal));
    }

    #[test]
    fn an_interrupt_restores_the_terminal_once() {
        let terminal = FakeTerminal::echoing();
        let mut watched = None;
        let hidden = HiddenInput::hide(terminal.clone(), |hidden| watched = Some(hidden)).unwrap();
        let watched = watched.unwrap();

        assert_eq!(interrupted(&watched), platform::INTERRUPTED_EXIT_CODE);
        assert!(terminal.echoes());

        // Neither the prompt's own exit nor a second interrupt touches the
        // terminal again: echo turned off afterwards by someone else stays off.
        terminal.set_echo(false);
        drop(hidden);
        assert_eq!(interrupted(&watched), platform::INTERRUPTED_EXIT_CODE);
        assert!(!terminal.echoes());
    }

    #[test]
    fn an_interrupt_after_the_prompt_leaves_the_terminal_alone() {
        let terminal = FakeTerminal::echoing();
        let mut watched = None;
        let hidden = HiddenInput::hide(terminal.clone(), |hidden| watched = Some(hidden)).unwrap();
        drop(hidden);
        assert!(terminal.echoes());

        terminal.set_echo(false);
        assert_eq!(
            interrupted(&watched.unwrap()),
            platform::INTERRUPTED_EXIT_CODE
        );
        assert!(!terminal.echoes());
    }

    #[test]
    fn an_interrupt_before_echo_goes_off_leaves_it_on() {
        let terminal = FakeTerminal::echoing();
        let hidden = HiddenInput::hide(terminal.clone(), |hidden| {
            assert_eq!(interrupted(&hidden), platform::INTERRUPTED_EXIT_CODE);
        });
        assert!(hidden.is_none());
        assert!(terminal.echoes());
    }

    #[test]
    fn a_non_terminal_is_not_hidden() {
        let terminal = FakeTerminal::default();
        let mut watched = false;
        assert!(HiddenInput::hide(terminal.clone(), |_| watched = true).is_none());
        assert!(!watched);
        assert_eq!(terminal.applied.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_refused_change_leaves_nothing_to_restore() {
        let terminal = FakeTerminal::echoing();
        terminal.refuse.store(true, Ordering::SeqCst);
        let mut watched = None;
        let hidden = HiddenInput::hide(terminal.clone(), |hidden| watched = Some(hidden));
        assert!(hidden.is_none());
        assert!(terminal.echoes());

        // A later interrupt finds nothing to put back.
        terminal.refuse.store(false, Ordering::SeqCst);
        assert_eq!(
            interrupted(&watched.unwrap()),
            platform::INTERRUPTED_EXIT_CODE
        );
        assert_eq!(terminal.applied.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn without_a_runtime_nothing_watches_for_interrupts() {
        // Outside a tokio runtime no Ctrl-C handler is installed (installing
        // one here would swallow Ctrl-C for the rest of the test run).
        let terminal = Arc::new(HiddenTerminal {
            terminal: FakeTerminal::echoing(),
            original: Mutex::new(None),
        });
        watch_interrupt(Arc::clone(&terminal));
        assert_eq!(Arc::strong_count(&terminal), 1);
    }

    #[test]
    fn stdin_is_not_hidden_when_it_is_not_a_terminal() {
        // Under `cargo test` stdin is not a terminal unless run by hand from
        // one, in which case there is nothing to assert. (One expression, so
        // no branch's closing brace counts as a line of its own.)
        assert!(io::stdin().is_terminal() || hide_stdin().is_none());
    }
}
