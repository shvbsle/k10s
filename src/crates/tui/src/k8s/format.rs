//! Human formatting shared by all views.

use jiff::Timestamp;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::Time;

/// kubectl-style age: `42s`, `7m`, `3h12m`, `5d3h`, `2y41d`.
pub fn age(t: Option<&Time>) -> String {
    match t {
        Some(t) => duration(Timestamp::now().as_second() - t.0.as_second()),
        None => "—".into(),
    }
}

/// Seconds since `t`, for sorting by age. Missing sorts as newest.
pub fn age_secs(t: Option<&Time>) -> i64 {
    t.map_or(0, |t| Timestamp::now().as_second() - t.0.as_second())
}

pub fn duration(secs: i64) -> String {
    let s = secs.max(0);
    let (m, h, d) = (s / 60, s / 3600, s / 86400);
    match s {
        0..60 => format!("{s}s"),
        60..600 => format!("{m}m{}s", s % 60),
        600..3600 => format!("{m}m"),
        3600..28800 => format!("{h}h{}m", m % 60),
        28800..86400 => format!("{h}h"),
        86400..2592000 => format!("{d}d{}h", h % 24),
        _ if d < 365 => format!("{d}d"),
        _ => format!("{}y{}d", d / 365, d % 365),
    }
}

/// Binary bytes: `512Mi`, `79.6Gi`.
pub fn bytes(b: f64) -> String {
    const UNITS: [&str; 6] = ["B", "Ki", "Mi", "Gi", "Ti", "Pi"];
    let mut v = b;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 || v >= 100.0 {
        format!("{v:.0}{}", UNITS[i])
    } else {
        format!("{v:.1}{}", UNITS[i])
    }
}

/// CPU cores from millicores: `250m`, `4`, `3.5`.
pub fn cpu(millis: i64) -> String {
    if millis < 1000 {
        format!("{millis}m")
    } else if millis % 1000 == 0 {
        format!("{}", millis / 1000)
    } else {
        format!("{:.1}", millis as f64 / 1000.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(duration(5), "5s");
        assert_eq!(duration(125), "2m5s");
        assert_eq!(duration(1800), "30m");
        assert_eq!(duration(3 * 3600 + 120), "3h2m");
        assert_eq!(duration(10 * 3600), "10h");
        assert_eq!(duration(5 * 86400 + 3 * 3600), "5d3h");
        assert_eq!(duration(400 * 86400), "1y35d");
    }

    #[test]
    fn sizes() {
        assert_eq!(bytes(512.0), "512B");
        assert_eq!(bytes(1536.0), "1.5Ki");
        assert_eq!(bytes(80.0 * 1024.0 * 1024.0 * 1024.0), "80.0Gi");
        assert_eq!(cpu(250), "250m");
        assert_eq!(cpu(4000), "4");
        assert_eq!(cpu(3500), "3.5");
    }
}
