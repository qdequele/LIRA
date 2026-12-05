# Changes from Meilisearch

This file lists what LIRA changes from Meilisearch, why, and what came out of it. LIRA forked from Meilisearch v1.60.0 (commit `94a613c79`).

Each entry has the same four parts:

- **What**: the change, with the pull request or commits.
- **Why**: the idea being tested.
- **Result**: what was observed, with the date and how it was measured. "Not measured yet" is a valid result; a guess is not.
- **Limits**: what the change breaks or leaves open.

Add an entry when a change merges, and update its result when a measurement exists.

## 1. Storage on ZeroDB instead of LMDB

Status: merged on 2026-12-04 ([#7](https://github.com/qdequele/LIRA/pull/7)).

### What

- LMDB and its Rust connector, heed, are removed. Every crate stores its data through `zerodb-typed`, the typed API of [ZeroDB](https://github.com/qdequele/ZeroDB), pinned to ZeroDB commit `8372b98`.
- The vector stores `arroy` 0.9.0 and `hannoy` 0.3.0 and the geo store `cellulite` 0.4.0 are vendored in `external-crates/` and ported to `zerodb-typed`. They share the index's environment and write transaction, so they had to move with it.
- The data file of an environment is named `zerodb.dat`, where LMDB's was `data.mdb`. Snapshots and compaction take the name from `milli::constants`.
- No identifier, comment or dependency names heed any more (`zerodb_typed::`, `StoreError`, `milli::codec`).
- The OpenLDAP license, which covered the LMDB connector, is dropped.

The port touched 109 files (+1,511 / −1,614 lines) before the rename of the heed identifiers.

### Why

- To let the storage layer change at ZeroDB's pace instead of heed's and LMDB's.
- LIRA calls ZeroDB's own API directly, with no storage abstraction and no LMDB backend kept beside it, so that later storage experiments are not limited to what both engines can do.

### Result

Correctness only, on a debug build on macOS (2026-12-04):

| Crate | Tests |
|---|---|
| milli, unit tests | 274 pass, 3 ignored |
| milli, `tests/` | 92 pass |
| index-scheduler | 80 pass |
| dump | 24 pass |
| meilisearch-types | 13 pass |
| meilisearch-auth | 4 pass |
| meilisearch, unit tests | 12 pass, 2 ignored |
| meilisearch, `tests/integration.rs` | 1,016 pass, 9 ignored, 1 fails |
| arroy (vendored) | 52 pass, 12 doctests pass |
| cellulite (vendored) | 9 pass, 1 ignored |
| hannoy (vendored) | 34 pass, 1 ignored, 10 fail |

- No snapshot of milli or index-scheduler changed.
- The one failing integration test, `import_v1_12_0`, opens a database written by LMDB. It is now ignored (see Limits).
- The 10 hannoy failures were stale snapshots that recorded version `0.2.0` where the crate writes `0.3.0`. They failed the same way on LMDB, and the snapshots are now updated.
- In hannoy's tests, the HNSW graphs built on ZeroDB are identical to the ones built on LMDB.
- 18 `unsafe` blocks around cursor writes are gone from LIRA, and more from the stores: ZeroDB's write iterator makes those calls safe.
- The port found two soundness problems in cellulite, both fixed: `FrozenItems` now owns a copy of its items, and the value codec checks alignment instead of assuming it.

**Speed, memory and disk size are not measured yet.**

### Limits

- **LIRA does not read LMDB data**, by decision. An instance moves by a full reimport of its documents and settings. There is no migration tool and no upgrade path from a Meilisearch database.
- The tests and CI workloads that upgrade a database written by a Meilisearch release do not run. CI runs only the declarative workload that starts on this build.
- **No Windows build**: ZeroDB does not compile on non-Unix targets.
- Every storage line now differs from upstream Meilisearch, so rebasing on upstream is harder.
- A ZeroDB change reaches LIRA only when the pinned commit moves.
- No test compares a snapshot made on ZeroDB with one made on LMDB.
- The copy in cellulite's `FrozenItems` has a cost that is not measured.

## 3. One tokenization for the word and proximity databases

### What

- The indexer tokenized every document twice: once to fill the word databases, once to fill the word pair proximities. A new extractor, `WordsAndProximityExtractor`, tokenizes each document once and fills both sets of caches.
- It runs when the proximity precision is `byWord`, the default. With `byAttribute` the word extraction runs alone, as before.
- The word pair proximities keep their own allocator on each thread, so their entries do not sit between the entries of the word caches.
- The step "extracting word proximity" no longer appears in the progress of a document task: its work is in "extracting words". "merging word proximity" is unchanged.
- The settings path, which rebuilds the proximities alone, is unchanged.

### Why

Tokenization is the same work for both databases, and the proximity extraction is the longest step of a document import.

### Result

Measured on 2026-12-05, on a 12-core Apple Silicon laptop that ran other work at the same time (load average 6 to 8). Method: TREC-COVID from IRBench (171,332 documents, 218 MB of NDJSON) sent in one request to an empty index with default settings; three rounds, the two builds alternated; times are from the progress trace of the batch.

| | Before | After | Change |
|---|---|---|---|
| Batch, wall time (mean of 3) | 16.51 s | 15.34 s | -7% |
| Word and proximity extraction | 8.42 s | 7.13 s | -15% |
| CPU time of the process | 73.5 s | 66.2 s | -10% |
| Resident memory after the batch | 1,161 MB | 1,220 MB | +5% |

- The 200 search responses of 100 TREC-COVID queries (ranking score details on 200 hits, and highlight with crop) are byte-identical on an index built by each build.
- milli: 274 unit tests and 92 `tests/` pass. Clippy passes on both editions.
- A first version put both caches in one allocator. It saved the same CPU time but no wall time: the merge of the word caches went from 1.35 s to 2.10 s. The separate allocator brought it back to 1.38 s.
- Three other ideas were measured on the unchanged build and dropped. `--max-indexing-threads 12` instead of the default 6: 20.8 s against 17.0 s. `--max-indexing-memory 200Gb`: 18.9 s, no gain. Skipping the read of the current value when the database is empty was not built: the read is on an empty tree.

### Limits

- The gain is small. Tokenization is a minor part of the proximity extraction; building and hashing the word pairs is the rest, and it is unchanged.
- During the extraction a thread now holds the two sets of caches at once, each with the memory limit it had before. The peak memory of the extraction step can be up to twice what one extraction used.
- One dataset, one machine, three rounds, and the machine was not idle.
- No fast path for Latin script: tokenization is in charabia, an external crate, and is not changed here.
- Document updates and deletions are covered by milli's tests but their speed is not measured.

## 4. Pull requests test only the crates they affect

Status: not merged yet.

### What

- A first job of the test suite, `changes`, lists the files a pull request changes and maps each one to its crate. It then adds every crate that depends on a changed one, through normal, build or dev dependencies, read from `cargo metadata` (`.github/scripts/affected-crates.py`).
- The test jobs run `cargo build` and `cargo test` with `-p` for these crates in place of `--all`. The enterprise run is dropped when no affected crate has the `enterprise` feature.
- The Ollama and legacy indexer jobs run only when the `meilisearch` crate is affected. The declarative tests run when `meilisearch`, `xtask` or `workloads/tests/` is. Clippy, rustfmt and the release build run when any crate is.
- A pull request that changes no crate (documentation, benchmark workloads, other workflows) runs no test job.
- A change to `Cargo.toml`, `Cargo.lock`, the toolchain, `clippy.toml`, the workflow or the script selects every crate. So does a path the script cannot place.
- The whole suite runs on every push to `main`, in addition to the nightly and manual runs.
- A new push to a pull request cancels the run of the previous one.
- `routes-macros` asks for syn's `extra-traits` feature, which it uses. It compiled only because another crate of the workspace enabled it.

### Why

- Each pull request ran `cargo test --all` five times (two runners, two editions, and the legacy indexer), whatever it changed.
- Most crates sit above milli, so a change in the HTTP server, the scheduler or a tool does not need milli's and the vendored stores' tests.

### Result

Selection only, computed locally on 2026-12-06 by giving the script one changed file, out of 27 crates:

| Changed crate | Crates tested |
|---|---|
| `meilitool`, `xtask`, `fuzzers`, `openapi-generator` | 1 |
| `meilisearch` | 2 |
| `index-scheduler` | 3 |
| `milli` | 9 |
| `hannoy`, `cellulite` | 10 |
| `arroy` | 11 |
| `http-client` | 12 |
| `Cargo.lock` | 27 |

Each of the 27 crates compiles when selected alone, with `cargo check --tests -p` and `cargo check --no-default-features -p` (2026-12-06, macOS, `RUSTFLAGS="-D warnings"`). The tests themselves were not run this way.

**CI time is not measured yet.**

### Limits

- A change in milli or below still tests the crates that hold most of the test time (`milli`, `index-scheduler`, `meilisearch`), so it saves little.
- With `-p`, cargo enables only the features the selected crates ask for; with `--all` it enables those of the whole workspace. A crate can then build differently on a pull request and on `main`.
- A regression in a crate that is not selected is found after the merge, by the run on `main`, not before.
- The lists of top-level paths in the script are kept by hand.
- The benchmark, fuzzer, OpenAPI and SDK workflows are not changed.
