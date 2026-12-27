use std::io::{BufReader, BufWriter, ErrorKind, Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use rayon::prelude::*;

use crate::codec::{self, Encoding, MAX_OBJECT};
use crate::id::{Id, IdMap, IdSet};
use crate::repo::{self, Access, Repo, Snapshots};
use crate::snapshot::Snapshot;
use crate::store::{Entry, Store};
use crate::walk::Marks;
use crate::wire::{Put, Reader};

pub const IDS: usize = 1 << 16;

const VERSION: u8 = 2;
const BATCH: usize = 128 << 20;
const MAX_FRAME: usize = MAX_OBJECT + (1 << 20);

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Read = 0,
    Write = 1,
    Create = 2,
}

pub struct Object {
    pub id: Id,
    pub entry: Entry,
    pub data: Vec<u8>,
}

#[derive(Clone)]
pub struct Listed {
    pub id: Id,
    pub time: Timestamp,
    pub shard: Option<String>,
}

#[derive(Default)]
pub struct Listing {
    pub snapshots: Vec<Listed>,
    pub tags: Vec<(String, Id)>,
}

pub enum Message {
    Hello(Mode),
    Listing(Listing),
    Missing(Vec<Id>),
    Family(Vec<Id>),
    Want(Vec<Id>),
    Ids(Vec<Id>),
    Object(Object),
    End,
    Read(Id),
    Snapshot(String),
    Tag(String, Id),
    Done,
    Error(String),
}

impl Listing {
    pub fn new(snapshots: &Snapshots, tags: Vec<(String, Id)>) -> Self {
        let listed = |(id, snapshot): &(Id, Snapshot)| Listed {
            id: *id,
            time: snapshot.time,
            shard: snapshot.shard.clone(),
        };
        Self {
            snapshots: snapshots.iter().map(listed).collect(),
            tags,
        }
    }

    pub fn of(repo: &Repo) -> Result<Self> {
        Ok(Self::new(&repo.snapshots()?, repo.tags()?))
    }

    pub fn ids(&self) -> IdSet {
        self.snapshots.iter().map(|snapshot| snapshot.id).collect()
    }
}

impl Message {
    fn encode(&self) -> Result<Vec<u8>> {
        let mut out = Vec::new();
        match self {
            Self::Hello(mode) => out.put(&[0, VERSION, *mode as u8]),
            Self::Listing(listing) => {
                out.put_u8(1);
                out.put_varint(listing.snapshots.len() as u64);
                for Listed { id, time, shard } in &listing.snapshots {
                    out.put_id(id);
                    out.put_signed(time.as_nanosecond().try_into()?);
                    out.put_bytes(shard.as_deref().unwrap_or_default().as_bytes());
                }
                for (name, id) in &listing.tags {
                    out.put_id(id);
                    out.put_bytes(name.as_bytes());
                }
            }
            Self::Missing(ids) => put_ids(&mut out, 2, ids),
            Self::Family(ids) => put_ids(&mut out, 3, ids),
            Self::Want(ids) => put_ids(&mut out, 4, ids),
            Self::Ids(ids) => put_ids(&mut out, 5, ids),
            Self::Object(Object { id, entry, data }) => {
                out.reserve(data.len() + 80);
                out.put_u8(6);
                out.put_id(id);
                out.put_u8(entry.encoding as u8);
                if let Some(base) = &entry.base {
                    out.put_id(base);
                }
                out.put_u32(entry.raw);
                out.put(data);
            }
            Self::End => out.put_u8(7),
            Self::Read(id) => put_ids(&mut out, 8, std::slice::from_ref(id)),
            Self::Snapshot(text) => {
                out.put_u8(9);
                out.put(text.as_bytes());
            }
            Self::Tag(name, id) => {
                out.put_u8(10);
                out.put_id(id);
                out.put(name.as_bytes());
            }
            Self::Done => out.put_u8(11),
            Self::Error(text) => {
                out.put_u8(12);
                out.put(text.as_bytes());
            }
        }
        Ok(out)
    }

    fn decode(frame: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(frame);
        let message = match reader.u8()? {
            0 => {
                let version = reader.u8()?;
                ensure!(
                    version == VERSION,
                    "the other side speaks version {version}, not {VERSION}"
                );
                Self::Hello(match reader.u8()? {
                    0 => Mode::Read,
                    1 => Mode::Write,
                    2 => Mode::Create,
                    mode => bail!("unknown mode {mode}"),
                })
            }
            1 => {
                let mut listing = Listing::default();
                for _ in 0..reader.varint()? {
                    let id = reader.id()?;
                    let time = Timestamp::from_nanosecond(reader.signed()?.into())?;
                    let shard = String::from_utf8(reader.bytes()?.to_vec())?;
                    let shard = Some(shard).filter(|name| !name.is_empty());
                    listing.snapshots.push(Listed { id, time, shard });
                }
                while !reader.is_empty() {
                    let id = reader.id()?;
                    let name = String::from_utf8(reader.bytes()?.to_vec())?;
                    listing.tags.push((name, id));
                }
                Self::Listing(listing)
            }
            2 => Self::Missing(take_ids(&mut reader)?),
            3 => Self::Family(take_ids(&mut reader)?),
            4 => Self::Want(take_ids(&mut reader)?),
            5 => Self::Ids(take_ids(&mut reader)?),
            6 => {
                let id = reader.id()?;
                let encoding = Encoding::from_byte(reader.u8()?)?;
                let base = encoding.has_base().then(|| reader.id()).transpose()?;
                let raw = reader.u32()?;
                ensure!(raw as usize <= MAX_OBJECT, "object of {raw} bytes");
                let data = reader.take(reader.left())?.to_vec();
                let entry = Entry {
                    encoding,
                    base,
                    offset: 0,
                    len: u32::try_from(data.len())?,
                    raw,
                };
                Self::Object(Object { id, entry, data })
            }
            7 => Self::End,
            8 => Self::Read(reader.id()?),
            9 => Self::Snapshot(take_text(&mut reader)?),
            10 => {
                let id = reader.id()?;
                Self::Tag(take_text(&mut reader)?, id)
            }
            11 => Self::Done,
            12 => Self::Error(take_text(&mut reader)?),
            kind => bail!("unknown message {kind}"),
        };
        ensure!(reader.is_empty(), "message is too long");
        Ok(message)
    }
}

fn put_ids(out: &mut Vec<u8>, kind: u8, ids: &[Id]) {
    out.reserve(1 + size_of_val(ids));
    out.put_u8(kind);
    ids.iter().for_each(|id| out.put_id(id));
}

fn take_ids(reader: &mut Reader) -> Result<Vec<Id>> {
    let mut ids = Vec::with_capacity(reader.left() / size_of::<Id>());
    while !reader.is_empty() {
        ids.push(reader.id()?);
    }
    Ok(ids)
}

fn take_text(reader: &mut Reader) -> Result<String> {
    Ok(String::from_utf8(reader.take(reader.left())?.to_vec())?)
}

pub struct Link {
    input: BufReader<Box<dyn Read + Send>>,
    output: BufWriter<Box<dyn Write + Send>>,
    moved: Arc<AtomicU64>,
}

impl Link {
    pub fn new(input: impl Read + Send + 'static, output: impl Write + Send + 'static) -> Self {
        Self::counted(input, output, Arc::default())
    }

    pub fn counted(
        input: impl Read + Send + 'static,
        output: impl Write + Send + 'static,
        moved: Arc<AtomicU64>,
    ) -> Self {
        Self {
            input: BufReader::with_capacity(1 << 20, Box::new(input)),
            output: BufWriter::with_capacity(1 << 20, Box::new(output)),
            moved,
        }
    }

    pub fn ask(&mut self, message: &Message) -> Result<Message> {
        self.send(message)?;
        self.answer()
    }

    pub fn answer(&mut self) -> Result<Message> {
        self.receive()?
            .context("the other side closed the connection")
    }

    pub fn send(&mut self, message: &Message) -> Result<()> {
        self.put(message)?;
        let flushed = self.output.flush();
        self.explain(flushed)
    }

    fn put(&mut self, message: &Message) -> Result<()> {
        let frame = message.encode()?;
        self.moved.fetch_add(frame.len() as u64, Ordering::Relaxed);
        let len = u32::try_from(frame.len())?.to_le_bytes();
        let written = self
            .output
            .write_all(&len)
            .and_then(|()| self.output.write_all(&frame));
        self.explain(written)
    }

    fn explain(&mut self, written: std::io::Result<()>) -> Result<()> {
        let Err(error) = written else { return Ok(()) };
        while let Some(message) = self.receive()? {
            drop(message);
        }
        Err(error).context("the other side closed the connection")
    }

    pub fn receive(&mut self) -> Result<Option<Message>> {
        let mut len = [0; 4];
        if self.input.read(&mut len[..1])? == 0 {
            return Ok(None);
        }
        let cut = |error: std::io::Error| match error.kind() {
            ErrorKind::UnexpectedEof => anyhow::anyhow!("the connection broke off"),
            _ => error.into(),
        };
        self.input.read_exact(&mut len[1..]).map_err(cut)?;
        let len = u32::from_le_bytes(len) as usize;
        ensure!(len <= MAX_FRAME, "message of {len} bytes");
        self.moved.fetch_add(len as u64, Ordering::Relaxed);
        let mut frame = Vec::new();
        let read = (&mut self.input).take(len as u64).read_to_end(&mut frame)?;
        ensure!(read == len, "the connection broke off");
        match Message::decode(&frame)? {
            Message::Error(text) => bail!("remote: {text}"),
            message => Ok(Some(message)),
        }
    }

    pub fn send_objects(&mut self, store: &Store, ids: impl IntoIterator<Item = Id>) -> Result<()> {
        for id in ids {
            let (entry, data) = store.read(&id)?;
            self.put(&Message::Object(Object { id, entry, data }))?;
        }
        self.send(&Message::End)
    }

    pub fn receive_objects(&mut self, store: &Store, first: Option<Object>) -> Result<u64> {
        let mut batch: Vec<_> = first.into_iter().collect();
        let mut size = 0;
        let mut total = 0;
        loop {
            match self.answer() {
                Ok(Message::Object(object)) => {
                    size += object.data.len();
                    total += object.data.len() as u64;
                    batch.push(object);
                    if size >= BATCH {
                        accept(store, std::mem::take(&mut batch))?;
                        size = 0;
                    }
                }
                Ok(Message::End) => {
                    accept(store, batch)?;
                    return Ok(total);
                }
                Ok(_) => bail!("expected an object"),
                Err(error) => {
                    accept(store, batch)?;
                    return Err(error);
                }
            }
        }
    }
}

pub fn accept(store: &Store, batch: Vec<Object>) -> Result<()> {
    let mut homes: IdMap<usize> = IdMap::default();
    let mut families: Vec<Vec<Object>> = Vec::new();
    for object in batch {
        let base = object.entry.base;
        let home = base
            .and_then(|base| homes.get(&base).copied())
            .unwrap_or(families.len());
        if home == families.len() {
            families.push(Vec::new());
        }
        homes.insert(object.id, home);
        families[home].push(object);
    }
    let accepted = families
        .into_par_iter()
        .try_for_each(|family| accept_family(store, family));
    store.flush()?;
    accepted
}

fn accept_family(store: &Store, family: Vec<Object>) -> Result<()> {
    let mut children: IdMap<usize> = IdMap::default();
    for base in family.iter().filter_map(|object| object.entry.base) {
        *children.entry(base).or_default() += 1;
    }
    let mut bases: IdMap<Arc<Vec<u8>>> = IdMap::default();
    for Object { id, entry, data } in family {
        let base = match entry.base {
            Some(base) => Some(match bases.get(&base) {
                Some(raw) => raw.clone(),
                None => store.load(&base)?,
            }),
            None => None,
        };
        let against = base.as_ref().map(|raw| raw.as_slice());
        let raw = codec::unpack(entry.encoding, &data, entry.raw as usize, against)
            .with_context(|| format!("object {id} arrived damaged"))?;
        ensure!(Id::of(&raw) == id, "object {id} arrived damaged");
        store.put_packed(id, &entry, data)?;

        if let Some(base) = entry.base
            && let Some(left) = children.get_mut(&base)
        {
            *left -= 1;
            if *left == 0 {
                bases.remove(&base);
            }
        }
        if children.contains_key(&id) {
            bases.insert(id, Arc::new(raw));
        }
    }
    Ok(())
}

pub fn serve(path: &Path, mut link: Link) -> Result<()> {
    let result = answer(path, &mut link);
    if let Err(error) = &result {
        let _ = link.send(&Message::Error(format!("{error:#}")));
    }
    result
}

fn answer(path: &Path, link: &mut Link) -> Result<()> {
    let Some(Message::Hello(mode)) = link.receive()? else {
        bail!("expected a hello");
    };
    let dir = repo::locate(path)?;
    if mode == Mode::Create && !Repo::exists(&dir) {
        Repo::init(&dir)?;
    }
    let access = match mode {
        Mode::Read => Access::Read,
        Mode::Write | Mode::Create => Access::Write,
    };
    let repo = Repo::open(&dir, access)?;
    link.send(&Message::Listing(Listing::of(&repo)?))?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    let writing = access == Access::Write;
    let mut marks = Marks::default();

    while let Some(message) = link.receive()? {
        match message {
            Message::Missing(mut ids) => {
                ids.retain(|id| !repo.store.contains(id));
                link.send(&Message::Ids(ids))?;
            }
            Message::Family(ids) => {
                let ids = ids.iter().filter_map(|id| repo.store.find(id));
                let family = family(&repo.store, ids);
                let family = family.iter().map(|&at| repo.store.id(at));
                link.send(&Message::Ids(family.collect()))?;
            }
            Message::Want(ids) => link.send_objects(&repo.store, ids)?,
            Message::Read(id) => link.send(&Message::Snapshot(repo.snapshot_text(&id)?))?,
            Message::Object(first) if writing => {
                pool.install(|| link.receive_objects(&repo.store, Some(first)))?;
                link.send(&Message::Done)?;
            }
            Message::Snapshot(text) if writing => {
                let missing = marks.gaps(&repo, repo::parse_snapshot(&text)?.tree);
                if missing.is_empty() {
                    repo.save_text(&text)?;
                    link.send(&Message::Done)?;
                } else {
                    link.send(&Message::Ids(missing))?;
                }
            }
            Message::Tag(name, id) if writing => {
                repo.tag(&name, &id)?;
                link.send(&Message::Done)?;
            }
            _ => bail!("message is not allowed here"),
        }
    }
    Ok(())
}

pub fn family(store: &Store, picked: impl IntoIterator<Item = u32>) -> Vec<u32> {
    let families = store.objects(|objects| {
        let all = objects.with_bases(picked);
        objects.families(all.iter())
    });
    families.iter().map(|member| member.at).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::Shape;
    use crate::store::Base;

    fn store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        Store::create(dir.path()).unwrap();
        let store = Store::open(dir.path(), 3).unwrap();
        (dir, store)
    }

    fn object(store: &Store, id: Id) -> Object {
        let (entry, data) = store.read(&id).unwrap();
        Object { id, entry, data }
    }

    fn versions(store: &Store) -> Vec<Id> {
        let mut raw = crate::region::testing::noise(100_000);
        let mut base: Option<Base> = None;
        let ids = (0..20)
            .map(|turn| {
                raw[turn * 50] ^= 1;
                let id = store.put(&raw, Shape::Bytes, base.as_ref()).unwrap();
                base = Some(Base::new(id, Arc::new(raw.clone()), raw.len()));
                id
            })
            .collect();
        store.flush().unwrap();
        ids
    }

    #[test]
    fn families_arrive_whole() {
        let ((_a, ours), (_b, theirs)) = (store(), store());
        let ids = versions(&ours);
        let last = family(&ours, ours.find(&ids[19]));
        let last: Vec<_> = last.iter().map(|&at| ours.id(at)).collect();
        assert_eq!(last, ids);
        accept(&theirs, last.iter().map(|id| object(&ours, *id)).collect()).unwrap();
        assert_eq!(theirs.load(&ids[19]).unwrap(), ours.load(&ids[19]).unwrap());
        assert_eq!(theirs.len(), 20);
    }

    #[test]
    fn damaged_objects_are_refused() {
        let ((_a, ours), (_b, theirs)) = (store(), store());
        let ids = versions(&ours);
        let mut wrong = object(&ours, ids[1]);
        wrong.id = ids[2];
        let batch = vec![object(&ours, ids[0]), wrong];
        let error = accept(&theirs, batch).unwrap_err();
        assert!(error.to_string().contains("arrived damaged"));
        assert!(theirs.contains(&ids[0]) && !theirs.contains(&ids[2]));
        assert!(accept(&theirs, vec![object(&ours, ids[9])]).is_err());
        assert!(!theirs.contains(&ids[9]));
    }

    #[test]
    fn junk_is_refused() {
        let frames: [&[u8]; 6] = [
            b"",
            b"\x00\x09\x00",
            b"\x00\x01\x07",
            b"\x02abc",
            b"\x07extra",
            b"\xff",
        ];
        for frame in frames {
            assert!(Message::decode(frame).is_err(), "{frame:?}");
        }
        let mut link = Link::new(&b"\xff\xff\xff\xff"[..], std::io::sink());
        assert!(link.receive().is_err());
        let mut link = Link::new(&b"\x05\0\0\0ab"[..], std::io::sink());
        assert!(link.receive().is_err());
        let mut link = Link::new(&b""[..], std::io::sink());
        assert!(link.receive().unwrap().is_none());
    }
}
