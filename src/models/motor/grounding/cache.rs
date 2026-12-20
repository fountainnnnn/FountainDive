//! Cache keys exclude the observation ID. A hit belongs to the caller's current frame.

use xxhash_rust::xxh3::xxh3_64;

use crate::desktop::{NormPoint, Rect};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GroundingCacheKey {
    pub digest: u64,
    pub query: String,
    pub bounds: Rect,
}

impl GroundingCacheKey {
    pub fn new(viewport: &[u8], normalized_query: &str, bounds: Rect) -> Self {
        Self {
            digest: xxh3_64(viewport),
            query: normalized_query.to_owned(),
            bounds,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CachedGrounding {
    pub point: NormPoint,
    pub bounds: Option<Rect>,
}

struct Entry {
    key: GroundingCacheKey,
    viewport: Box<[u8]>,
    value: CachedGrounding,
}

/// A small per-adapter LRU. The front is the most recently used entry.
pub struct GroundingCache {
    capacity: usize,
    entries: std::collections::VecDeque<Entry>,
}

impl Default for GroundingCache {
    fn default() -> Self {
        Self::new(4)
    }
}

impl GroundingCache {
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: Default::default(),
        }
    }

    pub fn lookup(&mut self, key: &GroundingCacheKey, viewport: &[u8]) -> Option<CachedGrounding> {
        let index = self
            .entries
            .iter()
            .position(|e| &e.key == key && e.viewport.as_ref() == viewport)?;
        let entry = self.entries.remove(index)?;
        let value = entry.value;
        self.entries.push_front(entry);
        Some(value)
    }

    pub fn insert(&mut self, key: GroundingCacheKey, viewport: &[u8], value: CachedGrounding) {
        if self.capacity == 0 {
            return;
        }
        self.entries.retain(|entry| entry.key != key);
        if self.entries.len() == self.capacity {
            self.entries.pop_back();
        }
        self.entries.push_front(Entry {
            key,
            viewport: viewport.into(),
            value,
        });
    }
}
