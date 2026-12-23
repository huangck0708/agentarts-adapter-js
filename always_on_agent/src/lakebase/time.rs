//! 可注入的时间源与时间转换（租约 / 恢复逻辑不依赖真实 sleep）。
//!
//! 运行期语句一律把「现在」作为显式时间参数传入（业务判定不用 SQL `now()`），
//! 因此租约过期、退避到期与恢复判定都能在单元测试里由注入时钟精确驱动。

use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 时间源。生产用 [`SystemClock`]；单元测试注入手动时钟。
pub trait Clock: Send + Sync {
    fn now(&self) -> SystemTime;
}

/// 真实系统时钟。
#[derive(Debug, Clone, Copy, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }
}

/// 有符号微秒；纪元之前的时间为负，超出 i64 范围时饱和。
pub fn micros_since_epoch(time: SystemTime) -> i64 {
    match time.duration_since(UNIX_EPOCH) {
        Ok(delta) => i64::try_from(delta.as_micros()).unwrap_or(i64::MAX),
        Err(err) => {
            let micros = i64::try_from(err.duration().as_micros()).unwrap_or(i64::MAX);
            micros.saturating_neg()
        }
    }
}

pub fn from_micros(micros: i64) -> SystemTime {
    if micros >= 0 {
        UNIX_EPOCH + Duration::from_micros(micros as u64)
    } else {
        UNIX_EPOCH - Duration::from_micros(micros.unsigned_abs())
    }
}

/// 解析 RFC 3339 时间（`YYYY-MM-DDTHH:MM:SS[.frac](Z|±HH:MM)`）。
/// 只接受 UTC `Z` 或数字偏移；非法输入返回 None。
pub fn parse_rfc3339(text: &str) -> Option<SystemTime> {
    let bytes = text.as_bytes();
    if bytes.len() < 20 {
        return None;
    }
    let num = |range: std::ops::Range<usize>| -> Option<i64> {
        let part = bytes.get(range)?;
        if !part.iter().all(u8::is_ascii_digit) {
            return None;
        }
        std::str::from_utf8(part).ok()?.parse().ok()
    };
    if bytes.get(4) != Some(&b'-') || bytes.get(7) != Some(&b'-') {
        return None;
    }
    if bytes.get(10) != Some(&b'T') && bytes.get(10) != Some(&b't') {
        return None;
    }
    if bytes.get(13) != Some(&b':') || bytes.get(16) != Some(&b':') {
        return None;
    }
    let year = num(0..4)?;
    let month = num(5..7)?;
    let day = num(8..10)?;
    let hour = num(11..13)?;
    let minute = num(14..16)?;
    let second = num(17..19)?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    if hour > 23 || minute > 59 || second > 60 {
        return None;
    }
    let mut index = 19;
    let mut frac_micros = 0_i64;
    if bytes.get(index) == Some(&b'.') {
        index += 1;
        let start = index;
        while bytes.get(index).is_some_and(u8::is_ascii_digit) {
            index += 1;
        }
        if index == start {
            return None;
        }
        let digits = std::str::from_utf8(bytes.get(start..index)?).ok()?;
        let padded = format!("{digits:0<6}");
        frac_micros = padded.get(..6)?.parse().ok()?;
    }
    let offset_seconds = match bytes.get(index) {
        Some(b'Z' | b'z') if index + 1 == bytes.len() => 0,
        Some(sign @ (b'+' | b'-')) => {
            if index + 6 != bytes.len() || bytes.get(index + 3) != Some(&b':') {
                return None;
            }
            let oh = num(index + 1..index + 3)?;
            let om = num(index + 4..index + 6)?;
            if oh > 23 || om > 59 {
                return None;
            }
            let magnitude = oh * 3600 + om * 60;
            if *sign == b'-' { magnitude } else { -magnitude }
        }
        _ => return None,
    };
    let days = days_from_civil(year, month, day)?;
    let micros = days
        .checked_mul(86_400_000_000)?
        .checked_add(hour * 3_600_000_000)?
        .checked_add(minute * 60_000_000)?
        .checked_add(second * 1_000_000)?
        .checked_add(frac_micros)?
        .checked_add(offset_seconds * 1_000_000)?;
    Some(from_micros(micros))
}

/// 格式化为 UTC RFC 3339（微秒精度，`Z` 后缀）。
pub fn format_rfc3339(time: SystemTime) -> String {
    let micros = micros_since_epoch(time);
    let days = micros.div_euclid(86_400_000_000);
    let rem = micros.rem_euclid(86_400_000_000);
    let (year, month, day) = civil_from_days(days);
    let hour = rem / 3_600_000_000;
    let minute = rem / 60_000_000 % 60;
    let second = rem / 1_000_000 % 60;
    let frac = rem % 1_000_000;
    if frac == 0 {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    } else {
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{frac:06}Z")
    }
}

/// Howard Hinnant 的 civil_from_days / days_from_civil 算法（外推格里高利历）。
fn days_from_civil(year: i64, month: i64, day: i64) -> Option<i64> {
    if !(-9999..=9999).contains(&year) {
        return None;
    }
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some(era * 146_097 + doe - 719_468)
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    (if month <= 2 { y + 1 } else { y }, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn micros_roundtrip_across_epoch() {
        for micros in [0_i64, 1, -1, 1_700_000_000_000_000, -86_400_000_000] {
            assert_eq!(micros_since_epoch(from_micros(micros)), micros);
        }
    }

    #[test]
    fn rfc3339_roundtrip_and_offsets() {
        let t = parse_rfc3339("2026-12-21T01:20:00Z").expect("valid");
        assert_eq!(format_rfc3339(t), "2026-12-21T01:20:00Z");
        let shifted = parse_rfc3339("2026-12-21T09:20:00+08:00").expect("offset");
        assert_eq!(shifted, t);
        let frac = parse_rfc3339("2026-12-21T01:20:00.5Z").expect("frac");
        assert_eq!(frac, t + Duration::from_millis(500));
        assert_eq!(parse_rfc3339("1970-01-01T00:00:00Z"), Some(UNIX_EPOCH));
        for bad in [
            "2026-12-21",
            "2026-12-21T01:20:00",
            "2026-13-21T01:20:00Z",
            "2026-12-21T25:20:00Z",
            "not-a-time",
        ] {
            assert!(parse_rfc3339(bad).is_none(), "{bad}");
        }
    }
}
