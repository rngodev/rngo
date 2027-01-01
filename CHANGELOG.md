# Changelog

Each release has a section named after its version. Changes that break existing specs say how to update them; the full spec migration guide is in [MIGRATING.md](MIGRATING.md).

## Unreleased

### Added

- **Repeating an eval.** `rngo eval --like last` runs the current spec with an earlier eval's `now`, seed and scenarios, so it sends the same inputs. `rngo eval --now 2026-12-30T22:26:07Z` sets only `now`. Every eval prints its `now` and records it in the log, and `rngo audit export` includes it.
- **Running several inputs at once on an `exec` channel.** Set `concurrency` on its transport, e.g. `concurrency: 4`; it defaults to 1. The same seed still gives the same inputs. An input waits for any it references, and for the one that triggered it; otherwise they may overlap.
- `Channel::concurrency` and `Channel::job` let a custom channel run several inputs at once. When using such a channel without the CLI, call `Proxy::wait_for_effects` with `Simulation::next_reads_outputs_of` before each step, so that references to outputs are repeatable. A custom generator that reads outputs from the log declares it with `GeneratorBuildVisitor::reads_outputs_of`.
- `Input::triggered_by` is the input that triggered an effect triggered by another effect.

### Fixed

- `SimulationBuilder::now` applies to a parsed spec's own `start` and `end`. An expression that does more than add to or subtract from `now`, such as rounding it, used the current time instead.

## 0.46.0 - 2026-12-30

### Changed

- **Breaking (CLI output):** `rngo eval` prints a header with the seed, simulated start and end, and scenarios, then `Setup`, `Simulation`, `Teardown` and `Audit` sections, then a one-line summary that agrees with the exit code, e.g. `✓ Passed  2 signals passed in 48.2s`. In a terminal, each hook's line updates in place as it runs. Otherwise each hook prints a line when it starts and when it finishes, and the number of inputs and outputs is printed too. To migrate a script that reads the old text, such as `(passed)` or `seed: 42`, use the exit code or [`rngo audit export`](https://rngo.dev/docs/cli/audit/export).
- **Breaking (CLI output):** with `rngo eval --stdout`, the audit is printed to stderr, so stdout has only inputs. To migrate, read the audit from stderr or with `rngo audit export`.
- **Breaking (specs):** dividing whole numbers in a trigger's rate keeps the fraction, so `3 / 2` is 1.5, not 1. To migrate a rate that relied on rounding down, use `int(3 / 2)`.
- **Breaking (log):** the log is version 2, with its tables normalized, which makes a large eval's log about a third smaller. `inputs` and `outputs` have an `effect_id` and `channel_id` instead of repeating names, and an effect's `namespace`, `resource` and `action` are only in the new `effects` table. To migrate, use the new `view_inputs` and `view_outputs`, which have the `effect` and `channel` names, in signals that filter by them. `exec` rows in `metadata` are now rows of `execs`, `metadata.segment` is now `channel_id` and `effect_id`, and `input_references.reference` is now `reference_id`. See [MIGRATING.md](MIGRATING.md#version-2) for each query to update. `rngo` refuses version 1 logs, including `rngo audit export`, so run the eval again to export it.
- **Breaking (Rust API):** `ProxyBuilder::on_hook` calls its closure with a `hooks::HookEvent` instead of a `&str`, each time a hook's status changes instead of only when it starts. To migrate, read the event's `channel`, `hook`, `phase`, `kind` and `status`; `HookStatus::Started` is when it used to be called.
- **Breaking (Rust API):** `LogWriter` has three more required methods: `push_exec`, `describe_channel` and `describe_effect`. To migrate a custom log, record what they're given, or return `Ok(())` to ignore it; a log that wraps another should pass them on.
- **Breaking (Rust API):** `ChannelBuilder` has a required `kind` method, the type of the channel's transport. To migrate a custom channel, return its parser's `key`.
- **Breaking (Rust API):** `Metadata::segment` is replaced by `Metadata::channel` and `Metadata::effect`, and `batch`, `hook`, `skipped` and `unparsed_output` metadata no longer have `channel` or `effect` in `data`. To migrate, set and read those fields instead.
- **Breaking (Rust API):** the `exec` channel reports each command as an `ExecRun` through `LogWriter::push_exec`, instead of as `exec` metadata. To migrate a custom channel that wrote `exec` metadata, call `OutputSender::exec`.
- **Breaking (Rust API):** `SqliteLog` enforces foreign keys, so an output, exec or metadata row about an input or output that isn't logged is an error. To migrate, log the input first.
- A trigger's rate that isn't finite, such as one divided by zero, is an error.
- An effect follows its trigger's rate as it changes. The rate used to be read only when the effect fired, so an effect with a rate of 0 ended, and one with a rate just above 0 could wait past the end of the simulation, however fast the rate grew. Now the rate is read repeatedly between inputs, and an effect fires again once its rate is positive, e.g. with `hz(10, hour) * offset / 86400`. An effect with no `end` ends after 10 years without firing. A trigger that uses `offset` can give different inputs for the same seed than it did before.

### Added

- **Whole numbers and decimals in a trigger's rate.** They can be mixed, e.g. `hz(3, hour) * (1 + offset / 86400)`, which used to need `1.0` and `86400.0`. `hz` also takes a decimal, e.g. `hz(3.5, hour)`.
- **Effects and channels in the log.** Its `effects` and `channels` tables list everything in the spec, even an effect that produced no input, so a signal can check that every effect ran: `SELECT count(*) FROM effects WHERE id NOT IN (SELECT effect_id FROM inputs)`.
- `Simulation::describe_effects` records a simulation's effects in a log. Without it, a log has only the effects that produced or skipped an input.
- `Simulation::start` and `Simulation::end` give the time range its effects cover.

## 0.45.0 - 2026-12-29

### Added

- **Several scenarios in one eval.** `rngo eval` takes `--scenario` more than once, so the amount of data and the environment can be chosen separately, e.g. `rngo eval --scenario small --scenario ci`. They apply in the order given, and the last one to change a field wins. One given again only applies at its last position.
- **A seed for one eval.** `rngo eval --seed <n>` uses `n` instead of the seed in the spec or a scenario, and `--seed random` picks a new one, so a repeat run is unlikely to collide with an earlier one's data. The seed is printed to stderr; pass it back to make the same random choices again.
- **`rngo audit export`.** Prints the results of an eval as JSON, as Markdown with `--format markdown`, e.g. for a GitHub job summary, or as JUnit XML with `--format junit`, so a CI system can show each signal as a test: how it ended, each signal's result, what failed and why, and how many inputs and outputs there were. JUnit XML has only the eval's and signals' results. It exports the last eval, or the one given to `--eval` by ID or path. The JSON follows the versioned schema in `schema/audit-export/`. See the [`rngo audit export` reference](https://rngo.dev/docs/cli/audit/export).
- **How an eval ended.** Every eval that finishes, breaks or is stopped logs one `outcome` row in the `metadata` table, `{ status, error, ended_at }`, where `status` is `passed`, `failed`, `stopped` or `errored`.
- **What an eval ran with.** Every eval's log has one `run` row in its `metadata` table, `{ seed, scenarios, started_at }`: the seed it used, the names of the scenarios applied in order, or an empty list if there were none, and when it started. It's documented in the [log reference](https://rngo.dev/docs/reference/log).
- `SpecBuilder::scenarios` lists the scenarios a builder will apply, in order and without repeats.

### Changed

- **Breaking (Rust API):** calling `SpecBuilder::scenario` again adds a scenario instead of replacing the one given before. To migrate, call it only for the scenarios to apply.
- **Breaking (Rust API):** an error in a named prototype's `start`, `end` or `limit` is the new `BuildError::Prototype { prototype, key, message, .. }`, whose `key` is a `PrototypePart`, instead of `BuildError::Simulation`, and `SimulationKey::Limit` is gone. To migrate, match `BuildError::Prototype` for these, with `PrototypePart::Limit` in place of `SimulationKey::Limit`. `BuildError::Simulation` still covers the top-level `start` and `end`.
- **Breaking (specs):** a `start` or `end` that comes out as a plain number is an error. It used to be read as seconds since 1970, so a mistyped date such as `2024-13-01` or `2024/01/01` was taken as a calculation and started the eval in January 1970. The error now says what's wrong with the date. To migrate, write epoch seconds as a date and time, e.g. `2024-01-01T00:00:00Z` for `1704067200`.
- **Breaking (specs):** a `start` or `end` with a time but no `Z` or offset keeps its time, in UTC or in the time zone named after it, e.g. `2024-01-01 10:00` or `2024-01-01T10:00[America/New_York]`. The time used to be dropped, starting at midnight UTC. To migrate, remove the time to keep starting at midnight.
- **Breaking (specs):** `month` and `months(n)` count a month as 30 days, as documented, instead of 28. `now - months(6)` goes back 180 days instead of 168, and `hz(10, month)` is slightly slower. To keep the old length, write `days(28)` for `month` and `weeks(4 * n)` for `months(n)`.

### Fixed

- **Prototype errors say where they are.** A bad `start` or `end` on a prototype is reported at its field, e.g. ``failed to build `prototypes.recent.end`: ...``, instead of only as "failed to build simulation", and so is a top-level `start` that isn't before `end`. In Rust, an error in an `end` is no longer labelled as one in `start`.
- **`start` and `end` expressions give exactly the time they say.** The clock's fraction of a second used to be added to an expression such as `timestamp("2024-01-01T00:00:00Z")` or `prototype.start + days(5)`, so evals with the same seed had inputs up to a second apart. `now` is also the same instant in all of a spec's prototypes and effects. Inputs' times in evals that use such expressions may move by up to a second. In Rust, an expression without `now` is no longer shifted by the difference between `SimulationBuilder::now` and the clock.

## 0.44.0 - 2026-12-28

### Added

- **`shell` template helper.** `{{shell value}}` inserts a value as one quoted argument for the shell an `exec` command runs in, so generated text with spaces, quotes or `$` reaches the command unchanged, e.g. `node scripts/browse.mjs {{shell data}}`. A string is quoted as it is; any other value as JSON. It quotes for `sh` on macOS and Linux and for `cmd` on Windows, where a value with a line break is a render error, since `cmd` can't pass one.
- **How long each `exec` input took to run.** The log's `metadata` table has an `exec` row for each input an `exec` channel ran, including one whose command failed, with the input's `input_id` and `{ channel, started_at, ended_at, exit_status }` (`started_at` and `ended_at` are wall-clock milliseconds). A SQL signal can fail when an effect's inputs are slow:

  ```yaml
  home-page-loads-quickly:
    type: sql
    query: >
      SELECT max((m.data ->> 'ended_at') - (m.data ->> 'started_at'))
      FROM metadata m
      JOIN inputs i ON i.id = m.input_id
      WHERE m.type = 'exec' AND i.effect = 'browser.home.visit'
    expect: result < 2000
  ```

- **`merge` generator.** A `merge` runs each of its `generators` and combines the objects they produce into one, so a set of fields shared across effects can be a custom generator type that each effect merges with its own. A later generator's field wins, and the merge is shallow. If a generator skips, the input skips; if one produces something other than an object, an error is recorded and the input skips.

  ```yaml
  generators:
    row:
      generator:
        type: object
        properties:
          id: { type: string, pattern: "[a-zA-Z0-9]{32}" }
          created_at: { type: context, path: [clock, now] }
  effects:
    posts.create:
      generator:
        type: merge
        generators:
          - type: row
          - type: object
            properties:
              title: { type: string, pattern: "[A-Za-z ]{10,50}" }
  ```

### Changed

- **A spread window can be shorter than its `limit`.** An effect with an `end`, a `limit` and no `trigger` no longer fails to build when its window is shorter than `limit` milliseconds; several of its inputs then share a timestamp.
- **`LogReader::next_for_effect` replaces `last_for_effect`** in the library. It returns the earliest-logged input of an effect after a given id. A custom `LogReader` needs to implement it instead.
- **Error messages read cleanly.** A spec error no longer wraps its message in backticks, so ``failed to build `effects.a.trigger`: `could not compile expression: ...` `` is now ``failed to build `effects.a.trigger`: could not compile expression: ...``; spec paths and names keep theirs. The CLI prints each error on its own `error:` line, indents the further lines of a multi-line error under it, and with `--scenario` names the scenario once, with its errors indented under it. In the library, a `ParseErrors` or `BuildErrors` indents the further lines of each error too. Code that matches on error text needs updating.

### Fixed

- A reference with `output` no longer samples an input whose `exec` command failed (exited non-zero or was killed by a signal), so a later action can't reuse, say, a session from a sign-in that printed one and then failed. The failed command's outputs are logged as before; join them to the input's `exec` metadata to tell them apart.
- An effect triggered by another effect (`trigger: { type: effect, key }`) fires once for every input of that effect. It used to fire once when several of those inputs shared a timestamp, and not at all for an input at the very start of the simulation.
- On Windows, an `exec`, `stream`, `batch` or hook command that starts with a quoted program path, such as `"C:\Program Files\tool.exe" --flag "value"`, no longer has its first and last quotes stripped by `cmd`.

## 0.43.0 - 2026-12-24

### Added

- **Channel hooks.** A channel can declare named `hooks` that `rngo eval` runs around an eval that sends it inputs, so a project needs no wrapper script to prepare its target:

  ```yaml
  hooks:
    browser:
      phase: setup
      run:
        type: service
        command: lightpanda serve --port 9222
    browser-ready:
      phase: setup
      needs: [browser]
      run:
        type: wait
        command: curl -fsS http://127.0.0.1:9222/json/version
        timeout: 60
  ```

  - `phase` is `setup`, before the first input is sent, or `teardown`, once the eval ends, however it ends.
  - `run` is a `command` (runs to completion), a `service` (kept running until the eval ends; setup only) or a `wait` (retries a `command` until it exits zero, for `timeout` seconds, 30 by default).
  - `needs` names hooks of the same channel that must succeed first. Hooks that don't need each other run at the same time.
  - A failed setup hook, or a service exiting during setup, stops the eval. A failed teardown hook is a warning. A service exiting mid-eval makes the eval exit 1 at the end.
  - Hooks' output is logged as outputs of the channel, stderr at `warning`, and each hook writes a `hook` row to the log's `metadata` table.
  - `--dry-run` checks hooks without running them, and `--stdout` skips them.

  In Rust, `ProxyBuilder::hooks` takes a channel's `hooks::Hooks`, `ProxyBuilder::on_hook` reports progress, `Proxy::hook_report` lists what went wrong after setup, `StopHandle::kill_processes` kills running hook processes, and `BuildError::Setup` is a failed setup.
- **Top-level scenarios.** A scenario can change any part of the spec, not just a prototype's `start` and `end`. It's written under a top-level `scenarios` key or in `.rngo/scenarios/<name>.yml`, with a `type` that says how it's applied. The only one so far is `merge`, which merges its `value`, in the same shape as the spec, into the spec: objects merge key by key, `null` removes a key, and any other value, including a list, replaces the spec's; an object given a different `type` replaces the whole object. Every scenario is checked on every eval, selected or not. `schema/v1/scenario.schema.json` validates scenario files in editors.
- **Qualified effect keys.** Every effect has a fully qualified key, `namespace/resource.action`: the spec's `key` is the namespace, and the effect's name splits at its first period into resource and action. Specs still name effects as they do today. The log's `inputs` table has `namespace`, `resource` and `action` columns (an existing log gains them when reopened), and `template` formats can use `effect.namespace`, `effect.resource` and `effect.action`. In Rust, each `Input` carries its `EffectKey` as `key`, and `SimulationBuilder::namespace` sets the namespace.
- **References to outputs.** A `reference` with `output` samples only inputs that have an output it can read, and returns `{ input, output }`. `output.select` picks the `first`, `last` (the default) or `all` of an input's outputs, and `output.parse: json` reads them as JSON. Outputs at `error` level don't count, and one that isn't JSON is passed over and noted in an `unparsed_output` metadata row. An effect with no channel, or one on a `stdout`, `stream` or `batch` channel, can't be referenced this way. In Rust, `ReferenceBuilder::output` takes a `generator::OutputSelect` and `generator::OutputParse`, `ChannelBuilder::interactive` says whether a channel ties outputs to inputs, and `generator::Cursor` is exported.
- **Logged samples.** The log records which earlier input each `reference` sampled in a new `input_references` table, so a signal can join an input to the inputs it was built from. An existing log gains the table when reopened. In Rust, `GeneratorResult::references` and `Input::references` carry the samples as `generator::InputReference`s.
- **Effect subdirectories.** Effect files can go in a subdirectory of `.rngo/effects/` named after a prototype: `.rngo/effects/api/user.post.yml` is effect `user.post` with `prototype: api` unless it sets its own. Subdirectories can't be nested, and two effect files can't share a name.

### Changed

- **Breaking (spec):** a channel's delivery moves under a `transport` key, which every channel needs: `type` and that type's own fields (`command`, `size`, `split`) go there, while `format` stays on the channel. To migrate, move them:

  ```yaml
  transport:
    type: stream
    command: psql -q $DATABASE_URL
  format:
    type: sql
  ```

  Unknown fields on a channel are now errors.
- **Breaking (spec):** a prototype no longer takes `scenarios`. Move each scenario to the top level, with its `start` and `end` under the prototype they change (`type: merge`, then `value.prototypes.<prototype>`). [MIGRATING.md](MIGRATING.md) has an example. The spec `version` stays 1.
- An effect with an `end` and a `limit` but no `trigger` now fires exactly `limit` times, spread across its window, instead of once a day from the start. The window must be at least `limit` milliseconds long. Set `trigger: hz(1, day)` to keep the old behavior.
- An input built with a `reference` no longer copies the sampled input's generator `metadata` into its own.
- **Breaking (Rust API):** `spec::Prototype::scenarios` and `Spec::with_scenario` are gone, and `spec::Scenario` is now an enum with one variant per scenario `type`, held by `Spec::scenarios`. `Spec::builder(value).scenario(name).build()` builds a spec with one applied. `spec::from_value` still builds one without.
- **Breaking (Rust API):** `spec::Channel` is a closed struct with `transport` (a `spec::Transport`, holding the `kind` and `fields` that were on the channel), `format` and `hooks`. A custom `ChannelParser` reads its fields from `channel.transport.fields` and its format from `channel.format`, and reports a transport field's errors at `["transport", <field>]`.
- **Breaking (Rust API):** `LogReader::random_for_effect` and `unique_for_effect` take an `InputFilter` after the effect key, and `LogReader` gains a required `outputs_for_input`, every output tied to an input in the order they were logged. Callers can pass `&InputFilter::new()`, which lets every input through. A custom `LogReader` returns only inputs that pass the filter and keeps unique cursors separate per filter.
- **Breaking (Rust API):** the error enum `EffectKey` is renamed `EffectPart`; `EffectKey` is now an effect's fully qualified key. To migrate, rename `EffectKey::Trigger` and the rest to `EffectPart::Trigger`.
- **Breaking (Rust API):** `SimulationBuilder::limit`, the run-wide input limit, is removed. To migrate, stop iterating after the Nth `Step::Input`, e.g. `simulation.filter_map(|step| step.unwrap().into_input()).take(n)`. `rngo eval --limit` behaves as before.
- The log's tables are now documented in the [log reference](https://rngo.dev/docs/reference/log) instead of `LOG.md`.

## 0.42.0 - 2026-11-30

### Added

- A `batch` channel (`type: batch`, `build::batch()`) for loading many backdated inputs at once. It appends inputs to numbered files in the run's `batches/<channel>/` directory and runs its `command` once per file, every `size` inputs (10,000 by default) and once more when the run finishes, including after Ctrl-C. The command gets the file's path in `RNGO_BATCH_FILE` and its contents on stdin. A file is deleted once its command succeeds; a command that exits non-zero fails the run, and its file is kept. A partial batch is also sent before the run sends an input to another channel and before a `--realtime` wait, so an input on another channel (such as an API call) finds the rows it depends on already loaded.
- `Channel::flush`, which the proxy calls on the last channel used before sending to a different one and before a realtime wait. It does nothing by default; a custom channel that holds inputs back delivers them there.
- `ProxyBuilder::dir` gives channels a directory to write files in, read with `ChannelBuildContext::dir`. `ChannelBuildContext::realtime` tells a channel whether the proxy is realtime. `ChannelError::batch` reports a failed batch.
- A `csv` format (`type: csv`, `build::csv_format()`) that writes an input's `data` object as one CSV row with no header, for bulk loaders such as Postgres `COPY`: one field per key in key order, `null` as an empty field, strings always quoted, arrays and objects as quoted JSON. Data that isn't an object is reported as an error output and left out.
- `split: effect` on a `batch` channel (`BatchBuilder::split_by_effect`) writes one file per effect and column list, and runs the command once per file, parents first, with `RNGO_BATCH_EFFECT`, `RNGO_BATCH_TABLE` (the effect's `metadata.table`, else its key) and `RNGO_BATCH_COLUMNS` set. A failed file stops the run and is kept with the files after it; files already loaded stay loaded. `BatchBuilder::effect_table` and `load_after` set tables and load order in Rust, and `ChannelError::with_batch_target` names a failed file's effect and table.
- Each run of a `batch` channel's command writes a `batch` metadata row to the log (documented in the [log reference](https://rngo.dev/docs/reference/log)): its channel, batch number, effect and table (with `split: effect`), first and last input id, size, start and end times, and exit status, so a signal can check that every batch loaded. A failed command writes its row before the run stops. `OutputSender::metadata` lets a custom channel write metadata rows too.
- With `split: effect`, a `batch` command also gets `RNGO_BATCH_TABLE_QUOTED` and `RNGO_BATCH_COLUMNS_QUOTED`: the table and columns with each name in double quotes and any `"` in it doubled (`"Posts"`, `"id","createdAt"`), so mixed-case names load in Postgres, SQLite and DuckDB without quoting them in the command. Quoted names are case-sensitive, so with them an effect's `metadata.table` and data keys must match the database's names exactly.

### Changed

- When a channel fails mid-run, `rngo eval` still finishes the other channels and commits the log before reporting the error.
- **Breaking (Rust API):** `Channel::finish` returns `Result<(), ChannelError>` and `Proxy::finish` returns `Result<(), ProxyError>`, so a channel can report a failure while finishing. `Proxy::finish` finishes every channel before returning the first error. To migrate, a custom channel that overrides `finish` returns `Ok(())`. Callers of `Proxy::finish` that use `?` into `Box<dyn Error>` need no change; code that matched on its `LogError` matches `ProxyError::Log` instead.

### Fixed

- On Windows, `rngo eval` no longer needs administrator rights or Developer Mode: when it can't create the `.rngo/evals/last` symlink, it creates a directory junction instead.
- If `.rngo/evals/last` can't be updated, `rngo eval` prints a warning and runs anyway instead of failing.

## 0.41.0 - 2026-11-23

### Added

- Logs record the version of their table layout (`SqliteLog::VERSION`, stored in `PRAGMA user_version`), and the tables SQL signals query are documented in the [log reference](https://rngo.dev/docs/reference/log).
- A spec declares its format in a top-level `version` (currently 1), and `rngo` reports a spec in a format it doesn't read. JSON Schemas for editors are in `schema/v1/`, and `rngo init` adds the `$schema` line to a new `spec.yml`.
- `rngo init` installs the agent skills release that matches the CLI version.
- `exec` and `stream` channels work on Windows.
- The docs on docs.rs include items behind the `schema` feature, such as `spec::json_schema`, marked with the feature they need.
- Builder `start` and `end` accept a `jiff::SignedDuration`, relative to now. The crate README writes them as spec expressions, such as `.start("now - days(7)")`.
- A custom generator can skip an attempt with `GeneratorResult::skip()` and attach metadata to any result with `.metadata(..)`, as the built-in generators do.

### Changed

- **Breaking (log):** `SqliteLog::in_dir` refuses an existing `log.sqlite` of another layout version, or one written before logs were versioned, with `LogError::UnsupportedVersion`, and leaves it untouched. `rngo eval` writes a new log for every run, so it isn't affected. To migrate, start a new log; old logs can still be read directly with SQLite.
- **Breaking (Rust API):** the run log is now called the log. To migrate, rename `RunLogReader` to `LogReader`, `RunLogWriter` to `LogWriter`, `RunLogError` to `LogError`, `SqliteRunLog` to `SqliteLog` and `SimpleEventRunLog` to `SimpleLog`, and the methods `run_log_reader` to `log_reader`, `run_log_writer` to `log_writer` and `run_log` to `log`. Specs, `log.sqlite` and its tables don't change.
- The `rngo-cli` crate's library is internal: it exists only for the CLI's own tests, is hidden from its docs, and may change in any release. To run simulations from Rust, use the `rngo` crate. The `rngo` command itself doesn't change.
- **Breaking (spec):** keys from before versioning are rejected with a pointer to [MIGRATING.md](MIGRATING.md). Move `phases`, `schemas` and a channel's `target` as described there.
- **Breaking (spec):** an unknown field on an effect, a trigger object, a prototype's scenario or a custom generator is a parse error at that field (e.g. `effects.user.limt`) instead of being ignored. Remove or fix the field. Such a field never had any effect, so the spec `version` stays 1.
- **Breaking (Rust API):** the public API of the `rngo` crate is smaller. Only the items listed in the crate README are public, and public enums and spec structs are `#[non_exhaustive]`, so match them with a wildcard arm.
- **Breaking (Rust API):** `rngo` and `rngo-cli` use `jiff` instead of the unmaintained `chrono` (RUSTSEC-2026-0543). Timestamps (`Input::timestamp`, `Moment::Absolute`, `now`, `start`/`end`) are `jiff::Timestamp` instead of `DateTime<FixedOffset>`, and durations (`Moment::Relative`) are `jiff::SignedDuration` instead of `chrono::TimeDelta`. Timestamps in JSON and `context` generator output are written as UTC with a `Z` suffix (`2024-01-02T00:00:00Z`) instead of `+00:00`, and without trailing fractional zeros.
- **Breaking (Rust API):** `EffectBuilder::limit` and `PrototypeBuilder::limit` take a `u64`, like `SimulationBuilder::limit`. Replace `.limit(NonZeroU64::new(n).unwrap())` with `.limit(n)`. A limit of 0 on any of the three builders is now a build error; `SimulationBuilder::limit(0)` used to produce no inputs.
- **Breaking (Rust API):** the `rngo::parsers` module is renamed `rngo::parse`, matching `rngo::build`. Replace `rngo::parsers::array()` and the like with `rngo::parse::array()`.
- **Breaking (Rust API):** parsing and building return `ParseErrors` and `BuildErrors` instead of `Vec<ParseError>` and `Vec<BuildError>`. Both implement `std::error::Error` and display one error per line, so `?` propagates them into `Box<dyn Error>`, `anyhow::Error` or your own error type. This covers `spec::from_value`, `Dialect::parse_*`, every builder's `build()` and `SimulationBuilder::standalone()`, and the parser and builder traits for custom generators, channels, formats and signals. To migrate, code that reads the errors mostly keeps working, since both types deref to a slice, have `as_slice()` and iterate like a `Vec`; use `into_vec()` for an owned `Vec`. Custom parsers and builders return `Err(error.into())` for one error, or `Err(errors.into())` for a `Vec`.
- **Breaking (Rust API):** `RunError` is renamed `SimulationError`, and its fields are private: read them with `effect()`, `key()` and `message()`. Its message starts with `simulation failed at` instead of `failed to run`. `GeneratorParseVisitor::invalid` and `input_error` are renamed `error` and `field_error`, matching `GeneratorBuildVisitor::error`.
- **Breaking (Rust API):** `Dialect::parse_simulation`, `parse_proxy` and `parse_audit` borrow the spec instead of taking it by value, so parsing one spec three ways no longer clones it. To migrate, pass `&spec` and drop any `spec.clone()` made to call more than one of them.
- **Breaking (Rust API):** `EffectBuilder` and `PrototypeBuilder` only describe an effect or a prototype, and the simulation fills in the rest. `EffectBuilder::prototype`, `now`, `seed`, `event_run_log`, `get_prototype_key` and `build` are removed from the public API, along with `PrototypeBuilder::name`, `now`, `prototype` and `build`, `MomentParser::prototype`, and the `Effect` and `Prototype` types. The simulation sets these itself, so calling them inside `SimulationBuilder::effect` or `prototype` did nothing useful. To migrate, delete those calls: set `now` and `seed` on `SimulationBuilder`, and pick an effect's prototype with `EffectBuilder::prototype_key`.
- **Breaking (Rust API):** `Simulation`, `Proxy` and `Audit` (and their builders) are `Send`, so they can be built on one thread and run on another, including in a spawned async task. Logs are shared with `Arc` instead of `Rc`, and `SqliteRunLog::new` and `SimpleEventRunLog::new` return the log itself instead of an `Rc`. To migrate, wrap the log where you share it: `.log_reader(Arc::new(SimpleLog::new()))`, or `let log = Arc::new(SqliteLog::in_dir(dir)?);` and pass `log.clone()` to the builders. `LogReader::last`, `last_for_effect`, `random_for_effect` and `unique_for_effect` return `Option<Arc<Input>>` instead of `Option<Rc<Input>>`. Custom channels, generators and signals (and their builders) must be `Send`; custom formats, parsers and logs must be `Send + Sync`, so keep shared state in `Arc<Mutex<..>>` instead of `Rc<RefCell<..>>`. The closure given to `ProxyBuilder::on_wait` must be `Send`.
- **Breaking (Rust API):** `SqliteRunLog::new(dir)` is renamed `SqliteLog::in_dir(dir)`, since it opens `log.sqlite` inside a directory rather than taking the database file, and it accepts any path (`&str`, `&Path`, `PathBuf`, ...) instead of only a `PathBuf`. To migrate, rename the call and drop any `.to_path_buf()` or `.into()` made to build the `PathBuf`.
- Spec errors point at the exact field they concern. An unknown generator, channel, format or signal `type` is reported at that `type` field and names the type given (`unknown generator type "nope"`, or `missing signal type`). A trigger that isn't a string or an object says what was expected, and an error in a nested generator names its full path (e.g. `effects.a.generator.properties.x.items`, or `generators.<name>.generator` inside a custom type).
- **Breaking (Rust API):** `ParseErrorKind::UnknownType` has a `found` field with the `type` given. `BuildError::Generator` has a `spec_path` field, also readable with `BuildError::spec_path()`. A `SignalParser` returns error paths relative to the signal (`query`, not `signals.<key>.query`), and the dialect adds the `signals.<key>` prefix, as it already does for channels.
- An invalid spec is reported as an error instead of panicking. A `number` generator without the bounds it needs is a parse error, and a trigger expression that stops returning a non-negative number ends the run with an error after logging what ran.
- A `rngo-cli` build with a bumped `zip` fixes RUSTSEC-2026-0546, 0547 and 0548.
- **Breaking (Rust API):** builders are named and shaped alike. `build::string()` returns `StringBuilder` (renamed from `StrBuilder`). `build::sql_format()` returns a `SqlFormatBuilder` instead of the format itself, and the new `build::template_format().template(..)` replaces `TemplateFormat::new(..)`; `SqlFormat` and `TemplateFormat` are no longer public. Formats get a builder trait, `format::FormatBuilder`, which every `Format` implements as its own builder: channel builders' `format()` takes one, and `FormatParser::parse` returns `Box<dyn FormatBuilder>`. `GeneratorBuilder::build` and `ChannelBuilder::build` take `self: Box<Self>` instead of `&self`, like `SignalBuilder::build`, so every `build` consumes its builder. To migrate, rename `StrBuilder` to `StringBuilder`, replace `TemplateFormat::new(t)?` with `build::template_format().template(t)` (an invalid template is now a build error), and in custom generator and channel builders change `&self` to `self: Box<Self>` (move fields out instead of cloning them). A custom `FormatParser` can keep returning its format, boxed as `Box<dyn FormatBuilder>`; a custom channel that takes a format stores the `Box<dyn FormatBuilder>` and calls `build(channel_key)` on it when the channel is built.
- Builder methods that take a string accept `&str` and `String` alike: `Effect::builder`, `EffectBuilder::trigger_effect` and `trigger_expression`, `SimulationBuilder::effect` and `prototype`, and `ObjectBuilder::property`. Callers no longer need `.to_string()`, and existing calls keep compiling, except `.into()` on a literal passed to one of these, which now needs the `.into()` removed.
- **Breaking (Rust API):** `SignalParser::parse` takes only the spec signal (no `key`) and returns a `Box<dyn signal::SignalBuilder>`, which the audit builds with the signal's key, as channel and format parsers already do. Every `Signal` is its own `SignalBuilder`. To migrate a custom signal parser, drop the `key` parameter and change the return type; it can keep returning the signal it parsed. If the signal needs its key, return a builder whose `build(key)` receives it. A `sql` signal's error no longer starts with ``signal `<key>`:``, since the outcome is already reported under its key.
- **Breaking (Rust API):** the public data structs are `#[non_exhaustive]`, so they can gain fields in a minor release: `Input`, `SkippedInput`, `Output`, `Metadata`, `channel::ChannelOutput`, `generator::GeneratorMetadata`, `generator::GeneratorEdge`, `signal::SignalEval` and `AuditReport`. Their fields stay public to read. To migrate, replace struct literals with the constructors, which take the required fields and set the rest with chained methods: `Input::new(id, effect, timestamp, data)` (`.metadata(..)`), `Output::new(channel, level, data)` (timestamped now; `.input_id(..)`, `.timestamp(..)`, `.metadata(..)`), `Metadata::new(kind)` (`.input_id(..)`, `.output_id(..)`, `.data(..)`, `.segment(..)`, `.timestamp(..)`), `ChannelOutput::new(level, message)`, `generator::GeneratorMetadata::new(kind)` (`.attribute(..)`, `.data(..)`), `GeneratorEdge::new(kind, key)` and `SignalEval::new(expectation, passed)`. Patterns that destructure one of them need a trailing `..`.
- **Breaking (Rust API):** `signal::SignalOutcome`'s `Success` and `Error` variants are `#[non_exhaustive]`, so they can gain fields in a minor release. To migrate, build them with the new constructors: replace `SignalOutcome::Success { value, eval }` with `SignalOutcome::success(value, eval)` and `SignalOutcome::Error { error }` with `SignalOutcome::error(error)`. Patterns on either variant need a trailing `..`, e.g. `SignalOutcome::Error { error, .. }`.
- **Breaking (Rust API):** the variants of `BuildError` and `ChannelError` are `#[non_exhaustive]`, so they can gain fields in a minor release. To migrate, build them with the constructors instead of struct literals: `BuildError::simulation(..)`, `effect(..)`, `generator(..)`, `proxy(..)`, `channel(..)`, `signal(..)` and `audit(..)`, and the new `ChannelError::write(channel, source)`, `exited(channel, status, stderr)` and `spawn(channel, source)` (for custom channels). Patterns on a variant need a trailing `..`, e.g. `BuildError::Effect { effect, .. }`.
- **Breaking (Rust API):** every method that a custom signal, channel or format (or its builder or parser) implements takes a context, so it can be given more information in a minor release without breaking your code. What each method got before is on its context. To migrate:
  - `Signal::evaluate(&self, run_log)` is `evaluate(&self, context: &SignalContext)`; use `context.log()`.
  - `SignalBuilder::build(self, key)` is `build(self, context: SignalBuildContext)`; use `context.key()`.
  - `SignalParser::parse(&self, signal)` takes a second argument, `context: &SignalParseContext`, whose `spec()` is the whole spec.
  - `Channel::send(&mut self, input)` takes a second argument, `context: &SendContext`. Pass `context.format_context()` to the channel's format.
  - `ChannelBuilder::build(self, channel_key, outputs)` is `build(self, context: ChannelBuildContext)`; use `context.key()` and `context.outputs()`, and build the channel's format with `format.build(context.format_context())`.
  - `ChannelParser::parse(&self, channel, formats: &FormatParseContext)` takes a `&ChannelParseContext` instead. Its `parse(path, value)` is renamed `parse_format`, and it has `spec()`.
  - `Format::format(&self, input)` takes a second argument, `context: &FormatContext`.
  - `FormatBuilder::build(self, channel_key)` is `build(self, context: FormatBuildContext)`; use `context.channel_key()`.
  - `FormatParser::parse(&self, format, spec)` takes `context: &FormatParseContext` instead of the spec; use `context.spec()`.
- **Breaking (Rust API):** an effect's channel is set in one place, on the effect (or its prototype). Each `Input` carries the key of its channel in a new `channel` field, which the proxy routes by, so `ProxyBuilder::effect_channels` and `Simulation::effect_channels` are removed; forgetting to copy the assignments across used to send nothing, with no error. The field isn't serialized, so templates, the log and seeded output don't change. In the DSL, an effect whose channel the proxy doesn't have is now reported when its first input is sent, as `ProxyError::UnknownChannel`, instead of by `ProxyBuilder::build`; specs still report it while parsing. To migrate, delete the `effect_channels` calls and set `.channel(..)` on each effect that should send somewhere; inputs you build yourself and send through a proxy need `Input::channel(..)`.
- **Breaking (Rust API):** `LogError::Sqlite` holds a boxed error instead of a `rusqlite::Error`, and `LogError` no longer implements `From<rusqlite::Error>`, so upgrading `rusqlite` (for example, to pick up a SQLite security fix) is no longer a breaking change. The message is unchanged. To migrate, match the variant with `LogError::Sqlite(..)`, and if you need the `rusqlite` error, downcast its `source()` to `rusqlite::Error`.
- **Breaking (Rust API):** public field names and types are consistent. Spec files and logs don't change. To migrate:
  - The Rust field for a `type` key is `kind` everywhere: `spec::Format::ftype`, `spec::Generator::stype`, `spec::Channel::ctype`, `spec::Signal::stype`, `Metadata::mtype` and the generator metadata's `mtype` are all renamed `kind`.
  - `generator::Metadata` is renamed `generator::GeneratorMetadata`, so `rngo::Metadata` is only the log row.
  - `Metadata::input_id` and `output_id` (and their setters) are `Option<u64>` instead of `Option<i64>`, matching `Input::id`. Drop any `as i64` casts.
  - `GeneratorEdge::kind` is a `generator::GeneratorEdgeKind` (`Property`, `Variable`, `Option`, `Items`, or `Other(&'static str)` for a custom generator's own edges) instead of a `&'static str`, and `GeneratorEdge::new` takes one. Replace `GeneratorEdge::new("property", key)` with `GeneratorEdge::new(GeneratorEdgeKind::Property, key)`, and a custom kind `"x"` with `GeneratorEdgeKind::Other("x")`. `GeneratorEdgeKind::as_str()` returns the old string.
  - `spec::Spec` has no `scenarios` field. A top-level `scenarios` key is still rejected with the same error.

## 0.40.0 - 2026-11-10

### Added

- Prototypes: named defaults for `start`, `end`, `limit` and `channel` that an effect opts into with its `prototype` field. Expressions can refer to the parent prototype as `prototype.start` and `prototype.end`.
- Scenarios: `rngo eval --scenario <name>` patches the prototypes that define it. The patched spec is saved as `spec.rewritten.json` in the run directory.

### Changed

- **Breaking (CLI):** the spec is a positional argument of `rngo eval` (a file, a `.rngo` directory or a directory that contains one), replacing the `--spec` and `--dir` flags. Run `rngo eval path/to/spec`.
- Report a clear error when a spec file isn't a YAML mapping.
- Report the exit status and stderr when a `stream` channel's command dies.

## 0.39.0 - 2026-10-22

### Changed

- **Breaking (CLI):** `rngo run` is now `rngo eval`.
- **Breaking (spec):** `schemas` is renamed to `generators`.
- **Breaking (spec):** a channel is flat. Put the target's fields (`type`, `command`, ...) directly on the channel next to `format`, and remove the nested `target`.
- **Breaking (Rust API):** `ParseError::SchemaError` is now `ParseError::Invalid`, and the channel wrapper types are gone.
- The CLI calls generated events "inputs" in its status and help text.

## 0.38.0 - 2026-10-05

### Added

- `template` format: renders a Handlebars template against the whole input, with a `json` helper.
- `--realtime` holds each input until its timestamp has passed; `--stdout` is paced the same way. Ctrl-C stops the run and still audits what was logged, and a second Ctrl-C exits immediately. SIGTERM is handled like the first Ctrl-C, and an interrupted run exits non-zero.

### Changed

- **Breaking (spec):** `exec` channels run each input's formatted data as the command, so they require a `format` (usually `template`), and a `command` field is a parse error. In templates, the effect is `effect.key`.
- **Breaking (run log):** timestamps are epoch milliseconds in a single `timestamp` column instead of an offset plus an RFC 3339 timestamp, including in `outputs` and for skipped attempts. Update SQL signals that read them.
- Future inputs are sent right away unless `--realtime` is passed.
- A format failure records an error output for that input instead of falling back to the raw data.
