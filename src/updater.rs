//! Background update checker: decides when to look for a new release and keeps the result.
//!
//! The scheduling decision is a pure function ([`next_delay`]); the thread (added on top)
//! only executes it. The actual fetch lives in `update.rs`.

// Wired up in the same series; removed again once `tray_app.rs` uses the module.
#![allow(dead_code)]

use std::time::Duration;

/// Waiting times of the checker. Tests shrink them to milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// Minimum wait before the first automatic check after the start.
    pub first_delay: Duration,
    /// Time between two successful automatic checks.
    pub interval: Duration,
    /// Wait before trying again after a failed automatic check (offline, curl missing).
    pub retry: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Timing {
            first_delay: Duration::from_secs(60),
            interval: Duration::from_secs(24 * 60 * 60),
            retry: Duration::from_secs(60 * 60),
        }
    }
}

/// Why the next automatic check is being scheduled.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum After {
    /// The app just started (or the check was just switched on): no check ran in this run yet.
    Start,
    /// An automatic or manual check succeeded and `last_check` is now fresh.
    Success,
    /// An automatic check failed.
    Failure,
}

/// How long to wait before the next automatic check, or `None` when checks are switched off
/// (then there must be no network access at all).
///
/// `now` and `last_check` are Unix seconds, `last_check == 0` meaning never. At the start the
/// wait is the longer of `first_delay` and the rest of the interval since `last_check`, so a
/// restart does not ask GitHub again within a day. A `last_check` in the future (clock jump)
/// never delays by more than one interval.
pub fn next_delay(
    timing: &Timing,
    enabled: bool,
    now: u64,
    last_check: u64,
    after: After,
) -> Option<Duration> {
    if !enabled {
        return None;
    }
    let remaining = || {
        let due = last_check.saturating_add(timing.interval.as_secs());
        Duration::from_secs(due.saturating_sub(now)).min(timing.interval)
    };
    Some(match after {
        After::Failure => timing.retry,
        After::Success => remaining(),
        After::Start => remaining().max(timing.first_delay),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * 60 * 60;

    fn delay(enabled: bool, now: u64, last: u64, after: After) -> Option<Duration> {
        next_delay(&Timing::default(), enabled, now, last, after)
    }

    #[test]
    fn disabled_never_schedules() {
        for after in [After::Start, After::Success, After::Failure] {
            assert_eq!(delay(false, 1_000_000, 0, after), None);
        }
    }

    #[test]
    fn first_check_after_start_waits_60_seconds_if_never_checked() {
        assert_eq!(
            delay(true, 1_000_000, 0, After::Start),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn recent_check_waits_for_the_rest_of_the_day() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now - 3_600, After::Start),
            Some(Duration::from_secs(DAY - 3_600))
        );
    }

    #[test]
    fn old_check_is_due_after_the_start_delay() {
        let now = 10 * DAY;
        assert_eq!(
            delay(true, now, now - 2 * DAY, After::Start),
            Some(Duration::from_secs(60))
        );
        // Almost due: the 60 s floor still applies.
        assert_eq!(
            delay(true, now, now - DAY + 5, After::Start),
            Some(Duration::from_secs(60))
        );
    }

    #[test]
    fn success_waits_one_interval() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now, After::Success),
            Some(Duration::from_secs(DAY))
        );
    }

    #[test]
    fn failure_retries_sooner() {
        assert_eq!(
            delay(true, 1_000_000, 0, After::Failure),
            Some(Duration::from_secs(3_600))
        );
    }

    #[test]
    fn last_check_in_the_future_is_capped() {
        let now = 1_000_000;
        assert_eq!(
            delay(true, now, now + 50 * DAY, After::Start),
            Some(Duration::from_secs(DAY))
        );
    }
}
