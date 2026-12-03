//! 字节、速率、延迟、时间的显示格式

use std::time::{Duration, SystemTime};

use cg_core::proxies::DelayState;
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rust_i18n::t;

const UNITS: [&str; 6] = ["B", "KB", "MB", "GB", "TB", "PB"];

/// 1024 进制，保留三位有效数字：`512 B`、`1.23 MB`、`45.6 GB`
pub fn bytes(n: u64) -> String {
    if n < 1024 {
        return format!("{n} B");
    }
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    let digits = if value < 10.0 {
        2
    } else if value < 100.0 {
        1
    } else {
        0
    };
    format!("{value:.digits$} {}", UNITS[unit])
}

pub fn speed(n: u64) -> String {
    format!("{}/s", bytes(n))
}

/// 延迟徽标上的文字；没有结果时返回 `None`
pub fn delay(state: &DelayState) -> Option<String> {
    match state {
        DelayState::Testing => None,
        DelayState::Ms(ms) => Some(format!("{ms} ms")),
        DelayState::Timeout => Some(t!("delay.timeout").into_owned()),
        DelayState::Failed(_) => Some(t!("delay.failed").into_owned()),
    }
}

/// 延迟的档位，用来选颜色
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DelayGrade {
    Good,
    Fair,
    Poor,
    Bad,
}

pub fn delay_grade(state: &DelayState) -> DelayGrade {
    match state {
        DelayState::Ms(ms) if *ms < 300 => DelayGrade::Good,
        DelayState::Ms(ms) if *ms < 800 => DelayGrade::Fair,
        DelayState::Ms(_) => DelayGrade::Poor,
        _ => DelayGrade::Bad,
    }
}

/// “3 分钟前”这样的相对时间；`then` 晚于 `now` 时按“刚刚”处理
pub fn ago(then: SystemTime, now: SystemTime) -> String {
    let secs = now.duration_since(then).unwrap_or(Duration::ZERO).as_secs();
    match secs {
        0..60 => t!("time.just_now").into_owned(),
        60..3600 => t!("time.minutes_ago", n = secs / 60).into_owned(),
        3600..86400 => t!("time.hours_ago", n = secs / 3600).into_owned(),
        _ => t!("time.days_ago", n = secs / 86400).into_owned(),
    }
}

/// 连接持续的时间：`42s`、`3m 05s`、`2h 07m`、`3d 4h`
pub fn duration(secs: u64) -> String {
    match secs {
        0..60 => format!("{secs}s"),
        60..3600 => format!("{}m {:02}s", secs / 60, secs % 60),
        3600..86400 => format!("{}h {:02}m", secs / 3600, secs % 3600 / 60),
        _ => format!("{}d {}h", secs / 86400, secs % 86400 / 3600),
    }
}

/// 本地时间，`format` 同 strftime
pub fn local_time(time: Timestamp, format: &str) -> String {
    time.to_zoned_datetime(TimeZone::system()).strftime(format).to_string()
}

/// 订阅到期日，UTC 日期
pub fn date(unix_secs: u64) -> String {
    let days = unix_secs / 86400;
    let (y, m, d) = civil_from_days(days as i64);
    format!("{y:04}-{m:02}-{d:02}")
}

/// 1970-01-01 起的天数转换成公历日期（Howard Hinnant 的算法）
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_bytes() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(1023), "1023 B");
        assert_eq!(bytes(1024), "1.00 KB");
        assert_eq!(bytes(1536), "1.50 KB");
        assert_eq!(bytes(50 * 1024 * 1024 + 300 * 1024), "50.3 MB");
        assert_eq!(bytes(300 * 1024 * 1024 * 1024), "300 GB");
        assert_eq!(speed(2048), "2.00 KB/s");
    }

    #[test]
    fn formats_durations() {
        assert_eq!(duration(0), "0s");
        assert_eq!(duration(59), "59s");
        assert_eq!(duration(185), "3m 05s");
        assert_eq!(duration(2 * 3600 + 7 * 60 + 30), "2h 07m");
        assert_eq!(duration(3 * 86400 + 4 * 3600 + 59), "3d 4h");
    }

    #[test]
    fn formats_dates() {
        assert_eq!(date(0), "1970-01-01");
        assert_eq!(date(951_782_400), "2000-02-29");
        assert_eq!(date(1_798_675_200), "2026-12-31");
    }

    #[test]
    fn grades_delays() {
        assert_eq!(delay_grade(&DelayState::Ms(120)), DelayGrade::Good);
        assert_eq!(delay_grade(&DelayState::Ms(500)), DelayGrade::Fair);
        assert_eq!(delay_grade(&DelayState::Ms(1500)), DelayGrade::Poor);
        assert_eq!(delay_grade(&DelayState::Timeout), DelayGrade::Bad);
    }
}
