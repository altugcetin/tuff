use anyhow::{Context, Result, ensure};
use xxhash_rust::xxh64::xxh64;

use super::{CHUNKS, Container, MAX_RAW, Region};
use crate::wire::{Put, Reader};

const MAGIC: &[u8; 8] = b"PUMP\0\0\0\x01";
const SECTOR: usize = 256;
const FRAME: usize = 12;

pub const HEADER: usize = SECTOR + CHUNKS * 8;

pub fn decode(data: &[u8]) -> Result<(Container, Region)> {
    ensure!(data.len() >= HEADER, "shorter than its header");
    let mut reader = Reader::new(data);
    ensure!(reader.take(8)? == MAGIC, "not a pump file");
    let position = reader.array()?;
    let mut table = Reader::new(&data[SECTOR..HEADER]);
    let mut region = Region::new();
    for index in 0..CHUNKS {
        let start = table.u32()? as usize * SECTOR;
        let len = table.u32()? as usize;
        if start == 0 && len == 0 {
            continue;
        }
        ensure!(start >= HEADER, "chunk {index} points into the header");
        let frame = data.get(start..start + len);
        let frame = frame.with_context(|| format!("chunk {index} is cut short"))?;
        let raw = unpack(frame).with_context(|| format!("chunk {index}"))?;
        region.insert(index, 0, 0, raw);
    }
    Ok((Container::Pump { position }, region))
}

fn unpack(frame: &[u8]) -> Result<Vec<u8>> {
    let mut frame = Reader::new(frame);
    let len = frame.u32()? as usize;
    let sum = frame.u64()?;
    ensure!(len <= MAX_RAW, "too large");
    let raw = zstd::bulk::decompress(frame.take(frame.left())?, len)?;
    ensure!(raw.len() == len, "wrong length");
    ensure!(xxh64(&raw, 0) == sum, "wrong checksum");
    Ok(raw)
}

pub fn encode(region: &Region, position: &[u8; 8]) -> Result<Vec<u8>> {
    let mut out = MAGIC.to_vec();
    out.put(position);
    out.resize(HEADER, 0);
    let mut zstd = zstd::bulk::Compressor::new(0)?;
    for (index, chunk) in region.chunks() {
        let start = out.len();
        let packed = zstd.compress(chunk.data)?;
        out.put_u32(u32::try_from(chunk.data.len())?);
        out.put_u64(xxh64(chunk.data, 0));
        out.put(&packed);
        let len = u32::try_from(FRAME + packed.len())?;
        let mut entry = Vec::with_capacity(8);
        entry.put_u32(u32::try_from(start / SECTOR)?);
        entry.put_u32(len);
        out[SECTOR + index * 8..][..8].copy_from_slice(&entry);
        out.resize(out.len().next_multiple_of(SECTOR), 0);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, sample};

    fn plain() -> Region {
        let mut region = Region::new();
        for (index, chunk) in sample(&[0]).chunks() {
            region.insert(index, 0, 0, chunk.data.to_vec());
        }
        region
    }

    #[test]
    fn round_trips() {
        let region = plain();
        let position = [255, 255, 255, 254, 0, 0, 0, 7];
        let file = encode(&region, &position).unwrap();
        assert_eq!(file.len() % SECTOR, 0);
        let (container, back) = decode(&file).unwrap();
        assert_eq!(container, Container::Pump { position });
        assert_same(&region, &back);
    }

    #[test]
    fn damage_is_an_error() {
        let file = encode(&plain(), &[0; 8]).unwrap();
        assert!(decode(&file[..HEADER - 1]).is_err());
        assert!(decode(&file[..HEADER + SECTOR]).is_err());
        for at in [0, 7, SECTOR + 3, HEADER + 2, HEADER + 8, HEADER + 40] {
            let mut bad = file.clone();
            bad[at] ^= 0x41;
            assert!(decode(&bad).is_err(), "byte {at}");
        }
    }
}
