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

## 2. Rescoring binary-quantized vector search with full-precision vectors

Status: proposed in [#12](https://github.com/qdequele/LIRA/pull/12), not merged.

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

**Search latency and disk size on a full index are not measured yet.**

### Limits

- **Storage**: the originals cost 32 bits per dimension, about 33 times the 1-bit vectors (3 KB per vector at 768 dimensions). The disk size of a real index is not measured.
- **Search cost**: each search fetches 3 times more neighbours and reads their originals. Search latency on a real index is not measured.
- The oversampling factor is fixed at 3; it is not a setting or a search parameter.
- An embedder that is already quantized cannot turn rescoring on: its full-precision vectors were discarded. It needs a new embedder and new vectors.
- If a store has originals for some items but not all, the search falls back to the Hamming order for that query rather than mix the two kinds of scores. This should not happen with the setting's rules, but it is not prevented at the storage level.
- Only the hannoy backend rescores. An index still on arroy ignores the setting.
- Only searches by vector rescore. "Similar documents" (search by item) still uses the quantized vector of the item.
- The distance used for rescoring is cosine, the distance of every non-quantized embedder in LIRA.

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
