use zerodb_typed::types::{SerdeJson, Str};
use zerodb_typed::{RwTxn, TxnRead};

use crate::index::main_key;
use crate::Index;

#[routes::request(setting, no_error)]
#[derive(PartialEq, Eq, Clone, Debug, Default)]
pub struct ForeignKey {
    // Index uid of the foreign index
    #[request(required)]
    pub foreign_index_uid: String,
    // Field name of the current index documents containing document ids of the foreign index
    #[request(required)]
    pub field_name: String,
}

impl Index {
    /* foreign keys */
    pub(crate) fn put_foreign_keys(
        &self,
        wtxn: &mut RwTxn<'_>,
        keys: &[ForeignKey],
    ) -> zerodb_typed::Result<()> {
        self.main.remap_types::<Str, SerdeJson<_>>().put(wtxn, main_key::FOREIGN_KEYS_KEY, &keys)
    }

    pub(crate) fn delete_foreign_keys(&self, wtxn: &mut RwTxn<'_>) -> zerodb_typed::Result<bool> {
        self.main.remap_key_type::<Str>().delete(wtxn, main_key::FOREIGN_KEYS_KEY)
    }

    pub fn foreign_keys(&self, rtxn: &impl TxnRead) -> zerodb_typed::Result<Vec<ForeignKey>> {
        self.main
            .remap_types::<Str, SerdeJson<_>>()
            .get(rtxn, main_key::FOREIGN_KEYS_KEY)
            .map(|keys| keys.unwrap_or_default())
    }
}
