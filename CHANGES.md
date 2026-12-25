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

**Speed, memory and disk size against Meilisearch on LMDB**

Measured on 2026-12-06 with IRBench's lab mode, run `20261206T102844Z-meili-lira_zerodb-lira_main`.

**What was compared**

| Engine | Commit | Storage |
|---|---|---|
| Meilisearch v1.60.0 | `94a613c79`, the fork point | LMDB |
| LIRA at the ZeroDB port | `c801170a3`, the merge of [#7](https://github.com/qdequele/LIRA/pull/7) | ZeroDB |
| LIRA main | `9fc8e3f65` | ZeroDB |

The first two differ only by the storage port, so their difference is the cost of ZeroDB. The third adds what LIRA merged after the port up to that commit (the `frequency` matching strategy, the search quick wins, one tokenization, and the rest).

**Method**

- `irbench run --engines meili,lira_zerodb,lira_main --datasets scifact,nfcorpus,fiqa,esci --reps 3`, IRBench at `cf95bca`, patched so that each engine builds in its own target directory.
- Each engine is built from source on the machine: `cargo build --release --locked -p meilisearch --no-default-features`.
- AWS c7i.4xlarge (Intel Xeon Platinum 8488C, 16 vCPUs, 31 GiB), Ubuntu 24.04, kernel 7.0. The engines were not pinned to CPUs, and the load generator ran on the same machine.
- 3 repetitions per engine and dataset, engines interleaved. All 36 measurements completed.
- Keyword search, top 100, engine defaults except the searchable attributes.
- Throughput is a closed loop at concurrency 1 to 32, 10 s per step; a step counts while p99 is at most 500 ms.
- A cell is the median of the 3 repetitions. IRBench calls a difference a change only when the ranges of the repetitions do not overlap and the medians differ by at least 5%.

**Result: ZeroDB against LMDB**

The rankings are byte-identical (same `rankings_sha256` for the two engines in every repetition), so nDCG@10, MRR@10 and Recall@100 are equal. Every performance difference is within noise by IRBench's rule.

| Dataset | Documents | Metric | Meilisearch (LMDB) | LIRA at the port (ZeroDB) | Difference |
|---|---:|---|---:|---:|---:|
| scifact | 5,183 | Indexing time | 2.0 s | 2.0 s | −0.2% |
| | | Latency p50 / p95 / p99 | 4.03 / 9.26 / 14.72 ms | 4.05 / 9.21 / 14.74 ms | +0.6% / −0.4% / +0.2% |
| | | Max QPS | 2,639 | 2,616 | −0.9% |
| | | Peak RSS | 773 MiB | 810 MiB | +4.7% |
| | | Index size on disk | 97.1 MiB | 97.3 MiB | +0.2% |
| nfcorpus | 3,633 | Indexing time | 1.5 s | 1.5 s | 0.0% |
| | | Latency p50 / p95 / p99 | 2.75 / 5.73 / 8.27 ms | 2.81 / 5.74 / 8.25 ms | +2.4% / +0.2% / −0.3% |
| | | Max QPS | 4,832 | 4,758 | −1.5% |
| | | Peak RSS | 981 MiB | 982 MiB | +0.1% |
| | | Index size on disk | 68.1 MiB | 68.7 MiB | +0.9% |
| fiqa | 57,638 | Indexing time | 10.7 s | 10.7 s | 0.0% |
| | | Latency p50 / p95 / p99 | 9.70 / 39.10 / 63.13 ms | 9.73 / 38.62 / 60.32 ms | +0.3% / −1.2% / −4.5% |
| | | Max QPS | 752 | 752 | +0.1% |
| | | Peak RSS | 1,707 MiB | 1,717 MiB | +0.6% |
| | | Index size on disk | 518.4 MiB | 526.6 MiB | +1.6% |
| esci | 482,105 | Indexing time | 87.2 s | 85.9 s | −1.5% |
| | | Latency p50 / p95 / p99 | 7.19 / 21.54 / 33.09 ms | 7.33 / 21.97 / 33.53 ms | +2.1% / +2.0% / +1.4% |
| | | Max QPS | 1,192 | 1,158 | −2.8% |
| | | Peak RSS | 5,660 MiB | 5,474 MiB | −3.3% |
| | | Index size on disk | 4,046.4 MiB | 4,105.4 MiB | +1.5% |

**Result: LIRA main against Meilisearch**

| Dataset | nDCG@10 | Recall@100 | Indexing time | Latency p50 | Latency p99 | Max QPS | Peak RSS | Index size on disk |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| scifact | 0.3775 → 0.4665 | 0.5318 → 0.5993 | 2.0 → 2.0 s | 4.03 → 2.35 ms | 14.72 → 4.88 ms | 2,639 → 6,838 | 773 → 1,849 MiB | 97.1 → 96.1 MiB |
| nfcorpus | 0.2568 → 0.2686 | 0.1707 → 0.1570 | 1.5 → 1.5 s | 2.75 → 2.10 ms | 8.27 → 4.62 ms | 4,832 → 8,324 | 981 → 1,635 MiB | 68.1 → 68.6 MiB |
| fiqa | 0.0633 → 0.1163 | 0.1396 → 0.2951 | 10.7 → 10.2 s | 9.70 → 5.22 ms | 63.13 → 42.98 ms | 752 → 1,300 | 1,707 → 2,773 MiB | 518.4 → 525.1 MiB |
| esci | 0.3148 → 0.3238 | 0.3819 → 0.4086 | 87.2 → 74.3 s | 7.19 → 6.46 ms | 33.09 → 21.68 ms | 1,192 → 1,477 | 5,660 → 6,180 MiB | 4,046.4 → 4,092.4 MiB |

- nDCG@10 is higher on the four datasets, and throughput is 1.24 to 2.59 times Meilisearch's.
- **Peak RSS is higher on the four datasets**, by 9% (esci) to 139% (scifact). The cause was not looked for.
- Recall@100 is lower on nfcorpus (0.1707 → 0.1570) and higher on the three others.
- Indexing time is lower only on esci (−14.8%); elsewhere it is within noise.

Limits of this measurement:

- One machine and one run. No CPU pinning, so this is not IRBench's reference hardware profile.
- Keyword search only: no vectors, no filters, no facets, no geo.
- Documents are indexed once: no updates, no deletions, no settings changes.
- The largest dataset has 482,105 documents and a 4 GiB index, which fits in the machine's memory. Nothing here measures an index larger than memory or a cold cache.
- Which change after the port explains each difference of LIRA main was not measured here.

### Limits

- **LIRA does not read LMDB data**, by decision. An instance moves by a full reimport of its documents and settings. There is no migration tool and no upgrade path from a Meilisearch database.
- The tests and CI workloads that upgrade a database written by a Meilisearch release do not run. CI runs only the declarative workload that starts on this build.
- **No Windows build**: ZeroDB does not compile on non-Unix targets.
- Every storage line now differs from upstream Meilisearch, so rebasing on upstream is harder.
- A ZeroDB change reaches LIRA only when the pinned commit moves.
- No test compares a snapshot made on ZeroDB with one made on LMDB.
- The copy in cellulite's `FrozenItems` has a cost that is not measured.

## 2. Search quick wins: scoring, term derivations, match highlighting

Status: merged on 2026-12-05 ([#10](https://github.com/qdequele/LIRA/pull/10)).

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

Status: merged on 2026-12-05 ([#13](https://github.com/qdequele/LIRA/pull/13)).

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

## 4. `byPosition` proximity precision: word proximity without the pair database

Status: merged on 2026-12-05 ([#14](https://github.com/qdequele/LIRA/pull/14)).

### What

- `proximityPrecision` accepts a third value, `byPosition`. It is opt-in: the default stays `byWord`.
- With `byPosition` the index does not build the word pair proximity database. It stores, for each document, the words of the document with their positions, in a new database `docid-word-positions` (`crates/milli/src/docid_word_positions.rs`).
- The search computes from these positions the proximities that the pair database would hold, for the documents it ranks (`crates/milli/src/search/new/positional_proximity.rs`). The proximity ranking rule, phrase search and split words use them.
- The results are the results of `byWord`: same documents, same order, same scores.
- The words extraction writes the positions, so documents are still tokenized once. Document updates rewrite the positions of the document; deletions remove them.
- A settings change to or from `byPosition` builds or clears the two databases. A change of the searchable fields or of the tokenizer settings rebuilds the positions.

### Why

The word pair proximity database is the largest cost of indexing: on TREC-COVID it is about two thirds of the time of a document import and half of the disk. `byAttribute` removes it but makes phrase search approximate. `byPosition` removes it and keeps exact phrases and word-level proximity, and pays for it at search time.

### Result

Measured on 2026-12-05, on a 12-core Apple Silicon laptop that ran other work at the same time (load average 7 to 8). Method: IRBench datasets sent in one request to an empty index, `proximityPrecision` set before the documents, other settings default; times from the progress trace of the batch. Search latency is one sequential pass over the queries, with only `id` retrieved.

TREC-COVID (171,332 documents, 218 MB of NDJSON), indexing is the mean of three alternated rounds:

| | `byWord` | `byPosition` | Change |
|---|---|---|---|
| Batch, wall time | 16.19 s | 6.51 s | 2.5 times faster |
| CPU time of the process | 72.5 s | 27.8 s | -62% |
| Resident memory after the batch | 1.14 GB | 0.53 GB | -54% |
| Index size | 1.56 GB | 1.16 GB | -25% |
| Search, mean (100 queries) | 3.2 ms | 41.4 ms | 13 times slower |
| Search, p95 | 7.6 ms | 110.7 ms | 15 times slower |
| Search, mean, keyword queries (50) | 1.9 ms | 15.0 ms | 8 times slower |
| Search, mean, question queries (50) | 4.5 ms | 67.8 ms | 15 times slower |

CQADupStack (89,008 documents), one round:

| | `byWord` | `byPosition` | Change |
|---|---|---|---|
| Batch, wall time | 7.03 s | 2.79 s | 2.5 times faster |
| Data directory | 606 MB | 443 MB | -27% |
| Search, mean (400 queries) | 2.6 ms | 22.4 ms | 9 times slower |
| Search, p95 | 6.0 ms | 66.7 ms | 11 times slower |

- Same results: 700 responses on TREC-COVID and 1,400 on CQADupStack are byte-identical between an index built with each precision. For each query the responses cover ranking score details on 200 hits, `matchingStrategy: all`, a query without prefix search, two phrase queries, a query with two words joined, and `attributesToSearchOn`.
- Tests: milli compares the two precisions on the indexes of the proximity tests through setting switches, additions, updates, deletions and changes of the searchable fields. An integration test compares them through the HTTP API. milli: 279 unit tests and 92 `tests/` pass. meilisearch `tests/integration.rs`: 1,017 pass. Clippy passes on both editions.
- A first format, with words stored as differences and read in order, gave a mean search of 106 ms on TREC-COVID. The offsets for a binary search and one read of a document per search gave 41 ms.

### Limits

- **Search is 8 to 15 times slower on these datasets.** To know how close two words are in a document, the search must read the document's positions, so the cost grows with the number of documents that contain both words. The pair database is the same answer computed at indexing time. Queries with frequent words ("what is the origin of") are the slowest. Stop words reduce this; it is not measured.
- A phrase of frequent words reads all the documents that contain all its words.
- The indexing gain is on document imports. The speed of updates, deletions and settings changes is not measured.
- The positions take 2 bytes per word more than they need, for the binary search. No compression.
- Dump export and import with `byPosition` are not tested.
- Two datasets, one machine, and the machine was not idle. Search latency is a single pass, not a load test.
- Ideas that are not built: keep computed pairs across searches until the next commit; store the pair database only for pairs of frequent words and use the positions for the rest.

## 5. Rescoring binary-quantized vector search with full-precision vectors

Status: merged on 2026-12-05 ([#12](https://github.com/qdequele/LIRA/pull/12)).

### What

- A new embedder setting, `rescore` (boolean, LIRA only). When it is true and the embedder is binary quantized, the full-precision vectors are kept next to the 1-bit ones.
- hannoy (vendored) stores them under a new key kind, `Original`, in the same database as the quantized vectors and the graph: `Writer::store_originals` keeps them on insert, `Writer::prepare_changing_distance` keeps them when an existing embedder is quantized, and deleting or clearing an item removes them. `Reader::rescore` recomputes the distance of a list of candidates on the originals, and `Reader::has_originals` tells whether a store has any.
- A vector search on a quantized embedder whose stores have originals fetches 3 times more neighbours by Hamming distance, rescores them with the cosine distance on the originals, and keeps the best `limit`. The ranking scores are then cosine scores, as for a non-quantized embedder.
- Documents fetched with `retrieveVectors` return the full-precision vectors instead of the 0/1 ones.
- `rescore` must be set before or together with `binaryQuantized`. Changing it on an embedder that is already quantized fails with `invalid_settings_embedders`, because the originals are already gone or already kept.

### Why

Taken from Qdrant: binary quantization keeps the graph small and fast to walk, but it orders close neighbours coarsely. Qdrant searches the quantized vectors with oversampling, then rescores the candidates with the original vectors, which it keeps on disk. The originals are only read for the few candidates of each search, so they can stay out of memory.

### Result

Recall on synthetic vectors only, on a release build on macOS (2026-12-05), with hannoy's `measure_rescoring_recall` test (`cargo test --release -p hannoy measure_rescoring_recall -- --ignored --nocapture`): 20,000 vectors of 256 dimensions drawn from 64 Gaussian clusters, 200 queries from the same distribution, recall@10 against exact cosine search, one thread.

| Oversampling | Hamming only | Rescored | Time per query |
|---|---|---|---|
| 1× | 0.162 | 0.162 | 267 µs |
| 2× | 0.162 | 0.262 | 361 µs |
| **3× (the default)** | 0.162 | **0.343** | 492 µs |
| 4× | 0.162 | 0.409 | 797 µs |
| 8× | 0.162 | 0.617 | 2.19 ms |

- At the default 3×, rescoring doubles recall@10 on this data, for about 1.8 times the search time.
- Recall keeps rising with oversampling, so 3× is a starting point, not a measured optimum.
- The time per query includes the search's larger `ef` (10 times the neighbours fetched), so it overstates what the rescoring itself costs.

In the HTTP tests, three documents with the same binary quantization all score 1.0 without rescoring, with the exact match ranked last; with rescoring they rank by cosine, with cosine scores.

Relevance on real embeddings, with [IRBench](https://github.com/meilisearch/irbench) (2026-12-05):

- **Setup**:
  - Every scenario uses its bge-small-en-v1.5 vectors (384 dimensions).
  - The engine is a Docker image built from this branch, run on the `local` hardware profile (macOS, Docker).
  - Each variant is the scenario's `tuned` track plus one embedder setting:
    - `float`: no quantization.
    - `bq`: `binaryQuantized: true`, the behaviour before this change.
    - `bq + rescore`: `binaryQuantized: true` and `rescore: true`.
- **Stages**: index, relevance and score only. These runs did not measure latency or disk size.
- **Metric**: nDCG@10 over all the scenario's queries; `n` is the number of queries.

Semantic queries (`semantic` mode, nDCG@10):

| Scenario | n | float | bq | bq + rescore | Loss recovered |
|---|---|---|---|---|---|
| ecommerce/product-search | 775 | 0.5710 | 0.4950 | 0.5701 | 99% |
| knowledge-base/community-qa | 2591 | 0.3489 | 0.2698 | 0.3486 | 100% |
| knowledge-base/web-questions | 993 | 0.5476 | 0.4303 | 0.5443 | 97% |
| knowledge-base/covid-papers-abstracts | 50 | 0.7411 | 0.5549 | 0.7289 | 93% |
| knowledge-base/covid-papers | 150 | 0.5285 | 0.3909 | 0.5274 | 99% |

Hybrid queries (`hybrid` mode, nDCG@10):

| Scenario | float | bq | bq + rescore |
|---|---|---|---|
| ecommerce/product-search | 0.6309 | 0.6094 | 0.6305 |
| knowledge-base/community-qa | 0.3842 | 0.3304 | 0.3843 |
| knowledge-base/web-questions | 0.5476 | 0.4042 | 0.5443 |
| knowledge-base/covid-papers-abstracts | 0.7411 | 0.5549 | 0.7289 |
| knowledge-base/covid-papers | 0.5285 | 0.3909 | 0.5274 |

- **Loss without rescoring**: binary quantization alone loses between 0.08 and 0.19 nDCG@10 on semantic queries.
- **With rescoring**: semantic nDCG@10 is back within 0.012 of the float vectors in every scenario, which is 93% to 100% of the loss recovered. Keyword queries are the same in all three variants.
- **Smallest recovery**: the scenario with the least recovery, covid-papers-abstracts, has only 50 queries.
- **Hybrid equals semantic in three scenarios**: on web-questions, covid-papers-abstracts and covid-papers, the hybrid score equals the semantic score in every variant. These runs don't show why.

Search latency and disk size, with IRBench on AWS (2026-12-05 to 2026-12-06):

- **Setup**:
  - The same three variants and image, built on an EC2 c7i.4xlarge in eu-west-1.
  - IRBench's `aws-c7i-4xlarge` profile: the engine on cores 0-7 with 16 GB, the load generator on cores 8-11.
  - Scenarios: product-search, web-questions and community-qa.
- **Method**:
  - IRBench's perf stage: a warm-up, then every query once at concurrency 1 for latency, then 20-second steps from concurrency 1 to 64 until p99 passes 100 ms, for max QPS.
  - Page sizes 20 and 100.
  - Two passes, the second in the reverse variant order. The tables give the mean of the two.
- **Noise**: between the two passes, semantic p50 differs by less than 5% in most cells and by at most 9%. Keyword queries, which no variant changes, differ by up to about 7%.

Semantic p50 latency:

| Scenario | Page size | float | bq | bq + rescore | Rescore vs bq | Rescore vs float |
|---|---|---|---|---|---|---|
| product-search | 20 | 4.55 ms | 4.99 ms | 4.99 ms | 0% | +10% |
| product-search | 100 | 12.54 ms | 11.18 ms | 11.53 ms | +3% | −8% |
| web-questions | 20 | 6.18 ms | 6.48 ms | 6.98 ms | +8% | +13% |
| web-questions | 100 | 17.68 ms | 13.64 ms | 14.68 ms | +8% | −17% |
| community-qa | 20 | 6.37 ms | 6.54 ms | 6.44 ms | −2% | +1% |
| community-qa | 100 | 17.69 ms | 14.45 ms | 15.50 ms | +7% | −12% |

Semantic max QPS at page size 100:

| Scenario | float | bq | bq + rescore |
|---|---|---|---|
| product-search | 724 | 836 | 779 |
| web-questions | 503 | 628 | 598 |
| community-qa | 512 | 615 | 564 |

Index size on disk, first pass:

| Scenario | float | bq | bq + rescore |
|---|---|---|---|
| product-search | 688 MB | 525 MB | 700 MB |
| web-questions | 1500 MB | 916 MB | 1422 MB |
| community-qa | 1131 MB | 788 MB | 1188 MB |

- **Latency**:
  - Rescoring adds 0% to 8% to semantic p50 over bq, and costs 5% to 8% of max QPS at page size 100.
  - Some of the cells where it adds 7% to 8% are close to the noise.
- **Compared with float at page size 100**: rescoring is still 8% to 17% faster, with 8% to 19% more QPS. At page size 20 the three variants are within about 13%, and float is the fastest or tied.
- **Hybrid queries**: rescoring stays within about 6% of bq on p50. Hybrid p99 is set by the keyword side and is about the same in all three variants.
- **Disk**:
  - bq saves 24% to 39% of the float index, and rescoring gives that saving back: its index is about the size of the float one.
  - The same index differs by up to 14% between the two passes (web-questions float: 1500 MB and 1716 MB), so these sizes are accurate to about 15%.
  - Peak memory while indexing is about the same as float.
- **Not measured**: memory while serving searches. The originals share the store with the graph, so these runs do not show whether they stay out of memory.

### Limits

- **Storage**: the originals cost 32 bits per dimension, about 33 times the 1-bit vectors (3 KB per vector at 768 dimensions). On the three IRBench scenarios, an index with rescoring is about the size of a float index: it keeps none of binary quantization's disk saving.
- **Search cost**: each search fetches 3 times more neighbours and reads their originals. On the IRBench scenarios this adds up to 8% to semantic latency over bq. Memory while serving searches is not measured.
- The oversampling factor is fixed at 3; it is not a setting or a search parameter. (Entry 10 makes it a setting.)
- An embedder that is already quantized cannot turn rescoring on: its full-precision vectors were discarded. It needs a new embedder and new vectors.
- If a store has originals for some items but not all, the search falls back to the Hamming order for that query rather than mix the two kinds of scores. This should not happen with the setting's rules, but it is not prevented at the storage level.
- Only the hannoy backend rescores. An index still on arroy ignores the setting.
- Only searches by vector rescore. "Similar documents" (search by item) still uses the quantized vector of the item.
- The distance used for rescoring is cosine, the distance of every non-quantized embedder in LIRA.

## 6. Pull requests test only the crates they affect

Status: merged on 2026-12-06 ([#15](https://github.com/qdequele/LIRA/pull/15)).

### What

- A first job of the test suite, `changes`, lists the files a pull request changes and maps each one to its crate. It then adds every crate that depends on a changed one, through normal, build or dev dependencies, read from `cargo metadata` (`.github/scripts/affected-crates.py`).
- The test jobs run `cargo build` and `cargo test` with `-p` for these crates in place of `--all`. The enterprise run is dropped when no affected crate has the `enterprise` feature.
- The Ollama job runs only when the `meilisearch` crate is affected. The declarative tests run when `meilisearch`, `xtask` or `workloads/tests/` is. Clippy, rustfmt and the release build run when any crate is.
- A pull request that changes no crate (documentation, benchmark workloads, other workflows) runs no test job.
- A change to `Cargo.toml`, `Cargo.lock`, the toolchain, `clippy.toml`, the workflow or the script selects every crate. So does a path the script cannot place.
- The whole suite runs on every pushed tag, in addition to the nightly and manual runs. That run includes the macOS, all-features and disabled-tokenization jobs, which pull requests never run. A merge to `main` starts no run.
- The three workflows that publish a release (binaries and OpenAPI files, Docker images, APT and Homebrew) start with a job that waits for the test suite run of the tag's commit (`wait-for-test-suite.yml`). They publish nothing when it fails. Their nightly and manual runs do not wait.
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
- With `-p`, cargo enables only the features the selected crates ask for; with `--all` it enables those of the whole workspace. A crate can then build differently on a pull request and in the whole suite.
- A regression in a crate that is not selected is found after the merge, by the nightly run at the latest, not before.
- A release is published only after the whole suite ends, so it takes the duration of the suite longer. A flaky test blocks it until the failed jobs and the waiting jobs are run again.
- The `latest` git tag workflow does not wait for the suite.
- The lists of top-level paths in the script are kept by hand.
- The benchmark, fuzzer, OpenAPI and SDK workflows are not changed.

## 7. Prefix databases: correct after deletions, updated from the changed words on additions

Status: merged on 2026-12-06 ([#16](https://github.com/qdequele/LIRA/pull/16)).

### What

- **Bug fix.** When a batch removed the last document of a word, the indexer deleted the entries of every stored prefix of that word, and of every stored prefix that starts with it, and did not compute them again. A prefix search then missed the documents of the other words with that prefix until a later batch wrote one of these words. Now the prefixes of a deleted word are computed again from the word database, and an entry is deleted only when its prefix leaves the list of stored prefixes, by its exact key (`crates/milli/src/update/new/words_prefix_docids.rs`).
- **All four databases are tracked.** Only the words written to `word_docids` selected the prefixes to update. A batch that changed a word only in the exact word, word field or word position databases left their prefix databases stale. The merge of each of these databases now records its own written and deleted words (`OtherDatabasesChangedWords` in `crates/milli/src/update/new/indexer/word_delta.rs`).
- **Additions update a prefix without reading all its words.** Before, each prefix touched by a batch was computed again as the union of all its words. Now, for each written word, the indexer compares the entry before the batch (read from the last commit) with the entry after it. When the new entry contains the old one, it adds the difference to the prefixes of the word. When documents left the entry, or a key was deleted, the prefixes of the word are computed again in full.
- The full computation is still used for prefixes that enter the list of stored prefixes, for settings changes, and when the batch writes more than half of the words of the index.
- No change to the database format.

### Why

After the first import, the prefix databases were the largest part of the post-processing of a small batch: a batch of 10 documents touches common prefixes ("a", "co", "the"), and each one was computed again from thousands of words. The bug was found while reading this code: on TREC-COVID, after the deletion of one document that held a unique word starting with "z", the prefix search `z` returned 1,629 documents instead of 14,481.

### Result

Measured on 2026-12-06, on a 12-core Apple Silicon laptop that ran other work at the same time. Method: TREC-COVID (IRBench), default settings; all but the last 2,000 documents sent in one request (169,332 documents), then four batches: 1,000 new documents, 10 new documents, 1,000 existing documents replaced by other text, 1,000 documents deleted. Times from the progress trace of each batch. "Prefix databases" is the sum of the word prefix, word prefix field id and word prefix position steps. Two alternated rounds, both shown (round 1 / round 2).

| Batch | Prefix databases, before | Prefix databases, after | Batch duration, before | Batch duration, after |
|---|---|---|---|---|
| Add 10 documents | 0.47 s / 0.70 s | 0.05 s / 0.07 s | 0.95 s / 1.48 s | 0.53 s / 2.28 s |
| Add 1,000 documents | 0.30 s / 0.65 s | 0.17 s / 0.25 s | 2.04 s / 2.76 s | 2.44 s / 3.00 s |
| Replace 1,000 documents | 0.64 s / 0.78 s | 0.70 s / 0.89 s | 3.27 s / 3.72 s | 3.71 s / 4.11 s |
| Delete 1,000 documents | 0.65 s / 0.92 s | 0.86 s / 0.88 s | 2.55 s / 3.06 s | 3.12 s / 3.31 s |

- The prefix step is 7 to 10 times shorter for a batch of 10 new documents and about 2 times shorter for 1,000 new documents.
- Replacements and deletions are not faster: documents leave the entries of their words, so their prefixes are computed in full. Part of the time of "before" on these batches is the bug: it deleted entries without computing them.
- **The batch durations do not show a gain.** They vary more between rounds than the prefix step weighs: the commit of the 10-document batch took 0.11 s in one round and 1.55 s in the other. The gain on a whole batch is not established by this measure.
- Tests: `assert_prefix_databases_are_consistent` compares each prefix database with the union computed from its word database, for every stored prefix. Seven tests use it: deletion of a word, additions, a word that moves between documents, replacements and deletions, prefixes that stop being stored, exact attributes, and 40 random batches of additions, replacements and deletions. The first one fails on the code before this change.

### Limits

- One dataset, two rounds, and the machine was not idle.
- Replacements and deletions keep the full computation. A subtraction is not possible from the prefix entry alone: a document removed from one word can still hold another word with the same prefix.
- The threshold for the full computation (more than half of the words written) is not tuned.
- The words FST is still built again at each batch (0.1 to 0.6 s here), and is now the largest step of the post-processing of a small batch. The commit is not changed.
- Settings changes compute the prefixes in full, as before.
- An index that already has wrong prefix entries from the bug is not repaired by this change. The entries of a prefix become correct when a later batch computes that prefix in full; a full reimport repairs all of them.
- The facet search databases are not changed.

## 8. The legacy indexer is removed

Status: merged on 2026-12-06 ([#21](https://github.com/qdequele/LIRA/pull/21)).

### What

- `crates/milli/src/update/index_documents/` is deleted: the extractors, the transform, the typed chunks and the document enrichment of the indexer that preceded `update/new/`.
- Settings changes always go through `update/new/`. `Settings::legacy_execute`, the `--experimental-no-edition-2024-for-settings` option, its `MEILI_EXPERIMENTAL_NO_EDITION_2024_FOR_SETTINGS` variable and its analytics field are removed.
- Code that only the legacy indexer called is removed with it: `WordPrefixDocids`, `WordPrefixIntegerDocids`, `FacetsUpdate`, `FacetsUpdateIncremental`, `UpdateIndexingStep`, the `UsingStableIndexer` progress step, some del/add and merge helpers, and milli's dependencies on `flatten-serde-json` and `json-depth-checker`.
- The error code `unsupported_setting_for_legacy_indexer` is removed, and so is the refusal of `byPosition` with the legacy indexer.
- What the rest of milli shared with it moved: the grenad helpers and merge functions to `update/helpers/`, the document types (`IndexDocumentsMethod`, `MissingDocumentPolicy`, `DocumentAdditionResult`, `DocumentId`) to `update/document_types.rs`, and its tests, which already ran on `update/new/`, to `update/test_documents.rs`.
- `milli::update::request_threads` is now the pool of `update/new/`. The export task and the indexer shared two pools of the same size; they share one.
- The CI job `test-legacy-indexer` is removed.

66 files, +345 / −9,106 lines before this entry.

### Why

- Only settings changes could still reach the legacy indexer, and only with an opt-in option that existed as a fallback. LIRA keeps no fallback: each storage or indexing experiment had to be written twice, or refused on that path as `byPosition` and `wordPosition` were.
- The pull request test suite ran the `meilisearch` tests one more time for it.

### Result

Correctness only, on a debug build on macOS (2026-12-06):

| Check | Result |
|---|---|
| milli, unit tests | 300 pass, 3 ignored |
| milli, `tests/` | 92 pass |
| index-scheduler | 80 pass |
| dump | 24 pass |
| meilisearch, `tests/integration.rs` | 1,038 pass, 10 ignored |
| `cargo clippy --all-targets`, with and without `enterprise` | pass |
| `cargo build --no-default-features --all` | pass |

With the `enterprise` feature, the milli and index-scheduler tests passed before `main` was merged in (293 milli unit tests at that point); they and the `meilisearch` tests were not run with it afterwards. **Build time, binary size and CI time are not measured yet.**

### Limits

- An instance started with `--experimental-no-edition-2024-for-settings`, or with the variable set, no longer starts: the option is unknown.
- `update/facet/incremental.rs` stays, compiled for tests only: the facet search tests build their databases with it.
- The crates `flatten-serde-json` and `json-depth-checker` stay in the workspace; no crate depends on them.
- The grenad sorters of `update/new/` still get 5% of the indexing memory, a share chosen when the legacy indexer needed the rest. It is not measured again.

## 9. Shorter pull request CI

Status: not merged yet.

### What

- A pull request's test job runs on x86 only, and in one edition: enterprise when an affected crate has the feature, which also builds the community code. Arm and the community edition run in the nightly and tag runs.
- The test job runs `cargo nextest run` in place of `cargo test`, then `cargo test --doc`. nextest runs the tests of all binaries in parallel; `cargo test` runs one binary after the other. The `ci` profile (`.config/nextest.toml`) reports every failure and retries a failed test once, reporting it as flaky. Tests that download Hugging Face models run one at a time.
- The release build and the `--no-default-features` build run in the nightly and tag runs only. rustfmt runs in the Clippy job.
- The Rust caches are saved only by runs on `main` (the nightly run), and on x86 only. Pull requests restore them. Before, every job of every pull request saved its own cache, the total passed GitHub's 10 GB limit, and the caches evicted each other: pull request jobs found no cache and compiled every dependency.
- `hannoy`, `arroy` and `cellulite` compile with `opt-level = 3` in the dev and test profiles.
- Removed: the label checks (`db change`, `benchmarks needed`) and the comment they post, the indexing benchmark on push to `main` (it needs a self-hosted `benchmarks` runner LIRA does not have), and the nightly schedules of the Docker image (no Docker Hub credentials) and SDK tests (they follow upstream's API). The Docker and SDK workflows can still be started by hand.
- The `korean` and `japanese` search tests in milli searched with a write transaction, and the `japanese` one with an old `Search::new` signature. They compile only with these features, so only the nightly all-features job failed.

### Why

A pull request's CI took about 50 minutes, set by the Arm test jobs. Each test job compiled every dependency, because no cache was found, then ran the selected tests one binary after the other. Nearly half of the failed runs came from label checks, which were part of upstream's review process, not LIRA's.

### Result

Measured on GitHub Actions before the change, on #16's last run (2026-12-06, a change in milli): longest job 53 min (Arm, enterprise); x86 test jobs 37 and 38 min, of which 8 min of compilation with "No cache found" and 33 min of tests; legacy indexer 32 min; release build 13 min. The slowest test binaries were `hannoy` (990 s, 53 tests) and the `meilisearch` integration tests (506 s).

The effect of `opt-level = 3` on the vendored stores' tests is not measured yet.

**The pull request CI time after the change is not measured yet.**

### Limits

- A failure that shows only on Arm, only in the community edition (code behind `not(feature = "enterprise")`) or only in a release build is found by the nightly run, after the merge.
- nextest runs each test in its own process. Tests of the `meilisearch` crate that share a server (`Server::new_shared`) start one server per test instead of one per binary.
- A test retried after a failure passes the run. The flaky report is only in the job's log.
- A pull request opened before a nightly run restores an older cache, or none on the first nightly run after this change.

## 10. One `quantization` setting, scalar quantization and a rescoring oversampling setting

Status: merged on 2026-12-06 ([#34](https://github.com/qdequele/LIRA/pull/34)).

### What

- A new embedder setting, `quantization` (LIRA only), with three values:
    - `none`: full precision, 32 bits per dimension.
    - `binary`: 1 bit per dimension. The same as `binaryQuantized: true`, which keeps working.
    - `scalar`: 8 bits per dimension, new.
- A new embedder setting, `oversampling` (LIRA only): how many neighbours a rescored search fetches for each result it returns. It was fixed at 3 (entry 5); it is now a number between 1 and 100, 3 by default, and can be changed at any time.
- `rescore` (entry 5) works with both quantizations.
- hannoy (vendored) has a new vector codec, `Scalar`, and a new distance, `ScalarQuantizedCosine`:
    - Each vector is quantized on its own. Its largest magnitude maps to 127, and every other value is rounded on the same linear scale to a signed byte.
    - The scale is stored as an `f32` in front of the bytes, so `retrieveVectors` returns approximate values, not the bytes.
    - The distance is the cosine of the bytes. The cosine ignores the length of a vector, so two vectors with different scales compare without their scales.
    - The query vector is quantized the same way before the search.
- milli's `VectorStore` takes a `Quantization` in place of the `quantized` boolean, and picks the hannoy database type from it.
- The rules of the settings:
    - `quantization` and `binaryQuantized` can be sent together when they agree. When they disagree the update fails with `invalid_settings_embedders`.
    - An embedder that is quantized keeps its quantization: `binary` to `scalar`, `scalar` to `binary` and either one to `none` fail, as disabling `binaryQuantized` already did.
    - `rescore` must be set before or together with the quantization, whichever it is.
- The settings route returns `quantization` when it was sent or when it is `scalar`. An embedder set with `binaryQuantized` alone is returned as before.
- The stored embedder configuration gains two optional fields (`quantization`, `oversampling`). A configuration written before this change reads the same, so there is no migration.

### Why

Taken from Qdrant, which offers scalar, binary and product quantization under one `quantization_config`, with `rescore` and `oversampling` as parameters.

- Binary quantization divides the vector size by 32 but loses between 0.08 and 0.19 nDCG@10 without rescoring (entry 5). Scalar quantization is the middle point: a quarter of the size, with a distance that stays close to the cosine.
- Entry 5 measured that recall keeps rising with oversampling, so the factor should not be fixed.
- One setting with named values has room for the quantizations that are not built yet. A boolean per quantization does not.

### Result

Recall on synthetic vectors only, on a release build on macOS (2026-12-06), with hannoy's `measure_scalar_recall` test (`cargo test --release -p hannoy measure_scalar_recall -- --ignored --nocapture`): 20,000 vectors of 256 dimensions drawn from 64 Gaussian clusters, 200 queries from the same distribution, recall@10 against exact cosine search, `ef_search` 100, one thread, one run.

| Distance | Recall@10 | Time per query |
|---|---|---|
| Cosine (`f32`) | 1.000 | 302 µs |
| ScalarQuantizedCosine (one byte per dimension) | 0.983 | 176 µs |

- Without rescoring, the scalar search loses 0.017 recall@10 on this data. Binary quantization without rescoring had 0.162 on vectors drawn the same way (entry 5).
- The scalar search took 0.58 times the time of the `f32` search. This is one run on a machine that was not idle.

**Relevance on real embeddings (IRBench), disk size and indexing time are not measured yet.**

### Limits

- Scalar quantization needs the hannoy backend. An index that still uses arroy refuses it.
- The scale is per vector and comes from the largest magnitude. One outlier dimension costs precision on all the others. Qdrant clips at a quantile of the whole collection, which a distance without state cannot do in hannoy.
- Only the cosine distance exists for the scalar codec, like every non-quantized embedder in LIRA.
- A scalar vector takes 4 more bytes than its dimensions, for the scale. The search does not read them.
- The dot product of the bytes relies on the compiler to vectorize it. There is no hand-written SIMD, unlike for the `f32` distances.
- Oversampling is a setting of the embedder, not a search parameter.
- "Similar documents" still does not rescore (entry 5).
- Dump export and import with the two new settings are not tested.
- Not built: Qdrant's 1.5-bit and 2-bit binary quantization, its asymmetric search (a full-precision query against quantized vectors; entry 11 builds it for the binary quantization) and product quantization. The 1.5-bit, 2-bit and product ones need a distance that reads state trained on the collection.

## 11. Binary-quantized search with a full-precision query

Status: not merged yet.

### What

- A search in a binary-quantized embedder no longer quantizes the query. The query keeps its `f32` values and is compared with the stored bits. Qdrant calls this asymmetric quantization.
- hannoy (vendored) has a new trait, `AsymmetricDistance`, implemented for `Hamming`, and two new search methods, `by_vector_asymmetric` and `by_vector_asymmetric_with_cancellation`.
    - A stored bit stands for `+1` when set and `-1` otherwise. The distance is `(1 - cos(query, signs)) / 2`, on the scale of hannoy's Hamming distance: a query that is itself a vector of signs gets the same distance as before.
    - The query is prepared once per search into small tables (16 sums for each half of a stored byte), so a comparison costs one lookup per 4 dimensions and no multiplication.
- Nothing changes on disk: the stored vectors and the graph are the ones the Hamming distance built. There is no setting and no migration.
- milli uses it for every vector search in a binary-quantized hannoy store, with or without `rescore`. With `rescore`, it picks the candidates that the exact cosine then reorders.

### Why

Quantizing the query throws away its precision for nothing: the query is in memory, at full precision, for the whole search. Only the stored vectors need to be small. Entry 5 measured how much binary quantization loses without rescoring; part of that loss came from the query.

### Result

Recall on synthetic vectors only, on a release build on macOS (2026-12-06), with hannoy's `measure_asymmetric_recall` test (`cargo test --release -p hannoy measure_asymmetric_recall -- --ignored --nocapture`): 20,000 vectors drawn from 64 Gaussian clusters, 200 queries from the same distribution, against exact cosine search, 30 results fetched, `ef_search` 100, one thread. Same binary store and same graph for both rows of a size.

| Dimensions | Query | Recall@10 | Exact top 10 among the 30 fetched | Time per query (two runs) |
|---|---|---|---|---|
| 256 | quantized (Hamming) | 0.162 | 0.343 | 161 µs, 160 µs |
| 256 | full precision | 0.195 | 0.399 | 169 µs, 153 µs |
| 768 | quantized (Hamming) | 0.147 | 0.325 | 175 µs, 164 µs |
| 768 | full precision | 0.183 | 0.392 | 175 µs, 181 µs |

- Recall@10 rises by 0.033 and 0.036. The share of the exact top 10 that a rescoring with an oversampling of 3 can reach rises by 0.056 and 0.067.
- The time per query is within the variation between the two runs, on a machine that was not idle.
- These vectors are hard for binary quantization: recall stays low in both rows.

**Relevance on real embeddings (IRBench) is not measured yet.**

### Limits

- The ranking scores of a binary-quantized embedder without `rescore` change: they come from the cosine between the query and the signs, not from the count of differing bits.
- "Similar documents" still compares bits with bits: it starts from a stored vector, which has no full-precision values unless `rescore` kept them.
- Only the hannoy backend. An index still on arroy searches as before.
- The scalar quantization (entry 10) still quantizes the query. The same trait could cover it.
- The table lookups are plain Rust, with no hand-written SIMD.
- It cannot be turned off, so the two searches cannot be compared on one instance.

## 12. Search requests on several threads

Status: not merged yet.

### What

- A new launch option, `--experimental-search-threads <N>` (`MEILI_EXPERIMENTAL_SEARCH_THREADS`, `experimental_search_threads` in the configuration file), starts a pool of `N` threads that search requests share. The default, `0`, starts no pool and searches as before.
- With a pool, these parts of a request run at the same time:
    - the queries of a multi-search;
    - the indexes of a federated search, each index searching its queries and computing its facets;
    - the call to the embedder of a hybrid search and its keyword search, when the embedder is a remote one (OpenAI, Ollama, REST, or a composite embedder that searches with one of them);
    - the facet fields of a facet distribution and of the facet stats.
- The thread that handles the request always does its share of the work. The pool only helps: a part goes to the pool when one of its threads is free, and runs on the request's own thread otherwise. A busy pool therefore never makes a request wait for a thread.
- The pool's threads are one budget for the whole process. The extra queries of a multi-search, which run outside the pool, take their thread from the same budget, so searches use at most `N` threads beyond their own.
- A pool thread never hands work back to the pool: the facets of an index that a pool thread searches for a federated search are computed on that thread.
- A federated search whose queries need an embedding (`hybrid` without `vector`) searches its indexes one after the other, on the request's thread, so that a local model never runs inside the pool. A remote embedder is still called during each keyword search.
- The results do not depend on the option. The parts are merged in the order of the request, so a response, and the error it reports when several parts fail, are the ones a search without threads gives.
- milli has a new type, `SearchThreads`, that `Search` and `FacetDistribution` take. `Progress` can be forked and merged back, so that the indexes of a federated search, searched at the same time, report their steps in `performanceDetails`.

### Why

A search request runs on one thread from start to end. A multi-search with ten queries takes the sum of ten searches, and a hybrid search waits for the embedder before it starts the keyword search. On an instance that is not saturated, the other cores stay idle while one request takes its time.

### Result

Correctness only, on a debug build on macOS (2026-12-09), with the HTTP integration tests of search, multi-search, federated search, vector search, similar documents and facet search (`cargo test -p meilisearch --test integration -- search:: vector:: similar:: facet_search::`):

| Option | Tests |
|---|---|
| `0` (no pool) | 444 pass, 6 ignored |
| `4` (`MEILI_EXPERIMENTAL_SEARCH_THREADS=4`) | 444 pass, 6 ignored |

The run with the option set checks every existing snapshot with the pool on. Seven of these tests are new, in `tests/search/multi/threads.rs`: they send the same requests (multi-search, federated search with merged facets and facets by index, errors in several queries, facets on 11 fields) to an instance without a pool and to one with four threads, and compare the responses, errors included. milli's search tests (149, including those of the pool) and index-scheduler's tests (80) pass; clippy passes in both editions.

Latency under load, measured on 2026-12-09 on AWS (c7i.4xlarge, eu-west-1, Ubuntu 24.04), with release builds (`--no-default-features`) of `main` (b67f7aa28) and of this branch with the option at 0, 4 and 8:

- Data: 300,000 products of the Amazon ESCI dataset (US), in one index `products` and split into three indexes `shard0`–`shard2` for federated search. `products` has a REST embedder pointing to a local mock that answers in 50 ms (64 dimensions).
- Engine pinned to 8 vCPUs (`taskset`); the load generator and the mock embedder on the other 8.
- Open loop: requests are sent at the target rate whatever the responses, and latency is measured from the time each request was due (no coordinated omission). 2,000 different requests per type, 10 s of warm-up, then 20 s per step. A step is saturated when more than 1% of requests fail or less than 90% of the target rate is served.
- Request types: keyword search; search with 8 facets and a filter; multi-search of 5 queries with filters and 3 facets each; federated search over the 3 shards with facets by index and merged facets; hybrid search (`semanticRatio` 0.5).

p90 latency in ms (p50 / p99 in parentheses):

| Request | QPS | `main` | option 0 | option 4 | option 8 |
|---|---:|---:|---:|---:|---:|
| Keyword | 200 | 6.2 (4.1 / 10.2) | 6.3 (4.3 / 10.3) | 6.2 (4.2 / 10.2) | 6.1 (4.0 / 10.0) |
| Keyword | 2,400 | 6.2 (3.7 / 10.7) | 6.5 (3.8 / 11.0) | 6.2 (3.7 / 10.6) | 6.1 (3.6 / 10.6) |
| 8 facets | 40 | 18.4 (7.9 / 26.6) | 18.3 (8.2 / 26.3) | 10.2 (7.2 / 13.4) | 9.4 (6.8 / 12.2) |
| 8 facets | 640 | 17.2 (6.9 / 25.4) | 17.1 (6.9 / 24.9) | 10.8 (6.1 / 22.8) | 10.4 (6.2 / 19.0) |
| 8 facets | 1,040 | 22.4 (9.1 / 37.9) | | 21.2 (9.3 / 37.3) | 25.0 (11.4 / 41.6) |
| Multi-search | 20 | 32.2 (25.0 / 40.0) | 32.4 (24.8 / 39.5) | 13.2 (10.2 / 17.2) | 12.2 (9.4 / 16.5) |
| Multi-search | 160 | 31.3 (23.5 / 39.6) | 31.5 (23.7 / 39.4) | 17.0 (11.6 / 22.9) | 12.1 (8.8 / 16.6) |
| Multi-search | 320 | 32.9 (24.0 / 43.7) | 34.1 (24.5 / 44.2) | 32.2 (19.1 / 50.2) | 23.5 (14.3 / 36.2) |
| Multi-search | 360 | 58.0 (35.9 / 84.5) | | 55.7 (34.1 / 78.6) | 56.1 (31.7 / 84.1) |
| Federated | 20 | 28.2 (13.2 / 38.2) | 28.1 (13.4 / 38.3) | 12.4 (7.5 / 16.1) | 12.6 (7.7 / 16.0) |
| Federated | 480 | 26.5 (10.9 / 37.8) | 25.9 (10.7 / 37.1) | 16.1 (7.6 / 28.9) | 13.0 (6.6 / 22.8) |
| Federated | 680 | 59.6 (27.5 / 94.9) | | 48.7 (20.7 / 85.6) | 44.8 (18.1 / 78.1) |
| Hybrid | 40 | 63.7 (6.1 / 68.5) | 63.8 (6.2 / 68.5) | 61.5 (6.3 / 62.2) | 61.3 (6.1 / 62.0) |
| Hybrid | 1,280 | 60.4 (4.5 / 65.9) | 60.8 (4.5 / 66.2) | 60.4 (4.5 / 66.1) | 60.1 (4.4 / 65.3) |

The highest rate each build serves without saturating, from a ladder with finer steps near the limit for facets, multi-search and federated search (`main`, 4 and 8 only):

| Request | `main` | option 0 | option 4 | option 8 |
|---|---:|---:|---:|---:|
| Keyword | 2,400 | 2,400 | 2,400 | 2,400 |
| 8 facets | 1,120 | ≥ 960 | 1,120 | 1,120 |
| Multi-search | 360 | ≥ 320 | 360 | 360 |
| Federated | 720 | ≥ 640 | 720 | 720 |
| Hybrid | 1,600 | 1,600 | 1,600 | 1,600 |

Option 0 ran only on the coarse ladder, whose next step after these values was already saturated.

- With the option at 0 the branch matches `main` within noise.
- Below saturation, the pool cuts the p90 of requests that have parts to spread: by 45–50% for 8 facets, about 60% for a multi-search of 5 queries, about 55% for a federated search over 3 indexes. The gain shrinks as the load rises: at the last step before saturation, when nearly every core is busy, it is gone for facets and multi-search, and down to 20–25% for federated search.
- The pool does not change the highest rate an instance serves: it spreads the same work over more cores, it does not reduce it.
- Hybrid search gains 2–3 ms at p90: only the embedding overlaps the keyword search, and the keyword search takes about 5 ms against 50 ms for the embedder.
- Embedder calls per 1,000 hybrid searches, over the whole hybrid ladder: 300 for `main`, 303 at 0, 355 at 4, 408 at 8. The extra calls are the speculative ones of the Limits section.

### Limits

- A hybrid search may call the embedder when it did not need to: the call starts before the keyword search knows whether its results are good enough. When they are, the request returns without waiting for the embedding, and the call ends on its own. Each such call costs a request to the embedder's provider, and fills the embedding cache.
- Only the embedding overlaps the keyword search. The semantic search itself runs after the keyword search, and a hybrid search with a local model (Hugging Face) or a vector given in the request runs as without a pool. A local model runs its own threads, which should not count against the pool.
- In `performanceDetails`, the durations of parts that ran at the same time overlap: their sum can exceed the time of the request. The step that embeds the query of a hybrid search counts only the time the request waited for the embedding.
- The indexes of a federated search start their search at the same time, so a `searchCutoffMs` deadline starts at the same instant for all of them, where the searches without a pool each started after the previous one.
- With the experimental feature `legacySearch` on, a multi-search without `federation` takes the legacy path, which still runs its queries one after the other.
- Every request in flight still has its own thread: under load, the instance runs searches on up to the number of blocking threads of the HTTP server plus `N` threads.
- When a query of a multi-search fails, the response waits for the queries already started. A query's place in the budget is held by its search, so a request dropped by its client keeps its threads counted until its searches end.
- A multi-search starts a new query only when the first query still in flight returns, so a slow query holds back the start of the queries after the ones already started.
- With `searchCutoffMs`, a hybrid search can differ with the pool on: the embedder is called before the keyword search, where without a pool it is called after it, possibly past the deadline.
- An embedder call that is no longer needed keeps its place in the budget until it ends, retries included. A slow provider can hold every thread of the pool: requests then run as without a pool, and do not wait.
- The pool lowers latency only while the instance has idle cores. It does not raise the highest rate an instance serves, and near saturation it gives no gain. Speculative embedder calls add up to about a third more calls to the provider.

## 13. Spilled extraction caches are sorted and written in parallel (experimental)

Status: the parallel freeze was merged on 2026-12-10 ([#48](https://github.com/qdequele/LIRA/pull/48)); the launch option was merged on 2026-12-10 ([#50](https://github.com/qdequele/LIRA/pull/50)). Off by default.

### What

- After an extraction, each indexing thread holds one cache per database, split into buckets. A cache that went over its memory limit also holds one grenad sorter per bucket, with the entries it spilled.
- Before the merge, `transpose_and_freeze_caches` freezes every cache. For a cache that spilled, this sorts the entries each sorter still holds in memory and writes them to a temporary file.
- This runs one cache after the other, on one thread. A new launch option, `--experimental-parallel-cache-freeze` (environment variable `MEILI_EXPERIMENTAL_PARALLEL_CACHE_FREEZE`, configuration key `experimental_parallel_cache_freeze`), off by default, finishes the sorters of all the caches on the indexing thread pool at once. The in-memory maps are still frozen in a loop, which is cheap.
- With the option off, the sorters are finished in the same order as in Meilisearch v1.60.0, on the calling thread.
- The change is in `crates/milli/src/update/new/extract/cache.rs`. The option reaches it through `GrenadParameters` and the merge functions of `crates/milli/src/update/new/merger.rs`.

### Why

A profile of a document import on a 32-core server showed one thread working alone at the start of each merge, while the other indexing threads and the database writer waited: 8 s of a 24 s batch on TREC-COVID with 16 indexing threads, in `Sorter::write_chunk` under `transpose_and_freeze_caches`. The step grew with the number of threads: "merging word proximity" took 2.9 s with 12 threads and 11.2 s with 16.

### Result

Measured on 2026-12-09 on an AWS `c8gd.8xlarge` (Graviton4, 32 vCPU, 64 GiB, local NVMe, Ubuntu 24.04) that ran nothing else. Release builds of commit `b67f7aa` with and without the change, alternated: two binaries, measured before the launch option existed. "After" is what the option turns on. The comparison with one binary and the option off and on is below. Times go from the first request to the end of the last task, on an empty database.

TREC-COVID from IRBench (171,331 documents, 218 MB), one request, default settings:

| Indexing threads | Before | After | Change | Runs each |
|---|---|---|---|---|
| 8 | 21.9 s | 22.0 s | 0% | 1 |
| 12 | 19.5 s | 18.3 s | -6% | 1 |
| 16 (default on this machine) | 26.0 s | 16.1 s | -38% | 3 |
| 32 | 23.4 s | 14.2 s | -39% | 3 |

Hackernews (1,000,000 documents in ten files of 100,000, 460 MB), every field searchable, `by` filterable, `score` and `time` sortable:

| | Before | After | Change | Runs each |
|---|---|---|---|---|
| Ten requests enqueued together, 16 threads | 57.9 s | 40.6 s | -30% | 2 |
| Ten requests enqueued together, 32 threads | 54.9 s | 36.6 s | -33% | 2 |
| One request at a time, 16 threads | 108.8 s | 106.0 s | -3% | 1 |

- On TREC-COVID with 16 threads, "merging word proximity" goes from 12.0 s to 3.0 s and "merging word caches" from 1.8 s to 0.7 s. The other steps do not move.
- Peak resident memory is unchanged: 7.4 GB before and 7.3 GB after on TREC-COVID with 16 threads, 12.0 GB and 11.9 GB on hackernews with 32.
- The answers to the 100 TREC-COVID queries (50 hits, ranking score details) are identical on an index built by each build, in the three runs with 16 threads.
- A unit test fills the caches of four threads, makes every entry spill, and checks that the merge gives the same entries with the serial freeze, with the parallel one, and with no spill.
- milli's tests pass. Clippy passes on both editions.

Measured again on 2026-12-11 on the same instance type (AWS `c8gd.8xlarge`, nothing else running), with one release binary of `main` at `a1cbb76` and the option off and on. Three rounds, with the configurations alternated in each round; default indexing threads (16); empty database; same datasets and settings as above; times from the first request to the end of the last task. Entries 14, 15 and 16 were measured in the same rounds. Each cell gives the three runs and their median.

| | No option | Parallel cache freeze | Change |
|---|---|---|---|
| TREC-COVID, one request | 23.3, 23.6, 24.8 s (23.6 s) | 15.1, 15.3, 16.2 s (15.3 s) | -35% |
| Hackernews, ten requests enqueued together | 51.6, 54.1, 54.8 s (54.1 s) | 37.9, 38.1, 38.4 s (38.1 s) | -30% |

- Median step times: "merging word proximity" goes from 10.3 s to 3.4 s on TREC-COVID and from 17.0 s to 6.1 s on hackernews, "merging word caches" from 1.8 s to 0.8 s and from 9.6 s to 4.4 s. The other steps do not move.
- Peak resident memory is unchanged: 7.4 GB and 7.3 GB on TREC-COVID, 9.4 GB on hackernews.
- No task failed. The answers to the 100 TREC-COVID queries (50 hits, ranking score details) are identical with the option off and on, in the three rounds.
- With the options of entries 14 and 15 also on: 13.7, 14.1, 14.5 s (median 14.1 s, -40%) on TREC-COVID and 43.0, 45.3, 46.6 s (median 45.3 s, -16%) on hackernews. On hackernews this is slower than the cache freeze alone; entry 15 explains why.

### Limits

- No gain when no cache spills: small batches, or few threads on this dataset. The memory of the extraction is shared between the threads, so more threads spill sooner.
- After the change, the database writer is the longest serial step: 6 s of the 16 s TREC-COVID batch and 11 s of the 36 s hackernews batch run on its single thread, with the indexing threads idle.
- The option is off by default: an instance must opt in.
- One machine, Arm only. Runs repeat within 1.7 s before and 0.3 s after on TREC-COVID.
- Document updates and deletions were not measured.

## 14. Word pairs computed on word numbers, behind `--experimental-word-pair-ids`

Status: merged on 2026-12-10 ([#53](https://github.com/qdequele/LIRA/pull/53)). Off by default.

### What

- A document import extracts the words and the word pairs of each document in one pass (`WordsAndProximityExtractor`). For the pairs, the old path copies every token into an `Rc<str>`, keeps a window of the last positions, and collects `(Rc<str>, Rc<str>)` pairs with their proximity. It then sorts and deduplicates the pairs by comparing strings.
- With `--experimental-word-pair-ids` (or `MEILI_EXPERIMENTAL_WORD_PAIR_IDS`), each distinct word of a document gets a `u32` number the first time it appears. The word is stored once, in the document's bump allocator. The window, the sort and the deduplication then work on pairs of numbers, and the database keys are built from the stored words.
- The settings path and the old path are unchanged. The option goes through `IndexerOpts`, `StaticIndexerConfig` and `GrenadParameters`, like `--experimental-parallel-cache-freeze`.
- Files: `extract/searchable/extract_word_pair_proximity_docids.rs` and `extract/searchable/extract_words_and_proximity.rs`, plus the option plumbing. The database format does not change.

### Why

A profile of a TREC-COVID import on `main` (macOS `sample` at 5 ms, 6 indexing threads) put 17.5% of the extraction CPU in the word-pair code. Most of it was sorting the pairs by string (835 samples), the position window (318), building keys (204) and allocating the `Rc<str>` (183).

### Result

Measured on 2026-12-10 on a MacBook (12 cores, 32 GiB) that was also running other sessions, with a load average of 2.8 to 6.4. One release binary, option off and on, alternated, 5 runs each. TREC-COVID from IRBench (171,331 documents), one request, empty index, default settings, 6 indexing threads. Peak memory is the footprint that `/usr/bin/time -l` reports.

| Indexing memory | Option | Batch | Extracting words | Peak footprint |
|---|---|---|---|---|
| Default (1.07 GiB for the extractors) | off | 13.05–14.07 s (median 13.57) | 6.02–6.76 s (median 6.41) | 3,187–3,214 MB |
| Default | on | 12.60–13.27 s (median 13.01) | 5.54–5.87 s (median 5.78) | 3,185–3,208 MB |
| `--max-indexing-memory 2GiB` (caches spill) | off | 13.36–14.08 s (median 13.93) | 6.22–6.64 s (median 6.48) | 2,366–2,387 MB |
| `--max-indexing-memory 2GiB` | on | 12.49–13.01 s (median 12.83) | 5.48–5.78 s (median 5.64) | 2,360–2,382 MB |

- "Extracting words" is 10% to 13% shorter, and the batch 4% to 8% shorter. The ranges do not overlap.
- The other steps ("merging word caches", "merging word proximity", "waiting for database writes") and the peak memory do not move.
- All 171,331 documents are indexed. The answers to the 100 TREC-COVID queries (50 hits, ranking score details) are identical with the option off and on, at both memory settings.
- A unit test indexes, updates and deletes documents with the option off and on, and compares the six word databases entry by entry.

Measured on 2026-12-11 on an AWS `c8gd.8xlarge` (32 vCPU, 16 indexing threads), one binary of `main` at `a1cbb76`, option off and on, three alternated rounds; method in entry 13. Each cell gives the three runs and their median.

| | Option off | Option on | Change of the median |
|---|---|---|---|
| TREC-COVID, batch | 23.3, 23.6, 24.8 s (23.6 s) | 22.9, 23.1, 24.4 s (23.1 s) | -2% |
| TREC-COVID, "extracting words" | 3.68, 3.78, 4.14 s | 3.30, 3.35, 3.53 s | -11% |
| Hackernews, ten requests, batches | 51.6, 54.1, 54.8 s (54.1 s) | 50.6, 51.2, 55.5 s (51.2 s) | -5% |
| Hackernews, "extracting words" | 8.31, 8.37, 8.74 s | 7.52, 7.64, 8.62 s | -9% |

- "Extracting words" is shorter, with ranges that do not overlap on TREC-COVID and that overlap on hackernews. The batch times overlap on both datasets: with 16 threads the extraction is 3.8 s of a 23.6 s batch, so the gain does not show on the whole batch.
- Peak resident memory does not move (7.4 GB, 9.4 GB). No task failed, and the answers to the 100 TREC-COVID queries are identical with the option off and on.

### Limits

- The laptop measurement is one machine, Arm, 6 threads, with other work running on it. On the 32-vCPU server the batch does not get measurably shorter.
- Only document imports with proximity precision `byWord` use this path. Settings changes keep the old path.
- Document updates and deletions were tested for equality only; their speed was not measured.

## 15. Word and facet docids reach the database in key order

Status: merged on 2026-12-10 ([#52](https://github.com/qdequele/LIRA/pull/52)). Behind `--experimental-ordered-index-writes`, off by default. The batched frames described below are in an open pull request ([#56](https://github.com/qdequele/LIRA/pull/56)).

### What

- Behind an experimental launch option, off by default: `--experimental-ordered-index-writes` (environment variable `MEILI_EXPERIMENTAL_ORDERED_INDEX_WRITES`, configuration key `experimental_ordered_index_writes`). With the option off, the merge and the writer behave as in Meilisearch v1.60.0. The option is carried like the parallel cache freeze of entry 13 (`StaticIndexerConfig`, then `GrenadParameters`, then a parameter of the merge functions), and the two options work independently.
- With the option on, the merge of the word and facet caches sends each database its keys in ascending order. Before, each bucket of a merge was sent as the spilled entries first, then the leftovers of every in-memory map, each sorted on its own, and the buckets were interleaved as their threads went. The database writer saw many short sorted runs mixed together.
- Each bucket now comes out of `merge_caches_sorted` as one sorted stream. The spilled entries and the keys of the in-memory maps share one heap. The keys of the maps are sorted range by range, about 131,072 keys at a time, so that the sorted vectors stay small.
- The buckets are still merged in parallel, one thread each. They write their entries into bounded queues of 256 KiB chunks, and the calling thread interleaves the queues by key before it sends the entries to the writer. The buckets hold disjoint keys, so the result is one ascending stream per database.
- Until entry 19, the word and facet databases turned on ZeroDB's sequential writes (`Env::set_sequential_writes`, ZeroDB ADR-0015) right before the merge wrote them, so that a put whose key sorts after the last key of the tree skipped the descent from the root. Since entry 19 this option only orders the keys; ZeroDB's finger is the separate option `--experimental-writer-leaf-finger`, so that each can be measured alone.
- A merged entry whose key is longer than 65,535 bytes, or whose value is longer than 4 GiB, is refused with an internal error, because the chunk header stores the lengths on two and four bytes.
- The thread that interleaves the queues sends the entries to the writer in batched frames ([#56](https://github.com/qdequele/LIRA/pull/56)). A new frame kind, `EntryHeader::DbOperations`, holds many operations, each with its database, its key, and its value or a deletion. `DbOperationsBatch` fills a frame of up to 64 KiB (less if the BBQueue max grant is smaller) and sends it with one grant and one commit, where each entry used to take its own. An entry too large for a batch, or with a key the database refuses, goes through the single-entry path after the pending batch, so the order is kept. The writer applies each operation with the same put, delete and error handling. With the option off, nothing of this is used.
- Files changed: `crates/milli/src/update/new/extract/cache.rs`, `crates/milli/src/update/new/merger.rs`, `crates/milli/src/update/new/channel.rs`, `crates/milli/src/update/new/indexer/write.rs` (batched frames), `crates/milli/src/index.rs`, `crates/milli/src/update/indexer_config.rs`, and the option in `crates/meilisearch/src/option.rs`, `lib.rs` and the analytics. Meilisearch v1.60.0 sends the keys in the old order and has no sequential writes (LMDB has none).

### Why

During an import the indexing threads wait on the single database writer at the end of a batch ("waiting for database writes"). An instrumented build counted the puts of a TREC-COVID import on an empty index: about half of the puts in each word database came after the previous put's key, and about 15% after the largest key of the tree, the only ones ZeroDB's rightmost-leaf finger can take. Replaying the captured puts into ZeroDB alone, outside Meilisearch, took 5.4 s of CPU as received, 3.3 s once sorted, and 1.3 s sorted with sequential writes.

### Result

Measured on 2026-12-10 on a MacBook (Apple silicon, 12 cores, other work running at the same time). One release binary of this change, rebased on entry 13, run with the option off and on (parallel cache freeze off), alternated, three runs each. TREC-COVID from IRBench (171,331 documents), default settings, one request per file. "Update" adds the even lines of the file to an index of the odd lines. Peak memory is the "peak memory footprint" of `/usr/bin/time -l` for the whole server; its maximum resident size is not used because it counts the pages of the memory-mapped database.

| Case | Batch, off | Batch, on | Waiting for database writes, off | On |
|---|---|---|---|---|
| Whole file, empty index | 15.2–16.0 s | 12.3–13.1 s | 3.17–3.42 s | 0.51–0.54 s |
| Odd lines, empty index | 8.7–9.8 s | 6.6–7.2 s | 2.05–2.10 s | 0.43–0.54 s |
| Even lines, update | 9.9–10.9 s | 9.2–10.6 s | 2.63–3.25 s | 1.85–2.20 s |

- Peak memory footprint: 3,185–3,203 MB off and 3,089–3,101 MB on for the whole file; 2,893–2,917 MB and 2,800–2,814 MB for the two imports.
- The same comparison on the binary before the rebase, the day before, gave the same picture: waiting 3.15–3.52 s off and 0.50–0.63 s on for the whole file, 2.64–2.73 s and 1.83–1.87 s for the update. Both runs vary with the load of the machine; off and on were always alternated.
- The four combinations of this option and the parallel cache freeze (entry 13), each importing the odd lines into an empty index once: every batch succeeds, the index holds 85,666 documents, and the answers to the 100 queries are identical.
- With the option off, the numbers are in the range of commit `adb50c4`, before the change, measured the same way on 2026-12-09: batch 14.2–15.5 s and waiting 3.07–3.14 s for the whole file, 7.8–8.5 s and about 2.0 s for the odd lines, 9.0–9.4 s and 2.55–2.86 s for the update.
- The answers to the 100 TREC-COVID queries (50 hits, ranking score details) are identical with the option off and on, for the whole file and after the update.
- The puts each database receives are the same: an order-independent fingerprint of every (database, key, value) put is identical before and after, for the whole file and for both halves. The answers to the 100 TREC-COVID queries (50 hits, ranking score details) are identical.
- A new unit test merges 300,000 keys from three sources, one of which spills, over two key ranges, and checks that they come out once each, in order, with the merged values.
- milli tests, clippy on both editions and the OpenAPI summary check pass. The existing tests run with the option off; the new unit test covers the sorted merge.

Measured on 2026-12-11 on an AWS `c8gd.8xlarge` (32 vCPU, 16 indexing threads), one binary of `main` at `a1cbb76`, option off and on, three alternated rounds; method in entry 13. Each cell gives the three runs and their median.

| | Option off | Option on | Change of the median |
|---|---|---|---|
| TREC-COVID, batch | 23.3, 23.6, 24.8 s (23.6 s) | 22.3, 22.9, 23.1 s (22.9 s) | -3% |
| TREC-COVID, "waiting for database writes" | 5.6, 6.0, 6.2 s | 1.4, 1.4, 1.4 s | -77% |
| TREC-COVID, "merging word proximity" | 9.8, 10.3, 10.5 s | 13.5, 14.1, 14.3 s | +37% |
| Hackernews, ten requests, batches | 51.6, 54.1, 54.8 s (54.1 s) | 58.2, 58.4, 63.0 s (58.4 s) | +8% |
| Hackernews, "waiting for database writes" | 11.9, 12.0, 12.7 s | 3.1, 3.1, 3.1 s | -74% |
| Hackernews, "merging word proximity" | 15.2, 17.0, 17.3 s | 29.5, 29.5, 33.6 s | +74% |

- **On this server the option does not shorten the import, and it lengthens it on hackernews.** The wait for the database writer drops as on the laptop, but the merge of the word proximity takes longer by as much or more. "Merging word caches" also grows on hackernews (9.6 s to 11.3 s).
- With the parallel cache freeze and the word pair ids also on, the same happens: "merging word proximity" is 6.4 s on TREC-COVID and 20.2 s on hackernews, against 3.4 s and 6.1 s with the cache freeze alone, and the hackernews import takes 45.3 s against 38.1 s.
- The size of the database directory after the import changes: 1,215 MB against 1,505 MB on TREC-COVID, 4,429 MB against 4,138 MB on hackernews. The cause was not looked for.
- Peak resident memory does not move (7.4 GB, 9.4 GB). No task failed, and the answers to the 100 TREC-COVID queries are identical with the option off and on.

Cause of the slower merge, profiled on 2026-12-11 on the same server: one hackernews import with the option on, under `perf record` at 199 Hz. The thread that interleaves the queues and sends the entries to the writer spent 3,177 samples, about 16 s, in the BBQueue `grant` called from `write_key_value`, most of them spinning on its atomic swap. It took one grant and one commit per entry. The batched frames described in "What" fix this.

Batched frames, measured on 2026-12-11 on an AWS `c8gd.8xlarge` in `eu-west-1` (32 vCPU). Two binaries, `main` at `7459e16` and the same commit with the batched frames, three rounds; in each round every configuration ran once, one after the other. Hackernews: 1,000,000 documents in ten files of 100,000, sent as ten requests to one index with `by` filterable and `score` and `time` sortable; the time runs from the first request to the end of the last task. Each cell gives the three runs and their median.

| Hackernews, ten requests | Before the batched frames | After | Change of the median |
|---|---|---|---|
| Ordered writes alone | 60.1, 60.5, 60.7 s (60.5 s) | 46.9, 47.5, 48.0 s (47.5 s) | -21% |
| Parallel cache freeze, word pair ids and ordered writes | 44.3, 45.1, 45.5 s (45.1 s) | 30.6, 30.8, 31.8 s (30.8 s) | -32% |

- In the same rounds, all options off took 53.5, 54.1 and 54.3 s (54.1 s), and the parallel cache freeze alone 38.3, 38.3 and 38.4 s (38.3 s). With the batched frames, ordered writes alone are now faster than all options off, and the three options together faster than the cache freeze alone.
- TREC-COVID, in the same rounds (one request, 171,331 documents): ordered writes alone 22.5, 22.9, 23.1 s (22.9 s) before and 17.6, 17.8, 17.8 s (17.8 s) after; the three options 14.5 s before and 9.0 s after in all three runs.
- No task failed. On hackernews, peak resident memory (`VmHWM`) stays at 9.0–9.1 GiB and the database directory at 4,400–4,454 MiB, before and after.

### Limits

- The update case gains little. Its keys land inside the tree, between existing keys, where the rightmost-leaf finger does not apply, and each put still descends from the root: about 70% of the replayed put time is that descent. A prototype of a finger that serves any leaf, in ZeroDB (draft ADR-0053, not merged, needs approval), brings "waiting for database writes" in the update case from 1.81 s to 1.13–1.21 s and the batch from 8.7–8.9 s to 7.4–7.8 s, with the same answers, measured the same way through a local `[patch]` against ZeroDB `462d66f`. LIRA does not use it.
- Each merge starts one thread per bucket, so as many threads as rayon has, next to the rayon pool, and one thread interleaves their output. Without the batched frames, the interleaving thread spends its time in the BBQueue grant of each entry (see the result). With them, ordered writes are faster on the 32-vCPU server; the time of each merge step with the batched frames was not broken down.
- Replacing the lock taken by `flume`'s `len` on every frame with an atomic flag was tried and dropped: no measurable change (indexing 10.76 s against 10.90 s, minimum of three runs), likely because each merge now sends its frames from one thread.
- Not measured yet: document updates and deletions on a server, and the time of each merge step with the batched frames.

## 16. Index batches on different indexes at the same time (experimental)

Status: merged on 2026-12-10 ([#51](https://github.com/qdequele/LIRA/pull/51)). Behind `--experimental-max-concurrent-index-batches`, off by default.

### What

- A new launch option, `--experimental-max-concurrent-index-batches <N>` (environment variable `MEILI_EXPERIMENTAL_MAX_CONCURRENT_INDEX_BATCHES`, configuration key `experimental_max_concurrent_index_batches`). It defaults to 1, which keeps the upstream behavior: one batch at a time.
- With N > 1, when the scheduler builds a batch of document or settings operations on one index, it adds up to N - 1 more such batches, each on a different index. Every other kind of batch runs alone. A task never overtakes an earlier task that is not a single-index document or settings operation, nor an earlier task on its own index.
- Each batch runs on its own thread with its own write transaction on its index. The batches share the indexing thread pool and split `--max-indexing-memory` between them. Their results are written to the task queue one after the other, once all of them have finished. A batch that fails or panics marks only its own tasks as failed.
- `GET /batches` and `GET /tasks` show every running batch, each with its own progress. A task cancelation stops every running batch, and the batches that were not canceled are retried.
- Only `crates/index-scheduler` and the option plumbing in `crates/meilisearch` change. The task queue format does not change.

### Why

The scheduler runs one batch at a time. When several indexes receive documents at once, each waits for the others, and the indexing threads sit idle during the serial steps of a batch (the database writer, the merges).

### Result

Measured on 2026-12-09 on a 12-core Apple M6 Mac (32 GiB) that was running other work (load average 6 to 19). Release build of commit `fa60bc8`, default settings, empty database. Method: an index receives the first 40,000 TREC-COVID documents so that the scheduler is busy, then TREC-COVID from IRBench (171,331 documents, 218 MB) is sent to two other indexes at the same time. The time is from the start of the first of the two batches to the end of the last. N=1 and N=2 runs were alternated.

| | N=1 | N=2 | Change | Runs each |
|---|---|---|---|---|
| Default indexing threads (6) | 28.7, 30.8, 31.2, 32.5 s (median 31.0 s) | 23.9, 24.8, 27.1, 32.5 s (median 26.0 s) | -16% | 4 |
| 12 indexing threads | 34.1 s | 22.8 s | -33% | 1 |

- With N=2 the two batches start together; each takes 24 to 33 s, against 14 to 18 s alone. "extracting words" goes from 6.5 to 9 s alone to 6.5 to 13 s together, and "merging word proximity" from 2.3 to 3.3 s to 2.9 to 5.4 s.
- Peak resident memory, sampled every 0.2 s: 3.6 to 4.1 GiB with N=1, 3.3 to 4.9 GiB with N=2; 5.0 and 5.1 GiB with 12 threads.
- Both indexes hold 171,331 documents in every run, and the top 10 hits of 6 queries are the same on both indexes and in all runs.
- index-scheduler: 7 new tests (two indexes together, the default of one batch per tick, a barrier task, an earlier task on the same index, a failing and a panicking batch, cancelation); the existing snapshots do not change.

Measured on 2026-12-11 on an AWS `c8gd.8xlarge` (32 vCPU, 64 GiB, 16 indexing threads) that ran nothing else, one binary of `main` at `a1cbb76`, three alternated rounds; method in entry 13. TREC-COVID (171,331 documents) is sent to four empty indexes at the same time; the time goes from the first request to the end of the last task. "Three options" are the parallel cache freeze, the word pair ids and the ordered index writes (entries 13 to 15). Each cell gives the three runs and their median.

| | Time | Change of the median | Peak resident memory |
|---|---|---|---|
| N=1, no option | 91.0, 92.7, 99.8 s (92.7 s) | | 10.3 GB |
| N=4 | 68.9, 69.2, 75.3 s (69.2 s) | -25% | 14.2 GB |
| N=1, three options | 55.3, 56.3, 56.7 s (56.3 s) | -39% | 7.7 GB |
| N=4, three options | 35.9, 36.8, 47.1 s (36.8 s) | -60% | 15.8 GB |

- No task failed, and every index holds its documents. Search answers were not compared in these runs.
- The second round of "N=4, three options" took 47.1 s against 35.9 and 36.8 s for the others; the cause was not looked for.

### Limits

- A tick waits for its slowest batch: no new batch starts when one finishes early. The `finishedAt` of every batch of a tick is the end of the tick.
- A cancelation stops every running batch, not only the one that holds the canceled tasks.
- Settings batches that reindex do not split the memory budget. Each batch keeps its own floor of 50 MiB of writer buffer per thread, so two batches use twice that floor.
- The ordering rule is stricter than needed: any earlier task that is not a single-index document or settings operation stops the search for more batches.
- An index evicted from the index cache while a concurrent batch uses it was not tested.
- The laptop runs vary by up to 9 s. The server measurement is one dataset, four indexes of the same size and N=4 only.

## 17. Indexing threads chosen from the search load (experimental)

Status: not merged. Behind `--experimental-adaptive-indexing-threads`, off by default.

### What

- A new launch option, `--experimental-adaptive-indexing-threads` (environment variable `MEILI_EXPERIMENTAL_ADAPTIVE_INDEXING_THREADS`, configuration key `experimental_adaptive_indexing_threads`). With the option off, the search queue records nothing and every batch uses the indexing thread pool built at startup, as in Meilisearch v1.60.0.
- With the option on, the search queue records the number of search requests in the instance (running and waiting) every time it changes, in a `SearchLoad` (`crates/milli/src/search_load.rs`). It keeps the peak of each of the last 60 seconds; a level holds until the next change.
- At its start, each indexing batch (documents, settings, document edition and deletion, dynamic search rules, removal of shards) takes `threads = clamp(cap - 2 * peak - 1, max(1, cap / 4), cap)` threads, where `cap` is `--max-indexing-threads` when it is set and the number of logical cores otherwise, and `peak` is the search peak of the last 60 seconds: two threads per search request in the window, and one for the database writer. With no search in the window, the batch takes `cap` threads. A first rule, `cap - peak - 1`, left one thread per search request: measured on 2026-12-11 with the method of the Result section and 8 search clients, it chose 23 threads, and searches lost 20% of their throughput (3,211 searches/s against 4,020 with 16 threads; p99 8.7 against 7.2 ms).
- A rayon pool cannot be resized, so the batch gets a pool of that size. The last pool built is kept: a batch that chooses the same size reuses it, so batches processed at the same time (`--experimental-max-concurrent-index-batches`) share one pool. A replaced pool stops when the last batch that uses it ends. The whole batch, its settings update included, runs on the pool it took at its start. A debug log, target `indexing::threads`, gives the threads and the search peak of each batch.
- The pool built at startup (half the cores by default) is still built with the option on: the dump import, the upgrade of the dynamic search rules and the settings applied outside a batch use it.
- Files changed: `crates/milli/src/search_load.rs`, `crates/milli/src/update/indexer_config.rs`, `crates/index-scheduler/src/scheduler/process_batch.rs`, `process_index_operation.rs`, `process_upgrade.rs`, `enterprise_edition/network.rs`, `crates/meilisearch/src/search_queue.rs`, `main.rs`, and the option in `option.rs` and the analytics.

### Why

The indexing thread pool has half the cores by default, so that searches find free cores during an import. When nobody searches, the other half stays idle. Measured on 2026-12-11 on an AWS `c8gd.8xlarge` (32 vCPU), with the three other indexing options on (entries 13 to 15), 32 indexing threads instead of 16 shortened the TREC-COVID import from 9.0 to 7.1 s and the import of 1,000,000 hackernews documents from 30.2 to 28.0 s (best of two runs).

### Result

Measured on 2026-12-11 on an AWS `c8gd.8xlarge` (32 vCPU, 64 GiB). Each run imports the 1,000,000 hackernews documents (ten requests of 100,000) into one index while closed-loop clients search a second index, TREC-COVID (171,331 documents), with its 100 queries. `--experimental-parallel-cache-freeze` and `--experimental-word-pair-ids` are on in every run. The import time runs from the first document request to the end of the last task; the search figures cover the requests sent during the import. Medians of three alternated runs. t16 is the default (16 threads on 32 vCPU), t32 is `--max-indexing-threads 32`. The indexing threads were counted every half second. Every import indexed the 1,000,000 documents and no search request failed. Without an import, 8 clients get 4,260 searches/s, p50 1.5 ms and p99 7.1 ms.

| Search load | Configuration | Indexing threads | Import | Searches/s | Search p99 / p99.9 | Peak RSS |
|---|---|---|---|---|---|---|
| None | t16 | 16 | 38.3 s | | | 10.5 GB |
| None | t32 | 32 | 36.0 s | | | 12.9 GB |
| None | adaptive | 32 | 35.9 s | | | 12.9 GB |
| 2 clients | t16 | 16 | 38.1 s | 1,089 | 7.1 / 7.4 ms | 10.6 GB |
| 2 clients | t32 | 32 | 36.2 s | 899 | 8.2 / 14.6 ms | 13.2 GB |
| 2 clients | adaptive | 27 | 35.5 s | 1,031 | 7.2 / 7.9 ms | 12.3 GB |
| 8 clients | t16 | 16 | 38.5 s | 4,076 | 7.2 / 7.6 ms | 10.7 GB |
| 8 clients | t32 | 32 | 37.2 s | 3,216 | 9.9 / 16.6 ms | 13.3 GB |
| 8 clients | adaptive | 15 | 39.1 s | 4,099 | 7.2 / 7.6 ms | 10.2 GB |

A burst of 32 clients for 15 s, starting 5 s into the import after a minute without searches (search p99 and maximum during the import):

| Configuration | Indexing threads | Import | Searches/s | Search p99 / max | Peak RSS |
|---|---|---|---|---|---|
| t16 | 16 | 38.4 s | 3,416 | 22 / 37 ms | 10.8 GB |
| t32 | 32 | 37.1 s | 2,657 | 37 / 203 ms | 13.4 GB |
| adaptive | 32 | 37.2 s | 2,751 | 36 / 191 ms | 13.4 GB |

The rows without searches and the burst were measured with the first rule; with no search in the last minute, both rules give `cap`, so they apply to the current rule.

- Without searches, the import is 6% shorter than with the default, for 2.4 GB more peak memory.
- With 2 search clients, the import is 7% shorter than with the default, and searches lose 5% of their throughput (17% with 32 threads); their p99 does not move.
- With 8 search clients, searches lose nothing, and the import is 1.6% longer than with the default: 15 threads instead of 16.
- During a burst that starts in a batch, the batch already holds every core: adaptive behaves like t32.
- In each 2-client adaptive run, one half-second sample at the start of the import counted 44 to 49 threads: the pool of the setup indexing was stopping while the new pool started. Every other sample counted 27.

### Limits

- The decision is taken at the start of a batch: a burst of searches that arrives during a batch competes with it for the cores until the batch ends.
- The signal counts requests, not their CPU cost: a cheap search and an expensive one count the same, and a request waiting in the queue counts as one.
- The window (60 s), the margin (two threads per search request and one for the database writer) and the floor (a quarter of `cap`) are fixed.
- The pool built at startup stays alive with the option on, with its idle threads.
- With `--experimental-max-concurrent-index-batches`, a batch that starts while another runs and chooses a different size gets its own pool: until the first batch ends, the two pools together can hold more threads than `cap`.

## 18. Word caches keyed on word numbers, behind `--experimental-numeric-cache-keys`

Status: merged on 2026-12-13 ([#57](https://github.com/qdequele/LIRA/pull/57)). Off by default.

### What

- A document import gathers the docids of every word in per-thread caches (`BalancedCaches`), one hash map per bucket, before merging them across threads and writing them. The keys of these maps are byte strings: the word, the word followed by a field id or a position, or a proximity byte and two words.
- With `--experimental-numeric-cache-keys` (or `MEILI_EXPERIMENTAL_NUMERIC_CACHE_KEYS`), each extraction thread gives a `u32` number to each distinct word it sees (`WordInterner`, in `extract/numeric_keys.rs`). The caches of the word, exact word, word field id, word position and word pair proximity databases are keyed on a fixed-size key of two numbers and a `u16` (`NumericKey`), hashed with FxHash.
- The bytes of a key are rendered from the thread's words in two places only: when an entry spills to the grenad sorters, and when the caches of all threads are merged. The merge orders the keys of each range by their exact byte order without rendering them (`cmp_keys`). The bucket of a key is computed from the hashes of its words, so a key lands in the same bucket on every thread.
- The word pairs use the thread's word numbers, so the option includes what `--experimental-word-pair-ids` does.
- The settings path, the `fid_word_count` cache and the old path are unchanged. The option goes through `IndexerOpts`, `StaticIndexerConfig` and `GrenadParameters`. The database format does not change.

### Why

On the old path every token copies its word into the cache key buffer, hashes the whole string, and compares strings in the map. Word pairs build a key of two words for each pair in the window. A fixed-size key hashes and compares in a few instructions, and each thread stores the bytes of a word once.

### Result

Measured on 2026-12-13 on a MacBook (12 cores, 32 GiB) that was also running other sessions, with a load average of 5.1 to 10.6. This is local and indicative only. One release binary of the branch, the option off and on, alternated. TREC-COVID from IRBench (171,331 documents), one request, empty index, default settings, 6 indexing threads. Peak memory is the footprint that `/usr/bin/time -l` reports. Each cell gives the range and the median.

| Baseline | Indexing memory | Runs | Option | Batch | Extracting words | Waiting for database writes | Peak footprint |
|---|---|---|---|---|---|---|---|
| Old path | Default | 4 | off | 14.28–14.59 s (14.48) | 6.29–6.67 s (6.51) | 3.09–3.13 s | 3,344–3,352 MB |
| Old path | Default | 4 | on | 13.07–13.24 s (13.18) | 5.27–5.43 s (5.37) | 2.74–2.83 s | 3,402–3,430 MB |
| Old path | `--max-indexing-memory 2GiB` (caches spill) | 3 | off | 15.11–15.33 s (15.31) | 6.32–6.58 s (6.44) | 2.80–3.01 s | 2,493–2,499 MB |
| Old path | `--max-indexing-memory 2GiB` | 3 | on | 14.01–14.11 s (14.04) | 5.43–5.66 s (5.57) | 2.60–2.71 s | 2,522–2,527 MB |
| `--experimental-word-pair-ids` | Default | 4 | off | 13.69–14.30 s (13.86) | 5.72–5.79 s (5.77) | 3.07–3.55 s | 3,341–3,349 MB |
| `--experimental-word-pair-ids` | Default | 4 | on | 12.86–13.32 s (13.16) | 5.30–5.49 s (5.40) | 2.67–2.78 s | 3,408–3,418 MB |

- Against the old path, "extracting words" is 14% to 18% shorter and the batch 8% to 9% shorter. Against `--experimental-word-pair-ids` alone, which this option includes, "extracting words" is 6% shorter and the batch 5% shorter. The ranges do not overlap in any of the three comparisons.
- "Waiting for database writes" is 0.2 to 0.4 s shorter. "Merging word caches" (1.49 to 1.54 s at default memory) and "merging word proximity" (2.43 to 2.55 s) do not get shorter, though the merge now renders the keys.
- The peak footprint is 23 to 86 MB higher with the option on: the word tables of each thread.
- All 171,331 documents are indexed in every run. The answers to the 100 TREC-COVID queries (50 hits, ranking score) are identical in all 22 runs.
- A unit test indexes, updates and deletes documents with the option off and on, with proximity by word and by attribute, and compares every database of the index entry by entry. A cache-level test compares the merged entries of numeric and byte caches with no spill, a full spill and a partial spill.

Measured on 2026-12-13 on an AWS `c8gd.8xlarge` in `eu-west-1` (32 vCPU, Graviton4, local NVMe for the database), default indexing threads (16). One release binary with frame pointers, of commit `de31b8d96`. Three alternated rounds; each configuration ran on a fresh server and database. Hackernews: 1,000,000 documents in ten files of 100,000, enqueued together, after setting `by` filterable and `score` and `time` sortable. TREC-COVID: 171,331 documents in one request. The time runs from the first request to the end of the last task. "Three options" is `--experimental-parallel-cache-freeze`, `--experimental-word-pair-ids` and `--experimental-ordered-index-writes`. Each cell gives the three runs and their median.

| Configuration | Hackernews 1M | TREC-COVID | Peak resident memory, hackernews / TREC-COVID |
|---|---|---|---|
| All options off | 54.8, 54.9, 55.2 s (54.94 s) | 24.8, 24.8, 25.2 s (24.80 s) | 9.4 / 7.4 GB |
| Three options | 30.8, 30.8, 31.0 s (30.77 s) | 10.9, 10.9, 11.1 s (10.85 s) | 9.5 / 7.4 GB |
| Three options and numeric cache keys | 29.6, 29.8, 30.4 s (29.75 s) | 10.2, 10.2, 10.4 s (10.24 s) | 9.8 / 7.4 GB |
| Three options and the writer leaf finger | 27.7, 27.9, 28.1 s (27.92 s) | 9.2, 9.2, 9.2 s (9.21 s) | 9.5 / 7.4 GB |
| All five | 26.9, 27.1, 27.1 s (27.10 s) | 8.6, 8.6, 8.6 s (8.60 s) | 9.8 / 7.3 GB |

- On top of the three options, the numeric cache keys make the import 3.3% shorter on hackernews and 5.6% shorter on TREC-COVID (medians). Together with the writer leaf finger (entry 19), 11.9% and 20.7%. The run ranges do not overlap between any two configurations.
- Peak resident memory is about 0.3 GB higher on hackernews with the numeric cache keys (9.8 against 9.5 GB); it does not change on TREC-COVID.
- No task failed in any run, and the answers to the 100 TREC-COVID queries are identical in all 15 TREC-COVID runs.

### Limits

- The server measurement is one machine type and two imports into an empty index, with the option on top of the three options only.
- Only document imports use the numeric keys. Settings changes keep the byte keys.
- The word numbers are per thread and live for the whole extraction, so a thread's word table grows with the distinct words it sees. It sits in the same allocator as the caches and counts toward their memory limit, but a spill does not free it: on a corpus with many distinct words, the caches spill earlier than on the old path.
- A spill renders the key of every new entry once, which costs the time the old path spent on building the key.
- Document updates and deletions were tested for equality only; their speed was not measured.

## 19. ZeroDB's leaf finger for the database writer, behind `--experimental-writer-leaf-finger`

Status: merged on 2026-12-13 ([#58](https://github.com/qdequele/LIRA/pull/58)). Off by default.

### What

- LIRA pins ZeroDB at `3e1a34b`, the merge of ZeroDB [#203](https://github.com/qdequele/ZeroDB/pull/203) on `main`. It holds `zerodb-typed` and ADR-0053's leaf finger ([#202](https://github.com/qdequele/ZeroDB/pull/202)) with its back-off when puts arrive in no order (#203). The previous pin, `8372b98`, is its ancestor. Outside the finger, the engine changes it brings are page tracing behind `--cfg zerodb_page_trace`, which LIRA does not set.
- With the finger on, a ZeroDB write transaction keeps the path to the leaf of the last put of each database. A put whose key falls in that leaf, checked against the separators on the path, goes there without descending from the root. The finger served only the rightmost leaf before ADR-0053; it now serves any leaf, so keys that land inside the tree, as in an update, can skip the descent too.
- Behind an experimental launch option, off by default: `--experimental-writer-leaf-finger` (environment variable `MEILI_EXPERIMENTAL_WRITER_LEAF_FINGER`, configuration key `experimental_writer_leaf_finger`). It goes through `IndexerOpts`, `StaticIndexerConfig` and `GrenadParameters` to `write_to_db`. It is meant to be used with `--experimental-ordered-index-writes` (entry 15), which sends the keys in order.
- When the writer starts, it turns ZeroDB's sequential writes (`Env::set_sequential_writes`) on for the 18 databases it fills (`Index::set_writer_sequential_writes`), and back off when it returns, on error too. A write transaction reads the setting of a database the first time it touches it, so the finger applies to the databases that the batch's transaction touches from the writer on, until the transaction ends, and to no later transaction. The setting is not stored in the file.
- Ordered index writes no longer turn sequential writes on (entry 15 did, for 11 word and facet databases). On this pin that setting is the any-leaf finger, so leaving it in entry 15's option would have made the two impossible to measure apart.
- Files changed: `Cargo.toml`, `Cargo.lock`, `crates/milli/src/index.rs`, `crates/milli/src/update/new/indexer/write.rs` and `mod.rs`, `crates/milli/src/update/new/merger.rs` (two calls removed), `crates/milli/src/update/indexer_config.rs`, `crates/milli/src/update/helpers/grenad_helpers.rs`, and the option in `crates/meilisearch/src/option.rs`, the analytics, the test server and `config.toml`.

### Why

A 2026-12-11 profile of a 1M-document hackernews import on an AWS `c8gd.8xlarge` found the single database writer thread to be the limit, on one core, with about 30% of its time spent descending the B+tree from the root on each put (`search_path_into`, `leaf_lookup`). Entry 15's Limits records that a prototype of the any-leaf finger lowered "waiting for database writes" in the update case. ZeroDB has since accepted ADR-0053 and merged it.

### Result

Measured on 2026-12-13 on a MacBook (Apple silicon, 12 cores), local and indicative only: other sessions were building and testing on the machine (load average 6 to 13). One release binary of commit `a2d66d4` (this change, before main's entry 18 was merged in), run with the finger off and on, alternated, the order swapped each round, four rounds. TREC-COVID from IRBench (171,331 documents), default settings, one request per file. "Full" imports the whole file into an empty index; "update" adds the even lines to an index of the odd lines and records the second batch. Times are the batch duration and its "waiting for database writes" step from `/batches`. "Ordered" is `--experimental-ordered-index-writes` alone; "all" adds `--experimental-word-pair-ids` and `--experimental-parallel-cache-freeze`. Each cell gives the runs and their median.

| Case | Batch, finger off | Batch, finger on | Waiting for database writes, off | On |
|---|---|---|---|---|
| Ordered, full | 15.95, 17.93, 18.06, 18.39 s (18.00 s) | 16.69, 17.00, 17.76, 18.14 s (17.38 s) | 0.00, 0.95, 1.14, 1.41 s (1.05 s) | 0.00, 0.00, 0.12, 0.14 s (0.06 s) |
| Ordered, update | 10.91, 12.25, 13.50, 15.21 s (12.88 s) | 9.72, 11.72, 12.83, 13.68 s (12.27 s) | 1.35, 1.71, 1.73, 2.05 s (1.72 s) | 1.04, 1.17, 1.24, 1.28 s (1.21 s) |
| All, full | 13.13, 14.30, 16.72, 17.89 s (15.51 s) | 10.66, 13.20, 14.22, 17.07 s (13.71 s) | 0.00, 1.31, 1.47, 1.54 s (1.39 s) | 0.00, 0.00, 0.00, 0.18 s (0.00 s) |
| All, update | 8.63, 10.54, 11.17, 11.20 s (10.85 s) | 9.07, 9.34, 10.78, 12.25 s (10.06 s) | 0.82, 1.66, 1.78, 1.94 s (1.72 s) | 1.09, 1.29, 1.43, 2.88 s (1.36 s) |

- The wait for the writer drops in every case: to about zero for the full imports, by 0.4 to 0.5 s (median) for the updates. The batch medians are 0.6 to 1.8 s lower with the finger, but the runs overlap: on this loaded machine the batch times are not conclusive.
- The first "ordered, full, off" run failed on a client timeout before the import started (cause not looked for); it was run again after the four rounds, followed by one more "on" run, 13.67 s with no wait, not in the table.
- Peak memory footprint (`/usr/bin/time -l`, whole server): 3,232–3,251 MB for every full import and 2,920–2,978 MB for every update, finger off or on.
- Every import holds 171,331 documents. A new test (`writer_leaf_finger_stores_the_same_entries`) indexes the same documents, then an update of half of them, with the finger off and on, with ordered writes on and off, on four threads, and finds every entry of the 21 databases that the writer and the post-processing fill identical. The main database's timestamps and documents stats are left out: the stats are computed from the page count of the documents tree, which already varies from run to run with the finger off, because the extraction threads send the documents in a varying order.
- milli and index-scheduler tests, the integration `documents::` and `search::` tests, fmt and clippy on both editions pass.

Measured on 2026-12-13 on an AWS `c8gd.8xlarge` in `eu-west-1` (32 vCPU, Graviton4, local NVMe for the database), default indexing threads (16). One release binary with frame pointers, of commit `de31b8d96`. Three alternated rounds; each configuration ran on a fresh server and database. Hackernews: 1,000,000 documents in ten files of 100,000, enqueued together, after setting `by` filterable and `score` and `time` sortable. TREC-COVID: 171,331 documents in one request. The time runs from the first request to the end of the last task. "Three options" is `--experimental-parallel-cache-freeze`, `--experimental-word-pair-ids` and `--experimental-ordered-index-writes`. Each cell gives the three runs and their median.

| Configuration | Hackernews 1M | TREC-COVID | Peak resident memory, hackernews / TREC-COVID |
|---|---|---|---|
| All options off | 54.8, 54.9, 55.2 s (54.94 s) | 24.8, 24.8, 25.2 s (24.80 s) | 9.4 / 7.4 GB |
| Three options | 30.8, 30.8, 31.0 s (30.77 s) | 10.9, 10.9, 11.1 s (10.85 s) | 9.5 / 7.4 GB |
| Three options and numeric cache keys | 29.6, 29.8, 30.4 s (29.75 s) | 10.2, 10.2, 10.4 s (10.24 s) | 9.8 / 7.4 GB |
| Three options and the writer leaf finger | 27.7, 27.9, 28.1 s (27.92 s) | 9.2, 9.2, 9.2 s (9.21 s) | 9.5 / 7.4 GB |
| All five | 26.9, 27.1, 27.1 s (27.10 s) | 8.6, 8.6, 8.6 s (8.60 s) | 9.8 / 7.3 GB |

- **On the server the finger shortens the import:** on top of the three options, by 9.3% on hackernews and 15.1% on TREC-COVID (medians). With the numeric cache keys as well (all five), by 11.9% and 20.7%. All five against all options off: 51% shorter on hackernews, 65% on TREC-COVID. The run ranges do not overlap between any two configurations.
- Peak resident memory does not change with the finger (9.5 GB on hackernews, 7.4 GB on TREC-COVID).
- Steps of one hackernews round (round 1), three options against all five, totals from the batch progress traces: "merging word proximity" 10.01 → 8.24 s, "extracting words" 8.09 → 7.14 s, "merging word caches" 4.11 → 3.86 s, "waiting for database writes" 1.82 → 1.07 s, "post processing words" 2.47 → 2.50 s, "finalizing" 2.02 → 2.19 s. This round mixes the effects of the two options.
- No task failed in any run, and the answers to the 100 TREC-COVID queries are identical in all 15 TREC-COVID runs.

### Limits

- The server measurement covers two imports into an empty index, with the finger on top of the three options only. Not measured yet: document updates on the server, where the any-leaf finger was meant to help most, and the finger without ordered writes.
- With ordered writes alone, entry 15's measurements had the rightmost-leaf finger on; they now have no finger. The two pins were not compared on the same machine and load.
- The finger also covers the databases whose keys ordered writes do not sort (documents, external document ids, the per-document facet values). Where their puts arrive in no order, ZeroDB's back-off bounds its cost; this was not measured apart.
- A database that the batch's transaction touched before the writer started keeps the finger off for that batch.

## 20. Fields filtered only for equality keep only what equality needs, behind two options

Status: merged on 2026-12-13 ([#60](https://github.com/qdequele/LIRA/pull/60)). Off by default.

### What

A field whose filterable rule is `filter: {equality: true, comparison: false}`, with no facet search, not sortable, not in an `:asc`/`:desc` ranking rule, not the distinct attribute and not a geo field, is filtered with `=`, `!=`, `IN`, `NOT`, `EXISTS`, `IS NULL` and `IS EMPTY` only. These filters read level 0 of `facet_id_f64_docids` / `facet_id_string_docids` and the `exists`, `null` and `empty` bitmaps, nothing else. Two experimental launch options, one per structure:

- `--experimental-equality-only-number-levels` (`MEILI_EXPERIMENTAL_EQUALITY_ONLY_NUMBER_LEVELS`, `experimental_equality_only_number_levels`): such a number field gets no facet levels above level 0, as string fields already do in Meilisearch. Levels left by an earlier indexing are removed at its next indexing. A field that comes to need levels (made comparable or sortable) with only level 0 in the database gets its levels built in bulk; Meilisearch did not rebuild them on that settings change for strings, and with this option it does for numbers and strings.
- `--experimental-equality-only-facet-values` (`MEILI_EXPERIMENTAL_EQUALITY_ONLY_FACET_VALUES`, `experimental_equality_only_facet_values`): such a field keeps no per-document facet values (`field_id_docid_facet_f64s` and `field_id_docid_facet_strings`). The mode is decided when an indexing batch starts on an index with no document, and stored in the index (`equality-only-facet-values` in the main database): an index keeps the mode it was filled with when the option changes, so its databases stay consistent. A settings change that makes a field need its values back (distinct attribute, sort, comparison, facet search) extracts them again; one that removes the need deletes them.
- The readers of the per-document values were checked. Deletions and updates do not read them (the indexer extracts the old values from the stored document). Sort, geo and facet search (which reads the original strings) only run on fields that keep them. Two readers remain, and both read the facet bitmaps and the documents for these fields instead of refusing the request, so the API does not change:
  - **Facet distribution** (`facets`): these fields always take the path that walks the facet bitmaps, which Meilisearch already takes above 3,000 candidates. The original spelling of a string (the bitmaps hold it lowercased and NFKD-normalized) is read from one document that holds the value, instead of from `field_id_docid_facet_strings`. Refusing the distribution for these fields would have been an API change, and returning the normalized strings would have lost the spelling.
  - **Search-time `distinct`** on such a field, which Meilisearch allows on any filterable field: the values of the document are read from the document and their level-0 bitmaps excluded.
- The `exists` bitmap is kept: `EXISTS` is allowed as soon as a field is filterable, with no feature of its own to turn off, and `!=` / `NOT` do not read it (they subtract from all documents). It weighs 0.08 MB on WANDS.
- Files: `crates/milli/src/update/new/extract/faceted/extract_facets.rs`, `update/new/indexer/mod.rs` and `post_processing/mod.rs`, `update/settings.rs`, `fields_ids_map/metadata.rs` (`require_facet_docid_values`), `index.rs`, `search/facet/facet_distribution.rs` and `mod.rs` (`facet_values_from_document`), `search/new/distinct.rs`, the options in `meilisearch/src/option.rs`, the analytics, the test server and `config.toml`. Tests in `search/facet/equality_only_tests.rs`. No migration: an index without the stored key is in Meilisearch's mode.

### Why

On a catalog filtered by attributes, the per-document facet values are the largest database of the index, though equality filters never read them. On WANDS with six equality-only fields, `field_id_docid_facet_strings` was 325 MB of a 643 MB index: one entry per (field, document, value), with the original string as the value.

### Result

Measured on 2026-12-13 on a MacBook (Apple silicon, 12 cores, 32 GiB) that other sessions were loading (load average 13 to 28): local and indicative only. One release binary of this branch. WANDS from IRBench (42,994 products, 104 MB of NDJSON), one request into an empty index, `searchableAttributes: [name, description]`, `product_class`, `category`, `features`, `rating_count`, `average_rating`, `review_count` filterable with `{equality: true, comparison: false}` and no facet search, `maxTotalHits` 50,000. Database sizes from `zerodb-tools stat` (pages × 4 KiB).

| Database | Options off | Number levels | Facet values | Both |
|---|---|---|---|---|
| Whole index | 643.15 MB | 635.09 MB | 311.14 MB | 310.22 MB |
| `field_id_docid_facet_strings` | 325.28 MB (2,629,883 entries) | 319.18 MB | 0 | 0 |
| `field_id_docid_facet_f64s` | 6.12 MB (100,626 entries) | 6.28 MB | 0 | 0 |
| `facet_id_f64_docids` | 1.09 MB (6,902 entries) | 0.52 MB (5,180) | 1.09 MB | 0.53 MB (5,180) |
| `facet_id_string_docids` | 18.07 MB | 18.12 MB | 18.28 MB | 18.18 MB |
| `facet_id_exists_docids` | 0.08 MB | 0.08 MB | 0.08 MB | 0.08 MB |

- **The index is 52% smaller with `--experimental-equality-only-facet-values`** (643 → 311 MB). The number levels save 0.57 MB of the number facet database (−52% of it), which is small on WANDS: its three number fields have few distinct values. The other databases are within ±1.5% from run to run.
- **Import, 5 alternated rounds per configuration** (batch steps from `/batches`, medians): "extracting facets" 0.667 s off, 0.706 s with the number levels, 0.322 s with the facet values, 0.381 s with both; "finalizing" (the commit) 0.481, 0.396, 0.233, 0.277 s; "waiting for database writes" 0.537, 0.474, 0.411, 0.421 s. Facet post-processing stays under 30 ms in every configuration. The whole batch (medians 3.51, 4.00, 3.35, 3.00 s; minimums 3.12, 3.27, 2.61, 2.57 s) varied too much with the load to conclude, as did the "extracting words" step, which no option touches (0.74 to 1.01 s).
- **Search latency**, client side over keep-alive HTTP, 50 or 100 requests after 5 warm-ups, four rounds per configuration (one in a row, three alternated); each cell is the lowest of the four medians, in ms.

| Request | Off | Number levels | Facet values | Both |
|---|---|---|---|---|
| 16 filters (`=`, `!=`, `IN`, `NOT`, `AND`, `EXISTS` on strings and numbers, `q` empty and `bed`), range of the cells | 0.87–2.87 | 0.89–3.80 | 0.87–2.86 | 0.91–3.01 |
| Facet distribution of 4 fields, all documents | 0.37 | 0.32 | 0.64 | 0.63 |
| Same, `q=bed` | 0.73 | 0.53 | 0.88 | 0.87 |
| Same, `q=chair` | 0.58 | 0.48 | 0.74 | 0.75 |
| Same, `filter: product_class = "Beds"` (1,261 candidates) | 2.37 | 2.08 | 0.69 | 0.75 |
| Facet distribution sorted by count, all documents / `q=bed` / filter / `q=chair` | 0.63 / 0.81 / 0.94 / 0.67 | 0.73 / 0.93 / 1.07 / 0.76 | 0.87 / 1.10 / 0.99 / 1.00 | 0.89 / 1.09 / 0.85 / 1.01 |
| Search-time `distinct` on `product_class`, `q=chair` / `q=rug` | 1.29 / 0.92 | 1.24 / 0.91 | 1.50 / 1.08 | 1.54 / 1.13 |
| Search-time `distinct` on `average_rating`, `q=chair` / `q=rug` | 0.99 / 0.73 | 1.04 / 0.75 | 2.25 / 0.99 | 2.33 / 1.03 |

- Filters are as fast with the options as without: the cells of each filter are within 0.15 ms of each other across off, facet values and both. The higher cells of the number-levels column (up to +1.1 ms on string filters, which that option does not touch) come from the load.
- With the facet values off, the facet distribution costs 0.15 to 0.3 ms more over many candidates (one document read per string value shown) and is 3× faster over few candidates (the bitmap path instead of reading each candidate's values). A search-time `distinct` on such a field costs up to 1.3 ms more on 100 hits: it reads each document.
- **Same answers.** In every round, the 16 filters return the same documents and totals in all four configurations, and so do the `distinct` searches. Facet distributions with `maxValuesPerFacet` raised to 100,000, in both orders, give the same counts for every value of the six fields. The order differs on the number fields only: sorted by count, ties are broken in another order without levels; sorted by name over 3,000 candidates or fewer, the numbers come in numeric order (the bitmap path, as above 3,000 candidates in Meilisearch) instead of string order ("1018" before "2"). With the default `maxValuesPerFacet` of 100, this changes which 100 of `review_count`'s 2,311 values are shown in two of the eight distribution requests.
- Three unit tests compare an index with the options off and on: filters (`=`, `!=`, `IN`, `NOT`, `EXISTS`, `IS NULL`, `IS EMPTY`, on strings, numbers, booleans and nested fields), distributions in three orders over none, few and all candidates, and search-time distinct, after an import, after updates and deletions, and after settings changes that make fields comparable or distinct and back; they snapshot the per-document values and levels of each field. A fourth checks that an index keeps its mode when the option changes. milli tests, the `search::`, `settings::` and `documents::` integration tests, fmt and clippy on both editions pass.

### Limits

- The facet values option applies to an index only when a batch starts with no document in it. An existing index must be emptied or rebuilt to switch, and an index filled with the option keeps it after the option is turned off.
- A facet distribution or a search-time `distinct` on such a field reads documents; on an index where these are frequent, the cost above applies to each request. Nothing refuses them or warns.
- The order of number values in a facet distribution can differ from Meilisearch's, as described above.
- A field with `facetSearch: true` keeps its per-document values: the facet search reads the original spelling of each string from `field_id_docid_facet_strings`.
- Only WANDS was measured, on a loaded laptop, with one import. Not measured yet: a dataset with many distinct numbers (where the levels matter), updates and deletions, the settings changes, and the time of a server-side import.

## 21. Documents compressed with a zstd dictionary, behind `--experimental-documents-compression`

Status: merged on 2026-12-13 ([#61](https://github.com/qdequele/LIRA/pull/61)). Off by default.

### What

- With the option on, each index stores the entries of its `documents` database as zstd frames (level 3) compressed with a dictionary of at most 64 KiB, trained on up to 10,000 of its documents (at most 32 MiB). The dictionary is kept in the `main` database under `document-compression-dictionary`. An index with no dictionary stores the obkvs as Meilisearch does, and no index holds both kinds of entries, so the format of an index with the option off is unchanged and needs no migration.
- The dictionary is trained in the write transaction of the first batch that brings the index to 1,000 documents or more, on the obkvs of the documents already stored and then of the batch's insertions and updates, built as the documents extractor builds them (`compress_documents.rs`). Below 1,000 documents the documents stay uncompressed.
- At the start of a batch that runs the indexer (documents or a settings change that reindexes), the indexer brings the index to the format the option asks for, in the batch's transaction: on, it trains a dictionary and compresses every stored document; off, it decompresses them and deletes the dictionary. The converted entries go to a temporary file, then the database is cleared and filled again in document id order. Rewriting them in place left the leaves as many as before and partly empty: 267 MB instead of 91 MB on TREC-COVID.
- Every reader of `documents` decompresses: `Index::document`, `documents`, `iter_documents` and `all_documents` return a `StoredDocument` (an owned or borrowed obkv); `DocumentFromDb` decompresses into the document's bump allocator, so the extractors of updates, deletions and settings changes read the old versions unchanged; search hits, the documents routes, chat, render, dumps, exports and `meilitool` go through these functions. A search request reads the dictionary once (`HitMaker`, the hydration of foreign documents). Snapshots copy the data file, with the dictionary. Decoder dictionaries are prepared once per index and dictionary id; zstd contexts are per thread.
- The index of dynamic search rules is never compressed. Clearing the documents deletes the dictionary.
- Launch option `--experimental-documents-compression` (environment variable `MEILI_EXPERIMENTAL_DOCUMENTS_COMPRESSION`, configuration key `experimental_documents_compression`), through `IndexerOpts`, `StaticIndexerConfig` and `GrenadParameters`.
- milli depends on `zstd` 0.14.5, already in the tree through `include-flate`: no new crate in `Cargo.lock`.
- Upstream Meilisearch had the same idea on an unmerged branch (`document-dictionary-compression-mk2`, around v1.12, for the legacy indexer). It was not ported: the indexer it changed no longer exists. Its ideas kept here: a sample extractor that stops early, the dictionary in `main`, the existing documents compressed when the dictionary is created.

### Why

The `documents` database is the second largest of an index (354 MB of 1,555 MB on TREC-COVID with default settings, 74% of the index with the minimal settings). Documents of one index share their field names and much of their vocabulary, which a dictionary captures where per-document compression cannot.

### Result

Measured on 2026-12-13 on a MacBook (Apple silicon, 12 cores), local and indicative only: other sessions were building and testing on the machine (load average 5.7 to 7.3). One release binary of commit `2eb97a37e`, option off and on, four rounds of each, alternated with the order swapped each round, each on a fresh database. TREC-COVID from IRBench (171,331 documents, 218 MB), default settings, one request. "Update" sends 17,134 documents (every tenth line, title changed) to the imported index. Sizes come from `zerodb-tools stat` after the update. Searches: the 100 TREC-COVID queries, after one warm-up pass, five passes on one keep-alive connection, after a server restart; the hits carry the whole documents. "Export" reads the 171,331 documents through `GET /documents`, 1,000 at a time. Each cell gives the median of the four runs and their range.

| | Off | On |
|---|---|---|
| `documents` database | 363.9 MB (354.5–389.4) | 129.1 MB (113.1–131.5), −65% |
| Index data file (`real_disk_size`) | 1,702.9 MB (1,694.2–1,729.5) | 1,457.4 MB (1,438.7–1,460.1), −14.4% |
| `usedIndexSize` in `/stats` | 1,566.1 MB | 1,332.7 MB, −14.9% |
| Import, batch duration | 15.60 s (15.55–16.28) | 15.91 s (15.86–16.85), +2% |
| Update of 10%, batch duration | 3.20 s (3.17–3.42) | 3.21 s (3.12–3.23) |
| Search, 20 hits, median of 500 requests | 1.26 ms (1.24–1.26) | 1.32 ms (1.27–1.38), +5% |
| Search, 100 hits, median of 500 requests | 2.26 ms (2.19–2.35) | 2.51 ms (2.45–2.58), +11% |
| Search, 100 hits, mean `processingTimeMs` | 2.73 ms | 3.04 ms |
| Export of all documents | 0.68 s (0.64–0.70) | 0.92 s (0.91–0.95) |

- Responses are byte-identical in all eight runs, off and on: the 1,000 search responses of each run (20 and 100 hits, `processingTimeMs` and `requestUid` set aside) and the export of every document.
- In the import, "extracting documents" goes from 0.06 s to 0.57–0.64 s: the sampling pass and the training. The rest of the import overlaps with it; the ranges of the two imports overlap.
- Decompression costs about 3 µs per search hit and 1.4 µs per exported document.
- The size of the compressed database varies from run to run (113 to 132 MB), as the extraction threads sample different documents and the writer receives the documents in a different order. The uncompressed database varies too (354 to 389 MB).
- Switching an existing index, from run "off2": with the option on, a batch of one document took 1.94 s (training, compression of 171,331 documents, rewrite) and left the `documents` database at 91.0 MB; with the option off again, 1.36 s and 283.6 MB. The export is identical before, between and after. Rewritten in id order, the leaves are full: 91 MB compressed and 284 MB uncompressed, against 129 and 364 MB after an import.
- A dump of a compressed index, imported on a server without the option, exports the same documents byte for byte.
- An earlier build that read the dictionary from `main` for each hit cost 17% at 100 hits (2.05 → 2.41 ms); reading it once per request brought it to 11%.
- A milli test (`documents_compression::tests`) indexes 2,000 documents with the option off and on, then replaces 400, updates 100 partially, deletes 200, changes the searchable attributes, switches the option off and on again; after each step it checks with snapshots whether the index is compressed and finds the documents, the word and facet databases identical in both indexes. milli and index-scheduler tests, the integration `documents::`, `search::`, `dumps::`, `snapshot::` and `stats::` tests, fmt and clippy on both editions pass.

### Limits

- An index is converted only by its next batch that runs the indexer: a settings change that does not reindex, or no batch at all, leaves it in its previous format. Reading is correct in both formats.
- `rawDocumentDbSize` and `avgDocumentSize` in `/stats` report the stored, compressed size.
- The dictionary is trained once and never again: an index whose documents change shape keeps a dictionary trained on the old ones. Retraining is not implemented.
- The conversion happens in the batch's write transaction, holding a copy of the converted documents in a temporary file; its time and disk space grow with the number of documents. Not measured on a large index.
- Each extractor that reads the old version of an updated document decompresses it again.
- Not measured yet: memory, a server run, larger documents, other datasets, compression levels other than 3, and the zstd training time apart from the sampling pass.
- Outside this change: an import leaves the leaves of the `documents` database about 78% full, as the documents reach the writer in no order (364 MB against 284 MB once rewritten in id order, uncompressed).

## 22. `proximityPrecision: none` and `wordAttributeIndex: whenNeeded`: an index without proximity or words by attribute

Status: merged on 2026-12-13 ([#62](https://github.com/qdequele/LIRA/pull/62)). Opt-in: the defaults stay `byWord` and `always`.

### What

Two index settings, each alone measurable:

- **`proximityPrecision: none`.** A fourth value: the index builds neither `word_pair_proximity_docids` (`byWord`) nor `docid_word_positions` (`byPosition`, entry 4). Changing to or from `none` builds or clears these databases, through the same settings path as `byPosition`.
  - The `proximity` ranking rule is skipped, as a disabled `wordPosition` skips its rule. It is not refused, so that `rankingRules` can stay the same when the precision changes.
  - A phrase of two words or more is refused with `invalid_search_q` and a message that names the setting. A phrase of one word, or of one word and stop words, is searched as that word. Verifying phrases by reading the candidate documents was not chosen: its cost grows with the number of documents that contain all the words, with no bound, and `byPosition`, which reads a structure made for it, is already 8 to 15 times slower (entry 4). A user who needs phrases without the pair database has `byPosition`; an error is better than results that are silently wrong.
  - Split words ("sunflower" also matched as "sun flower") are not derived: they need the proximity of two words. Concatenated words ("sun flower" also matched as "sunflower") are kept: they read `word_docids` only.
  - Stored with the other values of `ProximityPrecision`, appended at the end of the enum, so the values of existing indexes read as before. No migration.
- **`wordAttributeIndex: "always" | "whenNeeded"`.** With `whenNeeded`, the index builds `word_fid_docids` and `word_prefix_fid_docids` only when one of its settings reads them: the `attribute`, `attributeRank` or `exactness` ranking rule, `proximityPrecision: byAttribute`, or a non-empty `stemming.disableOnAttributes` (`crates/milli/src/word_attribute_index.rs`). `wordPosition`, `typo`, `words`, `sort` and `proximity` with `byWord` or `byPosition` do not read them.
  - A settings change that makes them needed builds them from the documents, then the prefix database from the prefix FST; one that makes them unneeded clears them. The extraction writes the words by attribute only when they are needed, on the document path and on the settings path.
  - `attributesToSearchOn` reads them. Without them it is refused with `invalid_search_attributes_to_search_on` and a message that names the setting, unless it lists all the searchable attributes, or `*`: that is searching all the attributes, and it falls back to no restriction.
  - An index setting rather than a launch option: it stays with the index, two indexes on one server can be compared, and the internal index of the dynamic search rules, which uses `byAttribute`, is not affected.
  - Stored as a key of the main database, absent for `always`; an index without the key reads as `always`, so no migration. `GET /settings` shows it only when it is `whenNeeded`, as LIRA's experimental stemming settings, so the settings of an index that does not use it read as in Meilisearch. Route `/indexes/{index_uid}/settings/word-attribute-index`, error code `invalid_settings_word_attribute_index`.
- `none` alone indexes as `byAttribute` does: neither builds a pair or position database. Its gain is to let `whenNeeded` drop the words by attribute, which `byAttribute` needs.
- Files changed: `crates/milli/src/proximity.rs`, `word_attribute_index.rs` (new), `update/settings.rs`, the word extractors in `update/new/extract/searchable/`, `update/new/indexer/mod.rs` and `post_processing/mod.rs`, the search in `search/new/` (`mod.rs`, `db_cache.rs`, `resolve_query_graph.rs`, `query_term/compute_derivations.rs`), `error.rs`; `meilisearch-types` (settings, error codes), the route and analytics in `meilisearch`, and the settings literals of `dump` and `index-scheduler`.

### Why

The smallest index that LIRA could build for TREC-COVID before this change used `proximityPrecision: byAttribute`, prefix search off, `wordPosition` off, typo tolerance off and facet search off: 481 MB and 3.3 s of indexing on 2026-12-13, against 1,555 MB and 15.0 s with the defaults. Without the documents (357 MB), the largest database left was `word-field-id-docids` (62 MB, more than `word-docids`), kept for `byAttribute`. An index ranked by the words alone reads neither the word pairs nor the words by attribute.

### Result

Measured on 2026-12-13 on a MacBook (Apple silicon, 12 cores), local and indicative only: other sessions were building and testing on the machine (load average 3.6 to 6.6 during the runs). One release binary of this branch. TREC-COVID from IRBench (171,331 documents), sent in one request to an empty index after its settings; one index per database and per run; three alternated rounds. Indexing time is the duration of the document task. Database sizes are pages times 4 KiB from `zerodb-tools stat`. "Minimal" is the setting set of the Why section; every variant except "default" starts from it.

| | Default | Minimal | Minimal, `rankingRules: ["words"]` | Minimal, `none`, `whenNeeded`, `["words"]` | Minimal, `none`, `whenNeeded`, default rules |
|---|---|---|---|---|---|
| Indexing, three runs (median) | 15.16, 15.47, 15.64 s (15.47 s) | 3.56, 3.58, 3.61 s (3.58 s) | 3.56, 3.58, 4.23 s (3.58 s) | 2.80, 2.81, 2.81 s (2.81 s) | 3.48, 3.59, 4.17 s (3.59 s) |
| Index file, median | 1,556.1 MB | 481.8 MB | 481.7 MB | 430.8 MB | 487.9 MB |
| `documents`, three runs | 353 to 355 MB | 354 to 371 MB | 357 to 374 MB | 360 to 391 MB | 357 to 373 MB |
| Everything but `documents` | 1,202 MB | 124.5 MB | 124.2 MB | 61.9 MB | 124.3 MB |
| `word-field-id-docids` | 62.4 MB | 62.5 MB | 62.3 MB | none | 62.3 MB |
| Search, mean, two rounds | 1.16, 1.15 ms | 0.86, 0.89 ms | 0.79, 0.79 ms | 0.34, 0.35 ms | 0.37, 0.43 ms |
| Search, p95, two rounds | 2.55, 2.41 ms | 1.41, 1.44 ms | 1.22, 1.23 ms | 0.45, 0.48 ms | 0.58, 0.65 ms |
| nDCG@10 (100 queries) | 0.3166 | 0.2021 | 0.1895 | 0.1910 | 0.1962 |

- **Against the minimal index ranked by the words, the same ranking without proximity and without the words by attribute** indexes 22% faster (3.58 → 2.81 s), and everything but the documents is half its size (124.2 → 61.9 MB, `word-field-id-docids` gone). The index file is 10.6% smaller at the median (481.7 → 430.8 MB); the size of `documents` varies by up to 37 MB from run to run with the same settings, because the documents reach the writer in no fixed order, and hides part of the gain in a single run.
- Search, 100 queries with 10 hits and only `id` retrieved, measured by the client over local HTTP, one warm-up pass then five passes; `processingTimeMs` rounds to 0 or 1 ms and is not used. With the words rule alone, the mean is 0.79 → 0.34 ms. The only search work that differs between these two indexes is split words, which `byAttribute` computes from the words by attribute and `none` does not compute.
- **Same results where they should be:** with `rankingRules: ["words"]`, the first 100 hits of the 200 responses (100 queries, `matchingStrategy` `last` and `all`), compared between the minimal index and the `none` + `whenNeeded` index: 84 identical; 60 with the same documents and scores, ordered differently inside a score; 56 that differ only by documents the minimal index ranked higher although they lack one of the query words. These are split words: `byAttribute` matches "causes" as "cause s" in any document with "cause" and a token "s" in the same attribute. No response has a document that ranks higher without split words. nDCG@10 is 0.1895 and 0.1910.
- With the default ranking rules, `none` + `whenNeeded` keeps the words by attribute (the `attributeRank` and `exactness` rules read them): same size and indexing time as the minimal index. It ranks without the proximity rule: nDCG@10 0.2021 → 0.1962.
- Settings changes on the `none` + `whenNeeded` index ranked by the words: the default ranking rules build `word-field-id-docids` in 3.74 s, with the 463,079 entries of the minimal index; `["words"]` again clears it in 0.02 s; `proximityPrecision: byWord` builds the word pairs in 18.0 s, and `none` clears them in 0.32 s.
- Tests: milli `search::new::tests::proximity_none` (ranking as without the proximity rule, phrases, split and concatenated words, settings changes to and from `none` against an index built with each precision) and `search::new::tests::word_attribute_index` (which rules and settings build the databases, same results without them through additions, updates and deletions, settings changes that build and clear them, compared entry by entry with an index that always builds them, word prefixes included, and `attributesToSearchOn`). An HTTP integration test covers the settings, the route, the errors and the searches. milli: 336 unit tests and 92 `tests/` pass; meilisearch `tests/integration.rs`: 1,062 pass under nextest; index-scheduler, dump and meilisearch-types pass. Clippy passes on both editions.

### Limits

- **Ranking by the words alone costs relevance on TREC-COVID** (nDCG@10 0.3166 with the default settings, 0.19 with this index). The settings are for uses where the order of the hits matters little, or where the ranking comes from elsewhere (sort, a vector store, a reranker).
- Without proximity, phrases of two words or more are refused and split words are not matched.
- With `whenNeeded`, `attributesToSearchOn` is refused unless it lists all the searchable attributes. A dashboard that restricts searches to one attribute needs `always`.
- `field-id-word-count-docids` (0.8 MB here), read only by the `exactness` rule, is still built.
- Updates, deletions and dumps of these indexes are covered by tests, not measured. One dataset, one machine, and the machine was not idle. Search latency is sequential, not a load test.

## 23. `wordPosition.index: whenNeeded`: word positions only for the rules that read them

Status: merged on 2026-12-14 ([#63](https://github.com/qdequele/LIRA/pull/63)). Opt-in: the default stays `always`.

### What

- **A field `index` in the `wordPosition` setting: `{"enabled": true, "index": "always" | "whenNeeded"}`.** With `whenNeeded`, the index builds `word_position_docids` and `word_prefix_position_docids` only when its ranking rules contain `attribute`, `wordPosition` or `exactness` (`crates/milli/src/word_position_enabled.rs`). These are the only readers of the two databases: the position ranking rule (`search/new/ranking_rule_graph/position`, through `db_cache.rs` and `resolve_query_graph.rs`), which `attribute` and `wordPosition` add, and the exact attribute rule (`search/new/exact_attribute.rs`), which `exactness` adds. `attributeRank`, `attributesToSearchOn`, `stemming.disableOnAttributes`, filters, facets and highlighting do not read them. `enabled: false` still builds nothing, whatever the mode.
  - Searches give the same results with and without the mode: without these rules no search reads the databases, and with them the databases are built.
  - A settings change that makes them needed (a rule added, `enabled` set back to `true`, the mode set to `always`) builds them from the documents, then the prefix database from the prefix FST. One that makes them unneeded clears both, without reading the documents.
  - **A field of `wordPosition` rather than a new value of `wordAttributeIndex`.** One setting per optimization, so that each is measured alone; `wordAttributeIndex: whenNeeded` keeps the meaning measured in entry 22. A field rather than a new top-level setting, because `wordPosition` already governs exactly these two databases: the field reuses its route (`PATCH /indexes/{index_uid}/settings/word-position`) and its error code (`invalid_settings_word_position`).
  - Stored in the `wordPosition` value of the main database, without the field when it is `always`, and read as `always` when the field is absent: no migration. `GET /settings` shows `index` only when it is `whenNeeded`, so the settings of an index that does not use it read as in Meilisearch.
- **Fix: the word prefixes are rebuilt when the positions are.** On a settings change the indexer does not record which words each database changed, and the prefix pass saw no change: setting `wordPosition.enabled` back to `true` built `word_position_docids` again but left `word_prefix_position_docids` empty. The prefix database is now computed from the prefix FST whenever the positions are built by a settings change, as #62 does for the words by attribute.
- Files changed: `crates/milli/src/word_position_enabled.rs`, `update/settings.rs`, the word extractors in `update/new/extract/searchable/`, `update/new/indexer/mod.rs` and `post_processing/mod.rs`; `meilisearch-types` (settings, error message) and the analytics in `meilisearch`.

### Why

`word_position_docids` and `word_prefix_position_docids` are built whenever `wordPosition.enabled` is `true`, its default, even when no ranking rule reads them. On TREC-COVID with the default settings they weigh 115 MB and 84 MB of a 1,555 MB index (measured on 2026-12-13 with `zerodb-tools stat`). An index ranked by `["words", "typo", "proximity", "sort"]`, or by `attributeRank` without `wordPosition`, pays for them without using them.

### Result

Measured on 2026-12-14 on a MacBook (Apple silicon, 12 cores), local and indicative only: other sessions were building and testing on the machine (load average 10 to 32 during the runs). One release binary of this branch. TREC-COVID from IRBench (171,331 documents), sent in one request to an empty index after its settings; one index per database and per run; five alternated rounds. Indexing time is the duration of the document task. Database sizes are pages times 4 KiB from `zerodb-tools stat`. "Without positions" is `rankingRules: ["words", "typo", "proximity", "sort"]`; every other setting is the default.

| | Default rules, `always` | Default rules, `whenNeeded` | Without positions, `always` | Without positions, `whenNeeded` |
|---|---|---|---|---|
| Indexing, five runs (median) | 19.16, 20.10, 21.81, 25.03, 34.55 s (21.81 s) | 15.82, 17.01, 19.22, 19.26, 40.62 s (19.22 s) | 16.71, 16.78, 17.40, 18.28, 20.81 s (17.40 s) | 14.57, 15.89, 16.11, 17.76, 18.04 s (16.11 s) |
| Index file, median | 1,558.9 MB | 1,558.4 MB | 1,560.7 MB | 1,365.5 MB |
| Everything but `documents`, median | 1,201.9 MB | 1,201.2 MB | 1,202.2 MB | 1,003.9 MB |
| `word-position-docids` | 114.0 to 114.7 MB | 114.2 to 114.6 MB | 114.2 to 114.4 MB | none |
| `word-prefix-position-docids` | 83.6 to 83.8 MB | 83.6 to 83.8 MB | 83.6 to 83.8 MB | none |
| Search, mean (p95) | 1.55 ms (3.31 ms) | 2.04 ms (4.68 ms) | 1.23 ms (2.20 ms) | 0.97 ms (1.69 ms) |
| nDCG@10 (100 queries) | 0.3166 | 0.3166 | 0.2845 | 0.2845 |

- **With ranking rules that do not read the positions, the index is 195 MB smaller** (1,560.7 → 1,365.5 MB at the median, −12.5%; everything but the documents 1,202.2 → 1,003.9 MB, −16.5%). Both databases are absent in all five runs.
- **With the default ranking rules nothing changes**: `wordPosition` and `exactness` read the positions, and both modes build the same databases.
- **Indexing time: no conclusion.** Without the positions the median is 17.40 → 16.11 s, faster in four of the five paired rounds; but the two default variants, which do the same work, differ by 12% at the median (21.81 and 19.22 s) and by up to 25 s within a variant. The gain is smaller than the noise of this machine during the runs.
- **Same results:** for each pair, the first 100 hits and their ranking scores of the 200 responses (100 queries, `matchingStrategy` `last` and `all`) are identical: 200 of 200. Search latency, 100 queries with 10 hits and only `id` retrieved, measured by the client over local HTTP, one warm-up pass then five passes: no search reads these databases when they are skipped, so no change is expected; the differences in the table are noise (the two default variants serve the same index and differ by 31%).
- **Adding the rules back** (the default ranking rules on the index without positions in `whenNeeded`) builds the two databases in 8.00, 5.48 and 5.60 s (three copies of the same index), with the entries of the `always` index: 1,011,530 positions and 40,627 prefix positions. Removing them again clears both in 0.026 to 0.028 s. With `always`, these rule changes build nothing: the databases are already there.
- Tests: milli `search::new::tests::word_position_index` (which rules build the databases, `enabled: false`, same results through additions, updates and deletions, settings changes that build and clear them compared entry by entry with an index that always builds them, word prefixes included, `enabled` set back to `true` in both modes, and the stored value). The prefix fix is checked by the last two: with the prefix rebuild removed, both fail with an empty `word_prefix_position_docids`. An HTTP integration test covers the settings, the route, the error and the searches.

### Limits

- The gain is only for indexes whose ranking rules contain none of `attribute`, `wordPosition` and `exactness`. Meilisearch's default rules contain two of them.
- Adding one of these rules back to an index of this kind rebuilds the positions from the documents: a few seconds on TREC-COVID, where `always` costs nothing.
- Indexing time and search latency were not measured on an idle machine. One dataset, one machine. Updates, deletions and dumps of these indexes are covered by tests, not measured.

## 24. Documents written in id order and appended, behind `--experimental-ordered-document-writes`

Status: open ([#65](https://github.com/qdequele/LIRA/pull/65)). Off by default.

### What

- With the option on, the documents pass of the indexer sends the writes of the `documents` and `external-documents-ids` databases in the order of the document changes, and the writer puts each document whose id is greater than every id of the `documents` database with `PutFlags::APPEND`.
- **Order of the changes.** `IndexOperations::into_changes` sorts the changes of existing documents by payload position, as Meilisearch does, then puts the new documents after them, in id order (`set_new_documents_in_id_order`). Without this, two payloads in one batch give runs of new ids that are not ascending.
- **Order of the writes.** `extract_in_order` (`document_changes.rs`) runs the documents extractor on windows of chunks of 100 changes. The chunks of a window are extracted in parallel; each records its writes in a buffer (`DocumentWrites`, `channel.rs`) instead of sending them. The calling thread sends the buffers of a window chunk after chunk, through one BBQueue producer, while the next window is extracted (`rayon::join` runs its first closure on the calling thread). The first window has one chunk per thread; the next ones are sized from the bytes of the previous one, to about 32 MiB of writes, between one and 16 chunks per thread. At most two windows of writes are held in memory.
- **Appends.** The writer reads the last key of `documents` once per transaction and appends every document above it (`DocumentsAppend`, `write.rs`). The others, updates of existing documents, are put as before. A deletion between two appends does not lower the recorded key, which is still above every key.
- Deletions keep their order with the puts: a document deleted then added again in one batch is written in the order of its changes. The vector deletion of a deleted document is sent after the writes of its chunk that come before it.
- The database format is unchanged: no migration. An index built with the option on reads the same with the option off.
- Launch option `--experimental-ordered-document-writes` (environment variable `MEILI_EXPERIMENTAL_ORDERED_DOCUMENT_WRITES`, configuration key `experimental_ordered_document_writes`), through `IndexerOpts`, `StaticIndexerConfig` and `GrenadParameters`. It applies with and without `--experimental-documents-compression` (entry 21).

### Why

An import leaves the leaves of the `documents` database about 78% full (entry 21, Limits). Measured on TREC-COVID on 2026-12-14: rewritten by `zerodb-tools dump` and `load`, which put the keys in ascending order with plain puts, the database stays the same size (355.5 → 353.6 MB); rewritten in id order with `PutFlags::APPEND`, as the conversion of entry 21 does, it is 284 MB. The order alone does not fill the leaves; the append does.

ZeroDB splits a full leaf as LMDB does (SPEC 03 §6.4): when a put lands at the end of a full leaf, an append keeps every entry on the left page and starts the right page with the new key, and a plain put moves the last entry to the new page with the new one. A `documents` leaf holds about five entries (values above 2,030 bytes go to overflow pages), so ascending plain puts leave each leaf one entry short of full, and puts in no order leave it about as full.

The other under-filled databases, from the same measurement (leaves of the database after a TREC-COVID import and a 10% update, against the same database rewritten in key order with plain puts): `word-pair-proximity-docids` 70%, `word-position-docids` 67%, `word-field-id-docids` 69%, `word-docids` 69%, `word-prefix-field-id-docids` 72%, `word-prefix-docids` 79%, `word-prefix-position-docids` 81%, `external-documents-ids` 69%, `field-id-word-count-docids` 73%. The word databases are written in key order by `--experimental-ordered-index-writes` (entry 15), which was off in this measurement. `external-documents-ids` is keyed by external id, in no order that the indexer knows; its gain would be about 1.7 MB here.

### Result

Measured on 2026-12-14 on a MacBook (Apple silicon, 12 cores), local and indicative only: other sessions were building and testing on the machine. One release binary of commit `4221d9456`, four configurations: the option off and on, each without and with `--experimental-documents-compression`. Six alternated rounds, the order reversed every other round, each run on a fresh database. TREC-COVID from IRBench (171,331 documents, 218 MB), default settings, one request; "update" then sends 17,134 documents (every tenth line, title changed). Sizes are pages times 4 KiB from `zerodb-tools stat`. Rounds 1 to 3 ran at a load average of 11 to 64 and give sizes only; the times come from rounds 4 to 6, at a load average of 6.3 to 8.0. Each cell gives the median and the range.

| | Off | On | Compression, off | Compression, on |
|---|---|---|---|---|
| `documents` after the import, 6 runs | 354.4 MB (352.7–375.2) | 283.2 MB in every run, −20% | 123.7 MB (108.2–129.0) | 88.1 MB (87.7–88.9), −29% |
| `documents` leaf pages after the import | 61,245 (60,837–66,267) | 44,118 in every run | 29,777 (26,014–31,076) | 21,232 (21,124–21,424) |
| `documents` after the update | 355.0 MB (353.3–375.7) | 285.1 MB in every run | 123.7 MB (108.2–129.0) | 89.9 MB (89.3–90.3) |
| Index data file after the update, 6 runs | 1,694.8 MB (1,688.4–1,716.0) | 1,623.4 MB (1,623.0–1,624.0), −4.2% | 1,451.3 MB (1,434.1–1,457.3) | 1,414.6 MB (1,413.2–1,415.3), −2.5% |
| Import, batch duration, rounds 4–6 | 15.09 s (14.79–17.75) | 14.94 s (14.73–15.18) | 15.35 s (15.27–15.45) | 15.20 s (15.12–15.39) |
| Update of 10%, batch duration, rounds 4–6 | 3.02 s (2.98–3.09) | 3.02 s (3.00–3.46) | 3.24 s (3.01–3.40) | 3.03 s (3.01–3.20) |
| Peak memory footprint of the server, rounds 4–6 | 3,362 MB (3,354–3,363) | 3,225 MB (3,216–3,226) | 3,206 MB (3,206–3,213) | 3,214 MB (3,214–3,215) |

- The documents exported through `GET /documents` are byte-identical in all 24 runs.
- With the option on, the `documents` database has the same pages in every run: the documents reach the writer in id order whatever the threads do. Off, it varies by 22 MB from run to run (by 21 MB with compression). 44,118 leaves is what the conversion of entry 21 gives when it rewrites the documents in id order with appends (284 MB).
- The update leaves the option's gain in place: the 17,134 replaced documents are put without append and split 268 leaves.
- The overflow pages do not change (24,840 after the import, off and on): 14.5% of the documents are larger than 2,030 bytes and take whole pages of their own.
- Import and update times do not move beyond the noise. "Extracting documents" stays under 0.1 s off and on without compression, and about 0.6 s with it, as in entry 21; "waiting for database writes" stays at 3.0 to 3.4 s. In rounds 1 to 3, under a load average of 31 to 33, two runs with both options took 6.4 and 7.6 s waiting for the writes; the third, at 11, took 3.4 s; rounds 4 to 6 took 3.0 to 3.3 s.
- The peak footprint is lower with the option on, without compression (−137 MB); with compression it does not change. Not explained.
- Two payloads in one batch (the first 85,666 documents and the rest, enqueued while another index imported 50,000 documents; the batch held both tasks), two runs each: `documents` 366.6 and 375.9 MB off, 283.2 MB on, as with one payload; the second index, 50,000 documents in one payload, 105.2 and 106.7 MB off, 82.0 MB on. Same documents off and on.
- A milli test (`indexer::write::tests::ordered_document_writes_store_the_same_entries`) imports 3,000 documents on 4 threads with the option off and on, then deletes 200, adds 400, replaces 300 and updates 100 partially; every database has the same entries in both indexes, and the option leaves 600 `documents` leaves, fewer than without it. `document_operation::tests::new_documents_in_id_order` checks the order of the changes with two payloads. milli (345 unit tests, 92 in `tests/`) and index-scheduler (87) pass; fmt and clippy pass on both editions.

### Limits

- The documents pass of a settings change that reindexes is not ordered: it rewrites existing documents in place, which appends do not help.
- An update of existing documents gains nothing: their keys are below the last key.
- A write too large for the BBQueue goes through the large-entry channel, which the writer can read before the frames already queued: such a document can be written before the documents sent ahead of it, which are then put without append.
- The first window holds one chunk per thread whatever the size of the documents.
- `external-documents-ids` is still about 69% full.
- Values between 2,031 and 4,096 bytes take a whole overflow page each. Packing them, or splitting dense on a plain put at the end of a leaf, is a change to ZeroDB's format or split rule and needs an ADR there; not attempted here.

## 25. Search concurrency and permit handoffs

Measured on 2026-12-18 with `9255c5eec` based on `cd392a58c`. [PR #66](https://github.com/qdequele/LIRA/pull/66) also includes the follow-up changes in sections 27–29.

### What

A search takes a free slot immediately. Only requests that wait for a slot allocate a channel. A short lock protects the slot count and the queue. A freed slot goes to the oldest remaining waiter. Sending permits and waiting for them happen outside the lock. Dropping a permit releases one slot or transfers it to a waiter. Explicit release and cancellation now use this same path. A cancelled waiter leaves the queue, and a failed handoff returns its slot for another attempt.

The running and waiting counts feed the metrics and the adaptive indexer's load tracker. At capacity a new arrival still displaces a random waiter. A queue of size zero rejects excess requests immediately. The configured limits and the check for expired requests when a slot is granted are unchanged.

### Why

With two slots and no waiting room, releasing one permit explicitly on `main` admitted two replacements while the other permit was still live. The explicit method and destructor both sent a completion. Separately, a handoff decremented the running count and direct admission skipped the gauge update. The regression tests check live permits as well as counters. With 32 callers and a barrier in groups of four, the fixed queue peaked at four live permits for a limit of four. All ten queue tests passed in 100 consecutive runs, including cancellation before and after a handoff, overload, expiry and dropping the last permit outside the runtime.

### Result

Results come from paired local runs of locked release builds with Rust 1.100.1. Both changes were present in the branch binary. Client and server shared a 12-core Apple Silicon Mac with 32 GiB of RAM and macOS 27.3. Each pair used fresh processes and databases. The first pair started with `main`, and each following pair reversed the order. Both servers had four indexing threads. Times in the tables are milliseconds, measured at the HTTP client, including JSON decoding. Each cell gives the median of the individual runs' results. A single-search client sent 384 timed requests in the 1- and 24-client tests and 192 in the 72-client test. A multi-search client sent 96 timed requests. One-minute host load samples at process start and when reporting each row ranged from 2.03 to 6.29 for the following table.

`workloads/benchmark_incremental.py` indexed 80,000 titles of 32 words drawn from 512 terms. Each client waited for a response before sending its next request. The 48 warmed queries included phrases, prefixes and multi-word searches. Single searches requested ten hits with scores and every third query requested facets. A multi-search used one slot for 16 queries and returned one hit with a score per query. Ranked hits, scores, estimated totals and requested facet counts matched across binaries.

| Request and clients | Slots | Pairs | p50, main → branch | p95 | p99 | Requests/s |
|---|---:|---:|---:|---:|---:|---:|
| Search, 1 | 48 | 6 | 0.383 → 0.374 | 0.664 → 0.651 | 0.750 → 0.745 | 2,506 → 2,565 |
| Search, 24 | 48 | 6 | 1.939 → 1.897 | 4.715 → 4.726 | 6.358 → 6.440 | 10,616 → 10,738 |
| Search, 72 | 48 | 4 | 5.423 → 5.314 | 15.681 → 15.557 | 21.682 → 21.393 | 10,705 → 10,895 |
| Search, 24 | 12 | 6 | 1.938 → 1.892 | 4.767 → 4.736 | 6.453 → 6.449 | 10,572 → 10,758 |
| 16-query multi-search, 24 | 12 | 6 | 4.74 → 6.19 | 15.24 → 7.18 | 28.62 → 8.08 | 3,637 → 3,811 |
| 16-query multi-search, 72 | 48 | 4 | 18.19 → 14.20 | 30.14 → 46.35 | 39.22 → 62.89 | 3,653 → 3,735 |

At the default 48 slots, single-search p95 was within 2% of the baseline median at 1, 24 and 72 clients. For multi-search with 24 clients and 12 slots, p95 fell in all six pairs and p50 rose in all six. With 72 clients and 48 slots, the direction reversed. The median fell in all four pairs, but p95 rose by 49–64%. The original limiter sometimes exceeded its configured concurrency, so equal limits can produce different actual concurrency.

To isolate the handoff policy, we paired two builds with the same corrected slot count and indexer. Serving waiters in arrival order reduced multi-search p95 relative to random handoffs in all ten pairs. At 24 clients and 12 slots, p95 fell from 11.78 to 7.63 ms while p50 rose from 5.48 to 6.28 ms. At 72 clients and 48 slots, p95 fell from 50.78 to 47.59 ms. Median throughput changed by less than 1% in both comparisons. We kept oldest-first handoff to reduce long waits.

**Changing the concurrency limit.** Two additional experiments used the branch and 72 clients, with either one or 16 queries per request. Each of six rounds used all six values of `--experimental-nb-searches-per-core` in a balanced order. Each setting occupied every position once. After warm-up, each process measured 192 single requests or 96 multi-search requests per client. Times are in milliseconds.

| Per core | Slots | Single p95 | Single p99 | Single req/s | Multi p95 | Multi p99 | Multi req/s |
|---:|---:|---:|---:|---:|---:|---:|---:|
| 1 | 12 | 16.01 | 22.21 | 10,609 | 21.19 | 23.76 | 3,666 |
| 2 | 24 | 15.93 | 22.26 | 10,574 | 29.88 | 38.65 | 3,667 |
| 3 | 36 | 15.92 | 22.02 | 10,509 | 39.64 | 54.83 | 3,643 |
| 4 | 48 | 15.96 | 22.26 | 10,529 | 47.01 | 65.96 | 3,605 |
| 5 | 60 | 15.98 | 21.99 | 10,583 | 55.21 | 77.65 | 3,594 |
| 6 | 72 | 15.93 | 22.27 | 10,546 | 57.43 | 89.28 | 3,563 |

One search per core reduced multi-search p95 by 55% relative to the default four, with similar throughput. At one per core the six p95s ranged from 20.86 to 23.77 ms. At four they ranged from 44.86 to 48.28 ms. Single-search p95 stayed between 15.92 and 16.01 ms across the six settings. One-minute host load samples ranged from 4.27 to 6.33 for single search and 4.41 to 15.84 for multi-search. The default remains four. Workloads with remote calls or different hardware may favor another limit.

In a separate 24-client multi-search run with 12 slots, we sampled the metrics endpoint with 4 ms pauses. The branch reported a peak of 12 running and 12 waiting. It reported a nonempty queue in 141 of 143 samples, compared with 1 of 137 on `main`. These are sampled gauges. The unit test counts live permits independently.

In five synchronized bursts of 48 clients sending 64-query requests, the branch returned HTTP 503 with `too_many_search_requests` for 180 of 240 requests with no waiting room and 160 of 240 with room for four. The branch's sampled running count peaked at 12 in both cases. The original build returned the same number of overload errors but its running gauge stayed at zero throughout the no-wait test. Every success matched the warmed results, the next request succeeded and both gauges returned to zero.

```sh
python3 workloads/benchmark_incremental.py ./main ./candidate --mode search --pairs 6 --cycles 8 --per-core 4
python3 workloads/benchmark_incremental.py ./main ./candidate --mode search --pairs 6 --cycles 8 --per-core 1
python3 workloads/benchmark_incremental.py ./main ./candidate --mode search --pairs 4 --cycles 4 --per-core 4 --clients 72
python3 workloads/benchmark_incremental.py ./main ./candidate --mode search --pairs 6 --cycles 2 --per-core 1 --multi 16
python3 workloads/benchmark_incremental.py ./main ./candidate --mode search --pairs 4 --cycles 2 --per-core 4 --multi 16 --clients 72
```

### Limits

The 12-slot case deliberately lowers the default of four searches per core to one. The multi-search tests exercise queueing under load. They do not predict ordinary single-search latency. A normal handoff takes constant time. Removing a cancelled request or evicting one from a full queue can take time proportional to the queue length. This experiment covers local HTTP requests. It does not measure fairness between tenants, remote calls or vector search. The indexing entry covers reads during writes.

## 26. Reuse unchanged dictionaries during document updates

Measured on 2026-12-18 with `9255c5eec` based on `cd392a58c`. [PR #66](https://github.com/qdequele/LIRA/pull/66) also includes the follow-up changes in sections 27–29.

### What

- Document batches reuse word, stem and prefix dictionaries if no word enters or leaves the vocabulary. The indexer still updates prefix postings when a word moves between documents, exact attributes, fields or positions.
- Both facet merge paths pass along the string values gaining their first or losing their last document. A count change still updates bitmaps and facet levels. Up to 1,000 key changes go directly to the facet search builder. Above that bound, the indexer compares old and new values only in affected fields.
- Changing the spellings under one normalized key updates its list of spellings without rebuilding the field's dictionary. Removing the last spelling deletes the key. Settings changes keep full post-processing. The storage format and API are unchanged.

### Why

Replacing one document used to rebuild the word finite-state transducer (FST) and compare every searchable facet value. For the large existing-word title edit below, the baseline batch traces attributed 49.25 ms to the word FST and 10.72 ms to facet search. Both steps disappeared for this edit. When a single value in the small facet changed beside the large one, facet search took 10.91 → 0.35 ms. A spelling-only change in the large facet took 50.04 → 0.19 ms in that step.

The old facet builder checked for an empty set after encoding it. The JSON representation `[]` is two bytes long, so the dictionary retained obsolete keys. A regression test follows `cafe` and `café` through removal and re-addition, checking the FST and the stored spellings.

### Result

We compared locked release builds of `cd392a58c` and the local branch with both changes, using Rust 1.100.1. The client and server shared a 12-core Apple Silicon Mac with 32 GiB of RAM and macOS 27.3. We used four indexing threads and alternated build order across four pairs. Each fresh process created two indexes, each with 400,000 background documents and four controls. One-minute host load samples ranged from 3.44 to 5.21. Only `title` was searchable. `tag` and `group` were filterable. The large case used 400,000 distinct background titles and tags. The control used 64 of each. Each scenario had one warm-up and 12 measured one-document replacements per process. Cases were shuffled with a fixed seed.

Each time is the median of four per-process medians in milliseconds. Both timers start before the HTTP write. The client polled search with 2 ms pauses until the exact new document, including its revision, appeared. It then polled the task until success. Both measurements include polling delay.

| Change | First correct hit, main → branch | Observed task success, main → branch |
|---|---:|---:|
| Existing-word title, 64-value control | 25.5 → 23.7 | 41.0 → 38.9 |
| Existing-word title, large case | 85.4 → 25.4 | 101.1 → 41.3 |
| Metadata only | 82.3 → 20.8 | 98.2 → 35.7 |
| Move between two existing tags | 83.7 → 22.1 | 99.4 → 37.8 |
| Replace a distinct value in the small facet | 82.6 → 21.9 | 97.9 → 37.7 |
| Change only the spelling of a tag | 123.4 → 21.9 | 138.7 → 37.7 |
| Replace a distinct value in the large facet | 124.3 → 69.9 | 140.2 → 84.2 |
| Introduce a new word | 85.6 → 84.9 | 100.8 → 99.9 |

Time to the first correct hit fell 70.0–70.7% in all four pairs for existing-word title edits in the large case. The large import took 1,505 → 1,495 ms and the control import 657 → 661 ms. Initial import times changed by less than 1% in both comparisons. Replacing a word with a new one still required a dictionary rebuild.

**Larger batches.** Six alternating pairs used identical request bytes for a 400,000-document import, two replacements of every tenth document and a deletion of those same 40,000 documents. First the revisions changed, then the titles rotated among those documents. The client timed each write through observed task success and then ran 128 searches. Hits, scores, estimated totals and requested facet counts matched for every stage.

| Batch | Task success, ms, main → branch | Search p95 after success, ms |
|---|---:|---:|
| Initial import | 1,549.7 → 1,532.7 | 0.320 → 0.309 |
| Update metadata | 178.4 → 113.3 | 0.260 → 0.246 |
| Exchange titles | 274.8 → 217.3 | 0.267 → 0.265 |
| Delete documents | 491.9 → 490.9 | 0.275 → 0.261 |

A separate four-pair comparison isolated the facet change. Both builds reused the word dictionary and used the corrected queue with random handoffs. Passing individual keys to the builder and skipping spelling-only FST rebuilds, compared with scanning each affected field, brought first-hit time from 74.7 to 21.8 ms for a spelling change and from 76.1 to 69.0 ms for a distinct-value change in the large facet. Each process measured eight edits of each kind.

**Movies.** Four alternating pairs used the movies asset and the eight queries from `workloads/search/movies.json` and `workloads/search/filterable-movies.json`. The 31,968 rows contain 31,944 distinct IDs. Each process measured 12 edits of each kind. First correct hits took 34.4 → 22.8 ms for a title change, 31.5 → 19.0 ms for a revision and 31.6 → 18.9 ms for a genre change. Search p95 was 0.84 → 0.82 ms before the edits and 1.08 → 1.32 ms immediately after successful tasks, with 288 queries in each group. All returned hits and estimated totals matched.

**Reading during updates.** Four alternating pairs at each rate used four readers and a writer on one index with 400,000 distinct background titles and two controls. For four seconds, the writer replaced five titles per second using existing words. Readers cycled through 64 exact and prefix queries with a numeric filter and facets. The filter excluded both control documents. Each process checked 3,200 or 12,800 responses against warmed results and separately polled for all 20 updated revisions. The last two columns include delays in starting each scheduled request.

| Reads/s | Hit p50, main → branch | Task p50 | Search p50 | Search p95 | Search p99 | Scheduled p95 | Scheduled p99 |
|---|---:|---:|---:|---:|---:|---:|---:|
| 800 | 92.0 → 30.6 | 107.3 → 46.4 | 0.47 → 0.75 | 0.94 → 1.59 | 1.14 → 1.83 | 2.68 → 2.96 | 3.05 → 3.50 |
| 3,200 | 87.0 → 24.8 | 102.0 → 40.0 | 0.39 → 0.37 | 0.80 → 0.76 | 0.93 → 0.90 | 1.05 → 1.04 | 1.27 → 1.74 |

At 800 reads/s, search p95 rose in all four pairs, with a 0.65 ms difference between the two medians. At 3,200 reads/s the client call itself was slightly faster at p95. Scheduled p99 varied more. It rose from 1.27 to 1.74 ms at 3,200 reads/s, including two branch runs above 2 ms.

A separate four-pair diagnostic at 800 reads/s used `showPerformanceDetails` for 1,600 queries per phase. During existing-word edits, p95 time in the queue fell from 17.3 to 2.7 microseconds while the server's `process` step rose from 0.76 to 1.26 ms. With no writes before that phase, the same step took 1.40 → 1.39 ms. With edits that introduced words it took 0.74 → 0.77 ms.

To check the effect of polling, another four alternating pairs at 800 reads/s deferred all visibility and task checks until each four-second phase ended. Search p95 was 1.73 → 1.76 ms before writes, 0.95 → 1.62 ms during existing-word edits, 1.77 → 1.83 ms after them and 0.94 → 0.96 ms during new-word edits. Both builds were faster during edits than during the read-only phases. The gap for existing-word edits persisted without polling. Its cause is unresolved.

**Correctness.** A separate differential test compared 1,816 search and facet outputs at 94 states against `main`, using default and ordered writes and switching binaries across two restarts. It covered empty indexes, additions, replacements, partial updates, deletions, stemming, localization, spelling collisions, both sides of the facet scan and stored-prefix thresholds and toggling prefix and facet search. All sampled outputs matched. The prefix regression compares all four derived posting tables with recomputation from their sources. A second test compares the facet dictionaries and spelling sets byte for byte with a rebuild after a 600-document change and a single replacement, using both write orders.

```sh
python3 workloads/benchmark_incremental.py ./main ./candidate --mode updates --pairs 4 --rows 400000 --rounds 12
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 4 --read-rate 800
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 4 --read-rate 3200
```

### Limits

New words still require a dictionary rebuild. A change to the set of normalized facet keys still rebuilds the affected field's FST. Old empty entries are not removed retroactively. A merge bucket can copy up to 1,000 changed facet keys before switching to a list of fields. Removing a document from a stored prefix can still require scanning all words with that prefix. The measurements use one Mac. Gains depend on cardinality and on how often batches change the vocabulary and facet keys.

## 27. Search latency during incremental indexing

Measured on 2026-12-18 with `b2c97f169` based on `cd392a58c`. See [PR #66](https://github.com/qdequele/LIRA/pull/66).

### What

- A search can reuse the result of a simple range comparison on the same field and committed transaction. The engine can keep it for the next commit if both facet trees are unchanged and it rechecks the field's comparison permission. The index stores one unmasked bitmap of at most 256 KiB. It applies the caller's candidate mask on every request. Compound filters, errors, shard predicates and write transactions bypass the cache.
- A numeric facet with at most 255 distinct values and at most one value per document can use one byte per document ID. When that exceeds the remaining memory budget, the column uses the minimum number of bits for the values and a missing marker. Counting those values also gives the minimum and maximum before truncation. For a different broad range on a field already validated on the same snapshot, a keyword search can intersect the range with the matching documents before ranking. Vector searches and dynamic rules still receive the filtered set up front.
- Facet columns can cross one commit if both ZeroDB facet tree roots are unchanged. A skipped commit requires a fresh check of the data because ZeroDB can recycle page numbers. After a successful commit the scheduler can refresh one recently used column. Other searches can always fall back to the facet tree without waiting for the refresh.
- For a prefix with at least eight expansions below the lookup cap, a single ordered scan can load neighboring word, field or position postings. Each query still applies its own restrictions. The engine can also reuse typo matches across adjacent commits when the two live word dictionaries are identical. It discards the prefix matches on commit.
- The ranker avoids copying candidate sets and intersecting postings a second time with the same mask. Phrase matches still need that mask. The server skips formatting, federation metadata and detailed timing work when the request and logging settings do not need them.

### Why

In section 26, with 800 reads and five existing-word edits per second, search p95 rose from 0.94 to 1.59 ms even as the edits became searchable sooner. Four new alternating pairs reproduced the increase at 0.88 → 1.27 ms. An initial two-pair profile with performance details enabled showed p95 queue wait falling from 20 to 2 µs. During edits, p95 spent filtering rose from 244 to 263 µs, ranking from 204 to 236 µs and counting facets from 531 to 583 µs. The extra time appeared in search execution even as queue wait fell.

A second profile ran two rounds in opposite order on all three builds at 800 reads/s. For main → first patch → revision, p95 in µs was 15 → 2 → 2 waiting in the queue, 190 → 173 → 5 filtering, 200 → 150 → 44 ranking and 449 → 370 → 26 computing facets. Each measured phase lasted 2.4 seconds. The first patch's overall regression did not reproduce in this instrumented run. Instrumentation has a cost and stage percentiles cannot be added.

### Result

The comparisons in sections 27–29 use **main → previous patch → revision**, in milliseconds unless marked otherwise. The previous patch is the version measured in sections 25 and 26. All three are release builds with identical locked dependencies on one 12-core Apple Silicon Mac with 32 GiB of RAM, four indexing threads and 48 request slots by default. Each process starts with a fresh index. The tables show the median of each run's own p50, p95 and p99. The six-round comparisons cover all six build orders. The shorter ones use the initial orders, starting with the order above and its reverse.

Four loopback clients schedule a total of 800 searches/s. A fifth replaces a document five times per second, alternating between two titles already in the vocabulary. The index has 400,000 distinct background titles and two controls. The 64 queries mix one-, two- and six-character inputs with a `group >= 0` filter, ten hits and ranking scores. Every third query requests facets on the 50 numeric groups. Each reader checks its returned hits, scores, counts and requested facet distribution. The original four-second comparison covers 57,600 reads and 360 replacements across 18 runs.

HTTP time starts at the actual call. Scheduled time also includes client delays. First hit runs from submitting the edit until a search returns the changed document with its new revision. Unsuccessful polls pause for 2 ms.

| Reads at 800/s unless specified | Rounds | HTTP p95 | HTTP p99 | Scheduled p95 | First hit p50 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Original, 4 s | 6 | 0.865 → 1.417 → 0.992 | 1.049 → 1.642 → 1.195 | 1.765 → 2.244 → 1.859 | 87.9 → 28.7 → 23.6 |
| Original, 12 s | 6 | 0.879 → 1.229 → 0.811 | 1.045 → 1.470 → 1.078 | 1.782 → 2.104 → 1.701 | 88.7 → 27.6 → 21.8 |
| Original, 60 s | 2 | 0.972 → 2.892 → 0.413 | 1.142 → 4.514 → 0.644 | 1.856 → 6.810 → 1.357 | 89.0 → 25.9 → 20.0 |
| Rust client, 8 s | 6 | 0.834 → 1.224 → 0.595 | 0.997 → 1.482 → 0.831 | 1.748 → 2.087 → 1.543 | 89.1 → 28.4 → 22.1 |
| Change the numeric facet too | 6 | 1.048 → 1.281 → 0.909 | 1.313 → 1.521 → 1.139 | 1.922 → 2.144 → 1.805 | 90.9 → 27.3 → 23.0 |
| 3,200/s | 6 | 0.938 → 0.815 → 0.236 | 1.195 → 1.052 → 0.320 | 1.118 → 0.984 → 0.459 | 94.9 → 25.0 → 18.9 |
| 3,200/s, Rust | 3 | 0.754 → 0.717 → 0.206 | 0.953 → 0.862 → 0.288 | 0.926 → 0.884 → 0.445 | 90.5 → 24.7 → 18.7 |
| No filter or facets | 3 | 0.470 → 0.786 → 0.769 | 0.584 → 1.099 → 0.954 | 1.413 → 1.657 → 1.679 | 90.5 → 28.2 → 21.4 |
| No filter or facets, Rust | 3 | 0.415 → 0.858 → 0.562 | 0.546 → 1.463 → 0.701 | 1.374 → 1.750 → 1.515 | 90.9 → 31.3 → 21.9 |
| Rotate 23 lower bounds | 3 | 0.782 → 1.282 → 0.843 | 0.955 → 1.689 → 1.181 | 1.689 → 2.104 → 1.725 | 90.1 → 28.4 → 21.5 |
| Rotate bounds, 1,024 queries | 3 | 0.802 → 1.161 → 0.793 | 0.965 → 1.414 → 1.147 | 1.715 → 2.051 → 1.733 | 89.6 → 28.3 → 21.8 |
| Rotate bounds, 1,024 queries, Rust | 3 | 0.914 → 1.363 → 0.937 | 1.117 → 1.649 → 1.106 | 1.798 → 2.198 → 1.800 | 89.1 → 28.8 → 23.7 |
| Two signed tenant rules | 3 | 1.520 → 1.116 → 0.879 | 2.470 → 1.389 → 1.196 | 2.286 → 1.918 → 1.759 | 103.3 → 27.3 → 20.7 |
| Same two rules as direct filters | 3 | 0.896 → 1.199 → 0.918 | 1.046 → 1.422 → 1.223 | 1.767 → 2.029 → 1.826 | 98.9 → 26.7 → 21.4 |
| Signed rules, 3,200/s | 3 | 0.707 → 2.311 → 0.317 | 0.888 → 4.016 → 0.447 | 0.880 → 576.917 → 0.532 | 95.6 → 26.4 → 18.7 |
| Movies | 6 | 1.103 → 1.175 → 1.029 | 1.319 → 1.546 → 1.298 | 1.975 → 2.039 → 1.905 | 35.8 → 23.1 → 21.1 |
| 50,000 documents | 3 | 1.366 → 1.404 → 0.622 | 1.653 → 1.938 → 0.941 | 2.265 → 2.296 → 1.534 | 35.1 → 23.3 → 21.1 |
| 1.1 million documents | 3 | 1.778 → 1.905 → 0.857 | 2.084 → 2.123 → 1.295 | 2.632 → 2.743 → 1.755 | 160.3 → 31.3 → 22.6 |

**800 reads/s.** In the original four-second test, median HTTP time was 0.429 → 0.658 → 0.624 ms. Search p95 improved over the previous patch in 6/6 paired rounds. The median share of requests over 1 ms was 1.30% → 18.67% → 4.66%. The revision still trailed main at p95 in all six short runs, with a 0.127 ms difference between the medians. At 12 seconds it beat main in five of six rounds. With an independent Rust client, the revision beat both earlier builds in all six eight-second runs. At 12 seconds, p99 remained 0.033 ms above main.

**Sustained load.** The 60-second comparison covered 288,000 searches and 1,800 writes across six independent processes in opposite build orders. The median HTTP time was 0.461 → 0.626 → 0.207 ms. In successive ten-second intervals the revision's p95 ranged from 0.283 to 0.524 ms. Median server task duration was 86.08 → 23.07 → 16.55 ms. Main's two p95 measurements were 0.986 and 0.957 ms. The previous patch measured 0.862 and 4.921 ms. The revision measured 0.541 and 0.286 ms. Each version sustained 800 reads/s to the nearest request. The unusually slow second run of the previous patch makes the size of its apparent regression uncertain. The six-round tests give a better estimate of the improvement.

**While an edit was in progress.** In the 60-second test, p95 was 0.991 → 3.164 → 0.448 ms in the first 20 ms after write submission, 1.032 → 3.741 → 0.448 ms between acknowledgement and the first correct hit, and 0.849 → 2.978 → 0.385 ms in the 10 ms after that hit. The first interval has the same length across versions. The second gets shorter as indexing speeds up. Searches issued in the first 20 ms improved against both builds in both rounds. On the six-round, 12-second test, p95 from acknowledgement to the first correct result was 0.849 → 1.205 → 0.716 ms. The revision won all six comparisons against both builds.

**Load and query mix.** At 3,200 reads/s, scheduled p99 was 2.386 → 1.247 → 0.552 ms with the Python driver and 1.133 → 1.041 → 0.539 ms with the Rust client. At 1.1 million documents, the revision cut p95 by 55% from the previous patch, and Movies improved in all six rounds. Plain keyword queries still trailed main with both clients when each server ran alone. Varying 1,024 queries brought p95 within 3% of main, although Python p99 remained higher. The signed and direct tenant runs and the Python 3,200/s runs saw other activity on the host. A first series of tenant tests was set aside when the one-minute load reached 22.42 on 12 cores. Load still ranged from 5.85 to 15.71 at the start and end of the repeated tenant and Python 3,200/s runs. The previous patch fell behind the request schedule on the signed 3,200/s workload. These rows document behavior under variable load and cannot isolate the effect of this revision.

**Host effects.** During existing-word edits, p95 for health checks was 0.168 → 0.359 → 0.354 ms. Without writes it was 0.358 → 0.352 → 0.365 ms. Reading an unchanged index while editing a different one gave 0.881 → 1.171 → 0.937 ms. These controls show that some timing differences occur outside search execution.

A separate comparison used **main → revision**. A synchronized test ran both servers at the same time, each receiving 800 searches and five writes per second for six seconds on its own index. Over four pairs per workload, p95 was 0.901 → 0.336 ms for the original mix, 0.531 → 0.351 ms without filters or facets, 0.908 → 0.416 ms with varying bounds and 0.840 → 0.419 ms with two signed tenant rules. Total server CPU time in the original mix was 4.36 → 0.72 seconds, including reads, writes and a brief synchronization barrier after warm-up. These pairs double the offered load on the host. They cannot establish the exact OS mechanism or predict production latency.

**Correctness.** All 3,679 search and facet comparisons and 1,940 range checks agreed with main, including signed zeros, empty queries, changes of field type and both sides of the facet thresholds. Four concurrent readers and post-commit probes made 10,186 checks across 24 edits. Each result matched a complete known snapshot. A further 756 prefix comparisons and 1,816 outputs over 94 states checked field restrictions, ordered writes and reopening each build’s indexes. The signed tenant runs checked every returned hit, facet value and numeric bound. Two alternating rules produced the same reference results as direct filters, including at the higher request rate. Default and legacy retrieval each matched its own baseline on 64 queries.

The changed packages passed 1,646 community and 1,660 enterprise tests with 15 ignored in each edition. The runs cover milli, the scheduler library, the server library and HTTP integration. Formatting and Clippy passed for the changed code in both feature configurations.

To rerun the two-build version of the mixed comparison from the repository root, use the paths to the release binaries.

```sh
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 6 --read-rate 800
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 6 --read-rate 800 --mixed-seconds 12
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 2 --read-rate 800 --mixed-seconds 60
python3 workloads/benchmark_incremental.py ./main ./candidate --mode mixed --pairs 3 --mixed-queries 1024 --mixed-shape varied
```

### Limits

The measurements are local and include HTTP transport and client processing. A search poll observes a committed version after it becomes visible. It cannot identify the exact instant of the commit. The numeric arrays are limited to 1 MiB and eight field entries per open index, plus overhead and any older arrays still in use by readers. They are built on demand for exact distributions ordered by value with 128 to 65,536 candidate documents. Sparse IDs, string values, multiple numeric values per document and larger columns use the existing facet databases. The range and column limits apply independently. An old read transaction can span a commit for the dictionary comparison. Nothing in the caches holds a transaction or document body.

## 28. Local multi-search under contention

Measured on 2026-12-18 with `b2c97f169` based on `cd392a58c`. See [PR #66](https://github.com/qdequele/LIRA/pull/66).

### What

A local multi-search that would execute its queries serially uses one blocking worker for the batch. It checks for cancellation between queries. One semaphore per server limits this work to one batch per available CPU. The batch keeps its worker permit until the active work finishes, including after a disconnect. The request queue, its configured capacity and its default four request slots per core are unchanged. Waiting for the worker consumes the remaining queue timeout.

### Why

Section 25 corrected double permit returns. At 72 clients and 48 slots, however, multi-search p95 went from 30.14 to 46.35 ms. Three fresh pairs reproduced the increase at 34.49 → 48.06 ms. A serial batch used to hand work to a blocking worker once for each query. Dozens of active batches competed for CPU at the same time.

### Result

Three rounds on the same host as section 27. Each fresh index contains 80,000 titles of 32 words. Each client waits for the previous response before sending another. A request contains sixteen searches. Throughput counts complete HTTP requests per second. Each cell gives **main → previous patch → revision**. Latency is in milliseconds.

| Queries per request | Clients | Slots | p50 | p95 | p99 | Requests/s |
| ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 16 | 1 | 48 | 1.85 → 1.79 → 1.13 | 2.36 → 2.34 → 1.59 | 2.77 → 2.84 → 1.68 | 525 → 540 → 841 |
| 16 | 72 | 48 | 19.02 → 14.89 → 12.36 | 31.67 → 44.92 → 17.01 | 41.25 → 64.44 → 24.31 | 3,506 → 3,599 → 5,566 |

With 72 clients, p95 fell by 62% from the previous patch and 46% from main. The revision also completed 55% more requests per second than the previous patch. The improvement in p95, p99 and throughput held in each of the three rounds, both with one client and with 72.

A separate overload test sent 2,880 requests across the previous patch and the revision. Five synchronized waves used 48 clients for 12 slots and 96 for 48 slots, each with a waiting capacity of zero or four. Successful responses matched the reference. Rejections returned the expected 503 code. Neither running nor waiting counts exceeded their limits in the samples. All eight configurations drained both gauges to zero and served the recovery request.

### Limits

The worker limit covers serial local batches with multiple queries. Remote searches, sharding, joins, personalization, vectors and the experimental helper pool retain their own execution paths. Closed-loop results depend on response size, query cost and the number of clients. The synthetic batch returns one hit per query.

## 29. Assign document IDs only when needed and buffer small prefix updates

Measured on 2026-12-18 with `b2c97f169` based on `cd392a58c`. See [PR #66](https://github.com/qdequele/LIRA/pull/66).

### What

A replacement batch creates an iterator of unused internal IDs only when it encounters a missing document. If every ID up to the maximum is present, the next ID follows that maximum. Otherwise the iterator finds holes with a bitmap range operation and returns them first.

For a small document batch that leaves the dictionary unchanged, retain the old and new document IDs for each affected word, exact word, field and position. Apply the difference to the corresponding prefix postings. Include words that the document kept. For example, removing *airport* must keep the document in the *air* results if *airline* is still present.

Only batches of at most 128 documents qualify. If any of the four databases would require more than 128 individual additions and removals, the indexer discards the partial lists and uses the existing prefix updater. That path now skips empty work lists, uses at most one worker per affected prefix and buffers up to 64 KiB per worker before spilling to disk.

### Why

Even a single replacement used to construct the full set of possible IDs below the last ID, then subtract all existing documents. An index with no holes paid for a large temporary bitmap that supplied no IDs. Small prefix updates also allocated files for workers without any prefixes to process.

### Result

Two rounds of the three release builds in section 27, with 12 timed replacements of each kind per process after warm-up. Each run uses 400,000 background documents plus controls. The success column includes a task status check after the correct search result. Both columns give **main → previous patch → revision** in milliseconds.

| Edit | First hit p50 | Success observed p50 |
| --- | ---: | ---: |
| Title, 64 background terms | 22.2 → 22.2 → 26.1 | 37.3 → 37.9 → 46.0 |
| Title, existing words | 86.6 → 23.2 → 19.6 | 102.2 → 39.1 → 34.0 |
| Metadata only | 84.0 → 19.6 → 17.2 | 99.8 → 34.5 → 33.0 |
| Facet count only | 84.6 → 19.9 → 19.6 | 100.3 → 35.3 → 34.4 |
| New key on a small facet | 84.3 → 20.0 → 19.4 | 100.3 → 35.9 → 35.2 |
| New key on a large facet | 128.6 → 63.8 → 60.9 | 143.0 → 78.6 → 76.4 |
| Spelling only | 126.4 → 19.8 → 19.7 | 141.5 → 35.8 → 35.4 |
| New word | 87.1 → 76.2 → 73.5 | 102.7 → 90.9 → 88.7 |

For an existing-word title replacement, the batch traces showed 1.373 → 1.333 → 0.015 ms assigning IDs and 53.215 → 2.583 → 0.093 ms processing word dictionaries and prefix postings. With 800 scheduled reads/s the first correct hit took 87.9 → 28.7 → 23.6 ms in the original test and 160.3 → 31.3 → 22.6 ms at 1.1 million background documents. The 64-term control showed no reliable gain. The revision measured 19.4 and 32.7 ms in its two runs, beating main once and trailing it once. These numbers include polling. They do not establish a general slowdown on low-cardinality data.

Two further tests used six alternating pairs of **main → revision**. For 40,000-document batches, time through task success was 190.2 → 114.1 ms for metadata, 299.8 → 232.2 ms for a title rotation and 533.6 → 522.9 ms for deletion. Search p95 after the metadata batch was 0.241 → 0.163 ms.

The Movies input had 31,968 rows and 31,944 unique IDs. Title edits reached the first correct search result in 32.7 → 19.8 ms, metadata in 30.8 → 17.1 ms and genre edits in 31.0 → 17.8 ms. Each process issued 288 queries before editing and 288 immediately after successful edit tasks. HTTP p95 was 0.874 → 0.603 ms before edits and 0.929 → 0.668 ms immediately afterward. The revision had lower p95 than main both before and after updates in all six pairs. The first query after an edit measured 1.004 → 0.709 ms at p95. Within the revision there was still a 0.065 ms rise from the pre-edit p95 to the full post-edit p95.

### Limits

The comparison includes the search changes and the dictionary work in sections 25 and 26. The batch traces help distinguish ID assignment from the end-to-end effects. A batch that changes the vocabulary still needs to update the word dictionary. Large prefix updates still use temporary files. The prefix lists are bounded per merge bucket and again after the merge. A settings change always uses the existing prefix updater.

## 30. Expire waiting searches and validate phrases before matching

### What

A search waiting for a slot now has a timer for the remaining queue deadline. Expiration drops the waiter and preserves the running search's permit. The existing check after handoff still rejects late permits.

With `proximityPrecision: none`, quoted phrases with at least two non-stop words return `invalid_search_q` even if one of the words is absent. Synonym expansion skips replacements that need multiple words, including those defined for multi-word keys. Literal matches and single-word replacements remain available.

### Why

Checking elapsed time only after admission left expired requests in the queue while all slots were busy. Checking phrases after reading postings made errors depend on the vocabulary. Expanding a single word into an unsupported phrase could also reject an unquoted search.

### Result

On 2026-12-20, local Linux tests with Rust 1.100.1 and default features disabled passed for the queue and phrase handling. A waiter with a 20 ms deadline expired while the only slot remained occupied. The queue reported zero waiters and one running search, then zero running searches after release. The engine rejected positive and negative phrases containing an absent word and preserved the results of a query with both supported and unsupported synonyms.

A separate HTTP check on a temporary three-document index searched for `pie` with `winter` and `red apple` as synonyms. The search returned the literal and `winter` with proximity disabled. Changing the setting back to `byWord` restored the third hit and the explicit phrase search.

Across these changes and the dictionary fixes in entry 31, the full `milli` library suite passed 379 tests with 3 ignored. The `meilisearch` queue tests passed all 13 cases and 14 selected integration tests passed. Both runs used `cargo test --locked --no-default-features`.

### Limits

The timer controls admission to search. It does not interrupt an executing query. Multi-word synonyms require a proximity mode that can evaluate them. Search latency under load was not measured.

## 31. Bound dictionary sampling and count live documents

### What

With `--experimental-documents-compression`, existing documents and all extraction workers share a sample buffer limited to 32 MiB and 10,000 complete documents. The indexer counts insertions and deletions when deciding whether the index will reach 1,000 documents. Once the buffer is full it can stop counting when even the maximum possible number of deletions would leave at least 1,000 documents.

### Why

The payload workers previously checked only a document count and their buffers could exceed the byte limit when combined. Counting every change as a new document could start dictionary training during a replacement or deletion.

### Result

On 2026-12-20, local Linux tests with Rust 1.100.1 and default features disabled confirmed that replacing 600 documents left the index uncompressed. A mixed batch of replacements and insertions took it to 999, a deletion to 998, and two insertions to 1,000. Only the last batch started compression. Tests also checked a sample larger than the entire budget, a sample crossing the remaining byte limit and the 10,000-document cap.

A separate run of the review case with 1,000 documents containing 36 KiB of text each measured 33,521,083 bytes at the call to the dictionary trainer. The original implementation supplied 36,876,890 bytes. The cap is 33,554,432 bytes.

### Limits

The byte limit covers training input. Worker scratch space, the dictionary and zstd allocations use additional memory. An existing dictionary remains active when deletions take the count below 1,000. Indexing throughput was not measured.

## 32. Check phrase matches against the actual words

### What

On 2026-12-20, five local HTTP test groups ran on Linux with the LIRA branch at `7a6e6de93`, built with Rust 1.100.1 and default features disabled. The tests used Python 3.12 and seeds 610, 945 and 1181. Each seed used fresh temporary data. The reference for quoted queries was a contiguous sequence of whole tokens in one plain, lowercase title. The tests used ordinary spaces, no stop words and no typo tolerance for that comparison.

### Why

Two implementations can agree with each other and still return the wrong documents. The search code in `crates/milli/src/search/new/resolve_query_graph.rs` intersects sets of documents containing word pairs. The pairs can come from different occurrences of the same word. This logic predates the LIRA fork. The code at the fork point already uses the same intersection.

### Result

Both `byWord` and `byPosition` returned identical IDs, order and scores in 1,920 comparisons. In 21 of the 1,244 quoted cases, both returned extra hits. There were 24 extra hits per mode, with no missing hits for these positive queries. Nineteen failures involved three-word phrases and two involved four-word phrases. A repeat with the same seeds produced the same failure counts of 8, 5 and 8.

The query `"red blue orange"` matched `red blue red orange blue orange`. A separate four-document test confirmed the effect on exclusions. The query `red -"red red orange"` incorrectly dropped `red red blue red orange`. The fix and the replay results appear in entry 33.

All 15,956 checks outside the phrase comparison group passed. These included 81 document comparisons after writes or reopening storage, 2,430 filter and prefix checks, 7,290 facet checks, 1,320 comparisons of incremental indexes with fresh builds, 1,584 sorted pages, 824 exact totals, 2,352 queries from concurrent clients and 75 phrase rejections with proximity disabled. Each query could generate several checks.

### Limits

The phrase generator deliberately reused a small vocabulary to exercise repeated words. The failure frequency is specific to this workload. Tests used local synthetic data and a debug build. They did not cover all tokenizers, distributed searches or production workloads.

## 33. Require one occurrence of the whole phrase

### What

For `byPosition`, read the positions of each phrase word once per candidate document. For `byWord`, use the existing word pairs to narrow the candidates, then recover the positions with the indexing tokenizer for longer phrases and field-restricted pairs. Unrestricted two-word phrases still use the pair index alone.

Keep the positions where each successive part of the phrase ends in the same allowed field. Each intervening stop word permits one extra position. Positive and negative phrases use the same set of matches.

### Why

The word pairs in entry 32 can come from different occurrences, sentences or fields. A document can contain every pair without containing the whole phrase. The old term-matching snapshots included one such document for `"the quick brown fox"`. It contained `the quick brown. quick brown fox.` and never contained the four words together.

### Result

On 2026-12-20, the new Rust regression test returned an extra document before the fix. With the fix, the four-document HTTP reproduction in entry 32 returned the expected IDs for both positive queries and the exclusion in both modes. A separate local run with seed 3017 and document compression enabled passed all 120 comparisons against a literal reference on 1,001 documents, including nested fields, arrays, attribute restrictions and negative phrases.

Replaying the five local HTTP groups from entry 32 on `6a57b05d4` with the same seeds and build settings passed all 20,364 checks. Both modes matched the reference in all 1,244 quoted cases, eliminating the 42 failed checks. All 1,920 comparisons of ordered IDs and scores agreed. The 13 queue tests and 51 distinct HTTP integration tests selected for search and settings also passed.

### Limits

The `byWord` check can add document reads, decompression and tokenization when many candidates survive the pair filter. Its latency on large indexes was not measured. The behavior of `byAttribute` and the storage format are unchanged.

## 34. Share the spill threshold between words and word pairs

### What

The `milli/split-extraction-budget` Cargo feature gives each of the two arenas in the combined document extractor half the per-thread spill threshold. It applies to byte and numeric keys. Initially opt-in, it became the default in entry 36.

### Why

Entry 3 made both caches live at the same time. Each could grow to the full threshold before new keys spilled. The allocator grows in steps, so a small increase in the budget can double the size of the next allocation on every thread.

### Result

Measured on 2026-12-23 on a 32 GiB Apple Silicon Mac. Local release builds of `342f717` with default features disabled and jemalloc statistics enabled. Three alternating runs per configuration, eight indexing threads, fresh indexes, IRBench FiQA with English stop words, 57,638 documents in three requests grouped into two batches. Resident memory was sampled about every 10 ms from the first upload through task completion.

At a 20 GiB budget the median peak fell from 2638 to 1613 MiB with the feature alone. Median import time went from 3.69 to 3.87 s. With the feature, a 16 GiB budget and parallel cache freeze, the median peak was 1105 MiB and the import took 3.24 s. The latter configuration reproduced the reference LIRA top 100 IDs in order for all 648 FiQA, 300 SciFact and 323 NFCorpus queries using each dataset’s selected settings.

### Limits

The threshold governs when new keys spill. Existing lists, sorter buffers, writer queues and database pages can still grow. Results depend on the thread count, allocator and workload. The modified build was only measured locally.

## 35. Check the right edge on writes and compare long key prefixes

### What

LIRA uses the core from ZeroDB `3e1a34bcb` in `external-crates/zerodb-core`.
The root Cargo patch selects it for all storage consumers. The core enables
`right-edge` and `key-prefix` by default, including in a server built with
`--no-default-features`. The other ZeroDB crates keep their original Git pin.

### Why

An increasing run of keys can skip binary search when the final separator
or leaf key determines the insertion path. For long byte keys, including
word pairs, comparing the first eight bytes as big-endian integers can skip
a full slice comparison. Equal prefixes still require comparing the tails.

### Result

On 2026-12-24, three rotating rounds per scenario on a shared Apple M6
compared release builds of Meilisearch `94a613c79`, LIRA `e9d8a81a3` and
the same LIRA with both changes. All used eight indexing threads, a 16 GiB
budget, no server default features, the same allocation and RSS probe,
and identical query and index settings per corpus. Times are medians from
local HTTP submission through task completion, including all three
successive batches for FiQA. The addition measures only the second of
two interleaved halves of FiQA, adding 28,819 new documents.

| Workload | Meilisearch | LIRA before | LIRA after |
|---|---:|---:|---:|
| FiQA, 57,638 documents | 9.803 s | 9.179 s | 8.027 s |
| SciFact | 1.572 s | 1.457 s | 1.333 s |
| NFCorpus | 1.729 s | 0.992 s | 1.049 s |
| FiQA addition | 2.885 s | 2.805 s | 3.127 s |

On the three-batch import, server CPU time fell from 20.86 to 20.05 s
in LIRA, against 23.49 s in Meilisearch. Median sampled peak RSS was
1,700.6 MiB before and 1,702.5 MiB after, against 1,256 MiB in Meilisearch.
The warm pass over 648 FiQA queries took 2.538 s before and 2.482 s
after, against 5.044 s in Meilisearch. Within each scenario the ordered
top 100 document IDs matched across all runs and engines.

### Limits

The machine was busy. The original LIRA took 8.62 to 16.06 s for the
three-batch import, so the elapsed-time differences need confirmation
on an isolated host. The extra comparison can cost time on unordered writes.
This experiment measures both changes together. Updating ZeroDB now requires
rebasing the vendored core and keeping its standalone tests in sync.

## 36. Split the extraction budget by default

### What

Enable `split-extraction-budget` by default in `milli`. The server now shares the per-thread spill threshold between words and word pairs in both editions. The other indexing options keep their existing defaults.

### Why

Both caches grow at the same time. Giving each the full threshold increased peak resident memory during imports.

### Result

On 2026-12-23 and 2026-12-24 UTC, [IRBench on AWS](https://github.com/qdequele/LIRA/wiki/Tests-Indexing#24-split-the-extraction-budget-on-aws) compared LIRA `adbfd4a3f` with and without the feature on c7i.4xlarge instances. Each figure is the median of three fresh imports per build. With default launch options, FiQA peak RSS fell from 2,638 to 1,604 MiB and server time went from 7.46 to 7.45 s.

With eight indexing threads, a 4 GiB budget and six experimental indexing options, peak RSS fell by 33% on FiQA, 42% on SciFact, 38% on NFCorpus and 4% on Amazon ESCI. Ordered top-100 results matched across builds on all four corpora.

### Limits

The threshold controls when new keys spill. The process can still exceed the indexing budget. Only FiQA was tested with default launch options.

## 37. Upgrade to ZeroDB format 4 offline

### What

Update the typed API, I/O library and vendored core to ZeroDB
[PR #206](https://github.com/qdequele/ZeroDB/pull/206). Keep LIRA's
right-edge descent and key-prefix comparator. The offline upgrade script
converts the auth store, tasks and all index environments into a new
directory. Start the new binary with the new directory.

### Why

An overflow header can force another page for a value that would otherwise
fit. Format 4 moves the beginning of the value to offset zero in that case.
The leaf records the address and logical length. An old binary would
interpret user bytes as a header.

### Result

On 2026-12-24, a local macOS arm64 test used the server built without default
features and a database created by LIRA e3d4a5e71. After conversion, all four
environment dumps matched. The HTTP checks compared 129 documents across
two indexes, four task records, API key identifiers, settings and ordered
hits for three filtered searches, including a typo. All matched. A new
document was accepted and read back after restart.

The HTTP integration suite filtered to `search::` passed 336 tests with
`meilisearch-types/all-tokenizations` enabled, with five ignored. Without
default features, the same ten locale tests failed on v3 and v4.

### Limits

Stop all writers and readers before converting. No migration runs at server
startup. The script needs a separate destination and rejects symbolic links.
Packed extents have no independent page type, transaction stamp or length
check. The storage savings depend on the distribution of value lengths.
The HTTP test does not measure large-scale indexing performance.

## 38. Bound spill buffers for large word and proximity batches

### What

By default, `milli/bounded-word-buckets` caps the hash buckets at four per
extraction worker when the combined word and proximity pass has at least
16,384 changes per worker. The batch chooses one width for all workers
before hashing any key. The extraction pool, spill threshold, merge
functions and on-disk format stay unchanged. Smaller batches and pools of
at most four workers keep the original width.

### Why

With Grenad 0.5, each spilling cache creates one sorter per bucket
per worker. Each sorter reserves at least 10 MiB. Matching the bucket
count to the pool size makes that reservation quadratic. On 2026-12-24,
a separate jemalloc profile during Amazon ESCI indexing attributed about
3,200 MiB of live allocations to starting spill sorters at 22 seconds
(60.5% of the sampled heap). Allocated bytes include untouched pages.

### Result

On 2026-12-24 UTC, IRBench 906d652 compared LIRA c3841d006 with this
feature on one AWS c7i.4xlarge, release builds without server defaults.
Both used split extraction budgets. Four alternating runs per build on
482,105 ESCI documents, eight indexing threads and 4 GiB gave these
medians. Maximum anonymous RSS sampled every 10 ms dropped from 4,388 to
3,280 MiB. Peak process RSS through indexing (Linux VmHWM) dropped from
5,118 to 4,454 MiB. Server import time went from 67.56 to 64.10 seconds.
All 40 runs across ESCI, FiQA, SciFact and NFCorpus, including FiQA with
default resources, matched the reference top-100 rankings exactly.

Three additional IRBench load runs per build on ESCI measured a median
maximum throughput of 2,411 versus 2,431 queries/s and serial p99 of
15.22 versus 14.89 ms, with identical rankings and no request errors.

### Limits

The largest optimized ESCI time was 68.83 seconds versus 67.69 for the
reference. Four repetitions do not guarantee a speedup. Median server
time increased by 0.2% on FiQA and 1.3% on FiQA with default resources.
Median client time changed by less than 0.2% on the three smaller corpora.
Capping all batches in an earlier trial raised FiQA peak RSS by 3.7% and
server time by 2.3% at eight threads. The batch size guard is a heuristic.
Documents vary in length and the scheduler can group uploads differently.
The cap limits merge parallelism, and the indexing budget is still not
a bound on process RSS.

## 39. Sort spilled postings before building bitmaps

### What

The `milli/posting-sorter` feature now replaces Grenad by default for
spills from the posting caches. It preserves the hash maps, both merge
orders and the persistent index format. The sorter stores a byte key, a
document ID and an addition or deletion. It sorts offsets in a 3 MiB
anonymous mapping allocated on first use. Successive keys in each sorted
run share a prefix. All runs of one sorter use a single temporary file.
The merge builds the two bitmap sets directly, including when a document
is both deleted and reinserted. Other uses of Grenad remain unchanged.

### Why

Grenad 0.5 reserves 10 MiB per fixed-size sorter. Encoding a bitmap for
each individual change also adds work before sorting. The first prototype
reduced the anonymous peak on Amazon ESCI but increased process writes by
11.6% and peak RSS by 3.0%. The final version unmaps the sorting buffers
at freeze and stores only the suffix after the shared prefix.

### Result

On 2026-12-24 UTC, IRBench 906d652 compared fef92fbb9 with this change on
one AWS c7i.4xlarge, with split-extraction-budget and bounded-word-buckets
enabled on both release builds. Across four alternating runs per build,
using eight threads and 4 GiB, the median ESCI import took 60.21 s versus
65.24 s with Grenad. The median maximum anonymous RSS sampled every 10 ms
fell from 3,270 to 2,203 MiB. Process writes fell from 6,879 to 6,555 MiB.
Median server time fell by 13.1% on FiQA, 10.8% on SciFact and 9.2% on
NFCorpus. FiQA with default indexing resources took 9.0% less time. All
40 final runs reproduced the reference top-100 rankings for every query.

Three additional IRBench load runs per binary on ESCI matched the same
rankings and recorded no request errors. Median maximum throughput fell
from 2,564 to 2,550 queries/s (0.5%). Median serial p99 fell from 14.36 to
14.24 ms. Three repetitions cannot establish throughput equivalence.

### Limits

Peak process RSS through ESCI indexing (VmHWM) was 4,445 MiB versus
4,436 MiB. File-backed pages dominate this later peak. The 3 MiB limit
applies to the sort buffer. The merge needs a cursor and a read buffer
per run, so memory also depends on the number of runs and key frequency.
These measurements cover English lexical search and fresh imports on one
machine. To compare with Grenad in standalone milli, build with
`--no-default-features --features split-extraction-budget,bounded-word-buckets`.
