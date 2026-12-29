//! Starting the engine when it is not already running.
//!
//! Every client may need to: the window behind its button, the CLI behind
//! `argus-cli start`. Doing it properly took several attempts -- see
//! [`CREATE_BREAKAWAY_FROM_JOB`] -- so it is done once, here.

// The Unix half is not written yet.
#![cfg(windows)]

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use argus_control_server::Client;
use argus_protocol::Request;
use tokio::time::Instant;

/// No console, and not tied to the console of whoever started it.
const DETACHED_PROCESS: u32 = 0x0000_0008;
/// Its own process group, so a Ctrl+C aimed at the UI's group never reaches it.
const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
/// Out of whatever Windows Job object the UI is running in.
///
/// The other two flags are not enough, which was found by watching a
/// "detached" engine die the moment the UI exited. A child process inherits its
/// parent's Job object regardless of console or process group, and when a job
/// configured to kill-on-close closes, every process in it dies. `cargo run`
/// runs programs in exactly such a job, so it can clean up on Ctrl+C -- and so
/// can other launchers. Breaking away is the only way a child outlives a job.
const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
/// `ERROR_ACCESS_DENIED`: what `CreateProcess` returns when asked to break away
/// from a job that does not permit it.
const ERROR_ACCESS_DENIED: i32 = 5;

/// How long a new engine gets to answer. Loading manifests and a state file
/// takes a fraction of a second; a cold disk and a virus scanner take the rest.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// How long one attempt at asking may take, so that a pipe which accepts and
/// then says nothing cannot use up the whole of [`START_TIMEOUT`] unseen.
const ASK_TIMEOUT: Duration = Duration::from_secs(1);

/// Whether an engine is serving `pipe`.
///
/// A reply, not just a connection: the pipe exists before the engine has read
/// its state or opened its port, and it can still fail at either.
pub async fn answers(pipe: &str) -> bool {
    let ask = async { Client::connect(pipe).await?.call(Request::Agents).await };
    matches!(tokio::time::timeout(ASK_TIMEOUT, ask).await, Ok(Ok(_)))
}

/// An engine that has been launched and has not yet answered.
///
/// Held only until it does. After that the window has no claim on it: dropping
/// this drops a handle, not the process.
struct Starting {
    child: Child,
    log: PathBuf,
    /// How long the log was before this engine wrote to it. The file is shared
    /// by every engine there has been, and the last one's troubles are not this
    /// one's.
    log_from: u64,
}

impl Starting {
    /// Why the engine stopped, if it has.
    fn failure(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok().flatten()?;
        let mut said = Vec::new();
        if let Ok(mut log) = File::open(&self.log) {
            let _ = log.seek(SeekFrom::Start(self.log_from));
            let _ = log.read_to_end(&mut said);
        }
        let said = reason(&String::from_utf8_lossy(&said));
        Some(match said {
            Some(reason) => format!("the engine could not start: {reason}"),
            None => format!(
                "the engine stopped as it started ({status}); its log is {}",
                self.log.display()
            ),
        })
    }
}

/// The error an engine printed on its way out, on one line.
///
/// `anyhow` prints a failed `main` as `Error: what went wrong`, then a
/// `Caused by:` list, one cause to a line. The window has one line to say it in.
fn reason(log: &str) -> Option<String> {
    // Only at the start of a line: a cause may well say "Error: " itself.
    let (at, start) = log
        .match_indices("Error: ")
        .filter(|(at, _)| *at == 0 || log[..*at].ends_with('\n'))
        .last()?;
    let error = &log[at + start.len()..];
    let parts: Vec<&str> = error
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "Caused by:")
        // Two causes or more are numbered.
        .map(|line| match line.split_once(": ") {
            Some((n, cause)) if n.parse::<u32>().is_ok() => cause,
            _ => line,
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(": "))
}

/// Knows where the engine binary and its manifests are.
pub struct EngineLauncher {
    exe: PathBuf,
    manifests: Option<PathBuf>,
}

impl EngineLauncher {
    /// Look beside this executable for `argus-engine.exe`, and upward from it
    /// for a `manifests` directory.
    ///
    /// Installed, all three binaries and `manifests\` sit in one folder, and
    /// the search finds it at its first step. In development both binaries are
    /// built into the same `target\debug`, and the repository's `manifests\` is
    /// a few directories up. `ARGUS_MANIFESTS` overrides either.
    pub fn locate() -> io::Result<Self> {
        let here = std::env::current_exe()?;
        let dir = here.parent().unwrap_or(Path::new("."));
        let exe = dir.join("argus-engine.exe");

        let manifests = std::env::var_os("ARGUS_MANIFESTS")
            .map(PathBuf::from)
            .or_else(|| {
                dir.ancestors()
                    .map(|a| a.join("manifests"))
                    .find(|m| m.is_dir())
            });

        Ok(Self { exe, manifests })
    }

    /// Start the engine and wait until it answers.
    ///
    /// Waiting is what makes a failure visible. The engine is detached with its
    /// output in a log file, so one that stopped at once -- a port in use, a
    /// broken manifest -- otherwise looks exactly like nothing having happened.
    pub async fn start_and_wait(&self, pipe: &str, quic: Option<&str>) -> anyhow::Result<()> {
        let mut starting = self.start(pipe, quic)?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if answers(pipe).await {
                return Ok(());
            }
            if let Some(reason) = starting.failure() {
                anyhow::bail!(reason);
            }
            if Instant::now() >= deadline {
                anyhow::bail!("the engine was started but has not answered in {START_TIMEOUT:?}");
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Launch the engine, detached, so it outlives this window.
    ///
    /// This is the daemon/client split doing its job. The engine is started as
    /// its own process, with no console and in its own process group, so
    /// closing the UI -- or the UI crashing -- leaves every agent running. The
    /// next time the UI opens, it simply connects to the engine that is already
    /// there.
    ///
    /// The engine's own log goes to `engine.log` beside its state file, since a
    /// detached process has nowhere else to write.
    ///
    /// With `quic`, the engine also accepts invited watchers at that address.
    fn start(&self, pipe: &str, quic: Option<&str>) -> anyhow::Result<Starting> {
        use anyhow::Context;

        if !self.exe.is_file() {
            anyhow::bail!(
                "argus-engine.exe was not found next to the UI at {} -- build it with \
                 `cargo build -p argus-engine`",
                self.exe.display()
            );
        }

        let log_path = log_path();
        if let Some(dir) = log_path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path)
            .with_context(|| format!("could not open {}", log_path.display()))?;
        let log_from = log.metadata()?.len();

        let mut command = Command::new(&self.exe);
        command.arg("--pipe").arg(pipe);
        if let Some(manifests) = &self.manifests {
            command.arg("--manifests").arg(manifests);
        }
        if let Some(addr) = quic {
            command.arg("--quic").arg(addr);
        }
        // Lets a test or a second UI run against a scratch state file instead
        // of the real one. Like every ARGUS_ variable, never passed on to agents.
        if let Some(state) = std::env::var_os("ARGUS_STATE") {
            command.arg("--state").arg(state);
        }
        // A session spawned without a folder runs in the engine's, and the
        // engine is remembered as having run there. Started from the Start
        // menu, the UI's own working directory is wherever Explorer chose --
        // often System32 -- so the engine starts in the user's home instead.
        if let Some(home) = std::env::var_os("USERPROFILE").filter(|h| Path::new(h).is_dir()) {
            command.current_dir(home);
        }
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);

        // Ask to leave the UI's Job object. A job that does not permit
        // breakaway refuses the whole CreateProcess call with access-denied, so
        // in that case start the engine anyway, inside the job -- it works, it
        // just will not outlive whatever owns the job. That only happens under
        // launchers like `cargo run`; started from the Start menu or Explorer,
        // the UI is in no job at all and the breakaway is simply a no-op.
        let detached = DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP;
        command.creation_flags(detached | CREATE_BREAKAWAY_FROM_JOB);
        let spawned = match command.spawn() {
            Err(e) if e.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
                eprintln!(
                    "[argus-app] could not break the engine out of this process's Job \
                     object; it will stop when whatever launched the UI stops"
                );
                command.creation_flags(detached);
                command.spawn()
            }
            other => other,
        };

        // Watched only until it answers. The UI does not own the engine and must
        // not kill it on exit or hold it open.
        let child = spawned.with_context(|| format!("could not start {}", self.exe.display()))?;
        Ok(Starting {
            child,
            log: log_path,
            log_from,
        })
    }
}

fn log_path() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(dir) => PathBuf::from(dir).join("Argus").join("engine.log"),
        None => PathBuf::from(".argus").join("engine.log"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_failed_start_is_told_on_one_line() {
        let log = "[argus-engine] agents: claude-code, shell\n\
                   Error: could not bind 192.0.2.55:4433\n\n\
                   Caused by:\n    \
                   The requested address is not valid in its context. (os error 10049)\n";
        assert_eq!(
            reason(log).as_deref(),
            Some(
                "could not bind 192.0.2.55:4433: The requested address is not valid \
                 in its context. (os error 10049)"
            )
        );
    }

    #[test]
    fn numbered_causes_lose_their_numbers_and_addresses_keep_their_colons() {
        let log = "Error: in C:\\Argus\\manifests\\shell.json\n\n\
                   Caused by:\n    0: could not parse the manifest\n    1: expected `,` at line 4\n";
        assert_eq!(
            reason(log).as_deref(),
            Some(
                "in C:\\Argus\\manifests\\shell.json: could not parse the manifest: \
                 expected `,` at line 4"
            )
        );
    }

    #[test]
    fn a_cause_that_says_error_itself_does_not_cut_the_story_short() {
        let log = "Error: could not write the state file\n\nCaused by:\n    Disk Error: full\n";
        assert_eq!(
            reason(log).as_deref(),
            Some("could not write the state file: Disk Error: full")
        );
    }

    #[test]
    fn an_engine_that_said_nothing_gives_no_reason() {
        assert_eq!(reason("[argus-engine] agents: shell\n"), None);
    }
}
