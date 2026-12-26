use std::mem;
use std::sync::Arc;

use crate::id::{Id, IdMap};

pub struct Cache {
    young: IdMap<Arc<Vec<u8>>>,
    old: IdMap<Arc<Vec<u8>>>,
    size: usize,
    limit: usize,
}

impl Cache {
    pub fn new(limit: usize) -> Self {
        Self {
            young: IdMap::default(),
            old: IdMap::default(),
            size: 0,
            limit: limit / 2,
        }
    }

    pub fn get(&mut self, id: &Id) -> Option<Arc<Vec<u8>>> {
        if let Some(raw) = self.young.get(id) {
            return Some(raw.clone());
        }
        let raw = self.old.remove(id)?;
        self.insert(*id, raw.clone());
        Some(raw)
    }

    pub fn insert(&mut self, id: Id, raw: Arc<Vec<u8>>) {
        if raw.len() > self.limit {
            return;
        }
        if self.size + raw.len() > self.limit {
            self.old = mem::take(&mut self.young);
            self.size = 0;
        }
        self.size += raw.len();
        self.young.insert(id, raw);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_is_used() {
        let mut cache = Cache::new(200);
        let hot = Id::of(b"hot");
        cache.insert(hot, Arc::new(vec![1; 10]));
        for i in 0..50u8 {
            cache.insert(Id::of(&[i]), Arc::new(vec![0; 30]));
            assert!(cache.get(&hot).is_some());
        }
        assert!(cache.get(&Id::of(&[0])).is_none());
        assert!(cache.young.len() + cache.old.len() < 10);
    }

    #[test]
    fn skips_what_does_not_fit() {
        let mut cache = Cache::new(100);
        cache.insert(Id::of(b"big"), Arc::new(vec![0; 51]));
        assert!(cache.get(&Id::of(b"big")).is_none());
    }
}
