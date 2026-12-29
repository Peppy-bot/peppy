//! Per-key in-process locks used to serialize concurrent work on the same
//! directory.
//!
//! A module declares its own `static LOCKS: KeyedLocks` and keys it by
//! directory path, so two callers racing on one directory serialize while
//! callers on different ones do not. The git checkout cache keys it by
//! checkout, and the repository list and the refresh by data root. A static
//! per lock keeps its GC and contention to that lock.

use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// A lazily-initialized map from string keys to per-key mutexes. Designed to
/// live in a `static`, so construction is `const`.
pub(crate) struct KeyedLocks(OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>>);

impl KeyedLocks {
    pub(crate) const fn new() -> Self {
        Self(OnceLock::new())
    }

    /// Returns the mutex for `key`, creating it on first use.
    pub(crate) fn lock_for(&self, key: &str) -> Arc<Mutex<()>> {
        let mut map = self.0.get_or_init(|| Mutex::new(HashMap::new())).lock();
        // GC entries not currently held by any caller. `strong_count == 1`
        // means only the map still references the Arc, so no one can race on
        // rebuilding the slot (the map lock serializes all access).
        map.retain(|_, v| Arc::strong_count(v) > 1);
        Arc::clone(
            map.entry(key.to_owned())
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    }
}
