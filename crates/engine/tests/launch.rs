//! The launcher against the real `argus-engine` binary.
//!
//! Here rather than beside the launcher because only this crate's tests are given
//! the engine's path, and because `argus-launcher` should not depend on what it
//! launches.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use argus_control_server::{Client, unique_pipe_name};
use argus_launcher::{EngineLauncher, answers, wait_until_gone};
use argus_protocol::Request;

/// A folder of its own for one engine: its state, its log and nothing else's.
struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        static N: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "argus-launch-{label}-{}-{}",
            std::process::id(),
            N.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn launcher(&self) -> EngineLauncher {
        launcher_in(&self.0)
    }
}

fn launcher_in(dir: &Path) -> EngineLauncher {
    let manifests = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../manifests");
    EngineLauncher::scratch(env!("CARGO_BIN_EXE_argus-engine"), manifests, dir)
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Ask the engine to stop, and wait until it no longer answers. A detached engine
/// is nobody's child, so a test that forgot this would leave one behind.
async fn stop(pipe: &str) {
    let mut client = Client::connect(pipe).await.unwrap();
    client.call(Request::Shutdown).await.unwrap();
    assert!(wait_until_gone(pipe).await);
}

#[tokio::test]
async fn a_launched_engine_answers_and_keeps_to_its_own_files() {
    let scratch = Scratch::new("starts");
    let pipe = unique_pipe_name("launch-starts");
    assert!(!answers(&pipe).await);

    let launcher = scratch.launcher();
    launcher.start_and_wait(&pipe, None).await.unwrap();
    assert!(answers(&pipe).await);

    let log = std::fs::read_to_string(launcher.log_path()).unwrap();
    assert!(log.contains("listening on"), "{log}");
    assert!(scratch.0.join("state.json").is_file());
    stop(&pipe).await;

    // Once it is gone, the next one has the pipe and the state file to itself.
    launcher.start_and_wait(&pipe, None).await.unwrap();
    stop(&pipe).await;
}

#[tokio::test]
async fn a_start_that_fails_says_why_and_blames_the_right_engine() {
    let scratch = Scratch::new("fails");
    let pipe = unique_pipe_name("launch-fails");
    let launcher = scratch.launcher();
    // What an engine from last week left in the same log.
    std::fs::write(launcher.log_path(), "Error: something from last week\n").unwrap();

    // Reserved for documentation, so no machine has it to listen on.
    let error = launcher
        .start_and_wait(&pipe, Some("192.0.2.1:4433"))
        .await
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("could not bind 192.0.2.1:4433"),
        "the reason should be in it: {error}"
    );
    assert!(!error.contains("last week"), "{error}");
}

/// `$x = argus-cli start` reads until the pipe closes, and an engine that inherited
/// the pipe holds it open for as long as it runs. Found by a script that waited 135
/// seconds, and would have waited for days.
#[tokio::test(flavor = "multi_thread")]
async fn a_caller_reading_the_output_is_not_left_waiting_for_the_engine() {
    let scratch = Scratch::new("inherit");
    let pipe = unique_pipe_name("launch-inherit");

    // The launch has to come from a process whose output is captured, so this test
    // runs its own executable again, asking for the helper below.
    let mut caller = std::process::Command::new(std::env::current_exe().unwrap());
    caller
        .args(["--ignored", "--exact", "helper_launch_an_engine_and_exit"])
        .env("LAUNCH_TEST_PIPE", &pipe)
        .env("LAUNCH_TEST_DIR", &scratch.0);
    let reading = tokio::task::spawn_blocking(move || caller.output());
    let read = tokio::time::timeout(std::time::Duration::from_secs(15), reading).await;

    // Before judging, or a failure would leave the engine and the reader behind.
    assert!(
        answers(&pipe).await,
        "the engine should have outlived its launcher"
    );
    stop(&pipe).await;
    let output = read
        .expect("still reading after the launcher exited")
        .unwrap()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
}

/// Not a test: the process [`a_caller_reading_the_output_is_not_left_waiting_for_the_engine`]
/// captures the output of.
#[tokio::test]
#[ignore = "run by another test, as a process of its own"]
async fn helper_launch_an_engine_and_exit() {
    let (Ok(pipe), Some(dir)) = (
        std::env::var("LAUNCH_TEST_PIPE"),
        std::env::var_os("LAUNCH_TEST_DIR"),
    ) else {
        return;
    };
    launcher_in(Path::new(&dir))
        .start_and_wait(&pipe, None)
        .await
        .unwrap();
}

/// Without a session of its own the engine would get a SIGHUP when the terminal
/// that started it closed, and take every agent with it.
#[cfg(unix)]
#[tokio::test]
async fn a_launched_engine_belongs_to_no_terminal() {
    let scratch = Scratch::new("session");
    let pipe = unique_pipe_name("launch-session");
    let pid = scratch
        .launcher()
        .start_and_wait(&pipe, None)
        .await
        .unwrap();

    // SAFETY: a plain query about a process id, with no memory involved.
    let session = unsafe { libc::getsid(pid as libc::pid_t) };
    assert_eq!(session, pid as libc::pid_t, "should lead its own session");
    stop(&pipe).await;
}
