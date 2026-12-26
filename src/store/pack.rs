use std::fs::{self, File};
use std::io::{BufWriter, Write};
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
    pub sequence: u64,
    pub size: u64,
    pub entries: Vec<(Id, Entry)>,
}

impl Pack {
    pub fn open(path: PathBuf) -> Result<Self> {
        Self::read(&path).with_context(|| format!("pack {}", path.display()))
    }

    fn read(path: &Path) -> Result<Self> {
        let id = path
            .file_stem()
            .and_then(|name| name.to_str())
            .context("odd file name")?
            .parse()?;
        let file = File::open(path)?;
        let size = file.metadata()?.len();
        ensure!(size >= HEADER + TRAILER as u64, "cut short");

        let mut header = [0; HEADER as usize];
        file.read_exact_at(&mut header, 0)?;
        ensure!(&header[..8] == MAGIC, "not a tuff pack");
        ensure!(header[8] == VERSION, "pack version {}", header[8]);

        let mut trailer = [0; TRAILER];
        file.read_exact_at(&mut trailer, size - TRAILER as u64)?;
        let mut trailer = Reader::new(&trailer);
        let sequence = trailer.u64()?;
        let len = trailer.u32()?;
        let raw = trailer.u32()?;
        let sum = trailer.id()?;
        ensure!(trailer.take(8)? == MAGIC, "cut short");
        let start = (size - TRAILER as u64)
            .checked_sub(len.into())
            .filter(|&start| start >= HEADER)
            .context("index is out of bounds")?;
        let mut index = vec![0; len as usize];
        file.read_exact_at(&mut index, start)?;
        ensure!(Id::of(&index) == sum, "index is damaged");
        let index = zstd::bulk::decompress(&index, raw as usize)?;
        let entries = read_index(&index, start)?;
        Ok(Self {
            id,
            path: path.to_owned(),
            sequence,
            size,
            entries,
        })
    }
}

fn read_index(index: &[u8], end: u64) -> Result<Vec<(Id, Entry)>> {
    let mut reader = Reader::new(index);
    let mut entries = Vec::with_capacity(index.len() / 40);
    let mut offset = HEADER;
    while !reader.is_empty() {
        let id = reader.id()?;
        let encoding = Encoding::from_byte(reader.u8()?)?;
        let base = encoding.has_base().then(|| reader.id()).transpose()?;
        let len: u32 = reader.narrow()?;
        let raw = reader.narrow()?;
        let entry = Entry {
            encoding,
            base,
            offset,
            len,
            raw,
        };
        offset += u64::from(len);
        entries.push((id, entry));
    }
    ensure!(offset == end, "index does not match the objects");
    Ok(entries)
}

pub struct PackWriter {
    file: BufWriter<File>,
    tmp: PathBuf,
    hasher: blake3::Hasher,
    size: u64,
    entries: Vec<(Id, Entry)>,
}

impl PackWriter {
    pub fn create(tmp: PathBuf) -> Result<Self> {
        let file = File::create(&tmp).with_context(|| format!("creating {}", tmp.display()))?;
        let mut writer = Self {
            file: BufWriter::with_capacity(BUFFER, file),
            tmp,
            hasher: blake3::Hasher::new(),
            size: 0,
            entries: Vec::new(),
        };
        writer.write(MAGIC)?;
        writer.write(&[VERSION])?;
        Ok(writer)
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    pub fn append(
        &mut self,
        id: Id,
        encoding: Encoding,
        base: Option<Id>,
        raw: usize,
        data: &[u8],
    ) -> Result<()> {
        let entry = Entry {
            encoding,
            base,
            offset: self.size,
            len: u32::try_from(data.len())?,
            raw: u32::try_from(raw)?,
        };
        self.write(data)?;
        self.entries.push((id, entry));
        Ok(())
    }

    pub fn finish(mut self, dir: &Path, sequence: u64) -> Result<Pack> {
        let mut index = Vec::with_capacity(self.entries.len() * 40);
        for (id, entry) in &self.entries {
            index.put_id(id);
            index.put_u8(entry.encoding as u8);
            if let Some(base) = &entry.base {
                index.put_id(base);
            }
            index.put_varint(entry.len.into());
            index.put_varint(entry.raw.into());
        }
        let packed = zstd::bulk::compress(&index, 3)?;
        let mut trailer = Vec::with_capacity(TRAILER);
        trailer.put_u64(sequence);
        trailer.put_u32(u32::try_from(packed.len())?);
        trailer.put_u32(u32::try_from(index.len())?);
        trailer.put_id(&Id::of(&packed));
        trailer.put(MAGIC);
        self.write(&packed)?;
        self.write(&trailer)?;
        self.file.flush()?;
        self.file.get_ref().sync_all()?;

        let id = Id(*self.hasher.finalize().as_bytes());
        let path = dir.join(format!("{id}.pack"));
        fs::rename(&self.tmp, &path)?;
        sync_dir(dir)?;
        Ok(Pack {
            id,
            path,
            sequence,
            size: self.size,
            entries: std::mem::take(&mut self.entries),
        })
    }

    fn write(&mut self, data: &[u8]) -> Result<()> {
        self.file
            .write_all(data)
            .with_context(|| format!("writing {}", self.tmp.display()))?;
        self.hasher.update(data);
        self.size += data.len() as u64;
        Ok(())
    }
}

impl Drop for PackWriter {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.tmp);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(dir: &Path) -> Pack {
        let mut writer = PackWriter::create(dir.join("a.tmp")).unwrap();
        let (a, b) = (Id::of(b"a"), Id::of(b"b"));
        writer.append(a, Encoding::Raw, None, 5, b"first").unwrap();
        writer
            .append(b, Encoding::Delta, Some(a), 900, b"second")
            .unwrap();
        writer.finish(dir, 7).unwrap()
    }

    #[test]
    fn a_pack_reads_back() {
        let dir = tempfile::tempdir().unwrap();
        let written = sample(dir.path());
        let read = Pack::open(written.path.clone()).unwrap();
        assert_eq!(
            (read.id, read.sequence, read.size),
            (written.id, 7, written.size)
        );
        assert_eq!(read.entries, written.entries);
        assert_eq!(read.id, Id::of(&fs::read(&read.path).unwrap()));
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn an_unfinished_pack_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        drop(PackWriter::create(dir.path().join("a.tmp")).unwrap());
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn damage_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let pack = sample(dir.path());
        let good = fs::read(&pack.path).unwrap();
        for len in 0..good.len() {
            fs::write(&pack.path, &good[..len]).unwrap();
            assert!(Pack::open(pack.path.clone()).is_err());
        }
        for at in HEADER as usize + 11..good.len() - TRAILER {
            let mut bad = good.clone();
            bad[at] ^= 1;
            fs::write(&pack.path, &bad).unwrap();
            assert!(Pack::open(pack.path.clone()).is_err());
        }
    }
}
