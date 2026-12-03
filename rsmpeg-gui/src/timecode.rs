//! Parsing and resolution of the "Go to time" input.
//!
//! Accepted forms (case-insensitive, surrounding whitespace ignored):
//! - plain seconds: `90`, `90.5`
//! - colon forms: `MM:SS`, `HH:MM:SS`, with optional fractional seconds
//! - unit forms: `1h2m3s`, `2m`, `45s`, `1m30.5s` (units in h, m, s order)
//! - percentages: `50%`, `12.5%` (0 to 100 inclusive)

use std::time::Duration;

/// Maximum characters accepted by the go-to-time field.
pub const MAX_TIMECODE_LEN: usize = 16;

/// Largest accepted absolute time in seconds; guards against overflow.
const MAX_SECONDS: f64 = 1.0e9;

/// A seek request parsed from the go-to-time field.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TimeTarget {
    /// An absolute position measured from the start of the media.
    Absolute(Duration),
    /// A position as a percentage (0 to 100) of the media duration.
    Percent(f64),
}

/// Parse user text into a seek target.
///
/// Returns `None` for empty, negative, non-finite, out-of-range or otherwise
/// malformed input.
pub fn parse_time_target(input: &str) -> Option<TimeTarget> {
    let text = input.trim().to_ascii_lowercase();
    if text.is_empty() {
        return None;
    }
    if let Some(number) = text.strip_suffix('%') {
        let percent = parse_decimal(number)?;
        return (percent <= 100.0).then_some(TimeTarget::Percent(percent));
    }
    let seconds = if text.contains(':') {
        parse_colon_form(&text)?
    } else if text.contains(['h', 'm', 's']) {
        parse_unit_form(&text)?
    } else {
        parse_decimal(&text)?
    };
    checked_seconds(seconds).map(|s| TimeTarget::Absolute(Duration::from_secs_f64(s)))
}

/// Clamp a target against the media duration.
///
/// `Percent(p)` maps to `duration * p / 100` with `p` clamped to `0..=100`.
/// `Absolute(t)` is clamped to `duration` when the duration is known (non-zero).
pub fn resolve_time_target(target: TimeTarget, duration: Duration) -> Duration {
    match target {
        TimeTarget::Percent(p) => {
            let p = if p.is_finite() {
                p.clamp(0.0, 100.0)
            } else {
                0.0
            };
            Duration::from_secs_f64(duration.as_secs_f64() * p / 100.0)
        }
        TimeTarget::Absolute(t) => {
            if duration > Duration::ZERO {
                t.min(duration)
            } else {
                t
            }
        }
    }
}

/// Returns `true` if `c` may be typed into the go-to-time field.
///
/// Allowed: ASCII digits, `:`, `.`, `%`, `h`, `m`, `s` (case-insensitive).
pub fn is_timecode_char(c: char) -> bool {
    c.is_ascii_digit() || matches!(c.to_ascii_lowercase(), ':' | '.' | '%' | 'h' | 'm' | 's')
}

/// Parse `MM:SS` or `HH:MM:SS` (seconds may be fractional) into seconds.
fn parse_colon_form(text: &str) -> Option<f64> {
    let fields: Vec<&str> = text.split(':').collect();
    match fields.as_slice() {
        [minutes, seconds] => {
            let minutes = parse_integer(minutes)? as f64;
            let seconds = parse_decimal(seconds)?;
            if seconds >= 60.0 {
                return None;
            }
            Some(minutes * 60.0 + seconds)
        }
        [hours, minutes, seconds] => {
            let hours = parse_integer(hours)? as f64;
            let minutes = parse_integer(minutes)?;
            let seconds = parse_decimal(seconds)?;
            if minutes >= 60 || seconds >= 60.0 {
                return None;
            }
            Some(hours * 3600.0 + minutes as f64 * 60.0 + seconds)
        }
        _ => None,
    }
}

/// Parse a unit form such as `1h2m3s` or `1m30.5s` into seconds.
///
/// Units must appear in h, m, s order, each at most once. Only the seconds
/// component may carry a fraction.
fn parse_unit_form(text: &str) -> Option<f64> {
    let mut rest = text;
    // Rank of the last unit seen: h = 1, m = 2, s = 3; 0 means none yet.
    let mut last_rank = 0u8;
    let mut total = 0.0;
    while !rest.is_empty() {
        let num_len = rest
            .bytes()
            .take_while(|b| b.is_ascii_digit() || *b == b'.')
            .count();
        if num_len == 0 {
            return None;
        }
        let (number, tail) = rest.split_at(num_len);
        let unit = tail.chars().next()?;
        let (rank, factor) = match unit {
            'h' => (1, 3600.0),
            'm' => (2, 60.0),
            's' => (3, 1.0),
            _ => return None,
        };
        if rank <= last_rank {
            return None;
        }
        if unit != 's' && number.contains('.') {
            return None;
        }
        total += parse_decimal(number)? * factor;
        last_rank = rank;
        rest = &tail[unit.len_utf8()..];
    }
    (last_rank > 0).then_some(total)
}

/// Parse a non-negative decimal made only of digits and at most one `.`.
fn parse_decimal(s: &str) -> Option<f64> {
    let mut digits = 0usize;
    let mut dots = 0usize;
    for b in s.bytes() {
        match b {
            b'0'..=b'9' => digits += 1,
            b'.' => dots += 1,
            _ => return None,
        }
    }
    if digits == 0 || dots > 1 {
        return None;
    }
    s.parse::<f64>().ok().filter(|v| v.is_finite())
}

/// Parse a non-empty string of ASCII digits.
fn parse_integer(s: &str) -> Option<u64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<u64>().ok()
}

/// Reject values that are non-finite, negative or beyond [`MAX_SECONDS`].
fn checked_seconds(seconds: f64) -> Option<f64> {
    (seconds.is_finite() && (0.0..=MAX_SECONDS).contains(&seconds)).then_some(seconds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn abs(secs: f64) -> Option<TimeTarget> {
        Some(TimeTarget::Absolute(Duration::from_secs_f64(secs)))
    }

    fn parsed(input: &str) -> Option<TimeTarget> {
        parse_time_target(input)
    }

    #[test]
    fn plain_seconds() {
        assert_eq!(parsed("90"), abs(90.0));
        assert_eq!(parsed("90.5"), abs(90.5));
        assert_eq!(parsed("0"), abs(0.0));
        assert_eq!(parsed("0.25"), abs(0.25));
        assert_eq!(parsed(".5"), abs(0.5));
        assert_eq!(parsed("5."), abs(5.0));
    }

    #[test]
    fn colon_mm_ss() {
        assert_eq!(parsed("1:30"), abs(90.0));
        assert_eq!(parsed("0:05"), abs(5.0));
        assert_eq!(parsed("1:30.25"), abs(90.25));
        assert_eq!(parsed("90:00"), abs(5400.0));
    }

    #[test]
    fn colon_hh_mm_ss() {
        assert_eq!(parsed("01:02:03"), abs(3723.0));
        assert_eq!(parsed("1:02:03.500"), abs(3723.5));
        assert_eq!(parsed("0:00:00"), abs(0.0));
        assert_eq!(parsed("2:59:59"), abs(10799.0));
    }

    #[test]
    fn colon_field_bounds() {
        assert_eq!(parsed("1:75"), None);
        assert_eq!(parsed("1:60"), None);
        assert_eq!(parsed("1:60.0"), None);
        assert_eq!(parsed("1:00:60"), None);
        assert_eq!(parsed("1:60:00"), None);
        assert_eq!(parsed("1:59:59.5"), abs(7199.5));
    }

    #[test]
    fn colon_invalid() {
        assert_eq!(parsed(":"), None);
        assert_eq!(parsed("1:"), None);
        assert_eq!(parsed(":30"), None);
        assert_eq!(parsed("1::30"), None);
        assert_eq!(parsed("1:2:3:4"), None);
        assert_eq!(parsed("1.5:00"), None);
        assert_eq!(parsed("1:2.5:00"), None);
        assert_eq!(parsed("1:-30"), None);
        assert_eq!(parsed("1:3s0"), None);
    }

    #[test]
    fn unit_form_valid() {
        assert_eq!(parsed("1h2m3s"), abs(3723.0));
        assert_eq!(parsed("2m"), abs(120.0));
        assert_eq!(parsed("45s"), abs(45.0));
        assert_eq!(parsed("1h30m"), abs(5400.0));
        assert_eq!(parsed("1h"), abs(3600.0));
        assert_eq!(parsed("1m30.5s"), abs(90.5));
        assert_eq!(parsed("2h0.5s"), abs(7200.5));
        assert_eq!(parsed("1H2M3S"), abs(3723.0));
    }

    #[test]
    fn unit_form_order_and_duplicates() {
        assert_eq!(parsed("1m1h"), None);
        assert_eq!(parsed("1s1m"), None);
        assert_eq!(parsed("1s1h"), None);
        assert_eq!(parsed("1m1m"), None);
        assert_eq!(parsed("1h1h"), None);
        assert_eq!(parsed("1s2s"), None);
    }

    #[test]
    fn unit_form_fraction_rules() {
        assert_eq!(parsed("1.5h"), None);
        assert_eq!(parsed("1.5m"), None);
        assert_eq!(parsed("1.5m30s"), None);
        assert_eq!(parsed("1h1.5m"), None);
    }

    #[test]
    fn unit_form_invalid() {
        assert_eq!(parsed("1h30"), None);
        assert_eq!(parsed("h"), None);
        assert_eq!(parsed("m5"), None);
        assert_eq!(parsed("1x"), None);
        assert_eq!(parsed("1h 30m"), None);
        assert_eq!(parsed("1h.m"), None);
        assert_eq!(parsed("1..5s"), None);
        assert_eq!(parsed("1hs"), None);
    }

    #[test]
    fn percent_valid() {
        assert_eq!(parsed("50%"), Some(TimeTarget::Percent(50.0)));
        assert_eq!(parsed("0%"), Some(TimeTarget::Percent(0.0)));
        assert_eq!(parsed("100%"), Some(TimeTarget::Percent(100.0)));
        assert_eq!(parsed("12.5%"), Some(TimeTarget::Percent(12.5)));
        assert_eq!(parsed("7 %"), None);
    }

    #[test]
    fn percent_out_of_range_and_invalid() {
        assert_eq!(parsed("100.5%"), None);
        assert_eq!(parsed("101%"), None);
        assert_eq!(parsed("%"), None);
        assert_eq!(parsed("50%%"), None);
        assert_eq!(parsed("1:50%"), None);
        assert_eq!(parsed("-5%"), None);
        assert_eq!(parsed("5%s"), None);
    }

    #[test]
    fn whitespace_and_case() {
        assert_eq!(parsed("  1:30  "), abs(90.0));
        assert_eq!(parsed("\t2M\n"), abs(120.0));
        assert_eq!(parsed(" 50% "), Some(TimeTarget::Percent(50.0)));
    }

    #[test]
    fn empty_and_garbage() {
        assert_eq!(parsed(""), None);
        assert_eq!(parsed("   "), None);
        assert_eq!(parsed("abc"), None);
        assert_eq!(parsed("12a"), None);
        assert_eq!(parsed("1e3"), None);
        assert_eq!(parsed("+5"), None);
        assert_eq!(parsed("."), None);
    }

    #[test]
    fn negative_nan_and_inf_rejected() {
        assert_eq!(parsed("-1"), None);
        assert_eq!(parsed("-0.5"), None);
        assert_eq!(parsed("-1:00"), None);
        assert_eq!(parsed("NaN"), None);
        assert_eq!(parsed("nan"), None);
        assert_eq!(parsed("inf"), None);
        assert_eq!(parsed("infinity"), None);
        assert_eq!(parsed("NaN%"), None);
    }

    #[test]
    fn overflow_guard() {
        assert_eq!(parsed("1000000000"), abs(1.0e9));
        assert_eq!(parsed("1000000001"), None);
        assert_eq!(parsed("99999999999"), None);
        assert_eq!(parsed("99999999999999999999999999999999"), None);
        assert_eq!(parsed("999999999999h"), None);
        assert_eq!(parsed("999999999999999999999999:00"), None);
        assert_eq!(parsed("1000000000h"), None);
    }

    #[test]
    fn resolve_percent() {
        let d = Duration::from_secs(200);
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(50.0), d),
            Duration::from_secs(100)
        );
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(0.0), d),
            Duration::ZERO
        );
        assert_eq!(resolve_time_target(TimeTarget::Percent(100.0), d), d);
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(12.5), d),
            Duration::from_secs(25)
        );
    }

    #[test]
    fn resolve_percent_clamps() {
        let d = Duration::from_secs(200);
        assert_eq!(resolve_time_target(TimeTarget::Percent(150.0), d), d);
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(-10.0), d),
            Duration::ZERO
        );
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(f64::NAN), d),
            Duration::ZERO
        );
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(f64::INFINITY), d),
            Duration::ZERO
        );
    }

    #[test]
    fn resolve_absolute_clamps_to_duration() {
        let d = Duration::from_secs(100);
        assert_eq!(
            resolve_time_target(TimeTarget::Absolute(Duration::from_secs(40)), d),
            Duration::from_secs(40)
        );
        assert_eq!(
            resolve_time_target(TimeTarget::Absolute(Duration::from_secs(500)), d),
            d
        );
    }

    #[test]
    fn resolve_absolute_unknown_duration_passes_through() {
        let t = Duration::from_secs(500);
        assert_eq!(
            resolve_time_target(TimeTarget::Absolute(t), Duration::ZERO),
            t
        );
    }

    #[test]
    fn resolve_percent_unknown_duration_is_zero() {
        assert_eq!(
            resolve_time_target(TimeTarget::Percent(50.0), Duration::ZERO),
            Duration::ZERO
        );
    }

    #[test]
    fn timecode_chars() {
        for c in "0123456789:.%hmsHMS".chars() {
            assert!(is_timecode_char(c), "expected {c:?} to be accepted");
        }
        for c in "-+ abzxyXY,;/\n\u{e9}".chars() {
            assert!(!is_timecode_char(c), "expected {c:?} to be rejected");
        }
    }

    #[test]
    fn max_len_constant() {
        assert_eq!(MAX_TIMECODE_LEN, 16);
    }
}
