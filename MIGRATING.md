# Migrating

## Specs

A spec declares the format it uses with a top-level `version`. A spec with no `version` is version 1. `rngo` reads one version at a time and says so when a spec declares another.

Editors can validate and autocomplete specs with the JSON Schemas in `schema/v1/`. `rngo init` adds the `$schema` line to a new `spec.yml`.

### Version 1

The first versioned format. Specs written before versioning were already in it if they use `prototypes`, `generators` and flat `channels`. If `rngo` reports a key from before versioning, update it:

- `phases`: replaced by `prototypes` (named defaults an effect opts into with `prototype`); a prototype takes `start`, `end`, `limit` and `channel`, not lists of effects or channels.
- `schemas`: renamed to `generators`.
- a channel's `target`: removed; put the target's fields (`type`, `command`, ...) under the channel's `transport`, next to its `format`.

A channel's delivery is under `transport`. If `rngo` reports an unknown field `type` or `command` on a channel, move the channel's `type` and that type's fields (`command`, `size`, `split`) under `transport`, and leave `format` where it is:

```yaml
transport:
  type: batch
  command: ./load.sh
  size: 500
format:
  type: csv
```

Scenarios are defined at the top level of the spec, as changes to the rest of it. If `rngo` reports an unknown field `scenarios` on a prototype, move each scenario to a top-level `scenarios` key in `spec.yml`, or to its own `.rngo/scenarios/<name>.yml`, with `type: merge` and the prototype it changes under `value`. If several prototypes define the same scenario, they go in one. For example, this:

```yaml
prototypes:
  backfill:
    start: now - years(2)
    scenarios:
      small:
        start: now - months(2)
```

becomes:

```yaml
prototypes:
  backfill:
    start: now - years(2)
scenarios:
  small:
    type: merge
    value:
      prototypes:
        backfill:
          start: now - months(2)
```

An unknown field on an effect, a trigger object, a scenario, a channel or a custom generator is rejected rather than ignored. Such a field never did anything, so remove it, or fix the typo it hides (`limt` for `limit`, `chanel` for `channel`).

A `start` or `end` is a date, a date and time, or an expression that gives a time. If `rngo` says one is a plain number, write it as a date and time (`2024-01-01T00:00:00Z` for `1704067200`). A time with no zone, as in `2024-01-01 10:00`, is in UTC; it used to be dropped, so remove it to keep starting at midnight.

A `month` in an expression is 30 days; it used to be 28. To keep the old length, write `days(28)` for `month` and `weeks(4 * n)` for `months(n)`, e.g. `weeks(24)` for `months(6)`.

## Log

A log (`log.sqlite`) records the version of its table layout, which the [log reference](https://rngo.dev/docs/reference/log) documents. `rngo` opens only logs of the version it writes, and reports a log of another version, or one written before logs were versioned, without changing it. SQL signals written against one version may need updating for the next.

### Version 1

The first versioned layout: the `inputs`, `outputs` and `metadata` tables as written by rngo 0.40, now stamped with `PRAGMA user_version = 1`. Logs written before versioning can still be read directly with SQLite, but `SqliteLog::in_dir` won't reopen them; start a new log instead.
