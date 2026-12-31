//! Styling and formatting shared by an eval's progress and results.

use console::{StyledObject, style};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use std::time::Duration;

/// Where text is printed, which decides whether it's styled.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stream {
    Stdout,
    Stderr,
}

impl Stream {
    pub fn style<D>(self, value: D) -> StyledObject<D> {
        match self {
            Stream::Stdout => style(value).for_stdout(),
            Stream::Stderr => style(value).for_stderr(),
        }
    }

    pub fn print(self, lines: &[String]) {
        for line in lines {
            match self {
                Stream::Stdout => println!("{line}"),
                Stream::Stderr => eprintln!("{line}"),
            }
        }
    }
}

/// `n` with commas between its thousands.
pub fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (index, digit) in digits.chars().enumerate() {
        if index > 0 && (digits.len() - index).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

/// `n` and `noun`, which is made plural unless `n` is 1.
pub fn count(n: u64, noun: &str) -> String {
    let plural = if n == 1 { "" } else { "s" };
    format!("{} {noun}{plural}", number(n))
}

pub fn time(timestamp: Timestamp) -> String {
    timestamp
        .to_zoned(TimeZone::UTC)
        .strftime("%Y-%m-%d %H:%M:%S")
        .to_string()
}

/// `duration` with tenths of a second, or without them from a minute up.
pub fn elapsed(duration: Duration) -> String {
    let tenths = duration.as_millis() / 100;
    if tenths < 600 {
        format!("{}.{}s", tenths / 10, tenths % 10)
    } else {
        whole_seconds(duration.as_secs())
    }
}

pub fn whole_seconds(secs: u64) -> String {
    let (h, m, s) = (secs / 3_600, secs % 3_600 / 60, secs % 60);
    if h > 0 {
        format!("{h}h{m:02}m{s:02}s")
    } else if m > 0 {
        format!("{m}m{s:02}s")
    } else {
        format!("{s}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counts_are_grouped_and_pluralized() {
        assert_eq!(count(0, "input"), "0 inputs");
        assert_eq!(count(1, "input"), "1 input");
        assert_eq!(count(999, "input"), "999 inputs");
        assert_eq!(count(55_111, "input"), "55,111 inputs");
        assert_eq!(number(1_234_567), "1,234,567");
    }

    #[test]
    fn elapsed_drops_tenths_from_a_minute() {
        assert_eq!(elapsed(Duration::from_millis(949)), "0.9s");
        assert_eq!(elapsed(Duration::from_millis(59_999)), "59.9s");
        assert_eq!(elapsed(Duration::from_secs(125)), "2m05s");
        assert_eq!(elapsed(Duration::from_secs(3_725)), "1h02m05s");
    }
}
