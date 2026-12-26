mod anvil;
mod blinear;
mod cubic;
pub mod group;
mod linear;
mod lz4block;
mod pump;
mod scheme;
mod sector;

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Result, bail, ensure};

use crate::wire::{Put, Reader};

pub const CHUNKS: usize = 1024;

const COLUMNS: usize = 32 * 32;
const CUBES: usize = 16 * 16 * 16;

const MAX_RAW: usize = 1 << 31;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Anvil,
    Linear,
    Pump,
    Sector,
    Columns,
    Cubes,
}

impl Format {
    pub const EXTENSIONS: [&str; 9] = [
        "mca", "mcr", "linear", "b_linear", "o_linear", "pump", "sf", "2dr", "3dr",
    ];

    pub fn of(name: impl AsRef<OsStr>) -> Option<Self> {
        match Path::new(name.as_ref()).extension()?.to_str()? {
            "mca" | "mcr" => Some(Self::Anvil),
            "linear" | "b_linear" | "o_linear" => Some(Self::Linear),
            "pump" => Some(Self::Pump),
            "sf" => Some(Self::Sector),
            "2dr" => Some(Self::Columns),
            "3dr" => Some(Self::Cubes),
            _ => None,
        }
    }

    pub fn header(self) -> usize {
        match self {
            Self::Anvil => anvil::HEADER,
            Self::Linear => 0,
            Self::Pump => pump::HEADER,
            Self::Sector => sector::HEADER,
            Self::Columns => COLUMNS * 4,
            Self::Cubes => CUBES * 4,
        }
    }

    pub fn decode(self, data: &[u8]) -> Result<(Container, Region)> {
        match self {
            Self::Anvil => Ok((Container::Anvil, anvil::decode(data)?)),
            Self::Linear if blinear::starts(data) => blinear::decode(data),
            Self::Linear => linear::decode(data),
            Self::Pump => pump::decode(data),
            Self::Sector => Ok((Container::Sector, sector::decode(data)?)),
            Self::Columns => Ok((Container::Cubic, cubic::decode(data, COLUMNS)?)),
            Self::Cubes => Ok((Container::Cubic, cubic::decode(data, CUBES)?)),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position {
    format: Format,
    x: i64,
    z: i64,
}

impl Position {
    pub fn of(name: &OsStr) -> Option<Self> {
        let format = Format::of(name)?;
        let name = Path::new(name).file_stem()?.to_str()?;
        let mut parts = name.strip_prefix("r.").unwrap_or(name).split('.');
        let mut next = || parts.next()?.parse::<i32>().ok().map(i64::from);
        let x = next()?;
        if format == Format::Cubes {
            next()?;
        }
        let z = next()?;
        parts.next().is_none().then_some(Self { format, x, z })
    }

    pub fn chunk(&self, index: usize) -> (i64, i64) {
        let (side, x, z) = match self.format {
            Format::Columns => (32, index / 32, index % 32),
            Format::Cubes => (16, index / 256, index % 16),
            _ => (32, index % 32, index % CHUNKS / 32),
        };
        (self.x * side + x as i64, self.z * side + z as i64)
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
    BLinearV2 {
        level: u8,
        newest: u64,
    },
    Pump {
        position: [u8; 8],
    },
    Sector,
    Cubic,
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
            Self::BLinearV2 { level, newest } => blinear::encode_whole(region, *level, *newest),
            Self::Pump { position } => pump::encode(region, position),
            Self::Sector => sector::encode(region),
            Self::Cubic => cubic::encode(region),
        }
    }

    pub fn same_kind(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::Anvil, Self::Anvil)
                | (Self::LinearV1 { .. }, Self::LinearV1 { .. })
                | (Self::LinearV2 { .. }, Self::LinearV2 { .. })
                | (Self::BLinear { .. }, Self::BLinear { .. })
                | (Self::BLinearV2 { .. }, Self::BLinearV2 { .. })
                | (Self::Pump { .. }, Self::Pump { .. })
                | (Self::Sector, Self::Sector)
                | (Self::Cubic, Self::Cubic)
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
            Self::BLinearV2 { level, newest } => {
                out.put(&[4, *level]);
                out.put_u64(*newest);
            }
            Self::Pump { position } => {
                out.put_u8(5);
                out.put(position);
            }
            Self::Sector => out.put_u8(6),
            Self::Cubic => out.put_u8(7),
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
            4 => Self::BLinearV2 {
                level: reader.u8()?,
                newest: reader.u64()?,
            },
            5 => Self::Pump {
                position: reader.array()?,
            },
            6 => Self::Sector,
            7 => Self::Cubic,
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
        Self::sized(CHUNKS)
    }

    pub fn sized(len: usize) -> Self {
        Self {
            buffers: Vec::new(),
            slots: vec![None; len],
        }
    }

    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.iter().all(Option::is_none)
    }

    pub fn chunk(&self, index: usize) -> Option<Chunk<'_>> {
        self.slots.get(index)?.as_ref().map(|slot| Chunk {
            stamp: slot.stamp,
            scheme: slot.scheme,
            data: &self.buffers[slot.buffer][slot.start..slot.end],
        })
    }

    pub fn chunks(&self) -> impl Iterator<Item = (usize, Chunk<'_>)> {
        (0..self.len()).filter_map(|index| Some((index, self.chunk(index)?)))
    }

    pub fn insert(&mut self, index: usize, stamp: u64, scheme: u8, data: Vec<u8>) {
        let end = data.len();
        self.buffers.push(Arc::new(data));
        self.point(index, stamp, scheme, self.buffers.len() - 1, 0..end);
    }

    pub fn remove(&mut self, index: usize) {
        if let Some(slot) = self.slots.get_mut(index) {
            *slot = None;
        }
    }

    fn point(
        &mut self,
        index: usize,
        stamp: u64,
        scheme: u8,
        buffer: usize,
        at: std::ops::Range<usize>,
    ) {
        if index >= self.slots.len() {
            self.slots
                .resize((index + 1).next_multiple_of(CHUNKS), None);
        }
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
        assert_eq!(a.len(), b.len());
        for index in 0..a.len() {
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
        assert_eq!(Format::of("r.-1.2.b_linear"), Some(Format::Linear));
        assert_eq!(Format::of("r.-1.2.o_linear"), Some(Format::Linear));
        assert_eq!(Format::of("0.-1.3.3dr"), Some(Format::Cubes));
        assert_eq!(Format::of("r.0.0.b_linear.swp"), None);
        assert_eq!(Format::of("level.dat"), None);
    }

    #[test]
    fn the_magic_decides_between_linear_formats() {
        let region = testing::sample(&[0]);
        let container = Container::BLinear { level: 1 };
        let file = container.encode(&region).unwrap();
        assert_eq!(Format::Linear.decode(&file).unwrap().0, container);
    }

    #[test]
    fn chunks_know_their_place() {
        let chunk = |name: &str, index| Position::of(name.as_ref()).unwrap().chunk(index);
        assert_eq!(chunk("r.1.-1.mca", 33), (33, -31));
        assert_eq!(chunk("r.0.0.b_linear", 1023), (31, 31));
        assert_eq!(chunk("-2.3.sf", 2 * CHUNKS + 34), (-62, 97));
        assert_eq!(chunk("-1.2.2dr", 33), (-31, 65));
        assert_eq!(chunk("-1.9.1.3dr", 0x2b7), (-14, 23));
        for name in ["r.0.mca", "r.0.0.0.mca", "r.a.b.mca", "0.0.3dr", "x.mca"] {
            assert_eq!(Position::of(name.as_ref()), None, "{name}");
        }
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
            Container::BLinearV2 {
                level: 3,
                newest: 1,
            },
            Container::Pump { position: [9; 8] },
            Container::Sector,
            Container::Cubic,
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
