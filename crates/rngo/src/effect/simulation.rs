use crate::effect::bound::Bound;
use crate::effect::prototype::{Prototype, PrototypeBuilder};
use crate::effect::{Effect, EffectBuilder, EffectContext, Step};
use crate::error::{BuildError, BuildErrors, SimulationKey};
use crate::log::SimpleLog;
use crate::moment::Moment;
use crate::{LogError, LogReader, LogWriter, SimulationError};
use indexmap::IndexMap;
use jiff::{SignedDuration, Timestamp};
use std::sync::Arc;

#[derive(Debug)]
pub struct Simulation {
    effects: Vec<Effect>,
    /// Whether the first effect is the next to fire.
    sorted: bool,
}

impl Simulation {
    pub fn builder() -> SimulationBuilder {
        SimulationBuilder::new()
    }

    /// The earliest start of any effect; `None` if there are no effects.
    pub fn start(&self) -> Option<Timestamp> {
        self.effects.iter().map(|effect| effect.start).min()
    }

    /// The latest end of any effect; `None` if there are no effects or one has no end.
    pub fn end(&self) -> Option<Timestamp> {
        let ends: Option<Vec<_>> = self.effects.iter().map(|effect| effect.end).collect();
        ends?.into_iter().max()
    }

    /// The effects whose outputs the next step may read. When a channel can have several inputs
    /// running at once, pass them to [`Proxy::wait_for_effects`](crate::Proxy::wait_for_effects)
    /// before taking that step, so what it samples doesn't depend on which finished first.
    pub fn next_reads_outputs_of(&mut self) -> &[String] {
        self.sort();
        self.effects
            .first()
            .filter(|effect| effect.next_offset().is_some())
            .map(|effect| effect.reads_outputs_of.as_slice())
            .unwrap_or_default()
    }

    fn sort(&mut self) {
        if !self.sorted {
            self.effects
                .sort_unstable_by_key(|e| e.next_offset().unwrap_or(i64::MAX));
            self.sorted = true;
        }
    }

    /// Records every effect in `log`, including those that turn out to produce no input. Call it
    /// before sending inputs, with the log they're written to.
    pub fn describe_effects(&self, log: &dyn LogWriter) -> Result<(), LogError> {
        for effect in &self.effects {
            log.describe_effect(
                &effect.key,
                &effect.qualified_key,
                effect.channel.as_deref(),
            )?;
        }
        Ok(())
    }
}

/// Yields each effect's steps in time order; an `Err` ends the effect that failed, and callers should stop there.
impl Iterator for Simulation {
    type Item = Result<Step, SimulationError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.sort();
        self.sorted = false;
        self.effects.first_mut()?.next()
    }
}

/// A [`Simulation`] that owns an in-memory log and writes each input it yields to it.
#[derive(Debug)]
pub struct StandaloneSimulation {
    simulation: Simulation,
    log: Arc<SimpleLog>,
}

impl StandaloneSimulation {
    /// The log the inputs are written to, which the simulation's effects read from.
    pub fn log(&self) -> &Arc<SimpleLog> {
        &self.log
    }
}

impl Iterator for StandaloneSimulation {
    type Item = Result<Step, SimulationError>;

    fn next(&mut self) -> Option<Self::Item> {
        let item = self.simulation.next()?;
        if let Ok(Step::Input(input)) = &item {
            self.log.insert_input(input.clone());
        }
        Some(item)
    }
}

#[derive(Debug)]
pub struct SimulationBuilder {
    log_reader: Option<Arc<dyn LogReader>>,
    effect_builders: Vec<EffectBuilder>,
    seed: Option<u64>,
    namespace: Option<String>,
    now: Option<Timestamp>,
    default_prototype: PrototypeBuilder,
    prototypes: IndexMap<String, PrototypeBuilder>,
}

impl SimulationBuilder {
    fn new() -> Self {
        SimulationBuilder {
            log_reader: None,
            effect_builders: vec![],
            seed: None,
            namespace: None,
            now: None,
            default_prototype: PrototypeBuilder::default()
                .start(Moment::Relative(SignedDuration::from_hours(24 * -30)))
                .end(Moment::Relative(SignedDuration::ZERO)),
            prototypes: IndexMap::new(),
        }
    }

    pub fn log_reader<T: LogReader + 'static>(mut self, reader: Arc<T>) -> Self {
        self.log_reader = Some(reader as Arc<dyn LogReader>);
        self
    }

    /// Seeds every random draw, so a run with the same seed, `now` and spec repeats exactly; defaults to 1.
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = Some(seed);
        self
    }

    /// The namespace of every effect's fully qualified key; effects have none without it.
    pub fn namespace(mut self, namespace: impl Into<String>) -> Self {
        self.namespace = Some(namespace.into());
        self
    }

    /// The instant relative bounds are measured from; defaults to the current time at build. Set it to make runs reproducible.
    pub fn now(mut self, now: Timestamp) -> Self {
        self.now = Some(now);
        self
    }

    /// Sets the default prototype's start; defaults to 30 days before now.
    pub fn start(mut self, start: impl Into<Bound>) -> Self {
        self.default_prototype = self.default_prototype.start(start);
        self
    }

    /// Sets the default prototype's end; defaults to now.
    pub fn end(mut self, end: impl Into<Bound>) -> Self {
        self.default_prototype = self.default_prototype.end(end);
        self
    }

    /// Defines a named prototype; `f` configures its builder.
    pub fn prototype(
        mut self,
        name: impl Into<String>,
        f: impl FnOnce(PrototypeBuilder) -> PrototypeBuilder,
    ) -> Self {
        let name = name.into();
        self.prototypes.insert(
            name.clone(),
            f(PrototypeBuilder::default().name(name.clone())),
        );
        self
    }

    /// Adds an effect; `f` configures its builder.
    pub fn effect(
        mut self,
        key: impl Into<String>,
        f: impl FnOnce(EffectBuilder) -> EffectBuilder,
    ) -> Self {
        self.effect_builders.push(f(Effect::builder(key)));
        self
    }

    /// Builds a [`StandaloneSimulation`] over a new in-memory log, replacing any log reader set.
    pub fn standalone(self) -> Result<StandaloneSimulation, BuildErrors> {
        let log = Arc::new(SimpleLog::new());
        let simulation = self.log_reader(log.clone()).build()?;
        Ok(StandaloneSimulation { simulation, log })
    }

    pub fn build(self) -> Result<Simulation, BuildErrors> {
        let mut errors = vec![];

        let Some(log_reader) = self.log_reader else {
            errors.push(BuildError::simulation(
                SimulationKey::LogReader,
                "log_reader was not set",
            ));
            return Err(errors.into());
        };

        let now = self.now.unwrap_or_else(Timestamp::now);
        let default_prototype = match self.default_prototype.clone().now(now).build() {
            Ok(prototype) => prototype,
            Err(e) => {
                errors.extend(e);
                return Err(errors.into());
            }
        };
        let (Some(start), Some(_)) = (default_prototype.start, default_prototype.end) else {
            errors.push(BuildError::simulation(
                SimulationKey::Start,
                "the simulation must have a start and an end",
            ));
            return Err(errors.into());
        };

        let mut prototypes = IndexMap::new();
        for (name, builder) in &self.prototypes {
            match builder
                .clone()
                .now(now)
                .prototype(&default_prototype)
                .build()
            {
                Ok(prototype) => {
                    prototypes.insert(name.clone(), prototype);
                }
                Err(e) => errors.extend(e),
            }
        }
        if !errors.is_empty() {
            return Err(errors.into());
        }

        let empty_prototype = Prototype::default();

        let mut effects = vec![];
        for effect_builder in self.effect_builders {
            let prototype = match effect_builder.prototype_key.as_deref() {
                Some(key) => prototypes.get(key).unwrap_or(&empty_prototype),
                None => &default_prototype,
            };
            let context = EffectContext {
                now,
                seed: self.seed.unwrap_or(1),
                namespace: self.namespace.as_deref(),
                prototype,
                log_reader: log_reader.clone(),
            };

            match effect_builder.build(context) {
                Ok(effect) => effects.push(effect),
                Err(e) => errors.extend(e),
            }
        }

        let origin = effects
            .iter()
            .map(|effect| effect.start)
            .fold(start, Ord::min);
        for effect in &mut effects {
            if let Err(e) = effect.set_origin(origin) {
                errors.extend(e);
            }
        }

        if errors.is_empty() {
            Ok(Simulation {
                effects,
                sorted: false,
            })
        } else {
            Err(errors.into())
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::effect::generator::{
        Generator, GeneratorBuildVisitor, GeneratorBuilder, GeneratorContext, GeneratorMetadata,
        GeneratorResult,
    };
    use crate::error::{BuildError, BuildErrors};

    #[derive(Debug, Default)]
    struct AlternatingGenerator {
        calls: u32,
    }

    impl Generator for AlternatingGenerator {
        fn next(&mut self, _context: &GeneratorContext) -> GeneratorResult {
            self.calls += 1;
            if self.calls % 2 == 1 {
                GeneratorResult {
                    value: Some(serde_json::Value::Null),
                    metadata: vec![],
                    references: vec![],
                }
            } else {
                GeneratorResult {
                    value: None,
                    metadata: vec![GeneratorMetadata {
                        kind: "error".into(),
                        attribute: None,
                        data: Some(serde_json::json!({ "message": "boom" })),
                    }],
                    references: vec![],
                }
            }
        }
    }

    #[derive(Debug)]
    struct AlternatingGeneratorBuilder;

    impl GeneratorBuilder for AlternatingGeneratorBuilder {
        fn build(
            self: Box<Self>,
            _visitor: GeneratorBuildVisitor,
        ) -> Result<Box<dyn Generator>, BuildErrors> {
            Ok(Box::new(AlternatingGenerator::default()))
        }
    }

    #[test]
    fn start_and_end_span_every_effects_window() {
        use std::sync::Arc;

        let at = |s: &str| s.parse::<jiff::Timestamp>().unwrap();
        let builder = |limited: bool| {
            let builder = super::Simulation::builder()
                .prototype("past", |p| {
                    p.start(at("2024-01-01T00:00:00Z"))
                        .end(at("2024-01-05T00:00:00Z"))
                })
                .prototype("future", |p| {
                    p.start(at("2024-01-04T00:00:00Z"))
                        .end(at("2024-01-09T00:00:00Z"))
                })
                .effect("a", |e| {
                    e.prototype_key("future")
                        .generator(AlternatingGeneratorBuilder)
                })
                .effect("b", |e| {
                    e.prototype_key("past")
                        .generator(AlternatingGeneratorBuilder)
                })
                .log_reader(Arc::new(crate::SimpleLog::new()));
            if limited {
                builder
                    .prototype("limited", |p| p.start(at("2024-01-02T00:00:00Z")).limit(1))
                    .effect("c", |e| {
                        e.prototype_key("limited")
                            .generator(AlternatingGeneratorBuilder)
                    })
            } else {
                builder
            }
        };

        let simulation = builder(false).build().unwrap();
        assert_eq!(simulation.start(), Some(at("2024-01-01T00:00:00Z")));
        assert_eq!(simulation.end(), Some(at("2024-01-09T00:00:00Z")));

        let simulation = builder(true).build().unwrap();
        assert_eq!(simulation.end(), None);

        let empty = super::Simulation::builder()
            .log_reader(Arc::new(crate::SimpleLog::new()))
            .build()
            .unwrap();
        assert_eq!((empty.start(), empty.end()), (None, None));
    }

    #[test]
    fn build_without_a_log_reader_is_an_error() {
        let errors = super::Simulation::builder().build().unwrap_err();

        assert!(matches!(
            errors.as_slice(),
            [BuildError::Simulation {
                key: crate::SimulationKey::LogReader,
                ..
            }]
        ));
    }

    #[test]
    fn standalone_logs_inputs_so_later_effects_can_read_them() {
        use crate::LogReader;

        let simulation_builder = super::Simulation::builder()
            .effect("upstream", |e| {
                e.trigger_hertz(1.0)
                    .limit(3)
                    .generator(AlternatingGeneratorBuilder)
            })
            .effect("downstream", |e| {
                e.trigger_effect("upstream")
                    .generator(AlternatingGeneratorBuilder)
            });

        let mut simulation = simulation_builder.standalone().unwrap();
        let yielded = simulation.by_ref().flatten().count();

        assert!(yielded > 0);
        assert!(simulation.log().last().is_some());
    }

    #[test]
    fn skipped_upstream_attempts_trigger_nothing() {
        use crate::Step;
        use crate::build::constant;

        let simulation = super::Simulation::builder()
            .effect("upstream", |e| {
                e.trigger_hertz(1.0)
                    .limit(4)
                    .generator(AlternatingGeneratorBuilder)
            })
            .effect("downstream", |e| {
                e.trigger_effect("upstream").generator(constant().value(1))
            })
            .standalone()
            .unwrap();
        let steps: Vec<_> = simulation.map(Result::unwrap).collect();
        let count = |f: &dyn Fn(&Step) -> bool| steps.iter().filter(|s| f(s)).count();

        let upstream_inputs = count(&|s| matches!(s, Step::Input(i) if i.effect == "upstream"));
        let upstream_skips = count(&|s| matches!(s, Step::Skipped(i) if i.effect == "upstream"));
        let downstream_inputs = count(&|s| matches!(s, Step::Input(i) if i.effect == "downstream"));

        assert_eq!(upstream_inputs, 4);
        assert!(upstream_skips > 0);
        assert_eq!(downstream_inputs, upstream_inputs);
    }
}
