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

## 2. Search quick wins: scoring, term derivations, match highlighting

Status: not merged yet.

### What

- **Score details only when they are used.** A search computed the score details of every hit, which makes each hit go through every ranking rule. A lone keyword query on one local index now skips them. They are still computed when the request shows a score or sets a score threshold, when several queries, indexes or remotes are merged, for semantic and hybrid search, for personalization, and when dynamic search rules can pin documents (`search/federated/perform.rs`).
- **A cache of term derivations per index.** The words a query word derives into (prefix, one typo, two typos) were recomputed for every query by walking the words FST. They are now kept in a cache held by the `Index`, tied to the id of the ZeroDB snapshot they were computed on: a search on a newer snapshot empties the cache, a search on an older one bypasses it. It holds at most 8,192 entries and is emptied when full (`milli/src/search/derivation_cache.rs`).
- **Highlighting looks words up in a map.** To highlight or crop a field, each token of the field was compared with every derived word of every query term. The words of the terms that are not prefixes are now looked up in a hash map; only prefix terms are still scanned (`matches/matching_words.rs`).

### Why

- Ranking is about 95 % of a keyword query, and a CPU profile under load put term derivation first, at about a quarter of the samples.
- The plan was also to serialize hits without going through `serde_json::Value`. A profile of highlighted searches showed no JSON cost: the time is in the tokenizer and in the scan over derived words. Only the scan was changed.

### Result

Measured on 2026-12-05 on a MacBook (arm64, 12 cores), TREC-COVID (171,331 documents, 100 queries), default settings, release builds of the commit before and after, one after the other on the same machine. Each query ran 7 times in sequence on one connection; the figures are over the per-query medians, in milliseconds as seen by the client.

| Request | Before: mean / p50 / p95 | After: mean / p50 / p95 |
|---|---|---|
| `attributesToRetrieve: ["id"]` | 3.23 / 2.52 / 7.89 | 1.93 / 1.66 / 4.26 |
| the same with `showRankingScore` | 3.24 / 2.57 / 7.87 | 2.60 / 2.01 / 7.23 |
| all fields | 3.29 / 2.51 / 7.95 | 1.97 / 1.72 / 4.20 |
| `limit: 1000`, ids only | 16.71 / 13.77 / 33.03 | 14.85 / 13.10 / 32.37 |
| highlight all fields, crop `text` | 7.31 / 4.66 / 21.92 | 5.81 / 3.79 / 17.58 |

- The row with `showRankingScore` still computes score details, so it shows the cache alone (−20 % on the mean); the first row adds the skipped scoring (−40 % in total).
- The responses of the four requests without a score (400 in total) are byte-identical before and after, including hit order, formatted fields and `estimatedTotalHits`.
- The map lookup alone took highlighted searches from 6.11 to 5.81 ms on the mean (measured against a build with only the first two changes, in a separate run).
- Throughput under concurrent load is not measured yet.

### Limits

- The run repeats the same 100 queries, which is the best case for the cache. On the first pass over the queries the mean went from 3.42 to 2.51 ms; real traffic with more distinct words gains less from the cache.
- One dataset, one machine, one run. Filtered, sorted, faceted, federated and hybrid searches were not measured; the last two still compute score details.
- The cache is one mutex per index, taken once per derivation lookup. Its cost under many concurrent searches is not measured.
- Highlighting still tokenizes every formatted field of every hit, and that is now most of its cost.
- Federated searches, and any request that shows federation details, keep computing score details.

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
