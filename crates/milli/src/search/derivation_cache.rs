//! A cache of the words a query word derives into, shared by the searches of
//! one index.
//!
//! Finding the prefix and typo derivations of a word walks the words FST and
//! the word databases. The result depends only on the word, on whether it is a
//! prefix, and on the content of the index, so it stays valid until the next
//! commit. The cache is tied to one committed transaction id: a search on a
//! newer snapshot empties it, and a search on an older one bypasses it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// The most entries the cache holds. It is emptied when it reaches this size.
const MAX_ENTRIES: usize = 8192;

/// Which derivation search an entry is the result of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DerivationKind {
    /// The words the query word is a prefix of.
    Prefix,
    /// The words at one typo of the query word.
    OneTypo,
    /// The words at one or two typos of the query word.
    OneAndTwoTypos,
}

/// The distance of a derived word from the query word.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DerivedAs {
    Prefix,
    OneTypo,
    TwoTypos,
}

/// The derived words of one search, in the order the search found them.
pub type Derivations = Arc<[(Box<str>, DerivedAs)]>;

#[derive(Default)]
struct Inner {
    txnid: u64,
    entries: HashMap<(DerivationKind, bool, Box<str>), Derivations>,
}

#[derive(Default)]
pub struct TermDerivationCache {
    inner: Mutex<Inner>,
}

impl TermDerivationCache {
    /// Returns the derivations of `word` if they were computed on the snapshot `txnid`.
    pub fn get(
        &self,
        txnid: u64,
        kind: DerivationKind,
        is_prefix: bool,
        word: &str,
    ) -> Option<Derivations> {
        let inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.txnid != txnid {
            return None;
        }
        // The key is built to avoid a lookup type that borrows the three parts;
        // query words are at most `MAX_WORD_LENGTH` bytes.
        inner.entries.get(&(kind, is_prefix, Box::from(word))).cloned()
    }

    /// Stores the derivations of `word` computed on the snapshot `txnid`.
    pub fn insert(
        &self,
        txnid: u64,
        kind: DerivationKind,
        is_prefix: bool,
        word: &str,
        derivations: Vec<(Box<str>, DerivedAs)>,
    ) {
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if txnid < inner.txnid {
            return;
        }
        if txnid > inner.txnid || inner.entries.len() >= MAX_ENTRIES {
            inner.entries.clear();
            inner.txnid = txnid;
        }
        inner.entries.insert((kind, is_prefix, Box::from(word)), derivations.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn entries_are_tied_to_one_snapshot() {
        let cache = TermDerivationCache::default();
        let words = vec![(Box::from("hello"), DerivedAs::OneTypo)];
        cache.insert(3, DerivationKind::OneTypo, false, "hallo", words.clone());
        assert!(cache.get(3, DerivationKind::OneTypo, false, "hallo").is_some());
        assert!(cache.get(3, DerivationKind::OneTypo, true, "hallo").is_none());
        assert!(cache.get(3, DerivationKind::Prefix, false, "hallo").is_none());
        // another snapshot does not see the entry
        assert!(cache.get(2, DerivationKind::OneTypo, false, "hallo").is_none());
        assert!(cache.get(4, DerivationKind::OneTypo, false, "hallo").is_none());
        // an older snapshot does not replace the entries of a newer one
        cache.insert(2, DerivationKind::OneTypo, false, "old", words.clone());
        assert!(cache.get(2, DerivationKind::OneTypo, false, "old").is_none());
        assert!(cache.get(3, DerivationKind::OneTypo, false, "hallo").is_some());
        // a newer snapshot empties the cache
        cache.insert(4, DerivationKind::OneTypo, false, "new", words);
        assert!(cache.get(3, DerivationKind::OneTypo, false, "hallo").is_none());
        assert!(cache.get(4, DerivationKind::OneTypo, false, "new").is_some());
    }
}
