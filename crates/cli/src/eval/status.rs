//! An eval's progress on stderr: a header, then a section each for setup, the simulation and
//! teardown. In a terminal the last section is redrawn in place until the next one starts.

use super::text::{Stream, count, elapsed, time, whole_seconds};
use console::Term;
use jiff::Timestamp;
use rngo::hooks::{HookEvent, HookKind, HookStatus, Phase};
use rngo::{EffectKey, ExecRun, Input, LogError, LogWriter, Metadata, Output};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

const RENDER_INTERVAL: Duration = Duration::from_millis(50);
const TICK: Duration = Duration::from_millis(100);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
const STREAM: Stream = Stream::Stderr;

/// Prints an eval's progress. Every method can be called from any thread.
pub struct Progress {
    term: Term,
    live: bool,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    section: Option<Section>,
    /// Lines of the current section on screen, which the next redraw replaces.
    rendered: usize,
    last_render: Option<Instant>,
    dirty: bool,
    /// The channel and name of each setup hook that failed, in order.
    failed_setup: Vec<(String, String)>,
    failed_teardowns: u64,
}

enum Section {
    Hooks(HookSection),
    Simulation(SimulationSection),
}

impl Progress {
    /// Shows progress in place if `live` and stderr is a terminal, otherwise as plain lines.
    pub fn new(live: bool) -> Arc<Self> {
        let term = Term::buffered_stderr();
        let progress = Arc::new(Progress {
            live: live && term.is_term(),
            term,
            state: Mutex::default(),
        });
        if progress.live {
            let weak = Arc::downgrade(&progress);
            thread::spawn(move || {
                loop {
                    thread::sleep(TICK);
                    let Some(progress) = weak.upgrade() else {
                        break;
                    };
                    progress.tick();
                }
            });
        }
        progress
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Shows a hook's new status, starting its phase's section if need be.
    pub fn hook(&self, event: &HookEvent) {
        let mut state = self.state();
        if let HookStatus::Failed { .. } = event.status {
            match event.phase {
                Phase::Setup => state
                    .failed_setup
                    .push((event.channel.clone(), event.hook.clone())),
                Phase::Teardown if event.kind != HookKind::Service => state.failed_teardowns += 1,
                Phase::Teardown => {}
            }
        }
        if !matches!(&state.section, Some(Section::Hooks(hooks)) if hooks.phase == event.phase) {
            self.start(&mut state, Section::Hooks(HookSection::new(event.phase)));
        }
        let Some(Section::Hooks(hooks)) = &mut state.section else {
            return;
        };
        let row = hooks.update(event);
        if self.live {
            self.redraw(&mut state);
        } else if let Some(lines) = row.plain_lines(&event.channel, event.phase) {
            STREAM.print(&lines);
        }
    }

    /// Starts the simulation's section, with no inputs so far.
    pub fn simulation(&self) {
        self.start(
            &mut self.state(),
            Section::Simulation(SimulationSection::default()),
        );
    }

    /// Ends the current section, leaving its final state on screen.
    pub fn finish(&self) {
        self.end_section(&mut self.state());
    }

    /// The channel and name of the first setup hook that failed.
    pub fn failed_setup(&self) -> Option<(String, String)> {
        self.state().failed_setup.first().cloned()
    }

    pub fn failed_teardowns(&self) -> u64 {
        self.state().failed_teardowns
    }

    /// Replaces the current section's lines on screen with `lines`, in one write.
    fn replace(&self, state: &mut State, lines: &[String]) {
        let _ = self.term.clear_last_lines(state.rendered);
        for line in lines {
            let _ = self.term.write_line(line);
        }
        let _ = self.term.flush();
        state.rendered = 0;
    }

    fn start(&self, state: &mut State, section: Section) {
        self.end_section(state);
        if !self.live {
            match &section {
                Section::Hooks(hooks) => STREAM.print(&heading(hooks.title())),
                Section::Simulation(_) => {}
            }
        }
        state.section = Some(section);
        state.dirty = true;
        state.last_render = None;
        if self.live && matches!(state.section, Some(Section::Simulation(_))) {
            self.redraw(state);
        }
    }

    fn end_section(&self, state: &mut State) {
        let Some(section) = state.section.take() else {
            return;
        };
        if self.live {
            self.replace(state, &section.lines(Instant::now(), true));
        } else {
            match section {
                Section::Hooks(hooks) => STREAM.print(&hooks.plain_unrun()),
                Section::Simulation(_) => STREAM.print(&section.lines(Instant::now(), true)),
            }
        }
    }

    /// Prints `line` above the current section.
    fn notice(&self, line: &str) {
        let mut state = self.state();
        let lines = [String::new(), line.to_string()];
        if self.live {
            self.replace(&mut state, &lines);
            self.redraw(&mut state);
        } else {
            STREAM.print(&lines);
        }
    }

    /// Changes the simulation's section, if it's the current one.
    fn update_simulation(&self, f: impl FnOnce(&mut SimulationSection)) {
        let mut state = self.state();
        if let Some(Section::Simulation(simulation)) = &mut state.section {
            f(simulation);
            state.dirty = true;
            if state
                .last_render
                .is_none_or(|last| last.elapsed() >= RENDER_INTERVAL)
            {
                self.redraw(&mut state);
            }
        }
    }

    /// Shows that the eval is waiting for an input due at `until`, until that time passes.
    pub fn wait(&self, until: Timestamp) {
        self.update_simulation(|simulation| simulation.waiting = Some(until));
    }

    fn tick(&self) {
        let mut state = self.state();
        let moving = match &state.section {
            Some(Section::Hooks(hooks)) => hooks.is_running(),
            Some(Section::Simulation(simulation)) => simulation.waiting.is_some(),
            None => false,
        };
        if moving || state.dirty {
            self.redraw(&mut state);
        }
    }

    fn redraw(&self, state: &mut State) {
        let Some(section) = &state.section else {
            return;
        };
        if !self.live {
            return;
        }
        let (rows, columns) = self.term.size();
        let lines = fit(
            section.lines(Instant::now(), false),
            rows.into(),
            columns.into(),
        );
        self.replace(state, &lines);
        state.rendered = lines.len();
        state.last_render = Some(Instant::now());
        state.dirty = false;
    }
}

impl std::fmt::Debug for Progress {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Progress").finish_non_exhaustive()
    }
}

/// Cuts `lines` to what a terminal of this size can redraw: a line that wraps or scrolls off can't
/// be cleared.
fn fit(mut lines: Vec<String>, rows: usize, columns: usize) -> Vec<String> {
    let most = rows.saturating_sub(1).max(1);
    if lines.len() > most {
        let hidden = lines.len() - (most - 1);
        lines.truncate(most - 1);
        lines.push(format!("  … {hidden} more"));
    }
    lines
        .iter()
        .map(|line| console::truncate_str(line, columns.saturating_sub(1), "…").into_owned())
        .collect()
}

/// A blank line, then the title of a section.
fn heading(title: &str) -> Vec<String> {
    vec![String::new(), STREAM.style(title).bold().to_string()]
}

/// `label` padded to `width`, dimmed, then `value`.
fn field(label: &str, width: usize, value: &str) -> String {
    let label = console::pad_str(label, width, console::Alignment::Left, None);
    format!("  {}  {value}", STREAM.style(label).dim())
}

/// What an eval is about to run with.
pub struct Header {
    pub seed: u64,
    pub now: Timestamp,
    /// The earliest start of any effect, if there are effects.
    pub start: Option<Timestamp>,
    /// The latest end of any effect, if they all have one.
    pub end: Option<Timestamp>,
    pub scenarios: Vec<String>,
}

impl Header {
    pub fn print(&self) {
        STREAM.print(&self.lines());
    }

    fn lines(&self) -> Vec<String> {
        let width = "scenarios".len();
        let mut lines = vec![STREAM.style("rngo eval").bold().to_string()];
        lines.push(field("seed", width, &self.seed.to_string()));
        lines.push(field("now", width, &format!("{:.3}", self.now)));
        if let Some(start) = self.start {
            let end = self
                .end
                .map_or("none".into(), |end| format!("{} UTC", time(end)));
            lines.push(field("start", width, &format!("{} UTC", time(start))));
            lines.push(field("end", width, &end));
        }
        if !self.scenarios.is_empty() {
            lines.push(field("scenarios", width, &self.scenarios.join(", ")));
        }
        lines
    }
}

impl Section {
    /// The section's lines, from its blank first line. When `done`, nothing will change any more,
    /// so failures are shown in full.
    fn lines(&self, now: Instant, done: bool) -> Vec<String> {
        match self {
            Section::Hooks(hooks) => hooks.lines(now, done),
            Section::Simulation(simulation) => simulation.lines(Timestamp::now(), done),
        }
    }
}

struct HookSection {
    phase: Phase,
    /// Each channel's hooks, both in the order they were first reported.
    channels: Vec<(String, Vec<HookRow>)>,
}

struct HookRow {
    name: String,
    kind: HookKind,
    status: HookStatus,
    started: Option<Instant>,
    took: Option<Duration>,
}

impl HookSection {
    fn new(phase: Phase) -> Self {
        HookSection {
            phase,
            channels: vec![],
        }
    }

    fn title(&self) -> &'static str {
        match self.phase {
            Phase::Setup => "Setup",
            Phase::Teardown => "Teardown",
        }
    }

    fn update(&mut self, event: &HookEvent) -> &HookRow {
        let channel = self
            .channels
            .iter()
            .position(|(channel, _)| *channel == event.channel)
            .unwrap_or_else(|| {
                self.channels.push((event.channel.clone(), vec![]));
                self.channels.len() - 1
            });
        let rows = &mut self.channels[channel].1;
        let index = rows
            .iter()
            .position(|row| row.name == event.hook)
            .unwrap_or_else(|| {
                rows.push(HookRow {
                    name: event.hook.clone(),
                    kind: event.kind,
                    status: HookStatus::Pending,
                    started: None,
                    took: None,
                });
                rows.len() - 1
            });
        let row = &mut rows[index];
        row.status = event.status.clone();
        match event.status {
            HookStatus::Started => row.started = Some(Instant::now()),
            _ => row.took = row.started.map(|started| started.elapsed()),
        }
        row
    }

    fn is_running(&self) -> bool {
        self.channels
            .iter()
            .flat_map(|(_, rows)| rows)
            .any(|row| row.status == HookStatus::Started)
    }

    fn lines(&self, now: Instant, done: bool) -> Vec<String> {
        let mut lines = heading(self.title());
        let width = self
            .channels
            .iter()
            .flat_map(|(_, rows)| rows)
            .map(|row| console::measure_text_width(&row.name))
            .max()
            .unwrap_or(0);
        for (channel, rows) in &self.channels {
            lines.push(format!("  {channel}"));
            for row in rows {
                lines.extend(row.lines(self.phase, width, now, done));
            }
        }
        lines
    }

    /// A plain line for each hook that never ran.
    fn plain_unrun(&self) -> Vec<String> {
        self.channels
            .iter()
            .flat_map(|(channel, rows)| rows.iter().map(move |row| (channel, row)))
            .filter(|(_, row)| row.status == HookStatus::Pending)
            .map(|(channel, row)| format!("  {channel} › {}: not run", row.name))
            .collect()
    }
}

impl HookRow {
    /// The symbol and description of the hook's status.
    fn describe(&self, phase: Phase, now: Instant, done: bool) -> (String, String) {
        let took = self.took.map(elapsed).unwrap_or_default();
        let dim = |text: &str| STREAM.style(text).dim().to_string();
        match &self.status {
            HookStatus::Pending if done => (dim("·"), dim("not run")),
            HookStatus::Pending => (dim("·"), String::new()),
            HookStatus::Started => {
                let running = self
                    .started
                    .map(|started| now.saturating_duration_since(started))
                    .unwrap_or_default();
                let frame = running.as_millis() / TICK.as_millis();
                let spinner = SPINNER[frame as usize % SPINNER.len()];
                (
                    STREAM.style(spinner).cyan().to_string(),
                    dim(&elapsed(running)),
                )
            }
            HookStatus::Succeeded => {
                let text = match (self.kind, phase) {
                    (HookKind::Service, Phase::Setup) => "started",
                    (HookKind::Service, Phase::Teardown) => "stopped",
                    _ => &took,
                };
                (STREAM.style("✓").green().to_string(), dim(text))
            }
            HookStatus::Failed { .. } => (STREAM.style("✗").red().to_string(), dim(&took)),
            HookStatus::Cancelled => (dim("-"), dim("cancelled")),
            HookStatus::Skipped => (dim("-"), dim("skipped")),
            _ => (dim("·"), String::new()),
        }
    }

    fn lines(&self, phase: Phase, width: usize, now: Instant, done: bool) -> Vec<String> {
        let (symbol, detail) = self.describe(phase, now, done);
        let name = console::pad_str(&self.name, width, console::Alignment::Left, None);
        let name = match self.status {
            HookStatus::Pending => STREAM.style(name).dim().to_string(),
            _ => name.into_owned(),
        };
        let mut lines = vec![
            format!("    {symbol} {name}  {detail}")
                .trim_end()
                .to_string(),
        ];
        if let HookStatus::Failed { message } = &self.status {
            let shown = if done { usize::MAX } else { 1 };
            lines.extend(
                message
                    .lines()
                    .take(shown)
                    .map(|line| format!("      {}", STREAM.style(line).red())),
            );
        }
        lines
    }

    /// What to print about the hook's latest status when it can't be updated in place, if
    /// anything.
    fn plain_lines(&self, channel: &str, phase: Phase) -> Option<Vec<String>> {
        let service = self.kind == HookKind::Service;
        let took = self
            .took
            .map(|took| format!(" ({})", elapsed(took)))
            .unwrap_or_default();
        let text = match &self.status {
            HookStatus::Started if service && phase == Phase::Teardown => "stopping".into(),
            HookStatus::Started if service => return None,
            HookStatus::Started => "running".into(),
            HookStatus::Succeeded if service && phase == Phase::Teardown => "stopped".into(),
            HookStatus::Succeeded if service => "started".into(),
            HookStatus::Succeeded => format!("done{took}"),
            HookStatus::Failed { .. } => format!("failed{took}"),
            HookStatus::Cancelled => "cancelled".into(),
            HookStatus::Skipped => "skipped".into(),
            _ => return None,
        };
        let mut lines = vec![format!("  {channel} › {}: {text}", self.name)];
        if let HookStatus::Failed { message } = &self.status {
            lines.extend(message.lines().map(|line| format!("    {line}")));
        }
        Some(lines)
    }
}

#[derive(Default)]
struct SimulationSection {
    stats: BTreeMap<String, ChannelStats>,
    last_timestamp: Option<Timestamp>,
    waiting: Option<Timestamp>,
}

#[derive(Default)]
struct ChannelStats {
    inputs: u64,
    outputs: u64,
}

impl SimulationSection {
    fn lines(&self, now: Timestamp, done: bool) -> Vec<String> {
        let mut lines = heading("Simulation");
        let waiting = self.waiting.filter(|until| !done && *until > now);
        let at = match (waiting, self.last_timestamp) {
            (Some(until), _) => {
                let remaining = now.duration_until(until).as_secs().max(0).unsigned_abs();
                format!(
                    "waiting for {} (in {})",
                    time(until),
                    whole_seconds(remaining)
                )
            }
            (None, Some(timestamp)) => time(timestamp),
            (None, None) => "-".into(),
        };
        let width = self
            .stats
            .keys()
            .map(|channel| console::measure_text_width(channel))
            .chain(["time".len()])
            .max()
            .unwrap_or(0);
        lines.push(field("time", width, &at));
        for (channel, stats) in &self.stats {
            let counts = format!(
                "{}, {}",
                count(stats.inputs, "input"),
                count(stats.outputs, "output")
            );
            lines.push(field(channel, width, &counts));
        }
        lines
    }
}

/// Passes writes on to a log, counting them in the simulation's section of `progress`.
pub struct StatusWriter {
    child: Arc<dyn LogWriter>,
    progress: Arc<Progress>,
}

impl StatusWriter {
    pub fn new<T: LogWriter + 'static>(child: Arc<T>, progress: Arc<Progress>) -> Self {
        StatusWriter {
            child: child as Arc<dyn LogWriter>,
            progress,
        }
    }
}

/// Whether a channel's hook, not the channel itself, reported `output`.
fn is_hook(output: &Output) -> bool {
    output
        .metadata
        .iter()
        .any(|metadata| metadata.kind == "hook")
}

/// A line reporting a service that exited on its own, if `metadata` records one.
fn service_exit(metadata: &Metadata) -> Option<String> {
    let data = metadata.data.as_ref()?;
    if metadata.kind != "hook" || data["type"] != "service" || data["stopped"] != false {
        return None;
    }
    let status = match data["exit_status"].as_i64() {
        Some(code) => format!("exit code {code}"),
        None => "a signal".to_string(),
    };
    Some(format!(
        "{} service `{}` of channel `{}` exited with {status}",
        STREAM.style("warning:").yellow(),
        data["hook"].as_str().unwrap_or_default(),
        metadata.channel.as_deref().unwrap_or_default(),
    ))
}

impl std::fmt::Debug for StatusWriter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StatusWriter").finish_non_exhaustive()
    }
}

impl LogWriter for StatusWriter {
    fn push_input(&self, input: Input) -> Result<(), LogError> {
        self.progress.update_simulation(|simulation| {
            simulation.last_timestamp = Some(input.timestamp);
            simulation.waiting = None;
            if let Some(channel) = &input.channel {
                simulation.stats.entry(channel.clone()).or_default().inputs += 1;
            }
        });
        self.child.push_input(input)
    }

    fn push_output(&self, output: Output) -> Result<(), LogError> {
        if !is_hook(&output) {
            self.progress.update_simulation(|simulation| {
                let stats = simulation.stats.entry(output.channel.clone()).or_default();
                stats.outputs += 1;
            });
        }
        self.child.push_output(output)
    }

    /// Also warns about a service that exits during the simulation; in setup and teardown, the
    /// service's hook shows it.
    fn push_metadata(&self, metadata: Metadata) -> Result<(), LogError> {
        let simulating = matches!(self.progress.state().section, Some(Section::Simulation(_)));
        if simulating && let Some(line) = service_exit(&metadata) {
            self.progress.notice(&line);
        }
        self.child.push_metadata(metadata)
    }

    fn push_exec(&self, exec: ExecRun) -> Result<(), LogError> {
        self.child.push_exec(exec)
    }

    fn describe_channel(&self, name: &str, kind: &str) -> Result<(), LogError> {
        self.child.describe_channel(name, kind)
    }

    fn describe_effect(
        &self,
        name: &str,
        key: &EffectKey,
        channel: Option<&str>,
    ) -> Result<(), LogError> {
        self.child.describe_effect(name, key, channel)
    }

    fn flush(&self) -> Result<(), LogError> {
        self.child.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(lines: Vec<String>) -> Vec<String> {
        lines
            .iter()
            .map(|line| console::strip_ansi_codes(line).into_owned())
            .collect()
    }

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn row(name: &str, kind: HookKind, status: HookStatus, took: Option<u64>) -> HookRow {
        HookRow {
            name: name.into(),
            kind,
            status,
            started: None,
            took: took.map(Duration::from_millis),
        }
    }

    #[test]
    fn the_header_shows_only_what_applies() {
        let mut header = Header {
            seed: 7,
            now: at("2024-01-01T12:00:00.25Z"),
            start: Some(at("2024-01-01T00:00:00Z")),
            end: Some(at("2024-01-02T03:04:05Z")),
            scenarios: vec!["small".into(), "ci".into()],
        };
        assert_eq!(
            plain(header.lines()),
            [
                "rngo eval",
                "  seed       7",
                "  now        2024-01-01T12:00:00.250Z",
                "  start      2024-01-01 00:00:00 UTC",
                "  end        2024-01-02 03:04:05 UTC",
                "  scenarios  small, ci",
            ]
        );
        header.end = None;
        header.scenarios.clear();
        assert_eq!(
            plain(header.lines())[3..],
            ["  start      2024-01-01 00:00:00 UTC", "  end        none",]
        );
    }

    #[test]
    fn hooks_are_listed_under_their_channel_with_their_results() {
        let failed = HookStatus::Failed {
            message: "exited:\nno database".into(),
        };
        let section = HookSection {
            phase: Phase::Setup,
            channels: vec![
                (
                    "browser".into(),
                    vec![
                        row("health", HookKind::Wait, failed, Some(1_250)),
                        row(
                            "lightpanda",
                            HookKind::Service,
                            HookStatus::Succeeded,
                            Some(3),
                        ),
                        row("ready", HookKind::Wait, HookStatus::Cancelled, Some(900)),
                    ],
                ),
                (
                    "db".into(),
                    vec![row(
                        "truncate",
                        HookKind::Command,
                        HookStatus::Pending,
                        None,
                    )],
                ),
            ],
        };
        assert_eq!(
            plain(section.lines(Instant::now(), true)),
            [
                "",
                "Setup",
                "  browser",
                "    ✗ health      1.2s",
                "      exited:",
                "      no database",
                "    ✓ lightpanda  started",
                "    - ready       cancelled",
                "  db",
                "    · truncate    not run",
            ]
        );
        let live = plain(section.lines(Instant::now(), false));
        assert!(!live.contains(&"      no database".to_string()));
        assert_eq!(live.last().unwrap(), "    · truncate");
    }

    #[test]
    fn the_simulation_shows_a_wait_until_it_is_over() {
        let mut section = SimulationSection {
            last_timestamp: Some(at("2024-01-01T00:00:00Z")),
            waiting: Some(at("2024-01-01T00:01:05Z")),
            ..Default::default()
        };
        section.stats.insert(
            "browser".into(),
            ChannelStats {
                inputs: 1,
                outputs: 2_721,
            },
        );
        let now = at("2024-01-01T00:00:00Z");
        assert_eq!(
            plain(section.lines(now, false)),
            [
                "",
                "Simulation",
                "  time     waiting for 2024-01-01 00:01:05 (in 1m05s)",
                "  browser  1 input, 2,721 outputs",
            ]
        );
        assert_eq!(
            plain(section.lines(now, true))[2],
            "  time     2024-01-01 00:00:00"
        );
    }

    #[test]
    fn a_section_is_cut_to_the_terminal() {
        let lines: Vec<String> = (0..10).map(|n| format!("line number {n}")).collect();
        assert_eq!(
            fit(lines, 4, 8),
            ["line n…", "line n…", "  … 8 …"].map(String::from)
        );
    }
}
