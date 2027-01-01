use crate::effect::generator::GeneratorMetadata;
use crate::effect::{EffectKey, Input};
use crate::generator::OutputParse;
use crate::log::pool::InputPool;
use crate::log::{
    ExecRun, InputFilter, LogReader, LogWriter, Metadata, output_pool_key, readable,
    unparsed_output,
};
use crate::{Level, LogError, Output, Rng};
use jiff::Timestamp;
use rusqlite::types::Value as SqlValue;
use rusqlite::{Connection, OptionalExtension};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

const BATCH_SIZE: usize = 500;

/// Converts `rusqlite` errors into [`LogError::Sqlite`], so `rusqlite::Error` needs no public
/// `From` impl.
trait SqliteResultExt<T> {
    fn sqlite(self) -> Result<T, LogError>;
}

impl<T> SqliteResultExt<T> for Result<T, rusqlite::Error> {
    fn sqlite(self) -> Result<T, LogError> {
        self.map_err(|error| LogError::Sqlite(Box::new(error)))
    }
}

/// Errors unless `connection` is a new database or a log of [`SqliteLog::VERSION`], before
/// anything is written to it.
fn check_version(connection: &Connection) -> Result<(), LogError> {
    let version: u32 = connection
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .sqlite()?;
    let has_tables: bool = connection
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE type = 'table')",
            [],
            |row| row.get(0),
        )
        .sqlite()?;

    match (version, has_tables) {
        (0, false) => Ok(()),
        (version, _) if version == SqliteLog::VERSION => Ok(()),
        (found, _) => Err(LogError::UnsupportedVersion {
            found: (found != 0).then_some(found),
            supported: SqliteLog::VERSION,
        }),
    }
}

/// Creates the tables and views the log reference documents, and `_unique_draws`, which records
/// the inputs each unique cursor has drawn.
const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS channels (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        type TEXT
    );

    CREATE TABLE IF NOT EXISTS effects (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE,
        namespace TEXT,
        resource TEXT,
        action TEXT NOT NULL,
        channel_id INTEGER REFERENCES channels(id)
    );

    CREATE TABLE IF NOT EXISTS inputs (
        id INTEGER PRIMARY KEY,
        effect_id INTEGER NOT NULL REFERENCES effects(id),
        timestamp INTEGER NOT NULL,
        data TEXT NOT NULL,
        metadata TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS outputs (
        id INTEGER PRIMARY KEY,
        channel_id INTEGER NOT NULL REFERENCES channels(id),
        input_id INTEGER REFERENCES inputs(id),
        timestamp INTEGER NOT NULL,
        level TEXT NOT NULL,
        data TEXT NOT NULL,
        metadata TEXT NOT NULL
    );

    CREATE TABLE IF NOT EXISTS execs (
        input_id INTEGER PRIMARY KEY REFERENCES inputs(id),
        started_at INTEGER NOT NULL,
        ended_at INTEGER NOT NULL,
        exit_status INTEGER
    );

    CREATE TABLE IF NOT EXISTS reference_names (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL UNIQUE
    );

    CREATE TABLE IF NOT EXISTS input_references (
        input_id INTEGER NOT NULL REFERENCES inputs(id),
        reference_id INTEGER NOT NULL REFERENCES reference_names(id),
        referenced_input_id INTEGER NOT NULL REFERENCES inputs(id)
    );

    CREATE TABLE IF NOT EXISTS metadata (
        type TEXT NOT NULL,
        channel_id INTEGER REFERENCES channels(id),
        effect_id INTEGER REFERENCES effects(id),
        input_id INTEGER REFERENCES inputs(id),
        output_id INTEGER REFERENCES outputs(id),
        timestamp INTEGER,
        data TEXT
    );

    CREATE TABLE IF NOT EXISTS _unique_draws (
        cursor TEXT NOT NULL,
        input_id INTEGER NOT NULL REFERENCES inputs(id),
        PRIMARY KEY (cursor, input_id)
    ) WITHOUT ROWID;

    CREATE INDEX IF NOT EXISTS idx_inputs_effect_id ON inputs(effect_id);
    CREATE INDEX IF NOT EXISTS idx_outputs_input_id ON outputs(input_id);
    CREATE INDEX IF NOT EXISTS idx_input_references_input_id ON input_references(input_id);
    CREATE INDEX IF NOT EXISTS idx_input_references_referenced_input_id
        ON input_references(referenced_input_id);
    CREATE INDEX IF NOT EXISTS idx_metadata_input_id ON metadata(input_id);
    CREATE INDEX IF NOT EXISTS idx_metadata_output_id ON metadata(output_id);

    CREATE VIEW IF NOT EXISTS view_inputs AS
        SELECT i.id, i.effect_id, i.timestamp, i.data, i.metadata,
            e.name AS effect, c.name AS channel
        FROM inputs i
        JOIN effects e ON e.id = i.effect_id
        LEFT JOIN channels c ON c.id = e.channel_id;

    CREATE VIEW IF NOT EXISTS view_outputs AS
        SELECT o.id, o.channel_id, o.input_id, o.timestamp, o.level, o.data, o.metadata,
            c.name AS channel
        FROM outputs o
        JOIN channels c ON c.id = o.channel_id;
";

/// A row of the `effects` table.
#[derive(Clone, Debug)]
struct EffectRow {
    id: i64,
    key: EffectKey,
}

/// The ids of names already in the log, so a write doesn't look them up again.
#[derive(Debug, Default)]
struct Names {
    channels: HashMap<String, i64>,
    effects: HashMap<String, EffectRow>,
    /// Effects described since the log was opened, by [`LogWriter::describe_effect`] or an input.
    described: HashSet<String>,
    references: HashMap<String, i64>,
}

/// A log persisted to `log.sqlite`, buffering writes in batched transactions. Its tables are a
/// public contract that SQL signals query, documented in the
/// [log reference](https://rngo.dev/docs/reference/log).
#[derive(Debug)]
pub struct SqliteLog {
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    connection: Connection,
    names: Names,
    pending: usize,
    pool: InputPool<u64>,
    /// For each effect, the parses its output pools are tracked for.
    output_parses: HashMap<String, Vec<OutputParse>>,
    /// Inputs logged as failed to run since this log was opened, whose outputs no output pool
    /// takes; a pool loaded from the file leaves out earlier ones itself.
    failed: HashSet<u64>,
    failure: Option<LogError>,
}

impl SqliteLog {
    /// The version of the table layout this rngo writes and reads, stored in each log's
    /// `PRAGMA user_version`.
    pub const VERSION: u32 = 2;

    /// Opens (creating if needed) `log.sqlite` in `directory`, which must already exist. An existing
    /// log with another layout version is left untouched and reported as
    /// [`LogError::UnsupportedVersion`].
    pub fn in_dir(directory: impl AsRef<Path>) -> Result<Self, LogError> {
        let connection = Connection::open(directory.as_ref().join("log.sqlite")).sqlite()?;
        check_version(&connection)?;

        connection
            .execute_batch(&format!(
                "
                PRAGMA user_version = {};
                PRAGMA journal_mode = WAL;
                PRAGMA synchronous = NORMAL;

                {SCHEMA}

                BEGIN;
                ",
                Self::VERSION
            ))
            .sqlite()?;

        Ok(SqliteLog {
            state: Mutex::new(State {
                connection,
                names: Names::default(),
                pending: 0,
                pool: InputPool::default(),
                output_parses: HashMap::new(),
                failed: HashSet::new(),
                failure: None,
            }),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Commits pending writes, or returns the first failure a lookup has hit since the last check.
    pub fn commit(&self) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        state.commit()
    }
}

impl State {
    fn check(&mut self) -> Result<(), LogError> {
        match self.failure.take() {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    fn lookup<T>(&mut self, result: Result<Option<T>, LogError>) -> Option<T> {
        match result {
            Ok(found) => found,
            Err(error) => {
                self.failure.get_or_insert(error);
                None
            }
        }
    }

    /// The id of the channel `name`, added without a type if it isn't logged yet.
    fn channel_id(&mut self, name: &str) -> Result<i64, LogError> {
        name_id(
            &self.connection,
            &mut self.names.channels,
            "SELECT id FROM channels WHERE name = ?1",
            "INSERT INTO channels (name) VALUES (?1)",
            name,
        )
    }

    fn reference_id(&mut self, name: &str) -> Result<i64, LogError> {
        name_id(
            &self.connection,
            &mut self.names.references,
            "SELECT id FROM reference_names WHERE name = ?1",
            "INSERT INTO reference_names (name) VALUES (?1)",
            name,
        )
    }

    fn effect(&mut self, name: &str) -> Result<Option<EffectRow>, LogError> {
        if let Some(effect) = self.names.effects.get(name) {
            return Ok(Some(effect.clone()));
        }
        let effect = self
            .connection
            .prepare_cached("SELECT id, namespace, resource, action FROM effects WHERE name = ?1")
            .sqlite()?
            .query_row([name], |row| {
                Ok(EffectRow {
                    id: row.get(0)?,
                    key: EffectKey {
                        namespace: row.get(1)?,
                        resource: row.get(2)?,
                        action: row.get(3)?,
                    },
                })
            })
            .optional()
            .sqlite()?;
        if let Some(effect) = &effect {
            self.names.effects.insert(name.to_string(), effect.clone());
        }
        Ok(effect)
    }

    /// The id of the effect `name`, added with the key its name gives if it isn't logged yet.
    fn effect_id(&mut self, name: &str) -> Result<i64, LogError> {
        match self.effect(name)? {
            Some(effect) => Ok(effect.id),
            None => self.write_effect(name, &EffectKey::parse(name), None),
        }
    }

    /// Adds or updates the effect `name`, keeping a channel it already has if `channel` is `None`.
    fn write_effect(
        &mut self,
        name: &str,
        key: &EffectKey,
        channel: Option<&str>,
    ) -> Result<i64, LogError> {
        let channel_id = channel.map(|name| self.channel_id(name)).transpose()?;
        let id = self
            .connection
            .prepare_cached(
                "INSERT INTO effects (name, namespace, resource, action, channel_id)
                VALUES (?1, ?2, ?3, ?4, ?5)
                ON CONFLICT (name) DO UPDATE SET
                    namespace = excluded.namespace,
                    resource = excluded.resource,
                    action = excluded.action,
                    channel_id = coalesce(excluded.channel_id, channel_id)
                RETURNING id",
            )
            .sqlite()?
            .query_row(
                rusqlite::params![name, key.namespace, key.resource, key.action, channel_id],
                |row| row.get(0),
            )
            .sqlite()?;
        let key = key.clone();
        self.names
            .effects
            .insert(name.to_string(), EffectRow { id, key });
        Ok(id)
    }

    fn describe_effect(
        &mut self,
        name: &str,
        key: &EffectKey,
        channel: Option<&str>,
    ) -> Result<i64, LogError> {
        let id = self.write_effect(name, key, channel)?;
        self.names.described.insert(name.to_string());
        Ok(id)
    }

    /// The id of `input`'s effect, described from `input` if it hasn't been yet.
    fn input_effect_id(&mut self, input: &Input) -> Result<i64, LogError> {
        if self.names.described.contains(&input.effect) {
            self.effect_id(&input.effect)
        } else {
            self.describe_effect(&input.effect, &input.key, input.channel.as_deref())
        }
    }

    fn insert_metadata(&mut self, metadata: &Metadata) -> Result<(), LogError> {
        let channel_id = metadata
            .channel
            .as_deref()
            .map(|name| self.channel_id(name))
            .transpose()?;
        let effect_id = metadata
            .effect
            .as_deref()
            .map(|name| self.effect_id(name))
            .transpose()?;
        self.connection
            .prepare_cached(
                "INSERT INTO metadata (type, channel_id, effect_id, input_id, output_id, timestamp, data) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )
            .sqlite()?
            .execute(rusqlite::params![
                metadata.kind,
                channel_id,
                effect_id,
                metadata.input_id.map(|id| id as i64),
                metadata.output_id.map(|id| id as i64),
                metadata.timestamp.map(|t| t.as_millisecond()),
                metadata.data.as_ref().map(ToString::to_string),
            ])
            .sqlite()?;
        Ok(())
    }

    fn track(&mut self, effect: &str) -> Result<(), LogError> {
        if !self.pool.is_tracked(effect) {
            load_effect(&self.connection, &mut self.pool, effect)?;
        }
        Ok(())
    }

    /// Tracks `effect`'s inputs that pass `filter`.
    fn track_filtered(&mut self, effect: &str, filter: &InputFilter) -> Result<(), LogError> {
        match filter.output {
            None => self.track(effect),
            Some(parse) => self.track_output(effect, parse),
        }
    }

    fn track_output(&mut self, effect: &str, parse: OutputParse) -> Result<(), LogError> {
        if !self.pool.is_tracked(&output_pool_key(effect, parse)) {
            let unparsed = load_output(&self.connection, &mut self.pool, effect, parse)?;
            for metadata in &unparsed {
                self.insert_metadata(metadata)?;
            }
            self.output_parses
                .entry(effect.to_string())
                .or_default()
                .push(parse);
        }
        Ok(())
    }

    /// Adds the output just logged as `output_id` to the output pools of its input's effect,
    /// noting outputs a pool's parse can't read.
    fn index_output(&mut self, output: &Output, output_id: u64) -> Result<(), LogError> {
        let Some(input_id) = output.input_id else {
            return Ok(());
        };
        if self.output_parses.is_empty() || self.failed.contains(&input_id) {
            return Ok(());
        }
        let effect: Option<String> = self
            .connection
            .prepare_cached(
                "SELECT e.name FROM inputs i JOIN effects e ON e.id = i.effect_id WHERE i.id = ?1",
            )
            .sqlite()?
            .query_row(rusqlite::params![input_id as i64], |row| row.get(0))
            .optional()
            .sqlite()?;
        let Some(effect) = effect else {
            return Ok(());
        };
        let parses = self.output_parses.get(&effect).cloned().unwrap_or_default();
        for parse in parses {
            match readable(output, parse) {
                Ok(true) => {
                    let key = output_pool_key(&effect, parse);
                    if self.pool.last(&key).is_none_or(|last| last < input_id) {
                        self.pool.push(&key, input_id);
                    }
                }
                Ok(false) => {}
                Err(error) => self.insert_metadata(&unparsed_output(
                    &effect, parse, input_id, output_id, error,
                ))?,
            }
        }
        Ok(())
    }

    fn record(&mut self) -> Result<(), LogError> {
        self.pending += 1;
        if self.pending >= BATCH_SIZE {
            self.commit()?;
        }
        Ok(())
    }

    fn commit(&mut self) -> Result<(), LogError> {
        if self.pending > 0 {
            self.connection.execute_batch("COMMIT; BEGIN;").sqlite()?;
            self.pending = 0;
        }
        Ok(())
    }
}

impl Drop for SqliteLog {
    fn drop(&mut self) {
        let state = self.state.get_mut().unwrap_or_else(PoisonError::into_inner);
        let _ = state.connection.execute_batch("COMMIT;");
    }
}

/// Starts tracking `effect` in `pool`, seeded with its logged input ids and replaying its unique
/// draws.
fn load_effect(
    connection: &Connection,
    pool: &mut InputPool<u64>,
    effect: &str,
) -> Result<(), LogError> {
    let ids = connection
        .prepare_cached("SELECT id FROM inputs WHERE effect_id = (SELECT id FROM effects WHERE name = ?1) ORDER BY id")
        .sqlite()?
        .query_map(rusqlite::params![effect], |row| row.get::<_, i64>(0))
        .sqlite()?
        .map(|id| id.map(|id| id as u64))
        .collect::<Result<_, _>>()
        .sqlite()?;
    pool.track(effect, ids);
    replay_unique(connection, pool, effect, effect)
}

/// Starts tracking the pool of `effect`'s inputs that have an output `parse` can read, seeded from
/// the logged outputs and replaying its unique draws. Returns `unparsed_output` rows for the logged
/// outputs `parse` can't read that have none yet.
fn load_output(
    connection: &Connection,
    pool: &mut InputPool<u64>,
    effect: &str,
    parse: OutputParse,
) -> Result<Vec<Metadata>, LogError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT o.id, o.input_id, o.data, EXISTS (
                SELECT 1 FROM metadata m WHERE m.type = 'unparsed_output'
                AND m.output_id = o.id AND m.data ->> 'parse' = ?2
            )
            FROM outputs o
            JOIN inputs i ON i.id = o.input_id
            JOIN effects e ON e.id = i.effect_id
            WHERE e.name = ?1 AND o.level != 'error' AND NOT EXISTS (
                SELECT 1 FROM execs x WHERE x.input_id = o.input_id AND x.exit_status IS NOT 0
            )
            ORDER BY o.id",
        )
        .sqlite()?;
    let rows = statement
        .query_map(rusqlite::params![effect, parse.as_str()], |row| {
            Ok((
                row.get::<_, i64>(0)? as u64,
                row.get::<_, i64>(1)? as u64,
                row.get::<_, String>(2)?,
                row.get::<_, bool>(3)?,
            ))
        })
        .sqlite()?;
    let mut ids: Vec<u64> = vec![];
    let mut unparsed = vec![];
    for row in rows {
        let (output_id, id, data, noted) = row.sqlite()?;
        match parse.read(&data) {
            Ok(_) if ids.last().is_none_or(|&last| last < id) => ids.push(id),
            Ok(_) => {}
            Err(error) if !noted => unparsed.push(unparsed_output(
                effect,
                parse,
                id,
                output_id,
                error.to_string(),
            )),
            Err(_) => {}
        }
    }
    let key = output_pool_key(effect, parse);
    pool.track(&key, ids);
    replay_unique(connection, pool, effect, &key)?;
    Ok(unparsed)
}

/// Marks the inputs of `effect` that unique cursors have drawn as consumed in `pool_key`'s pool.
fn replay_unique(
    connection: &Connection,
    pool: &mut InputPool<u64>,
    effect: &str,
    pool_key: &str,
) -> Result<(), LogError> {
    let mut markers = connection
        .prepare_cached(
            "SELECT d.cursor, d.input_id FROM _unique_draws d
            JOIN inputs i ON i.id = d.input_id
            JOIN effects e ON e.id = i.effect_id
            WHERE e.name = ?1",
        )
        .sqlite()?;
    let rows = markers
        .query_map(rusqlite::params![effect], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
        })
        .sqlite()?;
    for row in rows {
        let (cursor, id) = row.sqlite()?;
        pool.mark(pool_key, &cursor, &(id as u64));
    }
    Ok(())
}

/// The id of `name`, cached in `ids`, inserting it if `select` doesn't find it.
fn name_id(
    connection: &Connection,
    ids: &mut HashMap<String, i64>,
    select: &str,
    insert: &str,
    name: &str,
) -> Result<i64, LogError> {
    if let Some(id) = ids.get(name) {
        return Ok(*id);
    }
    let found = connection
        .prepare_cached(select)
        .sqlite()?
        .query_row([name], |row| row.get(0))
        .optional()
        .sqlite()?;
    let id = match found {
        Some(id) => id,
        None => connection
            .prepare_cached(insert)
            .sqlite()?
            .insert([name])
            .sqlite()?,
    };
    ids.insert(name.to_string(), id);
    Ok(id)
}

impl LogWriter for SqliteLog {
    fn push_input(&self, input: Input) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        let effect_id = state.input_effect_id(&input)?;
        state
            .connection
            .prepare_cached(
                "INSERT INTO inputs (id, effect_id, timestamp, data, metadata) VALUES (?1, ?2, ?3, ?4, ?5)",
            ).sqlite()?
            .execute(rusqlite::params![
                input.id as i64,
                effect_id,
                input.timestamp.as_millisecond(),
                serde_json::to_string(&input.data)?,
                serde_json::to_string(&input.metadata)?,
            ]).sqlite()?;

        for reference in &input.references {
            let reference_id = state.reference_id(&reference.reference)?;
            state
                .connection
                .prepare_cached(
                    "INSERT INTO input_references (input_id, reference_id, referenced_input_id) VALUES (?1, ?2, ?3)",
                ).sqlite()?
                .execute(rusqlite::params![
                    input.id as i64,
                    reference_id,
                    reference.input_id as i64,
                ]).sqlite()?;
        }

        state.pool.push(&input.effect, input.id);
        state.record()
    }

    fn push_output(&self, output: Output) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        let channel_id = state.channel_id(&output.channel)?;
        state
            .connection
            .prepare_cached(
                "INSERT INTO outputs (input_id, timestamp, channel_id, level, data, metadata) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            ).sqlite()?
            .execute(rusqlite::params![
                output.input_id.map(|id| id as i64),
                output.timestamp.as_millisecond(),
                channel_id,
                match output.level {
                    Level::Error => "error",
                    Level::Warning => "warning",
                    Level::Info => "info",
                },
                output.data,
                serde_json::to_string(&output.metadata)?,
            ]).sqlite()?;
        let output_id = state.connection.last_insert_rowid() as u64;
        state.index_output(&output, output_id)?;
        state.record()
    }

    fn push_metadata(&self, metadata: Metadata) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        state.insert_metadata(&metadata)?;
        state.record()
    }

    fn push_exec(&self, exec: ExecRun) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        state
            .connection
            .prepare_cached(
                "INSERT INTO execs (input_id, started_at, ended_at, exit_status) VALUES (?1, ?2, ?3, ?4)",
            )
            .sqlite()?
            .execute(rusqlite::params![
                exec.input_id as i64,
                exec.started_at.as_millisecond(),
                exec.ended_at.as_millisecond(),
                exec.exit_status,
            ])
            .sqlite()?;
        if exec.failed() {
            state.failed.insert(exec.input_id);
        }
        state.record()
    }

    fn describe_channel(&self, name: &str, kind: &str) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        let id = state.channel_id(name)?;
        state
            .connection
            .prepare_cached("UPDATE channels SET type = ?2 WHERE id = ?1")
            .sqlite()?
            .execute(rusqlite::params![id, kind])
            .sqlite()?;
        state.record()
    }

    fn describe_effect(
        &self,
        name: &str,
        key: &EffectKey,
        channel: Option<&str>,
    ) -> Result<(), LogError> {
        let mut state = self.state();
        state.check()?;
        state.describe_effect(name, key, channel)?;
        state.record()
    }

    fn flush(&self) -> Result<(), LogError> {
        self.commit()
    }
}

fn timestamp_from_millis(millis: i64) -> Timestamp {
    Timestamp::from_millisecond(millis).unwrap_or(Timestamp::UNIX_EPOCH)
}

fn sql_value_to_json(value: SqlValue) -> Result<serde_json::Value, LogError> {
    Ok(match value {
        SqlValue::Null => serde_json::Value::Null,
        SqlValue::Integer(i) => serde_json::Value::from(i),
        SqlValue::Real(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        SqlValue::Text(s) => serde_json::Value::String(s),
        SqlValue::Blob(_) => return Err(LogError::UnrepresentableValue),
    })
}

fn query_last(connection: &Connection) -> Result<Option<Arc<Input>>, LogError> {
    let row = connection
        .prepare_cached(
            "SELECT i.id, e.name, i.timestamp, i.data, i.metadata, e.namespace, e.resource, e.action
            FROM inputs i CROSS JOIN effects e ON e.id = i.effect_id
            ORDER BY i.id DESC LIMIT 1",
        )
        .sqlite()?
        .query_row([], |row| {
            let id: i64 = row.get(0)?;
            let effect: String = row.get(1)?;
            let timestamp: i64 = row.get(2)?;
            let data: String = row.get(3)?;
            let metadata: String = row.get(4)?;
            let key = EffectKey {
                namespace: row.get(5)?,
                resource: row.get(6)?,
                action: row.get(7)?,
            };
            Ok((id, effect, key, timestamp, data, metadata))
        })
        .optional()
        .sqlite()?;

    let Some((id, effect, key, timestamp, data, metadata)) = row else {
        return Ok(None);
    };

    Ok(Some(Arc::new(Input {
        channel: None,
        references: vec![],
        triggered_by: None,
        id: id as u64,
        effect,
        key,
        timestamp: timestamp_from_millis(timestamp),
        data: serde_json::from_str(&data)?,
        metadata: serde_json::from_str(&metadata)?,
    })))
}

fn query_next_for_effect(
    connection: &Connection,
    key: &str,
    effect: &EffectRow,
    after_id: u64,
) -> Result<Option<Arc<Input>>, LogError> {
    let row = connection
        .prepare_cached(
            "SELECT id, timestamp, data, metadata FROM inputs WHERE effect_id = ?1 AND id > ?2 ORDER BY id LIMIT 1",
        ).sqlite()?
        .query_row(rusqlite::params![effect.id, after_id as i64], |row| {
            let id: i64 = row.get(0)?;
            let timestamp: i64 = row.get(1)?;
            let data: String = row.get(2)?;
            let metadata: String = row.get(3)?;
            Ok((id, timestamp, data, metadata))
        })
        .optional().sqlite()?;

    let Some((id, timestamp, data, metadata)) = row else {
        return Ok(None);
    };

    Ok(Some(Arc::new(Input {
        channel: None,
        references: vec![],
        triggered_by: None,
        id: id as u64,
        effect: key.to_string(),
        key: effect.key.clone(),
        timestamp: timestamp_from_millis(timestamp),
        data: serde_json::from_str(&data)?,
        metadata: serde_json::from_str(&metadata)?,
    })))
}

fn query_by_id(
    connection: &Connection,
    key: &str,
    effect: &EffectRow,
    id: u64,
) -> Result<Input, LogError> {
    let (timestamp, data, metadata) = connection
        .prepare_cached("SELECT timestamp, data, metadata FROM inputs WHERE id = ?1")
        .sqlite()?
        .query_row(rusqlite::params![id as i64], |row| {
            let timestamp: i64 = row.get(0)?;
            let data: String = row.get(1)?;
            let metadata: String = row.get(2)?;
            Ok((timestamp, data, metadata))
        })
        .sqlite()?;

    Ok(Input {
        channel: None,
        references: vec![],
        triggered_by: None,
        id,
        effect: key.to_string(),
        key: effect.key.clone(),
        timestamp: timestamp_from_millis(timestamp),
        data: serde_json::from_str(&data)?,
        metadata: serde_json::from_str(&metadata)?,
    })
}

fn query_random_for_effect(
    connection: &Connection,
    pool: &InputPool<u64>,
    key: &str,
    effect: &EffectRow,
    pool_key: &str,
    rng: &mut Rng,
) -> Result<Option<Arc<Input>>, LogError> {
    let Some(id) = pool.random(pool_key, rng) else {
        return Ok(None);
    };
    Ok(Some(Arc::new(query_by_id(connection, key, effect, id)?)))
}

fn query_unique_for_effect(
    connection: &Connection,
    pool: &mut InputPool<u64>,
    key: &str,
    effect: &EffectRow,
    pool_key: &str,
    cursor: &str,
    rng: &mut Rng,
) -> Result<Option<Arc<Input>>, LogError> {
    let Some(id) = pool.take(pool_key, cursor, rng) else {
        return Ok(None);
    };
    let input = query_by_id(connection, key, effect, id)?;

    connection
        .prepare_cached("INSERT OR IGNORE INTO _unique_draws (cursor, input_id) VALUES (?1, ?2)")
        .sqlite()?
        .execute(rusqlite::params![cursor, input.id as i64])
        .sqlite()?;

    Ok(Some(Arc::new(input)))
}

fn query_outputs_for_input(
    connection: &Connection,
    input_id: u64,
) -> Result<Vec<Output>, LogError> {
    let mut statement = connection
        .prepare_cached(
            "SELECT channel, timestamp, level, data, metadata FROM view_outputs WHERE input_id = ?1 ORDER BY id",
        )
        .sqlite()?;
    let rows = statement
        .query_map(rusqlite::params![input_id as i64], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })
        .sqlite()?;
    let mut outputs = vec![];
    for row in rows {
        let (channel, timestamp, level, data, metadata) = row.sqlite()?;
        let level = match level.as_str() {
            "error" => Level::Error,
            "warning" => Level::Warning,
            _ => Level::Info,
        };
        let metadata: Vec<GeneratorMetadata> = serde_json::from_str(&metadata)?;
        outputs.push(
            Output::new(channel, level, data)
                .input_id(input_id)
                .timestamp(timestamp_from_millis(timestamp))
                .metadata(metadata),
        );
    }
    Ok(outputs)
}

impl LogReader for SqliteLog {
    fn last(&self) -> Option<Arc<Input>> {
        let mut state = self.state();
        let result = query_last(&state.connection);
        state.lookup(result)
    }

    fn next_for_effect(&self, key: &str, after_id: u64) -> Option<Arc<Input>> {
        let mut state = self.state();
        let result = state.effect(key).and_then(|effect| match effect {
            Some(effect) => query_next_for_effect(&state.connection, key, &effect, after_id),
            None => Ok(None),
        });
        state.lookup(result)
    }

    fn random_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        let mut state = self.state();
        let pool_key = filter.pool_key(key);
        let result = state.track_filtered(key, filter).and_then(|()| {
            let Some(effect) = state.effect(key)? else {
                return Ok(None);
            };
            query_random_for_effect(&state.connection, &state.pool, key, &effect, &pool_key, rng)
        });
        state.lookup(result)
    }

    fn unique_for_effect(
        &self,
        key: &str,
        filter: &InputFilter,
        cursor: &str,
        rng: &mut Rng,
    ) -> Option<Arc<Input>> {
        let mut state = self.state();
        let state_ref = &mut *state;
        let pool_key = filter.pool_key(key);
        let result = state_ref.track_filtered(key, filter).and_then(|()| {
            let Some(effect) = state_ref.effect(key)? else {
                return Ok(None);
            };
            query_unique_for_effect(
                &state_ref.connection,
                &mut state_ref.pool,
                key,
                &effect,
                &pool_key,
                cursor,
                rng,
            )
        });
        state.lookup(result)
    }

    fn outputs_for_input(&self, input_id: u64) -> Vec<Output> {
        let mut state = self.state();
        let result = query_outputs_for_input(&state.connection, input_id).map(Some);
        state.lookup(result).unwrap_or_default()
    }

    fn query(&self, query: &str) -> Result<serde_json::Value, LogError> {
        let value = self
            .state()
            .connection
            .query_row(query, [], |row| row.get::<_, rusqlite::types::Value>(0))
            .sqlite()?;
        sql_value_to_json(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::effect::Input;
    use crate::effect::generator::GeneratorMetadata;
    use jiff::Timestamp;
    use tempfile::TempDir;

    fn open(directory: &std::path::Path) -> Connection {
        Connection::open(directory.join("log.sqlite")).unwrap()
    }

    fn user_version(directory: &std::path::Path) -> u32 {
        open(directory)
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap()
    }

    #[test]
    fn a_new_log_records_its_version_and_reopens() {
        let tmp = TempDir::new().unwrap();
        SqliteLog::in_dir(tmp.path()).unwrap().commit().unwrap();
        assert_eq!(user_version(tmp.path()), SqliteLog::VERSION);

        SqliteLog::in_dir(tmp.path()).unwrap();
    }

    #[test]
    fn a_log_of_another_version_is_refused_and_left_unchanged() {
        let tmp = TempDir::new().unwrap();
        open(tmp.path())
            .execute_batch("CREATE TABLE inputs (id INTEGER); PRAGMA user_version = 1;")
            .unwrap();

        let error = SqliteLog::in_dir(tmp.path()).unwrap_err();

        assert!(matches!(
            error,
            LogError::UnsupportedVersion {
                found: Some(1),
                supported: 2,
                ..
            }
        ));
        assert!(error.to_string().contains("uses log version 1"), "{error}");
        assert_eq!(user_version(tmp.path()), 1);
        let journal_mode: String = open(tmp.path())
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(journal_mode, "delete");
    }

    #[test]
    fn an_unversioned_log_is_refused() {
        let tmp = TempDir::new().unwrap();
        open(tmp.path())
            .execute_batch("CREATE TABLE inputs (id INTEGER);")
            .unwrap();

        let error = SqliteLog::in_dir(tmp.path()).unwrap_err();

        assert!(matches!(
            error,
            LogError::UnsupportedVersion { found: None, .. }
        ));
        assert!(
            error
                .to_string()
                .contains("written before logs were versioned"),
            "{error}"
        );
    }

    #[test]
    fn stores_and_reads_back_the_qualified_key() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        let key = crate::EffectKey::parse("user.post").namespace("shop");
        log.push_input(
            Input::new(1, "user.post", Timestamp::now(), serde_json::json!(1)).key(key.clone()),
        )
        .unwrap();
        log.push_input(Input::new(
            2,
            "ping",
            Timestamp::now(),
            serde_json::json!(1),
        ))
        .unwrap();

        assert_eq!(log.next_for_effect("user.post", 0).unwrap().key, key);
        assert_eq!(log.last().unwrap().key, crate::EffectKey::new("ping"));
        let columns = log
            .query("SELECT json_array(namespace, resource, action) FROM effects WHERE name = 'user.post'")
            .unwrap();
        assert_eq!(columns, serde_json::json!(r#"["shop","user","post"]"#));
        let resource = log
            .query("SELECT resource FROM effects WHERE name = 'ping'")
            .unwrap();
        assert_eq!(resource, serde_json::Value::Null);
    }

    #[test]
    fn described_effects_and_channels_are_listed_without_any_input() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        let key = crate::EffectKey::parse("user.post").namespace("shop");
        log.describe_effect("user.post", &key, Some("api")).unwrap();
        log.describe_effect("idle", &crate::EffectKey::new("idle"), None)
            .unwrap();
        log.describe_channel("api", "exec").unwrap();
        log.describe_channel("unused", "stdout").unwrap();

        let row = |sql: &str| log.query(sql).unwrap();
        assert_eq!(
            row(
                "SELECT json_array(e.namespace, e.resource, e.action, c.name, c.type)
                FROM effects e JOIN channels c ON c.id = e.channel_id"
            ),
            r#"["shop","user","post","api","exec"]"#
        );
        assert_eq!(
            row("SELECT count(*) FROM effects WHERE channel_id IS NULL"),
            1
        );
        assert_eq!(
            row("SELECT type FROM channels WHERE name = 'unused'"),
            "stdout"
        );
    }

    #[test]
    fn an_effect_never_described_is_recorded_from_its_first_input() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        log.push_metadata(Metadata::new("skipped").effect("user.post"))
            .unwrap();
        let key = crate::EffectKey::parse("user.post").namespace("shop");
        log.push_input(
            Input::new(1, "user.post", Timestamp::now(), serde_json::json!(1))
                .key(key.clone())
                .channel("api"),
        )
        .unwrap();

        assert_eq!(log.last().unwrap().key, key);
        assert_eq!(
            log.query("SELECT json_array(effect, channel) FROM view_inputs")
                .unwrap(),
            r#"["user.post","api"]"#
        );
        assert_eq!(log.query("SELECT count(*) FROM effects").unwrap(), 1);
        assert_eq!(
            log.query("SELECT count(*) FROM metadata WHERE effect_id IS NULL")
                .unwrap(),
            0
        );
    }

    #[test]
    fn names_keep_their_ids_when_the_log_reopens() {
        let tmp = TempDir::new().unwrap();
        for id in 1..=2 {
            let log = SqliteLog::in_dir(tmp.path()).unwrap();
            log.describe_channel("api", "exec").unwrap();
            log.push_input(
                Input::new(id, "ping", Timestamp::now(), serde_json::json!(1)).channel("api"),
            )
            .unwrap();
            log.push_output(Output::new("api", Level::Info, "ok").input_id(id))
                .unwrap();
        }

        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        for table in ["effects", "channels"] {
            let count = log.query(&format!("SELECT count(*) FROM {table}")).unwrap();
            assert_eq!(count, 1, "{table}");
        }
        assert_eq!(
            log.query("SELECT count(*) FROM view_outputs WHERE channel = 'api'")
                .unwrap(),
            2
        );
    }

    #[test]
    fn view_inputs_is_filtered_by_effect_with_an_index() {
        let tmp = TempDir::new().unwrap();
        drop(SqliteLog::in_dir(tmp.path()).unwrap());
        let connection = open(tmp.path());
        let mut statement = connection
            .prepare("EXPLAIN QUERY PLAN SELECT data FROM view_inputs WHERE effect = 'a'")
            .unwrap();
        let plan: Vec<String> = statement
            .query_map([], |row| row.get(3))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(
            plan.iter()
                .any(|step| step.contains("idx_inputs_effect_id")),
            "{plan:?}"
        );
    }

    #[test]
    fn reads_back_input_timestamps_as_milliseconds() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        let timestamp = Timestamp::from_millisecond(1_700_000_000_123).unwrap();

        log.push_input(Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 1,
            effect: "ping".to_string(),
            key: crate::EffectKey::parse("ping"),
            timestamp,
            data: serde_json::json!(1),
            metadata: vec![],
        })
        .unwrap();

        assert_eq!(log.last().unwrap().timestamp, timestamp);
        assert_eq!(log.next_for_effect("ping", 0).unwrap().timestamp, timestamp);
        let stored: i64 = log
            .query("SELECT timestamp FROM inputs")
            .unwrap()
            .as_i64()
            .unwrap();
        assert_eq!(stored, 1_700_000_000_123);
    }

    #[test]
    fn writes_input_and_output_metadata_inline() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        log.push_input(Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 1,
            effect: "ping".to_string(),
            key: crate::EffectKey::parse("ping"),
            timestamp: Timestamp::now(),
            data: serde_json::json!({ "a": 1 }),
            metadata: vec![GeneratorMetadata {
                kind: "error".into(),
                attribute: None,
                data: Some(serde_json::json!({ "message": "partial value" })),
            }],
        })
        .unwrap();
        let output_timestamp = Timestamp::from_millisecond(1_700_000_000_456).unwrap();
        log.push_output(Output {
            input_id: Some(1),
            timestamp: output_timestamp,
            channel: "logger".to_string(),
            level: Level::Info,
            data: "hello".to_string(),
            metadata: vec![GeneratorMetadata {
                kind: "error".into(),
                attribute: None,
                data: Some(serde_json::json!({ "message": "delivery failed" })),
            }],
        })
        .unwrap();

        // Force the pending transaction closed so the rows are visible to a fresh connection.
        log.commit().unwrap();

        let conn = open(tmp.path());

        let (effect, input_metadata): (String, String) = conn
            .query_row("SELECT effect, metadata FROM view_inputs", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(effect, "ping");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&input_metadata).unwrap(),
            serde_json::json!([{ "type": "error", "attribute": null, "data": { "message": "partial value" } }])
        );

        let (output_data, output_metadata): (String, String) = conn
            .query_row("SELECT data, metadata FROM outputs", [], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })
            .unwrap();
        assert_eq!(output_data, "hello");
        let stored_output_timestamp: i64 = conn
            .query_row("SELECT timestamp FROM outputs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(stored_output_timestamp, 1_700_000_000_456);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&output_metadata).unwrap(),
            serde_json::json!([{ "type": "error", "attribute": null, "data": { "message": "delivery failed" } }])
        );

        // Neither push touches the standalone `metadata` table - that's only for metadata with no
        // input/output row of its own to be embedded in.
        let standalone_metadata_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM metadata", [], |row| row.get(0))
            .unwrap();
        assert_eq!(standalone_metadata_count, 0);
    }

    #[test]
    fn skipped_inputs_write_metadata_with_no_input_row() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        log.push_metadata(Metadata {
            kind: "skipped".into(),
            input_id: None,
            output_id: None,
            data: None,
            channel: None,
            effect: None,
            timestamp: Some(Timestamp::from_millisecond(1_700_000_000_123).unwrap()),
        })
        .unwrap();

        log.commit().unwrap();

        let conn = open(tmp.path());

        let input_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM inputs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(input_count, 0);

        let (metadata_input_id, metadata_output_id, metadata_type, metadata_data): (
            Option<i64>,
            Option<i64>,
            String,
            Option<String>,
        ) = conn
            .query_row(
                "SELECT input_id, output_id, type, data FROM metadata",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .unwrap();
        assert_eq!(metadata_input_id, None);
        assert_eq!(metadata_output_id, None);
        assert_eq!(metadata_type, "skipped");
        let metadata_timestamp: Option<i64> = conn
            .query_row("SELECT timestamp FROM metadata", [], |row| row.get(0))
            .unwrap();
        assert_eq!(metadata_timestamp, Some(1_700_000_000_123));
        assert_eq!(metadata_data, None);
    }

    #[test]
    fn standalone_metadata_can_carry_an_output_id() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        log.push_output(Output::new("api", Level::Info, "sent"))
            .unwrap();
        log.push_metadata(Metadata {
            kind: "delivery_failed".into(),
            input_id: None,
            output_id: Some(1),
            data: None,
            channel: None,
            effect: None,
            timestamp: None,
        })
        .unwrap();

        log.commit().unwrap();

        let conn = open(tmp.path());
        let output_id: Option<i64> = conn
            .query_row("SELECT output_id FROM metadata", [], |row| row.get(0))
            .unwrap();
        assert_eq!(output_id, Some(1));
    }

    #[test]
    fn batches_across_commits() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        for i in 0..(BATCH_SIZE * 2 + 3) {
            log.push_input(Input {
                channel: None,
                references: vec![],
                triggered_by: None,
                id: (i + 1) as u64,
                effect: "ping".to_string(),
                key: crate::EffectKey::parse("ping"),
                timestamp: Timestamp::now(),
                data: serde_json::json!(i),
                metadata: vec![],
            })
            .unwrap();
        }
        log.commit().unwrap();

        let conn = open(tmp.path());
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM inputs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, (BATCH_SIZE * 2 + 3) as i64);
    }

    #[test]
    fn last_returns_none_when_empty() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        assert!(log.last().is_none());
    }

    #[test]
    fn last_returns_most_recently_inserted_input_including_uncommitted() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        log.push_input(Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 1,
            effect: "ping".to_string(),
            key: crate::EffectKey::parse("ping"),
            timestamp: Timestamp::now(),
            data: serde_json::json!(1),
            metadata: vec![],
        })
        .unwrap();
        // Not committed yet - `last` must still see it, since it queries the same connection and
        // effect.rs computes ids mid-batch.
        let last = log.last().unwrap();
        assert_eq!(last.id, 1);

        log.push_input(Input {
            channel: None,
            references: vec![],
            triggered_by: None,
            id: 2,
            effect: "ping".to_string(),
            key: crate::EffectKey::parse("ping"),
            timestamp: Timestamp::now(),
            data: serde_json::json!(2),
            metadata: vec![],
        })
        .unwrap();
        let last = log.last().unwrap();
        assert_eq!(last.id, 2);
        assert_eq!(last.data, serde_json::json!(2));
    }

    #[test]
    fn next_for_effect_returns_the_earliest_matching_input_after_the_id() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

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

    fn rng(seed: u64) -> Rng {
        Rng::from_seed(&format!("{seed}-log"))
    }

    /// Builds a `SqliteLog`, populates it with ten inputs on effect "a", then draws
    /// `random_for_effect` `draws` times under an rng seeded from `seed`, returning the sampled
    /// ids.
    fn sampled_ids(seed: u64, draws: usize) -> Vec<u64> {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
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
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        let mut rng = rng(1);

        assert!(
            log.random_for_effect("nonexistent", &InputFilter::new(), &mut rng)
                .is_none()
        );
    }

    fn push_inputs(log: &SqliteLog, effect: &str, count: u64) {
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
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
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
            let tmp = TempDir::new().unwrap();
            let log = SqliteLog::in_dir(tmp.path()).unwrap();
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
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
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
    fn unique_cursor_consumed_markers_do_not_leak_into_input_metadata() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        push_inputs(&log, "a", 1);
        let mut rng = rng(1);

        log.unique_for_effect("a", &InputFilter::new(), "cursor", &mut rng)
            .unwrap();

        let last = log.last().unwrap();
        assert!(last.metadata.is_empty());
    }

    #[test]
    fn unique_cursor_state_survives_reopening_the_log() {
        let tmp = TempDir::new().unwrap();
        let mut rng = rng(1);
        let mut seen = std::collections::HashSet::new();

        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        push_inputs(&log, "a", 6);
        for _ in 0..3 {
            let sampled = log
                .unique_for_effect("a", &InputFilter::new(), "cursor", &mut rng)
                .unwrap();
            seen.insert(sampled.id);
        }
        drop(log);

        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        for _ in 0..3 {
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
    fn get_signal_returns_query_value() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();
        push_inputs(&log, "a", 3);
        log.commit().unwrap();

        let value = log.query("SELECT COUNT(*) FROM inputs");

        assert_eq!(value.unwrap(), serde_json::json!(3));
    }

    #[test]
    fn get_signal_returns_none_on_query_error() {
        let tmp = TempDir::new().unwrap();
        let log = SqliteLog::in_dir(tmp.path()).unwrap();

        let value = log.query("SELECT COUNT(*) FROM missing_table");

        let Err(error @ LogError::Sqlite(_)) = value else {
            panic!("expected a sqlite error, got {value:?}");
        };
        let source = std::error::Error::source(&error).unwrap();
        assert!(source.downcast_ref::<rusqlite::Error>().is_some());
        assert!(
            error.to_string().starts_with("sqlite: no such table"),
            "{error}"
        );
    }
}
