//! Deciding when a wait is over.
//!
//! The decision is a pure function of what the session looks like now and how
//! long has gone by, so every case can be tested without a session, an engine
//! or a clock. `main.rs` does the asking.

use std::time::Duration;

use argus_protocol::{SessionInfo, Status};
use clap::ValueEnum;

/// How often the session is looked at while waiting.
///
/// Short enough that a script does not feel it, and cheap: one request on a
/// connection that is already open.
pub const POLL: Duration = Duration::from_millis(200);

/// A status, as the command line spells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum Until {
    NeedsYou,
    Working,
    Idle,
    Done,
}

impl From<Until> for Status {
    fn from(until: Until) -> Self {
        match until {
            Until::NeedsYou => Status::NeedsYou,
            Until::Working => Status::Working,
            Until::Idle => Status::Idle,
            Until::Done => Status::Done,
        }
    }
}

/// What a wait is for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Wait {
    /// Any one of these ends it.
    until: Vec<Status>,
    /// How long to go on for. `None` means as long as it takes, which for an
    /// agent can honestly be hours.
    timeout: Option<Duration>,
}

/// What to do after looking at the session once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It is there.
    Reached,
    /// It has finished, and finishing was not what was asked for. No amount of
    /// waiting brings a finished session to `idle`.
    Never,
    /// Out of time.
    TimedOut,
    /// Look again.
    NotYet,
}

impl Wait {
    /// With no statuses named, waits for any but `working`: the session has
    /// stopped, and the reason is in the line that gets printed.
    pub fn new(until: Vec<Until>, timeout: Option<Duration>) -> Self {
        let until = if until.is_empty() {
            vec![Status::NeedsYou, Status::Idle, Status::Done]
        } else {
            until.into_iter().map(Status::from).collect()
        };
        Self { until, timeout }
    }

    /// Judge the session as it is `now`, after waiting for `waited`.
    pub fn judge(&self, now: &SessionInfo, waited: Duration) -> Verdict {
        // Before the clock, so a session that arrives on the last look counts,
        // and a timeout of zero is a way to ask "is it there yet?".
        if self.until.contains(&now.status) {
            return Verdict::Reached;
        }
        if now.status == Status::Done {
            return Verdict::Never;
        }
        if self.timeout.is_some_and(|timeout| waited >= timeout) {
            return Verdict::TimedOut;
        }
        Verdict::NotYet
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(status: Status) -> SessionInfo {
        SessionInfo {
            id: "3fa1c2d4".into(),
            agent: "test".into(),
            status,
            since_ms: 1_000,
            status_for_ms: 0,
            rule: None,
            pid: None,
            exit_code: None,
            lost: false,
            resumable: false,
            cwd: None,
            branch: None,
            remote_watchers: 0,
        }
    }

    const SOON: Duration = Duration::from_millis(1);

    #[test]
    fn by_default_anything_but_working_ends_it() {
        let wait = Wait::new(vec![], None);
        for status in [Status::NeedsYou, Status::Idle, Status::Done] {
            assert_eq!(wait.judge(&session(status), SOON), Verdict::Reached);
        }
        assert_eq!(wait.judge(&session(Status::Working), SOON), Verdict::NotYet);
    }

    #[test]
    fn a_named_status_is_the_only_one_that_counts() {
        let wait = Wait::new(vec![Until::NeedsYou], None);
        assert_eq!(wait.judge(&session(Status::Idle), SOON), Verdict::NotYet);
        assert_eq!(
            wait.judge(&session(Status::NeedsYou), SOON),
            Verdict::Reached
        );
    }

    #[test]
    fn a_finished_session_will_never_go_idle() {
        // Without this, `wait --for idle` on an agent that crashed would sit
        // there until somebody noticed.
        let wait = Wait::new(vec![Until::Idle], None);
        assert_eq!(wait.judge(&session(Status::Done), SOON), Verdict::Never);
    }

    #[test]
    fn time_runs_out_only_if_the_session_is_not_there() {
        let limit = Duration::from_secs(5);
        let wait = Wait::new(vec![], Some(limit));
        let working = session(Status::Working);
        assert_eq!(wait.judge(&working, limit - SOON), Verdict::NotYet);
        assert_eq!(wait.judge(&working, limit), Verdict::TimedOut);
        assert_eq!(wait.judge(&session(Status::Idle), limit), Verdict::Reached);
    }
}
