use crate::effect::Input;
use crate::error::{BuildErrors, ParseErrors};
use crate::proxy::channel::{
    Channel, ChannelBuildContext, ChannelBuilder, ChannelParseContext, ChannelParser, Job,
    JobResult, SendContext,
};
use crate::proxy::format::{Format, FormatBuilder};
use crate::proxy::output::{ChannelOutput, OutputSender};
use crate::{ChannelError, ExecRun, Level, ParseError, spec};
use jiff::Timestamp;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct Exec {
    channel_key: String,
    format: Option<Arc<dyn Format>>,
    outputs: OutputSender,
    concurrency: usize,
}

impl Exec {
    pub(crate) fn parser() -> ExecParser {
        ExecParser {}
    }

    pub(crate) fn builder() -> ExecBuilder {
        ExecBuilder::default()
    }
}

impl Exec {
    /// The command `input` is sent as, or the error output to report instead.
    fn command(&self, input: &Input, context: &SendContext) -> Result<String, ChannelOutput> {
        match super::render(self.format.as_deref(), input, context)? {
            Value::String(command) => Ok(command),
            data => Err(ChannelOutput::new(
                Level::Error,
                format!("exec needs a string command, got: {data}"),
            )),
        }
    }
}

impl Channel for Exec {
    fn send(
        &mut self,
        input: &Input,
        context: &SendContext,
    ) -> Result<Vec<ChannelOutput>, ChannelError> {
        let command = match self.command(input, context) {
            Ok(command) => command,
            Err(output) => return Ok(vec![output]),
        };
        let JobResult { exec, outputs } = run(&self.channel_key, input.id, &command)?;
        if let Some(exec) = exec {
            self.outputs.exec(exec);
        }
        Ok(outputs)
    }

    fn concurrency(&self) -> usize {
        self.concurrency
    }

    fn job(&mut self, input: &Input, context: &SendContext) -> Option<Job> {
        let command = self.command(input, context);
        let channel_key = self.channel_key.clone();
        let input_id = input.id;
        Some(Box::new(move || match command {
            Ok(command) => run(&channel_key, input_id, &command),
            Err(output) => Ok(JobResult::new(vec![output])),
        }))
    }
}

/// Runs `command` for input `input_id` and waits for it.
fn run(channel_key: &str, input_id: u64, command: &str) -> Result<JobResult, ChannelError> {
    let mut shell = super::shell(command);
    shell
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let started_at = Timestamp::now();
    let output = super::spawn(&mut shell)
        .and_then(|child| child.wait_with_output())
        .map_err(|source| ChannelError::spawn(channel_key, source))?;
    let ended_at = Timestamp::now();

    let mut outputs = vec![];
    for (bytes, level) in [
        (&output.stdout, Level::Info),
        (&output.stderr, Level::Error),
    ] {
        for line in BufReader::new(bytes.as_slice())
            .lines()
            .map_while(Result::ok)
        {
            if !line.is_empty() {
                outputs.push(ChannelOutput::new(level, line));
            }
        }
    }

    if !output.status.success() {
        outputs.push(ChannelOutput::new(
            Level::Error,
            format!("command exited with {}", output.status),
        ));
    }

    Ok(JobResult::new(outputs).exec(ExecRun::new(
        input_id,
        started_at,
        ended_at,
        output.status.code(),
    )))
}

pub struct ExecBuilder {
    format: Option<Box<dyn FormatBuilder>>,
    concurrency: usize,
}

impl Default for ExecBuilder {
    fn default() -> Self {
        ExecBuilder {
            format: None,
            concurrency: 1,
        }
    }
}

impl ExecBuilder {
    pub fn format(mut self, format: impl FormatBuilder + 'static) -> Self {
        self.format = Some(Box::new(format));
        self
    }

    /// How many inputs' commands may run at once; defaults to 1, as does 0.
    pub fn concurrency(mut self, concurrency: usize) -> Self {
        self.concurrency = concurrency.max(1);
        self
    }
}

impl ChannelBuilder for ExecBuilder {
    fn build(
        self: Box<Self>,
        context: ChannelBuildContext,
    ) -> Result<Box<dyn Channel>, BuildErrors> {
        let channel_key = context.key();
        Ok(Box::new(Exec {
            channel_key: channel_key.to_string(),
            format: super::build_format(self.format, &context)?,
            outputs: context.outputs(),
            concurrency: self.concurrency,
        }))
    }

    fn kind(&self) -> &str {
        "exec"
    }
}

pub(crate) struct ExecParser {}

impl ChannelParser for ExecParser {
    fn key(&self) -> &str {
        "exec"
    }

    fn parse(
        &self,
        channel: &spec::Channel,
        context: &ChannelParseContext,
    ) -> Result<Box<dyn ChannelBuilder>, ParseErrors> {
        if channel.transport.fields.contains_key("command") {
            return Err(ParseError::invalid(
                "exec no longer takes a command; set the channel's format to a template \
                          format, or have the effect produce the command as a string, instead",
            )
            .at(["transport", "command"])
            .into());
        }

        let mut builder = ExecBuilder::default();

        if let Some(value) = channel.format.as_ref()
            && let Some(format) = context.parse_format(&["format"], value)?
        {
            builder = builder.format(format);
        }

        if let Some(value) = channel.transport.fields.get("concurrency") {
            match value
                .as_u64()
                .filter(|concurrency| *concurrency >= 1)
                .and_then(|concurrency| usize::try_from(concurrency).ok())
            {
                Some(concurrency) => builder = builder.concurrency(concurrency),
                None => {
                    return Err(ParseError::invalid("must be a positive integer")
                        .at(["transport", "concurrency"])
                        .into());
                }
            }
        }

        Ok(Box::new(builder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::output::{LogRow, OutputSender};
    use serde_json::json;
    use std::sync::mpsc::{self, Receiver};

    fn input(data: Value) -> Input {
        Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 1,
            effect: "ping".into(),
            key: crate::EffectKey::parse("ping"),
            timestamp: Timestamp::now(),
            data,
            metadata: vec![],
        }
    }

    fn exec() -> Box<dyn Channel> {
        exec_with_rows().0
    }

    fn exec_with_rows() -> (Box<dyn Channel>, Receiver<LogRow>) {
        let (tx, rx) = mpsc::channel();
        let channel = Box::new(Exec::builder())
            .build(ChannelBuildContext::new(
                "logger",
                OutputSender::new("logger", tx),
            ))
            .unwrap();
        (channel, rx)
    }

    /// The runs the channel recorded when sent `command`.
    fn send(command: Value) -> Vec<ExecRun> {
        let (mut channel, rx) = exec_with_rows();
        channel.send(&input(command), &SendContext::new()).unwrap();
        rx.try_iter()
            .filter_map(|row| match row {
                LogRow::Exec(run) => Some(run),
                LogRow::Output(_) | LogRow::Metadata(_) | LogRow::Job(_) => None,
            })
            .collect()
    }

    #[test]
    #[cfg(unix)]
    fn runs_string_data_as_its_command() {
        let outputs = exec()
            .send(&input(json!("echo '<a> & \"b\"'")), &SendContext::new())
            .unwrap();
        assert_eq!(
            outputs,
            vec![ChannelOutput::new(Level::Info, "<a> & \"b\"")]
        );
    }

    #[test]
    fn non_string_data_is_an_error_output() {
        let outputs = exec()
            .send(&input(json!({ "a": 1 })), &SendContext::new())
            .unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].level, Level::Error);
    }

    #[test]
    fn records_each_run() {
        let runs = send(json!("echo hi"));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].input_id, 1);
        assert_eq!(runs[0].exit_status, Some(0));
        assert!(runs[0].ended_at >= runs[0].started_at);
    }

    #[test]
    fn records_a_failed_command_with_its_exit_status() {
        let runs = send(json!("exit 3"));
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].exit_status, Some(3));
    }

    #[test]
    fn records_nothing_for_a_command_that_never_ran() {
        assert!(send(json!({ "a": 1 })).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn records_how_long_the_command_ran() {
        let runs = send(json!("sleep 0.2"));
        let ran = runs[0].ended_at.as_millisecond() - runs[0].started_at.as_millisecond();
        assert!(ran >= 200, "ran for {ran}ms");
    }

    /// Sends each command to a proxy's `exec` channel running `concurrency` at once.
    #[cfg(unix)]
    fn run_all(concurrency: usize, commands: &[String]) -> Arc<crate::SqliteLog> {
        let dir = tempfile::TempDir::new().unwrap();
        let log = Arc::new(crate::SqliteLog::in_dir(dir.path()).unwrap());
        let mut proxy = crate::Proxy::builder()
            .log_writer(log.clone())
            .channel("api", Exec::builder().concurrency(concurrency))
            .build()
            .unwrap();
        for (index, command) in commands.iter().enumerate() {
            let input = Input::new(index as u64 + 1, "ping", Timestamp::now(), json!(command));
            proxy.send(&input.channel("api")).unwrap();
        }
        proxy.finish().unwrap();
        log
    }

    #[test]
    #[cfg(unix)]
    fn commands_running_at_once_keep_their_own_results() {
        use crate::LogReader;

        let commands: Vec<_> = (1..=40)
            .map(|n| format!("sleep 0.0{}; echo {n}; exit {}", n % 7, n % 2))
            .collect();
        let log = run_all(8, &commands);

        for n in 1..=40 {
            let data: Vec<_> = log
                .outputs_for_input(n)
                .into_iter()
                .map(|output| output.data)
                .collect();
            assert_eq!(data[0], n.to_string());
            assert_eq!(data.len(), 1 + (n % 2) as usize);
        }
        let mismatched = "SELECT count(*) FROM execs WHERE exit_status IS NOT input_id % 2 OR ended_at < started_at";
        assert_eq!(log.query("SELECT count(*) FROM execs").unwrap(), json!(40));
        assert_eq!(log.query(mismatched).unwrap(), json!(0));
    }

    #[test]
    #[cfg(unix)]
    fn a_command_isnt_held_open_by_others_started_with_it() {
        use crate::LogReader;

        let commands: Vec<_> = (0..40)
            .map(|n| if n % 10 == 0 { "sleep 1" } else { "echo hi" }.to_string())
            .collect();
        let log = run_all(40, &commands);

        let held =
            "SELECT count(*) FROM execs WHERE input_id % 10 != 1 AND ended_at - started_at > 900";
        assert_eq!(log.query(held).unwrap(), json!(0));
    }
}
