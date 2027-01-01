pub(crate) mod batch;
pub(crate) mod exec;
pub(crate) mod stdout;
pub(crate) mod stream;

pub(crate) use batch::Batch;
pub(crate) use exec::Exec;
pub(crate) use stdout::Stdout;
pub(crate) use stream::Stream;

mod parser;
pub use crate::proxy::output::{ChannelOutput, OutputSender};
pub use parser::{ChannelParseContext, ChannelParser};

use crate::effect::Input;
use crate::error::BuildErrors;
use crate::proxy::format::{Format, FormatBuildContext, FormatBuilder, FormatContext};
use crate::{ChannelError, ExecRun, Level};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

const STDERR_TAIL_LINES: usize = 5;
const READER_JOIN_GRACE: Duration = Duration::from_millis(200);
const READER_POLL_INTERVAL: Duration = Duration::from_millis(5);

/// Where a proxy delivers the inputs of the effects assigned to it.
pub trait Channel: std::fmt::Debug + Send {
    /// Sends one input, formatted by the channel's own format if it has one. The proxy ties
    /// returned outputs to the input.
    fn send(
        &mut self,
        input: &Input,
        context: &SendContext,
    ) -> Result<Vec<ChannelOutput>, ChannelError>;
    /// How many of the channel's inputs may be running at once. Above 1, the proxy sends with
    /// [`Channel::job`] instead of [`Channel::send`].
    fn concurrency(&self) -> usize {
        1
    }
    /// The work of sending `input`, which the proxy runs on a thread of its own, or `None` to send
    /// it with [`Channel::send`] after all.
    fn job(&mut self, _input: &Input, _context: &SendContext) -> Option<Job> {
        None
    }
    /// Delivers anything the channel holds back, such as a partial batch. The proxy calls it
    /// before sending to another channel and before a realtime wait, so inputs sent elsewhere can
    /// rely on this channel's earlier inputs having arrived.
    fn flush(&mut self) -> Result<(), ChannelError> {
        Ok(())
    }
    /// Delivers anything the channel still holds and stops it. Called once, when the proxy
    /// finishes; an error means some inputs never reached their destination.
    fn finish(&mut self) -> Result<(), ChannelError> {
        Ok(())
    }
}

/// Sends one input; see [`Channel::job`].
pub type Job = Box<dyn FnOnce() -> Result<JobResult, ChannelError> + Send>;

/// What came of a [`Job`].
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct JobResult {
    /// The run of the input's command, if it was sent as one.
    pub exec: Option<ExecRun>,
    /// The outputs to tie to the input.
    pub outputs: Vec<ChannelOutput>,
}

impl JobResult {
    pub fn new(outputs: Vec<ChannelOutput>) -> Self {
        JobResult {
            exec: None,
            outputs,
        }
    }

    pub fn exec(mut self, exec: ExecRun) -> Self {
        self.exec = Some(exec);
        self
    }
}

/// What a channel sees when it sends an input.
pub struct SendContext<'a> {
    format_context: FormatContext<'a>,
}

impl<'a> SendContext<'a> {
    pub(crate) fn new() -> Self {
        SendContext {
            format_context: FormatContext::new(),
        }
    }

    /// The context to pass to the channel's format.
    pub fn format_context(&self) -> &FormatContext<'a> {
        &self.format_context
    }
}

/// Builds a [`Channel`] when its proxy is built. A builder gets the key it is added under only
/// then, so it can be made before the key is known.
pub trait ChannelBuilder: Send {
    fn build(
        self: Box<Self>,
        context: ChannelBuildContext,
    ) -> Result<Box<dyn Channel>, BuildErrors>;

    /// The type of the channel's transport, such as `exec`, which the log records.
    fn kind(&self) -> &str;

    /// Whether the channel is interactive: it can report outputs tied to the inputs it's sent,
    /// which a `reference` with `output` needs. Defaults to `true`.
    fn interactive(&self) -> bool {
        true
    }
}

/// What a channel builder gets when its proxy is built.
pub struct ChannelBuildContext<'a> {
    key: &'a str,
    outputs: OutputSender,
    dir: Option<&'a Path>,
    realtime: bool,
}

impl<'a> ChannelBuildContext<'a> {
    pub(crate) fn new(key: &'a str, outputs: OutputSender) -> Self {
        ChannelBuildContext {
            key,
            outputs,
            dir: None,
            realtime: false,
        }
    }

    pub(crate) fn with_dir(mut self, dir: Option<&'a Path>) -> Self {
        self.dir = dir;
        self
    }

    pub(crate) fn with_realtime(mut self, realtime: bool) -> Self {
        self.realtime = realtime;
        self
    }

    /// The directory the channel may write files in, if the proxy was given one
    /// ([`ProxyBuilder::dir`](crate::ProxyBuilder::dir)).
    pub fn dir(&self) -> Option<&'a Path> {
        self.dir
    }

    /// Whether the proxy sends each input only once its timestamp has passed.
    pub fn realtime(&self) -> bool {
        self.realtime
    }

    /// The channel's key, to name it in build errors.
    pub fn key(&self) -> &'a str {
        self.key
    }

    /// Reports outputs outside of [`Channel::send`], such as from a reader thread.
    pub fn outputs(&self) -> OutputSender {
        self.outputs.clone()
    }

    /// The context to build the channel's format with.
    pub fn format_context(&self) -> FormatBuildContext<'a> {
        FormatBuildContext::new(self.key)
    }
}

impl ChannelBuilder for Box<dyn ChannelBuilder> {
    fn build(
        self: Box<Self>,
        context: ChannelBuildContext,
    ) -> Result<Box<dyn Channel>, BuildErrors> {
        (*self).build(context)
    }

    fn kind(&self) -> &str {
        (**self).kind()
    }

    fn interactive(&self) -> bool {
        (**self).interactive()
    }
}

/// Builds a channel's optional format.
fn build_format(
    format: Option<Box<dyn FormatBuilder>>,
    context: &ChannelBuildContext,
) -> Result<Option<Arc<dyn Format>>, BuildErrors> {
    format
        .map(|format| format.build(context.format_context()).map(Arc::from))
        .transpose()
}

/// The value a channel delivers for `input`: its formatted string, or its own `data` without a
/// format. A format failure comes back as the error output to report instead.
pub(crate) fn render(
    format: Option<&dyn Format>,
    input: &Input,
    context: &SendContext,
) -> Result<Value, ChannelOutput> {
    match format.map(|f| f.format(input, context.format_context())) {
        Some(Ok(data)) => Ok(Value::String(data)),
        Some(Err(error)) => Err(ChannelOutput::new(
            Level::Error,
            format!("format failed: {error}"),
        )),
        None => Ok(input.data.clone()),
    }
}

/// Builds a process that runs `command` through the platform shell: `sh -c` on Unix, `cmd /S /C` on
/// Windows (so on Windows, commands are `cmd` syntax). It is placed in its own process group, so a
/// terminal Ctrl-C reaches rngo but not its channel subprocesses.
pub(crate) fn shell(command: &str) -> Command {
    #[cfg(unix)]
    {
        let mut cmd = Command::new("sh");
        cmd.arg("-c").arg(command);
        std::os::unix::process::CommandExt::process_group(&mut cmd, 0);
        cmd
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        let mut cmd = Command::new("cmd");
        // `raw_arg` so std doesn't re-quote the command; `cmd` parses its own command line.
        cmd.args(["/S", "/C"]).raw_arg(format!("\"{command}\""));
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
        cmd
    }
}

/// Spawns `command`, one at a time across threads: macOS can't create a pipe that other children
/// don't inherit in one step, so a child spawned meanwhile could hold this one's output open.
pub(crate) fn spawn(command: &mut Command) -> io::Result<Child> {
    static SPAWN: Mutex<()> = Mutex::new(());
    let _guard = SPAWN.lock().unwrap_or_else(PoisonError::into_inner);
    command.spawn()
}

/// Quotes `arg` as one argument for the shell [`shell`] runs commands in: single-quoted for `sh`,
/// double-quoted for `cmd` and the Microsoft C runtime's argument parsing. Fails on a NUL, and on
/// Windows on a line break, which no quoting can carry.
pub(crate) fn quote_arg(arg: &str) -> Result<String, String> {
    if arg.contains('\0') {
        return Err("can't quote a value containing a NUL character".into());
    }
    #[cfg(unix)]
    {
        Ok(format!("'{}'", arg.replace('\'', r"'\''")))
    }
    #[cfg(windows)]
    {
        if arg.contains(['\n', '\r']) {
            return Err("can't quote a value containing a line break for cmd".into());
        }
        let mut quoted = String::from("\"");
        let mut backslashes = 0;
        for c in arg.chars() {
            match c {
                '\\' => backslashes += 1,
                '"' => {
                    quoted.extend(std::iter::repeat_n('\\', backslashes));
                    quoted.push('"');
                    backslashes = 0;
                }
                '%' => {
                    quoted.push_str("%%cd:~,");
                    backslashes = 0;
                }
                _ => backslashes = 0,
            }
            quoted.push(c);
        }
        quoted.extend(std::iter::repeat_n('\\', backslashes));
        quoted.push('"');
        Ok(quoted)
    }
}

/// The last lines a command wrote to stderr, kept for its exit error.
#[derive(Clone, Debug, Default)]
pub(crate) struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    pub(crate) fn push(&self, line: &str) {
        if let Ok(mut tail) = self.0.lock() {
            if tail.len() == STDERR_TAIL_LINES {
                tail.pop_front();
            }
            tail.push_back(line.to_string());
        }
    }

    /// The kept lines, joined by newlines.
    pub(crate) fn text(&self) -> String {
        self.0
            .lock()
            .map(|tail| tail.iter().cloned().collect::<Vec<_>>().join("\n"))
            .unwrap_or_default()
    }
}

/// Reports each non-empty line of `pipe` as an output at `level`, keeping it in `tail` if given.
fn spawn_reader(
    pipe: impl std::io::Read + Send + 'static,
    level: Level,
    outputs: OutputSender,
    tail: Option<StderrTail>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        for line in BufReader::new(pipe).lines().map_while(Result::ok) {
            if !line.is_empty() {
                if let Some(tail) = &tail {
                    tail.push(&line);
                }
                outputs.send(ChannelOutput::new(level, line));
            }
        }
    })
}

/// Starts reader threads for `child`'s piped stdout (info) and stderr (error, kept in `tail`).
fn spawn_readers(
    child: &mut std::process::Child,
    outputs: &OutputSender,
    tail: &StderrTail,
) -> Vec<JoinHandle<()>> {
    let mut readers = vec![];
    if let Some(stdout) = child.stdout.take() {
        readers.push(spawn_reader(stdout, Level::Info, outputs.clone(), None));
    }
    if let Some(stderr) = child.stderr.take() {
        readers.push(spawn_reader(
            stderr,
            Level::Error,
            outputs.clone(),
            Some(tail.clone()),
        ));
    }
    readers
}

/// Joins reader threads that finish within a short grace period and abandons the rest, such as
/// one stuck on a pipe an orphaned grandchild keeps open.
pub(crate) fn join_readers(readers: &mut Vec<JoinHandle<()>>) {
    let deadline = Instant::now() + READER_JOIN_GRACE;
    for handle in readers.drain(..) {
        while !handle.is_finished() && Instant::now() < deadline {
            thread::sleep(READER_POLL_INTERVAL);
        }
        if handle.is_finished() {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ARG_FILE_VAR: &str = "RNGO_TEST_ARG_FILE";

    /// Run by `quoted_args_reach_the_program_unchanged` in a child process: writes its last
    /// argument to the file named by `RNGO_TEST_ARG_FILE`.
    #[test]
    #[ignore]
    fn write_last_arg() {
        if let Ok(path) = std::env::var(ARG_FILE_VAR) {
            std::fs::write(path, std::env::args().next_back().unwrap()).unwrap();
        }
    }

    #[test]
    fn quoted_args_reach_the_program_unchanged() {
        let exe = std::env::current_exe().unwrap();
        let test = format!("{}::write_last_arg", module_path!());
        let test = test.strip_prefix("rngo::").unwrap();
        let mut values = vec![
            "plain",
            "",
            "two words",
            "it's",
            "\"double\"",
            "'single' and \"double\"",
            "$HOME ${HOME} $(id) `id`",
            "%PATH% %% 100%",
            "!PATH! ^ & | < > ( ) ;",
            r"back\slash",
            r"trailing\",
            r#"\"escaped\""#,
            r#"{"a":"b c","d":[1,"it's"]}"#,
            "héllo ✓",
            "*?[a]",
        ];
        if cfg!(unix) {
            values.push("line\nbreak");
        }
        let dir = tempfile::tempdir().unwrap();
        for (i, value) in values.into_iter().enumerate() {
            let path = dir.path().join(i.to_string());
            let command = format!(
                "{} --ignored --exact {test} --quiet {}",
                quote_arg(exe.to_str().unwrap()).unwrap(),
                quote_arg(value).unwrap()
            );
            let status = shell(&command)
                .env(ARG_FILE_VAR, &path)
                .stdout(std::process::Stdio::null())
                .status()
                .unwrap();
            assert!(status.success(), "{command}");
            assert_eq!(std::fs::read_to_string(&path).unwrap(), value, "{command}");
        }
    }

    #[test]
    fn quote_arg_rejects_a_nul() {
        assert!(quote_arg("a\0b").is_err());
    }

    #[cfg(unix)]
    #[test]
    fn quote_arg_single_quotes_for_sh() {
        assert_eq!(quote_arg("it's").unwrap(), r"'it'\''s'");
        assert_eq!(quote_arg("").unwrap(), "''");
    }

    #[cfg(windows)]
    #[test]
    fn quote_arg_double_quotes_for_cmd() {
        assert_eq!(quote_arg(r#"a "b""#).unwrap(), r#""a ""b""""#);
        assert_eq!(quote_arg(r"c\").unwrap(), r#""c\\""#);
        assert_eq!(quote_arg("50%").unwrap(), r#""50%%cd:~,%""#);
        assert!(quote_arg("line\nbreak").is_err());
    }
}
