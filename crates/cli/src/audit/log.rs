//! Reads an [`Export`] from an eval's log, using only the tables and metadata types documented in
//! the [log reference](https://rngo.dev/docs/reference/log).

use super::{
    Capped, Conditions, ERROR_LIMIT, EXPORT_VERSION, Effect, ErrorOutput, Eval, Export,
    FAILURE_LIMIT, FailedHook, FailedInput, Failures, HookType, OutputCount, Signal, SignalStatus,
    Status, cut,
};
use jiff::Timestamp;
use rngo::SqliteLog;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Params, Row};
use serde_json::Value;
use std::error::Error;
use std::path::{Path, PathBuf};

/// Lists the inputs that failed. An `execs` row's exit status decides for its input, since a command
/// that succeeds may still write to stderr, which is logged at `error` level.
const FAILED_INPUTS: &str = "
    CREATE TEMP TABLE failed AS
    SELECT input_id AS id FROM execs WHERE exit_status IS NOT 0
    UNION
    SELECT input_id FROM outputs
    WHERE level = 'error' AND input_id IS NOT NULL
    AND input_id NOT IN (SELECT input_id FROM execs);
";

/// SQL true for a row of `view_outputs` that a hook printed.
const FROM_HOOK: &str = "EXISTS (
    SELECT 1 FROM json_each(view_outputs.metadata) entry WHERE entry.value ->> 'type' = 'hook'
)";

/// Opens the log at `path`, refusing one of another version.
fn open_current(path: &Path) -> Result<Connection, Box<dyn Error>> {
    let connection = open(path)?;
    let version: u32 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if version != SqliteLog::VERSION {
        return Err(format!(
            "unsupported log version {version}; this rngo reads version {}",
            SqliteLog::VERSION
        )
        .into());
    }
    Ok(connection)
}

pub(super) fn conditions(path: &Path) -> Result<Conditions, Box<dyn Error>> {
    let run = last_metadata(&open_current(path)?, "run")?;
    let (Some(now), Some(seed), Some(scenarios)) = (
        run["now"].as_i64(),
        run["seed"].as_u64(),
        run["scenarios"].as_array(),
    ) else {
        return Err(
            "the log doesn't say what the eval's `now` was; it ran with rngo 0.46 or older".into(),
        );
    };
    Ok(Conditions {
        now,
        seed,
        scenarios: scenarios.iter().filter_map(text).collect(),
    })
}

pub(super) fn read(path: &Path) -> Result<Export, Box<dyn Error>> {
    let mut connection = open_current(path)?;

    // One transaction, so a log that's still being written is read as of one moment.
    let log = connection.transaction()?;
    log.execute_batch(FAILED_INPUTS)?;

    Ok(Export {
        version: EXPORT_VERSION,
        eval: eval(&log, path)?,
        signals: signals(&log)?,
        failures: Failures {
            inputs: failed_inputs(&log)?,
            hooks: failed_hooks(&log)?,
            outputs: error_outputs(&log)?,
        },
        effects: rows(
            &log,
            "SELECT i.effect, count(*), count(f.id)
             FROM view_inputs i LEFT JOIN failed f ON f.id = i.id
             GROUP BY i.effect ORDER BY i.effect",
            [],
            |row| {
                Ok(Effect {
                    name: row.get(0)?,
                    inputs: count(row, 1)?,
                    failed: count(row, 2)?,
                })
            },
        )?,
        outputs: rows(
            &log,
            "SELECT channel, level, count(*) FROM view_outputs
             GROUP BY channel, level ORDER BY channel, level",
            [],
            |row| {
                Ok(OutputCount {
                    channel: row.get(0)?,
                    level: row.get(1)?,
                    count: count(row, 2)?,
                })
            },
        )?,
    })
}

/// Opens the log at `path` without writing anything next to it.
fn open(path: &Path) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    // Reading a log in WAL mode normally creates files beside it, which fails in a read-only
    // directory. An eval that has ended leaves no `-wal` file, so its log can't change and can be
    // opened as immutable, which creates none.
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    match path.to_str() {
        Some(text) if !PathBuf::from(wal).exists() => Connection::open_with_flags(
            immutable_uri(text, cfg!(windows)),
            flags | OpenFlags::SQLITE_OPEN_URI,
        ),
        _ => Connection::open_with_flags(path, flags),
    }
}

/// The SQLite URI that opens the database at `path` as immutable.
fn immutable_uri(path: &str, windows: bool) -> String {
    let mut path = path
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    if windows {
        path = path.replace('\\', "/");
        if path.as_bytes().get(1) == Some(&b':') {
            path.insert(0, '/');
        }
    }
    // An absolute path needs an empty authority, or a leading `//` would be read as one.
    let authority = if path.starts_with('/') { "//" } else { "" };
    format!("file:{authority}{path}?immutable=1")
}

fn eval(log: &Connection, path: &Path) -> Result<Eval, Box<dyn Error>> {
    let run = last_metadata(log, "run")?;
    let outcome = last_metadata(log, "outcome")?;
    let time = |value: &Value| {
        let time = Timestamp::from_millisecond(value.as_i64()?).ok()?;
        Some(time.to_string())
    };
    let directory = path.canonicalize()?;
    Ok(Eval {
        id: directory
            .parent()
            .and_then(Path::file_name)
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned(),
        status: match outcome["status"].as_str() {
            Some("passed") => Status::Passed,
            Some("failed") => Status::Failed,
            Some("stopped") => Status::Stopped,
            Some("errored") => Status::Errored,
            _ => Status::Unknown,
        },
        error: text(&outcome["error"]),
        seed: run["seed"].as_u64(),
        now: time(&run["now"]),
        scenarios: run["scenarios"]
            .as_array()
            .map(|names| names.iter().filter_map(text).collect()),
        started_at: time(&run["started_at"]),
        ended_at: time(&outcome["ended_at"]),
    })
}

fn signals(log: &Connection) -> Result<Vec<Signal>, Box<dyn Error>> {
    let signals = metadata(log, "signal")?.into_iter().map(|mut data| Signal {
        name: text(&data["key"]).unwrap_or_default(),
        status: match (data["status"].as_str(), data["eval"]["passed"].as_bool()) {
            (Some("success"), Some(true)) => SignalStatus::Passed,
            (Some("success"), Some(false)) => SignalStatus::Failed,
            (Some("success"), None) => SignalStatus::Unchecked,
            _ => SignalStatus::Errored,
        },
        expectation: text(&data["eval"]["expectation"]),
        error: text(&data["error"]),
        value: data["value"].take(),
    });
    Ok(signals.collect())
}

fn failed_inputs(log: &Connection) -> Result<Capped<FailedInput>, Box<dyn Error>> {
    let total = log.query_row("SELECT count(*) FROM failed", [], |row| count(row, 0))?;
    let inputs = rows(
        log,
        "SELECT i.id, i.effect, i.data, i.channel
         FROM failed f JOIN view_inputs i ON i.id = f.id ORDER BY i.id LIMIT ?1",
        [FAILURE_LIMIT as i64],
        |row| {
            Ok(FailedInput {
                input_id: count(row, 0)?,
                effect: row.get(1)?,
                data: cut(&row.get::<_, String>(2)?),
                channel: row.get(3)?,
                errors: Capped {
                    total: 0,
                    items: vec![],
                },
            })
        },
    )?;
    let items = inputs
        .into_iter()
        .map(|input| {
            Ok(FailedInput {
                errors: messages(
                    log,
                    "level = 'error' AND input_id = ?1",
                    "ORDER BY id",
                    [input.input_id as i64],
                )?,
                ..input
            })
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    Ok(Capped { total, items })
}

fn failed_hooks(log: &Connection) -> Result<Capped<FailedHook>, Box<dyn Error>> {
    let failed: Vec<(Value, HookType, String)> = metadata(log, "hook")?
        .into_iter()
        .filter_map(|hook| hook_failure(&hook).map(|(kind, reason)| (hook, kind, reason)))
        .collect();
    let total = failed.len() as u64;
    let items = failed
        .into_iter()
        .take(FAILURE_LIMIT)
        .map(|(hook, kind, reason)| {
            let field = |name: &str| text(&hook[name]).unwrap_or_default();
            let (channel, phase, name) = (field("channel"), field("phase"), field("hook"));
            // A long-running service can say a lot before the reason it exited, so keep the end.
            let mut errors = messages(
                log,
                "level != 'info' AND channel = ?1 AND EXISTS (
                     SELECT 1 FROM json_each(view_outputs.metadata) entry
                     WHERE entry.value ->> 'type' = 'hook'
                     AND entry.value ->> '$.data.phase' = ?2 AND entry.value ->> '$.data.hook' = ?3
                 )",
                "ORDER BY id DESC",
                [&channel, &phase, &name],
            )?;
            errors.items.reverse();
            Ok(FailedHook {
                channel,
                hook: name,
                kind,
                phase,
                reason,
                errors,
            })
        })
        .collect::<Result<_, Box<dyn Error>>>()?;
    Ok(Capped { total, items })
}

/// The type of the hook with the `hook` row `hook` and why it failed, or `None` if it didn't. One
/// that was skipped didn't fail; the hook it needed did.
fn hook_failure(hook: &Value) -> Option<(HookType, String)> {
    if hook["skipped"] == true {
        return None;
    }
    let ended = match hook["exit_status"].as_i64() {
        Some(status) => format!("exited with {status}"),
        None => "was ended by a signal".to_string(),
    };
    match hook["type"].as_str()? {
        "command" if hook["exit_status"] != 0 => Some((HookType::Command, ended)),
        "service" if hook["stopped"] == false => Some((
            HookType::Service,
            format!("{ended} before the eval finished"),
        )),
        "wait" if hook["passed"] == false => Some((HookType::Wait, "never passed".to_string())),
        _ => None,
    }
}

fn error_outputs(log: &Connection) -> Result<Capped<ErrorOutput>, Box<dyn Error>> {
    let filter = format!("level = 'error' AND input_id IS NULL AND NOT {FROM_HOOK}");
    let total = log.query_row(
        &format!("SELECT count(*) FROM view_outputs WHERE {filter}"),
        [],
        |row| count(row, 0),
    )?;
    let items = rows(
        log,
        &format!("SELECT channel, data FROM view_outputs WHERE {filter} ORDER BY id LIMIT ?1"),
        [FAILURE_LIMIT as i64],
        |row| {
            Ok(ErrorOutput {
                channel: row.get(0)?,
                error: cut(&row.get::<_, String>(1)?),
            })
        },
    )?;
    Ok(Capped { total, items })
}

/// The text of the outputs that match the SQL condition `filter`, keeping the first in `order`.
fn messages(
    log: &Connection,
    filter: &str,
    order: &str,
    params: impl Params + Copy,
) -> Result<Capped<String>, Box<dyn Error>> {
    let from = format!("FROM view_outputs WHERE {filter}");
    Ok(Capped {
        total: log.query_row(&format!("SELECT count(*) {from}"), params, |row| {
            count(row, 0)
        })?,
        items: rows(
            log,
            &format!("SELECT data {from} {order} LIMIT {ERROR_LIMIT}"),
            params,
            |row| Ok(cut(&row.get::<_, String>(0)?)),
        )?,
    })
}

/// The data of every metadata row of type `kind`, in the order they were logged, with the name of
/// the row's channel, if it has one, as `channel`.
fn metadata(log: &Connection, kind: &str) -> Result<Vec<Value>, Box<dyn Error>> {
    let data = rows(
        log,
        "SELECT m.data, c.name FROM metadata m LEFT JOIN channels c ON c.id = m.channel_id
         WHERE m.type = ?1 ORDER BY m.rowid",
        [kind],
        |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?)),
    )?;
    data.into_iter()
        .map(|(data, channel)| {
            let mut data: Value = serde_json::from_str(&data)?;
            if let Some(channel) = channel {
                data["channel"] = channel.into();
            }
            Ok(data)
        })
        .collect()
}

/// The data of the last metadata row of type `kind`, or null if there's none.
fn last_metadata(log: &Connection, kind: &str) -> Result<Value, Box<dyn Error>> {
    let data: Option<String> = log
        .query_row(
            "SELECT data FROM metadata WHERE type = ?1 ORDER BY rowid DESC LIMIT 1",
            [kind],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match data {
        Some(data) => serde_json::from_str(&data)?,
        None => Value::Null,
    })
}

fn rows<T>(
    log: &Connection,
    query: &str,
    params: impl Params,
    read: impl FnMut(&Row) -> rusqlite::Result<T>,
) -> rusqlite::Result<Vec<T>> {
    log.prepare(query)?.query_map(params, read)?.collect()
}

fn count(row: &Row, column: usize) -> rusqlite::Result<u64> {
    Ok(row.get::<_, i64>(column)? as u64)
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(ToString::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn immutable_uris_escape_their_path() {
        let unix = |path| immutable_uri(path, false);
        assert_eq!(unix("a/log.sqlite"), "file:a/log.sqlite?immutable=1");
        assert_eq!(unix("/a?b#c%d"), "file:///a%3fb%23c%25d?immutable=1");
        assert_eq!(unix("/a\\b"), "file:///a\\b?immutable=1");
        let windows = |path| immutable_uri(path, true);
        assert_eq!(windows("a\\b"), "file:a/b?immutable=1");
        assert_eq!(windows("C:\\a b"), "file:///C:/a b?immutable=1");
    }

    #[test]
    fn hook_failures_say_why() {
        let reason = |hook| hook_failure(&hook).map(|(_, reason)| reason);
        assert_eq!(reason(json!({ "type": "command", "exit_status": 0 })), None);
        assert_eq!(
            reason(json!({ "type": "command", "exit_status": 2 })).unwrap(),
            "exited with 2"
        );
        assert_eq!(
            reason(json!({ "type": "command", "exit_status": null })).unwrap(),
            "was ended by a signal"
        );
        assert_eq!(reason(json!({ "type": "command", "skipped": true })), None);
        assert_eq!(
            reason(json!({ "type": "service", "exit_status": null, "stopped": true })),
            None
        );
        assert_eq!(
            reason(json!({ "type": "service", "exit_status": 0, "stopped": false })).unwrap(),
            "exited with 0 before the eval finished"
        );
        assert_eq!(
            reason(json!({ "type": "wait", "passed": false })).unwrap(),
            "never passed"
        );
        assert_eq!(reason(json!({ "type": "wait", "passed": true })), None);
    }
}
