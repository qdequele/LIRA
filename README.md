# LIRA

LIRA is an experimental fork of [Meilisearch](https://github.com/meilisearch/meilisearch), made by [Quentin de Quelen](https://github.com/qdequele), an owner of the Meilisearch repository. It exists to try out ideas for improving the engine. It is not a product, it is not supported, and it should not be used in production.

## What is being tried

- **ZeroDB as the storage layer.** LMDB is replaced by [ZeroDB](https://github.com/qdequele/ZeroDB) through its typed API, `zerodb-typed`. The vector stores (`arroy`, `hannoy`) and the geo store (`cellulite`) are vendored in `external-crates/` and ported to it.

[CHANGES.md](./CHANGES.md) lists each change, why it was made, and what came out of it.

## IRBench benchmarks

### Meilisearch vs. optimized LIRA

On Amazon ESCI, LIRA indexed 482,105 documents in **60.21 s** with a peak
RSS of **4,445 MiB**. Across all four datasets, LIRA recorded shorter import
times and lower peak RSS, with 0.3–2.6% more disk space allocated after import.

**Meilisearch 1.60.0 (`94a613c79`, LMDB) → LIRA (`05c756e99`, ZeroDB v4)**.
These are medians from **separate AWS sessions** on December 24, 2026, with
matching hardware and settings. Meilisearch ran three times and LIRA four.
Small differences, especially the 5 MiB RSS gap on FiQA, may reflect run variation.

| Dataset | Documents | Import (s) | Peak RSS (MiB) | Disk (MiB) | nDCG@10 (both) |
|:---|---:|---:|---:|---:|---:|
| Amazon ESCI | 482,105 | 81.32 → 60.21 | 4,591 → 4,445 | 3,680.7 → 3,692.6 | 0.3490 |
| FiQA | 57,638 | 7.79 → 6.25 | 1,081 → 1,076 | 418.0 → 428.6 | 0.1326 |
| SciFact | 5,183 | 1.29 → 1.07 | 760 → 702 | 77.8 → 79.7 | 0.4815 |
| NFCorpus | 3,633 | 1.16 → 1.00 | 986 → 717 | 68.3 → 70.0 | 0.2802 |

LIRA used the [split extraction budget](https://github.com/qdequele/LIRA/pull/71),
[bounded partitions](https://github.com/qdequele/LIRA/pull/73) and
[specialized posting sorter](https://github.com/qdequele/LIRA/pull/74).
All three are now enabled by default. Both engines scored the same on held-out
nDCG@10, MRR@10 and Recall@100. The ordered top 100 differed on ESCI only.

<details>
<summary>Same-host comparison before the partition limit and posting sorter</summary>

Meilisearch and LIRA `c3841d006` ran on one instance, three times each.
The Meilisearch measurements above come from this session.

| Dataset | Documents | Import (s) | Peak RSS (MiB) | Disk (MiB) | nDCG@10 (both) |
|:---|---:|---:|---:|---:|---:|
| Amazon ESCI | 482,105 | 81.32 → 70.40 | 4,591 → 5,114 | 3,680.7 → 3,724.0 | 0.3490 |
| FiQA | 57,638 | 7.79 → 7.54 | 1,081 → 1,087 | 418.0 → 427.4 | 0.1326 |
| SciFact | 5,183 | 1.29 → 1.26 | 760 → 702 | 77.8 → 79.3 | 0.4815 |
| NFCorpus | 3,633 | 1.16 → 1.15 | 986 → 717 | 68.3 → 70.0 | 0.2802 |

</details>

<details>
<summary>Method and how to update these results</summary>

- IRBench lab `906d652`, AWS `c7i.4xlarge` in Ireland, gp3 at 3,000 IOPS and 125 MiB/s.
  Release builds with server default features disabled, eight indexing threads,
  a 4 GiB indexing budget and batches of up to 20,000 documents.
- Both campaigns used `matchingStrategy=frequency` without stemming. FiQA, SciFact
  and ESCI used 33 stop words (`a an and are as at be but by for if in into is it no not of on or such that the their then there these they this to was will with`).
  ESCI used the ranking rules
  `words, attributeRank, typo, proximity, wordPosition, exactness, sort`.
- Import time runs from the first upload entering the queue to the last task
  finishing. Peak RSS is Linux `VmHWM` through import, including file-backed
  pages. Disk is allocated space for the entire data directory after import.
  The [ZeroDB 100 GiB benchmark](https://github.com/qdequele/ZeroDB/blob/c3e80cd61de1c7f57a79df4488675045edc07ee2/benches/results/2026-12-24-packed-overflow.md)
  measured fewer bytes written with packed 16 KiB values. IRBench indexes
  contain values of many sizes.
- Refresh the comparison after changes to indexing defaults. Run both engines
  on the same instance, rotate their order, start each run with a fresh process
  and database, and leave the OS cache enabled. Record both revisions, the date,
  medians of at least three runs and any ranking differences. Label separate
  sessions explicitly and retain the last same-host comparison.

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
