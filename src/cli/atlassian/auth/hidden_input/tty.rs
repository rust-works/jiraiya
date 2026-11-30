//! The Unix side of the secret prompt: a terminal's echo is the termios
//! `ECHO` flag, and Ctrl-C is SIGINT.

use std::io;
use std::os::fd::{AsFd, OwnedFd};

use nix::sys::termios::{tcgetattr, tcsetattr, LocalFlags, SetArg, Termios};
use tokio::signal::unix::{signal, Signal, SignalKind};

use super::Echo;

/// The exit status a shell reports for a command ended by Ctrl-C (128 + SIGINT).
pub(super) const INTERRUPTED_EXIT_CODE: i32 = 130;

/// A terminal, by file descriptor.
pub(super) struct Tty(OwnedFd);

/// Standard input as a terminal; `None` if its descriptor cannot be duplicated.
pub(super) fn stdin() -> Option<Tty> {
    io::stdin().as_fd().try_clone_to_owned().ok().map(Tty)
}

/// Ctrl-C, as tokio delivers it.
pub(super) fn interrupts() -> io::Result<Signal> {
    signal(SignalKind::interrupt())
}

impl Echo for Tty {
    type Settings = Termios;

    fn settings(&self) -> Option<Termios> {
        tcgetattr(&self.0).ok()
    }

    fn without_echo(settings: &Termios) -> Termios {
        let mut hidden = settings.clone();
        hidden.local_flags.remove(LocalFlags::ECHO);
        hidden
    }

    fn apply(&self, settings: &Termios) -> bool {
        tcsetattr(&self.0, SetArg::TCSANOW, settings).is_ok()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::{interrupted, HiddenInput};
    use super::*;

    use nix::pty::openpty;

    /// A pseudo-terminal: the slave the prompt hides, and a second handle on
    /// it to observe its settings (the master is kept open so it stays usable).
    fn terminal() -> (OwnedFd, Tty, OwnedFd) {
        let pty = openpty(None, None).unwrap();
        let observer = pty.slave.try_clone().unwrap();
        (pty.master, Tty(pty.slave), observer)
    }

    fn echoes(fd: &OwnedFd) -> bool {
        tcgetattr(fd)
            .unwrap()
            .local_flags
            .contains(LocalFlags::ECHO)
    }

    #[test]
    fn hides_a_terminals_echo_until_dropped() {
        let (_master, slave, observer) = terminal();
        assert!(echoes(&observer));

        let hidden = HiddenInput::hide(slave, |_| {}).unwrap();
        assert!(!echoes(&observer));

        drop(hidden);
        assert!(echoes(&observer));
    }

    #[test]
    fn an_interrupt_restores_the_terminal_and_exits_130() {
        let (_master, slave, observer) = terminal();
        let mut watched = None;
        let _hidden = HiddenInput::hide(slave, |terminal| watched = Some(terminal)).unwrap();
        assert!(!echoes(&observer));

        assert_eq!(interrupted(&watched.unwrap()), 130);
        assert!(echoes(&observer));
    }

    #[test]
    fn a_file_is_not_a_terminal() {
        let file = tempfile::tempfile().unwrap();
        assert!(Tty(file.into()).settings().is_none());
    }
}
