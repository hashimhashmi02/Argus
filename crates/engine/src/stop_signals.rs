//! The ways an operating system asks this process to stop.
//!
//! Ctrl+C is only the best known. Closing the terminal window, Ctrl+Break, a
//! service manager and a plain `kill` all mean the same thing, and what each
//! does to a process that is not listening is end it on the spot. That costs
//! the last second of the session list: an agent that had just finished comes
//! back as `lost`. So every one of them is answered the way Ctrl+C is, by
//! stopping, which saves on the way out.
//!
//! None of this reaches an engine started from the window on Windows. It has no
//! console, so there is nothing to close and nowhere to press a key, and
//! signing out ends it without a word. The save every second is what covers it.

pub use platform::StopSignals;

#[cfg(windows)]
mod platform {
    use std::io;

    use tokio::signal::windows::{
        CtrlBreak, CtrlC, CtrlClose, CtrlShutdown, ctrl_break, ctrl_c, ctrl_close, ctrl_shutdown,
    };

    /// Listening from the moment it is made, not from the first `recv`.
    ///
    /// `CTRL_LOGOFF_EVENT` is missing on purpose. Windows sends it only to
    /// services, whenever *any* user signs out, and does not say which one. An
    /// engine that stopped for it would drop its agents because somebody else
    /// went home.
    pub struct StopSignals {
        ctrl_c: CtrlC,
        ctrl_break: CtrlBreak,
        /// The console window was closed. Windows allows about five seconds
        /// from here before it ends the process regardless.
        close: CtrlClose,
        /// The machine is shutting down. Like sign-out, only services hear it.
        shutdown: CtrlShutdown,
    }

    impl StopSignals {
        pub fn listen() -> io::Result<Self> {
            Ok(Self {
                ctrl_c: ctrl_c()?,
                ctrl_break: ctrl_break()?,
                close: ctrl_close()?,
                shutdown: ctrl_shutdown()?,
            })
        }

        /// Wait for any of them, and say which it was.
        pub async fn recv(&mut self) -> &'static str {
            tokio::select! {
                Some(()) = self.ctrl_c.recv() => "Ctrl+C",
                Some(()) = self.ctrl_break.recv() => "Ctrl+Break",
                Some(()) = self.close.recv() => "its console was closed",
                Some(()) = self.shutdown.recv() => "Windows is shutting down",
                // Every stream has ended, so no signal can come. That is not
                // the same as one having come.
                else => std::future::pending().await,
            }
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::{io, mem, ptr};

    use tokio::signal::unix::{Signal, SignalKind, signal};

    /// Listening from the moment it is made, not from the first `recv`.
    pub struct StopSignals {
        interrupt: Signal,
        /// What `kill`, systemd and launchd send.
        terminate: Signal,
        /// The terminal was closed. `None` when whoever started the engine
        /// asked for that to be ignored.
        hangup: Option<Signal>,
    }

    impl StopSignals {
        pub fn listen() -> io::Result<Self> {
            Ok(Self {
                interrupt: signal(SignalKind::interrupt())?,
                terminate: signal(SignalKind::terminate())?,
                // `nohup` works by starting a program with SIGHUP already
                // ignored. Listening replaces that, and closing the terminal
                // would then stop the very engine it was meant to protect.
                hangup: if is_ignored(libc::SIGHUP)? {
                    None
                } else {
                    Some(signal(SignalKind::hangup())?)
                },
            })
        }

        /// Wait for any of them, and say which it was.
        pub async fn recv(&mut self) -> &'static str {
            let hangup = async {
                match &mut self.hangup {
                    Some(hangup) => hangup.recv().await,
                    None => None,
                }
            };
            tokio::select! {
                Some(()) = self.interrupt.recv() => "Ctrl+C",
                Some(()) = self.terminate.recv() => "SIGTERM",
                Some(()) = hangup => "its terminal was closed",
                // Every stream has ended, so no signal can come. That is not
                // the same as one having come.
                else => std::future::pending().await,
            }
        }
    }

    /// Whether this process was started with `signum` ignored.
    fn is_ignored(signum: libc::c_int) -> io::Result<bool> {
        // SAFETY: `sigaction` is plain data, for which all zeroes is a valid
        // value. A null new action makes the call a query: it changes nothing
        // and writes only to `current`, which outlives it.
        unsafe {
            let mut current: libc::sigaction = mem::zeroed();
            if libc::sigaction(signum, ptr::null(), &mut current) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(current.sa_sigaction == libc::SIG_IGN)
        }
    }
}
