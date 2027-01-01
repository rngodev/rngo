use crate::effect::Input;
use crate::error::{BuildErrors, ParseErrors};
use crate::proxy::channel::{
    Channel, ChannelBuildContext, ChannelBuilder, ChannelParseContext, ChannelParser, SendContext,
    StderrTail,
};
use crate::proxy::format::{Format, FormatBuilder};
use crate::proxy::output::{ChannelOutput, OutputSender};
use crate::{BatchTarget, BuildError, ChannelError, Level, Metadata, ParseError, spec};
use jiff::Timestamp;
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs::{self, File};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

/// The most inputs a batch holds when the channel sets no `size`.
pub(crate) const DEFAULT_SIZE: usize = 10_000;

/// The environment variable that holds the path of the batch file a command loads.
const BATCH_FILE_VAR: &str = "RNGO_BATCH_FILE";
/// The environment variable that holds the effect of a file split by effect.
const BATCH_EFFECT_VAR: &str = "RNGO_BATCH_EFFECT";
/// The environment variable that holds the table of a file split by effect.
const BATCH_TABLE_VAR: &str = "RNGO_BATCH_TABLE";
/// The environment variable that holds the comma-separated columns of a file split by effect.
const BATCH_COLUMNS_VAR: &str = "RNGO_BATCH_COLUMNS";
/// The environment variable that holds the table of a file split by effect, double-quoted.
const BATCH_TABLE_QUOTED_VAR: &str = "RNGO_BATCH_TABLE_QUOTED";
/// The environment variable that holds the columns of a file split by effect, each double-quoted.
const BATCH_COLUMNS_QUOTED_VAR: &str = "RNGO_BATCH_COLUMNS_QUOTED";

#[derive(Debug)]
pub(crate) struct Batch {
    channel_key: String,
    format: Option<Arc<dyn Format>>,
    command: String,
    size: usize,
    dir: PathBuf,
    outputs: OutputSender,
    split: Option<Split>,
    next_number: u64,
    open: Option<OpenBatch>,
}

/// How a batch split by effect names and orders its files.
#[derive(Debug, Default)]
struct Split {
    tables: HashMap<String, String>,
    parents: BTreeMap<String, BTreeSet<String>>,
}

/// Which file of the open batch an input goes to: one for all inputs, or one per effect and
/// column list when split.
type FileKey = Option<(String, Vec<String>)>;

#[derive(Debug)]
struct OpenBatch {
    number: u64,
    files: Vec<BatchFile>,
    /// The latest file for each key.
    index: HashMap<FileKey, usize>,
    /// The latest file for each effect.
    latest: HashMap<String, usize>,
    inputs: usize,
}

#[derive(Debug)]
struct BatchFile {
    file: File,
    path: PathBuf,
    effect: Option<String>,
    columns: Vec<String>,
    inputs: usize,
    first_input_id: u64,
    last_input_id: u64,
}

/// A written batch file waiting for its command.
#[derive(Debug)]
struct PendingFile {
    path: PathBuf,
    effect: Option<String>,
    columns: Vec<String>,
    inputs: usize,
    first_input_id: u64,
    last_input_id: u64,
}

impl Batch {
    pub(crate) fn parser() -> BatchParser {
        BatchParser {}
    }

    pub(crate) fn builder() -> BatchBuilder {
        BatchBuilder::default()
    }

    fn write_error(&self, source: std::io::Error) -> ChannelError {
        ChannelError::write(self.channel_key.clone(), source)
    }

    /// The path of batch `number`: its file, or the directory of its files when split by effect.
    fn batch_path(&self, number: u64) -> PathBuf {
        self.dir.join(format!("{number:08}"))
    }

    /// The index of the open batch's file for `input`, opening the batch and file as needed.
    fn file_for(&mut self, input: &Input) -> Result<usize, ChannelError> {
        let key: FileKey = self
            .split
            .as_ref()
            .map(|_| (input.effect.clone(), columns(&input.data)));

        if self.open.is_none() {
            fs::create_dir_all(&self.dir).map_err(|e| self.write_error(e))?;
            self.next_number += 1;
            while self.batch_path(self.next_number).exists() {
                self.next_number += 1;
            }
            self.open = Some(OpenBatch {
                number: self.next_number,
                files: vec![],
                index: HashMap::new(),
                latest: HashMap::new(),
                inputs: 0,
            });
        }
        let number = self.open.as_ref().expect("a batch is open").number;
        let open = self.open.as_ref().expect("a batch is open");
        let reusable = open.index.get(&key).copied().filter(|&index| match &key {
            Some((effect, _)) if self.keeps_order(effect) => {
                open.latest.get(effect) == Some(&index)
            }
            _ => true,
        });
        if let Some(index) = reusable {
            return Ok(index);
        }

        let (file, path) = match &key {
            None => {
                let path = self.batch_path(number);
                let file = File::create_new(&path).map_err(|e| self.write_error(e))?;
                (file, path)
            }
            Some((effect, _)) => {
                let dir = self.batch_path(number);
                fs::create_dir_all(&dir).map_err(|e| self.write_error(e))?;
                create_numbered(&dir, &file_name(effect)).map_err(|e| self.write_error(e))?
            }
        };

        let open = self.open.as_mut().expect("a batch is open");
        let (effect, columns) = match key.clone() {
            Some((effect, columns)) => (Some(effect), columns),
            None => (None, vec![]),
        };
        open.files.push(BatchFile {
            file,
            path,
            effect,
            columns,
            inputs: 0,
            first_input_id: 0,
            last_input_id: 0,
        });
        let index = open.files.len() - 1;
        if let Some((effect, _)) = &key {
            open.latest.insert(effect.clone(), index);
        }
        open.index.insert(key, index);
        Ok(index)
    }

    /// Whether `effect` references itself, so its inputs must load in order across its files:
    /// a change of column list starts a new file rather than going back to an earlier one.
    fn keeps_order(&self, effect: &str) -> bool {
        self.split
            .as_ref()
            .and_then(|split| split.parents.get(effect))
            .is_some_and(|parents| parents.contains(effect))
    }

    /// Runs the command on each file of the open batch, if any, parents first when split;
    /// deletes each file once its command succeeds and stops at the first that fails.
    fn deliver(&mut self) -> Result<(), ChannelError> {
        let Some(OpenBatch { number, files, .. }) = self.open.take() else {
            return Ok(());
        };
        let mut files: Vec<PendingFile> = files
            .into_iter()
            .map(|file| PendingFile {
                path: file.path,
                effect: file.effect,
                columns: file.columns,
                inputs: file.inputs,
                first_input_id: file.first_input_id,
                last_input_id: file.last_input_id,
            })
            .collect();

        if let Some(split) = &self.split {
            let order = load_order(
                &split.parents,
                files.iter().filter_map(|file| file.effect.as_deref()),
            );
            let rank: HashMap<&str, usize> = order
                .iter()
                .enumerate()
                .map(|(rank, effect)| (effect.as_str(), rank))
                .collect();
            files.sort_by_key(|file| file.effect.as_deref().map(|effect| rank[effect]));
        }

        for file in &files {
            self.load(number, file)?;
        }

        if self.split.is_some() {
            let dir = self.batch_path(number);
            if let Err(error) = fs::remove_dir(&dir) {
                self.warn(format!(
                    "failed to delete batch directory {}: {error}",
                    dir.display()
                ));
            }
        }
        Ok(())
    }

    /// Runs the command on `file` of batch `number`, writes its `batch` metadata row, then
    /// deletes it.
    fn load(&self, number: u64, file: &PendingFile) -> Result<(), ChannelError> {
        let stdin = File::open(&file.path).map_err(|e| self.write_error(e))?;
        let mut command = super::shell(&self.command);
        command.env(BATCH_FILE_VAR, &file.path);
        let table = file.effect.as_deref().map(|effect| self.table(effect));
        if let (Some(effect), Some(table)) = (&file.effect, &table) {
            command
                .env(BATCH_EFFECT_VAR, effect)
                .env(BATCH_TABLE_VAR, table)
                .env(BATCH_COLUMNS_VAR, file.columns.join(","))
                .env(BATCH_TABLE_QUOTED_VAR, quote_identifier(table))
                .env(
                    BATCH_COLUMNS_QUOTED_VAR,
                    file.columns
                        .iter()
                        .map(|column| quote_identifier(column))
                        .collect::<Vec<_>>()
                        .join(","),
                );
        }
        let started_at = Timestamp::now();
        command
            .stdin(stdin)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = super::spawn(&mut command)
            .map_err(|source| ChannelError::spawn(self.channel_key.clone(), source))?;

        let tail = StderrTail::default();
        let mut readers = super::spawn_readers(&mut child, &self.outputs, &tail);
        let status = child.wait();
        super::join_readers(&mut readers);
        let status = status.map_err(|e| self.write_error(e))?;
        let mut row = Metadata::new("batch")
            .channel(&self.channel_key)
            .data(json!({
                "batch": number,
                "table": table,
                "first_input_id": file.first_input_id,
                "last_input_id": file.last_input_id,
                "size": file.inputs,
                "started_at": started_at.as_millisecond(),
                "ended_at": Timestamp::now().as_millisecond(),
                "exit_status": status.code(),
            }));
        if let Some(effect) = &file.effect {
            row = row.effect(effect);
        }
        self.outputs.metadata(row);

        if !status.success() {
            let error = ChannelError::batch(
                self.channel_key.clone(),
                status.to_string(),
                file.inputs,
                tail.text(),
                &file.path,
            );
            return Err(match (&file.effect, table) {
                (Some(effect), Some(table)) => {
                    error.with_batch_target(BatchTarget::new(effect, table))
                }
                _ => error,
            });
        }

        if let Err(error) = fs::remove_file(&file.path) {
            self.warn(format!(
                "failed to delete batch file {}: {error}",
                file.path.display()
            ));
        }
        Ok(())
    }

    /// The table `effect`'s files load into: its `metadata.table`, else its key.
    fn table(&self, effect: &str) -> String {
        self.split
            .as_ref()
            .and_then(|split| split.tables.get(effect))
            .map_or_else(|| effect.to_string(), String::clone)
    }

    fn warn(&self, message: String) {
        self.outputs
            .send(ChannelOutput::new(Level::Warning, message));
    }
}

impl Channel for Batch {
    fn send(
        &mut self,
        input: &Input,
        context: &SendContext,
    ) -> Result<Vec<ChannelOutput>, ChannelError> {
        let data = match super::render(self.format.as_deref(), input, context) {
            Ok(data) => data,
            Err(output) => return Ok(vec![output]),
        };
        let line = match data {
            Value::String(s) => s + "\n",
            other => format!("{other}\n"),
        };

        let index = self.file_for(input)?;
        let open = self.open.as_mut().expect("a batch is open");
        let file = &mut open.files[index];
        let written = file
            .file
            .write_all(line.as_bytes())
            .and_then(|()| file.file.flush());
        if file.inputs == 0 {
            file.first_input_id = input.id;
        }
        file.last_input_id = input.id;
        file.inputs += 1;
        open.inputs += 1;
        let full = open.inputs >= self.size;
        written.map_err(|e| self.write_error(e))?;

        if full {
            self.deliver()?;
        }
        Ok(vec![])
    }

    fn flush(&mut self) -> Result<(), ChannelError> {
        self.deliver()
    }

    fn finish(&mut self) -> Result<(), ChannelError> {
        self.deliver()
    }
}

/// The top-level keys of `data`, the columns of its file; none if it isn't an object.
fn columns(data: &Value) -> Vec<String> {
    match data {
        Value::Object(map) => map.keys().cloned().collect(),
        _ => vec![],
    }
}

/// `effect` as a file name, with anything but ASCII letters, digits, `-` and `_` replaced by `_`.
fn file_name(effect: &str) -> String {
    let name: String = effect
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if name.is_empty() { "_".into() } else { name }
}

/// Creates a new file named `name` in `dir`, or `name-1`, `name-2`, ... if taken.
fn create_numbered(dir: &Path, name: &str) -> std::io::Result<(File, PathBuf)> {
    let mut n = 0;
    loop {
        let path = if n == 0 {
            dir.join(name)
        } else {
            dir.join(format!("{name}-{n}"))
        };
        match File::create_new(&path) {
            Ok(file) => return Ok((file, path)),
            Err(error) if error.kind() == ErrorKind::AlreadyExists => n += 1,
            Err(error) => return Err(error),
        }
    }
}

/// `name` as a double-quoted SQL identifier, with any `"` in it doubled.
fn quote_identifier(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// `effects` and every effect in `parents`, each after its parents (`parents[effect]`), ties
/// in key order. Effects caught in a cycle, and those waiting on one, come last in key order.
fn load_order<'a>(
    parents: &BTreeMap<String, BTreeSet<String>>,
    effects: impl IntoIterator<Item = &'a str>,
) -> Vec<String> {
    let mut nodes: BTreeSet<&str> = effects.into_iter().collect();
    for (effect, effect_parents) in parents {
        nodes.insert(effect);
        nodes.extend(effect_parents.iter().map(String::as_str));
    }

    let mut waiting: BTreeMap<&str, usize> = BTreeMap::new();
    let mut children: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
    for &node in &nodes {
        let node_parents = parents.get(node).into_iter().flatten();
        let mut count = 0;
        for parent in node_parents.filter(|parent| parent.as_str() != node) {
            children.entry(parent).or_default().push(node);
            count += 1;
        }
        waiting.insert(node, count);
    }

    let mut ready: BTreeSet<&str> = waiting
        .iter()
        .filter(|(_, count)| **count == 0)
        .map(|(node, _)| *node)
        .collect();
    let mut order = vec![];
    while let Some(node) = ready.pop_first() {
        order.push(node.to_string());
        waiting.remove(node);
        for &child in children.get(node).into_iter().flatten() {
            if let Some(count) = waiting.get_mut(child) {
                *count -= 1;
                if *count == 0 {
                    ready.insert(child);
                }
            }
        }
    }
    order.extend(waiting.keys().map(|node| node.to_string()));
    order
}

/// The effects each effect references, through `reference` generators (including those inside
/// named custom generator types) and effect triggers, including an effect's reference to itself.
pub(crate) fn effect_references(spec: &spec::Spec) -> BTreeMap<String, BTreeSet<String>> {
    let mut references = BTreeMap::new();
    for (key, effect) in &spec.effects {
        let mut parents = BTreeSet::new();
        let mut visited = BTreeSet::new();
        if let Ok(generator) = serde_json::to_value(&effect.generator) {
            collect_references(&generator, spec, &mut visited, &mut parents);
        }
        if let Some(spec::TriggerUnion::Full(spec::Trigger::Effect { key: parent })) =
            &effect.trigger
        {
            parents.insert(parent.clone());
        }
        if !parents.is_empty() {
            references.insert(key.clone(), parents);
        }
    }
    references
}

/// Adds the effects `value`'s `reference` generators name to `parents`, following custom
/// generator types not yet in `visited`.
fn collect_references(
    value: &Value,
    spec: &spec::Spec,
    visited: &mut BTreeSet<String>,
    parents: &mut BTreeSet<String>,
) {
    match value {
        Value::Object(map) => {
            if let Some(Value::String(kind)) = map.get("type") {
                if kind == "reference"
                    && let Some(Value::String(effect)) = map.get("effect")
                {
                    parents.insert(effect.clone());
                }
                if let Some(custom) = spec.generators.get(kind)
                    && visited.insert(kind.clone())
                    && let Ok(generator) = serde_json::to_value(&custom.generator)
                {
                    collect_references(&generator, spec, visited, parents);
                }
            }
            for value in map.values() {
                collect_references(value, spec, visited, parents);
            }
        }
        Value::Array(values) => {
            for value in values {
                collect_references(value, spec, visited, parents);
            }
        }
        _ => {}
    }
}

/// Builds a `batch` channel, which appends inputs to a file and loads each full file with its
/// command.
///
/// `stream` sends each statement on its own, so each one is a round trip and a commit. To load
/// many backdated inputs, use `batch` instead: it appends inputs to numbered files under the
/// proxy's [`dir`](crate::ProxyBuilder::dir) (a temporary directory if unset) and runs its
/// [`command`](Self::command) once per file (every [`size`](Self::size) inputs, 10,000 by
/// default, and once more at [`finish`](crate::Proxy::finish)), with the file's path in
/// `RNGO_BATCH_FILE` and its contents on stdin. It also loads a partial batch before the proxy
/// sends an input to another channel or waits in realtime, so an input on another channel (such
/// as an API call reading a row) finds what it depends on; a spec that switches channels often
/// therefore loads small batches. A command that exits non-zero fails the run, and its file is
/// kept. With `psql`, `-1` makes each batch one transaction, and `ON_ERROR_STOP` is needed for it
/// to fail at all: without it, `psql` exits 0 after a failed statement and the batch rolls back
/// silently.
///
/// ```text
/// psql -X -q -1 -v ON_ERROR_STOP=1 -f "$RNGO_BATCH_FILE" "$DATABASE_URL"
/// ```
///
/// # Bulk loading
///
/// Even batched, `INSERT`s cost one round trip per row. Bulk loaders such as Postgres `COPY`,
/// MySQL `LOAD DATA LOCAL INFILE`, SQLite `.import` and DuckDB `read_csv` read a whole file at
/// once, but expect one CSV file per table. For them, use
/// [`csv_format`](crate::build::csv_format) and [`split_by_effect`](Self::split_by_effect). Each
/// batch then writes one file per effect and column list ([`size`](Self::size) still counts the
/// whole batch) and runs the command once per file, with more variables:
///
/// - `RNGO_BATCH_EFFECT`: the effect key.
/// - `RNGO_BATCH_TABLE`: the effect's `metadata.table` in a spec
///   ([`effect_table`](Self::effect_table) in Rust), else the effect key.
/// - `RNGO_BATCH_COLUMNS`: the file's columns, comma-separated and unquoted.
/// - `RNGO_BATCH_TABLE_QUOTED` and `RNGO_BATCH_COLUMNS_QUOTED`: the same table and columns, each
///   name in double quotes with any `"` in it doubled (`"Posts"`, `"id","createdAt"`).
///
/// ```text
/// psql -X -v ON_ERROR_STOP=1 "$DATABASE_URL" -c "\copy $RNGO_BATCH_TABLE_QUOTED ($RNGO_BATCH_COLUMNS_QUOTED) FROM pstdin WITH (FORMAT csv)"
/// ```
///
/// `FROM pstdin` reads the file from `psql`'s stdin, so the command needs no path; use
/// `RNGO_BATCH_FILE` for loaders that only read files, such as SQLite `.import` and DuckDB
/// `read_csv`. On Neon, use the direct (non-pooled) connection string for bulk loads.
///
/// # Quoting
///
/// Postgres folds unquoted names to lowercase, so use the quoted variables for mixed-case tables
/// or columns. Quoted names are case-sensitive: `metadata.table` and the keys of the effect's
/// data must then match the database's names exactly (`authors`, not `AUTHORS`). Double quotes
/// also quote names in SQLite and DuckDB; MySQL uses backticks by default, so build its names
/// from the unquoted variables. On Windows the command runs under `cmd`, which can't nest the
/// quoted names inside a double-quoted argument such as `psql -c "..."`: read them from a script
/// instead.
///
/// # Load order
///
/// Files load parents first: an effect's files load after those of every effect it references
/// through a `reference` generator or an effect trigger, so foreign keys hold (in Rust, or for
/// references a custom Rust generator makes, declare them with
/// [`load_after`](Self::load_after)). An effect that references itself loads its rows in input
/// order: when its column list changes, it starts a new file instead of going back to an earlier
/// one. Each file means one command run, so keep an effect's columns the same on every row:
/// rather than a top-level `select` between objects of different shapes, use one object whose
/// optional fields are `null` (a `select` between a `null` constant and a value), which loads as
/// `NULL`.
///
/// A batch split by effect isn't one transaction: if a file fails, the run stops with an error
/// naming its effect and table, files already loaded stay loaded and are deleted, and the failed
/// file and those after it are kept. For effects that reference each other in a cycle, make the
/// foreign keys `DEFERRABLE INITIALLY DEFERRED` and load the cycle's files in one transaction
/// yourself, or drop the constraints for the load.
#[derive(Default)]
pub struct BatchBuilder {
    command: Option<String>,
    size: Option<usize>,
    format: Option<Box<dyn FormatBuilder>>,
    split: bool,
    tables: HashMap<String, String>,
    parents: BTreeMap<String, BTreeSet<String>>,
}

impl BatchBuilder {
    pub fn format(mut self, format: impl FormatBuilder + 'static) -> Self {
        self.format = Some(Box::new(format));
        self
    }

    /// The shell command run on each batch. It gets the batch file's path in `RNGO_BATCH_FILE`
    /// and its contents on stdin.
    pub fn command(mut self, value: impl Into<String>) -> Self {
        self.command = Some(value.into());
        self
    }

    /// The most inputs a batch holds before it is sent (10,000 by default), across all its files.
    /// The proxy also sends a partial batch before sending to another channel or waiting.
    pub fn size(mut self, size: usize) -> Self {
        self.size = Some(size);
        self
    }

    /// Writes one file per effect and column list instead of one per batch, and runs the command
    /// once per file, parents first, with `RNGO_BATCH_EFFECT`, `RNGO_BATCH_TABLE` and
    /// `RNGO_BATCH_COLUMNS` (comma-separated) set, plus `RNGO_BATCH_TABLE_QUOTED` and
    /// `RNGO_BATCH_COLUMNS_QUOTED` with each name double-quoted for SQL. See
    /// [Bulk loading](Self#bulk-loading) and [Load order](Self#load-order).
    pub fn split_by_effect(mut self) -> Self {
        self.split = true;
        self
    }

    /// Sets `RNGO_BATCH_TABLE` (and `RNGO_BATCH_TABLE_QUOTED`) to `table` for `effect`'s files
    /// instead of the effect key. Only used with [`split_by_effect`](Self::split_by_effect).
    pub fn effect_table(mut self, effect: impl Into<String>, table: impl Into<String>) -> Self {
        self.tables.insert(effect.into(), table.into());
        self
    }

    /// Loads `effect`'s files after `parent`'s, such as when `effect` references `parent`. With
    /// `parent` the same as `effect`, its inputs load in order even across column lists. Only used
    /// with [`split_by_effect`](Self::split_by_effect).
    pub fn load_after(mut self, effect: impl Into<String>, parent: impl Into<String>) -> Self {
        self.parents
            .entry(effect.into())
            .or_default()
            .insert(parent.into());
        self
    }
}

impl ChannelBuilder for BatchBuilder {
    fn build(
        self: Box<Self>,
        context: ChannelBuildContext,
    ) -> Result<Box<dyn Channel>, BuildErrors> {
        let channel_key = context.key();
        let Some(command) = self.command else {
            return Err(BuildError::channel(channel_key, "command not specified").into());
        };
        let size = self.size.unwrap_or(DEFAULT_SIZE);
        if size == 0 {
            return Err(BuildError::channel(channel_key, "size must be positive").into());
        }
        let format = super::build_format(self.format, &context)?;

        let base = match context.dir() {
            Some(dir) => dir.to_path_buf(),
            None => temp_dir(),
        };
        let dir = std::path::absolute(&base)
            .unwrap_or(base)
            .join("batches")
            .join(channel_key);

        Ok(Box::new(Batch {
            channel_key: channel_key.to_string(),
            format,
            command,
            size,
            dir,
            outputs: context.outputs(),
            split: self.split.then_some(Split {
                tables: self.tables,
                parents: self.parents,
            }),
            next_number: 0,
            open: None,
        }))
    }

    fn kind(&self) -> &str {
        "batch"
    }

    fn interactive(&self) -> bool {
        false
    }
}

/// A new directory name under the system's temporary directory, for a proxy given none.
fn temp_dir() -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    Path::new(&std::env::temp_dir()).join(format!("rngo-{}-{nanos}", std::process::id()))
}

pub(crate) struct BatchParser {}

impl ChannelParser for BatchParser {
    fn key(&self) -> &str {
        "batch"
    }

    fn parse(
        &self,
        channel: &spec::Channel,
        context: &ChannelParseContext,
    ) -> Result<Box<dyn ChannelBuilder>, ParseErrors> {
        let command = match channel.transport.fields.get("command") {
            Some(Value::String(command)) => command,
            Some(_) => {
                return Err(ParseError::invalid("must be a string")
                    .at(["transport", "command"])
                    .into());
            }
            None => {
                return Err(ParseError::invalid("is required for a batch channel")
                    .at(["transport", "command"])
                    .into());
            }
        };

        let mut builder = BatchBuilder::default().command(command);

        if let Some(value) = channel.transport.fields.get("size") {
            match value
                .as_u64()
                .filter(|size| *size >= 1)
                .and_then(|size| usize::try_from(size).ok())
            {
                Some(size) => builder = builder.size(size),
                None => {
                    return Err(ParseError::invalid("must be a positive integer")
                        .at(["transport", "size"])
                        .into());
                }
            }
        }

        match channel.transport.fields.get("split") {
            None => {}
            Some(Value::String(split)) if split == "effect" => {
                let spec = context.spec();
                builder = builder.split_by_effect();
                for (key, effect) in &spec.effects {
                    if let Some(table) = effect
                        .metadata
                        .as_ref()
                        .and_then(|metadata| metadata.get("table"))
                        .and_then(Value::as_str)
                    {
                        builder = builder.effect_table(key, table);
                    }
                }
                for (effect, parents) in effect_references(spec) {
                    for parent in parents {
                        builder = builder.load_after(effect.clone(), parent);
                    }
                }
            }
            Some(_) => {
                return Err(ParseError::invalid("must be \"effect\"")
                    .at(["transport", "split"])
                    .into());
            }
        }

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
    use crate::build;
    use crate::proxy::output::{LogRow, Output};
    use jiff::Timestamp;
    use serde_json::json;
    use std::sync::mpsc::{self, Receiver};
    use tempfile::TempDir;

    #[cfg(unix)]
    #[derive(Debug)]
    struct FailOnEvenIds;

    #[cfg(unix)]
    impl Format for FailOnEvenIds {
        fn format(
            &self,
            input: &Input,
            _context: &crate::format::FormatContext,
        ) -> Result<String, crate::FormatError> {
            if input.id.is_multiple_of(2) {
                Err(crate::FormatError::Render("boom".into()))
            } else {
                Ok(input.id.to_string())
            }
        }
    }

    fn input(id: u64, data: Value) -> Input {
        Input::new(id, "user", Timestamp::now(), data)
    }

    fn batch(
        builder: BatchBuilder,
        dir: &Path,
        realtime: bool,
    ) -> (Box<dyn Channel>, Receiver<LogRow>) {
        let (tx, rx) = mpsc::channel();
        let channel = Box::new(builder)
            .build(
                ChannelBuildContext::new("db", OutputSender::new("db", tx))
                    .with_dir(Some(dir))
                    .with_realtime(realtime),
            )
            .unwrap();
        (channel, rx)
    }

    fn send(channel: &mut Box<dyn Channel>, id: u64) -> Result<Vec<ChannelOutput>, ChannelError> {
        channel.send(&input(id, json!({ "id": id })), &SendContext::new())
    }

    fn batches(dir: &Path) -> Vec<PathBuf> {
        let Ok(entries) = fs::read_dir(dir.join("batches/db")) else {
            return vec![];
        };
        let mut paths: Vec<_> = entries.map(|e| e.unwrap().path()).collect();
        paths.sort();
        paths
    }

    #[cfg(unix)]
    #[test]
    fn sends_a_batch_once_it_reaches_size_and_deletes_its_file() {
        let dir = TempDir::new().unwrap();
        let loaded = dir.path().join("loaded");
        let command = format!("cat >> {}", loaded.display());
        let (mut channel, _rx) = batch(build::batch().command(command).size(2), dir.path(), false);

        send(&mut channel, 1).unwrap();
        assert_eq!(batches(dir.path()).len(), 1);
        assert!(!loaded.exists());

        send(&mut channel, 2).unwrap();
        assert!(batches(dir.path()).is_empty());
        assert_eq!(
            fs::read_to_string(&loaded).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n"
        );

        send(&mut channel, 3).unwrap();
        channel.finish().unwrap();
        assert!(batches(dir.path()).is_empty());
        assert!(
            fs::read_to_string(&loaded)
                .unwrap()
                .ends_with("{\"id\":3}\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_command_gets_the_file_path_in_an_environment_variable() {
        let dir = TempDir::new().unwrap();
        let loaded = dir.path().join("loaded");
        let command = format!("cp \"$RNGO_BATCH_FILE\" {}", loaded.display());
        let (mut channel, _rx) = batch(build::batch().command(command), dir.path(), false);

        send(&mut channel, 1).unwrap();
        channel.finish().unwrap();
        assert_eq!(fs::read_to_string(&loaded).unwrap(), "{\"id\":1}\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_batch_keeps_its_file_and_says_why() {
        let dir = TempDir::new().unwrap();
        let (mut channel, _rx) = batch(
            build::batch().command("cat > /dev/null; echo 'no such table' >&2; exit 3"),
            dir.path(),
            false,
        );

        send(&mut channel, 1).unwrap();
        send(&mut channel, 2).unwrap();
        let error = channel.finish().unwrap_err();

        let kept = batches(dir.path());
        assert_eq!(kept.len(), 1);
        let message = error.to_string();
        assert!(message.contains("channel `db`"), "{message}");
        assert!(message.contains("exit status: 3"), "{message}");
        assert!(message.contains("batch of 2 inputs"), "{message}");
        assert!(message.contains("no such table"), "{message}");
        assert!(
            message.contains(&kept[0].display().to_string()),
            "{message}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn flush_sends_a_partial_batch_and_realtime_keeps_the_size() {
        let dir = TempDir::new().unwrap();
        let loaded = dir.path().join("loaded");
        let command = format!("cat >> {}; echo loaded", loaded.display());
        let (mut channel, rx) = batch(build::batch().command(command).size(10), dir.path(), true);

        send(&mut channel, 1).unwrap();
        send(&mut channel, 2).unwrap();
        assert!(!loaded.exists());

        channel.flush().unwrap();
        assert_eq!(
            fs::read_to_string(&loaded).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n"
        );
        assert!(batches(dir.path()).is_empty());
        channel.flush().unwrap();

        let (outputs, rows) = drain(&rx);
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].data, "loaded");
        assert_eq!(outputs[0].input_id, None);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["size"], 2);
    }

    /// The outputs and the `data` of the `batch` metadata rows the channel sent, each with its `effect`, in order.
    fn drain(rx: &Receiver<LogRow>) -> (Vec<Output>, Vec<Value>) {
        let (mut outputs, mut rows) = (vec![], vec![]);
        while let Ok(row) = rx.try_recv() {
            match row {
                LogRow::Output(output) => outputs.push(output),
                LogRow::Metadata(metadata) => {
                    assert_eq!(metadata.kind, "batch");
                    assert_eq!(metadata.channel.as_deref(), Some("db"));
                    let mut row = metadata.data.unwrap();
                    row["effect"] = json!(metadata.effect);
                    rows.push(row);
                }
                row @ (LogRow::Exec(_) | LogRow::Job(_)) => panic!("unexpected {row:?}"),
            }
        }
        (outputs, rows)
    }

    #[cfg(unix)]
    #[test]
    fn each_command_run_writes_a_batch_row() {
        let dir = TempDir::new().unwrap();
        let (mut channel, rx) = batch(
            build::batch().command("cat > /dev/null").size(2),
            dir.path(),
            false,
        );

        for id in 1..=3 {
            send(&mut channel, id).unwrap();
        }
        channel.finish().unwrap();

        let (_, rows) = drain(&rx);
        assert_eq!(rows.len(), 2);
        let row = &rows[0];
        assert_eq!(row["batch"], 1);
        assert_eq!(row["effect"], Value::Null);
        assert_eq!(row["table"], Value::Null);
        assert_eq!(row["first_input_id"], 1);
        assert_eq!(row["last_input_id"], 2);
        assert_eq!(row["size"], 2);
        assert_eq!(row["exit_status"], 0);
        assert!(row["started_at"].as_i64().unwrap() <= row["ended_at"].as_i64().unwrap());
        assert_eq!(rows[1]["batch"], 2);
        assert_eq!(rows[1]["first_input_id"], 3);
        assert_eq!(rows[1]["last_input_id"], 3);
    }

    #[cfg(unix)]
    #[test]
    fn a_batch_row_brackets_its_command_outputs() {
        let dir = TempDir::new().unwrap();
        let (mut channel, rx) = batch(
            build::batch().command("cat > /dev/null; echo done"),
            dir.path(),
            false,
        );

        send(&mut channel, 1).unwrap();
        channel.finish().unwrap();

        let (outputs, rows) = drain(&rx);
        let at = outputs[0].timestamp.as_millisecond();
        assert!(rows[0]["started_at"].as_i64().unwrap() <= at);
        assert!(at <= rows[0]["ended_at"].as_i64().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn a_format_failure_leaves_the_input_out_of_its_batch() {
        let dir = TempDir::new().unwrap();
        let loaded = dir.path().join("loaded");
        let command = format!("cat >> {}", loaded.display());
        let (mut channel, _rx) = batch(
            build::batch().command(command).format(FailOnEvenIds),
            dir.path(),
            false,
        );

        assert!(send(&mut channel, 1).unwrap().is_empty());
        let outputs = send(&mut channel, 2).unwrap();
        assert_eq!(outputs.len(), 1);
        assert_eq!(outputs[0].level, Level::Error);
        assert!(send(&mut channel, 3).unwrap().is_empty());

        channel.finish().unwrap();
        assert_eq!(fs::read_to_string(&loaded).unwrap(), "1\n3\n");
    }

    #[cfg(unix)]
    #[test]
    fn works_with_the_sql_format() {
        let dir = TempDir::new().unwrap();
        let loaded = dir.path().join("loaded");
        let command = format!("cat >> {}", loaded.display());
        let (mut channel, _rx) = batch(
            build::batch()
                .command(command)
                .format(build::sql_format().effect_table("user", "users")),
            dir.path(),
            false,
        );

        channel
            .send(&input(1, json!({ "name": "ann" })), &SendContext::new())
            .unwrap();
        channel.finish().unwrap();
        let loaded = fs::read_to_string(&loaded).unwrap();
        assert!(loaded.starts_with("INSERT INTO users"), "{loaded}");
    }

    fn send_to(
        channel: &mut Box<dyn Channel>,
        id: u64,
        effect: &str,
        data: Value,
    ) -> Result<Vec<ChannelOutput>, ChannelError> {
        channel.send(
            &Input::new(id, effect, Timestamp::now(), data),
            &SendContext::new(),
        )
    }

    /// Every file left under the channel's batch directory, relative to it, `/`-separated.
    fn kept_files(dir: &Path) -> Vec<String> {
        let root = dir.join("batches/db");
        let mut files = vec![];
        let mut stack = vec![root.clone()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    stack.push(path);
                } else {
                    files.push(
                        path.strip_prefix(&root)
                            .unwrap()
                            .components()
                            .map(|part| part.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("/"),
                    );
                }
            }
        }
        files.sort();
        files
    }

    #[cfg(unix)]
    /// A command that appends a line naming each file's effect, table and columns, then the
    /// file, to `log`.
    fn logging_command(log: &Path) -> String {
        format!(
            "{{ echo \"$RNGO_BATCH_EFFECT $RNGO_BATCH_TABLE $RNGO_BATCH_COLUMNS\"; cat; }} >> {}",
            log.display()
        )
    }

    #[cfg(unix)]
    #[test]
    fn split_writes_one_file_per_effect_and_column_list() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let (mut channel, _rx) = batch(
            build::batch()
                .command(logging_command(&log))
                .split_by_effect()
                .effect_table("user", "users"),
            dir.path(),
            false,
        );

        send_to(&mut channel, 1, "user", json!({ "id": 1, "name": "a" })).unwrap();
        send_to(&mut channel, 2, "user", json!({ "id": 2 })).unwrap();
        send_to(&mut channel, 3, "user", json!({ "id": 3, "name": "c" })).unwrap();
        send_to(&mut channel, 4, "event", json!({ "kind": "x" })).unwrap();
        assert_eq!(
            kept_files(dir.path()),
            ["00000001/event", "00000001/user", "00000001/user-1"]
        );

        channel.finish().unwrap();
        assert!(kept_files(dir.path()).is_empty());
        assert!(!dir.path().join("batches/db/00000001").exists());
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "event event kind\n{\"kind\":\"x\"}\n\
             user users id,name\n{\"id\":1,\"name\":\"a\"}\n{\"id\":3,\"name\":\"c\"}\n\
             user users id\n{\"id\":2}\n"
        );
    }

    #[test]
    fn quote_identifier_double_quotes_and_doubles_inner_quotes() {
        assert_eq!(quote_identifier("posts"), "\"posts\"");
        assert_eq!(quote_identifier("createdAt"), "\"createdAt\"");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");
        assert_eq!(quote_identifier(""), "\"\"");
    }

    #[cfg(unix)]
    #[test]
    fn split_sets_quoted_table_and_columns() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let command = format!(
            "cat > /dev/null; printf '%s|%s\\n' \"$RNGO_BATCH_TABLE_QUOTED\" \"$RNGO_BATCH_COLUMNS_QUOTED\" >> {}",
            log.display()
        );
        let (mut channel, _rx) = batch(
            build::batch()
                .command(command)
                .split_by_effect()
                .effect_table("post", "Posts\"Archive"),
            dir.path(),
            false,
        );

        send_to(
            &mut channel,
            1,
            "post",
            json!({ "id": 1, "createdAt": "x", "say \"hi\"": 2 }),
        )
        .unwrap();
        channel.finish().unwrap();
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "\"Posts\"\"Archive\"|\"createdAt\",\"id\",\"say \"\"hi\"\"\"\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn unsplit_batches_set_no_quoted_variables() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let command = format!(
            "cat > /dev/null; echo \"${{RNGO_BATCH_TABLE_QUOTED-unset}} ${{RNGO_BATCH_COLUMNS_QUOTED-unset}}\" >> {}",
            log.display()
        );
        let (mut channel, _rx) = batch(build::batch().command(command), dir.path(), false);

        send(&mut channel, 1).unwrap();
        channel.finish().unwrap();
        assert_eq!(fs::read_to_string(&log).unwrap(), "unset unset\n");
    }

    #[cfg(unix)]
    #[test]
    fn split_loads_parents_first() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let command = format!("echo \"$RNGO_BATCH_EFFECT\" >> {}", log.display());
        let (mut channel, _rx) = batch(
            build::batch()
                .command(command)
                .split_by_effect()
                .load_after("comment", "post")
                .load_after("comment", "comment")
                .load_after("post", "author"),
            dir.path(),
            false,
        );

        for (id, effect) in [(1, "comment"), (2, "post"), (3, "author"), (4, "audit")] {
            send_to(&mut channel, id, effect, json!({ "id": id })).unwrap();
        }
        channel.finish().unwrap();
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "audit\nauthor\npost\ncomment\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_self_referencing_effect_keeps_input_order_across_column_lists() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let (mut channel, _rx) = batch(
            build::batch()
                .command(logging_command(&log))
                .split_by_effect()
                .load_after("user", "user"),
            dir.path(),
            false,
        );

        send_to(&mut channel, 1, "user", json!({ "id": 1 })).unwrap();
        send_to(&mut channel, 2, "user", json!({ "id": 2, "parent": 1 })).unwrap();
        send_to(&mut channel, 3, "user", json!({ "id": 3 })).unwrap();
        send_to(&mut channel, 4, "user", json!({ "id": 4 })).unwrap();
        send_to(&mut channel, 5, "event", json!({ "id": 5 })).unwrap();
        send_to(&mut channel, 6, "event", json!({ "id": 6, "x": 1 })).unwrap();
        send_to(&mut channel, 7, "event", json!({ "id": 7 })).unwrap();
        assert_eq!(
            kept_files(dir.path()),
            [
                "00000001/event",
                "00000001/event-1",
                "00000001/user",
                "00000001/user-1",
                "00000001/user-2"
            ]
        );

        channel.finish().unwrap();
        let loaded = fs::read_to_string(&log).unwrap();
        let user_ids: Vec<_> = loaded
            .lines()
            .filter(|line| line.starts_with('{'))
            .skip(3)
            .collect();
        assert_eq!(
            user_ids,
            [
                "{\"id\":1}",
                "{\"id\":2,\"parent\":1}",
                "{\"id\":3}",
                "{\"id\":4}"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_failed_split_file_keeps_it_and_the_files_after_it() {
        let dir = TempDir::new().unwrap();
        let command = "cat > /dev/null; if [ \"$RNGO_BATCH_EFFECT\" = post ]; then echo 'bad fk' >&2; exit 1; fi";
        let (mut channel, _rx) = batch(
            build::batch()
                .command(command)
                .split_by_effect()
                .effect_table("post", "posts")
                .load_after("post", "author")
                .load_after("comment", "post"),
            dir.path(),
            false,
        );

        for (id, effect) in [(1, "comment"), (2, "post"), (3, "author")] {
            send_to(&mut channel, id, effect, json!({ "id": id })).unwrap();
        }
        let error = channel.finish().unwrap_err();

        assert_eq!(
            kept_files(dir.path()),
            ["00000001/comment", "00000001/post"]
        );
        let message = error.to_string();
        assert!(message.contains("channel `db`"), "{message}");
        assert!(message.contains("effect `post`"), "{message}");
        assert!(message.contains("table `posts`"), "{message}");
        assert!(message.contains("exit status: 1"), "{message}");
        assert!(message.contains("bad fk"), "{message}");
        assert!(message.contains("00000001/post"), "{message}");
    }

    #[cfg(unix)]
    #[test]
    fn split_size_counts_inputs_across_files() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let command = format!("echo \"$RNGO_BATCH_FILE\" >> {}", log.display());
        let (mut channel, _rx) = batch(
            build::batch().command(command).split_by_effect().size(2),
            dir.path(),
            false,
        );

        send_to(&mut channel, 1, "a", json!({ "id": 1 })).unwrap();
        send_to(&mut channel, 2, "b", json!({ "id": 2 })).unwrap();
        assert!(kept_files(dir.path()).is_empty());
        send_to(&mut channel, 3, "a", json!({ "id": 3 })).unwrap();
        channel.finish().unwrap();

        let loaded = fs::read_to_string(&log).unwrap();
        let loaded: Vec<_> = loaded
            .lines()
            .map(|line| &line[line.len() - 10..])
            .collect();
        assert_eq!(loaded, ["00000001/a", "00000001/b", "00000002/a"]);
    }

    #[cfg(unix)]
    #[test]
    fn split_works_with_the_csv_format_in_realtime() {
        let dir = TempDir::new().unwrap();
        let log = dir.path().join("log");
        let (mut channel, _rx) = batch(
            build::batch()
                .command(logging_command(&log))
                .split_by_effect()
                .format(build::csv_format()),
            dir.path(),
            true,
        );

        send_to(&mut channel, 1, "user", json!({ "id": 1, "name": "a" })).unwrap();
        channel.flush().unwrap();
        assert_eq!(
            fs::read_to_string(&log).unwrap(),
            "user user id,name\n1,\"a\"\n"
        );
        assert!(kept_files(dir.path()).is_empty());
    }

    #[test]
    fn split_file_names_are_safe() {
        assert_eq!(file_name("a/b.c"), "a_b_c");
        assert_eq!(file_name(".."), "__");
        assert_eq!(file_name(""), "_");
    }

    #[test]
    fn load_order_puts_cycles_last() {
        let parents = BTreeMap::from([
            ("a".to_string(), BTreeSet::from(["b".to_string()])),
            ("b".to_string(), BTreeSet::from(["a".to_string()])),
            ("c".to_string(), BTreeSet::from(["a".to_string()])),
        ]);
        assert_eq!(load_order(&parents, ["d", "e"]), ["d", "e", "a", "b", "c"]);
    }

    #[test]
    fn effect_references_follow_reference_generators_custom_types_and_triggers() {
        let spec = crate::spec::from_value(json!({
            "generators": {
                "author_id": { "generator": { "type": "reference", "effect": "author" } },
                "loop": { "generator": { "type": "array", "items": { "type": "loop" } } }
            },
            "effects": {
                "author": { "generator": { "type": "loop" } },
                "post": {
                    "generator": {
                        "type": "object",
                        "properties": {
                            "author": { "type": "author_id" },
                            "parent": { "type": "reference", "effect": "post" }
                        }
                    }
                },
                "view": {
                    "trigger": { "type": "effect", "key": "post" },
                    "generator": { "type": "constant", "value": 1 }
                }
            }
        }))
        .unwrap();

        assert_eq!(
            effect_references(&spec),
            BTreeMap::from([
                (
                    "post".to_string(),
                    BTreeSet::from(["author".to_string(), "post".to_string()])
                ),
                ("view".to_string(), BTreeSet::from(["post".to_string()])),
            ])
        );
    }

    #[test]
    fn the_parser_reads_split_tables_and_references() {
        let spec = crate::spec::from_value(json!({
            "effects": {
                "user": { "metadata": { "table": "users" }, "generator": { "type": "constant", "value": 1 } }
            }
        }))
        .unwrap();
        let context = ChannelParseContext::new(&[], &spec);
        let channel: spec::Channel = serde_json::from_value(
            json!({ "transport": { "type": "batch", "command": "cat", "split": "effect" } }),
        )
        .unwrap();
        assert!(Batch::parser().parse(&channel, &context).is_ok());

        for split in [json!("table"), json!(true)] {
            let channel: spec::Channel = serde_json::from_value(
                json!({ "transport": { "type": "batch", "command": "cat", "split": split } }),
            )
            .unwrap();
            let errors = Batch::parser().parse(&channel, &context).err().unwrap();
            assert_eq!(errors[0].path(), ["transport", "split"], "{split}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn batches_skip_numbers_a_previous_run_left_behind() {
        let dir = TempDir::new().unwrap();
        let root = dir.path().join("batches/db");
        fs::create_dir_all(root.join("00000002")).unwrap();
        fs::write(root.join("00000001"), "kept\n").unwrap();
        fs::write(root.join("00000002/user"), "kept\n").unwrap();

        let loaded = dir.path().join("loaded");
        let command = format!("cat >> {}", loaded.display());
        let (mut channel, _rx) = batch(build::batch().command(&command), dir.path(), false);
        send(&mut channel, 1).unwrap();
        channel.finish().unwrap();

        let (mut channel, _rx) = batch(
            build::batch().command(&command).split_by_effect(),
            dir.path(),
            false,
        );
        send(&mut channel, 2).unwrap();
        channel.finish().unwrap();

        assert_eq!(fs::read_to_string(root.join("00000001")).unwrap(), "kept\n");
        assert_eq!(
            fs::read_to_string(root.join("00000002/user")).unwrap(),
            "kept\n"
        );
        assert_eq!(kept_files(dir.path()), ["00000001", "00000002/user"]);
        assert_eq!(
            fs::read_to_string(&loaded).unwrap(),
            "{\"id\":1}\n{\"id\":2}\n"
        );
    }

    #[cfg(unix)]
    /// A `batch` channel parsed from a spec where `signup` references `author` and itself and
    /// switches between two shapes, so the load order comes from `effect_references`.
    fn signup_channel(dir: &Path, command: &str) -> (Box<dyn Channel>, Receiver<LogRow>) {
        let spec = crate::spec::from_value(json!({
            "effects": {
                "author": { "generator": { "type": "constant", "value": 1 } },
                "signup": {
                    "metadata": { "table": "signups" },
                    "generator": {
                        "type": "select",
                        "options": [
                            { "generator": { "type": "object", "properties": {
                                "author": { "type": "reference", "effect": "author" }
                            } } },
                            { "generator": { "type": "object", "properties": {
                                "author": { "type": "reference", "effect": "author" },
                                "referrer": { "type": "reference", "effect": "signup" }
                            } } }
                        ]
                    }
                }
            }
        }))
        .unwrap();
        let channel: spec::Channel = serde_json::from_value(json!({
            "transport": { "type": "batch", "command": command, "split": "effect", "size": 5 }
        }))
        .unwrap();
        let builder = Batch::parser()
            .parse(&channel, &ChannelParseContext::new(&[], &spec))
            .unwrap();
        let (tx, rx) = mpsc::channel();
        let channel = builder
            .build(ChannelBuildContext::new("db", OutputSender::new("db", tx)).with_dir(Some(dir)))
            .unwrap();
        (channel, rx)
    }

    #[cfg(unix)]
    /// Each batch row's batch number, effect, first and last input ids and exit status.
    fn summaries(rows: &[Value]) -> Vec<(u64, &str, u64, u64, i64)> {
        rows.iter()
            .map(|row| {
                (
                    row["batch"].as_u64().unwrap(),
                    row["effect"].as_str().unwrap(),
                    row["first_input_id"].as_u64().unwrap(),
                    row["last_input_id"].as_u64().unwrap(),
                    row["exit_status"].as_i64().unwrap(),
                )
            })
            .collect()
    }

    #[cfg(unix)]
    /// A loader that appends each row's `id` to `<dir>/loaded/<table>`, exiting non-zero if the
    /// row's `author` or `referrer` isn't loaded yet, or its `id` is `fail_id`.
    fn checking_loader(dir: &Path, fail_id: Option<u64>) -> String {
        let loaded = dir.join("loaded");
        fs::create_dir_all(&loaded).unwrap();
        let script = dir.join("loader.sh");
        let fail_id = fail_id.map(|id| id.to_string()).unwrap_or_default();
        fs::write(
            &script,
            format!(
                r#"loaded='{loaded}'
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  for ref in author:author referrer:signups; do
    value=$(printf '%s' "$line" | sed -n "s/.*\"${{ref%%:*}}\":\([0-9]*\).*/\1/p")
    if [ -n "$value" ] && ! grep -qx "$value" "$loaded/${{ref#*:}}" 2>/dev/null; then
      echo "$RNGO_BATCH_TABLE $id references missing ${{ref#*:}} $value" >&2
      exit 1
    fi
  done
  if [ "$id" = '{fail_id}' ]; then echo "rejected $id" >&2; exit 1; fi
  echo "$id" >> "$loaded/$RNGO_BATCH_TABLE"
done
"#,
                loaded = loaded.display()
            ),
        )
        .unwrap();
        format!("sh '{}'", script.display())
    }

    #[cfg(unix)]
    /// Sends, in batches of 5: authors 1, 3 and 9, and signups whose second shape refers back
    /// to an earlier signup. Batch 2 opens with the second shape, so grouping by shape alone
    /// would load 8 before the 7 it references.
    fn send_signups(channel: &mut Box<dyn Channel>) -> Result<(), ChannelError> {
        let a = |id: u64, author: u64| ("signup", json!({ "id": id, "author": author }));
        let b = |id: u64, author: u64, referrer: u64| {
            (
                "signup",
                json!({ "id": id, "author": author, "referrer": referrer }),
            )
        };
        let author = |id: u64| ("author", json!({ "id": id }));
        let inputs = [
            author(1),
            a(2, 1),
            author(3),
            b(4, 1, 2),
            a(5, 3),
            b(6, 3, 5),
            a(7, 1),
            b(8, 3, 7),
            author(9),
            a(10, 9),
            b(11, 9, 10),
        ];
        for (id, (effect, data)) in (1..).zip(inputs) {
            send_to(channel, id, effect, data)?;
        }
        channel.finish()
    }

    #[cfg(unix)]
    fn loaded(dir: &Path, table: &str) -> Vec<u64> {
        fs::read_to_string(dir.join("loaded").join(table))
            .unwrap_or_default()
            .lines()
            .map(|line| line.parse().unwrap())
            .collect()
    }

    #[cfg(unix)]
    #[test]
    fn split_batches_load_every_row_after_what_it_references() {
        let dir = TempDir::new().unwrap();
        let leftover = dir.path().join("batches/db/00000002");
        fs::create_dir_all(&leftover).unwrap();
        fs::write(leftover.join("signup"), "kept\n").unwrap();

        let (mut channel, rx) = signup_channel(dir.path(), &checking_loader(dir.path(), None));
        send_signups(&mut channel).unwrap();

        let (_, rows) = drain(&rx);
        assert_eq!(
            summaries(&rows),
            [
                (1, "author", 1, 3, 0),
                (1, "signup", 2, 2, 0),
                (1, "signup", 4, 4, 0),
                (1, "signup", 5, 5, 0),
                (3, "author", 9, 9, 0),
                (3, "signup", 6, 6, 0),
                (3, "signup", 7, 7, 0),
                (3, "signup", 8, 8, 0),
                (3, "signup", 10, 10, 0),
                (4, "signup", 11, 11, 0),
            ]
        );
        assert!(rows.iter().all(|row| row["table"]
            == match row["effect"].as_str() {
                Some("author") => "author",
                _ => "signups",
            }));
        assert_eq!(rows[0]["size"], 2);

        assert_eq!(loaded(dir.path(), "author"), [1, 3, 9]);
        assert_eq!(loaded(dir.path(), "signups"), [2, 4, 5, 6, 7, 8, 10, 11]);
        assert_eq!(kept_files(dir.path()), ["00000002/signup"]);
        assert_eq!(
            fs::read_to_string(leftover.join("signup")).unwrap(),
            "kept\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_split_batch_failing_midway_keeps_the_failed_file_and_those_after_it() {
        let dir = TempDir::new().unwrap();
        let (mut channel, rx) = signup_channel(dir.path(), &checking_loader(dir.path(), Some(8)));
        let error = send_signups(&mut channel).unwrap_err();

        let (_, rows) = drain(&rx);
        let summaries = summaries(&rows);
        assert_eq!(summaries.len(), 8, "{summaries:?}");
        assert_eq!(summaries[6], (2, "signup", 7, 7, 0));
        let (batch, effect, first, last, status) = summaries[7];
        assert_eq!((batch, effect, first, last), (2, "signup", 8, 8));
        assert_ne!(status, 0);

        assert_eq!(loaded(dir.path(), "author"), [1, 3, 9]);
        assert_eq!(loaded(dir.path(), "signups"), [2, 4, 5, 6, 7]);
        assert_eq!(
            kept_files(dir.path()),
            ["00000002/signup-2", "00000002/signup-3"]
        );
        let message = error.to_string();
        assert!(message.contains("effect `signup`"), "{message}");
        assert!(message.contains("table `signups`"), "{message}");
        assert!(message.contains("rejected 8"), "{message}");
        assert!(message.contains("00000002/signup-2"), "{message}");
    }

    #[test]
    fn a_zero_size_is_a_build_error() {
        let (tx, _rx) = mpsc::channel();
        let result = Box::new(build::batch().command("cat").size(0))
            .build(ChannelBuildContext::new("db", OutputSender::new("db", tx)));
        assert!(result.is_err());
    }

    #[test]
    fn the_parser_rejects_a_size_that_isnt_a_positive_integer() {
        let spec = crate::spec::from_value(json!({ "effects": {} })).unwrap();
        let context = ChannelParseContext::new(&[], &spec);
        for size in [json!(0), json!(-1), json!(1.5), json!("10")] {
            let channel: spec::Channel = serde_json::from_value(
                json!({ "transport": { "type": "batch", "command": "cat", "size": size } }),
            )
            .unwrap();
            let errors = Batch::parser().parse(&channel, &context).err().unwrap();
            assert_eq!(errors[0].path(), ["transport", "size"], "{size}");
        }
    }

    #[cfg(windows)]
    mod windows {
        use super::*;

        #[test]
        fn a_cmd_command_reads_the_batch_on_stdin_and_its_file_is_deleted() {
            let dir = TempDir::new().unwrap();
            let loaded = dir.path().join("loaded");
            let command = format!("findstr \"^\" >> \"{}\"", loaded.display());
            let (mut channel, rx) =
                batch(build::batch().command(command).size(2), dir.path(), false);

            send(&mut channel, 1).unwrap();
            assert_eq!(batches(dir.path()).len(), 1);
            send(&mut channel, 2).unwrap();
            assert!(batches(dir.path()).is_empty());
            channel.finish().unwrap();

            assert_eq!(
                fs::read_to_string(&loaded).unwrap().replace("\r\n", "\n"),
                "{\"id\":1}\n{\"id\":2}\n"
            );
            let (_, rows) = drain(&rx);
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["exit_status"], 0);
        }

        #[test]
        fn a_cmd_command_gets_the_file_path_in_an_environment_variable() {
            let dir = TempDir::new().unwrap();
            let loaded = dir.path().join("loaded");
            let command = format!("type \"%RNGO_BATCH_FILE%\" >> \"{}\"", loaded.display());
            let (mut channel, _rx) = batch(build::batch().command(command), dir.path(), false);

            send(&mut channel, 1).unwrap();
            channel.finish().unwrap();
            assert_eq!(fs::read_to_string(&loaded).unwrap(), "{\"id\":1}\n");
            assert!(batches(dir.path()).is_empty());
        }

        #[test]
        fn a_split_cmd_command_gets_the_effect_table_and_columns() {
            let dir = TempDir::new().unwrap();
            let log = dir.path().join("log");
            let command = format!(
                "echo %RNGO_BATCH_EFFECT% %RNGO_BATCH_TABLE% %RNGO_BATCH_COLUMNS% \
                 %RNGO_BATCH_TABLE_QUOTED% %RNGO_BATCH_COLUMNS_QUOTED%>> \"{}\"",
                log.display()
            );
            let (mut channel, _rx) = batch(
                build::batch()
                    .command(command)
                    .split_by_effect()
                    .effect_table("post", "Posts"),
                dir.path(),
                false,
            );

            send_to(
                &mut channel,
                1,
                "post",
                json!({ "id": 1, "createdAt": "x" }),
            )
            .unwrap();
            channel.finish().unwrap();

            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                "post Posts createdAt,id \"Posts\" \"createdAt\",\"id\"\r\n"
            );
            assert!(kept_files(dir.path()).is_empty());
            assert!(!dir.path().join("batches/db/00000001").exists());
        }

        #[test]
        fn an_unsplit_cmd_command_gets_no_quoted_variables() {
            let dir = TempDir::new().unwrap();
            let log = dir.path().join("log");
            let command = format!("echo %RNGO_BATCH_TABLE_QUOTED%>> \"{}\"", log.display());
            let (mut channel, _rx) = batch(build::batch().command(command), dir.path(), false);

            send(&mut channel, 1).unwrap();
            channel.finish().unwrap();
            assert_eq!(
                fs::read_to_string(&log).unwrap(),
                "%RNGO_BATCH_TABLE_QUOTED%\r\n"
            );
        }

        #[test]
        fn a_failed_cmd_command_keeps_its_file() {
            let dir = TempDir::new().unwrap();
            let (mut channel, rx) = batch(
                build::batch().command("echo no such table 1>&2 & exit 3"),
                dir.path(),
                false,
            );

            send(&mut channel, 1).unwrap();
            let error = channel.finish().unwrap_err();

            assert_eq!(batches(dir.path()).len(), 1);
            let message = error.to_string();
            assert!(message.contains("no such table"), "{message}");
            let (_, rows) = drain(&rx);
            assert_eq!(rows[0]["exit_status"], 3);
        }
    }
}
