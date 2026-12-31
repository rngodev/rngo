use crate::cel::{CelContextExt, FloatExpression};
use crate::error::BuildErrors;
use crate::{BuildError, EffectPart, SimulationError};
use cel::{Context, Value};
use rand::RngExt;
use rand_pcg::Pcg32;
use rand_seeder::Seeder;

/// How long a clock with no end waits for its next event before it ends: 10 years, in milliseconds.
const LONGEST_WAIT: f64 = 10.0 * 365.0 * 86_400_000.0;

/// Poisson event clock yielding offsets in milliseconds since simulation start. It reads its rate
/// repeatedly while it waits for the next event, so it follows a rate that changes, and ends at its
/// end.
#[derive(Debug)]
pub(super) struct Clock {
    key: String,
    rng: Pcg32,
    rate_function: RateFunction,
    start: i64,
    end: Option<i64>,
    last: i64,
}

impl Clock {
    pub(super) fn builder() -> ClockBuilder {
        ClockBuilder::new()
    }

    /// The offset most recently yielded, or the start offset before the first. After an error, the
    /// offset it happened at.
    pub(super) fn last(&self) -> i64 {
        self.last
    }

    /// How long to use the rate read at `offset` for before reading it again, in milliseconds: 1%
    /// of the time since the start, from 1 second to 10 minutes. It doesn't depend on the end, so
    /// moving the end doesn't change the events before it.
    fn step(&self, offset: f64) -> f64 {
        ((offset - self.start as f64) / 100.0).clamp(1_000.0, 600_000.0)
    }

    /// The milliseconds from the last event to the next, given the events `due` until then at a
    /// constant rate of 1; `None` if the clock ends first.
    fn wait(&mut self, mut due: f64) -> Result<Option<f64>, String> {
        if let RateFunction::Fixed(rate) = self.rate_function {
            return Ok(Some(due / rate * 1000.0));
        }
        let mut waited = 0.0;
        loop {
            let offset = self.last as f64 + waited;
            let ended = match self.end {
                Some(end) => offset > end as f64,
                None => waited > LONGEST_WAIT,
            };
            if ended {
                return Ok(None);
            }
            let rate = self
                .rate_function
                .offset_rate(offset / 1000.0)
                .and_then(|rate| check_rate(rate).map(|()| rate))
                .inspect_err(|_| self.last = offset as i64)?;
            let step = self.step(offset);
            let remaining = due / rate * 1000.0;
            if remaining <= step {
                return Ok(Some(waited + remaining));
            }
            due -= rate * step / 1000.0;
            waited += step;
        }
    }
}

impl Iterator for Clock {
    type Item = Result<i64, SimulationError>;

    fn next(&mut self) -> Option<Self::Item> {
        let u: f64 = self.rng.random();
        match self.wait(-u.ln()) {
            Ok(wait) => {
                let wait = wait?.round();
                if !wait.is_finite() {
                    return None;
                }
                self.last = self.last.checked_add(wait as i64)?;
                Some(Ok(self.last))
            }
            Err(message) => Some(Err(SimulationError::new(
                &self.key,
                EffectPart::Trigger,
                message,
            ))),
        }
    }
}

fn check_rate(rate: f64) -> Result<(), String> {
    if !rate.is_finite() {
        Err(format!("rate must be a finite number, got {rate}"))
    } else if rate < 0.0 {
        Err(format!("rate must be a non-negative number, got {rate}"))
    } else {
        Ok(())
    }
}

pub(super) struct ClockBuilder {
    key: String,
    seed: u64,
    rate: ClockRate,
    start_offset: i64,
    end_offset: Option<i64>,
}

enum ClockRate {
    Hertz(f64),
    Expression(String),
}

impl ClockBuilder {
    pub(super) fn new() -> Self {
        ClockBuilder {
            key: String::new(),
            seed: 1,
            rate: ClockRate::Expression("hz(1, day)".into()),
            start_offset: 0,
            end_offset: None,
        }
    }

    pub(super) fn key(mut self, key: String) -> Self {
        self.key = key;
        self
    }

    pub(super) fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    pub(super) fn hertz(mut self, hertz: f64) -> Self {
        self.rate = ClockRate::Hertz(hertz);
        self
    }

    pub(super) fn expression(mut self, expression: String) -> Self {
        self.rate = ClockRate::Expression(expression);
        self
    }

    /// Sets the clock's starting offset in milliseconds since simulation start.
    pub(super) fn start_offset(mut self, offset: i64) -> Self {
        self.start_offset = offset;
        self
    }

    /// Sets the last offset, in milliseconds since simulation start, that the clock follows its rate to.
    pub(super) fn end_offset(mut self, offset: Option<i64>) -> Self {
        self.end_offset = offset;
        self
    }

    pub(super) fn build(self) -> Result<Clock, BuildErrors> {
        let rng: Pcg32 = Seeder::from(&format!("{}-{}", self.seed, self.key)).into_rng();

        let rate_function = match self.rate {
            ClockRate::Hertz(hertz) => RateFunction::Fixed(hertz),
            ClockRate::Expression(source) => {
                let expression = FloatExpression::compile(&source).map_err(|e| {
                    vec![BuildError::effect(
                        self.key.clone(),
                        EffectPart::Trigger,
                        format!(
                            "could not compile expression: {}",
                            e.errors
                                .into_iter()
                                .map(|e| e.msg)
                                .collect::<Vec<_>>()
                                .join(",")
                        ),
                    )]
                })?;

                let mut context = Context::default();
                context.with_time().with_hertz().with_float_arithmetic();

                if expression.has_variable("offset") {
                    let _ = context.add_variable("offset", 0.0);

                    expression.execute(&context).map_err(|e| {
                        vec![BuildError::effect(
                            self.key.clone(),
                            EffectPart::Trigger,
                            format!("could not execute expression: {e}"),
                        )]
                    })?;

                    RateFunction::Dynamic {
                        expression,
                        context,
                    }
                } else {
                    let value = expression.execute(&context).map_err(|e| {
                        vec![BuildError::effect(
                            self.key.clone(),
                            EffectPart::Trigger,
                            format!("could not execute expression: {e}"),
                        )]
                    })?;

                    let static_rate = match value {
                        Value::Int(i) => Some(i as f64),
                        Value::UInt(ui) => Some(ui as f64),
                        Value::Float(f) => Some(f),
                        _ => None,
                    };

                    match static_rate {
                        Some(rate) => RateFunction::Fixed(rate),
                        None => {
                            return Err(BuildError::effect(
                                self.key,
                                EffectPart::Trigger,
                                format!("rate expression non-numeric: {source}"),
                            )
                            .into());
                        }
                    }
                }
            }
        };

        if let RateFunction::Fixed(rate) = rate_function
            && let Err(message) = check_rate(rate)
        {
            return Err(BuildError::effect(self.key, EffectPart::Trigger, message).into());
        }

        Ok(Clock {
            key: self.key,
            rng,
            rate_function,
            start: self.start_offset,
            end: self.end_offset,
            last: self.start_offset,
        })
    }
}

enum RateFunction {
    Fixed(f64),
    Dynamic {
        expression: FloatExpression,
        context: Context<'static>,
    },
}

impl std::fmt::Debug for RateFunction {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RateFunction::Fixed(rate) => f.debug_tuple("Fixed").field(rate).finish(),
            RateFunction::Dynamic { .. } => f.debug_struct("Dynamic").finish_non_exhaustive(),
        }
    }
}

impl RateFunction {
    /// The rate in hertz at `offset` seconds since simulation start, or why the expression couldn't produce one.
    fn offset_rate(&mut self, offset: f64) -> Result<f64, String> {
        match self {
            RateFunction::Fixed(rate) => Ok(*rate),
            RateFunction::Dynamic {
                expression,
                context,
            } => {
                context.with_offset(offset);
                match expression.execute(context) {
                    Ok(Value::Float(num)) => Ok(num),
                    Ok(Value::Int(num)) => Ok(num as f64),
                    Ok(Value::UInt(num)) => Ok(num as f64),
                    Ok(value) => Err(format!(
                        "rate expression must return a number at offset {offset}s, got {value:?}"
                    )),
                    Err(e) => Err(format!(
                        "could not execute rate expression at offset {offset}s: {e}"
                    )),
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn events_in_first_seconds(hertz: f64, seconds: i64) -> usize {
        let clock = Clock::builder()
            .key("c".into())
            .hertz(hertz)
            .build()
            .unwrap();
        clock
            .map(Result::unwrap)
            .take_while(|&offset| offset <= seconds * 1000)
            .count()
    }

    #[test]
    fn fixed_clock_yields_requested_rate_above_one_hertz() {
        let seconds = 1000;
        let count = events_in_first_seconds(10.0, seconds) as f64;
        let expected = 10.0 * seconds as f64;
        assert!(
            (count - expected).abs() < expected * 0.05,
            "expected about {expected} events, got {count}"
        );
    }

    #[test]
    fn offsets_are_non_decreasing_milliseconds() {
        let clock = Clock::builder()
            .key("c".into())
            .hertz(10.0)
            .build()
            .unwrap();
        let offsets: Vec<i64> = clock.take(1000).map(Result::unwrap).collect();
        assert!(offsets.windows(2).all(|w| w[0] <= w[1]));
        assert!(offsets.iter().any(|o| o % 1000 != 0));
    }

    fn expression_clock(expression: &str) -> Clock {
        Clock::builder()
            .key("c".into())
            .expression(expression.into())
            .build()
            .unwrap()
    }

    #[test]
    fn non_numeric_rate_later_in_the_run_is_an_error() {
        let mut clock = expression_clock("offset > 0.0 ? 'oops' : 1.0");
        assert!(clock.next().unwrap().is_ok());
        let error = clock.next().unwrap().unwrap_err();
        assert!(matches!(error.key(), EffectPart::Trigger));
        assert!(error.message().contains("must return a number"));
    }

    #[test]
    fn negative_rate_later_in_the_run_is_an_error() {
        let mut clock = expression_clock("offset > 0.0 ? -1.0 : 1.0");
        assert!(clock.next().unwrap().is_ok());
        assert!(clock.next().unwrap().is_err());
    }

    #[test]
    fn an_error_is_at_the_offset_it_happened() {
        let mut clock = expression_clock("offset < 3600 ? 0 : -1");
        assert!(clock.next().unwrap().is_err());
        assert!((3_600_000..3_700_000).contains(&clock.last));
    }

    #[test]
    fn a_zero_rate_ends_a_clock_with_no_end_after_ten_years() {
        let mut clock = expression_clock("offset > 0.0 ? 0.0 : 1.0");
        assert!(clock.next().unwrap().is_ok());
        assert!(clock.next().is_none());

        let nine_years = 9 * 365 * 86_400;
        let mut clock = expression_clock(&format!("offset < {nine_years} ? 0 : 1"));
        assert!(clock.next().unwrap().unwrap() >= nine_years * 1000);
    }

    #[test]
    fn a_fixed_rate_of_zero_ends_the_clock() {
        assert!(expression_clock("0").next().is_none());
    }

    const TWO_DAYS: i64 = 2 * 86_400_000;

    fn offsets(expression: &str, seed: u64, start: i64, end: i64) -> Vec<i64> {
        Clock::builder()
            .key("c".into())
            .seed(seed)
            .expression(expression.into())
            .start_offset(start)
            .end_offset(Some(end))
            .build()
            .unwrap()
            .map(Result::unwrap)
            .take_while(|&offset| offset <= end)
            .collect()
    }

    #[test]
    fn a_clock_follows_its_rate_whatever_the_seed() {
        for (expression, expected) in [
            ("hz(10, hour) * offset / 86400", 480.0),
            ("hz(10, hour) * (0.001 + offset / 86400)", 480.0),
            ("offset < 3600 ? 0 : hz(10, hour)", 470.0),
            ("int(offset / 3600) % 2 == 0 ? 0 : hz(10, hour)", 240.0),
            ("hz(10, hour) * (2 - offset / 86400)", 480.0),
        ] {
            let counts: Vec<f64> = (0..50)
                .map(|seed| offsets(expression, seed, 0, TWO_DAYS).len() as f64)
                .collect();
            let mean = counts.iter().sum::<f64>() / counts.len() as f64;
            assert!(
                (mean - expected).abs() < expected * 0.05,
                "{expression}: expected about {expected} on average, got {mean}"
            );
            for count in counts {
                assert!(
                    (count - expected).abs() < expected * 0.35,
                    "{expression}: expected about {expected}, got {count}"
                );
            }
        }
    }

    #[test]
    fn a_clock_does_not_fire_while_its_rate_is_zero() {
        let hour = 3_600_000;
        for offset in offsets("offset < 3600 ? 0 : hz(10, hour)", 1, 0, TWO_DAYS) {
            assert!(offset >= hour);
        }
    }

    #[test]
    fn moving_the_end_does_not_change_earlier_offsets() {
        let expression = "hz(10, hour) * offset / 86400";
        let short = offsets(expression, 1, 0, TWO_DAYS);
        let long = offsets(expression, 1, 0, 2 * TWO_DAYS);
        assert_eq!(short, long[..short.len()]);
        assert!(long[short.len()] > TWO_DAYS);
    }

    #[test]
    fn a_clock_that_starts_late_follows_the_rate_from_there() {
        let offsets = offsets("hz(10, hour) * offset / 86400", 1, TWO_DAYS / 2, TWO_DAYS);
        assert!(offsets[0] >= TWO_DAYS / 2);
        assert!((250..470).contains(&offsets.len()), "{}", offsets.len());
    }

    #[test]
    fn whole_numbers_and_decimals_give_the_same_offsets() {
        for (whole, decimal) in [
            ("hz(3, hour) * 2", "hz(3, hour) * 2.0"),
            (
                "hz(3, hour) * (1 + offset / 86400)",
                "hz(3, hour) * (1.0 + offset / 86400.0)",
            ),
        ] {
            let offsets = |expression| {
                expression_clock(expression)
                    .take(100)
                    .map(Result::unwrap)
                    .collect::<Vec<_>>()
            };
            assert_eq!(offsets(whole), offsets(decimal));
        }
    }

    #[test]
    fn a_rate_that_is_not_finite_is_an_error() {
        let error = Clock::builder()
            .key("c".into())
            .expression("1 / 0".into())
            .build()
            .unwrap_err();
        assert!(error.to_string().contains("finite number, got inf"));

        let mut clock = expression_clock("offset > 0 ? 1 / 0 : 1");
        assert!(clock.next().unwrap().is_ok());
        let error = clock.next().unwrap().unwrap_err();
        assert!(error.message().contains("finite number, got inf"));
    }

    #[test]
    fn negative_fixed_rate_is_a_build_error() {
        assert!(
            Clock::builder()
                .key("c".into())
                .hertz(-1.0)
                .build()
                .is_err()
        );
    }
}
