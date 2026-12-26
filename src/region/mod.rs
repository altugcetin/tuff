mod anvil;
mod blinear;
pub mod group;
mod linear;
mod lz4block;

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};

use crate::wire::{Put, Reader};

pub const CHUNKS: usize = 1024;

const MAX_RAW: usize = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Anvil,
    Linear,
    BLinear,
}

impl Format {
    pub const EXTENSIONS: [&str; 4] = ["mca", "mcr", "linear", "b_linear"];

    pub fn of(name: impl AsRef<OsStr>) -> Option<Self> {
        match Path::new(name.as_ref()).extension()?.to_str()? {
            "mca" | "mcr" => Some(Self::Anvil),
            "linear" => Some(Self::Linear),
            "b_linear" => Some(Self::BLinear),
            _ => None,
        }
    }

    pub fn decode(self, data: &[u8]) -> Result<(Container, Region)> {
        match self {
            Self::Anvil => Ok((Container::Anvil, anvil::decode(data)?)),
            Self::Linear => linear::decode(data),
            Self::BLinear => blinear::decode(data),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Container {
    Anvil,
    LinearV1 {
        version: u8,
        level: u8,
        newest: u64,
    },
    LinearV2 {
        level: u8,
        newest: u64,
        grid: u8,
        position: [u8; 8],
        features: Vec<u8>,
    },
    BLinear {
        level: u8,
    },
}

impl Container {
    pub fn encode(&self, region: &Region) -> Result<Vec<u8>> {
        match self {
            Self::Anvil => anvil::encode(region),
            Self::LinearV1 {
                version,
                level,
                newest,
            } => linear::encode_v1(region, *version, *level, *newest),
            Self::LinearV2 {
                level,
                newest,
                grid,
                position,
                features,
            } => linear::encode_v2(region, *level, *newest, *grid, position, features),
            Self::BLinear { level } => blinear::encode(region, *level),
        }
    }

    pub fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Anvil, Self::Anvil)
                | (Self::LinearV1 { .. }, Self::LinearV1 { .. })
                | (Self::LinearV2 { .. }, Self::LinearV2 { .. })
                | (Self::BLinear { .. }, Self::BLinear { .. })
        )
    }

    pub fn write(&self, out: &mut Vec<u8>) {
        match self {
            Self::Anvil => out.put_u8(0),
            Self::LinearV1 {
                version,
                level,
                newest,
            } => {
                out.put(&[1, *version, *level]);
                out.put_u64(*newest);
            }
            Self::LinearV2 {
                level,
                newest,
                grid,
                position,
                features,
            } => {
                out.put(&[2, *level, *grid]);
                out.put_u64(*newest);
                out.put(position);
                out.put_bytes(features);
            }
            Self::BLinear { level } => out.put(&[3, *level]),
        }
    }

    pub fn read(reader: &mut Reader) -> Result<Self> {
        Ok(match reader.u8()? {
            0 => Self::Anvil,
            1 => Self::LinearV1 {
                version: reader.u8()?,
                level: reader.u8()?,
                newest: reader.u64()?,
            },
            2 => Self::LinearV2 {
                level: reader.u8()?,
                grid: reader.u8()?,
                newest: reader.u64()?,
                position: reader.array()?,
                features: reader.bytes()?.to_vec(),
            },
            3 => Self::BLinear {
                level: reader.u8()?,
            },
            other => bail!("unknown region container {other}"),
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Chunk<'a> {
    pub stamp: u64,
    pub scheme: u8,
    pub data: &'a [u8],
}

#[derive(Clone, Copy)]
struct Slot {
    stamp: u64,
    scheme: u8,
    buffer: usize,
    start: usize,
    end: usize,
}

pub struct Region {
    buffers: Vec<Arc<Vec<u8>>>,
    slots: Vec<Option<Slot>>,
}

impl Default for Region {
    fn default() -> Self {
        Self::new()
    }
}

impl Region {
    pub fn new() -> Self {
        Self {
            buffers: Vec::new(),
            slots: vec![None; CHUNKS],
        }
    }

    pub fn chunk(&self, index: usize) -> Option<Chunk<'_>> {
        self.slots[index].as_ref().map(|slot| Chunk {
            stamp: slot.stamp,
            scheme: slot.scheme,
            data: &self.buffers[slot.buffer][slot.start..slot.end],
        })
    }

    pub fn chunks(&self) -> impl Iterator<Item = (usize, Chunk<'_>)> {
        (0..CHUNKS).filter_map(|index| Some((index, self.chunk(index)?)))
    }

    pub fn insert(&mut self, index: usize, stamp: u64, scheme: u8, data: Vec<u8>) {
        let end = data.len();
        self.buffers.push(Arc::new(data));
        self.point(index, stamp, scheme, self.buffers.len() - 1, 0..end);
    }

    pub fn remove(&mut self, index: usize) {
        self.slots[index] = None;
    }

    fn point(
        &mut self,
        index: usize,
        stamp: u64,
        scheme: u8,
        buffer: usize,
        at: std::ops::Range<usize>,
    ) {
        self.slots[index] = Some(Slot {
            stamp,
            scheme,
            buffer,
            start: at.start,
            end: at.end,
        });
    }
}

fn unzstd(data: &[u8]) -> Result<Vec<u8>> {
    use std::io::Read;

    let mut out = Vec::with_capacity(data.len().saturating_mul(8).min(MAX_RAW));
    zstd::stream::read::Decoder::with_buffer(data)?
        .take(MAX_RAW as u64 + 1)
        .read_to_end(&mut out)?;
    ensure!(out.len() <= MAX_RAW, "unpacks to more than {MAX_RAW} bytes");
    Ok(out)
}

fn level(stored: u8) -> i32 {
    i32::from(stored).clamp(1, 22)
}

#[cfg(test)]
pub(crate) mod testing {
    use super::*;

    pub fn sample(schemes: &[u8]) -> Region {
        let mut region = Region::new();
        for index in (0..CHUNKS).filter(|index| index % 7 != 3) {
            let scheme = schemes[index % schemes.len()];
            region.insert(index, 1_700_000_000 + index as u64, scheme, nbt(index));
        }
        region
    }

    pub fn nbt(seed: usize) -> Vec<u8> {
        let mut out = vec![10, 0, 0];
        out.extend(b"\x03\x00\x04xPos");
        out.extend((seed as u32).to_be_bytes());
        out.extend(b"\x0c\x00\x04data");
        let len = 40 + seed % 300;
        out.extend((len as u32).to_be_bytes());
        let mut state = seed as u64 / 4 + 1;
        for _ in 0..len {
            state = state.wrapping_mul(0x5851_f42d_4c95_7f2d).wrapping_add(1);
            out.extend((state >> 40).to_be_bytes());
        }
        out.extend(b"\x09\x00\x04list\x0a\x00\x00\x00\x02");
        out.extend(b"\x08\x00\x02id\x00\x05stone\x00");
        out.extend(b"\x08\x00\x02id\x00\x04tuff\x01\x00\x01b\x07\x00\x00");
        out
    }

    pub fn noise(len: usize) -> Vec<u8> {
        let mut state = 1u64;
        std::iter::repeat_with(|| {
            state = state
                .wrapping_mul(0x5851_f42d_4c95_7f2d)
                .wrapping_add(0x1405_7b7e_f767_814f);
            (state >> 56) as u8
        })
        .take(len)
        .collect()
    }

    pub fn assert_same(a: &Region, b: &Region) {
        for index in 0..CHUNKS {
            assert!(a.chunk(index) == b.chunk(index), "chunk {index} differs");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats_are_told_apart_by_name() {
        assert_eq!(Format::of("r.0.0.mca"), Some(Format::Anvil));
        assert_eq!(Format::of("r.-1.2.linear"), Some(Format::Linear));
        assert_eq!(Format::of("r.-1.2.b_linear"), Some(Format::BLinear));
        assert_eq!(Format::of("r.0.0.b_linear.swp"), None);
        assert_eq!(Format::of("level.dat"), None);
    }

    #[test]
    fn containers_round_trip() {
        let all = [
            Container::Anvil,
            Container::LinearV1 {
                version: 2,
                level: 1,
                newest: 7,
            },
            Container::LinearV2 {
                level: 6,
                newest: u64::MAX,
                grid: 8,
                position: [255; 8],
                features: b"\x04tick\x00\x00\x00\x01".to_vec(),
            },
            Container::BLinear { level: 22 },
        ];
        for container in all {
            let mut out = Vec::new();
            container.write(&mut out);
            let mut reader = Reader::new(&out);
            assert_eq!(Container::read(&mut reader).unwrap(), container);
            assert!(reader.is_empty());
        }
    }
}
