mod cms 'examples/cms/justfile'

fmt:
    cargo +nightly fmt --all

clippy:
    cargo clippy --workspace --all-targets -- -D warnings

clippy-fix:
    cargo clippy --fix --workspace --all-targets -- -D warnings

deny:
    cargo deny check

docs *args:
    RUSTDOCFLAGS="--cfg docsrs" cargo +nightly doc -p rngo --no-deps --all-features --open {{args}}

release version:
    bash scripts/release.sh {{version}}

bench *args:
    cargo bench -p rngo -- {{args}}

memory *limits:
    cargo run --release -p rngo --example memory -- {{limits}}

schema:
    UPDATE_SCHEMA=1 cargo test -p rngo --features schema --test schema
    UPDATE_SCHEMA=1 cargo test -p rngo-cli --test audit committed_schema_is_up_to_date

check-examples:
    #!/usr/bin/env bash
    set -euo pipefail
    for dir in examples/*/.rngo; do
        cargo run -q -p rngo-cli -- eval --dry-run "$dir"
    done
