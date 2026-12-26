use std::collections::HashMap;
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, ErrorKind, Read};
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use jiff::Timestamp;
use rayon::prelude::*;

use crate::cdc;
use crate::codec::Shape;
use crate::config::Ignore;
use crate::gzip;
use crate::id::{Id, IdMap};
use crate::region::group::{self, SLOTS};
use crate::region::{Container, Format, Position, Region};
use crate::repo::{DIR, Repo, Source};
use crate::shard::Claim;
use crate::snapshot::Snapshot;
use crate::store::Base;
use crate::tree::{Entry, Meta, Node, Packing, Piece, Tree};

const TICK: Duration = Duration::from_millis(100);
const SETTLE: i64 = 2_000_000_000;
const ATTEMPTS: u32 = 8;
const SMALL: usize = 64 << 10;
const GZIP_LIMIT: u64 = 16 << 20;
const READ_AHEAD: usize = 4 * cdc::MAX;

#[derive(Default)]
pub struct Options {
    pub message: String,
    pub rescan: bool,
    pub time: Option<Timestamp>,
}

pub enum Outcome {
    Saved(Id, Box<Snapshot>),
    Unchanged(Id),
}

#[derive(Default)]
pub struct Progress {
    pub files: AtomicU64,
    pub size: AtomicU64,
    pub stop: Arc<AtomicBool>,
}

impl Progress {
    pub fn sleep(&self, time: Duration) {
        let end = Instant::now() + time;
        while Instant::now() < end && !self.stop.load(Ordering::Relaxed) {
            thread::sleep(TICK.min(time));
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
struct Unreadable(#[from] io::Error);

pub struct Scan {
    pub root: Id,
    pub trees: IdMap<Tree>,
    pub files: u64,
    pub size: u64,
    pub unread: Vec<String>,
    pub notes: Vec<String>,
}

pub fn commit(
    repo: &Repo,
    source: &Source,
    options: &Options,
    progress: &Progress,
) -> Result<(Outcome, Vec<String>)> {
    let head = repo.history(source.shard.as_deref())?.pop();
    let added = repo.store.added();
    let mut time = options.time.unwrap_or_else(Timestamp::now);
    if let Some((_, head)) = &head {
        time = time.max(head.time + Duration::from_millis(1));
    }
    let before = head.as_ref().map(|(_, snapshot)| snapshot);
    let scan = scan(repo, source, before, options.rescan, false, progress)?;
    repo.store.flush()?;

    let share = repo.config.share(source.shard.as_deref());
    if let Some((id, head)) = &head
        && head.tree == scan.root
        && head.share == share
        && head.unread == scan.unread
    {
        return Ok((Outcome::Unchanged(*id), scan.notes));
    }
    let snapshot = Snapshot {
        tree: scan.root,
        parent: head.map(|(id, _)| id),
        time,
        shard: source.shard.clone(),
        host: hostname(),
        message: options.message.clone(),
        files: scan.files,
        size: scan.size,
        added: repo.store.added() - added,
        unread: scan.unread,
        share,
    };
    let id = repo.save(&snapshot)?;
    Ok((Outcome::Saved(id, Box::new(snapshot)), scan.notes))
}

pub fn scan(
    repo: &Repo,
    source: &Source,
    before: Option<&Snapshot>,
    rescan: bool,
    dry: bool,
    progress: &Progress,
) -> Result<Scan> {
    let settled = before.map_or(i64::MIN, |snapshot| {
        let start = i64::try_from(snapshot.time.as_nanosecond()).unwrap_or(i64::MIN);
        start.saturating_sub(SETTLE)
    });
    let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let (files, size) = (load(&progress.files), load(&progress.size));
    let shard = source.shard.as_ref();
    let shard = shard.and_then(|name| repo.config.shards.get(name));
    let trim = shard.filter(|shard| shard.trim);
    let root = source.root.as_path();
    let scanner = Scanner {
        repo,
        root,
        trim: trim.map(|shard| shard.share().claim()).transpose()?,
        trimmed: AtomicU64::new(0),
        own: repo.dir.canonicalize()?,
        ignore: Ignore::new(&repo.config.exclude)?,
        settled: if rescan { i64::MIN } else { settled },
        dry,
        progress,
        trees: Mutex::default(),
        seeds: Mutex::default(),
        unread: Mutex::default(),
        notes: Mutex::default(),
    };
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    let root = pool.install(|| scanner.dir(root, before.map(|snapshot| snapshot.tree)))?;

    let sorted = |list: Mutex<Vec<String>>| {
        let mut list = list.into_inner().unwrap();
        list.sort();
        list
    };
    let trimmed = load(&scanner.trimmed);
    let mut notes = sorted(scanner.notes);
    if trimmed > 0 {
        notes.push(format!("{trimmed} chunks outside of the shard left out"));
    }
    Ok(Scan {
        root,
        trees: scanner.trees.into_inner().unwrap(),
        files: load(&progress.files) - files,
        size: load(&progress.size) - size,
        unread: sorted(scanner.unread),
        notes,
    })
}

type Seeds = HashMap<(PathBuf, OsString), Arc<OnceLock<Base>>>;

struct Scanner<'a> {
    repo: &'a Repo,
    root: &'a Path,
    trim: Option<Claim>,
    trimmed: AtomicU64,
    own: PathBuf,
    ignore: Ignore,
    settled: i64,
    dry: bool,
    progress: &'a Progress,
    trees: Mutex<IdMap<Tree>>,
    seeds: Mutex<Seeds>,
    unread: Mutex<Vec<String>>,
    notes: Mutex<Vec<String>>,
}

impl Scanner<'_> {
    fn dir(&self, path: &Path, before: Option<Id>) -> Result<Id> {
        let old = before.and_then(|id| self.repo.tree(&id).ok());
        let mut names = fs::read_dir(path)
            .and_then(|files| {
                files
                    .map(|file| Ok(file?.file_name()))
                    .collect::<io::Result<Vec<_>>>()
            })
            .map_err(Unreadable)?;
        names.sort();
        let entries = names
            .into_par_iter()
            .map(|name| self.entry(&path.join(&name), name, old.as_ref()))
            .collect::<Result<Vec<_>>>()?;
        let tree = Tree {
            entries: entries.into_iter().flatten().collect(),
        };

        let raw = tree.encode();
        if self.dry {
            let id = Id::of(&raw);
            self.trees.lock().unwrap().insert(id, tree);
            return Ok(id);
        }
        self.put(&raw, Shape::Bytes, before)
    }

    fn entry(&self, path: &Path, name: OsString, old: Option<&Tree>) -> Result<Option<Entry>> {
        if self.progress.stop.load(Ordering::Relaxed) {
            bail!("interrupted");
        }
        let short = path.strip_prefix(self.root)?;
        if short == Path::new(DIR) || path == self.own || self.ignore.matches(short) {
            return Ok(None);
        }
        let before = old.and_then(|tree| tree.find(&name));
        let found = match self.node(path, &name, before, old) {
            Ok(found) => found,
            Err(error) => {
                let Some(Unreadable(cause)) = error.downcast_ref() else {
                    return Err(error);
                };
                if cause.kind() == ErrorKind::NotFound {
                    return Ok(None);
                }
                let note = format!("{}: {cause}", short.display());
                self.notes.lock().unwrap().push(note);
                self.unread
                    .lock()
                    .unwrap()
                    .push(short.to_string_lossy().into_owned());
                return Ok(before.filter(|entry| self.stored(&entry.node)).cloned());
            }
        };
        let Some((meta, node)) = found else {
            return Ok(None);
        };
        if !matches!(node, Node::Dir(_)) {
            self.progress.files.fetch_add(1, Ordering::Relaxed);
            self.progress.size.fetch_add(node.size(), Ordering::Relaxed);
        }
        Ok(Some(Entry { name, meta, node }))
    }

    fn node(
        &self,
        path: &Path,
        name: &OsStr,
        before: Option<&Entry>,
        old: Option<&Tree>,
    ) -> Result<Option<(Meta, Node)>> {
        let stat = fs::symlink_metadata(path).map_err(Unreadable)?;
        let kind = stat.file_type();
        if kind.is_dir() {
            let before = before.and_then(|entry| match entry.node {
                Node::Dir(id) => Some(id),
                _ => None,
            });
            return Ok(Some((meta(&stat), Node::Dir(self.dir(path, before)?))));
        }
        if kind.is_symlink() {
            let target = fs::read_link(path).map_err(Unreadable)?;
            if let Ok(real) = path.canonicalize()
                && real.is_dir()
                && !real.starts_with(self.root)
            {
                let short = path.strip_prefix(self.root)?.display();
                let note = format!("{short}: only the link is saved, not {}", real.display());
                self.notes.lock().unwrap().push(note);
            }
            return Ok(Some((meta(&stat), Node::Link(target.into_os_string()))));
        }
        if !kind.is_file() {
            return Ok(None);
        }
        if let Some(before) = before
            && self.untouched(before, &stat)
        {
            return Ok(Some((meta(&stat), before.node.clone())));
        }
        let saved = match Format::of(name) {
            Some(format) if stat.len() > 0 => self.region(path, name, format, before, old),
            _ => self.file(path, name, before, old),
        };
        let saved = saved.with_context(|| format!("saving {}", path.display()))?;
        Ok(Some(saved))
    }

    fn untouched(&self, before: &Entry, stat: &Metadata) -> bool {
        matches!(before.node, Node::File { .. } | Node::Region { .. })
            && before.meta.mtime == mtime(stat)
            && before.meta.mtime < self.settled
            && before.node.size() == stat.len()
            && self.stored(&before.node)
    }

    fn stored(&self, node: &Node) -> bool {
        let store = &self.repo.store;
        match node {
            Node::Dir(id) => store.contains(id),
            _ => node.objects().all(|id| store.contains(&id)),
        }
    }

    fn region(
        &self,
        path: &Path,
        name: &OsStr,
        format: Format,
        before: Option<&Entry>,
        old: Option<&Tree>,
    ) -> Result<(Meta, Node)> {
        let (stat, decoded) = read_region(path, format)?;
        let (container, mut region) = match decoded {
            Ok(decoded) => decoded,
            Err(reason) => {
                let short = path.strip_prefix(self.root)?.display();
                let note = format!("{short}: kept as a plain file, {reason:#}");
                self.notes.lock().unwrap().push(note);
                return self.file(path, name, before, old);
            }
        };
        self.trim(path, name, &mut region)?;
        let relative = before.or_else(|| {
            let mut others = Format::EXTENSIONS.iter();
            others.find_map(|other| old?.find(Path::new(name).with_extension(other).as_os_str()))
        });
        let bases = match relative.map(|entry| &entry.node) {
            Some(Node::Region { groups, .. }) => groups,
            _ => &[][..],
        };
        let mut groups = vec![None; region.len() / SLOTS].into_boxed_slice();
        for (index, group) in groups.iter_mut().enumerate() {
            if let Some(raw) = group::pack(&region, index) {
                let base = bases.get(index).copied().flatten();
                *group = Some(self.put(&raw, Shape::Group, base)?);
            }
        }
        let node = Node::Region {
            size: stat.len(),
            container,
            groups,
        };
        Ok((meta(&stat), node))
    }

    fn trim(&self, path: &Path, name: &OsStr, region: &mut Region) -> Result<()> {
        if let Some(claim) = &self.trim
            && let Some(position) = Position::of(name)
            && claim.rank(path.strip_prefix(self.root)?).is_some()
        {
            let chunks = region.chunks().map(|(index, _)| index);
            let outside: Vec<_> = chunks
                .filter(|&index| !claim.touches(position.chunk(index)))
                .collect();
            for &index in &outside {
                region.remove(index);
            }
            let count = outside.len() as u64;
            self.trimmed.fetch_add(count, Ordering::Relaxed);
        }
        Ok(())
    }

    fn file(
        &self,
        path: &Path,
        name: &OsStr,
        before: Option<&Entry>,
        old: Option<&Tree>,
    ) -> Result<(Meta, Node)> {
        let mut file = File::open(path).map_err(Unreadable)?;
        let stat = file.metadata().map_err(Unreadable)?;
        let pieces = match before.map(|entry| &entry.node) {
            Some(Node::File { pieces, .. }) => &pieces[..],
            _ => &[],
        };

        let mut size = stat.len();
        let mut packing = Packing::Plain;
        let pieces = if size > GZIP_LIMIT {
            self.pieces(file, pieces)?
        } else {
            let mut raw = Vec::with_capacity(size as usize + 1);
            file.read_to_end(&mut raw).map_err(Unreadable)?;
            size = raw.len() as u64;
            if let Some((os, unwrapped)) = gzip::unwrap(&raw) {
                packing = Packing::Gzip { os };
                raw = unwrapped;
            }
            if pieces.is_empty() && !raw.is_empty() && raw.len() <= SMALL && !self.dry {
                vec![self.sibling(raw, path, name, old)?]
            } else {
                self.pieces(&raw[..], pieces)?
            }
        };
        if packing == Packing::Plain {
            size = pieces.iter().map(|piece| u64::from(piece.len)).sum();
        }
        let node = Node::File {
            size,
            packing,
            pieces,
        };
        Ok((meta(&stat), node))
    }

    fn pieces(&self, mut source: impl Read, old: &[Piece]) -> Result<Vec<Piece>> {
        let mut pieces = Vec::new();
        let mut buffer = Vec::new();
        let mut offset = 0;
        loop {
            let wanted = (READ_AHEAD - buffer.len()) as u64;
            let read = source.by_ref().take(wanted).read_to_end(&mut buffer);
            let ended = (read.map_err(Unreadable)? as u64) < wanted;

            let mut batch = Vec::new();
            let mut at = 0;
            while at < buffer.len() && (ended || buffer.len() - at >= cdc::MAX) {
                let len = cdc::cut(&buffer[at..]);
                batch.push((offset + at as u64, &buffer[at..at + len]));
                at += len;
            }
            let saved = batch
                .par_iter()
                .map(|(offset, raw)| {
                    let id = self.put(raw, Shape::Bytes, covering(old, *offset))?;
                    let len = raw.len() as u32;
                    Ok(Piece { id, len })
                })
                .collect::<Result<Vec<_>>>()?;
            pieces.extend(saved);
            buffer.drain(..at);
            offset += at as u64;
            if ended {
                return Ok(pieces);
            }
        }
    }

    fn sibling(
        &self,
        raw: Vec<u8>,
        path: &Path,
        name: &OsStr,
        old: Option<&Tree>,
    ) -> Result<Piece> {
        let extension = Path::new(name).extension().unwrap_or(name).to_owned();
        let dir = path.parent().unwrap_or(path).to_owned();
        let cell = {
            let mut seeds = self.seeds.lock().unwrap();
            seeds.entry((dir, extension.clone())).or_default().clone()
        };
        let len = raw.len() as u32;
        let id = Id::of(&raw);
        let seed = cell.get_or_init(|| {
            self.relative(&extension, old)
                .unwrap_or_else(|| Base::new(id, Arc::new(raw.clone()), raw.len()))
        });
        let base = (seed.id != id).then_some(seed);
        self.repo.store.put(&raw, Shape::Bytes, base)?;
        Ok(Piece { id, len })
    }

    fn relative(&self, extension: &OsStr, old: Option<&Tree>) -> Option<Base> {
        let piece = old?.entries.iter().find_map(|entry| match &entry.node {
            Node::File { pieces, .. } if pieces.len() == 1 && pieces[0].len as usize <= SMALL => {
                let same = Path::new(&entry.name).extension() == Some(extension);
                same.then_some(pieces[0])
            }
            _ => None,
        })?;
        self.repo.store.base(&piece.id).ok()?
    }

    fn put(&self, raw: &[u8], shape: Shape, base: Option<Id>) -> Result<Id> {
        let id = Id::of(raw);
        if self.dry || self.repo.store.contains(&id) {
            return Ok(id);
        }
        let base = match base {
            Some(base) => self.repo.store.base(&base).unwrap_or(None),
            None => None,
        };
        self.repo.store.put(raw, shape, base.as_ref())
    }
}

fn covering(pieces: &[Piece], offset: u64) -> Option<Id> {
    let mut end = 0;
    let piece = pieces.iter().find(|piece| {
        end += u64::from(piece.len);
        offset < end
    });
    piece.map(|piece| piece.id)
}

fn read_region(path: &Path, format: Format) -> Result<(Metadata, Result<(Container, Region)>)> {
    for attempt in 0..ATTEMPTS {
        if attempt > 0 {
            thread::sleep(Duration::from_millis(10 << attempt));
        }
        let mut file = File::open(path).map_err(Unreadable)?;
        let stat = file.metadata().map_err(Unreadable)?;
        let mut data = Vec::with_capacity(stat.len() as usize + 1);
        file.read_to_end(&mut data).map_err(Unreadable)?;
        if header_moved(&file, &data, format.header())? {
            continue;
        }
        let decoded = format.decode(&data);
        if decoded.is_ok() || version(&fs::metadata(path).map_err(Unreadable)?) == version(&stat) {
            return Ok((stat, decoded));
        }
    }
    let error = io::Error::new(ErrorKind::ResourceBusy, "keeps changing while it is read");
    Err(Unreadable(error).into())
}

fn header_moved(file: &File, data: &[u8], len: usize) -> Result<bool> {
    let mut header = vec![0; data.len().min(len)];
    match file.read_exact_at(&mut header, 0) {
        Ok(()) => Ok(header != data[..header.len()]),
        Err(error) if error.kind() == ErrorKind::UnexpectedEof => Ok(true),
        Err(error) => Err(Unreadable(error).into()),
    }
}

fn version(stat: &Metadata) -> (u64, u64, i64) {
    (stat.ino(), stat.len(), mtime(stat))
}

fn meta(stat: &Metadata) -> Meta {
    Meta {
        mode: stat.mode() & 0o7777,
        uid: stat.uid(),
        gid: stat.gid(),
        mtime: mtime(stat),
    }
}

pub fn mtime(stat: &Metadata) -> i64 {
    stat.mtime()
        .saturating_mul(1_000_000_000)
        .saturating_add(stat.mtime_nsec())
}

fn hostname() -> String {
    let name = fs::read_to_string("/proc/sys/kernel/hostname").unwrap_or_default();
    name.trim().to_owned()
}
