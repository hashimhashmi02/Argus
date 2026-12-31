//! The engine: the process that owns every live session.
//!
//! This is the composition root. Every other crate was built to know as little
//! as possible about the rest; this one knows all of them, and its job is to
//! connect them -- manifests to sessions, sessions to the registry, the registry
//! to the control API.
//!
//! The binary in `main.rs` is deliberately thin. It parses two arguments and
//! runs the server. Everything with behaviour lives here, so the integration
//! tests can drive a real engine over a real pipe without a command line in the
//! way.

use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use argus_control_server::{Handler, Viewer};
use argus_manifest::Agent;
use argus_protocol::{
    AgentInfo, ErrorCode, Reply, Request, Response, RpcError, ScreenView, SessionInfo, WatchEvent,
};
use argus_reducer::{Status, Timestamp};
use argus_registry::{Entry, ForgetError, LookupError, Registry, ResumeError, now_unix_ms};
use argus_session::{Repaint, Session, SessionConfig, SessionHandle, StreamItem, Watch};
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{Notify, mpsc, watch};

mod persistence;
mod worktree;

use persistence::Persistence;
pub use persistence::{StartupReport, default_state_path};

/// How often the persister checks for changes when nothing has prompted it.
///
/// Status changes happen inside session tasks the engine is not told about, so
/// they are picked up by this tick. A second is short enough that a crash loses
/// very little, and cheap because an unchanged registry is not rewritten.
const PERSIST_INTERVAL: Duration = Duration::from_secs(1);

/// How many watch events may wait for a slow client before the engine stops
/// reading the session's stream for it.
///
/// Small, because waiting here is how back-pressure reaches the session's
/// broadcast: a client that cannot keep up falls behind there, gets a fresh
/// repaint, and skips the backlog instead of replaying it.
const WATCH_DEPTH: usize = 64;

/// Every agent the engine can launch, and every session it has launched.
pub struct Engine {
    /// Keyed by manifest id. A `BTreeMap` so anything listing agents does so in
    /// a stable order.
    agents: BTreeMap<String, Arc<Agent>>,
    registry: Registry<SessionHandle>,
    /// `None` for an in-memory engine, as the tests mostly use.
    persistence: Option<Persistence>,
    /// Poked whenever the registry changes shape, so a new session reaches the
    /// disk immediately rather than at the next tick.
    dirty: Notify,
    /// Where worktrees made for sessions go, one folder per repository.
    worktree_root: PathBuf,
    /// Set once something has asked the engine to stop.
    stop: watch::Sender<bool>,
    /// Present only when the engine was started with remote watching enabled.
    ///
    /// Off by default. Opening a port is a decision the person running the
    /// engine makes, not something that happens because a feature exists.
    quic: Option<Arc<argus_control_server::QuicListener>>,
    /// How many people are watching each session from elsewhere, keyed by
    /// session id. Absent means none; no entry is kept at zero.
    ///
    /// Separate from the registry rather than a field on the entry, because a
    /// watch outlives individual replies and the guard that decrements it must
    /// not hold a borrow of the registry for as long as someone is watching.
    remote_watchers: Arc<Mutex<HashMap<String, u32>>>,
}

/// One remote watcher, counted for as long as this value is alive.
///
/// [`forward_watch`] has six ways out -- the client hanging up, the session
/// finishing, the session having already finished, a lagged stream, a closed
/// stream, a send failing -- and the count has to come down on every one of
/// them. A guard gets that right once instead of six times, and goes on being
/// right when a seventh is added.
struct RemoteWatcher {
    counts: Arc<Mutex<HashMap<String, u32>>>,
    id: String,
}

impl RemoteWatcher {
    fn enter(counts: &Arc<Mutex<HashMap<String, u32>>>, id: &str) -> Self {
        *held(counts).entry(id.to_string()).or_insert(0) += 1;
        Self {
            counts: Arc::clone(counts),
            id: id.to_string(),
        }
    }
}

/// The watcher counts, whether or not a panic elsewhere poisoned the lock.
///
/// Poisoning says some other thread died mid-update, which tells us nothing
/// about this map: the only thing ever done under this lock is add one to a
/// number or take one away. Refusing to touch it afterwards would leave a
/// session reading "watched" for the rest of the engine's life, which is a
/// worse outcome than the panic that caused it. So the data is taken either
/// way, and the same answer is given to every caller rather than one
/// panicking, one defaulting and one guessing.
fn held(counts: &Mutex<HashMap<String, u32>>) -> std::sync::MutexGuard<'_, HashMap<String, u32>> {
    counts
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

impl Drop for RemoteWatcher {
    fn drop(&mut self) {
        let mut counts = held(&self.counts);
        if let Some(count) = counts.get_mut(&self.id) {
            *count -= 1;
            if *count == 0 {
                counts.remove(&self.id);
            }
        }
    }
}

impl Engine {
    /// An engine that can launch exactly these agents.
    pub fn new(agents: impl IntoIterator<Item = Agent>) -> Result<Self> {
        let mut by_id = BTreeMap::new();
        for agent in agents {
            let id = agent.id().to_string();
            // Two manifests claiming one id would make `spawn` silently pick
            // whichever was loaded last. Refusing to start is better than
            // launching the wrong program.
            if by_id.insert(id.clone(), Arc::new(agent)).is_some() {
                bail!("two manifests declare the agent id `{id}`");
            }
        }
        Ok(Self {
            agents: by_id,
            registry: Registry::new(),
            persistence: None,
            dirty: Notify::new(),
            worktree_root: std::env::temp_dir().join("argus-worktrees"),
            stop: watch::Sender::new(false),
            quic: None,
            remote_watchers: Arc::default(),
        })
    }

    /// Ask the engine to stop. [`stopped`](Self::stopped) completes for every
    /// waiter.
    pub fn request_stop(&self) {
        self.stop.send_replace(true);
    }

    /// Completes once [`request_stop`](Self::request_stop) has been called, or
    /// a client has sent `shutdown`.
    pub fn stopped(&self) -> impl Future<Output = ()> + Send + 'static {
        let mut stop = self.stop.subscribe();
        async move {
            let _ = stop.wait_for(|stop| *stop).await;
        }
    }

    /// Serve remote watchers from `listener`, enabling [`Request::Invite`].
    pub fn with_quic(mut self, listener: Arc<argus_control_server::QuicListener>) -> Self {
        self.quic = Some(listener);
        self
    }

    /// The listener remote watchers arrive on, if there is one.
    pub fn quic(&self) -> Option<&Arc<argus_control_server::QuicListener>> {
        self.quic.as_ref()
    }

    /// Make worktrees for sessions under `root` instead.
    pub fn with_worktree_root(mut self, root: impl Into<PathBuf>) -> Self {
        self.worktree_root = root.into();
        self
    }

    /// Remember sessions in `path`, restoring whatever it holds from a previous
    /// run.
    ///
    /// Sessions that were still running when the previous engine stopped come
    /// back as finished and lost: their processes went down with it. An
    /// unparseable file is quarantined rather than overwritten, and the report
    /// says where it went. An *unreadable* file is an error -- the engine
    /// refuses to start rather than risk writing over history it could not see.
    ///
    /// Writes the restored state straight back, so the file reflects "lost"
    /// even if this engine is itself killed before its first tick.
    pub fn with_state_file(mut self, path: &Path) -> Result<(Self, StartupReport)> {
        let (persistence, records, report) = Persistence::open(path)
            .with_context(|| format!("could not read the state file {}", path.display()))?;

        self.registry.restore(records);
        persistence
            .save_if_changed(&self.registry.list())
            .with_context(|| format!("could not write the state file {}", path.display()))?;

        // Beside the state file: per user, outside every repository, so a
        // worktree never shows up as an untracked folder in the one it came
        // from.
        if let Some(dir) = path.parent() {
            self.worktree_root = dir.join("worktrees");
        }
        self.persistence = Some(persistence);
        Ok((self, report))
    }

    /// Where this engine remembers sessions, if it does.
    pub fn state_path(&self) -> Option<&Path> {
        self.persistence.as_ref().map(Persistence::path)
    }

    /// Write the registry to the state file if anything changed.
    ///
    /// Blocking I/O, so it runs on the blocking pool rather than a runtime
    /// worker. Returns whether a write happened.
    pub async fn save(self: &Arc<Self>) -> Result<bool> {
        let engine = Arc::clone(self);
        tokio::task::spawn_blocking(move || match &engine.persistence {
            Some(p) => p.save_if_changed(&engine.registry.list()),
            None => Ok(false),
        })
        .await
        .context("state save panicked")?
        .context("could not save the state file")
    }

    /// Keep the state file up to date until `shutdown` completes, then save one
    /// last time.
    ///
    /// Wakes on every new session and once a second regardless. A failed save
    /// is reported and retried on the next wake rather than stopping the engine:
    /// a full disk should not take running agents down with it.
    pub async fn run_persister(self: Arc<Self>, shutdown: impl Future<Output = ()>) {
        if self.persistence.is_none() {
            return;
        }
        tokio::pin!(shutdown);
        let mut tick = tokio::time::interval(PERSIST_INTERVAL);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                () = &mut shutdown => break,
                () = self.dirty.notified() => {}
                _ = tick.tick() => {}
            }
            if let Err(error) = self.save().await {
                eprintln!("[argus-engine] warning: {error:#}");
            }
        }

        if let Err(error) = self.save().await {
            eprintln!("[argus-engine] warning: final save failed: {error:#}");
        }
    }

    /// Load every `*.json` manifest in a directory.
    ///
    /// Fails on the first broken one, naming the file. A daemon that started
    /// with one agent quietly missing would surface the problem much later, as
    /// "unknown agent", with nothing pointing back at the typo that caused it.
    pub fn load_manifest_dir(dir: &Path) -> Result<Self> {
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("could not read manifest directory {}", dir.display()))?;

        let mut paths: Vec<PathBuf> = entries
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .collect();
        // Sorted so that a duplicate-id error is reported the same way every
        // time, rather than depending on directory iteration order.
        paths.sort();

        let agents = paths
            .iter()
            .map(|path| Agent::from_path(path).with_context(|| format!("in {}", path.display())))
            .collect::<Result<Vec<_>>>()?;

        if agents.is_empty() {
            bail!("no manifests found in {}", dir.display());
        }
        Self::new(agents)
    }

    /// Ids of every agent this engine can launch, sorted.
    pub fn agent_ids(&self) -> impl Iterator<Item = &str> {
        self.agents.keys().map(String::as_str)
    }

    async fn dispatch(&self, request: Request) -> Result<Reply, RpcError> {
        match request {
            Request::List => Ok(Reply::Sessions {
                sessions: self.registry.list().iter().map(|e| self.info(e)).collect(),
            }),

            Request::Resume { id, cols, rows } => self.resume(&id, cols, rows),

            Request::Spawn {
                agent,
                cwd,
                cols,
                rows,
                worktree,
            } => self.spawn(&agent, cwd, cols, rows, worktree).await,

            Request::SendText { id, text } => {
                let entry = self.find(&id)?;
                // Typing into a session that has already ended is almost always
                // a mistake worth telling the user about -- they think they are
                // talking to something that is not there. A session restored
                // from a previous run has no handle at all, and is the same case.
                match &entry.handle {
                    Some(handle) if handle.send_text(&text).await => Ok(Reply::Done),
                    _ => Err(self.finished(&entry)),
                }
            }

            Request::Resize { id, cols, rows } => {
                let entry = self.find(&id)?;
                match &entry.handle {
                    Some(handle) if handle.resize(cols, rows).await => Ok(Reply::Done),
                    _ => Err(self.finished(&entry)),
                }
            }

            Request::ReadScreen { id } => {
                let entry = self.find(&id)?;
                let session = self.info(&entry);
                let Some(handle) = &entry.handle else {
                    // Screens are not persisted -- they would be most of the
                    // state file and stale by definition -- so a session from a
                    // previous run has none to show. An empty screen rather than
                    // an error, so `screen` on any listed id still says what
                    // happened to the session in its header.
                    return Ok(Reply::Screen {
                        screen: ScreenView {
                            session,
                            cols: 0,
                            rows: 0,
                            cursor_row: 0,
                            cursor_col: 0,
                            lines: Vec::new(),
                        },
                    });
                };
                let snapshot = handle.snapshot();
                let (cols, rows) = snapshot.screen.size();
                let (cursor_row, cursor_col) = snapshot.screen.cursor();
                Ok(Reply::Screen {
                    screen: ScreenView {
                        session,
                        cols,
                        rows,
                        cursor_row,
                        cursor_col,
                        lines: snapshot.screen.lines().to_vec(),
                    },
                })
            }

            Request::Agents => Ok(Reply::Agents {
                agents: self
                    .agents
                    .values()
                    .map(|agent| AgentInfo {
                        id: agent.id().to_string(),
                        display_name: agent.manifest().display_name.clone(),
                        available: agent.available_here(),
                    })
                    .collect(),
            }),

            Request::Respond { id, approve } => {
                let entry = self.find(&id)?;
                // The keystrokes come from the manifest of the agent this
                // session was spawned from -- not from the client, which cannot
                // know them, and not from a default, which would be right for
                // one agent and wrong for the rest.
                let agent = self.agents.get(&entry.agent).ok_or_else(|| {
                    // Only possible for a session restored from a run whose
                    // manifests included an agent this run does not. A restored
                    // session is finished anyway, so say that rather than
                    // confusing the caller with a missing-agent error.
                    self.finished(&entry)
                })?;
                // Asked for by a client that predates `instead`, or that looked
                // a moment before the screen changed. Saying "done" to a key
                // that does nothing would leave it waiting for a result.
                if let Some(instead) = self.instead(&summary(&entry)) {
                    return Err(RpcError::new(
                        ErrorCode::BadRequest,
                        format!(
                            "session {} is not asking a yes or no question; {instead}",
                            entry.id
                        ),
                    ));
                }
                let keys = &agent.manifest().keys;
                let bytes = if approve {
                    keys.approve_bytes()
                } else {
                    keys.deny_bytes()
                };
                match &entry.handle {
                    Some(handle) if handle.send_bytes(bytes).await => Ok(Reply::Done),
                    _ => Err(self.finished(&entry)),
                }
            }

            // The server routes a watch to `Handler::watch`, because its answer
            // is a stream rather than one reply. Reaching here means something
            // called `handle` with it directly.
            Request::Watch { .. } => Err(RpcError::new(
                ErrorCode::BadRequest,
                "`watch` is answered as a stream, on a connection of its own",
            )),

            Request::Invite { id } => {
                let Some(quic) = &self.quic else {
                    return Err(RpcError::new(
                        ErrorCode::BadRequest,
                        "remote watching is off; start the engine with --quic <addr> to enable it",
                    ));
                };
                // Resolved to a full id first, so an invite can never name a
                // session that does not exist, and a prefix cannot quietly
                // grant access to whichever session it happens to match later.
                let entry = self.find(&id)?;
                let invite = quic.invite(&entry.id).map_err(|e| {
                    RpcError::new(
                        ErrorCode::Internal,
                        format!("could not mint an invite: {e}"),
                    )
                })?;
                Ok(Reply::Invite {
                    invite: invite.encode(),
                })
            }

            Request::Shutdown => {
                for entry in self.registry.list() {
                    if let Some(handle) = &entry.handle {
                        let _ = handle.kill().await;
                    }
                }
                // Long enough for the session tasks to record their exits and
                // for this reply to reach the client before the server stops
                // accepting and the process starts to exit.
                let stop = self.stop.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                    stop.send_replace(true);
                });
                Ok(Reply::Done)
            }

            Request::Forget { id } => {
                let entry = self.find(&id)?;
                self.registry
                    .forget(&entry.id, |handle| handle.status() != Status::Done)
                    .map_err(|error| {
                        let code = match error {
                            // Somebody else forgot it since `find`.
                            ForgetError::NotFound(_) => ErrorCode::UnknownSession,
                            ForgetError::Running(_) | ForgetError::Resuming(_) => {
                                ErrorCode::BadRequest
                            }
                        };
                        RpcError::new(code, error.to_string())
                    })?;
                // Written out now, like a spawn. A session that came back
                // because the engine stopped within the second would look like
                // it had refused to go.
                self.dirty.notify_one();
                Ok(Reply::Done)
            }

            Request::Kill { id } => {
                let entry = self.find(&id)?;
                // Idempotent: killing something already dead -- or restored
                // from a previous run, which is the same thing -- succeeds. The
                // caller wanted it stopped, and it is. Making a script check
                // status before every kill would just move a race from here into
                // every caller.
                if let Some(handle) = &entry.handle {
                    let _ = handle.kill().await;
                }
                Ok(Reply::Done)
            }
        }
    }

    async fn spawn(
        &self,
        agent_id: &str,
        cwd: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
        branch: Option<String>,
    ) -> Result<Reply, RpcError> {
        let agent = self.agents.get(agent_id).ok_or_else(|| {
            let known: Vec<&str> = self.agent_ids().collect();
            RpcError::new(
                ErrorCode::UnknownAgent,
                format!("no agent `{agent_id}`; known agents: {}", known.join(", ")),
            )
        })?;

        // Refused here rather than left to fail on exec, because "no such
        // file" names the program and not the reason. The fix is a line of
        // JSON, not a missing install, so the message says which key to add --
        // and lists the keys the manifest does have, which is what turns a
        // misspelt one into an obvious typo rather than a mystery.
        if !agent.available_here() {
            let named = agent.manifest().launch.platforms_named();
            let os = std::env::consts::OS;
            return Err(RpcError::new(
                ErrorCode::BadRequest,
                format!(
                    "agent `{agent_id}` does not say how to start on {os}; \
                     its manifest names a program for {} -- add `launch.on.{os}`",
                    named.join(", ")
                ),
            ));
        }

        // Recorded as an absolute path even when none was asked for, because
        // resuming has to happen in the same folder: an agent like Claude Code
        // files its conversations by folder. "The engine's own directory" or a
        // relative path would mean something else to the next engine.
        let cwd = match cwd {
            Some(dir) => std::path::absolute(&dir),
            None => std::env::current_dir(),
        }
        .map_err(|e| {
            RpcError::new(
                ErrorCode::BadRequest,
                format!("could not resolve the working directory: {e}"),
            )
        })?;

        let cwd = match &branch {
            Some(branch) => {
                if !cwd.is_dir() {
                    return Err(RpcError::new(
                        ErrorCode::BadRequest,
                        format!("working directory {} does not exist", cwd.display()),
                    ));
                }
                worktree::prepare(&cwd, branch, &self.worktree_root)
                    .await
                    .map_err(|e| RpcError::new(ErrorCode::BadRequest, e))?
            }
            None => cwd,
        };

        let config = sized(SessionConfig::default(), cols, rows);
        let session = start_in(agent, config, &cwd)?;

        // The `Session` value is dropped here and the session keeps running --
        // its task owns everything it needs. The registry keeps a handle, which
        // is all anything will ever need to reach it.
        let id = self.registry.insert(
            agent_id,
            Some(cwd),
            session.agent_session().map(String::from),
            branch,
            session.handle(),
        );
        // Persist the new session now rather than at the next tick: a spawn is
        // the one change a person would be surprised to see missing after a
        // crash.
        self.dirty.notify_one();
        let entry = self.find(&id)?;
        Ok(Reply::Session {
            session: self.info(&entry),
        })
    }

    /// Start a finished session again, keeping its id.
    fn resume(&self, id: &str, cols: Option<u16>, rows: Option<u16>) -> Result<Reply, RpcError> {
        let entry = self.find(id)?;
        if is_running(&entry) {
            // Like `kill` on a dead session: the caller wanted it running, and
            // it is.
            return Ok(Reply::Session {
                session: self.info(&entry),
            });
        }
        let (agent, cwd) = self.how_to_resume(&entry).map_err(|reason| {
            RpcError::new(
                ErrorCode::BadRequest,
                format!("session {} cannot be resumed: {reason}", entry.id),
            )
        })?;

        // Claimed before anything starts, so two resumes cannot both launch it.
        let claimed = self
            .registry
            .begin_resume(&entry.id, |handle| handle.status() != Status::Done)
            .map_err(|error| match error {
                ResumeError::NotFound(_) => {
                    RpcError::new(ErrorCode::UnknownSession, error.to_string())
                }
                ResumeError::Running(_) | ResumeError::AlreadyResuming(_) => {
                    RpcError::new(ErrorCode::BadRequest, error.to_string())
                }
            })?;

        let config = sized(SessionConfig::default(), cols, rows).resume(claimed.agent_session);
        let session = match start_in(agent, config, cwd) {
            Ok(session) => session,
            Err(error) => {
                self.registry.abort_resume(&entry.id);
                return Err(error);
            }
        };

        self.registry.finish_resume(&entry.id, session.handle());
        self.dirty.notify_one();
        let entry = self.find(&entry.id)?;
        Ok(Reply::Session {
            session: self.info(&entry),
        })
    }

    /// The agent and folder to resume a session with, or why it cannot be.
    ///
    /// Says nothing about whether it is still running; that is the caller's
    /// question.
    fn how_to_resume<'a>(
        &'a self,
        entry: &'a Entry<SessionHandle>,
    ) -> Result<(&'a Arc<Agent>, &'a Path), String> {
        let agent = self
            .agents
            .get(&entry.agent)
            .ok_or_else(|| format!("no agent `{}` is loaded", entry.agent))?;
        if !agent.can_resume() {
            return Err(format!(
                "agent `{}` has no `resume` in its manifest",
                entry.agent
            ));
        }
        // Sessions from before step 9 may have neither. Resuming one in the
        // wrong folder, or as "the latest conversation", could quietly bring
        // back someone else's work, so they are refused instead.
        let cwd = entry
            .cwd
            .as_deref()
            .ok_or("its working directory was not recorded")?;
        if agent.wants_session_uuid() && entry.agent_session.is_none() {
            return Err("its conversation id was not recorded".into());
        }
        Ok((agent, cwd))
    }

    /// How many people are watching `id` from elsewhere.
    fn remote_watchers_of(&self, id: &str) -> u32 {
        held(&self.remote_watchers).get(id).copied().unwrap_or(0)
    }

    /// What the person has to do about a session that needs them, if its agent's
    /// manifest says that approving or denying would not settle it.
    fn instead(&self, session: &SessionInfo) -> Option<String> {
        if session.status != Status::NeedsYou {
            return None;
        }
        let agent = self.agents.get(&session.agent)?;
        agent.instead(session.rule.as_deref()?).map(str::to_owned)
    }

    fn info(&self, entry: &Entry<SessionHandle>) -> SessionInfo {
        let summary = summary(entry);
        SessionInfo {
            instead: self.instead(&summary),
            resumable: !is_running(entry) && self.how_to_resume(entry).is_ok(),
            cwd: entry.cwd.as_ref().map(|p| p.display().to_string()),
            branch: entry.branch.clone(),
            remote_watchers: self.remote_watchers_of(&entry.id),
            ..summary
        }
    }

    /// The error for talking to a session that is not running.
    fn finished(&self, entry: &Entry<SessionHandle>) -> RpcError {
        let next = if self.how_to_resume(entry).is_ok() {
            format!("resume it with `resume {}`", entry.id)
        } else {
            "spawn a new one".into()
        };
        // "Finished" would be exactly the claim `lost` exists to avoid making.
        let what = if entry.restored.as_ref().is_some_and(|r| r.lost) {
            "was lost when the previous engine stopped"
        } else {
            "has already finished"
        };
        RpcError::new(
            ErrorCode::SessionFinished,
            format!("session {} {what}; {next}", entry.id),
        )
    }

    fn find(&self, id: &str) -> Result<Entry<SessionHandle>, RpcError> {
        self.registry.find(id).map_err(|error| match error {
            LookupError::NotFound(_) => RpcError::new(ErrorCode::UnknownSession, error.to_string()),
            // The request was understood, but does not say which session it
            // means. The message lists the candidates.
            LookupError::Ambiguous { .. } => {
                RpcError::new(ErrorCode::BadRequest, error.to_string())
            }
        })
    }
}

impl Handler for Engine {
    async fn handle(&self, request: Request) -> Response {
        self.dispatch(request).await.into()
    }

    async fn watch(
        &self,
        id: String,
        from: Viewer,
    ) -> Result<mpsc::Receiver<WatchEvent>, RpcError> {
        let entry = self.find(&id)?;
        // A session from a previous run has no terminal left to follow; say so
        // rather than streaming an empty screen.
        let handle = entry.handle.clone().ok_or_else(|| self.finished(&entry))?;
        // Counted only once the watch is certain to start, so a refused watch
        // never shows up as someone looking.
        let counted = match from {
            Viewer::Remote => Some(RemoteWatcher::enter(&self.remote_watchers, &id)),
            Viewer::Local => None,
        };
        let (events, receiver) = mpsc::channel(WATCH_DEPTH);
        tokio::spawn(forward_watch(handle, events, counted));
        Ok(receiver)
    }
}

/// Pass a session's terminal on to one watching client, until either the
/// session ends or the client goes.
/// `counted` is held, not read: dropping it is what takes the session's
/// watcher count back down, however this function returns.
async fn forward_watch(
    handle: SessionHandle,
    events: mpsc::Sender<WatchEvent>,
    counted: Option<RemoteWatcher>,
) {
    let _counted = counted;
    loop {
        let Some(Watch {
            repaint,
            mut stream,
        }) = handle.watch().await
        else {
            // Finished before (or while) being watched. Its last screen
            // survives as text, which is worth showing before saying so.
            let screen = handle.snapshot().screen;
            let (cols, rows) = screen.size();
            let last = WatchEvent::Repaint {
                cols,
                rows,
                data: screen.repaint(),
            };
            if events.send(last).await.is_ok() {
                let _ = events.send(WatchEvent::Ended).await;
            }
            return;
        };

        if events.send(repaint_event(repaint)).await.is_err() {
            return;
        }

        loop {
            // Also waiting on the client, so one that leaves while the session
            // is quiet releases its subscription now, not at the next output.
            let item = tokio::select! {
                item = stream.recv() => item,
                () = events.closed() => return,
            };
            let event = match item {
                Ok(StreamItem::Output(data)) => WatchEvent::Output {
                    data: data.to_string(),
                },
                Ok(StreamItem::Repaint(repaint)) => repaint_event(repaint),
                // Too far behind: the output it missed is gone. Watching again
                // starts it from a fresh repaint, which is what it needs anyway.
                Err(RecvError::Lagged(_)) => break,
                Err(RecvError::Closed) => {
                    let _ = events.send(WatchEvent::Ended).await;
                    return;
                }
            };
            if events.send(event).await.is_err() {
                return;
            }
        }
    }
}

fn repaint_event(repaint: Repaint) -> WatchEvent {
    WatchEvent::Repaint {
        cols: repaint.cols,
        rows: repaint.rows,
        data: repaint.data.to_string(),
    }
}

/// A session as the engine sees it, before deciding whether it can be resumed
/// before anyone has been counted watching it, and before its manifest has been
/// asked what it needs: those all need the engine, so [`Engine::info`] supplies
/// them.
fn summary(entry: &Entry<SessionHandle>) -> SessionInfo {
    match (&entry.handle, &entry.restored) {
        (Some(handle), _) => {
            let snapshot = handle.snapshot();
            SessionInfo {
                id: entry.id.clone(),
                agent: entry.agent.clone(),
                status: snapshot.status,
                since_ms: snapshot.since.saturating_since(Timestamp::ZERO).as_millis() as u64,
                status_for_ms: handle.status_age().as_millis() as u64,
                rule: snapshot.rule,
                instead: None,
                pid: snapshot.pid,
                exit_code: snapshot.exit_code,
                lost: false,
                resumable: false,
                cwd: None,
                branch: None,
                remote_watchers: 0,
            }
        }
        (None, Some(record)) => SessionInfo {
            id: entry.id.clone(),
            agent: entry.agent.clone(),
            status: record.status,
            since_ms: record
                .status_since_unix_ms
                .saturating_sub(record.created_unix_ms),
            // Wall clock on both sides, because the monotonic clock the live
            // path uses did not survive the restart.
            status_for_ms: now_unix_ms().saturating_sub(record.status_since_unix_ms),
            rule: record.rule.clone(),
            instead: None,
            pid: None,
            exit_code: record.exit_code,
            lost: record.lost,
            resumable: false,
            cwd: None,
            branch: None,
            remote_watchers: 0,
        },
        // The registry only ever creates entries one way or the other. If that
        // changes, an honest "done, unknown" is a better answer than a panic in
        // the middle of serving a request.
        (None, None) => SessionInfo {
            id: entry.id.clone(),
            agent: entry.agent.clone(),
            status: Status::Done,
            since_ms: 0,
            status_for_ms: 0,
            rule: None,
            instead: None,
            pid: None,
            exit_code: None,
            lost: true,
            resumable: false,
            cwd: None,
            branch: None,
            remote_watchers: 0,
        },
    }
}

/// Whether a session's process is still going.
///
/// `Done` rather than "the task has ended": a child that has exited is gone
/// even while its session task drains the last of its output, and a resume
/// should not have to wait for that.
fn is_running(entry: &Entry<SessionHandle>) -> bool {
    entry
        .handle
        .as_ref()
        .is_some_and(|handle| handle.status() != Status::Done)
}

fn sized(config: SessionConfig, cols: Option<u16>, rows: Option<u16>) -> SessionConfig {
    match (cols, rows) {
        (Some(cols), Some(rows)) => config.size(cols, rows),
        _ => config,
    }
}

/// Start `agent` in `cwd`.
fn start_in(agent: &Arc<Agent>, config: SessionConfig, cwd: &Path) -> Result<Session, RpcError> {
    // Checked here so the error says what is actually wrong. Left to the OS, a
    // missing directory surfaces as a generic spawn failure that names the
    // program, not the path -- and for a resume, the folder may well have been
    // deleted since.
    if !cwd.is_dir() {
        return Err(RpcError::new(
            ErrorCode::BadRequest,
            format!("working directory {} does not exist", cwd.display()),
        ));
    }
    Session::spawn(Arc::clone(agent), config.cwd(cwd))
        .map_err(|e| RpcError::new(ErrorCode::SpawnFailed, format!("{e:#}")))
}
