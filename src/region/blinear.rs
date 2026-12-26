use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use xxhash_rust::xxh32::xxh32;

use super::{CHUNKS, Container, MAX_RAW, Region, level};
use crate::wire::{Put, Reader};

const MAGIC: u64 = -0x2008_1225_0269_i64 as u64;
const VERSION: u8 = 3;
const SEED: u32 = 0x0721;
const BUCKETS: usize = 16;
const BUCKET: usize = CHUNKS / BUCKETS;
const TABLE: usize = 14;
const HEADER: usize = TABLE + BUCKETS * 8;
const META: usize = 16;

pub fn decode(data: &[u8]) -> Result<(Container, Region)> {
    let mut header = Reader::new(data);
    ensure!(header.u64()? == MAGIC, "not a b_linear file");
    let version = header.u8()?;
    ensure!(version == VERSION, "b_linear version {version}");
    let level = header.u8()?;
    header.u32()?;

    let mut region = Region::new();
    for bucket in 0..BUCKETS {
        let offset = usize::try_from(header.u64()?)?;
        if offset == 0 {
            continue;
        }
        ensure!(offset >= HEADER, "bucket {bucket} points into the header");
        let record = data.get(offset..).unwrap_or_default();
        load(&mut region, bucket, record).with_context(|| format!("bucket {bucket}"))?;
    }
    Ok((Container::BLinear { level }, region))
}

fn load(region: &mut Region, bucket: usize, record: &[u8]) -> Result<()> {
    let mut record = Reader::new(record);
    let raw = record.u32()? as usize;
    let packed = record.u32()? as usize;
    ensure!(raw <= MAX_RAW, "too large");
    let unpacked = zstd::bulk::decompress(record.take(packed)?, raw)?;
    ensure!(unpacked.len() == raw, "wrong length");

    let buffer = region.buffers.len();
    let mut chunks = Reader::new(&unpacked);
    for index in bucket * BUCKET..(bucket + 1) * BUCKET {
        let size = chunks.u32()? as usize;
        if size == 0 {
            continue;
        }
        let mut section = Reader::new(chunks.take(size)?);
        let len = section.u32()? as usize;
        let stamp = section.u64()?;
        let sum = section.u32()?;
        ensure!(len == section.left(), "chunk {index} has a wrong length");
        let nbt = section.take(len)?;
        ensure!(
            xxh32(nbt, SEED) == sum,
            "chunk {index} has a wrong checksum"
        );
        let end = raw - chunks.left();
        region.point(index, stamp, 0, buffer, end - len..end);
    }
    region.buffers.push(Arc::new(unpacked));
    Ok(())
}

pub fn encode(region: &Region, stored_level: u8) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    out.put_u64(MAGIC);
    out.put(&[VERSION, stored_level]);
    out.put_u32(SEED);
    out.resize(HEADER, 0);

    let mut zstd = zstd::bulk::Compressor::new(level(stored_level))?;
    let mut bucket = Vec::new();
    for start in (0..CHUNKS).step_by(BUCKET) {
        bucket.clear();
        let mut used = false;
        for index in start..start + BUCKET {
            let Some(chunk) = region.chunk(index) else {
                bucket.put_u32(0);
                continue;
            };
            used = true;
            bucket.put_u32(u32::try_from(META + chunk.data.len())?);
            bucket.put_u32(chunk.data.len() as u32);
            bucket.put_u64(chunk.stamp);
            bucket.put_u32(xxh32(chunk.data, SEED));
            bucket.put(chunk.data);
        }
        if !used {
            continue;
        }
        let offset = out.len() as u64;
        out[TABLE + start / BUCKET * 8..][..8].copy_from_slice(&offset.to_be_bytes());
        let packed = zstd.compress(&bucket)?;
        out.put_u32(u32::try_from(bucket.len())?);
        out.put_u32(u32::try_from(packed.len())?);
        out.put(&packed);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, sample};

    #[test]
    fn round_trips() {
        let region = sample(&[0]);
        let file = encode(&region, 6).unwrap();
        let (container, back) = decode(&file).unwrap();
        assert_eq!(container, Container::BLinear { level: 6 });
        assert_same(&region, &back);
    }

    #[test]
    fn empty_region_is_only_a_header() {
        let file = encode(&Region::new(), 1).unwrap();
        assert_eq!(file.len(), HEADER);
        assert_eq!(decode(&file).unwrap().1.chunks().count(), 0);
    }

    #[test]
    fn bytes_left_by_old_buckets_are_ignored() {
        let region = sample(&[0]);
        let mut file = encode(&region, 1).unwrap();
        let old = u64::from_be_bytes(file[TABLE..TABLE + 8].try_into().unwrap()) as usize;
        let len = u32::from_be_bytes(file[old + 4..old + 8].try_into().unwrap()) as usize + 8;
        let moved = (file.len() as u64).to_be_bytes();
        file.extend_from_within(old..old + len);
        file[old..old + len].fill(0xaa);
        file[TABLE..TABLE + 8].copy_from_slice(&moved);
        file.extend([0x55; 300]);
        assert_same(&region, &decode(&file).unwrap().1);
    }

    #[test]
    fn damage_is_an_error() {
        let file = encode(&sample(&[0]), 1).unwrap();
        assert!(decode(&[]).is_err());
        assert!(decode(&file[..HEADER + 20]).is_err());

        let mut version = file.clone();
        version[8] = 2;
        assert!(decode(&version).is_err());

        let mut body = file.clone();
        let middle = file.len() / 2;
        body[middle..middle + 8].fill(0);
        assert!(decode(&body).is_err());
    }
}
