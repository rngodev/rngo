use crate::generator::OutputParse;
use crate::log::pool::InputPool;
use crate::log::{
    ExecRun, InputFilter, LogReader, LogWriter, Metadata, output_pool_key, readable,
    unparsed_output,
};
use crate::{EffectKey, Input, LogError, Output, Rng};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

/// An in-memory log; it can't run SQL queries.
#[derive(Debug, Default)]
pub struct SimpleLog {
    state: Mutex<State>,
}

#[derive(Debug, Default)]
struct State {
    inputs: Vec<Arc<Input>>,
    outputs: Vec<Output>,
    metadata: Vec<Metadata>,
    pool: InputPool<Arc<Input>>,
    /// For each effect, the parses its output pools are tracked for.
    output_parses: HashMap<String, Vec<OutputParse>>,
    /// Inputs that failed to run, whose outputs no output pool takes.
    failed: HashSet<u64>,
}

impl State {
    fn insert_input(&mut self, input: Input) {
        let input = Arc::new(input);
        self.pool.push(&input.effect, input.clone());
        self.inputs.push(input);
    }

    /// The input pool, with `effect` tracked.
    fn pool(&mut self, effect: &str) -> &mut InputPool<Arc<Input>> {
        if !self.pool.is_tracked(effect) {
            let items = self
                .inputs
                .iter()
                .filter(|input| input.effect == effect)
                .cloned()
                .collect();
            self.pool.track(effect, items);
        }
        &mut self.pool
    }

    /// The input pool, with `effect`'s inputs that pass `filter` tracked.
    fn filtered_pool(&mut self, effect: &str, filter: &InputFilter) -> &mut InputPool<Arc<Input>> {
        match filter.output {
            None => self.pool(effect),
            Some(parse) => self.output_pool(effect, parse),
        }
    }

    /// The input pool, with `effect`'s inputs that have an output `parse` can read tracked.
    fn output_pool(&mut self, effect: &str, parse: OutputParse) -> &mut InputPool<Arc<Input>> {
        let key = output_pool_key(effect, parse);
        if !self.pool.is_tracked(&key) {
            let mut items: Vec<Arc<Input>> = vec![];
            let mut unparsed = vec![];
            for (index, output) in self.outputs.iter().enumerate() {
                let Some(input) = output.input_id.and_then(|id| self.input(id)) else {
                    continue;
                };
                if input.effect != effect || self.failed.contains(&input.id) {
                    continue;
                }
                match readable(output, parse) {
                    Ok(true) if items.last().is_none_or(|last| last.id < input.id) => {
                        items.push(input)
                    }
                    Err(error) => unparsed.push(unparsed_output(
                        effect,
                        parse,
                        input.id,
                        index as u64 + 1,
                        error,
                    )),
                    _ => {}
                }
            }
            self.metadata.extend(unparsed);
            self.pool.track(&key, items);
            self.output_parses
                .entry(effect.to_string())
                .or_default()
                .push(parse);
        }
        &mut self.pool
    }

    fn input(&self, id: u64) -> Option<Arc<Input>> {
        self.inputs
            .iter()
            .rev()
            .find(|input| input.id == id)
            .cloned()
    }

    fn insert_output(&mut self, output: Output) {
        let input = output.input_id.and_then(|id| self.input(id));
        let parses = input
            .as_ref()
            .filter(|input| !self.failed.contains(&input.id))
            .and_then(|input| self.output_parses.get(&input.effect))
            .cloned()
            .unwrap_or_default();
        let readable: Vec<_> = parses
            .into_iter()
            .map(|parse| (parse, readable(&output, parse)))
            .collect();
        self.outputs.push(output);

        let Some(input) = input else {
            return;
        };
        let output_id = self.outputs.len() as u64;
        for (parse, readable) in readable {
            match readable {
                Ok(true) => {
                    let key = output_pool_key(&input.effect, parse);
                    if self.pool.last(&key).is_none_or(|last| last.id < input.id) {
                        self.pool.push(&key, input.clone());
                    }
                }
                Ok(false) => {}
                Err(error) => self.metadata.push(unparsed_output(
                    &input.effect,
                    parse,
                    input.id,
                    output_id,
                    error,
                )),
            }
        }
    }
}

impl SimpleLog {
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn insert_input(&self, input: Input) {
        self.state().insert_input(input);
    }
}

impl LogReader for SimpleLog {
    fn last(&self) -> Option<Arc<Input>> {
        self.state().inputs.last().cloned()
    }

    fn next_for_effect(&self, key: &str, after_id: u64) -> Option<Arc<Input>> {
        self.state()
            .pool(key)
            .first_after(key, |input| input.id > after_id)
    }

    fn random_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        self.state()
            .filtered_pool(key, filter)
            .random(&filter.pool_key(key), rng)
    }

    fn unique_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        cursor: &str,
        rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        self.state()
            .filtered_pool(key, filter)
            .take(&filter.pool_key(key), cursor, rng)
    }

    fn outputs_for_input(&self, input_id: u64) -> Vec<Output> {
        self.state()
            .outputs
            .iter()
            .filter(|output| output.input_id == Some(input_id))
            .cloned()
            .collect()
    }

    fn query(&self, _query: &str) -> Result<serde_json::Value, LogError> {
        Err(LogError::Unsupported)
    }
}

impl LogWriter for SimpleLog {
    fn push_input(&self, input: Input) -> Result<(), LogError> {
        self.insert_input(input);
        Ok(())
    }

    fn push_output(&self, output: Output) -> Result<(), LogError> {
        self.state().insert_output(output);
        Ok(())
    }

    fn push_metadata(&self, metadata: Metadata) -> Result<(), LogError> {
        self.state().metadata.push(metadata);
        Ok(())
    }

    fn push_exec(&self, exec: ExecRun) -> Result<(), LogError> {
        if exec.failed() {
            self.state().failed.insert(exec.input_id);
        }
        Ok(())
    }

    fn describe_channel(&self, _name: &str, _kind: &str) -> Result<(), LogError> {
        Ok(())
    }

    fn describe_effect(
        &self,
        _name: &str,
        _key: &EffectKey,
        _channel: Option<&str>,
    ) -> Result<(), LogError> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use jiff::Timestamp;

    fn rng(seed: u64) -> Rng {
        Rng::from_seed(&format!("{seed}-log"))
    }

    /// Builds a `SimpleLog`, populates it with ten inputs on effect "a", then draws
    /// `random_for_effect` `draws` times under an rng seeded from `seed`, returning the sampled
    /// ids.
    fn sampled_ids(seed: u64, draws: usize) -> Vec<u64> {
        let log = SimpleLog::new();
        let mut rng = rng(seed);

        for i in 1..=10u64 {
            log.push_input(Input {
                channel: None,
                references: vec![],
                triggered_by: None,
                id: i,
                effect: "a".to_string(),
                key: crate::EffectKey::parse("a"),
                timestamp: Timestamp::now(),
                data: serde_json::json!(i),
                metadata: vec![],
            })
            .unwrap();
        }

        (0..draws)
            .map(|_| {
                log.random_for_effect("a", &InputFilter::new(), &mut rng)
                    .unwrap()
                    .id
            })
            .collect()
    }

    #[test]
    fn random_for_effect_is_deterministic_for_a_fixed_seed() {
        assert_eq!(sampled_ids(42, 5), sampled_ids(42, 5));
    }

    #[test]
    fn random_for_effect_differs_across_seeds() {
        assert_ne!(sampled_ids(1, 5), sampled_ids(2, 5));
    }

    #[test]
    fn random_for_effect_returns_none_when_no_matching_effect() {
        let log = SimpleLog::new();
        let mut rng = rng(1);

        assert!(
            log.random_for_effect("nonexistent", &InputFilter::new(), &mut rng)
                .is_none()
        );
    }

    fn push_inputs(log: &SimpleLog, effect: &str, count: u64) {
        for i in 1..=count {
            log.push_input(Input {
                channel: None,
                references: vec![],
                triggered_by: None,
                id: i,
                effect: effect.to_string(),
                key: crate::EffectKey::parse(effect),
                timestamp: Timestamp::now(),
                data: serde_json::json!(i),
                metadata: vec![],
            })
            .unwrap();
        }
    }

    #[test]
    fn unique_cursor_never_repeats_and_exhausts() {
        let log = SimpleLog::new();
        push_inputs(&log, "a", 5);
        let mut rng = rng(1);

        let mut seen = std::collections::HashSet::new();
        for _ in 0..5 {
            let sampled = log
                .unique_for_effect("a", &InputFilter::new(), "cursor", &mut rng)
                .unwrap();
            assert!(
                seen.insert(sampled.id),
                "id {} returned more than once",
                sampled.id
            );
        }

        assert!(
            log.unique_for_effect("a", &InputFilter::new(), "cursor", &mut rng)
                .is_none()
        );
    }

    #[test]
    fn unique_cursor_is_deterministic_for_a_fixed_seed() {
        fn draw_all(seed: u64) -> Vec<u64> {
            let log = SimpleLog::new();
            push_inputs(&log, "a", 10);
            let mut rng = rng(seed);

            std::iter::from_fn(|| {
                log.unique_for_effect("a", &InputFilter::new(), "cursor", &mut rng)
                    .map(|e| e.id)
            })
            .collect()
        }

        assert_eq!(draw_all(42), draw_all(42));
    }

    #[test]
    fn unique_cursor_state_is_independent_per_cursor() {
        let log = SimpleLog::new();
        push_inputs(&log, "a", 1);
        let mut rng = rng(1);

        assert_eq!(
            log.unique_for_effect("a", &InputFilter::new(), "cursor-a", &mut rng)
                .unwrap()
                .id,
            1
        );
        // A second, independent cursor over the same effect can still draw the same input.
        assert_eq!(
            log.unique_for_effect("a", &InputFilter::new(), "cursor-b", &mut rng)
                .unwrap()
                .id,
            1
        );
    }

    #[test]
    fn reflects_inputs_pushed_after_construction() {
        let log = SimpleLog::new();

        assert!(log.last().is_none());

        push_inputs(&log, "a", 1);

        assert_eq!(log.last().unwrap().id, 1);
    }

    #[test]
    fn next_for_effect_returns_the_earliest_matching_input_after_the_id() {
        let log = SimpleLog::new();

        for (i, effect) in [(1, "a"), (2, "b"), (3, "a")] {
            log.push_input(Input {
                channel: None,
                references: vec![],
                triggered_by: None,
                id: i,
                effect: effect.to_string(),
                key: crate::EffectKey::parse(effect),
                timestamp: Timestamp::now(),
                data: serde_json::json!(i),
                metadata: vec![],
            })
            .unwrap();
        }

        assert_eq!(log.next_for_effect("a", 0).unwrap().id, 1);
        assert_eq!(log.next_for_effect("a", 1).unwrap().id, 3);
        assert!(log.next_for_effect("a", 3).is_none());
        assert_eq!(log.next_for_effect("b", 0).unwrap().id, 2);
        assert!(log.next_for_effect("c", 0).is_none());
    }
}
