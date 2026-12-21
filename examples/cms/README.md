# CMS Example

A headless CMS API built with [Axum](https://github.com/tokio-rs/axum) and PostgreSQL, used to demonstrate seeding a real database with [rngo](../../).

## Setup

**Start Postgres and API:**

```sh
just start
```

The server listens on `http://localhost:3000`. This will also run migrations.

## Seeding with rngo

From this directory, run:

```sh
just rngo-run
```

This generates ~365 authors and ~1000 posts over the past year and bulk-loads them into Postgres. Requires `psql` to be installed locally and `DATABASE_URL` to be set in your environment (or `.env`).

The `db` channel (`.rngo/channels/db.yml`) has a `batch` transport with `split: effect` and the `csv` format: it writes one CSV file per table and loads each with `psql`'s `\copy`, authors before posts, since posts reference them. The files wait under `.rngo/evals/<run>/batches/db/` and are deleted once loaded. If a load fails, the run stops and keeps the failed file and the ones after it, so you can inspect them.

It will also generate a handful of API requests against the `GET /posts/slug/:slug` endpoint. The `api` channel calls `curl -f`, so a request for a post that isn't in the database yet (a 404) is an error, and `no-errors` fails. The `db` channel loads any pending posts before each request, so they should always be found.

CI runs this example the same way on every PR: it starts Postgres and the API, runs the spec, and checks that the `authors` and `posts` row counts match the inputs in the run's log.

The API logs to stdout and, as structured JSON, to `logs/app.log`. The `app-log` channel defined at `.rngo/channels/log.yml` has no effects writing to it, so it's a pure output source: it tails that file for the duration of the run, recording each log line as an output with no particular effect.

After the run, the signals under `.rngo/signals/` check it against its log. `batches-loaded` passes only if every `\copy` exited successfully.

Reusable custom generators defined under `.rngo/generators/` are referenced from the effects by name instead of being inlined:

- `name` and `email` are enumerations of realistic constant values.
- `lorem.word`, `lorem.sentence`, and `lorem.paragraph` compose into placeholder text and are used for author bios and post titles/bodies.

To truncate the Postgres database, run:

```sh
just db-truncate
```

To connect to the Postgres database, run:

```sh
just psql
```

## API

### Authors

```
GET /authors
GET /authors/:id
```

### Posts

```
GET /posts
GET /posts?status=published
GET /posts/:id
GET /posts/slug/:slug
```

### Examples

```sh
curl http://localhost:3000/authors
curl http://localhost:3000/posts?status=published
curl http://localhost:3000/posts/slug/abc-defg-hij
```
