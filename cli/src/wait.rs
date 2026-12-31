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

/// How long an answer or a line of text gets to have an effect.
///
/// The moment after Enter is pressed, a session looks exactly as it did before:
/// still idle, or still asking. An agent takes a few hundred milliseconds to
/// draw its first sign of work, and a quiet command can leave the question on
/// screen for longer. Past this, waiting on is a guess, and saying that nothing
/// changed is more use. The window holds "answer sent" for the same four seconds.
pub const GRACE: Duration = Duration::from_secs(4);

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
    /// What the session was doing before it was typed at, if it was.
    before: Option<Spell>,
}

/// One unbroken stretch of one status.
///
/// The start time is what makes it more than a status. `idle`, a burst of work,
/// then `idle` again is two spells, and a wait that only looked at the status
/// would take the second for the first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Spell {
    status: Status,
    since_ms: u64,
}

impl Spell {
    fn of(session: &SessionInfo) -> Self {
        Self {
            status: session.status,
            since_ms: session.since_ms,
        }
    }
}

/// What to do after looking at the session once.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// It is there.
    Reached,
    /// It is there, but it was there before anything was typed and has not left
    /// since. The work may have been too quick to see, or never have started.
    Unmoved,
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
        Self {
            until,
            timeout,
            before: None,
        }
    }

    /// The same wait, for something done to a session that looked like `before`.
    ///
    /// The status it already had does not count until [`GRACE`] has gone by.
    pub fn after(mut self, before: &SessionInfo) -> Self {
        self.before = Some(Spell::of(before));
        self
    }

    /// Judge the session as it is `now`, after waiting for `waited`.
    pub fn judge(&self, now: &SessionInfo, waited: Duration) -> Verdict {
        let unmoved = self.before == Some(Spell::of(now));
        // Before the clock, so a session that arrives on the last look counts,
        // and a timeout of zero is a way to ask "is it there yet?".
        if self.until.contains(&now.status) {
            if !unmoved {
                return Verdict::Reached;
            }
            if waited >= GRACE {
                return Verdict::Unmoved;
            }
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
            instead: None,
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
    fn the_status_from_before_does_not_count_at_first() {
        let before = session(Status::Idle);
        let wait = Wait::new(vec![], None).after(&before);
        assert_eq!(wait.judge(&before, SOON), Verdict::NotYet);
        assert_eq!(wait.judge(&session(Status::Working), SOON), Verdict::NotYet);

        // Idle again, and since later: it worked and came back.
        let again = SessionInfo {
            since_ms: before.since_ms + 900,
            ..before.clone()
        };
        assert_eq!(wait.judge(&again, SOON), Verdict::Reached);
    }

    #[test]
    fn a_session_nothing_happened_to_is_reported_after_a_moment() {
        // A blank line at a prompt, or an approval that did not take.
        let before = session(Status::NeedsYou);
        let wait = Wait::new(vec![], None).after(&before);
        assert_eq!(wait.judge(&before, GRACE - SOON), Verdict::NotYet);
        assert_eq!(wait.judge(&before, GRACE), Verdict::Unmoved);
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
