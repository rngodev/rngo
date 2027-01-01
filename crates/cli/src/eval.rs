mod results;
mod status;
mod text;

use crate::audit;
use jiff::Timestamp;
pub use results::{Outcome, Status};
use results::{Report, Signals, audit_lines};
use rngo::build::Moment;
use rngo::{
    AuditBuilder, Dialect, LogWriter, Metadata, ProxyBuilder, Simulation, SqliteLog, Step,
    StopHandle, spec,
};
use status::{Header, Progress, StatusWriter};
use std::collections::HashMap;
use std::error::Error;
use std::fs;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;
use text::Stream;
use uuid::Uuid;

/// Options for a single `rngo eval`.
#[derive(Default)]
pub struct EvalOptions {
    /// Print events to stdout instead of sending them to channels.
    pub stdout: bool,
    /// Only check that the simulation builds.
    pub dry_run: bool,
    /// An earlier eval whose `now`, seed and scenarios to use where these options give none, named as
    /// in [`audit::export`].
    pub like: Option<PathBuf>,
    /// Cap on the number of inputs produced.
    pub limit: Option<u64>,
    /// Names of the scenarios to apply to the spec, in order.
    pub scenarios: Vec<String>,
    /// The time expressions see as `now`, to the millisecond, instead of when the eval starts.
    pub now: Option<Timestamp>,
    /// Seed to use instead of the one in the spec or its scenarios.
    pub seed: Option<Seed>,
    /// Wait for each input's timestamp before sending it instead of sending right away.
    pub realtime: bool,
    /// Stops the eval early; it then finishes and audits what was logged.
    pub stop: StopHandle,
}

/// A seed given for one eval, parsed from a whole number or `random`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Seed {
    Fixed(u64),
    /// A new seed for each eval.
    Random,
}

impl Seed {
    /// The seed to use. A random one fits in 32 bits, so it's short to retype and SQLite reads it exactly.
    fn resolve(self) -> u64 {
        match self {
            Seed::Fixed(seed) => seed,
            Seed::Random => rand::random_range(1..=u64::from(u32::MAX)),
        }
    }
}

impl FromStr for Seed {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, Self::Err> {
        if text == "random" {
            return Ok(Seed::Random);
        }
        text.parse()
            .map(Seed::Fixed)
            .map_err(|_| format!("expected a whole number up to {} or `random`", u64::MAX))
    }
}

/// Parses a `now` given for one eval: a date, or a date and time.
pub fn parse_now(text: &str) -> Result<Timestamp, String> {
    match Moment::parser().parse("now", text) {
        Ok(Moment::Absolute(now)) => Ok(now),
        _ => Err(
            "expected a date such as `2024-01-31`, or a date and time such as `2024-01-31T10:00:00Z`"
                .into(),
        ),
    }
}

/// An error found with scenarios applied, so the error can say which.
#[derive(Debug)]
pub struct InScenario {
    /// At least one, in the order they were applied.
    pub names: Vec<String>,
    pub source: Box<dyn Error>,
}

impl InScenario {
    /// The line that introduces the error, without its colon.
    pub(crate) fn heading(&self) -> String {
        let names: Vec<_> = self.names.iter().map(|name| format!("`{name}`")).collect();
        let plural = if names.len() == 1 { "" } else { "s" };
        format!("with scenario{plural} {} applied", names.join(", "))
    }
}

impl std::fmt::Display for InScenario {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}:\n{}", self.heading(), self.source)
    }
}

impl Error for InScenario {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        Some(self.source.as_ref())
    }
}

/// Like [`run`], but returns whether the eval passed, or the error that broke it.
pub fn eval(path: Option<&Path>, options: EvalOptions) -> Result<bool, Box<dyn Error>> {
    match run(path, options)? {
        None => Ok(true),
        Some(Outcome {
            error: Some(error), ..
        }) => Err(error),
        Some(outcome) => Ok(outcome.status == Status::Passed),
    }
}

/// Runs a simulation from a spec file, a `.rngo` directory, or a directory containing one (default
/// `./.rngo`), printing everything but the summary. Returns how it ended, `None` for a dry run, or
/// an error if it couldn't start.
pub fn run(path: Option<&Path>, options: EvalOptions) -> Result<Option<Outcome>, Box<dyn Error>> {
    let began = Instant::now();
    let EvalOptions {
        stdout,
        dry_run,
        like,
        limit,
        mut scenarios,
        now,
        seed,
        realtime,
        stop,
    } = options;
    let given_now = now.is_some();
    let mut now = now.unwrap_or_else(Timestamp::now).as_millisecond();
    let mut seed = seed.map(Seed::resolve);

    let Source {
        value,
        rngo_dir,
        base,
    } = resolve_source(path)?;
    let spec = spec::from_value(value.clone())?;

    if let Some(like) = like {
        let earlier = audit::conditions(&base, &like)?;
        if !given_now {
            now = earlier.now;
        }
        seed = seed.or(Some(earlier.seed));
        if scenarios.is_empty() {
            if let Some(name) = earlier
                .scenarios
                .iter()
                .find(|name| !spec.scenarios.contains_key(*name))
            {
                return Err(format!(
                    "can't repeat {}: it applied scenario `{name}`, which the spec no longer has",
                    like.display()
                )
                .into());
            }
            scenarios = earlier.scenarios;
        }
    }
    let now = Timestamp::from_millisecond(now)?;

    let _ = dotenvy::from_path(base.join(".env"));

    let dialect = Dialect::primitive();

    let spec_builder = scenarios
        .into_iter()
        .fold(spec::Spec::builder(value), spec::SpecBuilder::scenario);
    let scenarios = spec_builder.scenarios().to_vec();
    let mut changed_spec = (!scenarios.is_empty())
        .then(|| spec_builder.build())
        .transpose()?;
    if let Some(seed) = seed {
        changed_spec
            .get_or_insert_with(|| without_scenarios(&spec))
            .seed = Some(seed);
    }
    let in_scenario = |error: Box<dyn Error>| -> Box<dyn Error> {
        if scenarios.is_empty() {
            return error;
        }
        Box::new(InScenario {
            names: scenarios.clone(),
            source: error,
        })
    };
    let patched = changed_spec.as_ref().unwrap_or(&spec);

    let stdout_spec = stdout.then(|| to_stdout_channels(patched));
    let effective = stdout_spec.as_ref().unwrap_or(patched);
    let rewritten = stdout_spec.as_ref().or(changed_spec.as_ref());

    let simulation_builder = dialect
        .parse_simulation(patched)
        .map_err(|e| in_scenario(e.into()))?
        .now(now);

    let proxy_builder = dialect
        .parse_proxy(effective)
        .map_err(|e| in_scenario(e.into()))?;

    let audit_builder = dialect
        .parse_audit(patched)
        .map_err(|e| in_scenario(e.into()))?;

    let seed = patched.seed.unwrap_or(1);
    let print_header = |simulation: &Simulation| {
        Header {
            seed,
            now,
            start: simulation.start(),
            end: simulation.end(),
            scenarios: scenarios.clone(),
        }
        .print();
    };

    if dry_run {
        let simulation = simulation_builder
            .log_reader(Arc::new(rngo::SimpleLog::new()))
            .build()
            .map_err(|e| in_scenario(e.into()))?;
        print_header(&simulation);
        return Ok(None);
    }

    let eval_dir = prepare_eval_dir(&rngo_dir, &spec, rewritten)?;

    let sqlite_log = Arc::new(SqliteLog::in_dir(&eval_dir)?);
    sqlite_log.push_metadata(Metadata::new("run").data(serde_json::json!({
        "seed": seed,
        "now": now.as_millisecond(),
        "scenarios": scenarios,
        "started_at": Timestamp::now().as_millisecond(),
    })))?;
    sqlite_log.commit()?;

    let simulation = match simulation_builder
        .log_reader(sqlite_log.clone())
        .build()
        .map_err(|e| in_scenario(e.into()))
    {
        Ok(simulation) => simulation,
        Err(error) => {
            log_outcome(&sqlite_log, Status::Errored, Some(error.as_ref()))?;
            return Err(error);
        }
    };
    simulation.describe_effects(sqlite_log.as_ref())?;
    print_header(&simulation);

    let stream = if stdout {
        Stream::Stderr
    } else {
        Stream::Stdout
    };
    let progress = Progress::new(!(stdout && std::io::stdout().is_terminal()));
    let result = Run {
        simulation,
        proxy_builder,
        audit_builder,
        eval_dir: &eval_dir,
        limit,
        realtime,
        stop: &stop,
        in_scenario: &in_scenario,
        progress: &progress,
        stream,
    }
    .run(&sqlite_log);
    progress.finish();

    let (passed, mut report, error) = match result {
        Ok((passed, report)) => (passed, report, None),
        Err(error) => (false, Report::default(), Some(error)),
    };
    report.failed_teardowns = progress.failed_teardowns();
    let status = if stop.is_stopped() {
        Status::Stopped
    } else if error.is_some() {
        Status::Errored
    } else if passed {
        Status::Passed
    } else {
        Status::Failed
    };
    let logged = log_outcome(&sqlite_log, status, error.as_deref());
    if error.is_none() {
        logged?;
    }
    Ok(Some(Outcome {
        status,
        error,
        failed_setup: progress.failed_setup(),
        report,
        elapsed: began.elapsed(),
        stream,
    }))
}

/// Logs how the eval ended, and the error that broke it, if any.
fn log_outcome(
    log: &SqliteLog,
    status: Status,
    error: Option<&dyn Error>,
) -> Result<(), rngo::LogError> {
    log.push_metadata(Metadata::new("outcome").data(serde_json::json!({
        "status": status.name(),
        "error": error.map(ToString::to_string),
        "ended_at": Timestamp::now().as_millisecond(),
    })))?;
    log.commit()
}

/// The part of an eval that runs once its log is open.
struct Run<'a> {
    simulation: Simulation,
    proxy_builder: ProxyBuilder,
    audit_builder: AuditBuilder,
    eval_dir: &'a Path,
    limit: Option<u64>,
    realtime: bool,
    stop: &'a StopHandle,
    /// Names the scenarios applied in an error that could come from them.
    in_scenario: &'a dyn Fn(Box<dyn Error>) -> Box<dyn Error>,
    progress: &'a Arc<Progress>,
    /// Where the audit is printed.
    stream: Stream,
}

impl Run<'_> {
    /// Simulates, then audits; returns whether everything passed, and what was found.
    fn run(self, sqlite_log: &Arc<SqliteLog>) -> Result<(bool, Report), Box<dyn Error>> {
        let Run {
            mut simulation,
            mut proxy_builder,
            audit_builder,
            eval_dir,
            limit,
            realtime,
            stop,
            in_scenario,
            progress,
            stream,
        } = self;

        let writer = Arc::new(StatusWriter::new(sqlite_log.clone(), progress.clone()));

        let flush_failure = Arc::new(Mutex::new(None));

        if realtime {
            let writer = writer.clone();
            let waiting = progress.clone();
            let failure = flush_failure.clone();
            proxy_builder = proxy_builder.realtime(true).on_wait(move |until| {
                if let Err(error) = writer.flush() {
                    failure
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .get_or_insert(error);
                }
                waiting.wait(until);
            });
        }

        let hook_progress = progress.clone();
        let built = proxy_builder
            .log_writer(writer.clone())
            .stop_handle(stop.clone())
            .dir(eval_dir)
            .on_hook(move |event| hook_progress.hook(event))
            .build();
        let mut proxy = match built {
            Ok(proxy) => proxy,
            Err(error) => {
                sqlite_log.commit()?;
                return Err(in_scenario(error.into()));
            }
        };

        progress.simulation();
        let mut failure: Option<Box<dyn Error>> = None;
        let mut sent: u64 = 0;

        loop {
            if let Err(error) = proxy.wait_for_effects(simulation.next_reads_outputs_of()) {
                failure = Some(error.into());
                break;
            }
            let Some(item) = simulation.next() else {
                break;
            };
            match item {
                Ok(Step::Input(input)) => {
                    if let Err(error) = proxy.send(&input) {
                        failure = Some(error.into());
                    }
                    sent += 1;
                }
                Ok(Step::Skipped(skipped)) => writer.push_metadata(skipped.into())?,
                Ok(_) => {}
                Err(error) => failure = Some(error.into()),
            }
            if let Some(error) = flush_failure
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .take()
            {
                failure.get_or_insert(error.into());
            }
            if failure.is_some() || stop.is_stopped() || limit.is_some_and(|limit| sent >= limit) {
                break;
            }
        }

        if let Err(error) = proxy.finish() {
            failure.get_or_insert(error.into());
        }
        progress.finish();

        if let Some(error) = failure {
            sqlite_log.commit()?;
            return Err(error);
        }

        let audit = audit_builder
            .log(sqlite_log.clone())
            .build()
            .map_err(|e| in_scenario(e.into()))?;

        let audit_report = audit.run()?;
        sqlite_log.commit()?;

        stream.print(&audit_lines(&audit_report, stream));

        let exited_services = proxy.hook_report().exited_services.clone();
        let passed = audit_report.passed() && exited_services.is_empty();
        let report = Report {
            signals: Signals::of(&audit_report),
            exited_services,
            ..Default::default()
        };
        Ok((passed, report))
    }
}

/// Reads a YAML file that must hold a mapping, naming the file in any error.
fn read_yaml(path: &Path) -> Result<serde_json::Value, Box<dyn Error>> {
    let text = fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let value: serde_json::Value =
        serde_yaml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    if !value.is_object() {
        return Err(format!("{}: expected a YAML mapping", path.display()).into());
    }
    Ok(value)
}

/// Where an eval's spec comes from, and the directory its `.env` and `evals/` belong to.
struct Source {
    /// The spec as JSON, not yet checked.
    value: serde_json::Value,
    rngo_dir: PathBuf,
    base: PathBuf,
}

/// Resolves the path argument: a file is the whole spec, a directory named `.rngo` is built from,
/// any other directory is searched for a `.rngo` inside, and no path means `./.rngo`.
fn resolve_source(path: Option<&Path>) -> Result<Source, Box<dyn Error>> {
    let Some(path) = path else {
        let rngo_dir = PathBuf::from(".rngo");
        return Ok(Source {
            value: load_spec(&rngo_dir)?,
            rngo_dir,
            base: PathBuf::from("."),
        });
    };
    if path.is_file() {
        return Ok(Source {
            value: read_yaml(path)?,
            rngo_dir: PathBuf::from(".rngo"),
            base: PathBuf::from("."),
        });
    }
    if !path.is_dir() {
        return Err(format!("{}: no such file or directory", path.display()).into());
    }
    let rngo_dir = if path.file_name().is_some_and(|name| name == ".rngo") {
        path.to_path_buf()
    } else {
        let inner = path.join(".rngo");
        if !inner.is_dir() {
            return Err(format!("{}: no .rngo directory found", path.display()).into());
        }
        inner
    };
    let base = match rngo_dir.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok(Source {
        value: load_spec(&rngo_dir)?,
        rngo_dir,
        base,
    })
}

/// Reads a spec from `spec.yml` in `rngo_dir`, merged with each section's per-file `*.yml`, keyed by file stem; an effect file in a subdirectory of `effects` defaults to the prototype named after it.
fn load_spec(rngo_dir: &Path) -> Result<serde_json::Value, Box<dyn Error>> {
    let spec_path = rngo_dir.join("spec.yml");

    let mut spec: serde_json::Value = if spec_path.exists() {
        read_yaml(&spec_path)?
    } else {
        serde_json::json!({ "seed": 1, "effects": {} })
    };

    for section in ["effects", "channels", "generators", "signals", "scenarios"] {
        merge_section(&mut spec, rngo_dir, section)?;
    }

    Ok(spec)
}

fn merge_section(
    spec: &mut serde_json::Value,
    rngo_dir: &Path,
    section: &str,
) -> Result<(), Box<dyn Error>> {
    if !spec[section].is_object() {
        spec[section] = serde_json::json!({});
    }

    let section_dir = rngo_dir.join(section);
    if !section_dir.is_dir() {
        return Ok(());
    }

    let mut files: Vec<(PathBuf, Option<String>)> = yml_files(&section_dir)?
        .into_iter()
        .map(|path| (path, None))
        .collect();
    if section == "effects" {
        for dir in subdirectories(&section_dir)? {
            if let Some(nested) = subdirectories(&dir)?
                .iter()
                .find_map(|nested| first_yml_file(nested).transpose())
                .transpose()?
            {
                return Err(format!(
                    "{}: effect files can only be one subdirectory deep",
                    nested.display()
                )
                .into());
            }
            let prototype = file_name(&dir)?;
            files.extend(
                yml_files(&dir)?
                    .into_iter()
                    .map(|path| (path, Some(prototype.clone()))),
            );
        }
    }

    let mut sources: HashMap<String, PathBuf> = HashMap::new();
    for (path, prototype) in files {
        let key = path
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid filename: {}", path.display()))?
            .to_string();
        if let Some(first) = sources.get(&key) {
            return Err(format!(
                "{} and {} both define {section} `{key}`",
                first.display(),
                path.display()
            )
            .into());
        }
        let mut value = read_yaml(&path)?;
        if let Some(prototype) = prototype
            && value.get("prototype").is_none()
        {
            value["prototype"] = serde_json::json!(prototype);
        }
        spec[section][&key] = value;
        sources.insert(key, path);
    }
    Ok(())
}

/// The `*.yml` files directly in `dir`, sorted.
fn yml_files(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut paths: Vec<_> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_file() && p.extension().and_then(|e| e.to_str()) == Some("yml"))
        .collect();
    paths.sort();
    Ok(paths)
}

/// The directories directly in `dir`, sorted.
fn subdirectories(dir: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut paths: Vec<_> = fs::read_dir(dir)?
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| p.is_dir())
        .collect();
    paths.sort();
    Ok(paths)
}

/// The first `*.yml` file anywhere under `dir`, if any.
fn first_yml_file(dir: &Path) -> Result<Option<PathBuf>, Box<dyn Error>> {
    if let Some(file) = yml_files(dir)?.into_iter().next() {
        return Ok(Some(file));
    }
    for nested in subdirectories(dir)? {
        if let Some(file) = first_yml_file(&nested)? {
            return Ok(Some(file));
        }
    }
    Ok(None)
}

fn file_name(path: &Path) -> Result<String, Box<dyn Error>> {
    Ok(path
        .file_name()
        .and_then(|s| s.to_str())
        .ok_or_else(|| format!("invalid name: {}", path.display()))?
        .to_string())
}

/// A copy of `spec` with no `scenarios`, since a rewritten spec has none left to apply.
fn without_scenarios(spec: &spec::Spec) -> spec::Spec {
    let mut spec = spec.clone();
    spec.scenarios.clear();
    spec
}

/// Replaces every channel with a `stdout` one that keeps only its `format`, so no hooks run, and drops the scenarios, which were written for the original channels.
fn to_stdout_channels(spec: &spec::Spec) -> spec::Spec {
    let mut spec = without_scenarios(spec);
    for channel in spec.channels.values_mut() {
        let mut stdout = spec::Channel::new(spec::Transport::new("stdout"));
        stdout.format = channel.format.take();
        *channel = stdout;
    }
    spec
}

/// Creates the eval directory with `spec.json`, plus `spec.rewritten.json` when the spec that ran
/// differs from the one written.
fn prepare_eval_dir(
    rngo_dir: &Path,
    spec: &spec::Spec,
    rewritten: Option<&spec::Spec>,
) -> Result<PathBuf, Box<dyn Error>> {
    let eval_dir = new_eval_dir(rngo_dir)?;
    fs::create_dir_all(&eval_dir)?;
    fs::write(
        eval_dir.join("spec.json"),
        serde_json::to_string_pretty(spec)?,
    )?;
    if let Some(rewritten) = rewritten {
        fs::write(
            eval_dir.join("spec.rewritten.json"),
            serde_json::to_string_pretty(rewritten)?,
        )?;
    }
    if let Err(error) = update_last_link(rngo_dir, &eval_dir) {
        eprintln!("warning: couldn't update .rngo/evals/last: {error}");
    }
    Ok(eval_dir)
}

fn new_eval_dir(rngo_dir: &Path) -> Result<PathBuf, Box<dyn Error>> {
    let evals_dir = rngo_dir.join("evals");
    fs::create_dir_all(&evals_dir)?;
    let id = Uuid::now_v7();
    Ok(evals_dir.join(id.to_string()))
}

/// Points `evals/last` at `eval_dir`, replacing any earlier link.
fn update_last_link(rngo_dir: &Path, eval_dir: &Path) -> Result<(), Box<dyn Error>> {
    let link = rngo_dir.join("evals/last");
    if link.exists() || link.is_symlink() {
        fs::remove_file(&link).or_else(|_| fs::remove_dir(&link))?;
    }
    let target = eval_dir.strip_prefix(rngo_dir.join("evals"))?;
    link_dir(target, eval_dir, &link)?;
    Ok(())
}

/// Creates `link` as a symlink to `target`, relative to the link's directory.
#[cfg(unix)]
fn link_dir(target: &Path, _eval_dir: &Path, link: &Path) -> std::io::Result<()> {
    std::os::unix::fs::symlink(target, link)
}

/// Creates `link` as a symlink to `target`, relative to the link's directory, or, when the user
/// can't create symlinks, as a junction to `eval_dir`.
#[cfg(windows)]
fn link_dir(target: &Path, eval_dir: &Path, link: &Path) -> std::io::Result<()> {
    std::os::windows::fs::symlink_dir(target, link).or_else(|_| create_junction(eval_dir, link))
}

/// Links `link` to `eval_dir` with a directory junction, which, unlike a symlink, Windows lets
/// any user create.
#[cfg(windows)]
fn create_junction(eval_dir: &Path, link: &Path) -> std::io::Result<()> {
    junction::create(std::path::absolute(eval_dir)?, link)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn eval_dir_with_spec(rngo_dir: &Path, name: &str) -> PathBuf {
        let eval_dir = rngo_dir.join("evals").join(name);
        fs::create_dir_all(&eval_dir).unwrap();
        fs::write(eval_dir.join("spec.json"), name).unwrap();
        eval_dir
    }

    #[test]
    fn a_junction_leads_to_the_run_and_is_replaced_by_the_next_one() {
        let dir = tempfile::tempdir().unwrap();
        let rngo_dir = dir.path();
        let link = rngo_dir.join("evals/last");

        let first = eval_dir_with_spec(rngo_dir, "first");
        create_junction(&first, &link).unwrap();
        assert_eq!(fs::read_to_string(link.join("spec.json")).unwrap(), "first");

        let second = eval_dir_with_spec(rngo_dir, "second");
        update_last_link(rngo_dir, &second).unwrap();
        assert_eq!(
            fs::read_to_string(link.join("spec.json")).unwrap(),
            "second"
        );
        assert_eq!(
            fs::read_to_string(first.join("spec.json")).unwrap(),
            "first"
        );
    }
}
