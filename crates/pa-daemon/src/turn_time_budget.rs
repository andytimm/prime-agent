//! A user-authorized time ceiling for one native run. The monotonic clock
//! enforces it; UTC is the corresponding display and model-facing deadline.

use std::fmt::Write as _;
use std::time::Duration;
use tokio::time::Instant;

const COMMAND: &str = "/persist";
pub(crate) const USAGE: &str = "Usage: /persist <duration> <task> (for example, /persist 30m review the migration). Use 1s to 2h.";
pub(crate) const EXPIRED: &str =
    "Time budget expired. Work and messages so far are still in this session.";

pub(crate) fn is_command(text: &str) -> bool {
    text.split_whitespace().next() == Some(COMMAND)
}

pub(crate) fn parse(text: &str) -> Result<(Duration, &str), &'static str> {
    let args = text
        .trim_start()
        .strip_prefix(COMMAND)
        .ok_or(USAGE)?
        .trim_start();
    let (raw, task) = args.split_once(char::is_whitespace).ok_or(USAGE)?;
    let (count, unit) = raw
        .split_at_checked(raw.len().checked_sub(1).ok_or(USAGE)?)
        .ok_or(USAGE)?;
    let scale = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err(USAGE),
    };
    let seconds = count
        .parse::<u64>()
        .ok()
        .and_then(|n| n.checked_mul(scale))
        .ok_or(USAGE)?;
    let task = task.trim_start();
    if !(1..=7200).contains(&seconds) || task.is_empty() || task.starts_with('/') {
        return Err(USAGE);
    }
    Ok((Duration::from_secs(seconds), task))
}

/// The cutoff carried by the native session engine for an admitted task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TurnTimeBudget {
    pub(crate) deadline: Instant,
    pub(crate) deadline_ms: u64,
}

impl TurnTimeBudget {
    pub(crate) fn start(duration: Duration) -> Self {
        Self {
            deadline: Instant::now() + duration,
            deadline_ms: crate::util::now_ms().saturating_add(duration.as_millis() as u64),
        }
    }

    pub(crate) fn expired(self) -> bool {
        Instant::now() >= self.deadline
    }

    pub(crate) fn add_context(self, prompt: &mut String) {
        let deadline = crate::util::iso_from_unix_ms(self.deadline_ms);
        let _ = write!(prompt, "\n\n[prime-time-budget]\nThis task has a hard stop at {deadline} (UTC). Treat it as a ceiling, not a quota. Identify and check the highest-value uncertainties, revise if the evidence changes your mind, and leave time to report what you verified and what remains. Finish early if more work is unlikely to help. Use the existing Python clock (datetime.now(timezone.utc)) if you need the current time; do not spin or poll unnecessarily. This budget does not expand your permissions.\n[/prime-time-budget]");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_requires_a_real_task_and_a_bounded_duration() {
        assert_eq!(
            parse("/persist 30m inspect\nthe result"),
            Ok((Duration::from_mins(30), "inspect\nthe result"))
        );
        for bad in [
            "/persist",
            "/persist 30m",
            "/persist 0s task",
            "/persist 3h task",
            "/persist 1m /goal test",
            "/persist 1é task",
            "/persist 18446744073709551615h task",
        ] {
            assert_eq!(parse(bad), Err(USAGE));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn tool_boundaries_have_one_absolute_cutoff() {
        let budget = TurnTimeBudget::start(Duration::from_secs(10));
        let mut prompt = String::new();
        budget.add_context(&mut prompt);
        tokio::time::advance(Duration::from_secs(9)).await;
        assert!(!budget.expired());
        let mut next = String::new();
        budget.add_context(&mut next);
        assert_eq!(prompt, next);
        tokio::time::advance(Duration::from_secs(1)).await;
        assert!(budget.expired());
    }
}
