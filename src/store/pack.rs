use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::ops::Range;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};

use crate::codec::Encoding;
use crate::fsutil::sync_dir;
use crate::id::Id;
use crate::wire::{Put, Reader};

const MAGIC: &[u8; 8] = b"tuffpack";
const VERSION: u8 = 1;
const HEADER: u64 = 9;
const TRAILER: usize = 8 + 4 + 4 + 32 + 8;
const BUFFER: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub encoding: Encoding,
    pub base: Option<Id>,
    pub offset: u64,
    pub len: u32,
    pub raw: u32,
}

pub struct Pack {
    pub id: Id,
    pub path: PathBuf,
    pub size: u64,
    pub index: PackIndex,
}

pub struct PackIndex {
    pub sequence: u64,
    pub stored: u64,
    list: Vec<u8>,
}

impl Pack {
    pub fn open(path: &Path) -> Result<Self> {
        Self::read(path).with_context(|| format!("pack {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .context("odd file name")?
            .parse()?;
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        let read = |range: Range<u64>| {
            let mut data = vec![0; (range.end - range.start) as usize];
            file.read_exact_at(&mut data, range.start)?;
            Ok(data)
        };
        ensure!(size >= HEADER + TRAILER as u64, "cut short");
        ensure!(size <= u32::MAX.into(), "too large");
        let header = read(0..HEADER)?;
        ensure!(&header[..8] == MAGIC, "not a tuff pack");
        ensure!(header[8] == VERSION, "pack version {}", header[8]);
        let tail = PackIndex::tail(size, TRAILER as u64, read)?;
        Ok(Self {
            id,
            path: path.to_owned(),
            size,
            index: PackIndex::parse(&tail, size)?,
        })
    }
}

impl PackIndex {
    pub fn tail(
        size: u64,
        guess: u64,
        read: impl Fn(Range<u64>) -> Result<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        let trailer = TRAILER as u64;
        ensure!(size >= HEADER + trailer, "cut short");
        let guess = guess.clamp(trailer, size - HEADER);
        let mut tail = read(size - guess..size)?;
        ensure!(tail.len() as u64 == guess, "cut short");
        let mut reader = Reader::new(&tail[tail.len() - TRAILER..]);
        reader.u64()?;
        let wanted = trailer + u64::from(reader.u32()?);
        ensure!(tail.ends_with(MAGIC), "cut short");
        ensure!(wanted <= size - HEADER, "index is out of bounds");
        if wanted <= guess {
            return Ok(tail.split_off((guess - wanted) as usize));
        }
        let mut whole = read(size - wanted..size - guess)?;
        whole.append(&mut tail);
        Ok(whole)
    }

    pub fn parse(tail: &[u8], size: u64) -> Result<Self> {
        let at = tail.len().checked_sub(TRAILER).context("cut short")?;
        let (index, trailer) = tail.split_at(at);
        let mut trailer = Reader::new(trailer);
        let sequence = trailer.u64()?;
        let len = trailer.u32()?;
        let raw = trailer.u32()?;
        let sum = trailer.id()?;
        ensure!(trailer.take(8)? == MAGIC, "cut short");
        ensure!(len as usize == index.len(), "index is out of bounds");
        ensure!(Id::of(index) == sum, "index is damaged");
        let list = zstd::bulk::decompress(index, raw as usize)?;
        let end = size.checked_sub(tail.len() as u64).context("cut short")?;
        let mut stored = 0;
        for entry in Entries::new(&list) {
            stored += u64::from(entry?.1.len);
        }
        let whole = HEADER + stored == end;
        ensure!(whole, "index does not match the objects");
        Ok(Self {
            sequence,
            stored,
            list,
        })
    }

    pub fn entries(&self) -> impl Iterator<Item = (Id, Entry)> {
        Entries::new(&self.list).map_while(Result::ok)
    }
}

struct Entries<'a> {
    list: Reader<'a>,
    offset: u64,
}

impl<'a> Entries<'a> {
    fn new(list: &'a [u8]) -> Self {
        Self {
            list: Reader::new(list),
            offset: HEADER,
        }
    }

    fn read(&mut self) -> Result<(Id, Entry)> {
        let list = &mut self.list;
        let id = list.id()?;
        let encoding = Encoding::from_byte(list.u8()?)?;
        let entry = Entry {
            encoding,
            base: encoding.has_base().then(|| list.id()).transpose()?,
            offset: self.offset,
            len: list.narrow()?,
            raw: list.narrow()?,
        };
        self.offset += u64::from(entry.len);
        Ok((id, entry))
    }
}

impl Iterator for Entries<'_> {
    type Item = Result<(Id, Entry)>;

    fn next(&mut self) -> Option<Self::Item> {
        (!self.list.is_empty()).then(|| self.read())
    }
}

pub struct PackWriter<W> {
    out: W,
    hasher: blake3::Hasher,
    size: u64,
    list: Vec<u8>,
}

pub struct Sealed<W> {
    pub out: W,
    pub id: Id,
    pub size: u64,
    pub index: PackIndex,
}

impl<W: Write> PackWriter<W> {
    pub fn new(out: W) -> Result<Self> {
        let mut writer = Self {
            out,
            hasher: blake3::Hasher::new(),
            size: 0,
            list: Vec::new(),
        };
        writer.write(MAGIC)?;
        writer.write(&[VERSION])?;
        Ok(writer)
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    pub fn append(&mut self, id: Id, entry: &Entry, data: &[u8]) -> Result<()> {
        let len = u32::try_from(data.len())?;
        self.write(data)?;
        self.list.put_id(&id);
        self.list.put_u8(entry.encoding as u8);
        if let Some(base) = &entry.base {
            self.list.put_id(base);
        }
        self.list.put_varint(len.into());
        self.list.put_varint(entry.raw.into());
        Ok(())
    }

    pub fn seal(mut self, sequence: u64) -> Result<Sealed<W>> {
        let stored = self.size - HEADER;
        let packed = zstd::bulk::compress(&self.list, 3)?;
        let mut trailer = Vec::with_capacity(TRAILER);
        trailer.put_u64(sequence);
        trailer.put_u32(u32::try_from(packed.len())?);
        trailer.put_u32(u32::try_from(self.list.len())?);
        trailer.put_id(&Id::of(&packed));
        trailer.put(MAGIC);
        self.write(&packed)?;
        self.write(&trailer)?;
        let index = PackIndex {
            sequence,
            stored,
            list: self.list,
        };
        Ok(Sealed {
            out: self.out,
            id: Id(*self.hasher.finalize().as_bytes()),
            size: self.size,
            index,
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.out.write_all(data)?;
        self.hasher.update(data);
        self.size += data.len() as u64;
        Ok(())
    }
}

struct Tmp(PathBuf);

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

pub struct PackFile {
    writer: PackWriter<BufWriter<File>>,
    tmp: Tmp,
}

impl PackFile {
    pub fn create(tmp: PathBuf) -> Result<Self> {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        Ok(Self {
            tmp: Tmp(tmp),
            writer: PackWriter::new(BufWriter::with_capacity(BUFFER, file))?,
        })
    }

    pub fn size(&self) -> u64 {
        self.writer.size()
    }

    pub fn append(&mut self, id: Id, entry: &Entry, data: &[u8]) -> Result<()> {
        let written = self.writer.append(id, entry, data);
        written.with_context(|| format!("writing {}", self.tmp.0.display()))
    }

    pub fn finish(self, dir: &Path, sequence: u64) -> Result<Pack> {
        let Self { writer, tmp } = self;
        let write = || -> Result<Pack> {
            let mut pack = writer.seal(sequence)?;
            pack.out.flush()?;
            pack.out.get_ref().sync_all()?;
            let path = dir.join(format!("{}.pack", pack.id));
            fs::rename(&tmp.0, &path)?;
            sync_dir(dir)?;
            Ok(Pack {
                id: pack.id,
                path,
                size: pack.size,
                index: pack.index,
            })
        };
        write().with_context(|| format!("writing {}", tmp.0.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(dir: &Path) -> Pack {
        let mut writer = PackFile::create(dir.join("a.tmp")).unwrap();
        let (a, b) = (Id::of(b"a"), Id::of(b"b"));
        let entry = |encoding, base, raw| Entry {
            encoding,
            base,
            offset: 0,
            len: 0,
            raw,
        };
        let (whole, delta) = (
            entry(Encoding::Raw, None, 5),
            entry(Encoding::Delta, Some(a), 900),
        );
        writer.append(a, &whole, b"first").unwrap();
        writer.append(b, &delta, b"second").unwrap();
        writer.finish(dir, 7).unwrap()
    }

    #[test]
    fn a_pack_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let written = sample(dir.path());
        let read = Pack::open(&written.path).unwrap();
        assert_eq!(
            (read.id, read.index.sequence, read.size),
            (written.id, 7, written.size)
        );
        assert!(read.index.entries().eq(written.index.entries()));
        assert_eq!(read.index.entries().count(), 2);
        assert_eq!(read.id, Id::of(&fs::read(&read.path).unwrap()));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn the_index_is_found_with_any_guess() {
        let dir = tempfile::tempdir().unwrap();
        let pack = sample(dir.path());
        let data = fs::read(&pack.path).unwrap();
        for guess in 0..pack.size + 9 {
            let read =
                |range: Range<u64>| Ok(data[range.start as usize..range.end as usize].to_vec());
            let tail = PackIndex::tail(pack.size, guess, read).unwrap();
            let index = PackIndex::parse(&tail, pack.size).unwrap();
            assert!(index.entries().eq(pack.index.entries()));
        }
    }

    #[test]
    fn an_unfinished_pack_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        drop(PackFile::create(dir.path().join("a.tmp")).unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn damage_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let pack = sample(dir.path());
        let good = fs::read(&pack.path).unwrap();
        for len in 0..good.len() {
            fs::write(&pack.path, &good[..len]).unwrap();
            assert!(Pack::open(&pack.path).is_err());
        }
        for at in HEADER as usize + 11..good.len() - TRAILER {
            let mut bad = good.clone();
            bad[at] ^= 1;
            fs::write(&pack.path, &bad).unwrap();
            assert!(Pack::open(&pack.path).is_err());
        }
    }
}
