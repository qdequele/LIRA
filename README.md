# LIRA

LIRA is an experimental fork of [Meilisearch](https://github.com/meilisearch/meilisearch), made by [Quentin de Quelen](https://github.com/qdequele), an owner of the Meilisearch repository. It exists to try out ideas for improving the engine. It is not a product, it is not supported, and it should not be used in production.

## What is being tried

- **ZeroDB as the storage layer.** LMDB is replaced by [ZeroDB](https://github.com/qdequele/ZeroDB) through its typed API, `zerodb-typed`. The vector stores (`arroy`, `hannoy`) and the geo store (`cellulite`) are vendored in `external-crates/` and ported to it.

[CHANGES.md](./CHANGES.md) lists each change, why it was made, and what came out of it.

## What to expect

- LIRA does not read data written by Meilisearch. To move an instance, reimport its documents and settings.
- The data format can change at any commit, with no upgrade path.
- The other documents in this repository (`CONTRIBUTING.md`, `TESTING.md`, `BENCHMARKS.md`, `documentation/`) are Meilisearch's and may not match this fork.

## Running it

```bash
cargo run --release
```

The server listens on `http://localhost:7700` and exposes the Meilisearch API. See the [Meilisearch documentation](https://www.meilisearch.com/docs) for how to use it.

## Licensing

LIRA keeps Meilisearch's licenses: MIT, and BUSL 1.1 for the Enterprise Edition parts. See [LICENSE](./LICENSE).
