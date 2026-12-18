//! A cache of the words a query word derives into, shared by the searches of
//! one index.
//!
//! Finding the prefix and typo derivations of a word walks the words FST and
//! the word databases. The result depends only on the word, on whether it is a
//! prefix, and on the content of the index. Each lookup uses a committed
//! transaction ID. Typo derivations depend only on the word dictionary and
//! can cross a commit when that dictionary is demonstrably unchanged.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use zerodb_typed::RoTxn;

use crate::Index;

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
    used_typos: bool,
    entries: HashMap<(DerivationKind, bool, Box<str>), Derivations>,
}

#[derive(Default)]
pub struct TermDerivationCache {
    inner: Mutex<Inner>,
}

impl Index {
    /// Just before commit, keep a view of the dictionary if a search used
    /// typo derivations. Never wait for a busy cache or fail a write for it.
    pub fn previous_search_snapshot(&self) -> Option<RoTxn<'_>> {
        let mut inner = self.term_derivation_cache.inner.try_lock().ok()?;
        if !std::mem::take(&mut inner.used_typos) {
            return None;
        }
        let id = inner.txnid;
        drop(inner);
        self.read_txn().ok().filter(|txn| txn.txnid() == id)
    }

    /// Neither transaction is retained. The slices compared here are both
    /// live, so pointer equality proves identity even if the map can grow.
    pub fn refresh_search_caches(&self, previous: Option<RoTxn<'_>>, current: &RoTxn<'_>) {
        if let Some(previous) = previous {
            if previous.env_ident() == self.env.ident()
                && current.env_ident() == self.env.ident()
                && previous.txnid().checked_add(1) == Some(current.txnid())
            {
                if let (Ok(before), Ok(after)) =
                    (self.words_fst(&previous), self.words_fst(current))
                {
                    let a = before.as_fst().as_bytes();
                    let b = after.as_fst().as_bytes();
                    // Bound comparisons when a large dictionary was rewritten.
                    if std::ptr::eq(a, b) || (a.len() <= 65536 && a == b) {
                        self.term_derivation_cache.reuse_typos(previous.txnid(), current.txnid());
                    }
                }
            }
        }
        self.refresh_facet_cache(current);
    }
}

impl TermDerivationCache {
    fn reuse_typos(&self, before: u64, after: u64) {
        let Ok(mut inner) = self.inner.try_lock() else { return };
        if inner.txnid == before {
            // Prefix derivations come from posting databases, not the FST.
            inner.entries.retain(|(kind, _, _), _| *kind != DerivationKind::Prefix);
            inner.txnid = after;
            inner.used_typos = false;
        }
    }

    /// Returns the derivations of `word` if valid on the snapshot `txnid`.
    pub fn get(
        &self,
        txnid: u64,
        kind: DerivationKind,
        is_prefix: bool,
        word: &str,
    ) -> Option<Derivations> {
        let mut inner = self.inner.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if inner.txnid != txnid {
            return None;
        }
        inner.used_typos |= kind != DerivationKind::Prefix;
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
            inner.used_typos = false;
        }
        inner.used_typos |= kind != DerivationKind::Prefix;
        inner.entries.insert((kind, is_prefix, Box::from(word)), derivations.into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_typos_on_an_identical_dictionary_can_follow_a_commit() {
        use meili_snap::snapshot;

        use crate::index::tests::TempIndex;
        let index = TempIndex::new();
        index
            .add_documents(documents!([
                {"id": 0, "title": "orchard"}, {"id": 1, "title": "orchard apple"}
            ]))
            .unwrap();
        let cache = &index.term_derivation_cache;
        let old = index.read_txn().unwrap();
        let derived = vec![(Box::<str>::from("orchard"), DerivedAs::OneTypo)];
        cache.insert(old.txnid(), DerivationKind::OneTypo, true, "orchad", derived.clone());
        cache.insert(old.txnid(), DerivationKind::Prefix, true, "or", Vec::new());
        let before = index.previous_search_snapshot();
        index.add_documents(documents!([{"id": 0, "title": "apple"}])).unwrap();
        let current = index.read_txn().unwrap();
        index.refresh_search_caches(before, &current);
        let typos = |id| cache.get(id, DerivationKind::OneTypo, true, "orchad");
        snapshot!(index.previous_search_snapshot().is_none(), @"true");
        snapshot!(typos(current.txnid()).is_some(), @"true");
        snapshot!(cache.get(current.txnid(), DerivationKind::Prefix, true, "or").is_none(), @"true");
        snapshot!(typos(old.txnid()).is_none(), @"true");
        let before = index.previous_search_snapshot();
        index.add_documents(documents!([{"id": 0, "title": "orchid"}])).unwrap();
        let changed = index.read_txn().unwrap();
        index.refresh_search_caches(before, &changed);
        snapshot!(typos(changed.txnid()).is_none(), @"true");
        // A search that has already populated the newer snapshot wins the race.
        cache.insert(changed.txnid(), DerivationKind::OneTypo, true, "orchad", Vec::new());
        cache.reuse_typos(current.txnid(), changed.txnid());
        snapshot!(typos(changed.txnid()).unwrap().len(), @"0");
    }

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
