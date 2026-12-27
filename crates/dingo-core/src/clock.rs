//! Injectable wall-clock source and timestamp formatting.
//!
//! Agents must not guess "now": every turn receives an absolute ISO 8601 timestamp with the
//! local UTC offset, and relative ages ("5m ago") are computed here instead of by the model.
//!
//! Production code reads the system clock through [`current_time_source`]. Tests replace it
//! with [`FixedClock`] via [`with_time_source`], which keeps runs deterministic (no `sleep`).
//! The override is thread-local, mirroring [`crate::sandbox`], because each run executes on
//! its own thread.

use std::cell::RefCell;
use std::sync::{Arc, OnceLock};
use std::time::Instant;

/// Milliseconds this process has been awake for. Unlike the wall clock it does not jump, and on
/// macOS and Linux it stands still while the computer sleeps, so sleep is not taken for silence.
pub(crate) fn awake_ms() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_millis() as u64
}

/// A source of wall-clock time plus the local timezone offset at that instant.
pub trait TimeSource: Send + Sync {
    /// Milliseconds since the Unix epoch (UTC).
    fn now_ms(&self) -> i64;

    /// Offset of the local timezone from UTC at `at_ms`, in seconds (e.g. `+03:00` → `10800`).
    fn utc_offset_seconds(&self, at_ms: i64) -> i32 {
        local_offset_seconds(at_ms)
    }
}

/// Production clock backed by the operating system.
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl TimeSource for SystemClock {
    fn now_ms(&self) -> i64 {
        crate::store::now_ms()
    }
}

/// Deterministic clock for tests: a fixed instant and a fixed UTC offset.
#[derive(Debug, Clone, Copy)]
pub struct FixedClock {
    pub now_ms: i64,
    pub offset_seconds: i32,
}

impl FixedClock {
    pub fn new(now_ms: i64, offset_seconds: i32) -> Self {
        Self {
            now_ms,
            offset_seconds,
        }
    }
}

impl TimeSource for FixedClock {
    fn now_ms(&self) -> i64 {
        self.now_ms
    }

    fn utc_offset_seconds(&self, _at_ms: i64) -> i32 {
        self.offset_seconds
    }
}

thread_local! {
    static THREAD_TIME_SOURCE: RefCell<Option<Arc<dyn TimeSource>>> = const { RefCell::new(None) };
}

struct TimeSourceGuard {
    previous: Option<Arc<dyn TimeSource>>,
}

impl Drop for TimeSourceGuard {
    fn drop(&mut self) {
        let previous = self.previous.take();
        THREAD_TIME_SOURCE.with(|cell| *cell.borrow_mut() = previous);
    }
}

/// Runs `f` with `source` as the thread's clock, restoring the previous source afterwards
/// (including on panic). Used by tests to pin time deterministically.
pub fn with_time_source<R>(source: Arc<dyn TimeSource>, f: impl FnOnce() -> R) -> R {
    let previous = THREAD_TIME_SOURCE.with(|cell| cell.borrow_mut().replace(source));
    let _guard = TimeSourceGuard { previous };
    f()
}

/// Returns the thread's injected clock, or the system clock when none is set.
pub fn current_time_source() -> Arc<dyn TimeSource> {
    THREAD_TIME_SOURCE.with(|cell| {
        cell.borrow()
            .clone()
            .unwrap_or_else(|| Arc::new(SystemClock))
    })
}

/// Current time in milliseconds since the Unix epoch from the active time source.
pub fn now_ms() -> i64 {
    current_time_source().now_ms()
}

/// Current local UTC offset, in seconds, from the active time source.
pub fn current_utc_offset_seconds() -> i32 {
    let source = current_time_source();
    let now = source.now_ms();
    source.utc_offset_seconds(now)
}

/// Formats `at_ms` as ISO 8601 with the active source's offset.
pub fn iso8601_at(at_ms: i64) -> String {
    format_iso8601(at_ms, current_utc_offset_seconds())
}

/// Formats `at_ms` as `2026-12-07T10:12:33+03:00` using an explicit offset in seconds.
pub fn format_iso8601(epoch_ms: i64, offset_seconds: i32) -> String {
    let shifted = epoch_ms.saturating_add(i64::from(offset_seconds) * 1000);
    let secs = shifted.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let day_secs = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = day_secs / 3_600;
    let minute = (day_secs % 3_600) / 60;
    let second = day_secs % 60;

    let sign = if offset_seconds < 0 { '-' } else { '+' };
    let abs = i64::from(offset_seconds).unsigned_abs();
    let off_hours = abs / 3_600;
    let off_minutes = (abs % 3_600) / 60;

    format!(
        "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{sign}{off_hours:02}:{off_minutes:02}"
    )
}

/// Compact human duration computed by Dingo: `0s`, `42s`, `5m 12s`, `2h 05m`, `3d 4h`.
pub fn format_duration(duration_ms: i64) -> String {
    let secs = duration_ms.max(0) / 1000;
    if secs < 60 {
        return format!("{secs}s");
    }
    let minutes = secs / 60;
    if minutes < 60 {
        return format!("{minutes}m {:02}s", secs % 60);
    }
    let hours = minutes / 60;
    if hours < 24 {
        return format!("{hours}h {:02}m", minutes % 60);
    }
    let days = hours / 24;
    format!("{days}d {:02}h", hours % 24)
}

/// Absolute timestamp plus a Dingo-computed relative age, e.g. `... (5m 12s ago)`.
///
/// The model sees both values; the relative part is never inferred by the model.
pub fn format_timestamp_with_relative(at_ms: i64) -> String {
    let now = now_ms();
    let stamp = iso8601_at(at_ms);
    let delta = now.saturating_sub(at_ms);
    if delta >= 0 {
        format!("{stamp} ({} ago)", format_duration(delta))
    } else {
        format!("{stamp} (in {})", format_duration(delta.saturating_neg()))
    }
}

/// Builds the per-turn time block that keeps the model aware of the current time.
///
/// It is attached to the user turn (dynamic context), never to the frozen system prompt: the
/// static prompt keeps its prompt-cache prefix while this block is refreshed every turn.
pub fn format_turn_time_context(now_ms: i64, run_started_ms: i64) -> String {
    let now = iso8601_at(now_ms);
    let started = iso8601_at(run_started_ms);
    let elapsed = format_duration(now_ms.saturating_sub(run_started_ms));
    format!(
        "Current time: {now}\nRun started at: {started} (elapsed {elapsed})\n\
         Treat these absolute timestamps as authoritative; do not guess dates or relative ages."
    )
}

/// The moment of a local wall-clock `(hour, minute)`, today or on `(year, month, day)`.
pub(crate) fn local_time_ms(
    day: Option<(i64, u32, u32)>,
    (hour, minute): (u32, u32),
) -> Option<i64> {
    let source = current_time_source();
    let now = source.now_ms();
    let offset = i64::from(source.utc_offset_seconds(now));
    let day = match day {
        Some(day) => days_from_civil(day),
        None => now.div_euclid(1000).checked_add(offset)?.div_euclid(86_400),
    };
    let local = day
        .checked_mul(86_400)?
        .checked_add(i64::from(hour * 3_600 + minute * 60))?;
    // Another offset can hold on that day.
    let guess = local.checked_sub(offset)?.checked_mul(1000)?;
    let offset = i64::from(source.utc_offset_seconds(guess));
    local.checked_sub(offset)?.checked_mul(1000)
}

/// The day count since the Unix epoch of a proleptic Gregorian `(year, month, day)`, the reverse
/// of [`civil_from_days`].
fn days_from_civil((year, month, day): (i64, u32, u32)) -> i64 {
    let year = year.clamp(-1_000_000, 1_000_000) - i64::from(month <= 2);
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let month_prime = i64::from((month + 9) % 12);
    let day_of_year = (153 * month_prime + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Converts a day count since the Unix epoch into a proleptic Gregorian `(year, month, day)`.
///
/// Howard Hinnant's `civil_from_days` algorithm; no external date dependency.
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097; // [0, 146096]
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_prime = (5 * day_of_year + 2) / 153;
    let day = (day_of_year - (153 * month_prime + 2) / 5 + 1) as u32;
    let month = if month_prime < 10 {
        month_prime + 3
    } else {
        month_prime - 9
    } as u32;
    (year + i64::from(month <= 2), month, day)
}

/// Local timezone offset in seconds at `at_ms`.
#[cfg(unix)]
fn local_offset_seconds(at_ms: i64) -> i32 {
    let secs = at_ms.div_euclid(1000) as libc::time_t;
    let mut tm = std::mem::MaybeUninit::<libc::tm>::uninit();
    // SAFETY: `localtime_r` writes a valid `tm` on success; on failure we keep the UTC fallback.
    let filled = unsafe { libc::localtime_r(&secs, tm.as_mut_ptr()) };
    if filled.is_null() {
        return 0;
    }
    let tm = unsafe { tm.assume_init() };
    i32::try_from(tm.tm_gmtoff).unwrap_or(0)
}

/// Asks Windows for the wall clock at `at_ms`, with the daylight saving rules of that year, and
/// takes the difference. Falls back to UTC when Windows cannot say.
#[cfg(windows)]
fn local_offset_seconds(at_ms: i64) -> i32 {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
    };
    let Some(ticks) = filetime_ticks(at_ms) else {
        return 0;
    };
    let utc = FILETIME {
        dwLowDateTime: ticks as u32,
        dwHighDateTime: (ticks >> 32) as u32,
    };
    let mut utc_parts = SYSTEMTIME::default();
    let mut local_parts = SYSTEMTIME::default();
    let mut local = FILETIME::default();
    // SAFETY: every pointer is to a live value of the documented type; a null time zone means
    // the one the user has set.
    let is_known = unsafe {
        FileTimeToSystemTime(&utc, &mut utc_parts) != 0
            && SystemTimeToTzSpecificLocalTimeEx(std::ptr::null(), &utc_parts, &mut local_parts)
                != 0
            && SystemTimeToFileTime(&local_parts, &mut local) != 0
    };
    if !is_known {
        return 0;
    }
    let local = u64::from(local.dwHighDateTime) << 32 | u64::from(local.dwLowDateTime);
    offset_between(ticks, local)
}

#[cfg(not(any(unix, windows)))]
fn local_offset_seconds(_at_ms: i64) -> i32 {
    0
}

/// A Windows file time: steps of 100 ns since 1601, here cut to whole milliseconds.
#[cfg(any(test, windows))]
fn filetime_ticks(at_ms: i64) -> Option<u64> {
    const UNIX_EPOCH_MS: i64 = 11_644_473_600_000;
    u64::try_from(at_ms.checked_add(UNIX_EPOCH_MS)?)
        .ok()?
        .checked_mul(10_000)
}

/// Seconds from one file time to the other.
#[cfg(any(test, windows))]
fn offset_between(utc: u64, local: u64) -> i32 {
    let ticks = i128::from(local) - i128::from(utc);
    i32::try_from(ticks / 10_000_000).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicI64, Ordering};

    struct AdvancingClock {
        now: AtomicI64,
        offset: i32,
    }

    impl TimeSource for AdvancingClock {
        fn now_ms(&self) -> i64 {
            self.now.load(Ordering::Relaxed)
        }

        fn utc_offset_seconds(&self, _at_ms: i64) -> i32 {
            self.offset
        }
    }

    #[test]
    fn fixed_epoch_formats_iso8601_with_offset() {
        assert_eq!(format_iso8601(0, 0), "1970-01-01T00:00:00+00:00");
        assert_eq!(format_iso8601(0, 3 * 3_600), "1970-01-01T03:00:00+03:00");
        assert_eq!(
            format_iso8601(0, -(5 * 3_600 + 30 * 60)),
            "1969-12-31T18:30:00-05:30"
        );
        // 2026-12-07T07:12:33Z with +03:00 local time.
        assert_eq!(
            format_iso8601(1_796_627_553_000, 3 * 3_600),
            "2026-12-07T10:12:33+03:00"
        );
    }

    #[test]
    fn a_date_and_its_day_count_belong_together() {
        for days in [-719_468, -1, 0, 58, 59, 60, 11_016, 20_795, 47_540] {
            assert_eq!(days_from_civil(civil_from_days(days)), days);
        }
    }

    #[test]
    fn windows_file_times_give_the_offset() {
        // 2026-12-07T07:12:33Z, as `w32tm /ntte` reads it.
        let utc = filetime_ticks(1_796_627_553_000).unwrap();
        assert_eq!(utc, 134_411_011_530_000_000);
        let hour = 36_000_000_000;
        assert_eq!(offset_between(utc, utc + 3 * hour), 3 * 3_600);
        assert_eq!(offset_between(utc, utc - 5 * hour - hour / 2), -19_800);
        assert_eq!(filetime_ticks(i64::MIN), None);
    }

    /// SQLite asks the operating system on its own, so both have to agree in every season.
    #[test]
    fn local_offset_is_the_one_of_the_operating_system() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        for at in [1_796_627_553_i64, 1_782_889_200] {
            let local: i64 = conn
                .query_row("SELECT unixepoch(?,'unixepoch','localtime')", [at], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(i64::from(local_offset_seconds(at * 1000)), local - at);
        }
    }

    #[test]
    fn duration_formatting_is_deterministic() {
        assert_eq!(format_duration(0), "0s");
        assert_eq!(format_duration(42_000), "42s");
        assert_eq!(format_duration(312_000), "5m 12s");
        assert_eq!(format_duration(7_500_000), "2h 05m");
        assert_eq!(format_duration(97_200_000), "1d 03h");
        assert_eq!(format_duration(-5_000), "0s");
    }

    #[test]
    fn turn_time_context_reports_start_and_elapsed() {
        let started = 1_796_627_553_000; // 2026-12-07T10:12:33+03:00
        let now = started + 312_000;
        let clock = Arc::new(FixedClock::new(now, 3 * 3_600));
        let block = with_time_source(clock, || format_turn_time_context(now, started));
        assert!(
            block.contains("Current time: 2026-12-07T10:17:45+03:00"),
            "{block}"
        );
        assert!(
            block.contains("Run started at: 2026-12-07T10:12:33+03:00 (elapsed 5m 12s)"),
            "{block}"
        );
    }

    #[test]
    fn injected_clock_drives_relative_age_and_refreshes_per_call() {
        let clock = Arc::new(AdvancingClock {
            now: AtomicI64::new(1_796_627_553_000),
            offset: 3 * 3_600,
        });
        with_time_source(clock.clone(), || {
            assert_eq!(iso8601_at(now_ms()), "2026-12-07T10:12:33+03:00");
            assert!(format_timestamp_with_relative(now_ms() - 60_000).ends_with("(1m 00s ago)"));

            clock.now.fetch_add(120_000, Ordering::Relaxed);
            assert_eq!(iso8601_at(now_ms()), "2026-12-07T10:14:33+03:00");
        });
        // The override is thread-local and restored after the closure.
        assert_ne!(iso8601_at(now_ms()), "2026-12-07T10:14:33+03:00");
    }
}
