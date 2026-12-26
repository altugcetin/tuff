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
use crate::id::{Id, IdMap, IdSet};
use crate::repo::{Repo, Snapshots, VERSION, parse_snapshot};
use crate::s3::{CONNECTIONS, Client, Gone};
use crate::store::{Entry, PackIndex, PackWriter, Sealed, Store};
use crate::sync::{self, Listing, Mode, Object};
use crate::walk::Marks;

const PACK_SIZE: u64 = 32 << 20;
const BATCH: u64 = 64 << 20;
const RANGE: u64 = 8 << 20;
const GAP: u64 = 64 << 10;
const INDEX_GUESS: u64 = 64 << 10;
const ROUNDS: usize = 4;
const STALE: Duration = Duration::from_hours(24);

pub struct Bucket {
    pub(super) client: Client,
    pub(super) pool: ThreadPool,
    pub(super) snapshots: Snapshots,
    pub(super) cache: Option<PathBuf>,
    theirs: Listing,
    texts: IdMap<String>,
    indexes: IdMap<Arc<PackIndex>>,
    shelf: Option<Shelf>,
}

pub(super) struct Shelf {
    pub packs: Vec<Stored>,
    pub objects: IdMap<At>,
    pub leftovers: Vec<Id>,
    pub now: Timestamp,
}

pub(super) struct Stored {
    pub id: Id,
    pub size: u64,
    pub modified: Timestamp,
    pub retired: Option<Timestamp>,
    pub index: Arc<PackIndex>,
}

#[derive(Clone, Copy)]
pub(super) struct At {
    pub pack: usize,
    pub entry: Entry,
    pub safe: bool,
    rank: usize,
}

struct Part<'a> {
    pack: Id,
    range: Range<u64>,
    objects: &'a [(Id, At)],
}

pub(super) fn pack_name(id: &Id) -> String {
    format!("packs/{id}.pack")
}

impl Shelf {
    fn new(packs: Vec<Stored>, leftovers: Vec<Id>, now: Timestamp) -> Self {
        let mut shelf = Self {
            packs,
            objects: IdMap::default(),
            leftovers,
            now,
        };
        let mut waiting = Vec::new();
        shelf.put(&mut waiting, true);
        shelf.put(&mut waiting, false);
        shelf
    }

    fn put(&mut self, waiting: &mut Vec<(Id, usize, Entry)>, safe: bool) {
        for (pack, stored) in self.packs.iter().enumerate() {
            if stored.retired.is_none() == safe {
                let entries = stored.index.entries.iter();
                waiting.extend(entries.map(|(id, entry)| (*id, pack, *entry)));
            }
        }
        loop {
            let before = waiting.len();
            waiting.retain(|(id, pack, entry)| {
                if self.objects.contains_key(id) {
                    return false;
                }
                let base = entry.base.as_ref();
                let fits = base.is_none_or(|base| self.objects.contains_key(base));
                if fits {
                    let at = At {
                        pack: *pack,
                        entry: *entry,
                        safe,
                        rank: self.objects.len(),
                    };
                    self.objects.insert(*id, at);
                }
                !fits
            });
            if waiting.len() == before {
                return;
            }
        }
    }

    pub fn holds(&self, id: &Id) -> bool {
        self.objects.get(id).is_some_and(|at| at.safe)
    }

    pub fn next_sequence(&self) -> u64 {
        let newest = self.packs.iter().map(|pack| pack.index.sequence).max();
        newest.map_or(1, |sequence| sequence + 1)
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
            indexes: IdMap::default(),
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
            let index = match self.indexes.get(&id) {
                Some(index) => Arc::clone(index),
                None => match self.read_index(&id, file.size)? {
                    Some(index) => Arc::new(index),
                    None => return Ok(None),
                },
            };
            Ok(Some(Stored {
                id,
                size: file.size,
                modified: file.modified,
                retired: marked.get(&id).copied(),
                index,
            }))
        });
        let mut packs = packs?;
        packs.sort_by_key(|pack| (pack.index.sequence, pack.id));
        for pack in &packs {
            marked.remove(&pack.id);
            self.indexes.insert(pack.id, Arc::clone(&pack.index));
        }
        self.tidy(&packs)?;
        let leftovers = marked.into_keys().collect();
        Ok(self.shelf.insert(Shelf::new(packs, leftovers, now)))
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

    pub(super) fn upload(&self, pack: Sealed<Vec<u8>>) -> Result<(Id, Arc<PackIndex>)> {
        self.client.put(&pack_name(&pack.id), &pack.out)?;
        let read =
            |range: Range<u64>| Ok(pack.out[range.start as usize..range.end as usize].to_vec());
        let tail = PackIndex::tail(pack.size, INDEX_GUESS, read)?;
        self.remember(&index_name(&pack.id), &tail)?;
        Ok((pack.id, Arc::new(pack.index)))
    }

    pub(super) fn learn(&mut self, packs: Vec<(Id, Arc<PackIndex>)>) {
        self.indexes.extend(packs);
    }

    fn send_packs(&mut self, repo: &Repo, ids: &[Id]) -> Result<()> {
        let store = &repo.store;
        let size = |id: &Id| store.locate(id).map_or(0, |at| at.entry.len);
        let groups = cut(ids, PACK_SIZE, size);
        let first = self.shelf()?.next_sequence();
        let send = |(sequence, ids): (u64, &[Id])| {
            let mut writer = PackWriter::new(Vec::new())?;
            for id in ids {
                store.load(id)?;
                let (entry, data) = store.read(id)?;
                writer.append(*id, &entry, &data)?;
            }
            self.upload(writer.seal(sequence)?)
        };
        let groups: Vec<_> = (first..).zip(groups).collect();
        let sent = || groups.into_par_iter().map(send).collect::<Result<_>>();
        let sent = self.pool.install(sent)?;
        self.learn(sent);
        Ok(())
    }

    fn download(&self, shelf: &Shelf, batch: &[(Id, At)]) -> Result<Vec<Object>> {
        let mut parts: Vec<Part> = Vec::new();
        let mut start = 0;
        for (at, (_, object)) in batch.iter().enumerate() {
            let entry = &object.entry;
            let end = entry.offset + u64::from(entry.len);
            let pack = shelf.packs[object.pack].id;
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
                self.client
                    .get_range(&pack_name(&part.pack), part.range.clone())?
            };
            let object = |(id, at): &(Id, At)| {
                let start = (at.entry.offset - part.range.start) as usize;
                Object {
                    id: *id,
                    entry: at.entry,
                    data: data[start..start + at.entry.len as usize].to_vec(),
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
        let mut wanted: IdMap<At> = IdMap::default();
        for id in ids {
            let mut next = Some(*id);
            while let Some(id) = next
                && !store.contains(&id)
                && let Some(at) = shelf.objects.get(&id)
                && wanted.insert(id, *at).is_none()
            {
                next = at.entry.base;
            }
        }
        let mut wanted: Vec<_> = wanted.into_iter().collect();
        wanted.sort_unstable_by_key(|(_, at)| at.rank);

        for batch in cut(&wanted, BATCH, |(_, at)| at.entry.len) {
            let objects = self.download(shelf, batch)?;
            let sizes = objects.iter().map(|object| object.data.len() as u64);
            report.size += sizes.sum::<u64>();
            report.objects += objects.len();
            sync::accept(store, objects)?;
        }
        Ok(())
    }

    fn send(&mut self, repo: &Repo, marks: Marks, report: &mut Report) -> Result<()> {
        let mut all = sync::family(&repo.store, marks.trees.into_iter().collect());
        let first: IdSet = all.iter().copied().collect();
        let objects = sync::family(&repo.store, marks.objects.into_iter().collect());
        all.extend(objects.into_iter().filter(|id| !first.contains(id)));
        for _ in 0..ROUNDS {
            let shelf = self.refresh()?;
            let missing: Vec<_> = all.iter().filter(|id| !shelf.holds(id)).copied().collect();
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

    fn pack(sequence: u64, retired: bool, objects: &[(&str, Option<&str>)]) -> Stored {
        let entry = |base: Option<&str>| Entry {
            encoding: Encoding::Raw,
            base: base.map(id),
            offset: 0,
            len: 1,
            raw: 1,
        };
        let entries = objects.iter().map(|(name, base)| (id(name), entry(*base)));
        Stored {
            id: id(&sequence.to_string()),
            size: 0,
            modified: Timestamp::now(),
            retired: retired.then(Timestamp::now),
            index: Arc::new(PackIndex {
                sequence,
                entries: entries.collect(),
            }),
        }
    }

    fn shelf(packs: Vec<Stored>) -> Shelf {
        Shelf::new(packs, Vec::new(), Timestamp::now())
    }

    #[test]
    fn concurrent_pushes_never_make_a_circle() {
        let shelf = shelf(vec![
            pack(1, false, &[("a", Some("b"))]),
            pack(1, false, &[("b", None)]),
            pack(2, false, &[("b", Some("a"))]),
            pack(2, false, &[("c", Some("lost")), ("d", Some("a"))]),
        ]);
        let base = |name: &str| shelf.objects[&id(name)].entry.base;
        assert_eq!((base("a"), base("b")), (Some(id("b")), None));
        assert_eq!(base("d"), Some(id("a")));
        assert!(!shelf.objects.contains_key(&id("c")));
        assert!(shelf.objects[&id("b")].rank < shelf.objects[&id("a")].rank);
        assert_eq!(shelf.next_sequence(), 3);
    }

    #[test]
    fn retired_packs_can_be_read_but_do_not_count() {
        let shelf = shelf(vec![
            pack(1, true, &[("a", None), ("b", None)]),
            pack(2, false, &[("b", None), ("c", Some("a"))]),
        ]);
        let holds = |name: &str| shelf.holds(&id(name));
        assert!(!holds("a") && holds("b") && !holds("c"));
        assert_eq!(shelf.objects.len(), 3);
        assert_eq!(shelf.objects[&id("b")].pack, 1);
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
