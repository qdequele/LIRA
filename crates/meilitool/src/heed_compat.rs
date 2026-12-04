//! ZeroDB port: heed 0.23's commit-closure API (`create_databases_and_commit`,
//! `open_databases_and_commit`, `CommitOrAbort`), rebuilt on ZeroDB's
//! transactions for meilitool.
//!
//! meilitool's offline upgrades read data written by older Meilisearch
//! versions. On ZeroDB they can only meet data that LIRA wrote, so they are
//! kept compiling rather than redesigned (IRBench design 05, section 4.4).

use meilisearch_types::zerodb_typed::{self, Env, RoTxn, RwTxn};

/// The outcome of a closure: commit the transaction, or abort it.
pub enum CommitOrAbort<C, A> {
    Commit(C),
    Abort(A),
}

impl<C, A> CommitOrAbort<C, A> {
    /// The committed value. Panics on an abort, as heed's does.
    pub fn unwrap_commit(self) -> C {
        match self {
            CommitOrAbort::Commit(c) => c,
            CommitOrAbort::Abort(_) => panic!("called `unwrap_commit` on an abort"),
        }
    }
}

/// heed's opening closures, as methods of ZeroDB's `Env`.
pub trait EnvExt {
    /// Runs `f` with the write transaction, then commits it or aborts it.
    fn create_databases_and_commit<'e, C, A, E>(
        &'e self,
        wtxn: RwTxn<'e>,
        f: impl FnOnce(&'e Env, &mut RwTxn<'e>) -> Result<CommitOrAbort<C, A>, E>,
    ) -> Result<CommitOrAbort<C, A>, E>
    where
        E: From<zerodb_typed::Error>;

    /// Runs `f` with the read transaction. ZeroDB handles need no commit.
    fn open_databases_and_commit<'e, C, A, E>(
        &'e self,
        rtxn: RoTxn<'e>,
        f: impl FnOnce(&'e Env, &RoTxn<'e>) -> Result<CommitOrAbort<C, A>, E>,
    ) -> Result<CommitOrAbort<C, A>, E>;
}

impl EnvExt for Env {
    fn create_databases_and_commit<'e, C, A, E>(
        &'e self,
        mut wtxn: RwTxn<'e>,
        f: impl FnOnce(&'e Env, &mut RwTxn<'e>) -> Result<CommitOrAbort<C, A>, E>,
    ) -> Result<CommitOrAbort<C, A>, E>
    where
        E: From<zerodb_typed::Error>,
    {
        let outcome = f(self, &mut wtxn)?;
        match outcome {
            CommitOrAbort::Commit(_) => wtxn.commit()?,
            CommitOrAbort::Abort(_) => wtxn.abort(),
        }
        Ok(outcome)
    }

    fn open_databases_and_commit<'e, C, A, E>(
        &'e self,
        rtxn: RoTxn<'e>,
        f: impl FnOnce(&'e Env, &RoTxn<'e>) -> Result<CommitOrAbort<C, A>, E>,
    ) -> Result<CommitOrAbort<C, A>, E> {
        f(self, &rtxn)
    }
}
