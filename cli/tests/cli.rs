//! The real `argus-cli` binary against a real engine.
//!
//! The engine runs in-process on a private pipe; the CLI runs as a separate
//! process, exactly as a person would run it. Arguments go straight to the
//! binary through `Command`, with no shell in between to reinterpret them.

use std::path::PathBuf;
use std::process::Output;
use std::sync::Arc;
use std::time::Duration;

use argus_control_server::{QuicListener, Server, unique_pipe_name};
use argus_engine::Engine;
use argus_manifest::Agent;
use argus_protocol::Reply;
use tokio::sync::oneshot;

const LIMIT: Duration = Duration::from_secs(20);

/// A shell that exists here, the arguments that make it print a prompt, and
/// the prompt to look for.
///
/// These tests need idle to be detectable, which means a shell that shows
/// something recognisable while it waits. `cmd.exe` always does. `sh` only
/// does when it is interactive, hence `-i`; its prompt is `$ ` as a user and
/// `# ` as root, and macOS answers `sh-3.2$ `, so the pattern matches the
/// ending rather than the whole line.
#[cfg(windows)]
fn test_shell() -> (PathBuf, Vec<String>, &'static str) {
    let root = std::env::var_os("SystemRoot").expect("SystemRoot should be set on Windows");
    (
        PathBuf::from(root).join("System32").join("cmd.exe"),
        Vec::new(),
        r"(?m)^[A-Za-z]:\\[^\n]*>$",
    )
}

#[cfg(unix)]
fn test_shell() -> (PathBuf, Vec<String>, &'static str) {
    (
        PathBuf::from("/bin/sh"),
        vec!["-i".to_string()],
        r"(?m)[$#] ?$",
    )
}

/// Idle at a prompt and working at anything else, as the shipped shell is. The
/// second half matters: with no rule for it, a session is never seen to leave
/// idle, and there is nothing for a wait to notice.
fn shell_agent() -> Agent {
    let shell = test_shell();
    let json = format!(
        r#"{{
          "id": "test-shell",
          "display_name": "Test Shell",
          "launch": {{ "program": {program}, "args": {args} }},
          "rules": [
            {{
              "name": "cmd-prompt",
              "status": "idle",
              "pattern": {pattern},
              "region": {{ "last_lines": 3 }}
            }},
            {{
              "name": "question",
              "status": "needs_you",
              "pattern": "\\(y/n\\)\\s*$",
              "priority": 10,
              "region": {{ "last_lines": 1 }}
            }},
            {{
              "name": "busy",
              "status": "working",
              "pattern": "\\S",
              "priority": -10
            }}
          ]
        }}"#,
        program = serde_json::to_string(&shell.0).unwrap(),
        args = serde_json::to_string(&shell.1).unwrap(),
        pattern = serde_json::to_string(shell.2).unwrap(),
    );
    Agent::from_json(&json, "test-shell.json").unwrap()
}

struct Running {
    pipe: String,
    engine: Arc<Engine>,
    _stop: oneshot::Sender<()>,
}

fn start(label: &str) -> Running {
    serve(label, Engine::new([shell_agent()]).unwrap())
}

/// An engine that also accepts invited watchers, on loopback.
fn start_with_quic(label: &str) -> Running {
    let listener = Arc::new(QuicListener::bind("127.0.0.1:0".parse().unwrap()).unwrap());
    let engine = Engine::new([shell_agent()])
        .unwrap()
        .with_quic(Arc::clone(&listener));
    let running = serve(label, engine);
    let engine = Arc::clone(&running.engine);
    let stopped = engine.stopped();
    tokio::spawn(listener.serve_forever(engine, stopped));
    running
}

fn serve(label: &str, engine: Engine) -> Running {
    let pipe = unique_pipe_name(label);
    let engine = Arc::new(engine);
    let server = Server::bind(&pipe).unwrap();
    let (stop, stopped) = oneshot::channel::<()>();
    let serving = Arc::clone(&engine);
    tokio::spawn(async move {
        let _ = server
            .run(serving, async {
                let _ = stopped.await;
            })
            .await;
    });
    Running {
        pipe,
        engine,
        _stop: stop,
    }
}

/// Run `argus-cli --pipe <pipe> <args...>`.
async fn cli(pipe: &str, args: &[&str]) -> Output {
    tokio::process::Command::new(env!("CARGO_BIN_EXE_argus-cli"))
        .arg("--pipe")
        .arg(pipe)
        .args(args)
        .output()
        .await
        .expect("argus-cli should run")
}

fn stdout(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Whether a screen is showing a shell prompt.
///
/// `cmd.exe` ends its prompt with `>` and `sh` with `$`. Matching the one
/// character keeps this independent of the rest of the prompt, which carries
/// the working directory on Windows and nothing on Unix.
fn shows_a_prompt(text: &str) -> bool {
    #[cfg(windows)]
    {
        text.contains('>')
    }
    #[cfg(unix)]
    {
        text.contains('$')
    }
}

/// Re-run a command until its stdout satisfies `predicate`.
async fn poll(pipe: &str, args: &[&str], what: &str, predicate: impl Fn(&str) -> bool) -> String {
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        let output = cli(pipe, args).await;
        let text = stdout(&output);
        if output.status.success() && predicate(&text) {
            return text;
        }
        if tokio::time::Instant::now() >= deadline {
            panic!(
                "timed out waiting for {what}\n--- stdout ---\n{text}\n--- stderr ---\n{}",
                stderr(&output)
            );
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// A command that is busy for three seconds, then prints `all-finished`.
#[cfg(windows)]
const SLOW: &str = "ping -n 4 127.0.0.1 >nul & echo all-finished";
#[cfg(unix)]
const SLOW: &str = "sleep 3; echo all-finished";

/// A command that asks something, and once answered does what [`SLOW`] does.
#[cfg(windows)]
const ASKS: &str = "set /p x=go (y/n)& echo on-it& ping -n 4 127.0.0.1 >nul& echo all-finished";
#[cfg(unix)]
const ASKS: &str = "printf 'go (y/n)'; read x; echo on-it; sleep 3; echo all-finished";

/// `spawn` prints `<id>  <agent>  <status> ...`; the id is the first word.
async fn spawn(pipe: &str) -> String {
    let output = cli(pipe, &["spawn", "test-shell"]).await;
    assert!(output.status.success(), "spawn failed: {}", stderr(&output));
    stdout(&output)
        .split_whitespace()
        .next()
        .expect("spawn should print an id")
        .to_string()
}

#[tokio::test(flavor = "multi_thread")]
async fn watch_prints_json_events_until_the_session_ends() {
    let engine = start("cli-watch");
    let id = spawn(&engine.pipe).await;
    poll(&engine.pipe, &["screen", &id], "the prompt", |text| {
        shows_a_prompt(text)
    })
    .await;

    let watch = tokio::process::Command::new(env!("CARGO_BIN_EXE_argus-cli"))
        .args(["--pipe", &engine.pipe, "--json", "watch", &id])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("argus-cli should run");

    // Let it attach, then end the session from another process. If it attaches
    // late, it is shown the finished screen instead, and must still end.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let kill = cli(&engine.pipe, &["kill", &id]).await;
    assert!(kill.status.success(), "kill failed: {}", stderr(&kill));

    let output = tokio::time::timeout(LIMIT, watch.wait_with_output())
        .await
        .expect("watch should exit once the session ends")
        .unwrap();
    assert!(output.status.success(), "watch failed: {}", stderr(&output));

    let text = stdout(&output);
    let events: Vec<serde_json::Value> = text
        .lines()
        .map(|line| serde_json::from_str(line).expect("each line is one JSON event"))
        .collect();
    assert_eq!(events.first().unwrap()["event"], "repaint", "{text}");
    assert_eq!(events.last().unwrap()["event"], "ended", "{text}");
}

/// Everything two people do: one mints an invite, the other pastes it.
///
/// The watcher is given a pipe nothing listens on, because on their machine
/// there may be no engine at all.
#[tokio::test(flavor = "multi_thread")]
async fn an_invite_is_all_another_machine_needs_to_watch() {
    let engine = start_with_quic("cli-invite");
    let elsewhere = unique_pipe_name("cli-invite-elsewhere");
    let id = spawn(&engine.pipe).await;
    poll(&engine.pipe, &["screen", &id], "the prompt", |text| {
        shows_a_prompt(text)
    })
    .await;

    let invite = cli(&engine.pipe, &["invite", &id]).await;
    assert!(invite.status.success(), "{}", stderr(&invite));
    let token = stdout(&invite).trim().to_string();
    assert!(
        stderr(&invite).contains("It connects them to 127.0.0.1:"),
        "whoever hands it over should see where it points: {}",
        stderr(&invite)
    );

    let watch = tokio::process::Command::new(env!("CARGO_BIN_EXE_argus-cli"))
        .args(["--pipe", &elsewhere, "--json", "watch", &token])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("argus-cli should run");
    // The engine counts remote watchers, so there is no need to guess when
    // this one has arrived.
    poll(&engine.pipe, &["--json", "list"], "the watcher", |text| {
        text.contains("\"remote_watchers\": 1")
    })
    .await;

    let again = cli(&elsewhere, &["watch", &token]).await;
    assert_eq!(again.status.code(), Some(1), "an invite works once");
    assert!(stderr(&again).contains("Forbidden"), "{}", stderr(&again));

    let kill = cli(&engine.pipe, &["kill", &id]).await;
    assert!(kill.status.success(), "{}", stderr(&kill));
    let output = tokio::time::timeout(LIMIT, watch.wait_with_output())
        .await
        .expect("the watch should end with the session")
        .unwrap();
    assert!(output.status.success(), "{}", stderr(&output));
    let text = stdout(&output);
    assert!(text.starts_with(r#"{"event":"repaint""#), "{text}");
    assert!(text.trim_end().ends_with(r#"{"event":"ended"}"#), "{text}");
}

/// Half a token, the usual result of a bad copy, is not a session id.
#[tokio::test(flavor = "multi_thread")]
async fn a_damaged_invite_says_so() {
    let output = cli(
        &unique_pipe_name("cli-damaged"),
        &["watch", "argus1:1.3fa1c2d4"],
    )
    .await;
    assert_eq!(output.status.code(), Some(2));
    assert!(
        stderr(&output).contains("damaged or incomplete"),
        "{}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn spawn_screen_send_list_and_kill() {
    let engine = start("cli-lifecycle");
    let pipe = &engine.pipe;

    let empty = cli(pipe, &["list"]).await;
    assert!(empty.status.success());
    assert!(stdout(&empty).contains("no sessions"));

    let id = spawn(pipe).await;
    assert_eq!(id.len(), 8, "expected an 8-character id, got {id:?}");

    // The prompt shows up on the emulated screen.
    poll(pipe, &["screen", &id], "the prompt", |text| {
        shows_a_prompt(text)
    })
    .await;

    // Words after the id are joined and followed by Enter.
    let sent = cli(pipe, &["send", &id, "echo", "hello-from-cli"]).await;
    assert!(sent.status.success(), "send failed: {}", stderr(&sent));
    poll(pipe, &["screen", &id], "the echoed text", |text| {
        text.lines().any(|line| line == "hello-from-cli")
    })
    .await;

    // The list shows the session idle, under the rule that decided it.
    let listed = poll(pipe, &["list"], "an idle row", |text| text.contains("idle")).await;
    let row = listed.lines().find(|line| line.starts_with(&id)).unwrap();
    assert!(
        row.contains("test-shell") && row.contains("cmd-prompt"),
        "row: {row}"
    );

    // A prefix is enough.
    let killed = cli(pipe, &["kill", &id[..3]]).await;
    assert!(killed.status.success(), "kill failed: {}", stderr(&killed));
    poll(pipe, &["list"], "the session to finish", |text| {
        text.contains("done")
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn no_enter_and_key_compose_into_one_command() {
    // Type without pressing Enter, then press it as a separate named key. Proves
    // `--no-enter` really withholds the keystroke and `--key enter` really sends
    // the same byte a manifest's "enter" would.
    let engine = start("cli-keys");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;
    poll(pipe, &["screen", &id], "the prompt", |text| {
        shows_a_prompt(text)
    })
    .await;

    let typed = cli(
        pipe,
        &["send", &id, "--no-enter", "echo", "split-keystroke"],
    )
    .await;
    assert!(typed.status.success(), "{}", stderr(&typed));
    // Typed but not run: the text is on the prompt line, no output line yet.
    poll(pipe, &["screen", &id], "the typed text", |text| {
        text.contains("echo split-keystroke")
    })
    .await;

    let entered = cli(pipe, &["send", &id, "--key", "enter"]).await;
    assert!(entered.status.success(), "{}", stderr(&entered));
    poll(pipe, &["screen", &id], "the command to run", |text| {
        text.lines().any(|line| line == "split-keystroke")
    })
    .await;

    cli(pipe, &["kill", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn json_output_is_the_engines_reply_verbatim() {
    let engine = start("cli-json");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;

    let output = cli(pipe, &["--json", "list"]).await;
    assert!(output.status.success());
    let reply: Reply = serde_json::from_str(&stdout(&output)).expect("--json should be valid JSON");
    match reply {
        Reply::Sessions { sessions } => assert_eq!(sessions[0].id, id),
        other => panic!("unexpected reply {other:?}"),
    }

    cli(pipe, &["kill", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn engine_errors_exit_1_with_the_code_named() {
    let engine = start("cli-errors");
    let pipe = &engine.pipe;

    let missing = cli(pipe, &["screen", "deadbeef"]).await;
    assert_eq!(missing.status.code(), Some(1));
    assert!(
        stderr(&missing).contains("UnknownSession"),
        "{}",
        stderr(&missing)
    );

    // An unknown agent lists the ones that do exist -- the most useful thing to
    // tell someone who just mistyped one.
    let bad_agent = cli(pipe, &["spawn", "claude-cod"]).await;
    assert_eq!(bad_agent.status.code(), Some(1));
    let message = stderr(&bad_agent);
    assert!(
        message.contains("UnknownAgent") && message.contains("test-shell"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn resume_refuses_an_agent_that_cannot_and_takes_a_size() {
    let engine = start("cli-resume");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;
    cli(pipe, &["kill", &id]).await;
    poll(pipe, &["list"], "the session to finish", |out| {
        out.contains("done")
    })
    .await;

    // The test shell's manifest has no `resume`: refused, exit 1, with why.
    let refused = cli(pipe, &["resume", &id[..4], "--size", "100x30"]).await;
    assert_eq!(refused.status.code(), Some(1));
    let message = stderr(&refused);
    assert!(
        message.contains("no `resume`") && message.contains("BadRequest"),
        "{message}"
    );
    assert!(!stdout(&cli(pipe, &["list"]).await).contains('*'));

    let bad_size = cli(pipe, &["resume", &id, "--size", "wide"]).await;
    assert_eq!(bad_size.status.code(), Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn forget_takes_a_finished_session_off_the_list() {
    let engine = start("cli-forget");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;

    // Refused while it runs, and still there to be killed.
    let refused = cli(pipe, &["forget", &id]).await;
    assert_eq!(refused.status.code(), Some(1));
    assert!(
        stderr(&refused).contains("kill it first"),
        "{}",
        stderr(&refused)
    );

    cli(pipe, &["kill", &id]).await;
    poll(pipe, &["list"], "the session to finish", |out| {
        out.contains("done")
    })
    .await;

    let forgotten = cli(pipe, &["forget", &id[..4]]).await;
    assert!(forgotten.status.success(), "{}", stderr(&forgotten));
    let listed = stdout(&cli(pipe, &["list"]).await);
    assert!(!listed.contains(&id), "{listed}");
}

#[tokio::test(flavor = "multi_thread")]
async fn forget_finished_clears_the_list_down_to_what_still_runs() {
    let engine = start("cli-forget-finished");
    let pipe = &engine.pipe;
    let (first, second, running) = (spawn(pipe).await, spawn(pipe).await, spawn(pipe).await);
    cli(pipe, &["kill", &first]).await;
    cli(pipe, &["kill", &second]).await;
    poll(pipe, &["list"], "both to finish", |out| {
        out.matches("done").count() == 2
    })
    .await;

    let forgotten = cli(pipe, &["forget", "--finished"]).await;
    assert!(forgotten.status.success(), "{}", stderr(&forgotten));
    assert_eq!(stdout(&forgotten).trim(), "forgot 2 sessions");
    let listed = stdout(&cli(pipe, &["list"]).await);
    assert!(
        listed.contains(&running) && !listed.contains(&first) && !listed.contains(&second),
        "{listed}"
    );

    // One or the other: an id with `--finished` is somebody expecting it to
    // narrow things down, and it would not.
    let both = cli(pipe, &["forget", &running, "--finished"]).await;
    assert_eq!(both.status.code(), Some(2));
    let neither = cli(pipe, &["forget"]).await;
    assert_eq!(neither.status.code(), Some(2));
    cli(pipe, &["kill", &running]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn wait_returns_once_the_session_stops_and_says_where() {
    let engine = start("cli-wait");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;

    // A shell starts by working out its prompt, so this really does wait.
    let idle = cli(pipe, &["wait", &id[..4], "--timeout", "20"]).await;
    assert!(idle.status.success(), "{}", stderr(&idle));
    assert!(
        stdout(&idle).starts_with(&id) && stdout(&idle).contains("idle"),
        "{}",
        stdout(&idle)
    );

    // An idle shell is not about to need anybody. Out of time is its own exit
    // code, and still says where the session is.
    let never_asked = cli(pipe, &["wait", &id, "--for", "needs-you", "--timeout", "1"]).await;
    assert_eq!(never_asked.status.code(), Some(4));
    assert!(
        stdout(&never_asked).contains("idle"),
        "{}",
        stdout(&never_asked)
    );

    // Finishing is the end of any hope of idle, so this returns at once instead
    // of sitting out its twenty seconds.
    cli(pipe, &["kill", &id]).await;
    let done = cli(pipe, &["wait", &id, "--for", "done", "--timeout", "20"]).await;
    assert!(done.status.success(), "{}", stderr(&done));
    let started = std::time::Instant::now();
    let too_late = cli(pipe, &["wait", &id, "--for", "idle", "--timeout", "20"]).await;
    assert_eq!(too_late.status.code(), Some(1));
    assert!(started.elapsed() < Duration::from_secs(10));

    let unknown = cli(pipe, &["wait", "deadbeef"]).await;
    assert_eq!(unknown.status.code(), Some(1));
    assert!(
        stderr(&unknown).contains("UnknownSession"),
        "{}",
        stderr(&unknown)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn send_and_wait_comes_back_when_the_work_is_done_not_before() {
    let engine = start("cli-send-wait");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;
    cli(pipe, &["wait", &id, "--timeout", "20"]).await;

    let sent = cli(pipe, &["send", &id, "--wait", "--timeout", "20", SLOW]).await;
    assert!(sent.status.success(), "{}", stderr(&sent));
    assert!(stdout(&sent).contains("idle"), "{}", stdout(&sent));
    let screen = stdout(&cli(pipe, &["screen", &id]).await);
    assert!(
        screen.lines().any(|line| line.trim() == "all-finished"),
        "came back too early:\n{screen}"
    );

    // Time is up while it is still at it.
    let cut_short = cli(pipe, &["send", &id, "--wait", "--timeout", "1", SLOW]).await;
    assert_eq!(cut_short.status.code(), Some(4));
    assert!(
        stdout(&cut_short).contains("working"),
        "{}",
        stdout(&cut_short)
    );

    // A limit on a wait nobody asked for is a mistake worth pointing out.
    let no_wait = cli(pipe, &["send", &id, "--timeout", "1", "echo"]).await;
    assert_eq!(no_wait.status.code(), Some(2));
    cli(pipe, &["kill", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_option_after_the_text_is_refused_rather_than_typed() {
    let engine = start("cli-send-options");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;
    cli(pipe, &["wait", &id, "--timeout", "20"]).await;

    for misplaced in [
        &["echo", "typed-by-mistake", "--wait"][..],
        &["echo typed-by-mistake", "--timeout=5"],
        // One of the options every command has.
        &["echo", "typed-by-mistake", "--json"],
    ] {
        let refused = cli(pipe, &[&["send", &id][..], misplaced].concat()).await;
        assert_eq!(refused.status.code(), Some(2), "{misplaced:?}");
        let option = misplaced.last().unwrap();
        assert!(stderr(&refused).contains(option), "{}", stderr(&refused));
    }

    // All of these say plainly that the words are to be typed.
    for (typed, expected) in [
        (&["echo", "a", "--release"][..], "a --release"),
        (&["echo b --wait"], "b --wait"),
        (&["--", "echo", "c", "--wait"], "c --wait"),
    ] {
        let sent = cli(pipe, &[&["send", &id][..], typed].concat()).await;
        assert!(sent.status.success(), "{}", stderr(&sent));
        poll(pipe, &["screen", &id], expected, |text| {
            text.lines().any(|line| line.trim() == expected)
        })
        .await;
    }
    let screen = stdout(&cli(pipe, &["screen", &id]).await);
    assert!(!screen.contains("typed-by-mistake"), "{screen}");
    cli(pipe, &["kill", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn approve_and_wait_does_not_take_the_old_question_for_a_new_one() {
    let engine = start("cli-approve-wait");
    let pipe = &engine.pipe;
    let id = spawn(pipe).await;
    cli(pipe, &["wait", &id, "--timeout", "20"]).await;

    let asked = cli(pipe, &["send", &id, "--wait", "--timeout", "20", ASKS]).await;
    assert!(stdout(&asked).contains("NEEDS YOU"), "{}", stdout(&asked));

    // The question is still on the screen in the instant after it is answered.
    // Taken at face value, that reads as the agent needing somebody again.
    let approved = cli(pipe, &["approve", &id, "--wait", "--timeout", "20"]).await;
    assert!(approved.status.success(), "{}", stderr(&approved));
    assert!(stdout(&approved).contains("idle"), "{}", stdout(&approved));
    let screen = stdout(&cli(pipe, &["screen", &id]).await);
    assert!(
        screen.lines().any(|line| line.trim() == "all-finished"),
        "came back too early:\n{screen}"
    );
    cli(pipe, &["kill", &id]).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn start_leaves_a_running_engine_alone() {
    let engine = start("cli-start");
    let pipe = &engine.pipe;

    // Not an error: whoever ran it wanted an engine, and there is one.
    let again = cli(pipe, &["start"]).await;
    assert!(again.status.success(), "{}", stderr(&again));
    assert_eq!(stdout(&again).trim(), "the engine is already running");

    // Unless they wanted a port, which this one is not going to open.
    let with_port = cli(pipe, &["start", "--quic", "127.0.0.1:4433"]).await;
    assert_eq!(with_port.status.code(), Some(1));
    assert!(
        stderr(&with_port).contains("argus-cli shutdown"),
        "{}",
        stderr(&with_port)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn no_engine_exits_3_with_a_hint() {
    // Distinct from exit 1, so a script can tell "the engine said no" from
    // "there is no engine to ask".
    let output = cli(&unique_pipe_name("cli-nobody"), &["list"]).await;

    assert_eq!(output.status.code(), Some(3));
    let message = stderr(&output);
    assert!(
        message.contains("not running") && message.contains("argus-cli start"),
        "{message}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bare_pipe_name_is_accepted() {
    // The endpoint name without the part a person would not type: the
    // `\\.\pipe\` prefix on Windows, the directory and `.sock` suffix on Unix.
    // Both exist because what survives being typed into a shell differs, and
    // both have to resolve back to the same endpoint.
    let engine = start("cli-bare");
    #[cfg(windows)]
    let bare = engine.pipe.trim_start_matches(r"\\.\pipe\");
    #[cfg(unix)]
    let bare = std::path::Path::new(&engine.pipe)
        .file_stem()
        .expect("the helper names a file")
        .to_str()
        .expect("ASCII");
    assert_ne!(bare, engine.pipe, "the helper should produce a full path");

    let output = cli(bare, &["list"]).await;
    assert!(
        output.status.success(),
        "bare name failed: {}",
        stderr(&output)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_bad_size_is_a_usage_error() {
    // Rejected by argument parsing before any pipe is opened, with clap's
    // usage exit code.
    let output = cli(
        &unique_pipe_name("cli-usage"),
        &["spawn", "x", "--size", "0x5"],
    )
    .await;
    assert_eq!(output.status.code(), Some(2));
}

#[tokio::test(flavor = "multi_thread")]
async fn agents_approve_and_deny() {
    // The test manifest declares no keys, so the defaults apply: approve is
    // Enter, deny is Escape. The CLI names neither -- the engine looks them up.
    let engine = start("cli-respond");
    let pipe = &engine.pipe;

    let agents = cli(pipe, &["agents"]).await;
    assert!(agents.status.success());
    assert!(
        stdout(&agents).contains("test-shell"),
        "{}",
        stdout(&agents)
    );

    let id = spawn(pipe).await;
    poll(pipe, &["screen", &id], "the prompt", |text| {
        shows_a_prompt(text)
    })
    .await;

    cli(
        pipe,
        &["send", &id, "--no-enter", "echo", "approved-from-cli"],
    )
    .await;
    let approved = cli(pipe, &["approve", &id]).await;
    assert!(approved.status.success(), "{}", stderr(&approved));
    poll(pipe, &["screen", &id], "the approved command", |text| {
        text.lines().any(|line| line == "approved-from-cli")
    })
    .await;

    let missing = cli(pipe, &["deny", "deadbeef"]).await;
    assert_eq!(missing.status.code(), Some(1));

    cli(pipe, &["kill", &id]).await;
}
