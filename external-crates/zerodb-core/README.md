# ZeroDB core in LIRA

This directory contains the source and tests from `crates/zerodb-core` at
[ZeroDB c3e80cd61](https://github.com/qdequele/ZeroDB/tree/c3e80cd61de1c7f57a79df4488675045edc07ee2/crates/zerodb-core).
The workspace patch in LIRA's root manifest selects this copy for every
consumer of ZeroDB. The I/O layer and public APIs still come from that revision.

Two features are enabled by default in this crate, including when LIRA is built
with `--no-default-features` on the server.

- `right-edge` checks the last separator and the last leaf key during write
  descent in `src/rwtxn/mod.rs`. Equality at a leaf still uses the normal lookup
  so replacing a value cannot add a duplicate.
- `key-prefix` compares the first eight bytes of long keys as big-endian
  integers in `src/cmp.rs`, comparing suffixes on ties. The ordering is unchanged.
  Custom comparators keep their own ordering.

For a server comparison, edit the default feature list in this crate's
manifest and rebuild. To return to the exact upstream source, remove the
root patch and refresh the root lockfile. On a ZeroDB upgrade, rebase both
changes and their tests onto the new core and update the test I/O revision.

The standalone manifest and lockfile support running the storage tests without
adding the ZeroDB development dependencies to LIRA's workspace. From this directory run

```sh
cargo test --locked
cargo test --locked --lib --no-default-features
cargo clippy --locked --all-targets -- -D warnings
```
