# The log

Each `rngo eval` writes its run to `log.sqlite` in its run directory (`.rngo/evals/<id>/`, linked from `.rngo/evals/last`). `SqliteLog` writes the same file from Rust. SQL signals query it, and so can any SQLite client, so its tables are a public contract: a change to them bumps the log version and gets a note in [MIGRATING.md](MIGRATING.md#log).

## Version

This layout is **version 1**. A log records its version in SQLite's `user_version` header (`PRAGMA user_version`), and `SqliteLog::VERSION` is the version a given rngo reads and writes. Opening an existing log of another version, or one written before logs were versioned, is an error that leaves the file untouched.

All timestamps are milliseconds since the Unix epoch, and JSON columns hold JSON text (query them with SQLite's `->>` operator or `json_extract`).

## `inputs`

One row per input an effect produced and the proxy sent, in the order they were sent.

| Column | Type | |
|---|---|---|
| `id` | integer | The input's id, unique and increasing across the run. |
| `effect` | text | The key of the effect that produced it. |
| `timestamp` | integer | The input's simulated time. |
| `data` | JSON | The generated value. |
| `metadata` | JSON | An array of generator metadata: objects with a `type`, an optional `attribute` (a JSON pointer into `data`) and optional `data`. |
| `namespace` | text or null | The namespace of the effect's fully qualified key: the spec's `key`, or null without one. |
| `resource` | text or null | The part of the effect's key before its first period, or null if it has none. |
| `action` | text or null | The rest of the effect's key (all of it when it has no period). Null only in rows logged before these columns existed. |

## `outputs`

One row per output a channel reported, such as a line a `stream` command printed.

| Column | Type | |
|---|---|---|
| `channel` | text | The key of the channel that reported it. |
| `input_id` | integer or null | The input it answers, or null for output reported outside a send (such as a `stream` command's later lines, or a hook command's). |
| `timestamp` | integer | When it was reported (wall clock). |
| `level` | text | `info`, `warning` or `error`. |
| `data` | text | The output's text. |
| `metadata` | JSON | An array of generator metadata, as on `inputs`. A line a channel's hook printed (`info` from stdout, `warning` from stderr, so a signal counting a channel's errors doesn't count them) has one of type `hook`, whose `data` names the hook: `{ "phase": "setup" \| "teardown", "hook": <name> }`. |

## `input_references`

One row per earlier input a `reference` generator sampled while generating an input, so a query can join an input to the inputs it was built from. A reference that samples more than once for one input (for example, as an `array`'s items) has a row per sample. Skipped attempts have none.

| Column | Type | |
|---|---|---|
| `input_id` | integer | The input that was generated. |
| `reference` | text | Which reference sampled it: the reference's place in its effect's `generator`, as the spec fields leading to it joined with `.`, e.g. `variables.take` for a `function` variable or `properties.authors.items` for an `array` property. Inside a custom generator type, it counts from where the type is used (`properties.author.properties.id`), so each use has its own. A reference that is the whole generator is the empty string. It stays the same across evals of an unchanged spec. |
| `referenced_input_id` | integer | The input it sampled. |

For example, to pair each visit with the take it visited:

```sql
select visit.id, take.data ->> '$.headline'
from inputs visit
join input_references r on r.input_id = visit.id and r.reference = 'variables.take'
join inputs take on take.id = r.referenced_input_id
where visit.effect = 'browser.take.visit'
```

A log written before this table existed gains it when reopened; its earlier inputs have no rows.

## `metadata`

Facts about the run that aren't inputs or outputs, told apart by `type`.

| Column | Type | |
|---|---|---|
| `type` | text | What the row records; see below. |
| `segment` | text or null | A sub-key some types use. |
| `timestamp` | integer or null | When it happened, for types that have a time. |
| `input_id` | integer or null | The input it concerns, if any. |
| `output_id` | integer or null | The output (its `rowid`) it concerns, if any. |
| `data` | JSON or null | The type's own fields. |

These types are part of the contract:

- `skipped`: an attempt an effect skipped (for example, a reference with nothing to refer to). `timestamp` is the attempt's simulated time; `data` is `{ "effect": <key>, "metadata": [<generator metadata>] }`.
- `unparsed_output`: an output a `reference` with `output.parse` couldn't read, so it passed it over. `input_id` and `output_id` are the input and the output; `data` is `{ "effect": <key>, "parse": "json", "error": <why it didn't parse> }`. Only written for effects some reference reads with `parse`, once per output.
- `timing`: wall-clock marks for the run. `data` is `{ "key": "simulation_start" | "simulation_end", "timestamp": <ms> }`. A run that sends no input has neither.
- `batch`: one per run of a `batch` channel's command. `segment` is the channel key. `data` is `{ "channel", "batch", "effect", "table", "first_input_id", "last_input_id", "size", "started_at", "ended_at", "exit_status" }`:
  - `batch`: the batch's number on its channel. Numbers increase through the run but can skip numbers whose files an earlier run left in the directory.
  - `effect` / `table`: with `split: effect`, the file's effect and table (as in `RNGO_BATCH_EFFECT` and `RNGO_BATCH_TABLE`); otherwise null. A batch split by effect has one row per file.
  - `first_input_id` / `last_input_id`: the first and last input in the file. It holds the channel's inputs between them (of its effect, with `split`), except those whose format failed (which have error outputs instead) and, with `split`, those whose keys put them in another file.
  - `size`: how many inputs the file held.
  - `started_at` / `ended_at`: wall-clock milliseconds when the command started and exited. The command's outputs fall between them.
  - `exit_status`: the command's exit code, or null if a signal killed it.

  A command that fails still writes its row before the run stops; the files of its batch that never ran have none. A batch interrupted by a second Ctrl-C may have no row. To check every batch loaded:

  ```yaml
  batches-loaded:
    type: sql
    query: SELECT count(*) FROM metadata WHERE type = 'batch' AND (data ->> 'exit_status') IS NOT 0
    expect: result == 0
  ```
- `hook`: one per hook of a channel that ran or was skipped. `segment` is the channel key. `data` is `{ "channel", "phase", "hook", "type", "started_at", "ended_at" }`, plus `command` and `exit_status` for a `command` or `service`, `stopped` for a `service`, `passed` for a `wait`, and `skipped` for a hook that didn't run:
  - `phase`: `setup` or `teardown`.
  - `hook`: the hook's name.
  - `type`: `command`, `service` or `wait`.
  - `started_at` / `ended_at`: wall-clock milliseconds when it started and ended (for a service, when it exited).
  - `exit_status`: its exit code, or null if a signal ended it (as when rngo stops a service).
  - `stopped`: true when rngo stopped the service as the eval ended; false when it exited on its own first.
  - `passed`: whether the `wait` check passed.
  - `skipped`: true when the hook didn't run because a hook it needs failed or didn't run; `started_at` and `ended_at` are then both when it was skipped.

  A setup hook that never started, because setup failed first, has no row, and a second Ctrl-C can leave a service without one. To check that no service died mid-eval:

  ```yaml
  services-stayed-up:
    type: sql
    query: SELECT count(*) FROM metadata WHERE type = 'hook' AND data ->> 'type' = 'service' AND data ->> 'stopped' = 'false'
    expect: result == 0
  ```
- `signal`: one per signal, written by the audit. `data` is `{ "key": <signal key>, "status": "success", "value": <query result>, "eval": { "expectation": <expect>, "passed": <bool> } | null }`, or `{ "key": <signal key>, "status": "error", "error": <message> }`.

Types starting with `_` (such as `_unique_reference`) are rngo's own bookkeeping and may change in any release.
