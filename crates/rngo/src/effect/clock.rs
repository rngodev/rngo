use crate::cel::{CelContextExt, FloatExpression};
use crate::error::BuildErrors;
use crate::{BuildError, EffectPart, SimulationError};
use cel::{Context, Value};
use rand::RngExt;
use rand_pcg::Pcg32;
use rand_seeder::Seeder;

/// Poisson event clock yielding offsets in milliseconds since simulation start; it ends when the rate drops to zero.
#[derive(Debug)]
pub(super) struct Clock {
    key: String,
    rng: Pcg32,
    rate_function: RateFunction,
    last: i64,
}

impl Clock {
    pub(super) fn builder() -> ClockBuilder {
        ClockBuilder::new()
    }

    /// The offset most recently yielded, or the start offset before the first.
    pub(super) fn last(&self) -> i64 {
        self.last
    }
}

impl Iterator for Clock {
    type Item = Result<i64, SimulationError>;

    fn next(&mut self) -> Option<Self::Item> {
        let u: f64 = self.rng.random();
        let rate = match self.rate_function.offset_rate(self.last as f64 / 1000.0) {
            Ok(rate) => rate,
            Err(message) => {
                return Some(Err(SimulationError::new(
                    &self.key,
                    EffectPart::Trigger,
                    message,
                )));
            }
        };
        if let Err(message) = check_rate(rate) {
            return Some(Err(SimulationError::new(
                &self.key,
                EffectPart::Trigger,
                message,
            )));
        }
        let interval = (-u.ln() / rate * 1000.0).round();
        if !interval.is_finite() {
            return None;
        }
        self.last = self.last.checked_add(interval as i64)?;
        Some(Ok(self.last))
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
    fn zero_rate_ends_the_clock() {
        let mut clock = expression_clock("offset > 0.0 ? 0.0 : 1.0");
        assert!(clock.next().unwrap().is_ok());
        assert!(clock.next().is_none());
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
