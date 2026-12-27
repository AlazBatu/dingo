//! When a subscription that is used up works again, in the words of Claude Code and Codex.
use super::AdapterError;
use crate::clock::{local_time_ms, now_ms};
use serde_json::Value;

/// The error of a turn that the limit ended. `None` without a time that lies ahead: then the turn
/// fails like any other.
pub(super) fn used_up(resets_at_ms: Option<i64>, message: &str) -> Option<AdapterError> {
    let resets_at_ms = resets_at_ms.filter(|at| *at > now_ms())?;
    Some(AdapterError::UsageLimit {
        resets_at_ms,
        message: message.trim().to_owned(),
    })
}

fn seconds(value: &Value) -> Option<i64> {
    value.as_i64()?.checked_mul(1000)
}

/// Reads the `rate_limit_info` of a `rate_limit_event`. Claude Code sends one when something
/// changes, and only a refused request ends the turn.
pub(super) fn of_claude(info: &Value) -> Option<i64> {
    seconds(&info["resetsAt"]).filter(|_| info["status"] == "rejected")
}

/// Whether a failed turn of Claude Code failed because of a limit.
pub(super) fn is_about_a_limit(message: &str) -> bool {
    message.to_ascii_lowercase().contains("limit")
}

/// Reads the `rateLimits` that the app-server of Codex sends. Work goes on when the last of the
/// windows that are full has started again.
pub(super) fn of_codex(limits: &Value) -> Option<i64> {
    ["primary", "secondary"]
        .iter()
        .map(|window| &limits[*window])
        .filter(|window| {
            window["usedPercent"]
                .as_f64()
                .is_some_and(|used| used >= 100.0)
        })
        .filter_map(|window| seconds(&window["resetsAt"]))
        .max()
}

/// Reads the time from the message of Codex, which is all that `codex exec` gives: "You've hit your
/// usage limit. Try again at 3:45 PM.", or "at Dec 29th, 2026 3:45 PM" for another day.
pub(super) fn in_the_words_of_codex(message: &str) -> Option<i64> {
    let lower = message.to_ascii_lowercase();
    let (_, said) = lower.split_once("hit your usage limit")?;
    let (_, time) = said.split_once("try again at ")?;
    let words: Vec<&str> = time
        .split(|c: char| c.is_whitespace() || c == ',')
        .map(|word| word.trim_end_matches('.'))
        .filter(|word| !word.is_empty())
        .collect();
    let clock = |time: &str, half: &str| {
        let (hour, minute) = time.split_once(':')?;
        let (hour, minute) = (hour.parse::<u32>().ok()?, minute.parse::<u32>().ok()?);
        let later = match half {
            "am" => 0,
            "pm" => 12,
            _ => return None,
        };
        ((1..=12).contains(&hour) && minute < 60).then_some((hour % 12 + later, minute))
    };
    match words.as_slice() {
        [month, day, year, time, half, ..] if month.chars().all(char::is_alphabetic) => {
            const MONTHS: [&str; 12] = [
                "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
            ];
            let month = MONTHS.iter().position(|name| month.starts_with(name))? as u32 + 1;
            let day = day.trim_end_matches(char::is_alphabetic).parse().ok()?;
            if !(1..=31).contains(&day) {
                return None;
            }
            local_time_ms(Some((year.parse().ok()?, month, day)), clock(time, half)?)
        }
        [time, half, ..] => local_time_ms(None, clock(time, half)?),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::{with_time_source, FixedClock};
    use serde_json::json;
    use std::sync::Arc;

    /// 2026-12-07T10:12:33+03:00
    const NOW: i64 = 1_796_627_553_000;
    const MINUTE: i64 = 60_000;

    fn at_now<T>(read: impl FnOnce() -> T) -> T {
        with_time_source(Arc::new(FixedClock::new(NOW, 3 * 3_600)), read)
    }

    #[test]
    fn only_a_refusal_of_claude_counts() {
        let info = |status: &str| json!({"status":status,"resetsAt":1_796_630_400,"rateLimitType":"five_hour"});
        assert_eq!(of_claude(&info("rejected")), Some(1_796_630_400_000));
        assert_eq!(of_claude(&info("allowed_warning")), None);
        assert_eq!(of_claude(&json!({"status":"rejected"})), None);
    }

    #[test]
    fn codex_waits_for_the_last_full_window() {
        let limits = |first: f64, second: f64| {
            json!({"primary":{"usedPercent":first,"windowDurationMins":300,"resetsAt":100},
                   "secondary":{"usedPercent":second,"windowDurationMins":10080,"resetsAt":900}})
        };
        assert_eq!(of_codex(&limits(100.0, 40.0)), Some(100_000));
        assert_eq!(of_codex(&limits(100.0, 100.0)), Some(900_000));
        assert_eq!(of_codex(&limits(99.0, 40.0)), None);
        assert_eq!(of_codex(&json!({"primary":null})), None);
    }

    #[test]
    fn the_message_of_codex_names_a_local_time() {
        at_now(|| {
            // 10:12:33 now, so 3:45 PM is 5 hours, 32 minutes and 27 seconds away.
            let today = "You've hit your usage limit. Try again at 3:45 PM.";
            let afternoon = NOW + 332 * MINUTE + 27_000;
            assert_eq!(in_the_words_of_codex(today), Some(afternoon));
            let plus = "You've hit your usage limit. Visit https://chatgpt.com/settings/usage to purchase more credits or try again at Dec 9th, 2026 3:45 PM.";
            assert_eq!(
                in_the_words_of_codex(plus),
                Some(afternoon + 2 * 1440 * MINUTE)
            );
            let midnight = "You've hit your usage limit. Try again at Dec 8th, 2026 12:00 AM.";
            assert_eq!(
                in_the_words_of_codex(midnight),
                Some(NOW + 827 * MINUTE + 27_000)
            );
            for other in [
                "You've hit your usage limit. Try again later.",
                "You've hit your usage limit.",
                "You've hit your usage limit. Try again at 25:99 PM.",
                "The server is busy. Try again at 3:45 PM.",
            ] {
                assert_eq!(in_the_words_of_codex(other), None, "{other}");
            }
        });
    }

    #[test]
    fn a_time_that_has_passed_is_no_reason_to_wait() {
        at_now(|| {
            assert!(used_up(Some(NOW - 1), "limit").is_none());
            assert!(used_up(None, "limit").is_none());
            assert!(matches!(
                used_up(Some(NOW + 1), " limit "),
                Some(AdapterError::UsageLimit { message, .. }) if message == "limit"
            ));
        });
    }
}
