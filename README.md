# LIRA

LIRA is an experimental fork of [Meilisearch](https://github.com/meilisearch/meilisearch), made by [Quentin de Quelen](https://github.com/qdequele), an owner of the Meilisearch repository. It exists to try out ideas for improving the engine. It is not a product, it is not supported, and it should not be used in production.

## What is being tried

- **ZeroDB as the storage layer.** LMDB is replaced by [ZeroDB](https://github.com/qdequele/ZeroDB) through its typed API, `zerodb-typed`. The vector stores (`arroy`, `hannoy`) and the geo store (`cellulite`) are vendored in `external-crates/` and ported to it.

[CHANGES.md](./CHANGES.md) lists each change, why it was made, and what came out of it.

## IRBench benchmarks

### Meilisearch vs. LIRA on the same host

On Amazon ESCI, LIRA indexed 482,105 documents in **13.4% less time** and used
**523 MiB more peak RSS** than Meilisearch. On NFCorpus, peak RSS fell by 269 MiB.

Each pair reads **Meilisearch 1.60.0 (`94a613c79`, LMDB) → LIRA (`c3841d006`, ZeroDB v4)**.
These are medians of three fresh imports per engine on December 24, 2026, before
the partition limit and specialized posting sorter became defaults.

| Dataset | Documents | Import (s) | Peak RSS (MiB) | Disk (MiB) | nDCG@10 (both) |
|:---|---:|---:|---:|---:|---:|
| Amazon ESCI | 482,105 | 81.32 → 70.40 | 4,591 → 5,114 | 3,680.7 → 3,724.0 | 0.3490 |
| FiQA | 57,638 | 7.79 → 7.54 | 1,081 → 1,087 | 418.0 → 427.4 | 0.1326 |
| SciFact | 5,183 | 1.29 → 1.26 | 760 → 702 | 77.8 → 79.3 | 0.4815 |
| NFCorpus | 3,633 | 1.16 → 1.15 | 986 → 717 | 68.3 → 70.0 | 0.2802 |

Both engines scored the same on held-out nDCG@10, MRR@10 and Recall@100.
The ordered top 100 differed on ESCI only.

### LIRA with the current indexing defaults

A separate run on December 24 tested `05c756e99` with the split extraction budget,
bounded partitions and specialized posting sorter. These defaults landed in
[#71](https://github.com/qdequele/LIRA/pull/71), [#73](https://github.com/qdequele/LIRA/pull/73) and [#74](https://github.com/qdequele/LIRA/pull/74).
These medians cover four fresh imports per dataset. Meilisearch did not run in
this session, so use the first table for direct comparisons.

| Dataset | Import (s) | Peak RSS (MiB) | Disk (MiB) |
|:---|---:|---:|---:|
| Amazon ESCI | 60.21 | 4,445 | 3,692.6 |
| FiQA | 6.25 | 1,076 | 428.6 |
| SciFact | 1.07 | 702 | 79.7 |
| NFCorpus | 1.00 | 717 | 70.0 |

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
  pages. Disk is allocated space for the data directory after import.
- Refresh the comparison after changes to indexing defaults. Run both engines
  on the same instance, rotate their order, start each run with a fresh process
  and database, and leave the OS cache enabled. Record both revisions, the date,
  medians of at least three runs and any ranking differences. Keep standalone
  measurements separate until both engines have been rerun together.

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
