use meilisearch_types::milli::heed_codec::version::VersionCodec;
use meilisearch_types::versioning;
use meilisearch_types::zerodb_typed::types::Str;
use meilisearch_types::zerodb_typed::TxnRead;
use meilisearch_types::zerodb_typed::{self, Database, RwTxn};

use crate::upgrade::upgrade_index_scheduler;
use crate::Result;

/// The number of database used by queue itself
const NUMBER_OF_DATABASES: u32 = 1;
/// Database const names for the `IndexScheduler`.
mod db_name {
    pub const VERSION: &str = "version";
}
mod entry_name {
    pub const MAIN: &str = "main";
}

#[derive(Clone)]
pub struct Versioning {
    pub version: Database<Str, VersionCodec>,
}

impl Versioning {
    pub const fn nb_db() -> u32 {
        NUMBER_OF_DATABASES
    }

    pub fn used_size(&self, rtxn: &impl TxnRead) -> Result<u64> {
        Ok(self.version.stat(rtxn)?.non_free_page_size() as u64)
    }

    pub fn get_version(
        &self,
        rtxn: &impl TxnRead,
    ) -> Result<Option<(u32, u32, u32)>, zerodb_typed::Error> {
        self.version.get(rtxn, entry_name::MAIN)
    }

    pub fn set_version(
        &self,
        wtxn: &mut RwTxn,
        version: (u32, u32, u32),
    ) -> Result<(), zerodb_typed::Error> {
        self.version.put(wtxn, entry_name::MAIN, &version)
    }

    pub fn set_current_version(&self, wtxn: &mut RwTxn) -> Result<(), zerodb_typed::Error> {
        let major = versioning::VERSION_MAJOR;
        let minor = versioning::VERSION_MINOR;
        let patch = versioning::VERSION_PATCH;
        self.set_version(wtxn, (major, minor, patch))
    }

    /// Return `Self` without checking anything about the version
    pub fn raw_new(
        dbo: &meilisearch_types::zerodb_typed::Env,
        wtxn: &mut RwTxn,
    ) -> Result<Self, zerodb_typed::Error> {
        let version = Database::create(dbo, wtxn, Some(db_name::VERSION))?;
        Ok(Self { version })
    }

    pub(crate) fn new(
        dbo: &meilisearch_types::zerodb_typed::Env,
        wtxn: &mut RwTxn,
        db_version: (u32, u32, u32),
    ) -> Result<Self> {
        let this = Self::raw_new(dbo, wtxn)?;
        let from = match this.get_version(wtxn)? {
            Some(version) => version,
            // fresh DB: use the db version
            None => {
                this.set_version(wtxn, db_version)?;
                db_version
            }
        };

        upgrade_index_scheduler(dbo, wtxn, &this, from)?;

        // Once we reach this point it means the upgrade process, if there was one is entirely finished
        // we can safely say we reached the latest version of the index scheduler
        this.set_current_version(wtxn)?;

        Ok(this)
    }
}
