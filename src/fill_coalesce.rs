//! Fill-coalescing primitive used by the model layer to deduplicate concurrent lazy fills.
//!
//! Every lazy fill (tree listing for a commit, diff record set between two commits, parse
//! facts for a blob) can be triggered by multiple concurrent queries. The coordinator
//! guarantees the underlying work runs at most once per key; later arrivals block until
//! the first completes and then re-read the result from the persistent cache.
//!
//! Requirements covered: `cache.lazy.coalescing`.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::{Arc, Mutex, Once};

/// Keys used by the coordinator. One variant per lazy-fill kind so a single coordinator
/// can serve the whole model layer without risk of accidental collisions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FillKey {
    /// Tree listing for `commit_sha`.
    TreeAt(Vec<u8>),
    /// Diff records between `(from_sha, to_sha)`. `from` is `Some(parent)` except for the
    /// initial commit.
    DiffFrom {
        from: Option<Vec<u8>>,
        to: Vec<u8>,
    },
    /// Parse facts for a given blob.
    BlobFacts {
        blob: Vec<u8>,
        analyzer_id: i64,
    },
}

/// Coalesces concurrent fills of the same key to at most one execution.
///
/// Uses [`std::sync::Once`] per key so waiters block on the first executor and the
/// closure runs exactly once. The closure's side effect is assumed to be a cache write;
/// waiters re-read the cache themselves after this returns.
// r[impl cache.lazy.coalescing]
#[derive(Debug, Default)]
pub struct FillCoordinator {
    slots: Mutex<HashMap<FillKey, Arc<Once>>>,
}

impl FillCoordinator {
    pub fn new() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }

    /// Run `work` exactly once for this `key`. Concurrent callers with the same key
    /// block until the first completes.
    pub fn coalesce<F>(&self, key: FillKey, work: F)
    where
        F: FnOnce(),
    {
        let once = {
            let mut slots = self.slots.lock().unwrap();
            slots
                .entry(key)
                .or_insert_with(|| Arc::new(Once::new()))
                .clone()
        };
        once.call_once(work);
    }
}
