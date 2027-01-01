use rngo::channel::{
    Channel, ChannelBuildContext, ChannelBuilder, ChannelOutput, Job, JobResult, SendContext,
};
use rngo::{
    BuildErrors, ChannelError, Dialect, Input, Level, LogReader, LogWriter, Output, Proxy,
    SimpleLog, SqliteLog, Step, StopHandle,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::hash::{BuildHasher, RandomState};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};
use tempfile::TempDir;

/// When each input ran, in the order they finished.
type Runs = Arc<Mutex<Vec<(u64, Instant, Instant)>>>;
type Work = Arc<dyn Fn(&Input) -> Result<Vec<ChannelOutput>, ChannelError> + Send + Sync>;

/// A channel that runs `work` for each input, recording when.
struct Worker {
    concurrency: usize,
    work: Work,
    runs: Runs,
}

impl Worker {
    fn new(
        concurrency: usize,
        work: impl Fn(&Input) -> Result<Vec<ChannelOutput>, ChannelError> + Send + Sync + 'static,
    ) -> Self {
        Worker {
            concurrency,
            work: Arc::new(work),
            runs: Runs::default(),
        }
    }

    /// Takes a random 0 to 2 ms, then prints a session named after the input.
    fn sign_in(concurrency: usize) -> Self {
        Worker::new(concurrency, |input| {
            let millis = RandomState::new().hash_one(input.id) % 3;
            thread::sleep(Duration::from_millis(millis));
            let session = json!({ "session": format!("s{}", input.id) });
            Ok(vec![ChannelOutput::new(Level::Info, session.to_string())])
        })
    }

    fn sleep(concurrency: usize, millis: u64) -> Self {
        Worker::new(concurrency, move |_| {
            thread::sleep(Duration::from_millis(millis));
            Ok(vec![])
        })
    }
}

impl std::fmt::Debug for Worker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Worker").finish_non_exhaustive()
    }
}

impl Channel for Worker {
    fn send(
        &mut self,
        input: &Input,
        context: &SendContext,
    ) -> Result<Vec<ChannelOutput>, ChannelError> {
        let job = self.job(input, context).unwrap();
        Ok(job()?.outputs)
    }

    fn concurrency(&self) -> usize {
        self.concurrency
    }

    fn job(&mut self, input: &Input, _context: &SendContext) -> Option<Job> {
        let (work, runs, input) = (self.work.clone(), self.runs.clone(), input.clone());
        Some(Box::new(move || {
            let started = Instant::now();
            let result = work(&input);
            runs.lock()
                .unwrap()
                .push((input.id, started, Instant::now()));
            result.map(JobResult::new)
        }))
    }
}

impl ChannelBuilder for Worker {
    fn build(self: Box<Self>, _: ChannelBuildContext) -> Result<Box<dyn Channel>, BuildErrors> {
        Ok(self)
    }

    fn kind(&self) -> &str {
        "worker"
    }
}

/// The most inputs that ran at the same moment.
fn peak(runs: &Runs) -> usize {
    let runs = runs.lock().unwrap();
    runs.iter()
        .map(|(_, at, _)| {
            runs.iter()
                .filter(|(_, started, ended)| started <= at && at < ended)
                .count()
        })
        .max()
        .unwrap_or(0)
}

fn input(id: u64) -> Input {
    Input::new(id, "ping", jiff::Timestamp::now(), json!("echo")).channel("api")
}

/// `sign_in` inputs, and `action` inputs built from `variables`, over a day.
fn spec(expression: &str, variables: Value) -> rngo::spec::Spec {
    rngo::spec::from_value(json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "channels": {
            "api": { "transport": { "type": "exec" } },
            "web": { "transport": { "type": "exec" } }
        },
        "effects": {
            "sign_in": {
                "channel": "api",
                "trigger": "hz(4, hour)",
                "generator": { "type": "string", "pattern": "[a-z]{8}" }
            },
            "action": {
                "channel": "web",
                "trigger": "hz(8, hour)",
                "generator": {
                    "type": "function",
                    "expression": expression,
                    "variables": variables
                }
            }
        }
    }))
    .unwrap()
}

/// The inputs of an eval of `spec` and its skips, in order.
fn eval<L: LogReader + LogWriter + 'static>(
    spec: &rngo::spec::Spec,
    log: Arc<L>,
    channels: Vec<(&str, Worker)>,
) -> Vec<String> {
    let mut simulation = Dialect::primitive()
        .parse_simulation(spec)
        .unwrap()
        .log_reader(log.clone())
        .build()
        .unwrap();
    let mut builder = Proxy::builder().log_writer(log);
    for (key, channel) in channels {
        builder = builder.channel(key, channel);
    }
    let mut proxy = builder.build().unwrap();

    let mut steps = vec![];
    loop {
        proxy
            .wait_for_effects(simulation.next_reads_outputs_of())
            .unwrap();
        match simulation.next() {
            None => break,
            Some(Ok(Step::Input(input))) => {
                proxy.send(&input).unwrap();
                steps.push(format!("{} {} {}", input.id, input.timestamp, input.data));
            }
            Some(step) => steps.push(format!("{:?}", step.unwrap())),
        }
    }
    proxy.finish().unwrap();
    steps
}

#[test]
fn concurrency_never_changes_the_inputs() {
    for cursor in ["random", "unique"] {
        let spec = spec(
            "user.input + ' ' + user.output.session",
            json!({ "user": {
                "type": "reference",
                "effect": "sign_in",
                "cursor": cursor,
                "output": { "parse": "json" }
            } }),
        );
        let run = |concurrency, sqlite: bool| {
            let channels = vec![
                ("api", Worker::sign_in(concurrency)),
                ("web", Worker::sign_in(concurrency)),
            ];
            if sqlite {
                let dir = TempDir::new().unwrap();
                let log = Arc::new(SqliteLog::in_dir(dir.path()).unwrap());
                eval(&spec, log, channels)
            } else {
                eval(&spec, Arc::new(SimpleLog::new()), channels)
            }
        };

        let expected = run(1, false);
        assert!(expected.len() > 200);
        for concurrency in [1, 4, 16] {
            assert_eq!(run(concurrency, false), expected, "{cursor} {concurrency}");
            assert_eq!(run(concurrency, true), expected, "{cursor} {concurrency}");
        }
    }
}

#[test]
fn an_input_waits_for_those_it_references_even_if_it_never_uses_them() {
    let spec = spec(
        "'hello'",
        json!({ "user": { "type": "reference", "effect": "sign_in" } }),
    );
    let log = Arc::new(SimpleLog::new());
    let (api, web) = (Worker::sign_in(8), Worker::sign_in(8));
    let (api_runs, web_runs) = (api.runs.clone(), web.runs.clone());
    let mut simulation = Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .log_reader(log.clone())
        .build()
        .unwrap();
    let mut proxy = Proxy::builder()
        .log_writer(log)
        .channel("api", api)
        .channel("web", web)
        .build()
        .unwrap();

    let mut references = vec![];
    for step in simulation.by_ref() {
        if let Some(input) = step.unwrap().into_input() {
            proxy.send(&input).unwrap();
            references.extend(input.references.iter().map(|r| (input.id, r.input_id)));
        }
    }
    proxy.finish().unwrap();

    let ended: HashMap<_, _> = api_runs
        .lock()
        .unwrap()
        .iter()
        .map(|(id, _, ended)| (*id, *ended))
        .collect();
    let started: HashMap<_, _> = web_runs
        .lock()
        .unwrap()
        .iter()
        .map(|(id, started, _)| (*id, *started))
        .collect();
    assert!(references.len() > 100);
    for (input, referenced) in references {
        assert!(started[&input] >= ended[&referenced]);
    }
}

#[test]
fn an_input_waits_for_the_one_that_triggered_it() {
    let spec = rngo::spec::from_value(json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "channels": { "api": { "transport": { "type": "exec" } } },
        "effects": {
            "sign_up": {
                "channel": "api",
                "trigger": "hz(1, hour)",
                "generator": { "type": "constant", "value": "sign up" }
            },
            "welcome": {
                "channel": "api",
                "trigger": { "type": "effect", "key": "sign_up" },
                "generator": { "type": "constant", "value": "welcome" }
            }
        }
    }))
    .unwrap();
    let worker = Worker::sleep(4, 3);
    let runs = worker.runs.clone();

    let steps = eval(&spec, Arc::new(SimpleLog::new()), vec![("api", worker)]);

    let runs: HashMap<_, _> = runs
        .lock()
        .unwrap()
        .iter()
        .map(|(id, started, ended)| (*id, (*started, *ended)))
        .collect();
    assert!(steps.len() > 20);
    for pair in (1..=steps.len() as u64).collect::<Vec<_>>().chunks(2) {
        assert!(steps[pair[1] as usize - 1].ends_with("\"welcome\""));
        assert!(runs[&pair[1]].0 >= runs[&pair[0]].1);
    }
}

#[test]
fn runs_as_many_as_the_limit_and_no_more() {
    for limit in [1, 3, 8] {
        let worker = Worker::sleep(limit, 60);
        let runs = worker.runs.clone();
        let mut proxy = Proxy::builder().channel("api", worker).build().unwrap();

        for id in 1..=24 {
            proxy.send(&input(id)).unwrap();
        }
        proxy.finish().unwrap();

        assert_eq!(runs.lock().unwrap().len(), 24);
        assert_eq!(peak(&runs), limit);
    }
}

#[test]
fn a_running_input_only_holds_up_other_channels_that_need_it() {
    let slow = Worker::sleep(2, 600);
    let fast = Worker::sleep(1, 0);
    let runs = fast.runs.clone();
    let mut proxy = Proxy::builder()
        .channel("api", slow)
        .channel("web", fast)
        .build()
        .unwrap();

    let started = Instant::now();
    proxy.send(&input(1)).unwrap();
    proxy.send(&input(2).channel("web")).unwrap();
    assert_eq!(runs.lock().unwrap().len(), 1);
    assert!(started.elapsed() < Duration::from_millis(500));

    proxy
        .send(&input(3).channel("web").triggered_by(1))
        .unwrap();
    assert!(started.elapsed() >= Duration::from_millis(600));
    proxy.finish().unwrap();
}

/// Input 1 takes longest, so the others finish first.
fn slowest_first(input: &Input) {
    thread::sleep(Duration::from_millis(if input.id == 1 { 250 } else { 5 }));
}

#[test]
fn an_effects_outputs_are_logged_in_input_order() {
    let log = Arc::new(SimpleLog::new());
    let worker = Worker::new(4, |input| {
        slowest_first(input);
        Ok(vec![
            ChannelOutput::new(Level::Info, format!("{} a", input.id)),
            ChannelOutput::new(Level::Info, format!("{} b", input.id)),
        ])
    });
    let mut proxy = Proxy::builder()
        .log_writer(log.clone())
        .channel("api", worker)
        .build()
        .unwrap();

    for id in 1..=4 {
        proxy.send(&input(id)).unwrap();
    }
    proxy.wait_for_effects(&["ping".into()]).unwrap();

    let first = |id| -> Output { log.outputs_for_input(id)[0].clone() };
    for id in 1..=4 {
        let data: Vec<_> = log
            .outputs_for_input(id)
            .into_iter()
            .map(|output| output.data)
            .collect();
        assert_eq!(data, [format!("{id} a"), format!("{id} b")]);
    }
    assert!(first(1).timestamp > first(2).timestamp);
    proxy.finish().unwrap();
}

#[test]
fn an_error_stops_later_inputs_once_running_ones_finish() {
    let worker = Worker::new(4, |input| {
        slowest_first(input);
        if input.id == 2 {
            return Err(ChannelError::spawn("api", std::io::Error::other("boom")));
        }
        Ok(vec![])
    });
    let runs = worker.runs.clone();
    let log = Arc::new(SimpleLog::new());
    let mut proxy = Proxy::builder()
        .log_writer(log.clone())
        .channel("api", worker)
        .build()
        .unwrap();

    proxy.send(&input(1)).unwrap();
    proxy.send(&input(2)).unwrap();
    let mut third = input(3);
    third.triggered_by = Some(2);
    let error = proxy.send(&third).unwrap_err();

    assert!(error.to_string().contains("boom"));
    assert_eq!(log.last().unwrap().id, 2);
    proxy.finish().unwrap();
    assert_eq!(runs.lock().unwrap().len(), 2);
}

#[test]
fn finish_returns_an_error_no_send_returned() {
    let worker = Worker::new(2, |_| {
        Err(ChannelError::spawn("api", std::io::Error::other("boom")))
    });
    let mut proxy = Proxy::builder().channel("api", worker).build().unwrap();

    proxy.send(&input(1)).unwrap();

    assert!(proxy.finish().unwrap_err().to_string().contains("boom"));
}

#[test]
#[should_panic(expected = "the channel broke")]
fn a_panic_while_sending_reaches_the_caller() {
    let worker = Worker::new(2, |_| panic!("the channel broke"));
    let mut proxy = Proxy::builder().channel("api", worker).build().unwrap();

    proxy.send(&input(1)).unwrap();
    let _ = proxy.finish();
}

#[test]
fn stopping_lets_running_inputs_finish_and_starts_no_more() {
    let stop = StopHandle::new();
    let stopped = stop.clone();
    let worker = Worker::new(2, move |_| {
        while !stopped.is_stopped() {
            thread::sleep(Duration::from_millis(1));
        }
        Ok(vec![])
    });
    let runs = worker.runs.clone();
    let log = Arc::new(SimpleLog::new());
    let mut proxy = Proxy::builder()
        .log_writer(log.clone())
        .stop_handle(stop.clone())
        .channel("api", worker)
        .build()
        .unwrap();

    proxy.send(&input(1)).unwrap();
    proxy.send(&input(2)).unwrap();
    let stopper = thread::spawn(move || {
        thread::sleep(Duration::from_millis(20));
        stop.stop();
    });
    proxy.send(&input(3)).unwrap();
    stopper.join().unwrap();
    proxy.finish().unwrap();

    assert_eq!(runs.lock().unwrap().len(), 2);
    assert_eq!(log.last().unwrap().id, 2);
}

#[test]
fn realtime_inputs_overlap_too() {
    let worker = Worker::sleep(4, 500);
    let runs = worker.runs.clone();
    let mut proxy = Proxy::builder()
        .realtime(true)
        .channel("api", worker)
        .build()
        .unwrap();

    let now = jiff::Timestamp::now();
    for id in 1..=3 {
        let mut input = input(id);
        input.timestamp = now + jiff::SignedDuration::from_millis(id as i64 * 20);
        proxy.send(&input).unwrap();
        assert!(jiff::Timestamp::now() >= input.timestamp);
    }
    proxy.finish().unwrap();

    assert_eq!(peak(&runs), 3);
}

#[test]
fn concurrency_must_be_a_positive_integer() {
    for value in [json!(0), json!(-1), json!(1.5), json!("4"), json!(null)] {
        let mut spec = spec("'a'", json!({}));
        let transport = &mut spec.channels.get_mut("api").unwrap().transport;
        transport.fields.insert("concurrency".into(), value.clone());
        let errors = match Dialect::primitive().parse_proxy(&spec) {
            Ok(_) => panic!("{value} was accepted"),
            Err(errors) => errors,
        };
        assert_eq!(
            errors.to_string(),
            "failed to parse `channels.api.transport.concurrency`: must be a positive integer"
        );
    }
}
