//! The holders of touchline keys (contract §9.4, §9.9; vectors `chain_holders.json`): the client itself (one holder
//! however often it subscribes) and each live option chain. The replay and the 1000 limit use the union of every
//! holder's keys, each key counted once; the engine keeps this table under its lock.
//!
//! - The client's subscribe always sends `t` for every key given and makes the client a holder.
//! - The client's unsubscribe removes the client as a holder of the keys given and sends `u` only for those of them
//!   that no chain holds.
//! - A chain sends `t` only for keys no one held before it, and `u` only for keys it was the last holder of.
//! - A `tk` / `tf` is withheld from the client's handlers only when its key is held by a chain and not by the client.

use std::collections::{BTreeSet, HashMap, HashSet};

/// A chain holder's identity (unique per stream).
pub(crate) type HolderId = u64;

/// Receives the touchline messages of the keys its chain holds. The engine calls it on the reader task with its lock
/// held: it must only record and enqueue, never block, await, call the engine or run user code.
pub(crate) trait ChainFeed: Send + Sync {
    /// A `tk` or `tf` of `key` was merged into the stream's snapshot; `delivered` says whether it also reaches the
    /// client's handlers.
    fn touchline(&self, key: &str, delivered: bool);
}

/// The holder table; not thread-safe on its own (the engine's lock guards it).
#[derive(Debug, Default)]
pub(crate) struct HolderTable {
    /// The keys the client holds.
    client: HashSet<String>,
    /// Each chain holder's keys.
    chains: HashMap<HolderId, BTreeSet<String>>,
    /// The number of holders of each held key (the client counts once); a key with no holder is absent.
    refs: HashMap<String, usize>,
}

impl HolderTable {
    /// Whether any chain holds a key (a stream without chains takes no other step on its tick path).
    pub(crate) fn has_chains(&self) -> bool {
        !self.chains.is_empty()
    }

    /// Whether some holder holds `key`.
    #[cfg(test)]
    pub(crate) fn held(&self, key: &str) -> bool {
        self.refs.contains_key(key)
    }

    /// Whether at least one chain holds `key`.
    pub(crate) fn chain_holds(&self, key: &str) -> bool {
        let n = self.refs.get(key).copied().unwrap_or(0);
        let client = usize::from(self.client.contains(key));
        n > client
    }

    /// Whether a touchline message of `key` reaches the client's handlers: the client holds it, or no chain does.
    pub(crate) fn delivers(&self, key: &str) -> bool {
        self.client.contains(key) || !self.chain_holds(key)
    }

    /// Makes the client a holder of `keys`.
    pub(crate) fn client_add(&mut self, keys: &[String]) {
        for k in keys {
            if self.client.insert(k.clone()) {
                *self.refs.entry(k.clone()).or_default() += 1;
            }
        }
    }

    /// Removes the client as a holder of `keys` and returns those of them that no chain holds (the keys to send `u`
    /// for), in order.
    pub(crate) fn client_remove(&mut self, keys: &[String]) -> Vec<String> {
        let mut out = Vec::new();
        for k in keys {
            if self.client.remove(k) {
                self.unref(k);
            }
            if !self.chain_holds(k) {
                out.push(k.clone());
            }
        }
        out
    }

    /// Makes `holder` a holder of `keys` and returns the keys that had no holder before (the keys to send `t` for),
    /// in order.
    pub(crate) fn acquire(&mut self, holder: HolderId, keys: &[String]) -> Vec<String> {
        let mine = self.chains.entry(holder).or_default();
        let mut first = Vec::new();
        for k in keys {
            if !mine.insert(k.clone()) {
                continue;
            }
            let n = self.refs.entry(k.clone()).or_default();
            if *n == 0 {
                first.push(k.clone());
            }
            *n += 1;
        }
        if mine.is_empty() {
            self.chains.remove(&holder);
        }
        first
    }

    /// Removes `holder` as a holder of `keys` and returns the keys left without a holder (the keys to send `u` for),
    /// in order. Keys `holder` does not hold are ignored.
    pub(crate) fn release(&mut self, holder: HolderId, keys: &[String]) -> Vec<String> {
        let Some(mine) = self.chains.get_mut(&holder) else {
            return Vec::new();
        };
        let mut gone = Vec::new();
        for k in keys {
            if mine.remove(k) {
                gone.push(k.clone());
            }
        }
        if mine.is_empty() {
            self.chains.remove(&holder);
        }
        gone.into_iter().filter(|k| self.unref(k)).collect()
    }

    /// Forgets every chain holder and its keys without returning any (the stream is ending: nothing is sent); returns
    /// the keys left without a holder.
    pub(crate) fn drop_chains(&mut self) -> Vec<String> {
        let chains = std::mem::take(&mut self.chains);
        let mut gone = Vec::new();
        for k in chains.into_values().flatten() {
            if self.unref(&k) {
                gone.push(k);
            }
        }
        gone
    }

    /// Whether `holder` holds `key`.
    pub(crate) fn holds(&self, holder: HolderId, key: &str) -> bool {
        self.chains
            .get(&holder)
            .is_some_and(|keys| keys.contains(key))
    }

    /// The keys `holder` holds, sorted.
    pub(crate) fn held_by(&self, holder: HolderId) -> Vec<String> {
        self.chains
            .get(&holder)
            .map(|keys| keys.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Drops one holder of `k`; `true` when it has none left.
    fn unref(&mut self, k: &str) -> bool {
        let Some(n) = self.refs.get_mut(k) else {
            return false;
        };
        *n = n.saturating_sub(1);
        if *n == 0 {
            self.refs.remove(k);
            return true;
        }
        false
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing
)]
mod tests {
    use super::*;

    fn keys(list: &[&str]) -> Vec<String> {
        list.iter().map(|k| (*k).to_owned()).collect()
    }

    #[test]
    fn a_key_acquired_twice_by_one_chain_counts_once() {
        let mut t = HolderTable::default();
        assert_eq!(t.acquire(1, &keys(&["A", "A", "B"])), keys(&["A", "B"]));
        assert!(t.acquire(1, &keys(&["A"])).is_empty());
        assert_eq!(t.release(1, &keys(&["A", "C"])), keys(&["A"]));
        assert_eq!(t.held_by(1), keys(&["B"]));
        assert!(t.has_chains());
        assert_eq!(t.drop_chains(), keys(&["B"]));
        assert!(!t.has_chains() && !t.held("B"));
    }

    #[test]
    fn an_empty_acquire_leaves_no_holder_and_an_unknown_release_does_nothing() {
        let mut t = HolderTable::default();
        assert!(t.acquire(1, &[]).is_empty());
        assert!(!t.has_chains());
        assert!(t.release(2, &keys(&["A"])).is_empty());
    }

    #[test]
    fn the_client_counts_once_and_withholds_nothing_it_holds() {
        let mut t = HolderTable::default();
        t.client_add(&keys(&["A", "A"]));
        t.acquire(1, &keys(&["A", "B"]));
        assert!(t.delivers("A") && !t.delivers("B") && t.delivers("C"));
        assert!(t.holds(1, "A") && !t.holds(2, "A"));
        assert_eq!(t.client_remove(&keys(&["A", "C"])), keys(&["C"]));
        assert!(!t.delivers("A"));
        assert_eq!(t.release(1, &keys(&["A", "B"])), keys(&["A", "B"]));
    }
}
