use std::iter;

use hashbrown::HashTable;
use hashbrown::hash_table::Entry as Slot;
use rayon::prelude::*;

use super::pack::Entry;
use crate::codec::Encoding;
use crate::id::Id;

const NONE: u32 = u32::MAX;
pub const CHAIN_LIMIT: usize = 4096;

#[derive(Clone, Copy)]
struct Record {
    id: Id,
    base: u32,
    pack: u32,
    offset: u32,
    len: u32,
    raw: u32,
    encoding: Encoding,
}

#[derive(Default)]
pub struct Objects {
    table: HashTable<u32>,
    records: Vec<Record>,
    held: usize,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Member {
    pub root: u32,
    pub depth: u32,
    pub at: u32,
}

fn hash(id: &Id) -> u64 {
    let [a, b, c, d, e, f, g, h, ..] = id.0;
    u64::from_le_bytes([a, b, c, d, e, f, g, h])
}

impl Objects {
    pub fn len(&self) -> usize {
        self.held
    }

    pub fn is_empty(&self) -> bool {
        self.held == 0
    }

    pub fn find(&self, id: &Id) -> Option<u32> {
        let same = |&at: &u32| self.records[at as usize].id == *id;
        let at = *self.table.find(hash(id), same)?;
        self.holds(at).then_some(at)
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> {
        (0..self.records.len() as u32).filter(|&at| self.holds(at))
    }

    pub fn id(&self, at: u32) -> Id {
        self.records[at as usize].id
    }

    pub fn pack(&self, at: u32) -> u32 {
        self.records[at as usize].pack
    }

    pub fn base(&self, at: u32) -> Option<u32> {
        let base = self.records[at as usize].base;
        (base != NONE && self.holds(base)).then_some(base)
    }

    pub fn entry(&self, at: u32) -> Entry {
        let record = &self.records[at as usize];
        Entry {
            encoding: record.encoding,
            base: (record.base != NONE).then(|| self.id(record.base)),
            offset: record.offset.into(),
            len: record.len,
            raw: record.raw,
        }
    }

    pub fn chain(&self, at: u32) -> impl Iterator<Item = u32> {
        iter::successors(Some(at), |&at| self.base(at)).take(CHAIN_LIMIT)
    }

    pub fn insert(&mut self, id: Id, pack: u32, entry: &Entry) {
        let base = entry.base.map_or(NONE, |base| self.slot(base));
        let at = self.slot(id);
        self.held += usize::from(!self.holds(at));
        self.records[at as usize] = Record {
            id,
            base,
            pack,
            offset: entry.offset as u32,
            len: entry.len,
            raw: entry.raw,
            encoding: entry.encoding,
        };
    }

    pub fn retain(&mut self, keep: impl Fn(u32) -> bool) {
        for at in 0..self.records.len() as u32 {
            if self.holds(at) && !keep(self.pack(at)) {
                self.remove(at);
            }
        }
    }

    pub fn drop_orphans(&mut self) {
        let mut rooted: Vec<Option<bool>> = vec![None; self.records.len()];
        let mut path = Vec::new();
        for start in 0..self.records.len() as u32 {
            let mut at = start;
            let whole = loop {
                if let Some(known) = rooted[at as usize] {
                    break known;
                }
                if !self.holds(at) {
                    break false;
                }
                rooted[at as usize] = Some(false);
                path.push(at);
                match self.records[at as usize].base {
                    NONE => break true,
                    base => at = base,
                }
            };
            for at in path.drain(..) {
                rooted[at as usize] = Some(whole);
                if !whole {
                    self.remove(at);
                }
            }
        }
    }

    pub fn families(&self, picked: impl IntoIterator<Item = u32>) -> Vec<Member> {
        let picked: Vec<_> = picked.into_iter().collect();
        let member = |at| {
            let (depth, root) = self.chain(at).enumerate().last().unwrap_or((0, at));
            let depth = depth as u32;
            Member { root, depth, at }
        };
        let mut members: Vec<_> = picked.into_par_iter().map(member).collect();
        members.par_sort_unstable();
        members
    }

    pub fn with_bases(&self, picked: impl IntoIterator<Item = u32>) -> Numbers {
        let mut all = Numbers::default();
        for at in picked {
            for at in self.chain(at) {
                if !all.insert(at) {
                    break;
                }
            }
        }
        all
    }

    fn holds(&self, at: u32) -> bool {
        self.pack(at) != NONE
    }

    fn remove(&mut self, at: u32) {
        self.records[at as usize].pack = NONE;
        self.held -= 1;
    }

    fn slot(&mut self, id: Id) -> u32 {
        let records = &mut self.records;
        let same = |&at: &u32| records[at as usize].id == id;
        let rehash = |&at: &u32| hash(&records[at as usize].id);
        match self.table.entry(hash(&id), same, rehash) {
            Slot::Occupied(slot) => *slot.get(),
            Slot::Vacant(slot) => {
                let at = records.len() as u32;
                assert!(at < NONE, "too many objects");
                slot.insert(at);
                records.push(Record {
                    id,
                    base: NONE,
                    pack: NONE,
                    offset: 0,
                    len: 0,
                    raw: 0,
                    encoding: Encoding::Raw,
                });
                at
            }
        }
    }
}

#[derive(Clone, Default)]
pub struct Numbers {
    words: Vec<u64>,
    len: usize,
}

impl Numbers {
    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn contains(&self, at: u32) -> bool {
        let word = self.words.get(at as usize / 64);
        word.is_some_and(|word| word >> (at % 64) & 1 == 1)
    }

    pub fn insert(&mut self, at: u32) -> bool {
        let word = at as usize / 64;
        if word >= self.words.len() {
            self.words.resize(word + 1, 0);
        }
        let before = self.words[word];
        self.words[word] |= 1 << (at % 64);
        let new = self.words[word] != before;
        self.len += usize::from(new);
        new
    }

    pub fn iter(&self) -> impl Iterator<Item = u32> {
        self.words.iter().enumerate().flat_map(|(word, &bits)| {
            let next = |&bits: &u64| Some(bits & (bits - 1)).filter(|&bits| bits != 0);
            iter::successors(Some(bits).filter(|&bits| bits != 0), next)
                .map(move |bits| word as u32 * 64 + bits.trailing_zeros())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(base: Option<Id>) -> Entry {
        Entry {
            encoding: Encoding::Delta,
            base,
            offset: 9,
            len: 1,
            raw: 2,
        }
    }

    #[test]
    fn a_base_may_come_later() {
        let [a, b, c] = [b"a", b"b", b"c"].map(|raw| Id::of(raw));
        let mut objects = Objects::default();
        objects.insert(b, 0, &entry(Some(a)));
        objects.insert(c, 0, &entry(Some(b)));
        assert_eq!((objects.find(&a), objects.len()), (None, 2));
        assert_eq!(objects.chain(objects.find(&c).unwrap()).count(), 2);

        objects.insert(a, 1, &entry(None));
        objects.drop_orphans();
        let [a, b, c] = [a, b, c].map(|id| objects.find(&id).unwrap());
        assert_eq!(objects.chain(c).collect::<Vec<_>>(), [c, b, a]);
        assert_eq!(objects.entry(c).base, Some(objects.id(b)));
        let order: Vec<_> = objects
            .families([c, a, b])
            .iter()
            .map(|one| one.at)
            .collect();
        assert_eq!(order, [a, b, c]);
        assert_eq!(objects.with_bases([b]).iter().count(), 2);

        objects.retain(|pack| pack == 0);
        objects.drop_orphans();
        assert!(objects.is_empty() && objects.iter().next().is_none());
    }

    #[test]
    fn numbers_are_a_set() {
        let mut numbers = Numbers::default();
        for at in [700, 0, 63, 64, 700] {
            numbers.insert(at);
        }
        assert_eq!(numbers.iter().collect::<Vec<_>>(), [0, 63, 64, 700]);
        assert_eq!(numbers.len(), 4);
        assert!(numbers.contains(64) && !numbers.contains(65) && !numbers.contains(9999));
    }
}
