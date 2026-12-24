//! Local clock times for messages.

use chrono::{DateTime, Datelike as _, Local, Timelike as _};

/// "3:39 PM" today, with the date on other days.
pub fn clock(seconds: f64) -> String {
    let Some(at) = DateTime::from_timestamp(seconds as i64, 0).map(|at| at.with_timezone(&Local)) else {
        return String::new();
    };
    format(at, Local::now(), crate::i18n::korean())
}

fn format(at: DateTime<Local>, now: DateTime<Local>, korean: bool) -> String {
    let (pm, hour) = at.hour12();
    let today = at.date_naive() == now.date_naive();
    if korean {
        let time = format!("{} {}:{:02}", if pm { "오후" } else { "오전" }, hour, at.minute());
        if today { time } else { format!("{}월 {}일 {time}", at.month(), at.day()) }
    } else {
        let time = format!("{}:{:02} {}", hour, at.minute(), if pm { "PM" } else { "AM" });
        if today { time } else { format!("{}, {time}", at.format("%b %-d")) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone as _;

    #[test]
    fn both_languages() {
        let at = Local.with_ymd_and_hms(2026, 12, 24, 15, 39, 0).unwrap();
        let next = Local.with_ymd_and_hms(2026, 12, 25, 9, 0, 0).unwrap();
        assert_eq!(format(at, at, false), "3:39 PM");
        assert_eq!(format(at, at, true), "오후 3:39");
        assert_eq!(format(at, next, false), "Dec 24, 3:39 PM");
        assert_eq!(format(at, next, true), "12월 24일 오후 3:39");
    }
}
