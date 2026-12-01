//! Durations in configuration, such as `15m` and `1h30m`.
use std::time::Duration;

const SECOND: u64 = 1_000_000_000;

/// Parse a sequence of decimal numbers with units, such as `1h30m` or `1.5s`. Returns
/// `None` for invalid, zero and negative durations, and beyond 64-bit nanoseconds.
pub fn parse_positive(text: &str) -> Option<Duration> {
    let mut rest = text.strip_prefix('+').unwrap_or(text);
    if rest.is_empty() {
        return None;
    }
    let mut total: u64 = 0;
    while !rest.is_empty() {
        let end = rest
            .find(|c: char| !c.is_ascii_digit() && c != '.')
            .unwrap_or(rest.len());
        let (number, tail) = rest.split_at(end);
        let end = tail
            .find(|c: char| c.is_ascii_digit() || c == '.')
            .unwrap_or(tail.len());
        let (unit, tail) = tail.split_at(end);
        total = total.checked_add(scale(number, unit_nanoseconds(unit)?)?)?;
        rest = tail;
    }
    (total > 0 && i64::try_from(total).is_ok()).then(|| Duration::from_nanos(total))
}

fn scale(number: &str, unit: u64) -> Option<u64> {
    let (whole, fraction) = number.split_once('.').unwrap_or((number, ""));
    if whole.is_empty() && fraction.is_empty() || fraction.contains('.') {
        return None;
    }
    let whole = if whole.is_empty() {
        0
    } else {
        whole.parse::<u64>().ok()?
    };
    // Digits past the first eighteen are below a nanosecond for every unit.
    let digits = &fraction[..fraction.len().min(18)];
    let fraction = if digits.is_empty() {
        0
    } else {
        let scale = 10_u128.pow(u32::try_from(digits.len()).ok()?);
        digits.parse::<u128>().ok()? * u128::from(unit) / scale
    };
    whole
        .checked_mul(unit)?
        .checked_add(u64::try_from(fraction).ok()?)
}

fn unit_nanoseconds(unit: &str) -> Option<u64> {
    Some(match unit {
        "ns" => 1,
        "us" | "µs" | "μs" => 1_000,
        "ms" => 1_000_000,
        "s" => SECOND,
        "m" => 60 * SECOND,
        "h" => 3600 * SECOND,
        _ => return None,
    })
}

/// Format whole seconds as hours, minutes and seconds, such as `1h0m5s`.
pub fn format_seconds(seconds: u64) -> String {
    let (hours, minutes, rest) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    match (hours, minutes) {
        (0, 0) => format!("{rest}s"),
        (0, _) => format!("{minutes}m{rest}s"),
        _ => format!("{hours}h{minutes}m{rest}s"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_units_and_fractions() {
        for (text, nanoseconds) in [
            ("1ns", 1),
            ("2us", 2_000),
            ("2µs", 2_000),
            ("2μs", 2_000),
            ("30ms", 30_000_000),
            ("15m", 900 * SECOND),
            ("1h30m", 5400 * SECOND),
            ("+1.5s", 1_500_000_000),
            (".5s", 500_000_000),
            ("1.s", SECOND),
            ("1.0000000000000000000000001s", SECOND),
            ("9223372036854775807ns", i64::MAX as u64),
        ] {
            assert_eq!(
                parse_positive(text),
                Some(Duration::from_nanos(nanoseconds)),
                "{text}"
            );
        }
        for text in [
            "",
            "+",
            "0",
            "0s",
            "-1s",
            "5",
            "bad",
            "1x",
            ".s",
            "1.2.3s",
            "1 s",
            "9223372036854775808ns",
            "99999999999999999999h",
            "2562048h",
        ] {
            assert_eq!(parse_positive(text), None, "{text}");
        }
    }

    #[test]
    fn formats_whole_seconds() {
        for (seconds, text) in [
            (0, "0s"),
            (59, "59s"),
            (60, "1m0s"),
            (899, "14m59s"),
            (3600, "1h0m0s"),
            (90_061, "25h1m1s"),
        ] {
            assert_eq!(format_seconds(seconds), text);
        }
    }
}
