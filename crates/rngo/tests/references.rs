use rngo::{Dialect, LogWriter, Metadata, SqliteLog, Step};
use rusqlite::Connection;
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;

/// Runs `effects` (with `generators` as custom types) for a day against a fresh `SqliteLog` and
/// returns a connection to it once committed.
fn run(effects: Value, generators: Value) -> (TempDir, Connection) {
    let spec = rngo::spec::from_value(json!({
        "seed": 1,
        "start": "2024-01-01",
        "end": "2024-01-02",
        "generators": generators,
        "effects": effects,
    }))
    .unwrap();

    let tmp = TempDir::new().unwrap();
    let log = Arc::new(SqliteLog::in_dir(tmp.path()).unwrap());
    let simulation = Dialect::primitive()
        .parse_simulation(&spec)
        .unwrap()
        .log_reader(log.clone())
        .build()
        .unwrap();

    for step in simulation {
        match step.unwrap() {
            Step::Input(input) => log.push_input(input).unwrap(),
            Step::Skipped(skipped) => log.push_metadata(Metadata::from(skipped)).unwrap(),
            _ => {}
        }
    }
    drop(log);

    let connection = Connection::open(tmp.path().join("log.sqlite")).unwrap();
    (tmp, connection)
}

fn strings(connection: &Connection, query: &str) -> Vec<String> {
    connection
        .prepare(query)
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn count(connection: &Connection, query: &str) -> i64 {
    connection.query_row(query, [], |row| row.get(0)).unwrap()
}

fn seeded() -> Value {
    json!({
        "trigger": "hz(1, hour)",
        "generator": {
            "type": "object",
            "properties": {
                "name": { "type": "string", "pattern": "[a-z]{8}" }
            }
        }
    })
}

#[test]
fn each_reference_in_a_function_has_its_own_identity() {
    let (_tmp, connection) = run(
        json!({
            "takes": seeded(),
            "pundits": seeded(),
            "visit": {
                "trigger": "hz(1, hour)",
                "generator": {
                    "type": "function",
                    "expression": "{'take': take.name, 'other': other.name, 'pundit': pundit.name}",
                    "variables": {
                        "take": { "type": "reference", "effect": "takes" },
                        "other": { "type": "reference", "effect": "takes" },
                        "pundit": { "type": "reference", "effect": "pundits" }
                    }
                }
            }
        }),
        json!({}),
    );

    assert_eq!(
        strings(
            &connection,
            "SELECT DISTINCT reference FROM input_references ORDER BY reference"
        ),
        vec!["variables.other", "variables.pundit", "variables.take"]
    );

    let visits = count(
        &connection,
        "SELECT COUNT(*) FROM inputs WHERE effect = 'visit'",
    );
    assert!(visits > 0);
    assert_eq!(
        count(&connection, "SELECT COUNT(*) FROM input_references"),
        visits * 3,
        "every visit records one row per reference"
    );

    let mismatches = count(
        &connection,
        "SELECT COUNT(*) FROM inputs i
         JOIN input_references r ON r.input_id = i.id
         JOIN inputs t ON t.id = r.referenced_input_id
         WHERE i.data ->> ('$.' || substr(r.reference, 11)) != t.data ->> '$.name'
            OR t.effect != CASE r.reference WHEN 'variables.pundit' THEN 'pundits' ELSE 'takes' END",
    );
    assert_eq!(
        mismatches, 0,
        "each row joins to the input whose value was used"
    );
}

#[test]
fn each_use_of_a_custom_type_has_its_own_identity() {
    let (_tmp, connection) = run(
        json!({
            "takes": seeded(),
            "pair": {
                "trigger": "hz(1, hour)",
                "generator": {
                    "type": "object",
                    "properties": {
                        "first": { "type": "take_ref" },
                        "second": { "type": "take_ref" }
                    }
                }
            }
        }),
        json!({
            "take_ref": {
                "generator": {
                    "type": "object",
                    "properties": { "take": { "type": "reference", "effect": "takes" } }
                }
            }
        }),
    );

    assert_eq!(
        strings(
            &connection,
            "SELECT DISTINCT reference FROM input_references ORDER BY reference"
        ),
        vec![
            "properties.first.properties.take",
            "properties.second.properties.take"
        ]
    );
}

#[test]
fn an_array_of_references_records_every_sample() {
    let (_tmp, connection) = run(
        json!({
            "takes": seeded(),
            "list": {
                "trigger": "hz(1, hour)",
                "generator": {
                    "type": "object",
                    "properties": {
                        "takes": {
                            "type": "array",
                            "minItems": 3,
                            "maxItems": 3,
                            "items": { "type": "reference", "effect": "takes" }
                        }
                    }
                }
            }
        }),
        json!({}),
    );

    let lists = count(
        &connection,
        "SELECT COUNT(*) FROM inputs WHERE effect = 'list'",
    );
    assert!(lists > 0);
    assert_eq!(
        count(
            &connection,
            "SELECT COUNT(*) FROM input_references WHERE reference = 'properties.takes.items'"
        ),
        lists * 3
    );
}

#[test]
fn a_reference_at_the_root_has_an_empty_identity() {
    let (_tmp, connection) = run(
        json!({
            "takes": seeded(),
            "copy": {
                "trigger": "hz(1, hour)",
                "generator": { "type": "reference", "effect": "takes" }
            }
        }),
        json!({}),
    );

    assert_eq!(
        strings(
            &connection,
            "SELECT DISTINCT reference FROM input_references"
        ),
        vec![""]
    );
}

#[test]
fn reopening_a_log_from_before_references_adds_the_table() {
    let tmp = TempDir::new().unwrap();
    let connection = Connection::open(tmp.path().join("log.sqlite")).unwrap();
    connection
        .execute_batch(
            "
            PRAGMA user_version = 1;
            CREATE TABLE inputs (
                id INTEGER NOT NULL, effect TEXT NOT NULL, timestamp INTEGER NOT NULL,
                data TEXT NOT NULL, metadata TEXT NOT NULL
            );
            CREATE TABLE outputs (
                channel TEXT NOT NULL, input_id INTEGER, timestamp INTEGER NOT NULL,
                level TEXT NOT NULL, data TEXT NOT NULL, metadata TEXT NOT NULL
            );
            CREATE TABLE metadata (
                type TEXT NOT NULL, segment TEXT, timestamp INTEGER,
                input_id INTEGER, output_id INTEGER, data TEXT
            );
            INSERT INTO inputs VALUES (1, 'takes', 0, '{}', '[]');
            ",
        )
        .unwrap();
    drop(connection);

    let log = SqliteLog::in_dir(tmp.path()).unwrap();
    log.push_input(
        rngo::Input::new(2, "copy", jiff::Timestamp::UNIX_EPOCH, json!({}))
            .references(vec![rngo::generator::InputReference::new("", 1)]),
    )
    .unwrap();
    drop(log);

    let connection = Connection::open(tmp.path().join("log.sqlite")).unwrap();
    assert_eq!(
        connection
            .query_row(
                "SELECT input_id, reference, referenced_input_id FROM input_references",
                [],
                |row| Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?
                )),
            )
            .unwrap(),
        (2, String::new(), 1)
    );
}
