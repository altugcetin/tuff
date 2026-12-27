use std::collections::HashSet;
use std::fs;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use rayon::prelude::*;
use rayon::{ThreadPool, ThreadPoolBuilder};

use super::{Remote, Report};
use crate::config;
use crate::id::{Id, IdMap};
use crate::repo::{Repo, Snapshots, VERSION, parse_snapshot};
use crate::s3::{CONNECTIONS, Client, Gone};
use crate::store::{Entry, Numbers, Objects, PackIndex, PackWriter, Sealed, Store};
use crate::sync::{self, Listing, Mode, Object};
use crate::walk::Marks;

const PACK_SIZE: u64 = 32 << 20;
const BATCH: u64 = 64 << 20;
const RANGE: u64 = 8 << 20;
const GAP: u64 = 64 << 10;
const INDEX_GUESS: u64 = 64 << 10;
const INDEXES: usize = 16;
const ROUNDS: usize = 4;
const STALE: Duration = Duration::from_hours(24);

pub struct Bucket {
    pub(super) client: Client,
    pub(super) pool: ThreadPool,
    pub(super) snapshots: Snapshots,
    pub(super) cache: Option<PathBuf>,
    theirs: Listing,
    texts: IdMap<String>,
    pub(super) shelf: Option<Shelf>,
}

pub(super) struct Shelf {
    pub packs: Vec<Stored>,
    pub objects: Objects,
    pub leftovers: Vec<Id>,
    pub now: Timestamp,
}

pub(super) struct Stored {
    pub id: Id,
    pub size: u64,
    pub modified: Timestamp,
    pub retired: Option<Timestamp>,
    pub sequence: u64,
    pub stored: u64,
}

type Waiting = Vec<(Id, u32, Entry)>;

struct Part<'a> {
    pack: u32,
    range: Range<u64>,
    objects: &'a [u32],
}

pub(super) fn pack_name(id: &Id) -> String {
    format!("packs/{id}.pack")
}

impl Shelf {
    fn fill(
        &mut self,
        read: impl Fn(&[Stored], &[u32]) -> Result<Vec<(u32, PackIndex)>>,
    ) -> Result<()> {
        let safe = self.packs.iter().take_while(|pack| pack.retired.is_none());
        let safe = safe.count() as u32;
        let mut waiting = Vec::new();
        for numbers in [0..safe, safe..self.packs.len() as u32] {
            let numbers: Vec<_> = numbers.collect();
            for batch in numbers.chunks(INDEXES) {
                for (number, index) in read(&self.packs, batch)? {
                    for (id, entry) in index.entries() {
                        self.put(&mut waiting, id, number, entry);
                    }
                }
            }
            self.settle(&mut waiting);
        }
        Ok(())
    }

    fn put(&mut self, waiting: &mut Waiting, id: Id, pack: u32, entry: Entry) {
        if self.objects.find(&id).is_some() {
            return;
        }
        let base = entry.base.as_ref();
        if base.is_none_or(|base| self.objects.find(base).is_some()) {
            self.objects.insert(id, pack, &entry);
        } else {
            waiting.push((id, pack, entry));
        }
    }

    fn settle(&mut self, waiting: &mut Waiting) {
        loop {
            let before = waiting.len();
            for (id, pack, entry) in std::mem::take(waiting) {
                self.put(waiting, id, pack, entry);
            }
            if waiting.len() == before {
                return;
            }
        }
    }

    pub fn holds(&self, id: &Id) -> bool {
        let safe = |at| self.pack(at).retired.is_none();
        let at = self.objects.find(id);
        at.is_some_and(|at| self.objects.chain(at).all(safe))
    }

    pub fn pack(&self, at: u32) -> &Stored {
        &self.packs[self.objects.pack(at) as usize]
    }

    pub fn next_sequence(&self) -> u64 {
        let newest = self.packs.iter().map(|pack| pack.sequence).max();
        newest.map_or(1, |sequence| sequence + 1)
    }

    fn lineup(&self, wanted: &Numbers) -> Vec<u32> {
        let mut sorted: Vec<_> = wanted.iter().collect();
        sorted.sort_unstable_by_key(|&at| (self.objects.pack(at), self.objects.entry(at).offset));
        let mut done = Numbers::default();
        let mut order = Vec::with_capacity(sorted.len());
        for at in sorted {
            let from = order.len();
            let chain = self.objects.chain(at);
            order.extend(chain.take_while(|&at| wanted.contains(at) && done.insert(at)));
            order[from..].reverse();
        }
        order
    }
}

impl Bucket {
    pub fn open(
        settings: &config::Remote,
        mode: Mode,
        repo: Option<&Path>,
        moved: &Arc<AtomicU64>,
    ) -> Result<Self> {
        let client = Client::new(settings, Arc::clone(moved))?;
        let url = &settings.url;
        match client.get("version")? {
            Some(version) => ensure!(version == VERSION.as_bytes(), "{url} is from a newer tuff"),
            None if mode == Mode::Create => client.put("version", VERSION.as_bytes())?,
            None => bail!("there is no repository in {url}"),
        }
        let cache = repo.map(|repo| {
            let key = format!("{url} {}", settings.endpoint.as_deref().unwrap_or_default());
            repo.join("remotes").join(Id::of(key.as_bytes()).short())
        });
        if let Some(cache) = &cache {
            fs::create_dir_all(cache).with_context(|| format!("creating {}", cache.display()))?;
        }
        let mut bucket = Self {
            client,
            pool: ThreadPoolBuilder::new().num_threads(CONNECTIONS).build()?,
            snapshots: Vec::new(),
            cache,
            theirs: Listing::default(),
            texts: IdMap::default(),
            shelf: None,
        };
        bucket.read_listing()?;
        Ok(bucket)
    }

    fn read_listing(&mut self) -> Result<()> {
        let ids = |folder| -> Result<Vec<Id>> {
            let (files, _) = self.client.list(folder)?;
            Ok(files
                .iter()
                .filter_map(|file| file.name.parse().ok())
                .collect())
        };
        let texts = self.load_all(&ids("snapshots")?, |id| {
            let name = format!("snapshots/{id}");
            let good = |data: &[u8]| Id::of(data) == *id;
            let Some(data) = self.cached(&id.to_string(), good, || self.client.get(&name))? else {
                return Ok(None);
            };
            let text = String::from_utf8(data)?;
            let snapshot = parse_snapshot(&text).with_context(|| name.clone())?;
            Ok(Some((*id, (snapshot, text))))
        })?;
        for (id, (snapshot, text)) in texts {
            self.snapshots.push((id, snapshot));
            self.texts.insert(id, text);
        }
        self.snapshots
            .sort_by_key(|(id, snapshot)| (snapshot.time, *id));

        let (tags, _) = self.client.list("tags")?;
        let names: Vec<_> = tags.into_iter().map(|file| file.name).collect();
        let tags = self.load_all(&names, |name| {
            let Some(data) = self.client.get(&format!("tags/{name}"))? else {
                return Ok(None);
            };
            let id = std::str::from_utf8(&data)?.trim().parse();
            Ok(Some((
                name.clone(),
                id.with_context(|| format!("tag {name}"))?,
            )))
        })?;
        self.theirs = Listing::new(&self.snapshots, tags);
        Ok(())
    }

    fn load_all<T: Sync, R: Send>(
        &self,
        names: &[T],
        load: impl Fn(&T) -> Result<Option<R>> + Sync + Send,
    ) -> Result<Vec<R>> {
        let load = || {
            names
                .par_iter()
                .filter_map(|name| load(name).transpose())
                .collect()
        };
        self.pool.install(load)
    }

    fn cached(
        &self,
        name: &str,
        good: impl Fn(&[u8]) -> bool,
        load: impl FnOnce() -> Result<Option<Vec<u8>>>,
    ) -> Result<Option<Vec<u8>>> {
        let path = self.cache.as_ref().map(|cache| cache.join(name));
        if let Some(data) = path.as_ref().and_then(|path| fs::read(path).ok())
            && good(&data)
        {
            return Ok(Some(data));
        }
        let Some(data) = load()? else { return Ok(None) };
        ensure!(good(&data), "{name} arrived damaged");
        self.remember(name, &data)?;
        Ok(Some(data))
    }

    fn remember(&self, name: &str, data: &[u8]) -> Result<()> {
        let Some(cache) = &self.cache else {
            return Ok(());
        };
        let tmp = cache.join(format!("{name}.{}.tmp", std::process::id()));
        fs::write(&tmp, data)
            .and_then(|()| fs::rename(&tmp, cache.join(name)))
            .with_context(|| format!("writing to {}", cache.display()))
    }

    fn tidy(&self, packs: &[Stored]) -> Result<()> {
        let Some(cache) = &self.cache else {
            return Ok(());
        };
        let mut known: HashSet<String> = packs.iter().map(|pack| index_name(&pack.id)).collect();
        known.extend(self.snapshots.iter().map(|(id, _)| id.to_string()));
        for file in fs::read_dir(cache)? {
            let file = file?;
            let name = file.file_name().to_string_lossy().into_owned();
            let busy = name.ends_with(".tmp") || name.starts_with("trees-");
            let age = file.metadata().and_then(|meta| meta.modified());
            let age = age.map(|time| time.elapsed().unwrap_or_default());
            if known.contains(&name) || busy && age.is_ok_and(|age| age < STALE) {
                continue;
            }
            let _ = fs::remove_file(file.path()).or_else(|_| fs::remove_dir_all(file.path()));
        }
        Ok(())
    }

    pub(super) fn refresh(&mut self) -> Result<&Shelf> {
        self.shelf = None;
        let (retired, _) = self.client.list("retired")?;
        let marked = retired
            .iter()
            .filter_map(|file| Some((file.name.parse().ok()?, file.modified)));
        let mut marked: IdMap<Timestamp> = marked.collect();
        let (files, now) = self.client.list("packs")?;
        let packs = self.load_all(&files, |file| {
            let Some(id) = file
                .name
                .strip_suffix(".pack")
                .and_then(|id| id.parse().ok())
            else {
                return Ok(None);
            };
            let index = self.read_index(&id, file.size)?;
            Ok(index.map(|index| Stored {
                id,
                size: file.size,
                modified: file.modified,
                retired: marked.get(&id).copied(),
                sequence: index.sequence,
                stored: index.stored,
            }))
        });
        let mut packs = packs?;
        packs.sort_by_key(|pack| (pack.retired.is_some(), pack.sequence, pack.id));
        for pack in &packs {
            marked.remove(&pack.id);
        }
        self.tidy(&packs)?;
        let mut shelf = Shelf {
            packs,
            objects: Objects::default(),
            leftovers: marked.into_keys().collect(),
            now,
        };
        shelf.fill(|packs, numbers| {
            self.load_all(numbers, |&number| {
                let pack = &packs[number as usize];
                let index = self.read_index(&pack.id, pack.size)?;
                Ok(index.map(|index| (number, index)))
            })
        })?;
        Ok(self.shelf.insert(shelf))
    }

    fn read_index(&self, id: &Id, size: u64) -> Result<Option<PackIndex>> {
        let name = pack_name(id);
        let read = |range| self.client.get_range(&name, range);
        let good = |tail: &[u8]| PackIndex::parse(tail, size).is_ok();
        let load = || PackIndex::tail(size, INDEX_GUESS, read).map(Some);
        match self.cached(&index_name(id), good, load) {
            Ok(tail) => tail.map(|tail| PackIndex::parse(&tail, size)).transpose(),
            Err(error) if error.is::<Gone>() => Ok(None),
            Err(error) => Err(error.context(name)),
        }
    }

    pub(super) fn shelf(&mut self) -> Result<&Shelf> {
        if self.shelf.is_none() {
            self.refresh()?;
        }
        Ok(self.shelf.as_ref().unwrap())
    }

    pub(super) fn upload(&self, pack: Sealed<Vec<u8>>) -> Result<()> {
        self.client.put(&pack_name(&pack.id), &pack.out)?;
        let read =
            |range: Range<u64>| Ok(pack.out[range.start as usize..range.end as usize].to_vec());
        let tail = PackIndex::tail(pack.size, INDEX_GUESS, read)?;
        self.remember(&index_name(&pack.id), &tail)
    }

    fn send_packs(&mut self, repo: &Repo, missing: &[u32]) -> Result<()> {
        let store = &repo.store;
        let size = |&at: &u32| store.objects(|objects| objects.entry(at).len);
        let groups = cut(missing, PACK_SIZE, size);
        let first = self.shelf()?.next_sequence();
        let send = |(sequence, group): (u64, &[u32])| {
            let mut writer = PackWriter::new(Vec::new())?;
            for &at in group {
                let id = store.id(at);
                store.load(&id)?;
                let (entry, data) = store.read(&id)?;
                writer.append(id, &entry, &data)?;
            }
            self.upload(writer.seal(sequence)?)
        };
        let groups: Vec<_> = (first..).zip(groups).collect();
        let sent = || groups.into_par_iter().try_for_each(send);
        self.pool.install(sent)
    }

    fn download(&self, shelf: &Shelf, batch: &[u32]) -> Result<Vec<Object>> {
        let objects = &shelf.objects;
        let mut parts: Vec<Part> = Vec::new();
        let mut start = 0;
        for (at, &object) in batch.iter().enumerate() {
            let entry = objects.entry(object);
            let end = entry.offset + u64::from(entry.len);
            let pack = objects.pack(object);
            if let Some(part) = parts.last_mut()
                && part.pack == pack
                && (part.range.end..=part.range.end + GAP).contains(&entry.offset)
                && end - part.range.start <= RANGE
            {
                part.range.end = end;
                part.objects = &batch[start..=at];
                continue;
            }
            start = at;
            parts.push(Part {
                pack,
                range: entry.offset..end,
                objects: &batch[at..=at],
            });
        }
        let parts = self.load_all(&parts, |part| {
            let data = if part.range.is_empty() {
                Vec::new()
            } else {
                let pack = &shelf.packs[part.pack as usize].id;
                self.client
                    .get_range(&pack_name(pack), part.range.clone())?
            };
            let object = |&at: &u32| {
                let entry = objects.entry(at);
                let start = (entry.offset - part.range.start) as usize;
                Object {
                    id: objects.id(at),
                    entry,
                    data: data[start..start + entry.len as usize].to_vec(),
                }
            };
            Ok(Some(part.objects.iter().map(object).collect::<Vec<_>>()))
        })?;
        Ok(parts.into_iter().flatten().collect())
    }
}

fn cut<T>(mut items: &[T], limit: u64, size: impl Fn(&T) -> u32) -> Vec<&[T]> {
    let mut parts = Vec::new();
    while !items.is_empty() {
        let mut total = 0;
        let inside = items.iter().take_while(|item| {
            let fits = total < limit;
            total += u64::from(size(item));
            fits
        });
        let (part, rest) = items.split_at(inside.count());
        parts.push(part);
        items = rest;
    }
    parts
}

fn index_name(id: &Id) -> String {
    format!("{id}.index")
}

impl Remote for Bucket {
    fn listing(&self) -> &Listing {
        &self.theirs
    }

    fn read(&mut self, id: &Id) -> Result<String> {
        let text = self.texts.get(id);
        text.cloned().with_context(|| format!("no snapshot {id}"))
    }

    fn fetch(&mut self, store: &Store, ids: &[Id], report: &mut Report) -> Result<()> {
        self.shelf()?;
        let shelf = self.shelf.as_ref().unwrap();
        let theirs = &shelf.objects;
        let mut wanted = Numbers::default();
        for at in ids.iter().filter_map(|id| theirs.find(id)) {
            for at in theirs.chain(at) {
                if store.contains(&theirs.id(at)) || !wanted.insert(at) {
                    break;
                }
            }
        }
        for batch in cut(&shelf.lineup(&wanted), BATCH, |&at| theirs.entry(at).len) {
            let objects = self.download(shelf, batch)?;
            let sizes = objects.iter().map(|object| object.data.len() as u64);
            report.size += sizes.sum::<u64>();
            report.objects += objects.len();
            sync::accept(store, objects)?;
        }
        Ok(())
    }

    fn send(&mut self, repo: &Repo, marks: Marks, report: &mut Report) -> Result<()> {
        let store = &repo.store;
        let mut all = sync::family(store, marks.trees(repo));
        let mut first = Numbers::default();
        for &at in &all {
            first.insert(at);
        }
        let objects = sync::family(store, marks.objects.iter());
        all.extend(objects.into_iter().filter(|&at| !first.contains(at)));
        for _ in 0..ROUNDS {
            let shelf = self.refresh()?;
            let missing = all.iter().filter(|&&at| !shelf.holds(&store.id(at)));
            let missing: Vec<_> = missing.copied().collect();
            if missing.is_empty() {
                return Ok(());
            }
            self.send_packs(repo, &missing)?;
            report.count(repo, &missing);
        }
        bail!("the bucket does not keep what is sent to it")
    }

    fn send_snapshot(&mut self, repo: &Repo, id: &Id, _: &mut Report) -> Result<()> {
        let text = repo.snapshot_text(id)?;
        self.client
            .put(&format!("snapshots/{id}"), text.as_bytes())?;
        self.remember(&id.to_string(), text.as_bytes())
    }

    fn send_tag(&mut self, name: &str, id: &Id) -> Result<()> {
        self.client
            .put(&format!("tags/{name}"), format!("{id}\n").as_bytes())
    }

    fn close(self: Box<Self>) -> Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Encoding;

    fn id(name: &str) -> Id {
        Id::of(name.as_bytes())
    }

    type Listed = [(&'static str, Option<&'static str>)];

    fn shelf(packs: &[(u64, bool, &Listed)]) -> Shelf {
        let stored = |(sequence, retired, _): &(u64, bool, &Listed)| Stored {
            id: id(&sequence.to_string()),
            size: 0,
            modified: Timestamp::now(),
            retired: retired.then(Timestamp::now),
            sequence: *sequence,
            stored: 0,
        };
        let index = |listed: &Listed| {
            let mut writer = PackWriter::new(std::io::sink()).unwrap();
            for (name, base) in listed {
                let entry = Entry {
                    encoding: base.map_or(Encoding::Raw, |_| Encoding::Delta),
                    base: base.map(id),
                    offset: 0,
                    len: 1,
                    raw: 1,
                };
                writer.append(id(name), &entry, b"x").unwrap();
            }
            writer.seal(1).unwrap().index
        };
        let mut shelf = Shelf {
            packs: packs.iter().map(stored).collect(),
            objects: Objects::default(),
            leftovers: Vec::new(),
            now: Timestamp::now(),
        };
        let read = |_: &[Stored], numbers: &[u32]| {
            let listed = |&at: &u32| (at, index(packs[at as usize].2));
            Ok(numbers.iter().map(listed).collect())
        };
        shelf.fill(read).unwrap();
        shelf
    }

    #[test]
    fn concurrent_pushes_never_make_a_circle() {
        let shelf = shelf(&[
            (1, false, &[("a", Some("b"))]),
            (1, false, &[("b", None)]),
            (2, false, &[("b", Some("a"))]),
            (2, false, &[("c", Some("lost")), ("d", Some("a"))]),
        ]);
        let find = |name: &str| shelf.objects.find(&id(name));
        let [a, b, d] = ["a", "b", "d"].map(|name| find(name).unwrap());
        assert_eq!(
            (shelf.objects.base(a), shelf.objects.base(b)),
            (Some(b), None)
        );
        assert_eq!((shelf.objects.base(d), find("c")), (Some(a), None));
        let all = shelf.objects.with_bases([d]);
        assert_eq!(shelf.lineup(&all), [b, a, d]);
        assert_eq!(shelf.next_sequence(), 3);
    }

    #[test]
    fn retired_packs_can_be_read_but_do_not_count() {
        let shelf = shelf(&[
            (2, false, &[("b", None), ("c", Some("a"))]),
            (1, true, &[("a", None), ("b", None)]),
        ]);
        let holds = |name: &str| shelf.holds(&id(name));
        assert!(!holds("a") && holds("b") && !holds("c"));
        assert_eq!(shelf.objects.len(), 3);
        assert_eq!(shelf.objects.pack(shelf.objects.find(&id("b")).unwrap()), 0);
    }

    #[test]
    fn lists_are_cut_by_size() {
        let sizes = |items: &[u32]| {
            let parts = cut(items, 10, |size| *size);
            parts.iter().map(|part| part.len()).collect::<Vec<_>>()
        };
        assert_eq!(sizes(&[5, 5, 5, 20, 1, 0]), [2, 2, 2]);
        assert!(sizes(&[]).is_empty());
    }
}
