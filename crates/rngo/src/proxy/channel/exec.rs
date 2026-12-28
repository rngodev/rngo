use crate::effect::Input;
use crate::error::{BuildErrors, ParseErrors};
use crate::proxy::channel::{
    Channel, ChannelBuildContext, ChannelBuilder, ChannelParseContext, ChannelParser, SendContext,
};
use crate::proxy::format::{Format, FormatBuilder};
use crate::proxy::output::{ChannelOutput, OutputSender};
use crate::{ChannelError, Level, Metadata, ParseError, spec};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::io::{BufRead, BufReader};
use std::process::Stdio;
use std::sync::Arc;

#[derive(Debug)]
pub(crate) struct Exec {
    channel_key: String,
    format: Option<Arc<dyn Format>>,
    outputs: OutputSender,
}

impl Exec {
    pub(crate) fn parser() -> ExecParser {
        ExecParser {}
    }

    pub(crate) fn builder() -> ExecBuilder {
        ExecBuilder::default()
    }
}

impl Channel for Exec {
    fn send(
        &mut self,
        input: &Input,
        context: &SendContext,
    ) -> Result<Vec<ChannelOutput>, ChannelError> {
        let data = match super::render(self.format.as_deref(), input, context) {
            Ok(data) => data,
            Err(output) => return Ok(vec![output]),
        };

        let Value::String(command) = data else {
            return Ok(vec![ChannelOutput::new(
                Level::Error,
                format!("exec needs a string command, got: {data}"),
            )]);
        };

        let started_at = Timestamp::now();
        let output = super::shell(&command)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .map_err(|source| ChannelError::spawn(self.channel_key.clone(), source))?;
        let ended_at = Timestamp::now();
        self.outputs.metadata(
            Metadata::new("exec")
                .segment(&self.channel_key)
                .input_id(input.id)
                .data(json!({
                    "channel": self.channel_key,
                    "started_at": started_at.as_millisecond(),
                    "ended_at": ended_at.as_millisecond(),
                    "exit_status": output.status.code(),
                })),
        );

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

        Ok(outputs)
    }
}

#[derive(Default)]
pub struct ExecBuilder {
    format: Option<Box<dyn FormatBuilder>>,
}

impl ExecBuilder {
    pub fn format(mut self, format: impl FormatBuilder + 'static) -> Self {
        self.format = Some(Box::new(format));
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
        }))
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

        Ok(Box::new(builder))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::proxy::output::{LogRow, OutputSender};
    use std::sync::mpsc::{self, Receiver};

    fn input(data: Value) -> Input {
        Input {
            channel: None,
            references: vec![],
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

    /// The metadata rows the channel wrote.
    fn metadata(rx: &Receiver<LogRow>) -> Vec<Metadata> {
        rx.try_iter()
            .filter_map(|row| match row {
                LogRow::Metadata(metadata) => Some(metadata),
                LogRow::Output(_) => None,
            })
            .collect()
    }

    fn send(command: Value) -> Vec<Metadata> {
        let (mut channel, rx) = exec_with_rows();
        channel.send(&input(command), &SendContext::new()).unwrap();
        metadata(&rx)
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
    fn records_each_run_as_exec_metadata() {
        let rows = send(json!("echo hi"));
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.kind, "exec");
        assert_eq!(row.segment.as_deref(), Some("logger"));
        assert_eq!(row.input_id, Some(1));
        let data = row.data.as_ref().unwrap();
        assert_eq!(data["channel"], "logger");
        assert_eq!(data["exit_status"], 0);
        assert!(data["ended_at"].as_i64().unwrap() >= data["started_at"].as_i64().unwrap());
    }

    #[test]
    fn records_a_failed_command_with_its_exit_status() {
        let rows = send(json!("exit 3"));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].data.as_ref().unwrap()["exit_status"], 3);
    }

    #[test]
    fn records_nothing_for_a_command_that_never_ran() {
        assert!(send(json!({ "a": 1 })).is_empty());
    }

    #[test]
    #[cfg(unix)]
    fn records_how_long_the_command_ran() {
        let rows = send(json!("sleep 0.2"));
        let data = rows[0].data.as_ref().unwrap();
        let ran = data["ended_at"].as_i64().unwrap() - data["started_at"].as_i64().unwrap();
        assert!(ran >= 200, "ran for {ran}ms");
    }
}
