//! Number and time formatting, the same text as the desktop app (`crates/rh-node-app/src/view_model/format.rs`, which
//! cannot be a dependency: it lives in a GPUI crate). Decimal units.

const UNIT_STEP: f64 = 1000.0;
const BYTE_UNITS: [&str; 5] = ["B", "kB", "MB", "GB", "TB"];
const ONE_DECIMAL_BELOW: f64 = 10.0;

pub fn format_bytes(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = 0;

    while value >= UNIT_STEP && unit < BYTE_UNITS.len() - 1 {
        value /= UNIT_STEP;
        unit += 1;
    }

    if unit == 0 {
        return format!("{bytes} {}", BYTE_UNITS[0]);
    }

    let text = if value >= ONE_DECIMAL_BELOW {
        format!("{value:.0}")
    } else {
        let text = format!("{value:.1}");

        text.strip_suffix(".0").map(str::to_owned).unwrap_or(text)
    };

    format!("{text} {}", BYTE_UNITS[unit])
}

/// "12 / 50 GB" (both in one unit) or "999 MB / 100 GB": what is used of a limit, as short as it can be.
pub fn format_usage(used: u64, limit: u64) -> String {
    let (used, limit) = (format_bytes(used), format_bytes(limit));
    let ((used_value, used_unit), (limit_value, limit_unit)) = (
        used.split_once(' ').unwrap_or((&used, "")),
        limit.split_once(' ').unwrap_or((&limit, "")),
    );

    if used_unit == limit_unit {
        format!("{used_value} / {limit_value} {limit_unit}")
    } else {
        format!("{used_value} {used_unit} / {limit_value} {limit_unit}")
    }
}

/// Megabits per second as a bare number with one decimal.
pub fn format_megabits(bytes_per_sec: u64) -> String {
    format!("{:.1}", bytes_per_sec as f64 * 8.0 / 1_000_000.0)
}

/// "< 1 min", "35 min", "2 h 14 min", "3 d 4 h".
pub fn format_duration(secs: u64) -> String {
    let (minutes, hours) = (secs / 60, secs / 3600);
    let days = hours / 24;

    match (days, hours, minutes) {
        // The desktop says "under a minute"; the panel row is too narrow for it.
        (0, 0, 0) => "< 1 min".to_owned(),
        (0, 0, minutes) => format!("{minutes} min"),
        (0, hours, minutes) => format!("{hours} h {} min", minutes % 60),
        (days, hours, _) => format!("{days} d {} h", hours % 24),
    }
}

/// "Dec 1" for a Unix time (UTC): the day the traffic limit lifts.
pub fn format_month_day(unix: u64) -> String {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];

    // Days since 1970-01-01 -> civil date (Howard Hinnant's algorithm).
    let z = (unix / 86_400) as i64 + 719_468;
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };

    format!("{} {day}", MONTHS[(month - 1) as usize])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matches_the_desktop_text() {
        assert_eq!(format_bytes(999), "999 B");
        assert_eq!(format_bytes(1_800_000_000), "1.8 GB");
        assert_eq!(format_bytes(140_000_000), "140 MB");
        assert_eq!(format_megabits(1_500_000), "12.0");
        assert_eq!(format_usage(14_300_000_000, 50_000_000_000), "14 / 50 GB");
        assert_eq!(format_usage(999_000_000_000, 999_000_000_000), "999 / 999 GB");
        assert_eq!(format_usage(999_000_000, 100_000_000_000), "999 MB / 100 GB");
        assert_eq!(format_duration(2 * 3600 + 14 * 60), "2 h 14 min");
        assert_eq!(format_month_day(1_798_761_600), "Jan 1");
        assert_eq!(format_month_day(1_796_083_200), "Dec 1");
    }
}
