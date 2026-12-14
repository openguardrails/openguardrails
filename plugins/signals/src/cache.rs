//! A bounded answer cache (vllm-sr `pkg/modelservice/cache.go` keeps an LRU of 4,096 System One
//! results per model; this is the same idea, re-implemented): entries expire after a TTL and the
//! least recently used one goes first when the cache is full. Not shared across a cluster.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Entries per cache (vllm-sr's default).
pub const DEFAULT_CAPACITY: usize = 4096;

struct Entry<V> {
    value: V,
    expires: Instant,
    used: u64,
}

struct Inner<K, V> {
    map: HashMap<K, Entry<V>>,
    tick: u64,
}

/// A thread-safe LRU with expiry. Lookups take one short lock.
pub struct Cache<K, V> {
    inner: Mutex<Inner<K, V>>,
    capacity: usize,
    ttl: Duration,
}

impl<K, V> std::fmt::Debug for Cache<K, V> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let n = self.inner.lock().map(|g| g.map.len()).unwrap_or(0);
        f.debug_struct("Cache")
            .field("len", &n)
            .field("capacity", &self.capacity)
            .finish()
    }
}

impl<K: Hash + Eq + Clone, V: Clone> Cache<K, V> {
    pub fn new(capacity: usize, ttl: Duration) -> Self {
        Self {
            inner: Mutex::new(Inner {
                map: HashMap::new(),
                tick: 0,
            }),
            capacity: capacity.max(1),
            ttl,
        }
    }

    pub fn get(&self, key: &K) -> Option<V> {
        let mut g = self.inner.lock().unwrap();
        g.tick += 1;
        let tick = g.tick;
        let now = Instant::now();
        match g.map.get_mut(key) {
            Some(e) if e.expires > now => {
                e.used = tick;
                Some(e.value.clone())
            }
            Some(_) => {
                g.map.remove(key);
                None
            }
            None => None,
        }
    }

    pub fn put(&self, key: K, value: V) {
        let mut g = self.inner.lock().unwrap();
        g.tick += 1;
        let tick = g.tick;
        let now = Instant::now();
        if g.map.len() >= self.capacity && !g.map.contains_key(&key) {
            g.map.retain(|_, e| e.expires > now);
            if g.map.len() >= self.capacity
                && let Some(oldest) = g
                    .map
                    .iter()
                    .min_by_key(|(_, e)| e.used)
                    .map(|(k, _)| k.clone())
            {
                g.map.remove(&oldest);
            }
        }
        g.map.insert(
            key,
            Entry {
                value,
                expires: now + self.ttl,
                used: tick,
            },
        );
    }

    pub fn len(&self) -> usize {
        self.inner.lock().unwrap().map.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn clear(&self) {
        self.inner.lock().unwrap().map.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evicts_least_recently_used_and_expires() {
        let c = Cache::new(2, Duration::from_secs(60));
        c.put("a", 1);
        c.put("b", 2);
        assert_eq!(c.get(&"a"), Some(1));
        c.put("c", 3);
        assert_eq!(c.get(&"b"), None);
        assert_eq!((c.get(&"a"), c.get(&"c")), (Some(1), Some(3)));
        let short = Cache::new(2, Duration::from_millis(0));
        short.put("x", 1);
        assert_eq!(short.get(&"x"), None);
    }
}
