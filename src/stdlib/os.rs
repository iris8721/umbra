//! The `os` library: time, dates, environment and file system calls.

use std::fmt::Write as _;
use super::*;

pub(crate) fn open(vm: &mut Vm) {
    let os_table_ptr = vm.gc.new_table();

    let v_os_time = vm.make_cfn_val(|vm, args| {
        // lua_isnoneornil: no argument (or nil) means the current time.
        if let Some(&t) = args.first().filter(|v| !v.is_nil()) {
            if !t.is_table() {
                return Err(VmError::RuntimeError("os.time: table expected".into()));
            }
            // SAFETY: `t` is a table [live]; no other reference to it is held [excl].
            let tbl = unsafe { table_ref(t) };
            let mut get = |name: &str| tbl.raw_get(vm.intern(name));
            // Like Lua's getfield, each field must fit a C int (with headroom
            // for normalization), which also keeps the date arithmetic below
            // far from i64 overflow.
            let mut field = |name: &str, default: Option<i64>| -> VmResult<i64> {
                let v = get(name);
                let n = if v.is_nil() {
                    default.ok_or_else(|| VmError::RuntimeError(
                        format!("os.time: field '{name}' missing in date table")))?
                } else { int_arg(v, "os.time")? };
                if n.unsigned_abs() > (i32::MAX / 2) as u64 {
                    return Err(VmError::RuntimeError(format!("os.time: field '{name}' is out-of-bound")));
                }
                Ok(n)
            };
            let year  = field("year", None)?;
            let month = field("month", None)?;
            let day   = field("day", None)?;
            let hour  = field("hour", Some(12))?;
            let min   = field("min", Some(0))?;
            let sec   = field("sec", Some(0))?;
            // isdst is read but ignored: Umbra's clock is UTC, which has
            // no DST, so mktime would not shift the result either.
            let _isdst = get("isdst").is_truthy();
            let days = days_from_civil(year, month, day);
            let Some(secs) = days.checked_mul(86400)
                .and_then(|d| d.checked_add(hour * 3600 + min * 60 + sec))
            else {
                return Err(VmError::RuntimeError(
                    "os.time: time result cannot be represented".into()));
            };
            // mktime writes the normalized fields back into the table.
            let (ny, nm, nd, yday, wday) = civil_fields(secs);
            let sod = secs.rem_euclid(86400);
            let mut set = |k: &str, v: i64| {
                let (k, v) = (vm.intern(k), vm.make_int(v));
                tbl.raw_set(k, v, &mut vm.gc);
            };
            set("year", ny);
            set("month", i64::from(nm));
            set("day", i64::from(nd));
            set("hour", sod / 3600);
            set("min", (sod / 60) % 60);
            set("sec", sod % 60);
            set("wday", i64::from(wday) + 1);
            set("yday", i64::from(yday));
            let k = vm.intern("isdst");
            tbl.raw_set(k, Value::bool(false), &mut vm.gc);
            return Ok(vec![vm.make_int(secs)]);
        }
        let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs().cast_signed()).unwrap_or(0);
        Ok(vec![vm.make_int(secs)])
    });
    let v_os_clock = vm.make_cfn_val(|_, _| {
        let start = PROCESS_START.get_or_init(std::time::Instant::now);
        Ok(vec![Value::float(start.elapsed().as_secs_f64())])
    });
    let v_os_getenv = vm.make_cfn_val(|vm, args| {
        let name = str_arg(args, 0, "os.getenv")?;
        match std::env::var(name) {
            Ok(v) => Ok(vec![vm.alloc_str(&v)]),
            Err(_) => Ok(vec![Value::nil()]),
        }
    });
    let v_os_date = vm.make_cfn_val(|vm, args| {
        let mut fmt = match args.first() {
            None => "%c".to_owned(),
            Some(&v) if v.is_nil() => "%c".to_owned(),
            // SAFETY: `v` is a string [live].
            Some(&v) if v.is_string() => unsafe { string_ref(v) }.to_owned(),
            // luaL_optlstring coerces numbers to strings.
            Some(&v) if v.is_number() => coerce_to_concat_str(v),
            Some(_) => return Err(VmError::RuntimeError("os.date: string expected".into())),
        };
        // '!' selects UTC; Umbra only has UTC, so it's a no-op marker.
        if let Some(rest) = fmt.strip_prefix('!') { fmt = rest.to_owned(); }
        let secs = match args.get(1) {
            None => std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs().cast_signed()).unwrap_or(0),
            Some(&v) if v.is_nil() => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs().cast_signed()).unwrap_or(0),
            Some(&v) => int_arg(v, "os.date")?,
        };
        if fmt == "*t" {
            let tv = vm.new_table();
            // SAFETY: `tv` is a table [live]; no other reference to it is held [excl].
            let t = unsafe { table_ref(tv) };
            let (year, month, day, yday, wday) = civil_fields(secs);
            let sod = secs.rem_euclid(86400);
            let mut set = |k: &str, v: i64| {
                let (k, v) = (vm.intern(k), vm.make_int(v));
                t.raw_set(k, v, &mut vm.gc);
            };
            set("year", year);
            set("month", i64::from(month));
            set("day", i64::from(day));
            set("hour", sod / 3600);
            set("min", (sod / 60) % 60);
            set("sec", sod % 60);
            set("wday", i64::from(wday) + 1);
            set("yday", i64::from(yday));
            let k = vm.intern("isdst");
            t.raw_set(k, Value::bool(false), &mut vm.gc);
            return Ok(vec![tv]);
        }
        Ok(vec![vm.alloc_str(&format_civil_time(secs, &fmt)?)])
    });
    {
        // SAFETY: `os_table_ptr` is the table allocated above [live]; nothing else refers to it yet.
        let ot = unsafe { &mut *os_table_ptr.cast::<Table>() };
        let k = vm.intern("time");   ot.raw_set(k, v_os_time, &mut vm.gc);
        let k = vm.intern("clock");  ot.raw_set(k, v_os_clock, &mut vm.gc);
        let k = vm.intern("getenv"); ot.raw_set(k, v_os_getenv, &mut vm.gc);
        let k = vm.intern("date");   ot.raw_set(k, v_os_date, &mut vm.gc);
    }
    let k_os = vm.intern("os");
    vm.globals.raw_set(k_os, Value::table(os_table_ptr), &mut vm.gc);
}

static PROCESS_START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

// Days-since-epoch -> (year, month, day), Howard Hinnant's well-known
// civil_from_days algorithm (proleptic Gregorian, valid for all i64 inputs).
#[expect(clippy::cast_possible_truncation, reason = "calendar fields are bounded by the civil-date algorithm (day <= 31, month <= 12)")]
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097).cast_unsigned();
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe.cast_signed() + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// Inverse of civil_from_days (Howard Hinnant's days_from_civil).
// Inverse of civil_from_days (Howard Hinnant's days_from_civil). Out-of-range
// months/days normalize like mktime: month 13 rolls into the next year, day 0
// is the last day of the previous month.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = y + (m - 1).div_euclid(12);
    let m = (m - 1).rem_euclid(12) + 1;
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + (d - 1);
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

// (year, month, day, yday, weekday-since-Sunday) for an epoch second.
#[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss, reason = "calendar fields are bounded by the civil-date algorithm")]
fn civil_fields(epoch_secs: i64) -> (i64, u32, u32, u32, u32) {
    let days = epoch_secs.div_euclid(86400);
    let (year, month, day) = civil_from_days(days);
    let yday = (days - days_from_civil(year, 1, 1) + 1) as u32;
    let wday = (days + 4).rem_euclid(7) as u32; // 1970-01-01 was a Thursday
    (year, month, day, yday, wday)
}

// strftime over the proleptic Gregorian calendar in UTC (Umbra has no
// timezone database; os.date's '!' prefix is accepted but changes nothing).
// Specifiers follow Lua's C99 list, including the E/O modifier characters
// which are no-ops in the C locale. Unknown specifiers are an error, like
// Lua's checkoption.
pub(crate) fn format_civil_time(epoch_secs: i64, fmt: &str) -> Result<String, VmError> {
    const WDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];
    const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June",
                                "July", "August", "September", "October", "November", "December"];
    let days = epoch_secs.div_euclid(86400);
    let secs_of_day = epoch_secs.rem_euclid(86400);
    let (year, month, day, yday, wday) = civil_fields(epoch_secs);
    let (hour, min, sec) = (secs_of_day / 3600, (secs_of_day / 60) % 60, secs_of_day % 60);
    let hour12 = if hour % 12 == 0 { 12 } else { hour % 12 };
    // Week-of-year: %U counts Sundays, %W counts Mondays (strftime rules).
    let week_u = (i64::from(yday) + 6 - i64::from(wday)).div_euclid(7);
    let week_w = (i64::from(yday) + 6 - (i64::from(wday) + 6) % 7).div_euclid(7);
    // ISO 8601 week date: the ISO year is the year of this week's Thursday.
    let iso_wday = (days + 3).rem_euclid(7) + 1; // Monday = 1
    let thursday = days + (4 - iso_wday);
    let iso_year = civil_from_days(thursday).0;
    let iso_week = (thursday - days_from_civil(iso_year, 1, 1)).div_euclid(7) + 1;
    let mut out = String::new();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' { out.push(c); continue; }
        let mut spec = chars.next();
        // E/O modifiers select alternative locale representations; the C
        // locale has none, so they reduce to the base specifier.
        if matches!(spec, Some('E') | Some('O')) { spec = chars.next(); }
        match spec {
            Some('Y') => out.push_str(&year.to_string()),
            Some('y') => { let _ = write!(out, "{:02}", year.rem_euclid(100)); },
            Some('C') => { let _ = write!(out, "{:02}", year.div_euclid(100)); },
            Some('m') => { let _ = write!(out, "{month:02}"); },
            Some('d') => { let _ = write!(out, "{day:02}"); },
            Some('e') => { let _ = write!(out, "{day:2}"); },
            Some('H') => { let _ = write!(out, "{hour:02}"); },
            Some('I') => { let _ = write!(out, "{hour12:02}"); },
            Some('M') => { let _ = write!(out, "{min:02}"); },
            Some('S') => { let _ = write!(out, "{sec:02}"); },
            Some('p') => out.push_str(if hour < 12 { "AM" } else { "PM" }),
            Some('a') => out.push_str(&WDAYS[wday as usize][..3]),
            Some('A') => out.push_str(WDAYS[wday as usize]),
            Some('b') | Some('h') => out.push_str(&MONTHS[(month - 1) as usize][..3]),
            Some('B') => out.push_str(MONTHS[(month - 1) as usize]),
            Some('j') => { let _ = write!(out, "{yday:03}"); },
            Some('U') => { let _ = write!(out, "{week_u:02}"); },
            Some('W') => { let _ = write!(out, "{week_w:02}"); },
            Some('V') => { let _ = write!(out, "{iso_week:02}"); },
            Some('g') => { let _ = write!(out, "{:02}", iso_year.rem_euclid(100)); },
            Some('G') => out.push_str(&iso_year.to_string()),
            Some('w') => out.push_str(&wday.to_string()),
            Some('u') => out.push_str(&iso_wday.to_string()),
            Some('c') => { let _ = write!(out, "{} {} {:2} {:02}:{:02}:{:02} {}",
                &WDAYS[wday as usize][..3], &MONTHS[(month - 1) as usize][..3],
                day, hour, min, sec, year); },
            Some('x') => { let _ = write!(out, "{month:02}/{day:02}/{:02}", year.rem_euclid(100)); },
            Some('X') | Some('T') => { let _ = write!(out, "{hour:02}:{min:02}:{sec:02}"); },
            Some('r') => { let _ = write!(out, "{hour12:02}:{min:02}:{sec:02} {}",
                if hour < 12 { "AM" } else { "PM" }); },
            Some('D') => { let _ = write!(out, "{month:02}/{day:02}/{:02}", year.rem_euclid(100)); },
            Some('F') => { let _ = write!(out, "{year}-{month:02}-{day:02}"); },
            Some('R') => { let _ = write!(out, "{hour:02}:{min:02}"); },
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('z') => out.push_str("+0000"),
            Some('Z') => out.push_str("GMT"),
            Some('%') => out.push('%'),
            Some(other) => return Err(VmError::RuntimeError(
                format!("os.date: invalid conversion specifier '%{other}'"))),
            None => return Err(VmError::RuntimeError(
                "os.date: invalid conversion specifier '%'".into())),
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn os_date_matches_known_epoch_values() {
        assert_eq!(format_civil_time(0, "%Y-%m-%d %H:%M:%S").unwrap(), "1970-01-01 00:00:00");
        assert_eq!(format_civil_time(1700000000, "%Y-%m-%d %H:%M:%S").unwrap(), "2023-11-14 22:13:20");
        assert_eq!(format_civil_time(1000000000, "%Y-%m-%d %H:%M:%S").unwrap(), "2001-09-09 01:46:40");
    }
}
