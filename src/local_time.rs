//! Time zones and date formats for `date` and `ls -l`.
//!
//! The zone of this process comes from the C library or from Windows. A command that
//! sets its own `TZ` cannot use those, because they read the environment of the process,
//! which other threads share. Its zone is read here: from the zone files of Unix, or from
//! a POSIX rule such as `CET-1CEST,M3.5.0,M10.5.0`.
use std::collections::HashMap;
use std::ffi::OsString;

use crate::metrics::days_from_civil;
use crate::shell::{lookup_env_ci, utc_ymdhms_from_secs};

#[derive(Clone, Debug, PartialEq)]
struct Offset {
    /// Seconds east of UTC.
    secs: i64,
    name: String,
}

impl Offset {
    fn utc() -> Self {
        Self { secs: 0, name: "UTC".into() }
    }
}

pub(crate) enum Zone {
    /// The zone of this process.
    System,
    Rule(PosixZone),
    #[cfg(unix)]
    File(ZoneFile),
}

impl Zone {
    pub(crate) fn utc() -> Self {
        Self::Rule(PosixZone { standard: Offset::utc(), summer: None })
    }

    /// The zone of a command with this environment.
    pub(crate) fn from_env(env: &HashMap<OsString, OsString>) -> Result<Self, String> {
        let value = lookup_env_ci(env, "TZ");
        let inherited = value == std::env::var_os("TZ").as_ref();
        if inherited && (cfg!(unix) || value.is_none()) {
            return Ok(Self::system());
        }
        let Some(value) = value else {
            return Ok(Self::without_tz());
        };
        let value = value.to_string_lossy();
        let name = value.strip_prefix(':').unwrap_or(&value);
        match name {
            "" => return Ok(Self::utc()),
            "UTC" | "GMT" | "Etc/UTC" | "Etc/GMT" => {
                let name = name.trim_start_matches("Etc/").into();
                return Ok(Self::Rule(PosixZone { standard: Offset { secs: 0, name }, summer: None }));
            }
            _ => {}
        }
        #[cfg(unix)]
        if let Some(file) = ZoneFile::named(name) {
            return Ok(Self::File(file));
        }
        if let Some(rule) = PosixZone::parse(name) {
            return Ok(Self::Rule(rule));
        }
        if inherited {
            // Git Bash and Cygwin export the Windows zone as `Asia/Shanghai`.
            return Ok(Self::system());
        }
        Err(format!("unknown time zone '{value}'"))
    }

    fn system() -> Self {
        #[cfg(unix)]
        {
            extern "C" {
                fn tzset();
            }
            // Notices a new /etc/localtime. `localtime_r` alone need not.
            unsafe { tzset() };
        }
        Self::System
    }

    /// The zone without the `TZ` that this process has.
    fn without_tz() -> Self {
        #[cfg(unix)]
        return ZoneFile::read("/etc/localtime".as_ref()).map_or_else(Self::utc, Self::File);
        #[cfg(not(unix))]
        Self::System
    }

    pub(crate) fn at(&self, secs: i64) -> LocalTime {
        let offset = match self {
            Self::System => system_offset(secs).unwrap_or_else(Offset::utc),
            Self::Rule(rule) => rule.at(secs).clone(),
            #[cfg(unix)]
            Self::File(file) => file.at(secs).clone(),
        };
        let (year, month, day, hour, minute, second) = utc_ymdhms_from_secs(secs + offset.secs);
        LocalTime { secs, year, month, day, hour, minute, second, offset }
    }
}

#[cfg(unix)]
fn system_offset(secs: i64) -> Option<Offset> {
    let time = libc::time_t::try_from(secs).ok()?;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: both pointers are valid, and `tm_zone` then points to a string of the C library.
    unsafe {
        if libc::localtime_r(&time, &mut tm).is_null() || tm.tm_zone.is_null() {
            return None;
        }
        let name = std::ffi::CStr::from_ptr(tm.tm_zone).to_string_lossy().into_owned();
        Some(Offset { secs: tm.tm_gmtoff, name })
    }
}

#[cfg(windows)]
fn system_offset(secs: i64) -> Option<Offset> {
    windows_offset(None, secs)
}

/// In the current zone unless `zone` is another one.
#[cfg(windows)]
fn windows_offset(
    zone: Option<&windows_sys::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION>,
    secs: i64,
) -> Option<Offset> {
    use windows_sys::Win32::Foundation::{FILETIME, SYSTEMTIME};
    use windows_sys::Win32::System::Time::{
        FileTimeToSystemTime, SystemTimeToFileTime, SystemTimeToTzSpecificLocalTimeEx,
    };
    const TICKS: i64 = 10_000_000;
    const UNIX_EPOCH: i64 = 11_644_473_600;
    let ticks = u64::try_from(secs.checked_add(UNIX_EPOCH)?.checked_mul(TICKS)?).ok()?;
    let mut time = FILETIME { dwLowDateTime: ticks as u32, dwHighDateTime: (ticks >> 32) as u32 };
    let (mut utc, mut local): (SYSTEMTIME, SYSTEMTIME) = unsafe { std::mem::zeroed() };
    // SAFETY: all pointers are valid, or null for the current zone. Its rules are those for
    // the year of `utc`.
    let converted = unsafe {
        FileTimeToSystemTime(&time, &mut utc) != 0
            && SystemTimeToTzSpecificLocalTimeEx(zone.map_or(std::ptr::null(), |z| z), &utc, &mut local) != 0
            && SystemTimeToFileTime(&local, &mut time) != 0
    };
    if !converted {
        return None;
    }
    let local = (i64::from(time.dwHighDateTime) << 32 | i64::from(time.dwLowDateTime)) / TICKS - UNIX_EPOCH;
    let secs = local - secs;
    // Windows has only long names with blanks, in its own language.
    let name = if secs == 0 { "UTC".into() } else { format!("UTC{}", format_offset(secs, ":")) };
    Some(Offset { secs, name })
}

fn format_offset(secs: i64, separator: &str) -> String {
    let minutes = secs.abs() / 60;
    format!("{}{:02}{separator}{:02}", if secs < 0 { '-' } else { '+' }, minutes / 60, minutes % 60)
}

/// A zone file of the tz database (RFC 9636).
#[cfg(unix)]
pub(crate) struct ZoneFile {
    /// Start of each period, and its index in `offsets`.
    changes: Vec<(i64, usize)>,
    offsets: Vec<Offset>,
    /// The rule after the last change.
    rule: Option<PosixZone>,
}

#[cfg(unix)]
impl ZoneFile {
    fn named(name: &str) -> Option<Self> {
        // An absolute path would be a read outside of `--root`.
        if name.starts_with('/') || name.split('/').any(|part| part == "..") {
            return None;
        }
        Self::read(&std::path::Path::new("/usr/share/zoneinfo").join(name))
    }

    fn read(path: &std::path::Path) -> Option<Self> {
        Self::parse(&std::fs::read(path).ok()?)
    }

    fn parse(data: &[u8]) -> Option<Self> {
        let (file, rest) = Self::parse_block(data, 4)?;
        if data[4] == 0 {
            return Some(file);
        }
        // Newer files repeat everything with 64-bit times.
        let (mut file, rest) = Self::parse_block(rest, 8)?;
        let rule = std::str::from_utf8(rest).ok()?.strip_prefix('\n')?.strip_suffix('\n')?;
        if !rule.is_empty() {
            file.rule = Some(PosixZone::parse(rule)?);
        }
        Some(file)
    }

    fn parse_block(data: &[u8], time_len: usize) -> Option<(Self, &[u8])> {
        fn take<'a>(data: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
            let (taken, rest) = data.split_at_checked(len)?;
            *data = rest;
            Some(taken)
        }
        let mut data = data.strip_prefix(b"TZif")?;
        take(&mut data, 16)?;
        let mut count = || Some(u32::from_be_bytes(take(&mut data, 4)?.try_into().ok()?) as usize);
        let (utc_flags, standard_flags, leaps) = (count()?, count()?, count()?);
        let (changes, offsets, name_len) = (count()?, count()?, count()?);
        let times = take(&mut data, changes.checked_mul(time_len)?)?;
        let indexes = take(&mut data, changes)?;
        let types = take(&mut data, offsets.checked_mul(6)?)?;
        let names = take(&mut data, name_len)?;
        take(&mut data, leaps.checked_mul(time_len + 4)?.checked_add(standard_flags)?.checked_add(utc_flags)?)?;

        let changes = times.chunks(time_len).zip(indexes).map(|(time, index)| {
            let time = match time.try_into() {
                Ok(time) => i64::from_be_bytes(time),
                Err(_) => i64::from(i32::from_be_bytes(time.try_into().ok()?)),
            };
            let index = usize::from(*index);
            (index < offsets).then_some((time, index))
        });
        let offsets = types.chunks(6).map(|entry| {
            let name = names.get(usize::from(entry[5])..)?.split(|b| *b == 0).next()?;
            Some(Offset {
                secs: i32::from_be_bytes(entry[..4].try_into().ok()?).into(),
                name: String::from_utf8(name.to_vec()).ok()?,
            })
        });
        let offsets: Vec<_> = offsets.collect::<Option<_>>()?;
        let changes = changes.collect::<Option<_>>()?;
        (!offsets.is_empty()).then_some((Self { changes, offsets, rule: None }, data))
    }

    fn at(&self, secs: i64) -> &Offset {
        let next = self.changes.partition_point(|(start, _)| *start <= secs);
        match (&self.rule, next.checked_sub(1)) {
            (Some(rule), _) if next == self.changes.len() => rule.at(secs),
            (_, Some(current)) => &self.offsets[self.changes[current].1],
            _ => &self.offsets[0],
        }
    }
}

/// A POSIX `TZ` rule.
pub(crate) struct PosixZone {
    standard: Offset,
    /// Summer time, and when it starts and ends.
    summer: Option<(Offset, RuleDate, RuleDate)>,
}

struct RuleDate {
    day: RuleDay,
    /// Seconds after midnight, in the local time before the change.
    time: i64,
}

enum RuleDay {
    /// `J60` is always March 1st.
    WithoutLeapDay(i64),
    /// Days after January 1st.
    DayOfYear(i64),
    /// The nth weekday of a month. The fifth is the last one.
    Weekday { month: u8, week: i64, weekday: i64 },
}

impl RuleDate {
    fn secs(&self, year: i32) -> i64 {
        let new_year = days_from_civil(year, 1, 1);
        let days = match self.day {
            RuleDay::DayOfYear(day) => new_year + day,
            RuleDay::WithoutLeapDay(day) => {
                let leap_day = days_from_civil(year, 3, 1) - new_year == 60;
                new_year + day - i64::from(day < 60 || !leap_day)
            }
            RuleDay::Weekday { month, week, weekday } => {
                let first = days_from_civil(year, month, 1);
                let day = first + (weekday - weekday_of(first)).rem_euclid(7) + 7 * (week - 1);
                let next = match month {
                    12 => days_from_civil(year + 1, 1, 1),
                    _ => days_from_civil(year, month + 1, 1),
                };
                if day < next { day } else { day - 7 }
            }
        };
        days * 86_400 + self.time
    }
}

/// 0 is Sunday. `days` count from 1970-01-01, a Thursday.
fn weekday_of(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

impl PosixZone {
    fn parse(text: &str) -> Option<Self> {
        fn name(text: &str) -> Option<(String, &str)> {
            let (name, rest) = if let Some(quoted) = text.strip_prefix('<') {
                quoted.split_once('>')?
            } else {
                text.split_at(text.find(|c: char| !c.is_ascii_alphabetic()).unwrap_or(text.len()))
            };
            (name.len() >= 3).then(|| (name.into(), rest))
        }
        fn number(text: &str, max: i64) -> Option<(i64, &str)> {
            let (digits, rest) = text.split_at(text.find(|c: char| !c.is_ascii_digit()).unwrap_or(text.len()));
            Some((digits.parse().ok().filter(|n| *n <= max)?, rest))
        }
        /// `[+-]hours[:minutes[:seconds]]`
        fn time(text: &str) -> Option<(i64, &str)> {
            let (sign, text) = match text.strip_prefix('-') {
                Some(rest) => (-1, rest),
                None => (1, text.strip_prefix('+').unwrap_or(text)),
            };
            let (hours, mut rest) = number(text, 167)?;
            let mut secs = hours * 3600;
            for unit in [60, 1] {
                if let Some(text) = rest.strip_prefix(':') {
                    let (n, text) = number(text, 59)?;
                    secs += n * unit;
                    rest = text;
                }
            }
            Some((sign * secs, rest))
        }
        fn date(text: &str) -> Option<(RuleDate, &str)> {
            let (day, rest) = if let Some(text) = text.strip_prefix('M') {
                let (month, text) = number(text, 12)?;
                let (week, text) = number(text.strip_prefix('.')?, 5)?;
                let (weekday, text) = number(text.strip_prefix('.')?, 6)?;
                if month == 0 || week == 0 {
                    return None;
                }
                (RuleDay::Weekday { month: month as u8, week, weekday }, text)
            } else if let Some(text) = text.strip_prefix('J') {
                let (day, text) = number(text, 365)?;
                (RuleDay::WithoutLeapDay((day > 0).then_some(day)?), text)
            } else {
                let (day, text) = number(text, 365)?;
                (RuleDay::DayOfYear(day), text)
            };
            let (time, rest) = match rest.strip_prefix('/') {
                Some(text) => time(text)?,
                None => (2 * 3600, rest),
            };
            Some((RuleDate { day, time }, rest))
        }

        let (standard, rest) = name(text)?;
        let (west, rest) = time(rest)?;
        let standard = Offset { secs: -west, name: standard };
        if rest.is_empty() {
            return Some(Self { standard, summer: None });
        }
        let (summer, mut rest) = name(rest)?;
        let mut secs = standard.secs + 3600;
        if !rest.is_empty() && !rest.starts_with(',') {
            let (west, text) = time(rest)?;
            (secs, rest) = (-west, text);
        }
        // Without dates, the C library takes those of the USA.
        let dates = if rest.is_empty() { ",M3.2.0,M11.1.0" } else { rest };
        let (start, rest) = date(dates.strip_prefix(',')?)?;
        let (end, rest) = date(rest.strip_prefix(',')?)?;
        let summer = Some((Offset { secs, name: summer }, start, end));
        rest.is_empty().then_some(Self { standard, summer })
    }

    fn at(&self, secs: i64) -> &Offset {
        let Some((summer, start, end)) = &self.summer else {
            return &self.standard;
        };
        let year = utc_ymdhms_from_secs(secs + self.standard.secs).0 as i32;
        let start = start.secs(year) - self.standard.secs;
        let end = end.secs(year) - summer.secs;
        let is_summer = if start < end {
            (start..end).contains(&secs)
        } else {
            !(end..start).contains(&secs)
        };
        if is_summer { summer } else { &self.standard }
    }
}

const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
const MONTHS: [&str; 12] = [
    "January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November",
    "December",
];

/// An instant as clocks in some zone show it.
pub(crate) struct LocalTime {
    secs: i64,
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    offset: Offset,
}

impl LocalTime {
    pub(crate) fn is_utc(&self) -> bool {
        self.offset.secs == 0
    }

    /// `2026-12-23 11:33`, as in a file listing.
    pub(crate) fn date_and_minute(&self) -> String {
        let Self { year, month, day, hour, minute, .. } = self;
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}")
    }

    /// Formats like GNU `date +FORMAT` in the C locale. `Err` is a part that is not supported.
    pub(crate) fn format(&self, format: &str, nanos: u32) -> Result<String, String> {
        enum Field {
            /// A number, its usual width and what fills it up to that.
            Number(i64, usize, char),
            Text(String),
        }
        use Field::{Number, Text};

        let date = |year, month, day| days_from_civil(year as i32, month as u8, day as u8);
        let days = date(self.year, self.month, self.day);
        let day_of_year = days - date(self.year, 1, 1);
        let weekday = weekday_of(days);
        // Of 1 for Monday to 7 for Sunday.
        let iso_weekday = (weekday + 6) % 7 + 1;
        // An ISO week belongs to the year of its Thursday.
        let thursday = days - iso_weekday + 4;
        let iso_year = utc_ymdhms_from_secs(thursday * 86_400).0;
        let hour12 = (self.hour + 11) % 12 + 1;

        let mut out = String::with_capacity(format.len() + 16);
        let mut rest = format;
        while let Some(at) = rest.find('%') {
            out.push_str(&rest[..at]);
            let field = &rest[at..];
            let spec = &field[1..];
            let flag = spec.chars().next().filter(|c| matches!(c, '-' | '_' | '0' | '^'));
            let spec = &spec[flag.map_or(0, char::len_utf8)..];
            let (width, spec) = spec.split_at(spec.find(|c: char| !c.is_ascii_digit()).unwrap_or(spec.len()));
            let Some(letter) = spec.chars().next() else {
                if field.len() > 1 {
                    return Err(field.into());
                }
                out.push('%');
                rest = "";
                break;
            };
            let len = if spec.starts_with(":z") { 2 } else { letter.len_utf8() };
            rest = &spec[len..];
            let unsupported = || field[..field.len() - rest.len()].to_string();
            let width = match width {
                "" => None,
                // GNU reads this zero as one more flag.
                width if width.starts_with('0') => return Err(unsupported()),
                width => Some(width.parse::<usize>().ok().filter(|w| *w <= 100).ok_or_else(unsupported)?),
            };

            let value = match letter {
                '%' if field.starts_with("%%") => Text("%".into()),
                'n' => Text("\n".into()),
                't' => Text("\t".into()),
                'Y' => Number(self.year, 4, '0'),
                'C' => Number(self.year.div_euclid(100), 2, '0'),
                'y' => Number(self.year.rem_euclid(100), 2, '0'),
                'G' => Number(iso_year, 4, '0'),
                'g' => Number(iso_year.rem_euclid(100), 2, '0'),
                'q' => Number((self.month + 2) / 3, 1, '0'),
                'm' => Number(self.month, 2, '0'),
                'd' => Number(self.day, 2, '0'),
                'e' => Number(self.day, 2, ' '),
                'j' => Number(day_of_year + 1, 3, '0'),
                'U' => Number((day_of_year + 7 - weekday) / 7, 2, '0'),
                'W' => Number((day_of_year + 8 - iso_weekday) / 7, 2, '0'),
                'V' => Number((thursday - date(iso_year, 1, 1)) / 7 + 1, 2, '0'),
                'u' => Number(iso_weekday, 1, '0'),
                'w' => Number(weekday, 1, '0'),
                'H' => Number(self.hour, 2, '0'),
                'k' => Number(self.hour, 2, ' '),
                'I' => Number(hour12, 2, '0'),
                'l' => Number(hour12, 2, ' '),
                'M' => Number(self.minute, 2, '0'),
                'S' => Number(self.second, 2, '0'),
                's' => Number(self.secs, 1, '0'),
                'a' => Text(WEEKDAYS[weekday as usize][..3].into()),
                'A' => Text(WEEKDAYS[weekday as usize].into()),
                'b' | 'h' => Text(MONTHS[self.month as usize - 1][..3].into()),
                'B' => Text(MONTHS[self.month as usize - 1].into()),
                'p' => Text(if self.hour < 12 { "AM" } else { "PM" }.into()),
                'P' if flag.is_none() => Text(if self.hour < 12 { "am" } else { "pm" }.into()),
                'Z' => Text(self.offset.name.clone()),
                'z' if flag.is_none() => Text(format_offset(self.offset.secs, "")),
                ':' if len == 2 && flag.is_none() => Text(format_offset(self.offset.secs, ":")),
                'D' | 'x' => Text(self.format("%m/%d/%y", nanos)?),
                'F' => Text(self.format("%Y-%m-%d", nanos)?),
                'T' | 'X' => Text(self.format("%H:%M:%S", nanos)?),
                'R' => Text(self.format("%H:%M", nanos)?),
                'r' => Text(self.format("%I:%M:%S %p", nanos)?),
                'c' => Text(self.format("%a %b %e %H:%M:%S %Y", nanos)?),
                // The width of a fraction is the number of its digits.
                'N' if flag.is_none() && width.is_none_or(|w| (1..=9).contains(&w)) => {
                    out.push_str(&format!("{nanos:09}")[..width.unwrap_or(9)]);
                    continue;
                }
                _ => return Err(unsupported()),
            };
            match (value, flag) {
                (Number(n, ..), Some('-')) => out.push_str(&n.to_string()),
                (Number(n, usual, fill), _) => {
                    let width = width.unwrap_or(usual);
                    match flag {
                        Some('_') => out.push_str(&format!("{n:>width$}")),
                        None | Some('^') if fill == ' ' => out.push_str(&format!("{n:>width$}")),
                        _ => out.push_str(&format!("{n:0width$}")),
                    }
                }
                (Text(text), None) if width.is_none() => out.push_str(&text),
                (Text(text), Some('^')) if width.is_none() => out.push_str(&text.to_uppercase()),
                _ => return Err(unsupported()),
            }
        }
        out.push_str(rest);
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn zone(tz: &str) -> Result<Zone, String> {
        Zone::from_env(&HashMap::from([("TZ".into(), tz.into())]))
    }

    fn show(tz: &str, secs: i64, format: &str) -> String {
        zone(tz).unwrap().at(secs).format(format, 7_000_000).unwrap()
    }

    // Every expected text in these tests is the output of GNU date 9.4.
    #[test]
    fn offsets_change_at_the_exact_second() {
        let zones = [
            ("EST5EDT,M3.2.0,M11.1.0", "AEST-10AEDT,M10.1.0,M4.1.0/3"),
            #[cfg(unix)]
            ("America/New_York", "Australia/Sydney"),
        ];
        for (new_york, sydney) in zones {
            for (secs, north, south) in [
                (1_772_953_199, "2026-03-08 01:59:59 EST", "2026-03-08 17:59:59 AEDT"),
                (1_772_953_200, "2026-03-08 03:00:00 EDT", "2026-03-08 18:00:00 AEDT"),
                (1_793_512_799, "2026-11-01 01:59:59 EDT", "2026-11-01 16:59:59 AEDT"),
                (1_793_512_800, "2026-11-01 01:00:00 EST", "2026-11-01 17:00:00 AEDT"),
                (4_102_444_800, "2099-12-31 19:00:00 EST", "2100-01-01 11:00:00 AEDT"),
            ] {
                assert_eq!(show(new_york, secs, "%F %T %Z"), north, "{new_york}");
                assert_eq!(show(sydney, secs, "%F %T %Z"), south, "{sydney}");
            }
        }
        for (tz, expected) in [
            ("<+0545>-5:45", "1970-01-01 05:45 +0545 +0545"),
            ("NST3:30NDT", "1969-12-31 20:30 -0330 NST"),
            ("CST-8", "1970-01-01 08:00 +0800 CST"),
            ("", "1970-01-01 00:00 +0000 UTC"),
            ("UTC", "1970-01-01 00:00 +0000 UTC"),
        ] {
            assert_eq!(show(tz, 0, "%F %R %z %Z"), expected, "{tz}");
        }
    }

    #[test]
    fn rule_dates_count_leap_days_as_posix_says() {
        // March 1st, the day after it in leap years, and the last Sunday of December.
        for (tz, year_start, day) in [
            ("AAA0BBB,J60/0,J365", 1_767_225_600, 59),
            ("AAA0BBB,J60/0,J365", 1_830_297_600, 60),
            ("AAA0BBB,60/0,364", 1_767_225_600, 60),
            ("AAA0BBB,60/0,364", 1_830_297_600, 60),
            ("AAA0BBB,M12.5.0/0,J365/24", 1_767_225_600, 360),
        ] {
            let start = year_start + day * 86_400;
            assert_eq!(show(tz, start - 1, "%Z"), "AAA", "{tz}");
            assert_eq!(show(tz, start, "%Z"), "BBB", "{tz}");
        }
    }

    #[test]
    fn unknown_zones_are_errors() {
        for tz in ["Foo/Bar", "../zoneinfo/UTC", "/etc/localtime", "EST5EDT,M3", "EST5EDT,M13.1.0,M1.1.0", "A5"] {
            assert!(zone(tz).is_err(), "{tz}");
        }
    }

    #[test]
    fn formats_match_gnu_date() {
        let format = "%a %A %b %B %C %D %e %g %G %I %j %k %l %p %P %q %u %U %V %w %W %y %z %:z %Z\
                      |%c|%r|%x %X %R %T|%-d %-m %_H %0e %^a %5Y";
        for (secs, expected) in [
            (1_609_459_199, "Thu Thursday Dec December 20 12/31/20 31 20 2020 06 366 18  6 PM pm 4 4 52 53 4 52 20 \
              -0500 -05:00 EST|Thu Dec 31 18:59:59 2020|06:59:59 PM|12/31/20 18:59:59 18:59 18:59:59|31 12 18 31 THU 02020"),
            (1_782_910_805, "Wed Wednesday Jul July 20 07/01/26  1 26 2026 09 182  9  9 AM am 3 3 26 27 3 26 26 \
              -0400 -04:00 EDT|Wed Jul  1 09:00:05 2026|09:00:05 AM|07/01/26 09:00:05 09:00 09:00:05|1 7  9 01 WED 02026"),
            (1_735_532_760, "Sun Sunday Dec December 20 12/29/24 29 24 2024 11 364 23 11 PM pm 4 7 52 52 0 52 24 \
              -0500 -05:00 EST|Sun Dec 29 23:26:00 2024|11:26:00 PM|12/29/24 23:26:00 23:26 23:26:00|29 12 23 29 SUN 02024"),
        ] {
            assert_eq!(show("EST5EDT,M3.2.0,M11.1.0", secs, format), expected);
        }
        assert_eq!(show("UTC", 5, "%s.%N %3N%n%%F %t%"), "5.007000000 007\n%F \t%");
        let time = zone("UTC").unwrap().at(0);
        for (format, part) in [
            ("%F %Q", "%Q"), ("%é", "%é"), ("%-", "%-"), ("%5", "%5"), ("%Ey", "%E"), ("%:Y", "%:"), ("%12N", "%12N"),
            ("%-F", "%-F"), ("%_0H", "%_0H"), ("%00V", "%00V"), ("%-0M", "%-0M"), ("%^%", "%^%"), ("%5%", "%5%"), ("%999999999999999999999Y", "%999999999999999999999Y"),
        ] {
            assert_eq!(time.format(format, 0), Err(part.into()), "{format}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn windows_offsets_are_those_of_a_real_zone() {
        for secs in [0, 1_767_225_600, 1_782_864_000] {
            let offset = system_offset(secs).unwrap();
            assert!(offset.secs % 900 == 0 && offset.secs.abs() <= 14 * 3600, "{offset:?}");
        }
    }

    // The zone of the machine that runs the tests is often UTC, which proves little.
    #[cfg(windows)]
    #[test]
    fn windows_offsets_follow_summer_time() {
        use windows_sys::Win32::Foundation::SYSTEMTIME;
        use windows_sys::Win32::System::Time::DYNAMIC_TIME_ZONE_INFORMATION;
        let sunday = |month, nth| SYSTEMTIME {
            wYear: 0, wMonth: month, wDayOfWeek: 0, wDay: nth, wHour: 2, wMinute: 0, wSecond: 0, wMilliseconds: 0,
        };
        let mut eastern: DYNAMIC_TIME_ZONE_INFORMATION = unsafe { std::mem::zeroed() };
        (eastern.Bias, eastern.DaylightBias) = (300, -60);
        (eastern.DaylightDate, eastern.StandardDate) = (sunday(3, 2), sunday(11, 1));
        for (slot, unit) in eastern.TimeZoneKeyName.iter_mut().zip("Eastern Standard Time".encode_utf16()) {
            *slot = unit;
        }
        for (secs, hours, name) in [
            (1_767_225_600, -5, "UTC-05:00"), // 2026-01-01
            (1_772_928_000, -5, "UTC-05:00"), // 2026-03-08, seven hours before the change
            (1_772_971_200, -4, "UTC-04:00"), // twelve hours later
            (1_782_864_000, -4, "UTC-04:00"), // 2026-07-01
            (1_796_083_200, -5, "UTC-05:00"), // 2026-12-01
        ] {
            let expected = Offset { secs: hours * 3600, name: name.into() };
            assert_eq!(windows_offset(Some(&eastern), secs), Some(expected), "{secs}");
        }
    }
}
