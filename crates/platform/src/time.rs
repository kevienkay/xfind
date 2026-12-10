//! Wall-clock time for display.
//!
//! Everything stored in this project is a Unix timestamp, which has no time
//! zone and needs none. Everything *printed* is a calendar date, and that does
//! need one: the CLI used to derive it arithmetically from the epoch, so on a
//! machine at GMT+8 every file appeared to have been modified eight hours
//! earlier and `stats` said an index built at 22:46 had been built at 14:46.
//! Nothing in the logic depended on it, which is exactly why it survived —
//! until it made a freshly rebuilt index look eight hours old.
//!
//! So the conversion is asked of the OS, which knows about daylight saving and
//! historical offsets, and the arithmetic version is kept only as a fallback
//! for when the OS declines.

/// A calendar date and time in some time zone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LocalTime {
    pub year: i64,
    pub month: u32,
    pub day: u32,
    pub hour: u32,
    pub minute: u32,
    pub second: u32,
}

/// `unix_secs` in this machine's time zone, or `None` if the OS cannot say.
pub fn local_time(unix_secs: i64) -> Option<LocalTime> {
    imp::local_time(unix_secs)
}

/// `unix_secs` in UTC, by civil arithmetic.
///
/// Not a time-zone conversion: this is the fallback when the OS refuses, and
/// the intermediate step Windows needs before it can be asked for local time.
pub fn utc_time(unix_secs: i64) -> LocalTime {
    let days = unix_secs.div_euclid(86_400);
    let secs = unix_secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    LocalTime {
        year,
        month: month as u32,
        day: day as u32,
        hour: (secs / 3600) as u32,
        minute: ((secs % 3600) / 60) as u32,
        second: (secs % 60) as u32,
    }
}

/// Days since the epoch to a proleptic Gregorian date (Howard Hinnant's
/// `civil_from_days`).
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(unix)]
mod imp {
    use super::LocalTime;

    pub fn local_time(unix_secs: i64) -> Option<LocalTime> {
        let t = unix_secs as libc::time_t;
        let mut tm: libc::tm = unsafe { std::mem::zeroed() };
        // SAFETY: `localtime_r` writes the broken-down time into `tm` and
        // returns either that pointer or null. It touches no other state of
        // ours, and it is the reentrant variant, so no lock is needed.
        let ok = unsafe { libc::localtime_r(&t, &mut tm) };
        if ok.is_null() {
            return None;
        }
        // A year outside the range a `tm_year` can carry is not worth
        // pretending about.
        let year = tm.tm_year as i64 + 1900;
        if !(1..=9999).contains(&year) {
            return None;
        }
        Some(LocalTime {
            year,
            month: (tm.tm_mon + 1) as u32,
            day: tm.tm_mday as u32,
            hour: tm.tm_hour as u32,
            minute: tm.tm_min as u32,
            second: tm.tm_sec as u32,
        })
    }
}

#[cfg(windows)]
mod imp {
    use super::{utc_time, LocalTime};
    use windows::Win32::Foundation::SYSTEMTIME;
    use windows::Win32::System::Time::SystemTimeToTzSpecificLocalTime;

    pub fn local_time(unix_secs: i64) -> Option<LocalTime> {
        // The API takes a `SYSTEMTIME` in UTC, so build one from the civil
        // arithmetic rather than going through a `FILETIME` and back.
        let utc = utc_time(unix_secs);
        let input = SYSTEMTIME {
            wYear: utc.year as u16,
            wMonth: utc.month as u16,
            // Ignored by the conversion, but part of the struct.
            wDayOfWeek: 0,
            wDay: utc.day as u16,
            wHour: utc.hour as u16,
            wMinute: utc.minute as u16,
            wSecond: utc.second as u16,
            wMilliseconds: 0,
        };
        let mut out = SYSTEMTIME::default();
        // SAFETY: both pointers are to locals that outlive the call, and a null
        // time-zone argument means "use the current one".
        unsafe { SystemTimeToTzSpecificLocalTime(None, &input, &mut out) }.ok()?;
        Some(LocalTime {
            year: out.wYear as i64,
            month: out.wMonth as u32,
            day: out.wDay as u32,
            hour: out.wHour as u32,
            minute: out.wMinute as u32,
            second: out.wSecond as u32,
        })
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use super::LocalTime;

    pub fn local_time(_unix_secs: i64) -> Option<LocalTime> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utc_arithmetic_matches_known_dates() {
        assert_eq!(
            utc_time(0),
            LocalTime {
                year: 1970,
                month: 1,
                day: 1,
                hour: 0,
                minute: 0,
                second: 0
            }
        );
        // 2000-03-01 12:34:56, past the leap day of a century leap year.
        assert_eq!(
            utc_time(951_914_096),
            LocalTime {
                year: 2000,
                month: 3,
                day: 1,
                hour: 12,
                minute: 34,
                second: 56
            }
        );
        // Before the epoch: 1969-12-31 23:59:59.
        assert_eq!(utc_time(-1).year, 1969);
        assert_eq!(utc_time(-1).day, 31);
    }

    /// The conversion has to actually use the zone, and the test can only prove
    /// that by changing it. `TZ` plus `tzset` is the POSIX way to do that, and
    /// the value is restored before returning so nothing else in this process
    /// sees a different clock.
    #[cfg(unix)]
    #[test]
    fn local_time_follows_the_zone() {
        // `libc` does not export `tzset` on unix; POSIX guarantees it, and
        // without it a changed `TZ` is ignored by `localtime_r`.
        extern "C" {
            fn tzset();
        }
        let previous = std::env::var("TZ").ok();
        let instant = 1_700_000_000; // 2023-11-14 22:13:20 UTC

        std::env::set_var("TZ", "UTC");
        unsafe { tzset() };
        assert_eq!(
            local_time(instant),
            Some(utc_time(instant)),
            "UTC must be a no-op"
        );

        std::env::set_var("TZ", "Asia/Shanghai");
        unsafe { tzset() };
        let shanghai = local_time(instant).expect("a zone that always resolves");
        assert_eq!(shanghai, utc_time(instant + 8 * 3600), "GMT+8 is +8 hours");

        // A zone with daylight saving, at an instant on either side of the
        // transition: the offset is not a constant, which is the whole reason
        // this is asked of the OS.
        std::env::set_var("TZ", "America/New_York");
        unsafe { tzset() };
        let winter = local_time(1_700_000_000).unwrap();
        let summer = local_time(1_688_000_000).unwrap(); // 2023-06-29
        assert_eq!(winter, utc_time(1_700_000_000 - 5 * 3600), "EST is -5");
        assert_eq!(summer, utc_time(1_688_000_000 - 4 * 3600), "EDT is -4");

        match previous {
            Some(tz) => std::env::set_var("TZ", tz),
            None => std::env::remove_var("TZ"),
        }
        unsafe { tzset() };
    }
}
