mod cache;
mod index;
mod pack;

use std::collections::HashSet;
use std::fs::{self, File};
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use self::cache::Cache;
use self::index::CHAIN_LIMIT;
pub use self::index::{Member, Numbers, Objects};
use self::pack::PackFile;
pub use self::pack::{Entry, Pack, PackIndex, PackWriter, Sealed};
use crate::codec::{self, MAX_OBJECT, Packed, Shape};
use crate::fsutil::{remove_if_exists, sync_dir};
use crate::id::{Id, IdSet};

pub const MAX_DEPTH: usize = 32;

const PACK_SIZE: u64 = 256 << 20;
const CACHE_SIZE: usize = 128 << 20;
const BATCH: usize = 8;
const SMALL: usize = 64 << 10;

#[derive(Clone, Copy)]
pub struct Location {
    pub pack: u32,
    pub entry: Entry,
}

#[derive(Default)]
struct Index {
    objects: Objects,
    packs: Vec<PackInfo>,
}

#[derive(Clone)]
pub struct PackInfo {
    pub id: Id,
    pub path: PathBuf,
    pub size: u64,
    pub overhead: u64,
    sequence: u64,
}

impl Index {
    fn add(&mut self, pack: Pack) {
        let number = self.packs.len() as u32;
        let age = (pack.index.sequence, pack.id);
        for (id, entry) in pack.index.entries() {
            let rival = self.objects.find(&id).map(|at| self.objects.pack(at));
            let newer = rival.is_none_or(|rival| {
                let rival = &self.packs[rival as usize];
                (rival.sequence, rival.id) < age
            });
            if newer {
                self.objects.insert(id, number, &entry);
            }
        }
        self.packs.push(PackInfo {
            id: pack.id,
            path: pack.path,
            size: pack.size,
            overhead: pack.size - pack.index.stored,
            sequence: pack.index.sequence,
        });
    }

    fn locate(&self, id: &Id) -> Option<Location> {
        let at = self.objects.find(id)?;
        Some(Location {
            pack: self.objects.pack(at),
            entry: self.objects.entry(at),
        })
    }
}

#[derive(Default)]
struct Session {
    writer: Option<PackFile>,
    pending: IdSet,
}

#[derive(Clone)]
pub struct Base {
    pub id: Id,
    pub raw: Arc<Vec<u8>>,
    stored: usize,
}

impl Base {
    pub fn new(id: Id, raw: Arc<Vec<u8>>, stored: usize) -> Self {
        Self { id, raw, stored }
    }
}

pub struct Store {
    packs: PathBuf,
    tmp: PathBuf,
    level: i32,
    pack_size: u64,
    index: RwLock<Index>,
    session: Mutex<Session>,
    cache: Mutex<Cache>,
    added: AtomicU64,
}

impl Store {
    pub fn create(dir: &Path) -> Result<()> {
        fs::create_dir_all(dir.join("packs"))?;
        fs::create_dir_all(dir.join("tmp"))?;
        Ok(())
    }

    pub fn open(dir: &Path, level: i32) -> Result<Self> {
        let (store, broken) = Self::open_damaged(dir, level)?;
        match broken.into_iter().next() {
            Some(error) => Err(error.context("run `tuff verify --repair`")),
            None => Ok(store),
        }
    }

    pub fn open_damaged(dir: &Path, level: i32) -> Result<(Self, Vec<anyhow::Error>)> {
        let packs = dir.join("packs");
        let files = fs::read_dir(&packs)
            .and_then(|files| files.map(|file| Ok(file?.path())).collect())
            .with_context(|| format!("reading {}", packs.display()));
        let mut files: Vec<_> = files?;
        files.retain(|path| path.extension().is_some_and(|name| name == "pack"));
        files.sort();

        let mut index = Index::default();
        let mut broken = Vec::new();
        for batch in files.chunks(BATCH) {
            let opened: Vec<_> = batch.par_iter().map(|path| Pack::open(path)).collect();
            for pack in opened {
                match pack {
                    Ok(pack) => index.add(pack),
                    Err(error) => broken.push(error),
                }
            }
        }
        index.objects.drop_orphans();
        let store = Self {
            packs,
            tmp: dir.join("tmp"),
            level,
            pack_size: PACK_SIZE,
            index: RwLock::new(index),
            session: Mutex::default(),
            cache: Mutex::new(Cache::new(CACHE_SIZE)),
            added: AtomicU64::new(0),
        };
        Ok((store, broken))
    }

    pub fn clean(&self) -> Result<()> {
        for file in fs::read_dir(&self.tmp)? {
            fs::remove_file(file?.path())?;
        }
        Ok(())
    }

    pub fn added(&self) -> u64 {
        self.added.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> usize {
        self.index.read().unwrap().objects.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn locate(&self, id: &Id) -> Option<Location> {
        self.index.read().unwrap().locate(id)
    }

    pub fn find(&self, id: &Id) -> Option<u32> {
        self.index.read().unwrap().objects.find(id)
    }

    pub fn id(&self, at: u32) -> Id {
        self.index.read().unwrap().objects.id(at)
    }

    pub fn objects<T>(&self, look: impl FnOnce(&Objects) -> T) -> T {
        look(&self.index.read().unwrap().objects)
    }

    pub fn packs(&self) -> Vec<PackInfo> {
        self.index.read().unwrap().packs.clone()
    }

    pub fn contains(&self, id: &Id) -> bool {
        let session = self.session.lock().unwrap();
        session.pending.contains(id) || self.find(id).is_some()
    }

    pub fn load(&self, id: &Id) -> Result<Arc<Vec<u8>>> {
        if let Some(raw) = self.cache.lock().unwrap().get(id) {
            return Ok(raw);
        }
        let raw = self.rebuild(id).with_context(|| format!("object {id}"))?;
        let raw = Arc::new(raw);
        self.cache.lock().unwrap().insert(*id, raw.clone());
        Ok(raw)
    }

    fn rebuild(&self, id: &Id) -> Result<Vec<u8>> {
        let mut steps = Vec::new();
        let mut at = *id;
        let mut cached = None;
        loop {
            let (entry, data) = self.read(&at)?;
            steps.push((entry, data));
            ensure!(steps.len() < CHAIN_LIMIT, "delta chain does not end");
            let Some(base) = entry.base else { break };
            cached = self.cache.lock().unwrap().get(&base);
            if cached.is_some() {
                break;
            }
            at = base;
        }

        let mut raw: Option<Vec<u8>> = None;
        for (entry, data) in steps.into_iter().rev() {
            let base = raw.as_deref().or(cached.as_ref().map(|raw| raw.as_slice()));
            raw = Some(codec::unpack(
                entry.encoding,
                &data,
                entry.raw as usize,
                base,
            )?);
        }
        let raw = raw.context("object is empty")?;
        ensure!(Id::of(&raw) == *id, "content does not match its id");
        Ok(raw)
    }

    pub fn read(&self, id: &Id) -> Result<(Entry, Vec<u8>)> {
        let (entry, path) = {
            let index = self.index.read().unwrap();
            let Location { pack, entry } = index
                .locate(id)
                .with_context(|| format!("{id} is missing"))?;
            (entry, index.packs[pack as usize].path.clone())
        };
        let mut data = vec![0; entry.len as usize];
        File::open(&path)
            .and_then(|file| file.read_exact_at(&mut data, entry.offset))
            .with_context(|| format!("reading {}", path.display()))?;
        Ok((entry, data))
    }

    pub fn base(&self, id: &Id) -> Result<Option<Base>> {
        let near = self.objects(|objects| {
            let at = objects.find(id)?;
            let (depth, root) = objects.chain(at).enumerate().last()?;
            Some(objects.id(if depth < MAX_DEPTH { at } else { root }))
        });
        near.map(|id| self.exact_base(&id)).transpose()
    }

    pub fn exact_base(&self, id: &Id) -> Result<Base> {
        let stored = self.objects(|objects| {
            let root = objects.chain(objects.find(id)?).last()?;
            Some(objects.entry(root).len)
        });
        let stored = stored.with_context(|| format!("{id} is missing"))?;
        Ok(Base::new(*id, self.load(id)?, stored as usize))
    }

    pub fn put(&self, raw: &[u8], shape: Shape, base: Option<&Base>) -> Result<Id> {
        let id = Id::of(raw);
        if self.claim(id) {
            let (base, packed) = Self::encode(raw, shape, base, self.level)?;
            self.append(id, base, raw.len(), &packed)?;
        }
        Ok(id)
    }

    pub fn put_packed(&self, id: Id, entry: &Entry, data: Vec<u8>) -> Result<()> {
        if self.claim(id) {
            self.replace(id, entry, data)?;
        }
        Ok(())
    }

    pub fn replace(&self, id: Id, entry: &Entry, data: Vec<u8>) -> Result<()> {
        let packed = Packed {
            encoding: entry.encoding,
            data,
        };
        self.append(id, entry.base, entry.raw as usize, &packed)
    }

    fn claim(&self, id: Id) -> bool {
        let mut session = self.session.lock().unwrap();
        self.find(&id).is_none() && session.pending.insert(id)
    }

    pub fn encode(
        raw: &[u8],
        shape: Shape,
        base: Option<&Base>,
        level: i32,
    ) -> Result<(Option<Id>, Packed)> {
        ensure!(raw.len() <= MAX_OBJECT, "object of {} bytes", raw.len());
        let Some(base) = base else {
            return Ok((None, codec::pack(raw, shape, level)?));
        };
        let delta = codec::pack_against(raw, &base.raw, shape, level)?;
        let expected = base.stored * raw.len() / base.raw.len().max(1);
        if raw.len() > SMALL && delta.data.len() <= expected / 2 {
            return Ok((Some(base.id), delta));
        }
        let full = codec::pack(raw, shape, level)?;
        if delta.data.len() + size_of::<Id>() < full.data.len() {
            Ok((Some(base.id), delta))
        } else {
            Ok((None, full))
        }
    }

    pub fn append(&self, id: Id, base: Option<Id>, raw: usize, packed: &Packed) -> Result<()> {
        let base = base.filter(|_| packed.encoding.has_base());
        let mut session = self.session.lock().unwrap();
        if session.writer.is_none() {
            let name = format!("{}-{}.pack", std::process::id(), self.next_sequence());
            session.writer = Some(PackFile::create(self.tmp.join(name))?);
        }
        let writer = session.writer.as_mut().unwrap();
        let entry = Entry {
            encoding: packed.encoding,
            base,
            offset: 0,
            len: 0,
            raw: u32::try_from(raw)?,
        };
        writer.append(id, &entry, &packed.data)?;
        self.added
            .fetch_add(packed.data.len() as u64, Ordering::Relaxed);
        if writer.size() >= self.pack_size {
            self.finish(&mut session)?;
        }
        Ok(())
    }

    pub fn flush(&self) -> Result<()> {
        self.finish(&mut self.session.lock().unwrap())
    }

    fn finish(&self, session: &mut Session) -> Result<()> {
        if let Some(writer) = session.writer.take() {
            let pack = writer.finish(&self.packs, self.next_sequence())?;
            for (id, _) in pack.index.entries() {
                session.pending.remove(&id);
            }
            self.index.write().unwrap().add(pack);
        }
        Ok(())
    }

    pub fn drop_packs(&self, victims: &HashSet<u32>) -> Result<()> {
        let mut index = self.index.write().unwrap();
        for &victim in victims {
            remove_if_exists(&index.packs[victim as usize].path)?;
        }
        index.objects.retain(|pack| !victims.contains(&pack));
        index.objects.drop_orphans();
        for &victim in victims {
            let pack = &mut index.packs[victim as usize];
            (pack.size, pack.overhead) = (0, 0);
        }
        sync_dir(&self.packs)
    }

    fn next_sequence(&self) -> u64 {
        let index = self.index.read().unwrap();
        let newest = index.packs.iter().map(|pack| pack.sequence).max();
        newest.map_or(1, |sequence| sequence + 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Encoding;
    use crate::region::group::{self, chunk_index};
    use crate::region::testing::{nbt, noise, sample};

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        Store::create(dir.path()).unwrap();
        let store = Store::open(dir.path(), 3).unwrap();
        (dir, store)
    }

    #[test]
    fn objects_survive_a_reopen() {
        let (dir, store) = store();
        let a = store.put(b"hello", Shape::Bytes, None).unwrap();
        let b = store.put(&noise(3000), Shape::Bytes, None).unwrap();
        assert_eq!(store.put(b"hello", Shape::Bytes, None).unwrap(), a);
        assert!(store.contains(&a));
        store.flush().unwrap();

        let store = Store::open(dir.path(), 3).unwrap();
        assert_eq!(store.len(), 2);
        assert_eq!(*store.load(&a).unwrap(), b"hello");
        assert_eq!(*store.load(&b).unwrap(), noise(3000));
        assert!(store.load(&Id::of(b"other")).is_err());
    }

    #[test]
    fn unflushed_objects_are_dropped() {
        let (dir, store) = store();
        store.put(b"hello", Shape::Bytes, None).unwrap();
        drop(store);
        assert!(Store::open(dir.path(), 3).unwrap().is_empty());
        assert_eq!(fs::read_dir(dir.path().join("tmp")).unwrap().count(), 0);
    }

    #[test]
    fn chains_restart_from_their_root() {
        let (dir, store) = store();
        let mut region = sample(&[0]);
        let mut versions = Vec::new();
        for turn in 0..MAX_DEPTH * 3 {
            region.insert(chunk_index(0, turn % 5), turn as u64, 0, nbt(turn));
            let raw = group::pack(&region, 0).unwrap();
            let base = versions
                .last()
                .map(|(id, _)| store.base(id).unwrap().unwrap());
            let id = store.put(&raw, Shape::Group, base.as_ref()).unwrap();
            store.flush().unwrap();
            versions.push((id, raw));
        }
        let store = Store::open(dir.path(), 3).unwrap();
        let depth = |id| store.objects(|all| all.chain(all.find(id).unwrap()).count());
        let full = versions.iter().filter(|(id, _)| depth(id) == 1);
        assert_eq!(full.count(), 1);
        for (id, raw) in &versions {
            assert!(depth(id) <= MAX_DEPTH + 1);
            assert_eq!(*store.load(id).unwrap(), *raw);
        }
    }

    #[test]
    fn a_full_pack_starts_the_next_one() {
        let (dir, mut store) = store();
        store.pack_size = 10_000;
        for i in 0..10 {
            store.put(&noise(4000 + i), Shape::Bytes, None).unwrap();
        }
        store.flush().unwrap();
        assert_eq!(store.packs().len(), 4);
        let store = Store::open(dir.path(), 3).unwrap();
        for i in 0..10 {
            store.load(&Id::of(&noise(4000 + i))).unwrap();
        }
    }

    #[test]
    fn threads_share_a_store() {
        let (_dir, mut store) = store();
        store.pack_size = 5_000;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for i in 0..60 {
                        let id = store.put(&noise(500 + i), Shape::Bytes, None).unwrap();
                        assert!(store.contains(&id));
                    }
                });
            }
        });
        store.flush().unwrap();
        let packs = store.packs();
        let entries = packs
            .iter()
            .map(|pack| Pack::open(&pack.path).unwrap().index.entries().count());
        let listed: usize = entries.sum();
        assert_eq!((listed, store.len()), (60, 60));
    }

    #[test]
    fn deltas_without_a_root_do_not_count() {
        let (dir, store) = store();
        let [a, b, c, d] = [b"a", b"b", b"c", b"d"].map(|raw| Id::of(raw));
        let delta = Packed {
            encoding: Encoding::Delta,
            data: vec![1, 2, 3],
        };
        store.append(a, Some(b), 1, &delta).unwrap();
        store.append(b, Some(a), 1, &delta).unwrap();
        store.append(c, Some(Id::of(b"gone")), 1, &delta).unwrap();
        store.append(d, Some(c), 1, &delta).unwrap();
        let kept = store.put(b"kept", Shape::Bytes, None).unwrap();
        store.flush().unwrap();

        let store = Store::open(dir.path(), 3).unwrap();
        assert_eq!(store.len(), 1);
        assert!(store.contains(&kept));
        store.put(b"a", Shape::Bytes, None).unwrap();
        store.flush().unwrap();
        let store = Store::open(dir.path(), 3).unwrap();
        assert_eq!(*store.load(&a).unwrap(), b"a");
        assert!(store.contains(&b) && !store.contains(&d));
    }

    #[test]
    fn a_flipped_bit_is_noticed() {
        let (dir, store) = store();
        let id = store.put(&noise(3000), Shape::Bytes, None).unwrap();
        store.flush().unwrap();
        let path = store.packs()[0].path.clone();
        let mut data = fs::read(&path).unwrap();
        data[1000] ^= 1;
        fs::write(&path, data).unwrap();
        assert!(Store::open(dir.path(), 3).unwrap().load(&id).is_err());
    }
}
