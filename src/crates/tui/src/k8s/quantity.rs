//! Kubernetes resource quantities (`500m`, `4Gi`, `1e3`) as f64.

use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

/// Parse a quantity into base units (cores for CPU, bytes for memory).
/// Unparseable input yields 0 rather than an error: a bad quantity should
/// show as zero in a table, not take the view down.
pub fn parse(q: &Quantity) -> f64 {
    parse_str(&q.0)
}

pub fn parse_str(s: &str) -> f64 {
    let s = s.trim();
    let split = s
        .find(|c: char| !(c.is_ascii_digit() || c == '.' || c == '-' || c == '+'))
        .unwrap_or(s.len());
    let (num, suffix) = s.split_at(split);
    let Ok(n) = num.parse::<f64>() else {
        return 0.0;
    };
    let mult = match suffix {
        "" => 1.0,
        "n" => 1e-9,
        "u" => 1e-6,
        "m" => 1e-3,
        "k" => 1e3,
        "M" => 1e6,
        "G" => 1e9,
        "T" => 1e12,
        "P" => 1e15,
        "E" => 1e18,
        "Ki" => 1024.0,
        "Mi" => 1024f64.powi(2),
        "Gi" => 1024f64.powi(3),
        "Ti" => 1024f64.powi(4),
        "Pi" => 1024f64.powi(5),
        "Ei" => 1024f64.powi(6),
        e if e.starts_with(['e', 'E']) => match e[1..].parse::<i32>() {
            Ok(exp) => 10f64.powi(exp),
            Err(_) => return 0.0,
        },
        _ => return 0.0,
    };
    n * mult
}

/// CPU quantity in millicores.
pub fn millis(q: &Quantity) -> i64 {
    (parse(q) * 1000.0).round() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses() {
        assert_eq!(parse_str("500m"), 0.5);
        assert_eq!(parse_str("4"), 4.0);
        assert_eq!(parse_str("1Gi"), 1073741824.0);
        assert_eq!(parse_str("128974848"), 128974848.0);
        assert_eq!(parse_str("129e6"), 129e6);
        assert_eq!(parse_str("1.5k"), 1500.0);
        assert_eq!(parse_str("garbage"), 0.0);
        assert_eq!(millis(&Quantity("250m".into())), 250);
    }
}
