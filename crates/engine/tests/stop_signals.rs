//! Being told to stop by the operating system, rather than by a client.
//!
//! The real `argus-engine` binary, because a signal is something that happens
//! to a process. Each test lets an agent finish, tells the engine to stop at
//! once, and reads the state file back. The persister wakes every second, so a
//! finish that recent is usually not on disk yet: only the save on the way out
//! puts it there. Without one the agent comes back as `lost`, which says it was
//! cut short when it was not.
//!
//! The exit code is checked too. It tells an engine that stopped from one that
//! was stopped, every time, where the state file only shows it when the timing
//! is unlucky.

use std::ffi::OsString;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use argus_control_server::{Client, ClientError, unique_pipe_name};
use argus_protocol::{Reply, Request, Status};

const LIMIT: Duration = Duration::from_secs(20);

/// What the test's agent exits with: nothing a crash or a kill would produce.
const AGENT_EXIT_CODE: u32 = 7;

/// An agent that finishes by itself, straight away.
#[cfg(windows)]
fn short_lived_agent() -> (PathBuf, Vec<String>) {
    let root = std::env::var_os("SystemRoot").expect("SystemRoot should be set on Windows");
    (
        PathBuf::from(root).join("System32").join("cmd.exe"),
        vec!["/c".into(), "exit".into(), AGENT_EXIT_CODE.to_string()],
    )
}

#[cfg(unix)]
fn short_lived_agent() -> (PathBuf, Vec<String>) {
    (
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), format!("exit {AGENT_EXIT_CODE}")],
    )
}

/// A folder holding one engine's manifests and state, removed afterwards.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("argus-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("manifests")).unwrap();
        let (program, args) = short_lived_agent();
        let manifest = format!(
            r#"{{
              "id": "brief",
              "display_name": "Brief",
              "launch": {{ "program": {program}, "args": {args} }},
              "rules": [
                {{ "name": "anything", "status": "working", "pattern": "\\S", "region": {{ "last_lines": 5 }} }}
              ]
            }}"#,
            program = serde_json::to_string(&program).unwrap(),
            args = serde_json::to_string(&args).unwrap(),
        );
        fs::write(dir.join("manifests").join("brief.json"), manifest).unwrap();
        Self(dir)
    }

    fn state(&self) -> PathBuf {
        self.0.join("state.json")
    }

    fn engine_args(&self, pipe: &str) -> Vec<OsString> {
        vec![
            "--manifests".into(),
            self.0.join("manifests").into(),
            "--pipe".into(),
            pipe.into(),
            "--state".into(),
            self.state().into(),
        ]
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

async fn connect(pipe: &str) -> Client {
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        match Client::connect(pipe).await {
            Ok(client) => return client,
            Err(ClientError::NotRunning(_)) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(e) => panic!("could not connect to the engine: {e}"),
        }
    }
}

/// Run the agent, and return the moment the engine reports it finished.
async fn run_an_agent_to_its_end(client: &mut Client) {
    client
        .call(Request::Spawn {
            agent: "brief".into(),
            cwd: None,
            cols: None,
            rows: None,
            worktree: None,
        })
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        let Reply::Sessions { sessions } = client.call(Request::List).await.unwrap() else {
            panic!("`list` answered with something else");
        };
        if sessions[0].status == Status::Done {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the agent never finished: {sessions:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn assert_the_finish_was_saved(state: &Path) {
    let text = fs::read_to_string(state).expect("the engine should have written its state");
    let saved: serde_json::Value = serde_json::from_str(&text).unwrap();
    let session = &saved["sessions"][0];
    assert_eq!(session["status"], "done", "{text}");
    assert_eq!(session["exit_code"], AGENT_EXIT_CODE, "{text}");
}

/// The engine in a terminal of its own, where closing the window and pressing
/// Ctrl+Break are the real events rather than imitations of them.
mod in_a_terminal {
    use std::io::Read;
    use std::sync::mpsc;

    use argus_pty::{ConPtyProcess, PtyProcess, SpawnConfig, SpawnedPty};

    use super::*;

    /// ConPTY asks where the cursor is before it shows anything, and waits.
    const CURSOR_QUERY: &str = "\x1b[6n";
    const CURSOR_REPLY: &[u8] = b"\x1b[1;1R";

    enum Output {
        CursorQuery,
        /// The engine is up. The reader comes back with the news: on Unix a
        /// terminal only hangs up once every handle to it is closed, and a
        /// thread still blocked reading would hold one open.
        Listening(Box<dyn Read + Send>),
    }

    struct Terminal {
        process: ConPtyProcess,
        reader: Box<dyn Read + Send>,
    }

    impl Terminal {
        fn start(scratch: &Scratch, pipe: &str) -> Self {
            let config = SpawnConfig::new(env!("CARGO_BIN_EXE_argus-engine"))
                .args(scratch.engine_args(pipe));
            let SpawnedPty {
                mut process,
                mut reader,
            } = ConPtyProcess::spawn(&config).expect("argus-engine should start");

            let (tx, rx) = mpsc::channel();
            std::thread::spawn(move || {
                let mut seen = String::new();
                let mut buf = [0u8; 4096];
                let mut answered = false;
                while let Ok(n @ 1..) = reader.read(&mut buf) {
                    seen.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if !answered && seen.contains(CURSOR_QUERY) {
                        answered = true;
                        let _ = tx.send(Output::CursorQuery);
                    }
                    if seen.contains("listening on") {
                        let _ = tx.send(Output::Listening(reader));
                        return;
                    }
                }
                panic!("the engine stopped before it was listening:\n{seen}");
            });

            loop {
                match rx.recv_timeout(LIMIT).expect("the engine should start") {
                    Output::CursorQuery => process.write(CURSOR_REPLY).unwrap(),
                    Output::Listening(reader) => return Self { process, reader },
                }
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn closing_the_terminal_saves_what_just_happened() {
        let scratch = Scratch::new("close");
        let pipe = unique_pipe_name("close");
        let terminal = Terminal::start(&scratch, &pipe);
        let engine = exit::Watch::new(terminal.process.process_id().unwrap());
        run_an_agent_to_its_end(&mut connect(&pipe).await).await;

        drop(terminal.reader);
        drop(terminal.process);

        assert_eq!(engine.wait(LIMIT), Some(0), "stopped, not killed");
        assert_the_finish_was_saved(&scratch.state());
    }

    /// The key as Windows Terminal sends it: `VK_CANCEL` pressed with Ctrl
    /// held, spelled as a whole key event because no character stands for it.
    #[cfg(windows)]
    const CTRL_BREAK: &[u8] = b"\x1b[3;70;3;1;264;1_";

    #[cfg(windows)]
    #[tokio::test(flavor = "multi_thread")]
    async fn ctrl_break_saves_what_just_happened() {
        let scratch = Scratch::new("break");
        let pipe = unique_pipe_name("break");
        let mut terminal = Terminal::start(&scratch, &pipe);
        let engine = exit::Watch::new(terminal.process.process_id().unwrap());
        run_an_agent_to_its_end(&mut connect(&pipe).await).await;

        terminal.process.write(CTRL_BREAK).unwrap();

        assert_eq!(engine.wait(LIMIT), Some(0), "stopped, not killed");
        assert_the_finish_was_saved(&scratch.state());
    }
}

/// What a service manager, a plain `kill`, or `nohup` does.
#[cfg(unix)]
mod signalled {
    use std::process::{Child, Command, Stdio};

    use super::*;

    /// An engine with no terminal, killed if a test ends before it does.
    struct Engine(Child);

    impl Engine {
        fn start(command: &mut Command) -> Self {
            let child = command
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("argus-engine should start");
            Self(child)
        }

        fn send(&self, signal: libc::c_int) {
            let pid = libc::pid_t::try_from(self.0.id()).unwrap();
            // SAFETY: `kill` takes no pointers, and this child has not been
            // waited for, so its pid cannot belong to another process.
            assert_eq!(unsafe { libc::kill(pid, signal) }, 0);
        }

        /// The exit code, or `None` if a signal ended it.
        async fn exit_code(&mut self) -> Option<i32> {
            let deadline = tokio::time::Instant::now() + LIMIT;
            loop {
                if let Some(status) = self.0.try_wait().unwrap() {
                    return status.code();
                }
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "the engine never stopped"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    impl Drop for Engine {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn sigterm_saves_what_just_happened() {
        let scratch = Scratch::new("term");
        let pipe = unique_pipe_name("term");
        let mut engine = Engine::start(
            Command::new(env!("CARGO_BIN_EXE_argus-engine")).args(scratch.engine_args(&pipe)),
        );
        run_an_agent_to_its_end(&mut connect(&pipe).await).await;

        engine.send(libc::SIGTERM);

        assert_eq!(engine.exit_code().await, Some(0), "stopped, not killed");
        assert_the_finish_was_saved(&scratch.state());
    }

    /// `nohup` works by starting a program with SIGHUP already ignored. An
    /// engine that listened for it regardless would undo that, and closing the
    /// terminal would take every agent with it.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_engine_started_under_nohup_outlives_its_terminal() {
        let scratch = Scratch::new("nohup");
        let pipe = unique_pipe_name("nohup");
        let mut engine = Engine::start(
            Command::new("/bin/sh")
                .args(["-c", "trap '' HUP; exec \"$0\" \"$@\""])
                .arg(env!("CARGO_BIN_EXE_argus-engine"))
                .args(scratch.engine_args(&pipe)),
        );
        drop(connect(&pipe).await);

        engine.send(libc::SIGHUP);
        // Long enough for an engine that did listen to be gone.
        tokio::time::sleep(Duration::from_millis(500)).await;
        run_an_agent_to_its_end(&mut connect(&pipe).await).await;

        engine.send(libc::SIGTERM);
        assert_eq!(engine.exit_code().await, Some(0), "stopped, not killed");
    }
}

/// How a process ended, for one whose `Child` is gone: closing a terminal means
/// dropping everything that held it, the child's handle included.
#[cfg(windows)]
mod exit {
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE,
        WaitForSingleObject,
    };

    /// Opened while the process is alive. The handle is what keeps its pid, and
    /// its exit code, from being let go.
    pub struct Watch(HANDLE);

    impl Watch {
        pub fn new(pid: u32) -> Self {
            // SAFETY: no pointers; the result is checked before it is used.
            let handle = unsafe {
                OpenProcess(
                    PROCESS_SYNCHRONIZE | PROCESS_QUERY_LIMITED_INFORMATION,
                    0,
                    pid,
                )
            };
            assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
            Self(handle)
        }

        /// The exit code, or `None` if it is still running after `limit`.
        pub fn wait(&self, limit: Duration) -> Option<u32> {
            let millis = u32::try_from(limit.as_millis()).unwrap();
            let mut code = 0;
            // SAFETY: `self.0` is open until `Drop`, and `code` outlives the
            // call that writes to it.
            unsafe {
                if WaitForSingleObject(self.0, millis) != WAIT_OBJECT_0 {
                    return None;
                }
                assert_ne!(GetExitCodeProcess(self.0, &mut code), 0);
            }
            Some(code)
        }
    }

    impl Drop for Watch {
        fn drop(&mut self) {
            // SAFETY: opened in `new`, and closed only here.
            unsafe { CloseHandle(self.0) };
        }
    }
}

#[cfg(unix)]
mod exit {
    use std::time::{Duration, Instant};

    /// A child of this process that nothing else will wait for.
    pub struct Watch(libc::pid_t);

    impl Watch {
        pub fn new(pid: u32) -> Self {
            Self(pid.try_into().unwrap())
        }

        /// The exit code, or `None` if a signal ended it or it is still running
        /// after `limit`.
        pub fn wait(&self, limit: Duration) -> Option<u32> {
            let deadline = Instant::now() + limit;
            let mut status = 0;
            loop {
                // SAFETY: `status` outlives the call that writes to it.
                match unsafe { libc::waitpid(self.0, &mut status, libc::WNOHANG) } {
                    0 if Instant::now() < deadline => {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    0 => return None,
                    pid if pid == self.0 => {
                        return libc::WIFEXITED(status)
                            .then(|| libc::WEXITSTATUS(status).try_into().unwrap());
                    }
                    _ => panic!("waitpid: {}", std::io::Error::last_os_error()),
                }
            }
        }
    }
}
