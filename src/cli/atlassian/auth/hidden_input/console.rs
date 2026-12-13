//! The Windows side of the secret prompt: a console's echo is the
//! `ENABLE_ECHO_INPUT` bit of its input mode, and an interrupt is the
//! console's `CTRL_C_EVENT` or `CTRL_BREAK_EVENT`.
//!
//! This module holds two of the crate's `unsafe` calls, the console-mode ones
//! (ADR-0011, `docs/adrs/adr-0011.md`; the other is in
//! `utils/checked_file.rs`). Everything else here, the handle and the Ctrl-C
//! handler included, goes through safe std and tokio APIs.

use std::io;
use std::os::windows::io::{AsHandle, AsRawHandle, OwnedHandle};

use tokio::signal::windows::{ctrl_break, ctrl_c, CtrlBreak, CtrlC};
use windows_sys::Win32::Foundation::STATUS_CONTROL_C_EXIT;
use windows_sys::Win32::System::Console::{
    GetConsoleMode, SetConsoleMode, CONSOLE_MODE, ENABLE_ECHO_INPUT,
};

use super::Echo;

/// The exit status of a Windows process ended by Ctrl-C or Ctrl-Break, as
/// the default console control handler would have ended it.
pub(super) const INTERRUPTED_EXIT_CODE: i32 = STATUS_CONTROL_C_EXIT;

/// A console input buffer, by handle.
pub(super) struct Console(OwnedHandle);

/// Standard input's handle; `None` if it cannot be duplicated. Whether it is
/// a console is only known once [`Echo::settings`] asks for its mode.
pub(super) fn stdin() -> Option<Console> {
    io::stdin()
        .as_handle()
        .try_clone_to_owned()
        .ok()
        .map(Console)
}

/// Ctrl-C and Ctrl-Break, as tokio delivers them through its console control
/// handler. Both end a process by default, and the console's mode is shared
/// with the shell, so either would leave the shell's input hidden.
pub(super) struct Interrupts {
    ctrl_c: CtrlC,
    ctrl_break: CtrlBreak,
}

impl Interrupts {
    /// The next Ctrl-C or Ctrl-Break; `None` once tokio stops delivering them.
    pub(super) async fn recv(&mut self) -> Option<()> {
        tokio::select! {
            event = self.ctrl_c.recv() => event,
            event = self.ctrl_break.recv() => event,
        }
    }
}

/// Starts listening for Ctrl-C and Ctrl-Break.
pub(super) fn interrupts() -> io::Result<Interrupts> {
    Ok(Interrupts {
        ctrl_c: ctrl_c()?,
        ctrl_break: ctrl_break()?,
    })
}

impl Echo for Console {
    type Settings = CONSOLE_MODE;

    /// The console's input mode; `None` for a pipe, a file or anything else
    /// that is not a console input buffer.
    #[allow(unsafe_code)]
    fn settings(&self) -> Option<CONSOLE_MODE> {
        let mut mode: CONSOLE_MODE = 0;
        // SAFETY: the handle is owned by `self`, so it stays open for the
        // call, and `mode` is a live, writable `CONSOLE_MODE` that the call
        // only writes. A handle that is not a console makes the call fail
        // (return 0); it does not make it unsound.
        let ok = unsafe { GetConsoleMode(self.0.as_raw_handle(), &raw mut mode) };
        (ok != 0).then_some(mode)
    }

    fn without_echo(mode: &CONSOLE_MODE) -> CONSOLE_MODE {
        mode & !ENABLE_ECHO_INPUT
    }

    #[allow(unsafe_code)]
    fn apply(&self, mode: &CONSOLE_MODE) -> bool {
        // SAFETY: the handle is owned by `self`, so it stays open for the
        // call, and the mode is passed by value. A mode the console does not
        // accept makes the call fail (return 0); it does not make it unsound.
        unsafe { SetConsoleMode(self.0.as_raw_handle(), *mode) != 0 }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used)]
mod tests {
    use super::super::{interrupted, HiddenInput};
    use super::*;

    use std::fs::{File, OpenOptions};

    /// The process's console input buffer, if it has a console (a test runner
    /// may have none, and then there is nothing real to check).
    fn console() -> Option<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .open("CONIN$")
            .ok()
    }

    fn mode(console: &File) -> CONSOLE_MODE {
        Console(console.try_clone().unwrap().into())
            .settings()
            .unwrap()
    }

    #[test]
    fn interrupted_exit_code_is_status_control_c_exit() {
        assert_eq!(INTERRUPTED_EXIT_CODE as u32, 0xC000_013A);
    }

    #[test]
    fn without_echo_clears_only_the_echo_bit() {
        let mode = ENABLE_ECHO_INPUT | 0x1 | 0x2;
        assert_eq!(Console::without_echo(&mode), 0x1 | 0x2);
        assert_eq!(Console::without_echo(&0x1), 0x1);
    }

    #[test]
    fn a_file_is_not_a_console() {
        let file = tempfile::tempfile().unwrap();
        let console = Console(file.into());
        assert!(console.settings().is_none());
        let mut watched = false;
        assert!(HiddenInput::hide(console, |_| watched = true).is_none());
        assert!(!watched);
    }

    #[test]
    fn a_pipe_is_not_a_console() {
        let (reader, _writer) = io::pipe().unwrap();
        assert!(Console(reader.into()).settings().is_none());
    }

    #[test]
    fn hides_a_consoles_echo_until_dropped_or_interrupted() {
        let Some(input) = console() else {
            eprintln!("no console attached: the real-console check was skipped");
            return;
        };
        let before = mode(&input);

        let hidden = HiddenInput::hide(Console(input.try_clone().unwrap().into()), |_| {})
            .expect("the console refused to turn echo off");
        assert_eq!(mode(&input), before & !ENABLE_ECHO_INPUT);
        drop(hidden);
        assert_eq!(mode(&input), before);

        let mut watched = None;
        let _hidden = HiddenInput::hide(Console(input.try_clone().unwrap().into()), |t| {
            watched = Some(t);
        })
        .unwrap();
        assert_eq!(interrupted(&watched.unwrap()), INTERRUPTED_EXIT_CODE);
        assert_eq!(mode(&input), before);
        eprintln!("console mode {before:#x}: echo turned off and restored");
    }
}
