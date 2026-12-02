//! One live agent process: PTY, emulator, manifest and reducer, tied together.
//!
//! # What this crate is
//!
//! Steps 1 to 3 each solved one problem in isolation and were deliberately kept
//! ignorant of each other: the PTY layer knows nothing about agents, the
//! emulator knows nothing about PTYs, the manifest knows nothing about screens
//! as a type, and the reducer knows nothing about anything. This crate is where
//! they meet, and it is the only place that knows the shape of the whole
//! pipeline:
//!
//! ```text
//! ConPTY bytes -> emulator -> screen -> manifest rules -> reducer -> status
//!                     |                                      ^
//!                     +---- write-backs to the PTY           |
//!                                            hook signals ---+
//! ```
//!
//! # The loop
//!
//! A [`Session`] is one `tokio` task owning one child process. It wakes on
//! three things: output from the child, a command from a client, or a timer
//! tick — and re-evaluates its status on every one of them.
//!
//! The tick is not a detail. A debounce is a claim about *elapsed time* ("idle
//! must hold for 750ms before I believe it"), and elapsed time passes whether or
//! not the child says anything. A loop that only woke on bytes would pin a
//! session at "working" from the moment it genuinely went quiet — exactly the
//! case the debounce exists to resolve.
//!
//! # Where the clock lives
//!
//! Here, and nowhere below. `argus-reducer` takes time as a parameter and never
//! reads it, which is what lets its whole test suite run without sleeping.
//! [`SessionTask`](task::SessionTask) holds the one `Instant` and converts it
//! into a [`Timestamp`](argus_reducer::Timestamp) on each pass. Pushing the
//! clock read to the edge is the point of the design, and this is the edge.
//!
//! # Example
//!
//! ```no_run
//! use std::sync::Arc;
//! use argus_manifest::Agent;
//! use argus_session::{Session, SessionConfig};
//!
//! # async fn example() -> anyhow::Result<()> {
//! let agent = Arc::new(Agent::from_path("manifests/shell.json")?);
//! let session = Session::spawn(agent, SessionConfig::default())?;
//! let mut handle = session.handle();
//!
//! while handle.changed().await {
//!     let snapshot = handle.snapshot();
//!     println!("{:?}: {}", snapshot.status, snapshot.screen.line(0));
//! }
//! # Ok(())
//! # }
//! ```

use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context, Result, bail};
use argus_manifest::{Agent, Start};
use argus_pty::{ConPtyProcess, SpawnConfig};
use tokio::sync::{mpsc, watch};

mod config;
mod handle;
mod reader;
mod snapshot;
mod stream;
mod task;

pub use config::SessionConfig;
pub use handle::SessionHandle;
pub use snapshot::SessionSnapshot;
pub use stream::{Repaint, STREAM_DEPTH, StreamItem, Watch};

/// How many commands may be queued before a caller is made to wait.
///
/// Small on purpose. Commands are keystrokes and resizes; a client that is
/// thousands of them ahead of the session has lost track of what it is doing,
/// and making it wait is a better answer than growing a queue of input that will
/// arrive long after the screen it was meant for.
const COMMAND_DEPTH: usize = 32;

/// Environment variables no agent inherits, whatever its manifest says.
///
/// Two kinds. `ARGUS_` is Argus's own identity -- the orchestrator's, not the
/// orchestrated's -- and used to be scrubbed only when a manifest remembered to
/// list it. The rest identify, or connect to, a Claude Code session that
/// started the engine: a developer running `argus-engine` from a Claude Code
/// terminal, or the desktop app's own sessions, hands all of these down. They
/// are that session's ids, its account and email, and a socket and token that
/// talk to the app hosting it. Every agent, shells included, would inherit
/// them. And `CLAUDECODE` alone is enough to make a `claude` agent believe it
/// is nested inside another session.
///
/// Identity and connections only, not configuration. `CLAUDE_CODE_USE_BEDROCK`
/// and its kind are settings a user may set on purpose for the agents Argus
/// runs, and they pass through. The test beside this list pins both sides.
pub const ALWAYS_SCRUBBED: &[&str] = &[
    "ARGUS_",
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_",
    "CLAUDE_CODE_HOST_",
    "CLAUDE_CODE_CHILD_",
    "CLAUDE_CODE_MESSAGING_",
    "CLAUDE_CODE_ENTRYPOINT",
    "CLAUDE_CODE_SSE_PORT",
    "CLAUDE_CODE_SDK_",
    "CLAUDE_AGENT_SDK_",
    "CLAUDE_CODE_ACCOUNT_",
    "CLAUDE_CODE_ORGANIZATION_",
    "CLAUDE_CODE_USER_EMAIL",
    "CLAUDE_PID",
    "AI_AGENT",
];

/// What to scrub for an agent: [`ALWAYS_SCRUBBED`], then its manifest's own.
fn scrub_prefixes(from_manifest: &[String]) -> Vec<String> {
    let mut prefixes: Vec<String> = ALWAYS_SCRUBBED.iter().map(|p| p.to_string()).collect();
    for prefix in from_manifest {
        if !prefixes.iter().any(|p| p.eq_ignore_ascii_case(prefix)) {
            prefixes.push(prefix.clone());
        }
    }
    prefixes
}

/// A running agent session.
///
/// Dropping a `Session` does **not** kill the child: the task holds everything
/// it needs and keeps running. That is the daemon/client split showing up in a
/// type — a session has to survive the thing that was watching it going away.
/// Use [`SessionHandle::kill`] to actually stop it.
pub struct Session {
    handle: SessionHandle,
    task: tokio::task::JoinHandle<()>,
    agent_session: Option<String>,
}

impl Session {
    /// Launch the agent described by `agent` and start driving it.
    ///
    /// Must be called from inside a `tokio` runtime.
    pub fn spawn(agent: Arc<Agent>, config: SessionConfig) -> Result<Self> {
        let manifest = agent.manifest();

        let agent_session = match (&config.agent_session, config.start) {
            (Some(id), _) => Some(id.clone()),
            (None, _) if !agent.wants_session_uuid() => None,
            (None, Start::New) => Some(uuid::Uuid::new_v4().to_string()),
            // Making one up here would ask the agent for a conversation that
            // never existed.
            (None, Start::Resume) => bail!(
                "agent `{}` resumes a conversation by its id, and none was given",
                manifest.id
            ),
        };
        let args = agent
            .args(config.start, agent_session.as_deref())
            .with_context(|| format!("agent `{}` has no `resume` in its manifest", manifest.id))?;

        let program = agent.program().with_context(|| {
            format!(
                "agent `{}` does not say how to start on {}; add `launch.on.{}` to its manifest",
                manifest.id,
                std::env::consts::OS,
                std::env::consts::OS,
            )
        })?;

        let mut spawn_config = SpawnConfig::new(program)
            .args(args)
            .size(config.cols, config.rows);
        spawn_config.scrub_env_prefixes = scrub_prefixes(&manifest.env_scrub_prefixes);
        if let Some(cwd) = &config.cwd {
            spawn_config = spawn_config.cwd(cwd);
        }

        let spawned = ConPtyProcess::spawn(&spawn_config)
            .with_context(|| format!("failed to start agent `{}`", manifest.id))?;

        let emulator = argus_terminal_emu::TerminalEmulator::new(config.cols, config.rows);
        let pid = spawned.process.process_id();
        let (snapshot_tx, snapshot_rx) =
            watch::channel(SessionSnapshot::initial(emulator.screen(), pid));

        // The reader thread is detached rather than joined. Its lifetime is
        // already tied to the pseudo-console's: the session task closes the
        // console on exit, the read returns EOF, and the thread ends. Joining it
        // would mean a blocking `join` somewhere on the async side -- exactly the
        // thing this design exists to avoid -- in exchange for nothing.
        let (bytes_rx, _reader_thread) = reader::spawn_reader(spawned.reader);
        let (command_tx, command_rx) = mpsc::channel(COMMAND_DEPTH);

        // Read once and shared, so the task's `since` and the handle's `age` are
        // measured from the same instant. See `SessionHandle::status_age`.
        let started = Instant::now();

        let session_task =
            task::SessionTask::new(agent, config, spawned.process, snapshot_tx, started);
        let task = tokio::spawn(session_task.run(bytes_rx, command_rx));

        Ok(Self {
            handle: SessionHandle::new(command_tx, snapshot_rx, started),
            task,
            agent_session,
        })
    }

    /// The agent's own conversation id, if its manifest uses one.
    ///
    /// Made up at a fresh start, so whoever means to resume this session
    /// later has to keep it.
    pub fn agent_session(&self) -> Option<&str> {
        self.agent_session.as_deref()
    }

    /// A cloneable handle for reading status and sending input.
    pub fn handle(&self) -> SessionHandle {
        self.handle.clone()
    }

    /// Wait for the child to exit and the session to finish draining.
    pub async fn wait(self) -> Result<()> {
        self.task.await.context("session task panicked")
    }
}

#[cfg(test)]
mod tests {
    use super::{ALWAYS_SCRUBBED, scrub_prefixes};
    use argus_pty::is_scrubbed;

    /// Every variable a Claude Code desktop session handed to a shell it
    /// started, as observed on 2026-12-02 with Claude Code 2.1, sorted by
    /// whether an agent may have it. Values omitted; only names matter.
    const IDENTITY: &[&str] = &[
        "CLAUDECODE",
        "CLAUDE_CODE_SESSION_ID",
        "CLAUDE_CODE_SESSION_ATTENDED",
        "CLAUDE_CODE_HOST_SESSION_ID",
        "CLAUDE_CODE_HOST_SHORT_TEMP_DIRS",
        "CLAUDE_CODE_CHILD_SESSION",
        "CLAUDE_CODE_CHILD_NOTES_DIR",
        "CLAUDE_CODE_MESSAGING_SOCKET",
        "CLAUDE_CODE_MESSAGING_TOKEN",
        "CLAUDE_CODE_ENTRYPOINT",
        "CLAUDE_CODE_SDK_HAS_HOST_AUTH_REFRESH",
        "CLAUDE_AGENT_SDK_VERSION",
        "CLAUDE_CODE_ACCOUNT_UUID",
        "CLAUDE_CODE_ORGANIZATION_UUID",
        "CLAUDE_CODE_USER_EMAIL",
        "CLAUDE_PID",
        "AI_AGENT",
    ];

    /// Settings, which a user may set for the agents Argus runs on purpose.
    const CONFIGURATION: &[&str] = &[
        "CLAUDE_CODE_USE_BEDROCK",
        "CLAUDE_CODE_USE_VERTEX",
        "CLAUDE_CODE_MAX_OUTPUT_TOKENS",
        "CLAUDE_CODE_GIT_BASH_PATH",
        "ANTHROPIC_API_KEY",
        "ANTHROPIC_MODEL",
        "PATH",
        "USERPROFILE",
    ];

    #[test]
    fn the_identity_of_a_launching_claude_code_session_never_reaches_an_agent() {
        let prefixes = scrub_prefixes(&[]);
        for name in IDENTITY {
            assert!(
                is_scrubbed(name, &prefixes),
                "{name} would leak to every agent"
            );
        }
    }

    #[test]
    fn settings_meant_for_the_agents_pass_through() {
        let prefixes = scrub_prefixes(&[]);
        for name in CONFIGURATION {
            assert!(
                !is_scrubbed(name, &prefixes),
                "{name} is a setting, not an identity"
            );
        }
    }

    #[test]
    fn argus_identity_is_scrubbed_even_if_a_manifest_forgets() {
        assert!(is_scrubbed("ARGUS_PIPE", &scrub_prefixes(&[])));
    }

    #[test]
    fn a_manifest_adds_to_the_list_without_repeating_it() {
        let prefixes = scrub_prefixes(&["argus_".to_string(), "MY_TOOL_".to_string()]);
        assert!(is_scrubbed("MY_TOOL_TOKEN", &prefixes));
        assert_eq!(prefixes.len(), ALWAYS_SCRUBBED.len() + 1, "{prefixes:?}");
    }
}
