//! What an eval prints once it's over: its signals' results and a one-line summary.

use super::text::{Stream, count, elapsed};
use rngo::AuditReport;
use rngo::hooks::ServiceExit;
use rngo::signal::SignalOutcome;
use std::error::Error;
use std::time::Duration;

/// How an eval ended, as in the log's `outcome` row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
    Passed,
    Failed,
    /// It was interrupted, even if that caused an error.
    Stopped,
    Errored,
}

impl Status {
    pub(super) fn name(self) -> &'static str {
        match self {
            Status::Passed => "passed",
            Status::Failed => "failed",
            Status::Stopped => "stopped",
            Status::Errored => "errored",
        }
    }
}

/// How an eval that started ended.
#[derive(Debug)]
pub struct Outcome {
    pub status: Status,
    /// What broke the eval.
    pub error: Option<Box<dyn Error>>,
    /// The channel and name of the setup hook that failed, which has already been shown.
    pub(super) failed_setup: Option<(String, String)>,
    pub(super) report: Report,
    pub(super) elapsed: Duration,
    pub(super) stream: Stream,
}

impl Outcome {
    /// The error, unless it only repeats what the eval has shown already.
    pub fn unreported_error(&self) -> Option<&(dyn Error + 'static)> {
        let shown = self.failed_setup.is_some() || self.status == Status::Stopped;
        self.error.as_deref().filter(|_| !shown)
    }

    /// Prints the summary, which ends the eval's output.
    pub fn print_summary(&self) {
        self.stream.print(&["".into(), self.summary()]);
    }

    fn summary(&self) -> String {
        let elapsed = elapsed(self.elapsed);
        let (label, detail) = match self.status {
            Status::Passed => (
                self.stream.style("✓ Passed").green(),
                format!("{} in {elapsed}", self.report.signals.describe()),
            ),
            Status::Failed => (
                self.stream.style("✗ Failed").red(),
                self.report.describe_failure(&elapsed),
            ),
            Status::Stopped => (
                self.stream.style("- Stopped").yellow(),
                format!("after {elapsed}"),
            ),
            Status::Errored => (
                self.stream.style("✗ Errored").red(),
                match &self.failed_setup {
                    Some((channel, hook)) => format!("setup failed: {channel} › {hook}"),
                    None => format!("after {elapsed}"),
                },
            ),
        };
        let teardown = match self.report.failed_teardowns {
            0 => String::new(),
            n => format!(" ({} failed)", count(n, "teardown hook")),
        };
        format!("{}  {detail}{teardown}", label.bold())
    }
}

/// What an eval found, for its summary.
#[derive(Debug, Default)]
pub(super) struct Report {
    pub signals: Signals,
    pub exited_services: Vec<ServiceExit>,
    pub failed_teardowns: u64,
}

impl Report {
    fn describe_failure(&self, elapsed: &str) -> String {
        let mut reasons: Vec<_> = self
            .exited_services
            .iter()
            .map(|exit| {
                let status = match exit.exit_status {
                    Some(code) => format!("exit code {code}"),
                    None => "a signal".into(),
                };
                format!("service `{}` exited with {status}", exit.service)
            })
            .collect();
        if self.signals.failed + self.signals.errored > 0 || reasons.is_empty() {
            reasons.insert(0, format!("{} in {elapsed}", self.signals.describe()));
        }
        reasons.join("; ")
    }
}

/// How many signals there were, by result.
#[derive(Debug, Default)]
pub(super) struct Signals {
    total: u64,
    passed: u64,
    failed: u64,
    errored: u64,
}

impl Signals {
    pub fn of(report: &AuditReport) -> Self {
        Signals {
            total: report.outcomes.len() as u64,
            passed: report.pass_count() as u64,
            failed: report.fail_count() as u64,
            errored: report.error_count() as u64,
        }
    }

    fn describe(&self) -> String {
        if self.failed + self.errored > 0 {
            [
                (self.passed, "passed"),
                (self.failed, "failed"),
                (self.errored, "errored"),
            ]
            .iter()
            .filter(|(n, _)| *n > 0)
            .map(|(n, result)| format!("{n} {result}"))
            .collect::<Vec<_>>()
            .join(", ")
        } else if self.passed > 0 {
            format!("{} passed", count(self.passed, "signal"))
        } else if self.total > 0 {
            "no signals with an expectation".into()
        } else {
            "no signals".into()
        }
    }
}

/// The `Audit` section for `report`, starting with a blank line; empty if it has no signals.
pub(super) fn audit_lines(report: &AuditReport, stream: Stream) -> Vec<String> {
    if report.outcomes.is_empty() {
        return vec![];
    }
    let width = report
        .outcomes
        .keys()
        .map(|key| console::measure_text_width(key))
        .max()
        .unwrap_or(0);
    let mut lines = vec![String::new(), stream.style("Audit").bold().to_string()];
    for (key, outcome) in &report.outcomes {
        let (symbol, detail) = match outcome {
            SignalOutcome::Error { error, .. } => (
                stream.style("!").red(),
                error.trim_end().replace('\n', "\n      "),
            ),
            SignalOutcome::Success { value, eval, .. } => match eval {
                Some(eval) if eval.passed => (stream.style("✓").green(), value.to_string()),
                Some(eval) => (
                    stream.style("✗").red(),
                    format!(
                        "{value}  {}",
                        stream
                            .style(format!("expected `{}`", eval.expectation))
                            .red()
                    ),
                ),
                None => (stream.style("·").dim(), value.to_string()),
            },
            _ => continue,
        };
        let key = console::pad_str(key, width, console::Alignment::Left, None);
        lines.push(format!("  {symbol} {key}  {detail}"));
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(status: Status) -> Outcome {
        Outcome {
            status,
            error: None,
            failed_setup: None,
            report: Report::default(),
            elapsed: Duration::from_millis(48_200),
            stream: Stream::Stdout,
        }
    }

    fn summary(outcome: &Outcome) -> String {
        console::strip_ansi_codes(&outcome.summary()).into_owned()
    }

    #[test]
    fn a_pass_counts_the_signals_that_passed() {
        let mut passed = outcome(Status::Passed);
        assert_eq!(summary(&passed), "✓ Passed  no signals in 48.2s");
        passed.report.signals.total = 1;
        assert_eq!(
            summary(&passed),
            "✓ Passed  no signals with an expectation in 48.2s"
        );
        passed.report.signals.passed = 1;
        assert_eq!(summary(&passed), "✓ Passed  1 signal passed in 48.2s");
        passed.report.failed_teardowns = 1;
        assert_eq!(
            summary(&passed),
            "✓ Passed  1 signal passed in 48.2s (1 teardown hook failed)"
        );
    }

    #[test]
    fn a_failure_counts_each_result() {
        let mut failed = outcome(Status::Failed);
        failed.report.signals = Signals {
            total: 4,
            passed: 1,
            failed: 1,
            errored: 1,
        };
        assert_eq!(
            summary(&failed),
            "✗ Failed  1 passed, 1 failed, 1 errored in 48.2s"
        );
    }

    #[test]
    fn an_interrupted_eval_and_a_broken_one_say_when() {
        assert_eq!(summary(&outcome(Status::Stopped)), "- Stopped  after 48.2s");
        let mut errored = outcome(Status::Errored);
        assert_eq!(summary(&errored), "✗ Errored  after 48.2s");
        errored.failed_setup = Some(("browser".into(), "health".into()));
        assert_eq!(
            summary(&errored),
            "✗ Errored  setup failed: browser › health"
        );
    }
}
