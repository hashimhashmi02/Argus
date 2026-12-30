//! Starting a process that does not go down with whoever started it.
//!
//! The one thing here that differs between platforms. What is wanted is the same
//! on both: no terminal, no signals meant for the parent, and no lifetime tied to
//! the parent's.

pub use platform::spawn;

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use std::process::{Child, Command};

    use windows_sys::Win32::Foundation::{HANDLE_FLAG_INHERIT, SetHandleInformation};

    /// No console, and not tied to the console of whoever started it.
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    /// Its own process group, so a Ctrl+C aimed at the client's never reaches it.
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    /// Out of whatever Windows Job object the client is running in.
    ///
    /// The other two flags are not enough, which was found by watching a
    /// "detached" engine die the moment the UI exited. A child process inherits
    /// its parent's Job object regardless of console or process group, and when a
    /// job configured to kill-on-close closes, every process in it dies.
    /// `cargo run` runs programs in exactly such a job, so it can clean up on
    /// Ctrl+C -- and so can other launchers. Breaking away is the only way a child
    /// outlives a job.
    const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
    /// `ERROR_ACCESS_DENIED`: what `CreateProcess` returns when asked to break
    /// away from a job that does not permit it.
    const ERROR_ACCESS_DENIED: i32 = 5;

    /// Stop children from inheriting this process's own input and output.
    ///
    /// Giving a child other handles for its three streams is not enough. Windows
    /// has one switch for a whole `CreateProcess` call, "inherit handles", and the
    /// standard library has to turn it on to pass those three. Every other
    /// inheritable handle goes along, and the ones a shell gave this process are
    /// inheritable. So in `$x = argus-cli start` the engine would hold the far end
    /// of the pipe the shell is reading, and the shell would wait for the engine to
    /// exit: hours, or days.
    ///
    /// Harmless to anything else this process starts. A child meant to share its
    /// streams is given duplicates made for the purpose.
    fn keep_own_output() {
        for handle in [
            io::stdin().as_raw_handle(),
            io::stdout().as_raw_handle(),
            io::stderr().as_raw_handle(),
        ] {
            // A window has none of them, which is not a failure, and there is
            // nothing to be done about any other.
            if !handle.is_null() {
                // SAFETY: changes one flag on a handle this process owns and does
                // not close it.
                unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, 0) };
            }
        }
    }

    /// Start `command` detached.
    pub fn spawn(command: &mut Command) -> io::Result<Child> {
        keep_own_output();

        // A job that does not permit breakaway refuses the whole CreateProcess
        // call with access-denied, so in that case start the engine anyway, inside
        // the job -- it works, it just will not outlive whatever owns the job.
        // That only happens under launchers like `cargo run`; started from the
        // Start menu or a terminal, a client is in no such job and the breakaway
        // is simply a no-op.
        let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(detached | CREATE_BREAKAWAY_FROM_JOB);
        match command.spawn() {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                eprintln!(
                    "warning: could not break the engine out of this process's Job \
                     object; it will stop when whatever launched this stops"
                );
                command.creation_flags(detached);
                command.spawn()
            }
            other => other,
        }
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::unix::process::CommandExt;
    use std::process::{Child, Command};

    /// Start `command` detached.
    ///
    /// `setsid` is the whole of it: a new session has no controlling terminal, so
    /// closing the one this was typed into sends the engine no SIGHUP, and Ctrl+C
    /// there sends it no SIGINT. A process group of its own would stop only the
    /// second.
    pub fn spawn(command: &mut Command) -> io::Result<Child> {
        // SAFETY: runs in the child between fork and exec, where only
        // async-signal-safe calls are allowed. `setsid` is one, and reading
        // `errno` allocates nothing.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        command.spawn()
    }
}
