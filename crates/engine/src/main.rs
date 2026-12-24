//! The Argus daemon.
//!
//! Owns every live session and serves the control API on a named pipe. It runs
//! as its own process, apart from any UI, which is the whole reason the project
//! is split daemon/client: closing the Argus window must never kill a running
//! agent.
//!
//! ```text
//! argus-engine [--manifests DIR] [--pipe NAME] [--state FILE]
//! ```
//!
//! Loads agents from `--manifests`, by default the `manifests` folder beside
//! this executable (an install) or in the working directory (`cargo run`).
//!
//! Remembers its sessions in `--state` (by default
//! `%LOCALAPPDATA%\Argus\state.json`), so the list survives a restart. The
//! sessions themselves do not: when the engine stops, its pseudo-consoles close
//! and every child process goes with them. Those come back listed as `lost`.

use std::io::Write;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail};
use argus_control_server::{QuicListener, Server, default_pipe_name, pipe_path};
use argus_engine::{Engine, default_state_path};

use crate::stop_signals::StopSignals;

mod stop_signals;

struct Args {
    manifests: PathBuf,
    pipe: String,
    state: PathBuf,
    /// Where to accept remote watchers, if anywhere.
    ///
    /// `None` by default: opening a port is the operator's decision, not a
    /// consequence of the feature existing.
    quic: Option<SocketAddr>,
}

/// `manifests\` beside this executable, where an install puts it; otherwise
/// `manifests` in the working directory, which is the repository root under
/// `cargo run`.
///
/// Beside the executable first, so an installed engine started from a folder
/// that happens to hold some other `manifests` does not load those instead.
fn default_manifest_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| Some(exe.parent()?.join("manifests")))
        .filter(|dir| dir.is_dir())
        .unwrap_or_else(|| PathBuf::from("manifests"))
}

/// Three flags still do not justify an argument-parsing dependency in a binary
/// nobody types much. The CLI, with subcommands and help text, has one.
fn parse_args() -> Result<Args> {
    let mut args = Args {
        manifests: default_manifest_dir(),
        pipe: default_pipe_name(),
        state: default_state_path(),
        quic: None,
    };

    let mut argv = std::env::args().skip(1);
    while let Some(flag) = argv.next() {
        match flag.as_str() {
            "--manifests" => {
                args.manifests = argv.next().context("--manifests needs a directory")?.into();
            }
            "--pipe" => args.pipe = pipe_path(&argv.next().context("--pipe needs a name")?),
            "--state" => args.state = argv.next().context("--state needs a file path")?.into(),
            "--quic" => {
                let value = argv
                    .next()
                    .context("--quic needs an address, e.g. 0.0.0.0:4433")?;
                args.quic =
                    Some(value.parse().with_context(|| {
                        format!("`{value}` is not an address like 0.0.0.0:4433")
                    })?);
            }
            "-h" | "--help" => {
                println!(
                    "usage: argus-engine [--manifests DIR] [--pipe NAME] [--state FILE] \
                     [--quic ADDR]"
                );
                std::process::exit(0);
            }
            other => bail!("unknown argument `{other}` (try --help)"),
        }
    }
    Ok(args)
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = parse_args()?;

    let engine = Engine::load_manifest_dir(&args.manifests)?;
    let agents: Vec<&str> = engine.agent_ids().collect();
    eprintln!("[argus-engine] agents: {}", agents.join(", "));

    // The pipe is claimed *before* the state file is read. A second engine on
    // the same pipe has to fail here, before it gets a chance to read the first
    // engine's live sessions, decide they were lost in a crash, and write that
    // down. The state file's own lock covers engines on different pipes.
    let server = Server::bind(&args.pipe).with_context(|| {
        format!(
            "could not create {} -- is another engine already running?",
            args.pipe
        )
    })?;

    // Reading and writing the state file is blocking I/O; at startup nothing
    // else is running yet, but it goes through the blocking pool anyway so the
    // rule has no exceptions to remember.
    let state_path = args.state.clone();
    let (engine, report) = tokio::task::spawn_blocking(move || engine.with_state_file(&state_path))
        .await
        .context("loading state panicked")??;

    eprintln!("[argus-engine] state: {}", args.state.display());
    if let Some(aside) = &report.quarantined {
        eprintln!(
            "[argus-engine] WARNING: the state file could not be read and was moved to {}",
            aside.display()
        );
        eprintln!(
            "[argus-engine]          starting with an empty session list; nothing was deleted"
        );
    }
    if report.restored > 0 {
        eprintln!(
            "[argus-engine] restored {} session(s) from the last run ({} lost when it stopped)",
            report.restored, report.lost
        );
    }

    // Bound before the engine is wrapped in an Arc, so a port that cannot be
    // opened stops startup rather than surfacing later as a confusing refusal
    // when somebody asks for an invite.
    let quic = match args.quic {
        Some(addr) => {
            let listener = Arc::new(QuicListener::bind(addr)?);
            eprintln!(
                "[argus-engine] remote watching on {} (certificate {})",
                listener.local_addr()?,
                &listener.fingerprint()[..16]
            );
            eprintln!("[argus-engine] mint a token with: argus-cli invite <session>");
            Some(listener)
        }
        None => None,
    };

    // Listening for signals starts before the engine says it is up. Whoever
    // reads that line may act on it at once, and a signal that arrives first
    // would end the process instead of stopping it.
    let signals = StopSignals::listen();

    eprintln!("[argus-engine] listening on {}", server.name());
    eprintln!("[argus-engine] Ctrl+C to stop");

    // One shutdown signal, observed by both the server and the persister: the
    // operating system asking, or a client sending `shutdown`.
    let engine = match &quic {
        Some(listener) => engine.with_quic(Arc::clone(listener)),
        None => engine,
    };
    let engine = Arc::new(engine);
    match signals {
        Ok(mut signals) => {
            let on_signal = Arc::clone(&engine);
            tokio::spawn(async move {
                let reason = signals.recv().await;
                // Stop first, talk second: when the reason is that the terminal
                // is gone, there may be nowhere left to print to.
                on_signal.request_stop();
                log(&format!("stopping: {reason}"));
            });
        }
        // Not a reason to stop, or to refuse to start. The UI launches the
        // engine detached, with no console, which is exactly the kind of
        // process where this could happen. No handler means no Ctrl+C, not
        // "stop now".
        Err(error) => log(&format!(
            "stop signals unavailable ({error}); running until killed"
        )),
    }
    let persister = tokio::spawn(Arc::clone(&engine).run_persister(engine.stopped()));
    if let Some(listener) = quic {
        tokio::spawn(Arc::clone(&listener).serve_forever(Arc::clone(&engine), engine.stopped()));
    }

    server.run(Arc::clone(&engine), engine.stopped()).await?;

    // The persister does a final save on the way out. Waiting for it means a
    // requested stop never loses the last second of changes.
    let _ = persister.await;
    log("stopped");
    Ok(())
}

/// Print a line, or do not.
///
/// `eprintln!` panics when it cannot write, and stopping because the terminal
/// was closed is precisely when it cannot.
fn log(line: &str) {
    let _ = writeln!(std::io::stderr(), "[argus-engine] {line}");
}
