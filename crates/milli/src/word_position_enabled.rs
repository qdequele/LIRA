//! The `wordPosition` setting, and when the index builds the databases of the word positions.
//!
//! `word_position_docids` and `word_prefix_position_docids` give, for each word or prefix and
//! each bucketed position, the documents that contain the word at that position. Only three
//! ranking rules read them: `attribute` and `wordPosition`, which rank by the position of the
//! words, and `exactness`, which checks that an attribute holds the query words in order.
//! With [`WordPositionIndex::WhenNeeded`] the index builds them only when its ranking rules
//! contain one of these rules.

use serde::{Deserialize, Serialize};
use zerodb_typed::types::{SerdeJson, Str};
use zerodb_typed::RwTxn;
use zerodb_typed::TxnRead;

use crate::index::main_key;
use crate::{Criterion, Index};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WordPosition {
    pub enabled: bool,
    /// When the index builds the databases of the word positions. Absent from the stored
    /// value when it is `always`, so that indexes that do not use it store what they did.
    #[serde(default, skip_serializing_if = "WordPositionIndex::is_always")]
    pub index: WordPositionIndex,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum WordPositionIndex {
    /// Build the databases of the word positions whenever the word position is enabled.
    #[default]
    Always,
    /// Build them only when a ranking rule of the index reads them.
    WhenNeeded,
}

impl WordPositionIndex {
    fn is_always(&self) -> bool {
        *self == WordPositionIndex::Always
    }
}

/// Whether an index with these settings must build the databases of the word positions.
pub fn word_position_docids_needed(word_position: WordPosition, criteria: &[Criterion]) -> bool {
    word_position.enabled
        && (word_position.index == WordPositionIndex::Always
            || criteria.iter().any(|criterion| {
                matches!(
                    criterion,
                    Criterion::Attribute | Criterion::WordPosition | Criterion::Exactness
                )
            }))
}

impl Index {
    pub fn word_position(&self, txn: &impl TxnRead) -> zerodb_typed::Result<WordPosition> {
        self.main
            .remap_types::<Str, SerdeJson<WordPosition>>()
            .get(txn, main_key::WORD_POSITION)
            .map(|option| option.unwrap_or_default())
    }

    pub(crate) fn put_word_position(
        &self,
        txn: &mut RwTxn<'_>,
        word_position: &WordPosition,
    ) -> zerodb_typed::Result<()> {
        self.main.remap_types::<Str, SerdeJson<WordPosition>>().put(
            txn,
            main_key::WORD_POSITION,
            word_position,
        )?;

        Ok(())
    }

    /// Whether the index holds the databases of the word positions, given its settings.
    pub fn has_word_position_docids(&self, txn: &impl TxnRead) -> zerodb_typed::Result<bool> {
        Ok(word_position_docids_needed(self.word_position(txn)?, &self.criteria(txn)?))
    }
}

impl Default for WordPosition {
    fn default() -> Self {
        Self { enabled: true, index: WordPositionIndex::Always }
    }
}
