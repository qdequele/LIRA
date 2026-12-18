use std::{collections::BTreeSet, ops::BitOr};

use either::Either;
use itertools::{EitherOrBoth, Itertools};

use crate::update::new::words_prefix_docids::PrefixBatch;

#[derive(Default, Debug)]
pub struct WordDelta {
    pub added: BTreeSet<String>,
    pub modified: BTreeSet<String>,
    pub deleted: BTreeSet<String>,
    /// The words whose entries changed in the other word databases, when the indexer
    /// recorded them. The prefix databases can then be updated from the changed words.
    pub other_databases: Option<OtherDatabasesChangedWords>,
}

/// The changed words of the word databases that have a prefix database,
/// apart from the word docids database.
#[derive(Default, Debug)]
pub struct OtherDatabasesChangedWords {
    pub(super) prefixes: Option<PrefixBatch>,
    pub exact_word_docids: ChangedWords,
    pub word_fid_docids: ChangedWords,
    pub word_position_docids: ChangedWords,
}

/// The words that have at least one entry written or deleted in a database.
#[derive(Default, Debug)]
pub struct ChangedWords {
    pub written: BTreeSet<String>,
    pub deleted: BTreeSet<String>,
    /// The last word registered: the entries of a word come one after the other.
    last: Option<(String, bool)>,
}

impl ChangedWords {
    /// Registers an entry of `word` as written, or as deleted.
    pub fn register(&mut self, word: &str, deleted: bool) {
        if self.last.as_ref().is_some_and(|(last, d)| last == word && *d == deleted) {
            return;
        }
        let set = if deleted { &mut self.deleted } else { &mut self.written };
        if !set.contains(word) {
            set.insert(word.to_string());
        }
        self.last = Some((word.to_string(), deleted));
    }
}

impl BitOr for ChangedWords {
    type Output = Self;

    fn bitor(mut self, rhs: Self) -> Self::Output {
        self.written.extend(rhs.written);
        self.deleted.extend(rhs.deleted);
        self.last = None;
        self
    }
}

impl WordDelta {
    /// A word can move between positions, fields or exact attributes without
    /// changing the set of documents containing it. If the other databases
    /// were not tracked, let the prefix updater take its usual fallback.
    pub(super) fn has_posting_changes(&self) -> bool {
        !self.is_empty()
            || self.other_databases.as_ref().is_none_or(|other| {
                [&other.exact_word_docids, &other.word_fid_docids, &other.word_position_docids]
                    .iter()
                    .any(|words| !words.written.is_empty() || !words.deleted.is_empty())
            })
    }

    pub fn is_empty(&self) -> bool {
        let Self { added, modified, deleted, other_databases: _ } = self;
        added.is_empty() && modified.is_empty() && deleted.is_empty()
    }

    pub fn added_or_modified_words(&self) -> impl Iterator<Item = &str> + '_ {
        itertools::merge_join_by(self.added.iter(), self.modified.iter(), |a, b| a.cmp(b))
            .map(EitherOrBoth::into_left)
            .dedup()
            .map(|s| s.as_str())
    }

    pub fn added_or_deleted_words(&self) -> impl Iterator<Item = Either<&str, &str>> + '_ {
        itertools::merge_join_by(self.added.iter(), self.deleted.iter(), |a, b| a.cmp(b))
            .filter_map(|eob| match eob {
                EitherOrBoth::Both(_, _) => None,
                EitherOrBoth::Left(added) => Some(Either::Left(added.as_str())),
                EitherOrBoth::Right(deleted) => Some(Either::Right(deleted.as_str())),
            })
            .dedup()
    }

    pub fn deleted_words(&self) -> impl Iterator<Item = &str> + '_ {
        self.deleted.iter().dedup().map(|s| s.as_str())
    }

    pub fn insert_added(&mut self, word: String) {
        self.added.insert(word);
    }

    pub fn insert_modified(&mut self, word: String) {
        self.modified.insert(word);
    }

    pub fn insert_deleted(&mut self, word: String) {
        self.deleted.insert(word);
    }
}

impl BitOr for WordDelta {
    type Output = Self;

    fn bitor(mut self, rhs: Self) -> Self::Output {
        let Self { added, modified, deleted, other_databases: _ } = &mut self;
        let Self {
            added: rhs_added,
            modified: rhs_modified,
            deleted: rhs_deleted,
            other_databases: _,
        } = rhs;

        added.extend(rhs_added);
        modified.extend(rhs_modified);
        deleted.extend(rhs_deleted);

        self
    }
}
