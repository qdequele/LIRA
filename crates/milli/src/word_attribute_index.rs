//! When the index builds the databases of the words by attribute.
//!
//! `word_fid_docids` and `word_prefix_fid_docids` give, for each word or prefix and each
//! searchable attribute, the documents that contain the word in that attribute. Only some
//! search features read them: the `attribute`, `attributeRank` and `exactness` ranking
//! rules, the `byAttribute` proximity precision, `attributesToSearchOn` and
//! `stemming.disableOnAttributes`. With [`WordAttributeIndex::WhenNeeded`] the index builds
//! them only when its settings make one of these features usable.

use serde::{Deserialize, Serialize};
use zerodb_typed::types::{SerdeJson, Str};
use zerodb_typed::{RwTxn, TxnRead};

use crate::index::main_key;
use crate::proximity::ProximityPrecision;
use crate::{Criterion, Index};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum WordAttributeIndex {
    /// Always build the databases of the words by attribute.
    #[default]
    Always,
    /// Build them only when the settings of the index can use them.
    WhenNeeded,
}

/// Whether an index with these settings must build the databases of the words by attribute.
pub fn word_fid_docids_needed(
    mode: WordAttributeIndex,
    criteria: &[Criterion],
    proximity_precision: ProximityPrecision,
    stemming_disabled_on_attributes: bool,
) -> bool {
    mode == WordAttributeIndex::Always
        || proximity_precision == ProximityPrecision::ByAttribute
        || stemming_disabled_on_attributes
        || criteria.iter().any(|criterion| {
            matches!(
                criterion,
                Criterion::Attribute | Criterion::AttributeRank | Criterion::Exactness
            )
        })
}

impl Index {
    pub fn word_attribute_index(
        &self,
        txn: &impl TxnRead,
    ) -> zerodb_typed::Result<WordAttributeIndex> {
        self.main
            .remap_types::<Str, SerdeJson<WordAttributeIndex>>()
            .get(txn, main_key::WORD_ATTRIBUTE_INDEX)
            .map(Option::unwrap_or_default)
    }

    pub(crate) fn put_word_attribute_index(
        &self,
        txn: &mut RwTxn<'_>,
        value: WordAttributeIndex,
    ) -> zerodb_typed::Result<()> {
        self.main.remap_types::<Str, SerdeJson<WordAttributeIndex>>().put(
            txn,
            main_key::WORD_ATTRIBUTE_INDEX,
            &value,
        )
    }

    pub(crate) fn delete_word_attribute_index(
        &self,
        txn: &mut RwTxn<'_>,
    ) -> zerodb_typed::Result<bool> {
        self.main.remap_key_type::<Str>().delete(txn, main_key::WORD_ATTRIBUTE_INDEX)
    }

    /// Whether the index holds the databases of the words by attribute, given its settings.
    pub fn has_word_fid_docids(&self, txn: &impl TxnRead) -> zerodb_typed::Result<bool> {
        Ok(word_fid_docids_needed(
            self.word_attribute_index(txn)?,
            &self.criteria(txn)?,
            self.proximity_precision(txn)?.unwrap_or_default(),
            !self.stemming_disabled_attributes(txn)?.is_empty(),
        ))
    }
}
