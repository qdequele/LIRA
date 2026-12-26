# LIRA

LIRA is an experimental fork of [Meilisearch](https://github.com/meilisearch/meilisearch), made by [Quentin de Quelen](https://github.com/qdequele), an owner of the Meilisearch repository. It exists to try out ideas for improving the engine. It is not a product, it is not supported, and it should not be used in production.

## What is being tried

- **ZeroDB as the storage layer.** LMDB is replaced by [ZeroDB](https://github.com/qdequele/ZeroDB) through its typed API, `zerodb-typed`. The vector stores (`arroy`, `hannoy`) and the geo store (`cellulite`) are vendored in `external-crates/` and ported to it.

[CHANGES.md](./CHANGES.md) lists each change, why it was made, and what came out of it.

## IRBench benchmarks

### Meilisearch vs. optimized LIRA on the same AWS instance

On December 26, 2026, LIRA indexed Amazon ESCI in **22.0% less time** than
Meilisearch. Peak anonymous memory fell **33.9%**, peak RSS fell **2.8%** and
the database directory occupied **0.9% more disk space**.

Each pair reads **Meilisearch 1.60.0 (`94a613c79`, LMDB) → LIRA (`297cb5d14`, ZeroDB v4)**.
Values are medians of four fresh imports per engine. The first four rows use
eight indexing threads and a 4 GiB budget. The last row lets each engine choose
its indexing resources.

| Dataset | Documents | Import (s) | Peak indexing RSS (MiB) | Disk (MiB) | nDCG@10 (both) |
|:---|---:|---:|---:|---:|---:|
| Amazon ESCI | 482,105 | 80.797 → 63.034 | 4,600 → 4,471 | 3,679.7 → 3,711.2 | 0.3490 |
| FiQA | 57,638 | 7.677 → 6.354 | 1,087 → 1,080 | 418.1 → 427.5 | 0.1326 |
| SciFact | 5,183 | 1.266 → 1.107 | 774 → 699 | 77.9 → 79.3 | 0.4815 |
| NFCorpus | 3,633 | 1.149 → 1.055 | 986 → 716 | 68.4 → 69.5 | 0.2802 |
| FiQA (defaults) | 57,638 | 7.605 → 6.652 | 1,544 → 1,596 | 416.8 → 429.1 | 0.1326 |

With fixed resources, LIRA used less peak RSS on all four datasets. With
default resources on FiQA, it used 3.4% more. LIRA occupied more disk space
in every profile. Both engines had identical held-out nDCG@10, MRR@10 and
Recall@100. The ordered top 100 differed for one of 8,956 ESCI queries and
matched for every query on the other datasets.

<details>
<summary>Import ranges, memory, writes and benchmark protocol</summary>

The first two columns of times show the fastest and slowest of the four
imports. Memory and write figures use the same Meilisearch → LIRA order.

| Dataset | Meilisearch (s) | LIRA (s) | Peak anonymous (MiB) | Peak search RSS (MiB) | Writes (MiB) |
|:---|---:|---:|---:|---:|---:|
| Amazon ESCI | 80.239–81.249 | 61.120–68.343 | 3,353 → 2,215 | 4,601 → 3,947 | 7,122 → 6,571 |
| FiQA | 7.555–7.704 | 6.298–6.383 | 990 → 917 | 822 → 638 | 616 → 606 |
| SciFact | 1.227–1.277 | 1.086–1.143 | 736 → 658 | 297 → 278 | 108 → 113 |
| NFCorpus | 1.124–1.161 | 0.992–1.090 | 950 → 677 | 281 → 299 | 89 → 98 |
| FiQA (defaults) | 7.597–7.631 | 6.628–6.774 | 1,409 → 1,433 | 816 → 635 | 591 → 587 |

- IRBench lab `906d652`, one AWS `c7i.4xlarge` in Ireland, 16 vCPUs, 32 GiB RAM,
  130 GiB gp3 at 3,000 IOPS and 125 MiB/s. Each pair alternated which engine
  ran first. All 40 runs used a fresh process and database with OS caching enabled.
- Both engines were built with `cargo build --release --locked -p meilisearch --no-default-features`
  using their pinned Rust versions. LIRA enabled its [split extraction budget](https://github.com/qdequele/LIRA/pull/71),
  [bounded partitions](https://github.com/qdequele/LIRA/pull/73) and
  [specialized posting sorter](https://github.com/qdequele/LIRA/pull/74) through milli's defaults.
- Both engines used `matchingStrategy=frequency` without stemming. FiQA, SciFact
  and ESCI used 33 stop words (`a an and are as at be but by for if in into is it no not of on or such that the their then there these they this to was will with`).
  ESCI used the ranking rules
  `words, attributeRank, typo, proximity, wordPosition, exactness, sort`.
- Import time runs from the first upload entering the queue to the last task
  finishing, with up to 20,000 documents per upload. Peak indexing RSS is Linux
  `VmHWM` through import, including file-backed pages. Anonymous memory is the
  highest `RssAnon` sampled about every 10 ms. Search RSS covers one sequential
  query pass. Disk counts allocated blocks in the full data directory after
  import. Writes are the change in the server's Linux `write_bytes` counter.
- Refresh both engines together after indexing defaults change. Keep the same
  profiles, alternate the order and record revisions, date, medians, ranges
  and any differences in the ordered results.

See [indexing experiments](https://github.com/qdequele/LIRA/wiki/Tests-Indexing)
and [independently tuned search profiles](https://github.com/qdequele/LIRA/wiki/Tests-Search-and-relevance#13-irbench-with-independently-tuned-keyword-search)
for earlier runs with different settings.

</details>

## What to expect

- LIRA does not read data written by Meilisearch. To move an instance, reimport its documents and settings.
- This build uses ZeroDB format 4. Stop LIRA before upgrading a v2 or v3
  data directory. Older snapshots must be restored with the old binary first.
- The other documents in this repository (`CONTRIBUTING.md`, `TESTING.md`, `BENCHMARKS.md`, `documentation/`) are Meilisearch's and may not match this fork.

## Upgrade an existing LIRA directory

Stop every process using the database and keep a backup. Install the matching
ZeroDB tools, then write a new directory outside the original one.

```sh
cargo install --locked --git https://github.com/qdequele/ZeroDB.git --rev c3e80cd61de1c7f57a79df4488675045edc07ee2 zerodb-tools
python3 crates/index-scheduler/src/upgrade/upgrade-zerodb-v4.py data.ms data-v4.ms
cargo run --release -- --db-path data-v4.ms
```

The script requires Python 3 and enough space for a second copy. It upgrades
the authorization store, task queue and each index separately. It preserves
other files, including pending updates. It refuses symbolic links and an
existing destination. This changes the storage format only. It cannot
upgrade LMDB files or a different LIRA application schema. Verify your
indexes before redirecting traffic. Keep the old binary with the original
directory for rollback. Writes made after switching stay in the new copy.

## Running it

```bash
cargo run --release
```

The server listens on `http://localhost:7700` and exposes the Meilisearch API. See the [Meilisearch documentation](https://www.meilisearch.com/docs) for how to use it.

## Licensing

LIRA keeps Meilisearch's licenses: MIT, and BUSL 1.1 for the Enterprise Edition parts. See [LICENSE](./LICENSE).
