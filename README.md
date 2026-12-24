# LIRA

LIRA is an experimental fork of [Meilisearch](https://github.com/meilisearch/meilisearch), made by [Quentin de Quelen](https://github.com/qdequele), an owner of the Meilisearch repository. It exists to try out ideas for improving the engine. It is not a product, it is not supported, and it should not be used in production.

## What is being tried

- **ZeroDB as the storage layer.** LMDB is replaced by [ZeroDB](https://github.com/qdequele/ZeroDB) through its typed API, `zerodb-typed`. The vector stores (`arroy`, `hannoy`) and the geo store (`cellulite`) are vendored in `external-crates/` and ported to it.

[CHANGES.md](./CHANGES.md) lists each change, why it was made, and what came out of it.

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
