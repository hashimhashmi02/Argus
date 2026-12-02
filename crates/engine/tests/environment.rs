//! What an agent inherits from the engine's environment, end to end.
//!
//! The real `argus-engine` binary, started the way a developer would start it
//! from a Claude Code terminal: with that session's variables in its
//! environment. A spawned shell prints what it received. Only a separate
//! process can show this -- the scrub reads the engine's own environment, and a
//! test cannot change its own without every other test seeing it.

use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

use argus_control_server::{Client, ClientError, unique_pipe_name};
use argus_protocol::{Reply, Request};

const LIMIT: Duration = Duration::from_secs(20);

/// Variables the engine is started with, and whether an agent may see each.
const PROBES: &[(&str, &str, bool)] = &[
    // A Claude Code session's marker and its connection to the host app.
    ("CLAUDECODE", "1", false),
    ("CLAUDE_CODE_MESSAGING_TOKEN", "host-secret", false),
    // Argus's own identity.
    ("ARGUS_PROBE", "orchestrator", false),
    // A setting meant for the agents, which must survive.
    ("CLAUDE_CODE_USE_BEDROCK", "kept-setting", true),
];

/// A shell that prints each probe as `[value]`, then stays open.
///
/// `cmd.exe` leaves an undefined `%NAME%` as it is, so a scrubbed variable
/// prints as its own name. `sh` is told to print `unset` instead.
#[cfg(windows)]
fn probe_shell() -> (PathBuf, Vec<String>) {
    let root = std::env::var_os("SystemRoot").expect("SystemRoot should be set on Windows");
    let echo: String = PROBES
        .iter()
        .map(|(name, ..)| format!("[%{name}%]"))
        .collect();
    (
        PathBuf::from(root).join("System32").join("cmd.exe"),
        vec!["/k".into(), "echo".into(), echo],
    )
}

#[cfg(unix)]
fn probe_shell() -> (PathBuf, Vec<String>) {
    let echo: String = PROBES
        .iter()
        .map(|(name, ..)| format!("[${{{name}-unset}}]"))
        .collect();
    (
        PathBuf::from("/bin/sh"),
        vec!["-c".into(), format!("echo \"{echo}\"; exec /bin/sh -i")],
    )
}

/// How the probe shell prints a variable it did not receive.
fn absent(name: &str) -> String {
    if cfg!(windows) {
        format!("[%{name}%]")
    } else {
        "[unset]".to_string()
    }
}

/// The line the shell should print if the engine scrubs exactly right.
fn expected_line() -> String {
    PROBES
        .iter()
        .map(|(name, value, kept)| {
            if *kept {
                format!("[{value}]")
            } else {
                absent(name)
            }
        })
        .collect()
}

struct EngineProcess {
    child: Child,
    dir: PathBuf,
}

impl EngineProcess {
    fn start(pipe: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("argus-env-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("manifests")).unwrap();
        let (program, args) = probe_shell();
        let manifest = format!(
            r#"{{
              "id": "probe",
              "display_name": "Probe",
              "launch": {{ "program": {program}, "args": {args} }},
              "rules": [
                {{ "name": "anything", "status": "idle", "pattern": "\\]", "region": {{ "last_lines": 30 }} }}
              ]
            }}"#,
            program = serde_json::to_string(&program).unwrap(),
            args = serde_json::to_string(&args).unwrap(),
        );
        fs::write(dir.join("manifests").join("probe.json"), manifest).unwrap();

        let mut command = Command::new(env!("CARGO_BIN_EXE_argus-engine"));
        command
            .arg("--manifests")
            .arg(dir.join("manifests"))
            .arg("--pipe")
            .arg(pipe)
            .arg("--state")
            .arg(dir.join("state.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        for (name, value, _) in PROBES {
            command.env(name, value);
        }
        Self {
            child: command.spawn().expect("argus-engine should start"),
            dir,
        }
    }
}

impl Drop for EngineProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_dir_all(&self.dir);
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

#[tokio::test(flavor = "multi_thread")]
async fn an_agent_gets_the_settings_but_not_the_identity_of_the_session_that_launched_argus() {
    let pipe = unique_pipe_name("environment");
    let _engine = EngineProcess::start(&pipe);
    let mut client = connect(&pipe).await;

    let id = match client
        .call(Request::Spawn {
            agent: "probe".into(),
            cwd: None,
            cols: None,
            rows: None,
            worktree: None,
        })
        .await
        .unwrap()
    {
        Reply::Session { session } => session.id,
        other => panic!("unexpected reply {other:?}"),
    };

    let expected = expected_line();
    let deadline = tokio::time::Instant::now() + LIMIT;
    loop {
        let lines = match client
            .call(Request::ReadScreen { id: id.clone() })
            .await
            .unwrap()
        {
            Reply::Screen { screen } => screen.lines,
            other => panic!("unexpected reply {other:?}"),
        };
        // The echoed command line also contains the `%NAME%` text on Windows,
        // so only a line that starts with the output counts.
        if let Some(line) = lines.iter().find(|line| line.starts_with('[')) {
            assert_eq!(line.trim_end(), expected, "what the agent received");
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "the probe never printed\n{}",
            lines.join("\n")
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let _ = client.call(Request::Kill { id }).await;
}
