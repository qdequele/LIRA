# AGENTS.md

This file provides guidance to coding agents (Claude Code, Codex, Cursor, Gemini CLI and others) when working with code in this repository.

## What this repository is

LIRA is a fork of Meilisearch (workspace version 1.60.0) whose storage layer is ZeroDB instead of LMDB. It is an experimental project for trying out improvements to the engine, not a product. CONTRIBUTING.md and most docs are still upstream Meilisearch's text; where they mention LMDB, heed or `data.mdb`, the code no longer matches them.

What the fork changed (commits after `94a613c79`, the last upstream merge):

- **Storage**: every crate uses `zerodb-typed` (ZeroDB's typed API), a git dependency pinned to a commit in the root `Cargo.toml`. No crate named `heed` is left. milli re-exports it as `milli::zerodb_typed`, and `meilisearch-types` re-exports that again; crates above milli import it from there.
- **Vendored stores**: `arroy`, `hannoy` (vector stores) and `cellulite` (geo store) live in `external-crates/` and are ported to `zerodb-typed`. Each `Cargo.toml` header records the upstream version and what was changed. They carry `#![allow(warnings, clippy::todo)]`, like the other vendored crates, so CI's `-D warnings` does not apply to them.
- **No LMDB compatibility**: LIRA does not read LMDB data; an instance moves by full reimport. Tests that open a database written by an LMDB release are ignored (`import_v1_12_0`), and CI runs only the declarative workload that starts on this build. The dumpless-upgrade code and the upgrade workloads remain in the tree.
- **Data file name**: `zerodb.dat`, not `data.mdb`. Snapshots and compaction must use `milli::constants::DATA_FILE_NAME` / `DATA_FILE_COPY_NAME`.

### Porting conventions to keep

- Functions that only read take `&impl TxnRead`, because they are also called with write transactions (heed allowed this through `Deref`; ZeroDB does not). Search and the dynamic search rules view take `RoTxn`.
- A search needs a read transaction: tests that write then search must commit first.
- Stores take `&Env`, create or open their databases inside a write transaction, and the caller commits. Database handles have no lifetime.
- ZeroDB's error enum is `non_exhaustive`: matches on it need a wildcard arm.
- Error variants and identifiers are named `Store…` (`StoreError`, `StoreTransaction`, `AuthStore`), and milli's codec module is `milli::codec`. Do not reintroduce `heed` names in code or comments.

## Commands

The toolchain is pinned by `rust-toolchain.toml` (1.100.0).

```bash
cargo run --release                      # run the server (http://localhost:7700)
cargo build --locked --no-default-features --all   # CI also builds this
cargo test --locked --all                # community edition
cargo test --locked --all --features enterprise    # enterprise edition (CI runs both)
cargo clippy --all-targets -- --deny warnings -D clippy::todo
cargo clippy --all-targets --features enterprise -- --deny warnings -D clippy::todo
cargo fmt --all -- --check
```

On a pull request, CI tests only the crates the change affects: those it touches and those that depend on them (`.github/scripts/affected-crates.py`). It tests them on x86 only, in the enterprise edition when one of them has the feature, with `cargo nextest` (configuration in `.config/nextest.toml`) and then the doctests. Clippy checks both editions. The whole suite (Arm, both editions, macOS, all features, the legacy settings indexer, the release build) runs every night, on each pushed tag and on manual runs; a merge to `main` runs nothing more. Only the nightly run, on `main`, saves the Rust caches that pull requests restore. The workflows that publish a release (binaries, Docker images, APT and Homebrew) wait for the run on its tag and publish nothing when it fails (`wait-for-test-suite.yml`). A new top-level file or directory that a build or a test reads must be listed in that script's `EVERYTHING`; one that no crate reads, in `NOTHING`. A path in neither list selects the whole suite.

CI sets `RUSTFLAGS="-D warnings"`. `clippy.toml` forbids `dbg!` and `tar::Archive::unpack` (use `ArchiveExt::safe_unpack`).

Running one test:

```bash
cargo test -p milli <test_name>
cargo test -p index-scheduler <test_name>
# All HTTP integration tests are one binary (crates/meilisearch/tests/integration.rs);
# filter by module path:
cargo test -p meilisearch --test integration search::
cargo test -p hannoy <test_name>         # vendored crates are workspace members
```

Useful environment variables:

- `LINDERA_DICTIONARIES_PATH=$HOME/.cache/meili/lindera` caches tokenizer dictionaries between builds.
- `MEILI_NO_VERGEN=1` stops the binary from being rebuilt when the git state changes (development only).
- `MEILI_TEST_FULL_SNAPS=true` writes full snapshots next to the hashed ones, to debug `snapshot_hash!` failures.
- `ulimit -Sn 3000` if tests fail with "Too many open files".

### Snapshot tests

Tests use [insta](https://insta.rs) through the macros of `crates/meili-snap` (`snapshot!`, `snapshot_hash!`, `json_string!`). New tests should use them in place of manual asserts. Review changed snapshots with `cargo insta review`; `*.snap.new` and `*.full.snap` are git-ignored.

### xtask

`cargo xtask` is an alias for `cargo run --release --package xtask --`.

```bash
cargo xtask list-features --exclude-feature cuda,test-ollama   # CI feeds this to --features
cargo xtask test workloads/tests/task_queue_compaction.json    # declarative test (TESTING.md)
cargo xtask test <workload.json> --add-missing-responses       # record expected responses
cargo xtask bench -- workloads/movies.json                     # declarative benchmark (BENCHMARKS.md)
cargo run -p openapi-generator -- --pretty                     # generate the OpenAPI file
cargo run -p openapi-generator -- --check-summaries            # CI also runs --check-descriptions
```

Declarative tests chain HTTP commands and binary swaps on one database. Most workloads in `workloads/tests/` start from an LMDB release of Meilisearch and so cannot pass here.

## Architecture

The crates are layered; each depends only on those below it.

- **`crates/meilisearch`**: the actix-web HTTP server and the `meilisearch` binary. `src/routes/` holds the handlers, `src/search/` the search request types and federation, `src/option.rs` the CLI and config options, `src/analytics/` telemetry. Routes are declared with the `#[routes::routes]` and `#[routes::path]` macros (`crates/routes`, `crates/routes-macros`), which produce both the actix configuration and the utoipa OpenAPI description. CI generates the OpenAPI file and checks that every route has a summary and a description (`check-openapi-file.yml`).
- **`crates/index-scheduler`**: owns the task queue and the indexes. All writes go through it as tasks. `queue/` stores tasks and batches; `scheduler/` runs one loop on its own thread: `autobatcher.rs` groups compatible tasks, `create_batch.rs` builds the batch, `process_batch.rs` and `process_index_operation.rs` apply it to milli. `index_mapper/` maps index names to open milli indexes with an LRU. `upgrade/` holds the scheduler's own version migrations.
- **`crates/meilisearch-types`**: types shared by the server and the scheduler (tasks, settings, keys, error codes, deserr helpers). **`crates/meilisearch-auth`**: the API key store.
- **`crates/milli`**: the search engine, one `Index` per ZeroDB environment.
  - `index.rs` declares every database of an index.
  - `update/new/` is the current indexer (parallel extraction, then a single writer); `update/index_documents/` is the legacy one, still used for some settings changes (CI tests it with `MEILI_EXPERIMENTAL_NO_EDITION_2024_FOR_SETTINGS=true`). `update/settings.rs` applies settings; `update/upgrade/` holds one migration per version.
  - `search/new/` is the search pipeline: query graph, ranking rules as graph traversals, bucket sort. `search/hybrid.rs` merges keyword and vector results.
  - `vector/` covers embedders and the vector store wrapper over arroy and hannoy.
- **Support crates**: `dump` (dump formats and readers for old versions), `file-store` (update files), `filter-parser`, `meilitool` (offline maintenance CLI), `tracing-trace`, `fuzzers`, `http-client` (outbound HTTP with an IP policy).

### Editions

The enterprise edition is a cargo feature, `enterprise`, passed down from `meilisearch` to `index-scheduler`, `meilisearch-types` and `milli`. Enterprise code sits in `enterprise_edition` modules next to `community_edition` ones (`meilisearch-types/src`, `index-scheduler/src/scheduler`) and is under the BUSL license (`LICENSE-EE`). A change to a shared signature must compile with and without the feature.

### Logging

Use `tracing` with fields, not interpolated messages. Spans for profiling and benchmarking use the `TRACE` level and a `indexing::` or `search::` target prefix, and must not wrap functions that run for less than a few microseconds.

## Conventions

- `CHANGES.md` lists what LIRA changes from Meilisearch, why, and the result. A change that departs from upstream gets an entry there, in the same four parts (What, Why, Result, Limits). Write only results that were measured, with the date and the method; otherwise write "Not measured yet".

- The [wiki](https://github.com/qdequele/LIRA/wiki) records every test with its result, and the state of the API. When a piece of work is finished, document it there. The wiki is a git repository of its own (`git@github.com:qdequele/LIRA.wiki.git`, branch `master`), and it is public.
  - **A test or a measurement**: copy the `CHANGES.md` entry to the page of its area (`Tests-Storage.md`, `Tests-Search-and-relevance.md`, `Tests-Indexing.md`, `Tests-Vector-search.md`, `Tests-CI-and-dependencies.md`), and add a row to the table of `Tests-and-results.md` with the date, the result and the status. Update the status when the pull request merges. Remove from "Not measured yet" what is now measured.
  - **A change to the API** (a route, a parameter, a setting, a default, a launch option, an error code): run `tools/api_reference.py` again, as its header describes. It rewrites the `API-*.md` pages from the OpenAPI file and tags what Meilisearch does not have. Do not edit these pages by hand, except `API-Reference.md`: add the feature to its tables there.
  - The same rule as in `CHANGES.md` applies: only results that were measured, with the date and the method.

- Commit messages are capitalized, start with a verb, and do not end with punctuation ("Fix the home page button").
- A change to the database format requires a migration in `milli/src/update/upgrade/` or `index-scheduler/src/upgrade/`.
- Upstream Meilisearch does not accept AI-generated content in external contributions (CONTRIBUTING.md). Do not open issues or pull requests against `meilisearch/meilisearch` from this fork's work.
