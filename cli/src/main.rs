//! `argus-cli`: drive the engine by hand.
//!
//! This exists so the engine can be exercised and debugged before any UI does:
//! if the system is not usable from here, it is not ready for a UI to be built
//! on top of it. It also does what building a client always does to a protocol
//! -- the first gap it found is why `SessionInfo` now carries `status_for_ms`.
//!
//! Every command is one request over the named pipe and one reply, except
//! `watch`, which follows a session until it ends. Given an invite, `watch` is
//! also the only command that talks to an engine on another machine.
//!
//! # Exit codes
//!
//! Distinct, so a script can tell "the engine said no" from "there is no
//! engine":
//!
//! | code | meaning |
//! |---|---|
//! | 0 | success |
//! | 1 | the engine refused the request, or the call failed |
//! | 2 | bad command line (from `clap`) |
//! | 3 | the engine is not running, or an invited watch could not reach it |
//! | 4 | `wait` ran out of time |

use std::io::Write as _;
use std::net::SocketAddr;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use argus_control_server::{
    Client, ClientError, Forgotten, Invite, InviteError, Watcher, default_pipe_name, pipe_path,
    quic_connect,
};
use argus_launcher::EngineLauncher;
use argus_protocol::{ErrorCode, Reply, Request, RpcError, SessionInfo, WatchEvent};
use clap::error::ErrorKind;
use clap::{CommandFactory, Parser, Subcommand};

mod render;
mod wait;

use wait::{POLL, Until, Verdict, Wait};

#[derive(Parser)]
#[command(
    name = "argus-cli",
    version,
    about = "Drive the Argus engine from the command line"
)]
struct Cli {
    /// Named pipe the engine listens on: a bare name like `argus-test`, or a
    /// full `\\.\pipe\...` path. Defaults to the current user's.
    #[arg(long, global = true, value_name = "NAME")]
    pipe: Option<String>,

    /// Print the engine's raw JSON reply instead of formatted text.
    ///
    /// For scripts. Fields and order are exactly what the engine sent.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the engine in the background, unless it is already running.
    ///
    /// It keeps going when this terminal closes. Stop it with `shutdown`.
    Start {
        /// Let people you invite watch a session from another machine, by
        /// listening on this address. Opens a port. For example 0.0.0.0:4433.
        #[arg(long, value_name = "ADDR")]
        quic: Option<SocketAddr>,
    },

    /// List every session, most urgent first.
    #[command(alias = "ls")]
    List,

    /// Launch an agent from its manifest.
    Spawn {
        /// Manifest id, e.g. `shell` or `claude-code`.
        agent: String,

        /// Working directory for the agent.
        #[arg(long, value_name = "DIR")]
        cwd: Option<String>,

        /// Terminal size, as COLSxROWS.
        #[arg(long, value_name = "COLSxROWS", value_parser = parse_size)]
        size: Option<(u16, u16)>,

        /// Run it in a git worktree of the repository at `--cwd` (or here),
        /// on this branch. The branch is created if it does not exist, and a
        /// worktree Argus already made for it is reused.
        #[arg(long, value_name = "BRANCH")]
        worktree: Option<String>,
    },

    /// Show a session's screen, exactly as the user would see it.
    Screen {
        /// Session id, or any prefix naming exactly one session.
        id: String,
    },

    /// Type into a session.
    ///
    /// The words are joined with spaces and followed by Enter, so
    /// `send 3f echo hello` runs `echo hello`. Options go before the text.
    Send {
        /// Session id, or any prefix naming exactly one session.
        id: String,

        /// The text to type.
        #[arg(required_unless_present = "key", trailing_var_arg = true)]
        text: Vec<String>,

        /// Send a named key instead of text: enter, escape, tab, up, down,
        /// ctrl-c, and the rest of the names a manifest uses.
        #[arg(long, conflicts_with = "text", value_name = "KEY")]
        key: Option<String>,

        /// Do not press Enter after the text.
        #[arg(long, conflicts_with = "key")]
        no_enter: bool,

        #[command(flatten)]
        then: Then,
    },

    /// Approve whatever a session is asking, with that agent's own approve key.
    ///
    /// The engine looks the key up in the agent's manifest -- Enter for one
    /// agent, `y` for another -- so this is the same command for all of them.
    Approve {
        /// Session id, or any prefix naming exactly one session.
        id: String,

        #[command(flatten)]
        then: Then,
    },

    /// Decline whatever a session is asking, with that agent's own deny key.
    Deny {
        /// Session id, or any prefix naming exactly one session.
        id: String,

        #[command(flatten)]
        then: Then,
    },

    /// List the agents this engine can spawn.
    Agents,

    /// Change a session's terminal size.
    Resize { id: String, cols: u16, rows: u16 },

    /// Mirror a session's terminal here, read-only, until it ends.
    ///
    /// Draws the session's screen, colours and all, then follows it live. Stop
    /// with Ctrl+C. Best in a terminal at least as large as the session's. With
    /// `--json`, prints each event the engine sends as one line of JSON.
    ///
    /// Given the token `argus-cli invite` printed on another machine, watches
    /// that session there. No engine is needed here for that.
    Watch {
        /// Session id, or any prefix naming exactly one session, or an invite.
        #[arg(value_name = "ID|INVITE", value_parser = parse_target)]
        target: Target,
    },

    /// Wait until a session stops working, then say where it stopped.
    ///
    /// Idle, needing you and done all count as stopped. For scripts: start an
    /// agent, wait, and act on the line this prints. Exits 4 if the time runs
    /// out, and 1 if the session finishes when something else was asked for.
    Wait {
        /// Session id, or any prefix naming exactly one session.
        id: String,

        /// Wait for this status and no other. Repeat it to accept several.
        #[arg(long = "for", value_name = "STATUS")]
        until: Vec<Until>,

        /// Give up after this many seconds. Without it, waits as long as it
        /// takes.
        #[arg(long, value_name = "SECONDS")]
        timeout: Option<u64>,
    },

    /// Stop a session. Killing one that has already finished succeeds.
    Kill { id: String },

    /// Drop a finished or lost session from the list.
    ///
    /// Only Argus's record of it goes: the agent's files, its worktree and its
    /// own conversation history stay. But Argus can't resume it afterwards. A
    /// running session is refused; `kill` it first.
    #[command(alias = "rm")]
    Forget {
        /// Session id, or any prefix naming exactly one session.
        #[arg(required_unless_present = "finished")]
        id: Option<String>,

        /// Forget every session that has finished, killed ones included.
        ///
        /// Lost ones stay: they were still running when an engine stopped, and
        /// `resume` may bring them back. Name them one at a time to drop them.
        #[arg(long, conflicts_with = "id")]
        finished: bool,
    },

    /// Mint an invite to watch one session from another machine.
    ///
    /// Prints one token. Whoever holds it can follow that session's terminal
    /// and nothing else -- not spawn, not type, not list your other sessions.
    /// It is good once, for ten minutes.
    ///
    /// Hand it over the way you would a password: the engine cannot tell who
    /// redeems it. Needs an engine started with `--quic <addr>`.
    Invite {
        /// Session id, or any prefix naming exactly one session.
        id: String,
    },

    /// Stop every running session, then the engine.
    ///
    /// The sessions are recorded as finished, not lost, and those whose agent
    /// can resume can be resumed by the next engine.
    #[command(alias = "stop")]
    Shutdown,

    /// Start a finished or lost session again, under the same id.
    ///
    /// Runs the agent's own resume command, in the folder the session ran in,
    /// asking for the conversation it had. Only for agents whose manifest says
    /// how to resume; `list` shows which sessions can be.
    Resume {
        /// Session id, or any prefix naming exactly one session.
        id: String,

        /// Terminal size, as COLSxROWS.
        #[arg(long, value_name = "COLSxROWS", value_parser = parse_size)]
        size: Option<(u16, u16)>,
    },
}

/// For the commands that type at a session: what to do afterwards.
#[derive(clap::Args)]
struct Then {
    /// Then wait until the session stops working, and say where it stopped.
    ///
    /// Not the same as running `wait` next. Just after the keys arrive the
    /// session still looks as it did before them, and a separate `wait` would
    /// take that for the answer.
    #[arg(long)]
    wait: bool,

    /// With `--wait`, give up after this many seconds and exit 4.
    #[arg(long, value_name = "SECONDS", requires = "wait")]
    timeout: Option<u64>,
}

/// What `watch` can be pointed at.
#[derive(Clone)]
enum Target {
    /// A session of the engine on this machine.
    Local(String),
    /// One session of somebody else's, on theirs.
    Invited(Invite),
}

/// Tokens announce themselves and session ids cannot look like one, so nobody
/// has to say which they are pasting. A damaged token is still an error, rather
/// than an id no session has.
fn parse_target(s: &str) -> Result<Target, InviteError> {
    match Invite::decode(s) {
        Ok(invite) => Ok(Target::Invited(invite)),
        Err(InviteError::NotAnInvite) => Ok(Target::Local(s.to_string())),
        Err(error) => Err(error),
    }
}

/// `120x30` -> `(120, 30)`.
fn parse_size(s: &str) -> Result<(u16, u16), String> {
    let (cols, rows) = s
        .split_once(['x', 'X'])
        .ok_or_else(|| format!("`{s}` is not COLSxROWS, e.g. 120x30"))?;
    let cols: u16 = cols
        .parse()
        .map_err(|_| format!("bad column count `{cols}`"))?;
    let rows: u16 = rows
        .parse()
        .map_err(|_| format!("bad row count `{rows}`"))?;
    if cols == 0 || rows == 0 {
        return Err("a terminal needs at least one column and one row".into());
    }
    Ok((cols, rows))
}

fn absolute(dir: &str) -> Result<String> {
    Ok(std::path::absolute(dir)
        .with_context(|| format!("could not resolve {dir}"))?
        .display()
        .to_string())
}

/// What a command does.
enum Action {
    /// Launch an engine rather than talk to one.
    Start { quic: Option<SocketAddr> },
    /// One request, one reply.
    Call(Request),
    /// Type a line and press Enter as a separate keystroke. See
    /// [`Client::send_line`] for why that has to be two writes, not one.
    Line { id: String, text: String },
    /// Forget every session that has finished.
    ForgetFinished,
    /// Look at a session until it gets where it is wanted.
    Wait { id: String, wait: Wait },
    /// Follow a session's terminal until it ends.
    Watch { id: String },
    /// The same, for a session on the machine an invite names.
    WatchInvited(Invite),
}

/// What came back.
enum Outcome {
    /// What came of starting the engine, in words. Its errors are not a
    /// [`ClientError`], because there was no engine to have one with.
    Started(Result<String>),
    Reply(Reply),
    Forgot(Forgotten),
    /// How a wait ended, and the session as it was then.
    Waited(Verdict, Box<SessionInfo>),
    /// A watch, already written out as it arrived.
    Streamed,
}

/// The first of `send`'s own options found in the text it was given to type.
///
/// Everything from the first word on is text, so `send 3f cargo test --release`
/// needs no quotes. It also means a `--wait` written last, where most commands
/// take one, would be typed at the agent, and the command would return at once
/// having waited for nothing. Nobody finds that out from the exit code.
///
/// The list comes from the parser, so an option added to `send` is covered.
/// `--help` is left out: `send 3f cargo --help` can only mean one thing.
fn option_in_text(text: &[String]) -> Option<&str> {
    let mut cli = Cli::command();
    // Hands `--pipe` and `--json` down to the subcommands.
    cli.build();
    let send = cli.find_subcommand("send")?;
    text.iter().map(String::as_str).find(|word| {
        let name = word
            .strip_prefix("--")
            .map(|rest| rest.split_once('=').map_or(rest, |(name, _)| name));
        name.is_some_and(|name| {
            name != "help" && send.get_arguments().any(|arg| arg.get_long() == Some(name))
        })
    })
}

/// Refuse a command line that parses and cannot mean what it says.
///
/// `escaped` is whether it had a `--`, the usual way to say that what follows is
/// to be taken as it is.
fn check(cli: &Cli, escaped: bool) -> Result<(), clap::Error> {
    if let Command::Send { id, text, .. } = &cli.command
        && !escaped
        && let Some(option) = option_in_text(text)
    {
        return Err(Cli::command().error(
            ErrorKind::ArgumentConflict,
            format!(
                "`{option}` comes after the text, so it would be typed into the session\n\n  \
                 To use it, put it first:  argus-cli send {id} {option} ...\n  \
                 To type it, quote the text, or put `--` before it"
            ),
        ));
    }
    Ok(())
}

impl Command {
    /// The session to wait for once the command is done, if it asks for that.
    fn waits_for(&self) -> Option<(String, Wait)> {
        match self {
            Command::Send { id, then, .. }
            | Command::Approve { id, then }
            | Command::Deny { id, then }
                if then.wait =>
            {
                let timeout = then.timeout.map(Duration::from_secs);
                Some((id.clone(), Wait::new(vec![], timeout)))
            }
            _ => None,
        }
    }

    fn into_action(self) -> Result<Action> {
        Ok(Action::Call(match self {
            Command::List => Request::List,
            Command::Agents => Request::Agents,
            Command::Shutdown => Request::Shutdown,
            Command::Invite { id } => Request::Invite { id },
            Command::Spawn {
                agent,
                cwd,
                size,
                worktree,
            } => Request::Spawn {
                agent,
                // The engine resolves a relative folder against its own, which
                // is not this shell's. A worktree needs the repository the user
                // is standing in, so send where that is.
                cwd: match (cwd, &worktree) {
                    (Some(dir), _) => Some(absolute(&dir)?),
                    (None, Some(_)) => Some(absolute(".")?),
                    (None, None) => None,
                },
                cols: size.map(|(c, _)| c),
                rows: size.map(|(_, r)| r),
                worktree,
            },
            Command::Screen { id } => Request::ReadScreen { id },
            Command::Send {
                id,
                text,
                key: None,
                no_enter: false,
                then: _,
            } => {
                return Ok(Action::Line {
                    id,
                    text: text.join(" "),
                });
            }
            Command::Send {
                id,
                text,
                key,
                no_enter: _,
                then: _,
            } => {
                let text = match key {
                    // Every key name resolves to ASCII, so this cannot fail for a
                    // known key, and literal fallback text came in as a `String`
                    // already. The check is for honesty, not hope.
                    Some(name) => String::from_utf8(argus_manifest::key_bytes(&name))
                        .context("key resolved to bytes that are not valid text")?,
                    None => text.join(" "),
                };
                Request::SendText { id, text }
            }
            Command::Approve { id, .. } => Request::Respond { id, approve: true },
            Command::Deny { id, .. } => Request::Respond { id, approve: false },
            Command::Resize { id, cols, rows } => Request::Resize { id, cols, rows },
            Command::Kill { id } => Request::Kill { id },
            Command::Forget { id: Some(id), .. } => Request::Forget { id },
            Command::Forget { id: None, .. } => return Ok(Action::ForgetFinished),
            Command::Resume { id, size } => Request::Resume {
                id,
                cols: size.map(|(c, _)| c),
                rows: size.map(|(_, r)| r),
            },
            Command::Wait { id, until, timeout } => {
                return Ok(Action::Wait {
                    id,
                    wait: Wait::new(until, timeout.map(Duration::from_secs)),
                });
            }
            Command::Start { quic } => return Ok(Action::Start { quic }),
            Command::Watch { target } => {
                return Ok(match target {
                    Target::Local(id) => Action::Watch { id },
                    Target::Invited(invite) => Action::WatchInvited(invite),
                });
            }
        }))
    }
}

/// What leaves the terminal usable after a mirror: attributes reset, the main
/// screen back, the cursor shown, and every input mode the session may have
/// switched on switched off again.
const RESTORE: &str = "\x1b[0m\x1b[?1049l\x1b[?25h\x1b[?1l\x1b>\x1b[?2004l\x1b[?1000l\
                       \x1b[?1002l\x1b[?1003l\x1b[?1004l\x1b[?1006l\r\n";

/// Write a watched session to stdout until it ends or Ctrl+C is pressed.
async fn mirror(mut watcher: Watcher, json: bool) -> Result<(), ClientError> {
    let mut out = std::io::stdout();
    let result = async {
        loop {
            let event = tokio::select! {
                event = watcher.next() => event?,
                _ = tokio::signal::ctrl_c() => None,
            };
            let Some(event) = event else {
                return Ok(());
            };
            if json {
                let line = serde_json::to_string(&event).map_err(std::io::Error::other)?;
                writeln!(out, "{line}")?;
            } else {
                match &event {
                    WatchEvent::Repaint { data, .. } | WatchEvent::Output { data } => {
                        out.write_all(data.as_bytes())?;
                    }
                    WatchEvent::Ended => {}
                }
            }
            out.flush()?;
            if event == WatchEvent::Ended {
                return Ok(());
            }
        }
    }
    .await;
    if !json {
        // Restored however the mirror stopped, including on an error.
        let _ = out.write_all(RESTORE.as_bytes());
        let _ = out.flush();
    }
    result
}

/// Look at `id` until `wait` is satisfied, or never will be.
async fn wait_for(
    client: &mut Client,
    id: &str,
    wait: &Wait,
) -> Result<(Verdict, SessionInfo), ClientError> {
    let started = Instant::now();
    loop {
        let session = look_at(client, id).await?;
        let verdict = wait.judge(&session, started.elapsed());
        if verdict != Verdict::NotYet {
            return Ok((verdict, session));
        }
        tokio::time::sleep(POLL).await;
    }
}

/// One session, by id or prefix.
///
/// Asked for by its screen, because that is the call that names one session.
/// `list` would leave matching the prefix, and saying when it is ambiguous, to be
/// done here a second time.
async fn look_at(client: &mut Client, id: &str) -> Result<SessionInfo, ClientError> {
    match client
        .call(Request::ReadScreen { id: id.to_string() })
        .await?
    {
        Reply::Screen { screen } => Ok(screen.session),
        other => Err(ClientError::Rpc(RpcError::new(
            ErrorCode::Internal,
            format!("the engine answered `read_screen` with {other:?}"),
        ))),
    }
}

fn print_reply(reply: Reply) {
    match reply {
        Reply::Sessions { mut sessions } => {
            render::by_urgency(&mut sessions);
            print!("{}", render::session_table(&sessions));
        }
        Reply::Session { session } => println!("{}", render::session_line(&session)),
        Reply::Screen { screen } => print!("{}", render::screen(&screen)),
        Reply::Agents { agents } => print!("{}", render::agent_table(&agents)),
        Reply::Invite { invite } => {
            // The token alone on a line, so it can be piped or copied without
            // picking up anything around it.
            println!("{invite}");
            eprintln!();
            eprintln!("Hand this to one person. It lets them watch that session");
            eprintln!("and nothing else, once, within ten minutes. They run:");
            eprintln!();
            eprintln!("    argus-cli watch <token>");
            // Said out loud because the engine may have had to guess, and a
            // wrong guess otherwise shows up only on the other machine.
            if let Ok(invite) = Invite::decode(&invite) {
                eprintln!();
                eprintln!("It connects them to {}. If they cannot reach", invite.addr);
                eprintln!("that, start the engine with --quic and an address they can.");
            }
        }
        // Only ever the answer to `watch`, which streams instead of printing
        // a reply.
        Reply::Done | Reply::Watching => {}
    }
}

/// Start an engine on `pipe`, or say that there already is one.
async fn start(pipe: &str, quic: Option<SocketAddr>) -> Result<String> {
    if argus_launcher::answers(pipe).await {
        // Asking for a port and being told "already running" would read as having
        // got one.
        if quic.is_some() {
            bail!(
                "the engine is already running, and what it listens on is decided when it \
                 starts; stop it first with `argus-cli shutdown`, which ends every session"
            );
        }
        return Ok("the engine is already running".into());
    }
    let launcher = EngineLauncher::locate().context("could not tell where this program is")?;
    let addr = quic.map(|addr| addr.to_string());
    let pid = launcher.start_and_wait(pipe, addr.as_deref()).await?;
    Ok(format!(
        "engine started (pid {pid}), logging to {}",
        launcher.log_path().display()
    ))
}

/// Carry out one action.
async fn perform(action: Action, pipe: &str, json: bool) -> Result<Outcome, ClientError> {
    match action {
        Action::Start { quic } => Ok(Outcome::Started(start(pipe, quic).await)),
        Action::Call(request) => Client::connect(pipe)
            .await?
            .call(request)
            .await
            .map(Outcome::Reply),
        Action::Line { id, text } => Client::connect(pipe)
            .await?
            .send_line(&id, &text)
            .await
            .map(|()| Outcome::Reply(Reply::Done)),
        Action::ForgetFinished => Client::connect(pipe)
            .await?
            .forget_finished()
            .await
            .map(Outcome::Forgot),
        Action::Wait { id, wait } => {
            let mut client = Client::connect(pipe).await?;
            let (verdict, session) = wait_for(&mut client, &id, &wait).await?;
            Ok(Outcome::Waited(verdict, Box::new(session)))
        }
        Action::Watch { id } => {
            let watcher = Client::connect(pipe).await?.watch(&id).await?;
            mirror(watcher, json).await.map(|()| Outcome::Streamed)
        }
        Action::WatchInvited(invite) => {
            // An address nothing answers at takes half a minute to give up
            // on, which is a long time to look at nothing.
            eprintln!("connecting to {}", invite.addr);
            let watcher = quic_connect(&invite).await?.watch(&invite.session).await?;
            mirror(watcher, json).await.map(|()| Outcome::Streamed)
        }
    }
}

/// Carry out an action on `id`, then wait for it to have run its course.
async fn perform_and_wait(
    action: Action,
    pipe: &str,
    json: bool,
    id: &str,
    wait: Wait,
) -> Result<Outcome, ClientError> {
    let mut client = Client::connect(pipe).await?;
    // Looked at first. Afterwards there is no telling an idle session that has
    // not started yet from one that has already finished.
    let before = look_at(&mut client, id).await?;
    perform(action, pipe, json).await?;
    let (verdict, session) = wait_for(&mut client, id, &wait.after(&before)).await?;
    Ok(Outcome::Waited(verdict, Box::new(session)))
}

async fn run(cli: Cli) -> Result<ExitCode> {
    let pipe = cli
        .pipe
        .as_deref()
        .map_or_else(default_pipe_name, pipe_path);
    let shutdown = matches!(cli.command, Command::Shutdown);
    let waits_for = cli.command.waits_for();
    let action = cli.command.into_action()?;
    let invited = matches!(action, Action::WatchInvited(_));

    let result = match waits_for {
        Some((id, wait)) => perform_and_wait(action, &pipe, cli.json, &id, wait).await,
        None => perform(action, &pipe, cli.json).await,
    };
    // Gone, not only on its way out: `shutdown` and then `start` should start one.
    if shutdown && result.is_ok() && !argus_launcher::wait_until_gone(&pipe).await {
        bail!("the engine agreed to stop, but is still answering");
    }

    match result {
        Ok(Outcome::Streamed) => Ok(ExitCode::SUCCESS),
        Ok(Outcome::Started(said)) => {
            let said = said?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&Reply::Done)?);
            } else {
                println!("{said}");
            }
            Ok(ExitCode::SUCCESS)
        }
        Ok(Outcome::Waited(verdict, session)) => {
            // Printed whichever way it ended: where the session got to is the
            // answer when it arrived and the explanation when it did not.
            if cli.json {
                let reply = Reply::Session { session: *session };
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                println!("{}", render::session_line(&session));
            }
            if verdict == Verdict::Unmoved {
                eprintln!(
                    "note: nothing about it changed in the {} seconds since",
                    wait::GRACE.as_secs()
                );
            }
            Ok(match verdict {
                Verdict::Reached | Verdict::Unmoved => ExitCode::SUCCESS,
                Verdict::Never => ExitCode::FAILURE,
                Verdict::TimedOut | Verdict::NotYet => ExitCode::from(4),
            })
        }
        // Several requests behind it, so what `--json` prints is the reply the
        // last of them got, which is the reply they all got.
        Ok(Outcome::Forgot(_)) if cli.json => {
            println!("{}", serde_json::to_string_pretty(&Reply::Done)?);
            Ok(ExitCode::SUCCESS)
        }
        Ok(Outcome::Forgot(forgotten)) => {
            println!("{}", render::forgotten(forgotten));
            Ok(ExitCode::SUCCESS)
        }
        Ok(Outcome::Reply(reply)) => {
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&reply)?);
            } else {
                print_reply(reply);
                if shutdown {
                    println!("engine stopped, along with every session it was running");
                }
            }
            Ok(ExitCode::SUCCESS)
        }
        Err(ClientError::NotRunning(reason)) if invited => {
            eprintln!("error: no Argus engine could be reached at {reason}");
            eprintln!("hint: ask for an invite to an address this machine can reach");
            Ok(ExitCode::from(3))
        }
        Err(ClientError::NotRunning(pipe)) => {
            eprintln!("error: the Argus engine is not running (nothing listening on {pipe})");
            eprintln!("hint: start it with `argus-cli start`");
            Ok(ExitCode::from(3))
        }
        Err(ClientError::Rpc(error)) => {
            // The engine's message is written for people; the code is printed
            // too because it is what to search for, and what a script matches.
            eprintln!("error: {} [{:?}]", error.message, error.code);
            Ok(ExitCode::FAILURE)
        }
        Err(other) => Err(other.into()),
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(error) = check(&cli, std::env::args_os().any(|arg| arg == "--")) {
        error.exit();
    }
    match run(cli).await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("error: {error:#}");
            ExitCode::FAILURE
        }
    }
}
