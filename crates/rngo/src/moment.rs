use crate::cel::CelContextExt;
use crate::effect::prototype::Prototype;
use crate::error::{ParseError, ParseErrors};
use cel::{Context, Program, Value};
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp, Zoned};

/// Adds `delta` to `timestamp`, clamping to the earliest or latest representable instant instead of overflowing.
pub(crate) fn offset_timestamp(timestamp: Timestamp, delta: SignedDuration) -> Timestamp {
    timestamp
        .checked_add(delta)
        .unwrap_or(if delta.is_negative() {
            Timestamp::MIN
        } else {
            Timestamp::MAX
        })
}

/// The instant `seconds` and `nanos` after 1970, clamped like [`offset_timestamp`].
fn clamped_timestamp(seconds: i64, nanos: u32) -> Timestamp {
    let delta =
        SignedDuration::from_secs(seconds).saturating_add(SignedDuration::from_nanos(nanos.into()));
    offset_timestamp(Timestamp::UNIX_EPOCH, delta)
}

#[derive(Clone, Debug)]
pub enum Moment {
    Absolute(Timestamp),
    Relative(SignedDuration),
}

impl Moment {
    pub fn parser<'a>() -> MomentParser<'a> {
        MomentParser {
            now: None,
            prototype: None,
        }
    }

    pub fn resolve(self, now: Timestamp) -> Timestamp {
        match self {
            Moment::Absolute(date_time) => date_time,
            Moment::Relative(delta) => offset_timestamp(now, delta),
        }
    }
}

impl From<Timestamp> for Moment {
    fn from(dt: Timestamp) -> Self {
        Moment::Absolute(dt)
    }
}

impl From<SignedDuration> for Moment {
    fn from(delta: SignedDuration) -> Self {
        Moment::Relative(delta)
    }
}

pub struct MomentParser<'a> {
    now: Option<Timestamp>,
    prototype: Option<&'a Prototype>,
}

impl<'a> MomentParser<'a> {
    /// The instant expressions see as `now`; defaults to the current time at each parse.
    pub(crate) fn now(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }

    /// Lets expressions refer to `prototype.start` and `prototype.end`, whichever the prototype has.
    pub(crate) fn prototype(mut self, prototype: &'a Prototype) -> Self {
        self.prototype = Some(prototype);
        self
    }

    /// Parses `expr`: a date, a date and time (in UTC unless it has an offset or a named time zone),
    /// or a CEL expression that gives a time or a duration from now. The moment is relative only for a
    /// duration or an expression that mentions `now`. Errors are at `field_name`.
    pub fn parse(&self, field_name: &str, expr: &str) -> Result<Moment, ParseErrors> {
        let invalid = |message: String| -> ParseErrors {
            ParseError::invalid(message)
                .at([field_name.to_string()])
                .into()
        };
        let invalid_date = |reason: jiff::Error| {
            invalid(format!(
                "\"{expr}\" isn't a valid date: {reason}; {field_name} must be {FORMS}"
            ))
        };

        match parse_date(expr) {
            Some(Ok(timestamp)) => return Ok(Moment::Absolute(timestamp)),
            Some(Err(reason)) => return Err(invalid_date(reason)),
            None => {}
        }

        let now = self.now.unwrap_or_else(Timestamp::now);
        let result = self.evaluate(field_name, expr, now);
        if !matches!(result, Ok((Value::Timestamp(_) | Value::Duration(_), _)))
            && let Some(reason) = mistyped_date(expr)
        {
            return Err(invalid_date(reason));
        }

        let (value, mentions_now) = result.map_err(invalid)?;
        match value {
            Value::Timestamp(dt) => {
                let at = clamped_timestamp(dt.timestamp(), dt.timestamp_subsec_nanos());
                Ok(if mentions_now {
                    Moment::Relative(now.duration_until(at))
                } else {
                    Moment::Absolute(at)
                })
            }
            Value::Duration(d) => Ok(Moment::Relative(SignedDuration::new(
                d.num_seconds(),
                d.subsec_nanos(),
            ))),
            Value::Int(_) | Value::UInt(_) | Value::Float(_) => Err(invalid(format!(
                "{field_name} is a plain number; it must be {FORMS}"
            ))),
            _ => Err(invalid(format!("{field_name} must be {FORMS}"))),
        }
    }

    /// The value of the CEL expression `expr` and whether it mentions `now`, or why it has no value.
    fn evaluate(
        &self,
        field_name: &str,
        expr: &str,
        now: Timestamp,
    ) -> Result<(Value, bool), String> {
        let mut context = Context::default();
        context.with_time().with_now(now);
        if let Some(prototype) = self.prototype {
            context.with_prototype(prototype.start, prototype.end);
        };
        let program = Program::compile(expr)
            .map_err(|e| format!("could not compile {field_name} expression: {e}"))?;
        let value = program
            .execute(&context)
            .map_err(|e| format!("could not execute {field_name} expression: {e}"))?;
        Ok((value, program.references().has_variable("now")))
    }
}

/// What a `start` or `end` can be, for error messages.
const FORMS: &str = "a date such as `2024-01-31`, a date and time such as `2024-01-31T10:00:00Z`, \
                     or an expression that gives a time, such as `now - days(30)`";

/// The instant `text` stands for if it reads as a date or a date and time, or an error if its named
/// time zone can't be used.
fn parse_date(text: &str) -> Option<Result<Timestamp, jiff::Error>> {
    if let Ok(timestamp) = text.parse::<Timestamp>() {
        return Some(Ok(timestamp));
    }
    let civil = text.parse::<DateTime>().ok()?;
    // `DateTime` ignores a named time zone, even one that doesn't exist.
    let zoned = if text.contains('[') {
        text.parse::<Zoned>()
    } else {
        civil.to_zoned(TimeZone::UTC)
    };
    Some(zoned.map(|zoned| zoned.timestamp()))
}

/// Why `text` isn't a date, if it starts like one: with a year and a separator, or eight digits.
fn mistyped_date(text: &str) -> Option<jiff::Error> {
    let digits = text.bytes().take_while(u8::is_ascii_digit).count();
    let separator = matches!(text.as_bytes().get(digits), Some(b'-' | b'/'));
    if !(digits == 4 && separator || digits == 8) {
        return None;
    }
    // `DateTime` rejects any time in UTC, so its reason would be wrong for one.
    if text.contains(['Z', 'z']) {
        text.parse::<Timestamp>().err()
    } else {
        text.parse::<DateTime>().err()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(expr: &str) -> Result<Moment, ParseErrors> {
        Moment::parser().parse("field", expr)
    }

    #[test]
    fn parses_rfc3339() {
        let expected = "2024-03-15T10:30:00Z".parse::<Timestamp>().unwrap();
        let moment = parse("2024-03-15T10:30:00Z").unwrap();
        assert!(matches!(moment, Moment::Absolute(dt) if dt == expected));
    }

    #[test]
    fn parses_date_only() {
        let expected = "2024-03-15T00:00:00Z".parse::<Timestamp>().unwrap();
        let moment = parse("2024-03-15").unwrap();
        assert!(matches!(moment, Moment::Absolute(dt) if dt == expected));
    }

    #[test]
    fn parses_cel_now() {
        // `now` evaluates to the current timestamp, so the delta from now is 0
        let moment = parse("now").unwrap();
        assert!(matches!(moment, Moment::Relative(d) if d.as_secs() == 0));
    }

    #[test]
    fn parses_cel_now_plus_duration() {
        let moment = parse("now + day").unwrap();
        assert!(matches!(moment, Moment::Relative(d) if d.as_secs() == 86_400));
    }

    #[test]
    fn parses_cel_bare_duration() {
        // a bare duration is equivalent to now + that duration
        let moment = parse("day").unwrap();
        assert!(matches!(moment, Moment::Relative(d) if d.as_secs() == 86_400));
    }

    #[test]
    fn parses_cel_now_minus_duration() {
        let moment = parse("now - weeks(2)").unwrap();
        assert!(matches!(moment, Moment::Relative(d) if d.as_secs() == -2 * 604_800));
    }

    #[test]
    fn parses_cel_with_prototype_range() {
        let start_dt = "2024-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let end_dt = "2024-12-31T00:00:00Z".parse::<Timestamp>().unwrap();
        let prototype = Prototype {
            start: Some(start_dt),
            end: Some(end_dt),
            ..Prototype::default()
        };
        let parser = Moment::parser().prototype(&prototype);

        for (expr, expected) in [
            ("prototype.start", start_dt),
            ("prototype.end", end_dt),
            (
                "prototype.end + days(20)",
                end_dt + SignedDuration::from_hours(24 * 20),
            ),
        ] {
            let moment = parser.parse("field", expr).unwrap();
            assert!(
                matches!(moment, Moment::Absolute(at) if at == expected),
                "{expr}: {moment:?}"
            );
        }
    }

    #[test]
    fn a_prototype_with_only_a_start_exposes_only_its_start() {
        let start_dt = "2024-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let prototype = Prototype {
            start: Some(start_dt),
            ..Prototype::default()
        };
        let parser = Moment::parser().prototype(&prototype);

        assert!(parser.parse("field", "prototype.start + days(1)").is_ok());
        assert!(parser.parse("field", "prototype.end").is_err());
    }

    #[test]
    fn error_on_invalid_expression() {
        let errs = parse("???").unwrap_err();
        assert_eq!(errs[0].path(), ["field"]);
        assert!(errs[0].message().contains("field"));
    }

    #[test]
    fn error_on_wrong_type() {
        let errs = parse("true").unwrap_err();
        assert_eq!(errs[0].path(), ["field"]);
        assert!(errs[0].message().contains("field"));
    }

    #[test]
    fn a_time_is_utc_unless_it_has_a_zone() {
        for (text, expected) in [
            ("20240101", "2024-01-01T00:00:00Z"),
            ("2024-01-01 10:00", "2024-01-01T10:00:00Z"),
            ("2024-01-01T10:00", "2024-01-01T10:00:00Z"),
            ("2024-01-01T10:00:00", "2024-01-01T10:00:00Z"),
            ("2024-01-01T10:00:00+02:00", "2024-01-01T08:00:00Z"),
            ("2024-01-01T10:00[America/New_York]", "2024-01-01T15:00:00Z"),
            ("2024-01-01[America/New_York]", "2024-01-01T05:00:00Z"),
            // Clocks skip from 02:00 to 03:00 that day, so this is as long after 02:00.
            ("2024-03-10T02:30[America/New_York]", "2024-03-10T07:30:00Z"),
        ] {
            let expected = expected.parse::<Timestamp>().unwrap();
            let moment = parse(text).unwrap();
            assert!(
                matches!(moment, Moment::Absolute(at) if at == expected),
                "{text}: {moment:?}"
            );
        }
    }

    #[test]
    fn a_mistyped_date_says_what_is_wrong() {
        for (text, reason) in [
            ("2024-13-01", "month"),
            ("20241301", "month"),
            ("2024-02-30", "day"),
            ("2024-1-5", "month"),
            ("2024/01/01", "month"),
            ("2024-01", "month"),
            ("2024-01-01T25:00:00Z", "hour"),
            ("2024-01-01T25:00", "hour"),
            ("2024-01-01 10:00 PM", "PM"),
            ("2024-01-01T10:00:00Z PM", "PM"),
            ("2024-01-01T10:00[Nope/Zone]", "Nope/Zone"),
        ] {
            let errors = parse(text).unwrap_err();
            assert_eq!(errors[0].path(), ["field"]);
            let message = errors[0].message();
            let (start, rest) = message.split_once(": ").unwrap();
            assert_eq!(start, format!("\"{text}\" isn't a valid date"));
            assert!(rest.contains(reason), "{message}");
            assert!(message.ends_with(FORMS), "{message}");
        }
    }

    #[test]
    fn a_plain_number_is_an_error() {
        let start = "2024-01-01T00:00:00Z".parse().unwrap();
        let prototype = Prototype {
            start: Some(start),
            ..Prototype::default()
        };
        let parser = Moment::parser().prototype(&prototype);
        for text in [
            "5",
            "1704067200",
            "1.5",
            "1 + 1",
            "prototype.start.getFullYear()",
        ] {
            let errors = parser.parse("field", text).unwrap_err();
            let expected = format!("field is a plain number; it must be {FORMS}");
            assert_eq!(errors[0].message(), expected, "{text}");
        }
    }

    #[test]
    fn an_expression_without_now_is_exactly_the_time_it_gives() {
        for (expr, expected) in [
            (
                "timestamp(\"2024-01-01T00:00:00Z\")",
                "2024-01-01T00:00:00Z",
            ),
            (
                "timestamp(\"2024-01-01T00:00:00.500Z\") + days(1)",
                "2024-01-02T00:00:00.500Z",
            ),
            (
                "timestamp(\"1969-12-31T23:59:59.250Z\")",
                "1969-12-31T23:59:59.250Z",
            ),
        ] {
            let expected = expected.parse::<Timestamp>().unwrap();
            let moment = parse(expr).unwrap();
            assert!(
                matches!(moment, Moment::Absolute(at) if at == expected),
                "{expr}: {moment:?}"
            );
        }
    }

    #[test]
    fn a_duration_or_an_expression_with_now_is_exactly_relative() {
        for (expr, expected) in [
            ("now", SignedDuration::ZERO),
            ("now - days(30)", SignedDuration::from_hours(-24 * 30)),
            ("days(-30)", SignedDuration::from_hours(-24 * 30)),
            ("duration(\"-1500ms\")", SignedDuration::from_millis(-1500)),
        ] {
            let moment = parse(expr).unwrap();
            assert!(
                matches!(moment, Moment::Relative(delta) if delta == expected),
                "{expr}: {moment:?}"
            );
        }
    }

    #[test]
    fn a_time_too_late_to_represent_is_clamped() {
        let moment = parse("timestamp(\"9999-12-31T23:00:00Z\")").unwrap();
        assert!(matches!(moment, Moment::Absolute(at) if at == Timestamp::MAX));
    }
}
