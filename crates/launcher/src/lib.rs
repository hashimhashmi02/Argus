//! Starting the engine when it is not already running.
//!
//! Every client may need to: the window behind its button, the CLI behind
//! `argus-cli start`. Doing it properly took several attempts -- see `detach.rs`
//! -- so it is done once, here.

use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use argus_control_server::Client;
use argus_protocol::Request;
use tokio::time::Instant;

mod detach;

/// How long a new engine gets to answer. Loading manifests and a state file
/// takes a fraction of a second; a cold disk and a virus scanner take the rest.
const START_TIMEOUT: Duration = Duration::from_secs(10);

/// How long an engine that has agreed to stop gets to do it.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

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

/// Wait until nothing serves `pipe` any more. False if something still does after
/// [`STOP_TIMEOUT`].
///
/// An engine answers `shutdown` and exits a moment later, so that the answer can
/// be delivered. Until then it looks like any running engine, and whoever wants to
/// start the next one has to be able to tell when it is safe to.
pub async fn wait_until_gone(pipe: &str) -> bool {
    let deadline = Instant::now() + STOP_TIMEOUT;
    while answers(pipe).await {
        if Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    true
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
#[derive(Debug, Clone)]
pub struct EngineLauncher {
    exe: PathBuf,
    /// `None` leaves it to the engine, which knows where to look for its own.
    manifests: Option<PathBuf>,
    /// `None` for the engine's own default.
    state: Option<PathBuf>,
    log: PathBuf,
}

impl EngineLauncher {
    /// Look beside this executable for the engine, and upward from it
    /// for a `manifests` directory.
    ///
    /// Installed, all three binaries and `manifests\` sit in one folder, and
    /// the search finds it at its first step. In development both binaries are
    /// built into the same `target\debug`, and the repository's `manifests\` is
    /// a few directories up. `ARGUS_MANIFESTS` overrides either.
    pub fn locate() -> io::Result<Self> {
        let here = std::env::current_exe()?;
        let dir = here.parent().unwrap_or(Path::new("."));
        let exe = dir.join(format!("argus-engine{}", std::env::consts::EXE_SUFFIX));

        let manifests = std::env::var_os("ARGUS_MANIFESTS")
            .map(PathBuf::from)
            .or_else(|| {
                dir.ancestors()
                    .map(|a| a.join("manifests"))
                    .find(|m| m.is_dir())
            });

        Ok(Self {
            exe,
            manifests,
            // Lets a test or a second client run against a scratch state file
            // instead of the real one. Like every ARGUS_ variable, never passed on
            // to agents.
            state: std::env::var_os("ARGUS_STATE").map(PathBuf::from),
            log: default_log_path(),
        })
    }

    /// Launch the engine at `exe`, with everything it reads and writes in `dir`.
    ///
    /// For tests, which must not touch the real session list.
    pub fn scratch(exe: impl Into<PathBuf>, manifests: impl Into<PathBuf>, dir: &Path) -> Self {
        Self {
            exe: exe.into(),
            manifests: Some(manifests.into()),
            state: Some(dir.join("state.json")),
            log: dir.join("engine.log"),
        }
    }

    /// Where a launched engine writes its log.
    pub fn log_path(&self) -> &Path {
        &self.log
    }

    /// Start the engine and wait until it answers.
    ///
    /// Waiting is what makes a failure visible. The engine is detached with its
    /// output in a log file, so one that stopped at once -- a port in use, a
    /// broken manifest -- otherwise looks exactly like nothing having happened.
    ///
    /// Returns the engine's process id.
    pub async fn start_and_wait(&self, pipe: &str, quic: Option<&str>) -> anyhow::Result<u32> {
        let mut starting = self.start(pipe, quic)?;
        let deadline = Instant::now() + START_TIMEOUT;
        loop {
            if answers(pipe).await {
                return Ok(starting.child.id());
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
                "the engine was not found at {} -- build it with `cargo build -p argus-engine`",
                self.exe.display()
            );
        }

        if let Some(dir) = self.log.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let log = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.log)
            .with_context(|| format!("could not open {}", self.log.display()))?;
        let log_from = log.metadata()?.len();

        let mut command = Command::new(&self.exe);
        command.arg("--pipe").arg(pipe);
        if let Some(manifests) = &self.manifests {
            // Absolute, because the engine is about to run in another folder.
            command
                .arg("--manifests")
                .arg(std::path::absolute(manifests)?);
        }
        if let Some(addr) = quic {
            command.arg("--quic").arg(addr);
        }
        if let Some(state) = &self.state {
            command.arg("--state").arg(std::path::absolute(state)?);
        }
        // A session spawned without a folder runs in the engine's, and the
        // engine is remembered as having run there. Started from the Start
        // menu, the UI's own working directory is wherever Explorer chose --
        // often System32 -- so the engine starts in the user's home instead.
        if let Some(home) = home() {
            command.current_dir(home);
        }
        command
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log);

        // Watched only until it answers. A client does not own the engine and must
        // not kill it on exit or hold it open.
        let child = detach::spawn(&mut command)
            .with_context(|| format!("could not start {}", self.exe.display()))?;
        Ok(Starting {
            child,
            log: self.log.clone(),
            log_from,
        })
    }
}

/// The user's home folder, if there is one.
fn home() -> Option<PathBuf> {
    let name = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(name)
        .map(PathBuf::from)
        .filter(|dir| dir.is_dir())
}

/// `engine.log` beside the state file the engine will use.
///
/// Without `LOCALAPPDATA` the engine falls back to `.argus` in the folder it runs
/// in, and [`EngineLauncher::start`] runs it in the user's home.
fn default_log_path() -> PathBuf {
    match std::env::var_os("LOCALAPPDATA") {
        Some(dir) => PathBuf::from(dir).join("Argus"),
        None => home().unwrap_or_default().join(".argus"),
    }
    .join("engine.log")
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
