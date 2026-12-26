use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use xxhash_rust::xxh64::xxh64;

use super::{CHUNKS, Container, Region, level, unzstd};
use crate::wire::{Put, Reader};

const MAGIC: u64 = 0xc3ff_1318_3cca_9d9a;
const SIDE: usize = 32;

pub fn decode(data: &[u8]) -> Result<(Container, Region)> {
    let mut reader = Reader::new(data);
    ensure!(reader.u64()? == MAGIC, "not a linear file");
    match reader.u8()? {
        version @ (1 | 2) => decode_v1(version, reader),
        3 => decode_v2(reader),
        version => bail!("linear version {version}"),
    }
}

fn decode_v1(version: u8, mut reader: Reader) -> Result<(Container, Region)> {
    let newest = reader.u64()?;
    let level = reader.u8()?;
    reader.u16()?;
    let len = reader.u32()? as usize;
    reader.u64()?;
    let unpacked = unzstd(reader.take(len)?)?;
    ensure!(reader.u64()? == MAGIC, "footer is wrong");
    ensure!(reader.is_empty(), "data after the footer");

    let mut region = Region::new();
    let (table, _) = unpacked
        .split_at_checked(CHUNKS * 8)
        .context("chunk table is cut short")?;
    let mut table = Reader::new(table);
    let mut at = CHUNKS * 8;
    for index in 0..CHUNKS {
        let size = table.u32()? as usize;
        let stamp = table.u32()?;
        if size == 0 {
            continue;
        }
        ensure!(size <= unpacked.len() - at, "chunk {index} is cut short");
        region.point(index, stamp.into(), 0, 0, at..at + size);
        at += size;
    }
    ensure!(at == unpacked.len(), "data after the last chunk");
    region.buffers.push(Arc::new(unpacked));
    let container = Container::LinearV1 {
        version,
        level,
        newest,
    };
    Ok((container, region))
}

pub fn encode_v1(region: &Region, version: u8, stored_level: u8, newest: u64) -> Result<Vec<u8>> {
    let mut raw = Vec::new();
    for index in 0..CHUNKS {
        let (size, stamp) = match region.chunk(index) {
            Some(chunk) => (chunk.data.len(), chunk.stamp),
            None => (0, 0),
        };
        raw.put_u32(u32::try_from(size)?);
        raw.put_u32(u32::try_from(stamp).context("timestamp does not fit")?);
    }
    region.chunks().for_each(|(_, chunk)| raw.put(chunk.data));
    let packed = zstd::bulk::compress(&raw, level(stored_level))?;

    let mut out = Vec::with_capacity(packed.len() + 40);
    out.put_u64(MAGIC);
    out.put_u8(version);
    out.put_u64(newest);
    out.put_u8(stored_level);
    out.put_u16(region.chunks().count() as u16);
    out.put_u32(u32::try_from(packed.len())?);
    out.put_u64(0);
    out.put(&packed);
    out.put_u64(MAGIC);
    Ok(out)
}

fn decode_v2(mut reader: Reader) -> Result<(Container, Region)> {
    let newest = reader.u64()?;
    let grid = reader.u8()?;
    ensure!(matches!(grid, 1 | 2 | 4 | 8 | 16 | 32), "grid of {grid}");
    let position = reader.array()?;
    reader.take(CHUNKS / 8)?;

    let mut features = Vec::new();
    loop {
        let len = reader.u8()?;
        if len == 0 {
            break;
        }
        features.put_u8(len);
        features.put(reader.take(len as usize + 4)?);
    }

    let buckets = (0..usize::from(grid).pow(2))
        .map(|_| Ok((reader.u32()? as usize, reader.u8()?, reader.u64()?)))
        .collect::<Result<Vec<_>>>()?;
    let level = buckets[0].1;
    let mut region = Region::new();
    for (bucket, &(len, _, sum)) in buckets.iter().enumerate() {
        if len == 0 {
            continue;
        }
        let packed = reader.take(len)?;
        ensure!(xxh64(packed, 0) == sum, "bucket {bucket} has a wrong hash");
        let unpacked = unzstd(packed).with_context(|| format!("bucket {bucket}"))?;
        let mut chunks = Reader::new(&unpacked);
        for index in members(bucket, grid.into()) {
            let size = chunks.u32()? as usize;
            let stamp = chunks.u64()?;
            if size == 0 {
                continue;
            }
            let len = size.checked_sub(8).context("chunk is too short")?;
            let start = unpacked.len() - chunks.left();
            chunks.take(len)?;
            region.point(index, stamp, 0, region.buffers.len(), start..start + len);
        }
        ensure!(chunks.is_empty(), "data after bucket {bucket}");
        region.buffers.push(Arc::new(unpacked));
    }
    ensure!(reader.u64()? == MAGIC, "footer is wrong");
    ensure!(reader.is_empty(), "data after the footer");
    let container = Container::LinearV2 {
        level,
        newest,
        grid,
        position,
        features,
    };
    Ok((container, region))
}

pub fn encode_v2(
    region: &Region,
    stored_level: u8,
    newest: u64,
    grid: u8,
    position: &[u8; 8],
    features: &[u8],
) -> Result<Vec<u8>> {
    let mut exists = [0u8; CHUNKS / 8];
    for (index, _) in region.chunks() {
        exists[index / 8] |= 0x80 >> (index % 8);
    }

    let mut out = Vec::new();
    out.put_u64(MAGIC);
    out.put_u8(3);
    out.put_u64(newest);
    out.put_u8(grid);
    out.put(position);
    out.put(&exists);
    out.put(features);
    out.put_u8(0);

    let mut zstd = zstd::bulk::Compressor::new(level(stored_level))?;
    let mut body = Vec::new();
    let mut bucket = Vec::new();
    for number in 0..usize::from(grid).pow(2) {
        bucket.clear();
        let mut used = false;
        for index in members(number, grid.into()) {
            let Some(chunk) = region.chunk(index) else {
                bucket.put_u32(0);
                bucket.put_u64(0);
                continue;
            };
            used = true;
            bucket.put_u32(u32::try_from(chunk.data.len() + 8)?);
            bucket.put_u64(chunk.stamp);
            bucket.put(chunk.data);
        }
        let packed = if used {
            zstd.compress(&bucket)?
        } else {
            Vec::new()
        };
        out.put_u32(u32::try_from(packed.len())?);
        out.put_u8(stored_level);
        out.put_u64(if used { xxh64(&packed, 0) } else { 0 });
        body.put(&packed);
    }
    out.put(&body);
    out.put_u64(MAGIC);
    Ok(out)
}

fn members(bucket: usize, grid: usize) -> impl Iterator<Item = usize> {
    let side = SIDE / grid;
    let (x, z) = (bucket / grid * side, bucket % grid * side);
    (x..x + side).flat_map(move |x| (z..z + side).map(move |z| x + z * SIDE))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, sample};

    #[test]
    fn v1_round_trips() {
        let region = sample(&[0]);
        for version in [1, 2] {
            let file = encode_v1(&region, version, 3, 42).unwrap();
            let (container, back) = decode(&file).unwrap();
            let expected = Container::LinearV1 {
                version,
                level: 3,
                newest: 42,
            };
            assert_eq!(container, expected);
            assert_same(&region, &back);
        }
    }

    #[test]
    fn v2_round_trips_in_every_grid() {
        let region = sample(&[0]);
        for grid in [1, 2, 4, 8, 16, 32] {
            let features = b"\x03abc\x00\x00\x00\x09".to_vec();
            let position = [0, 0, 0, 1, 255, 255, 255, 254];
            let file = encode_v2(&region, 1, 77, grid, &position, &features).unwrap();
            let (container, back) = decode(&file).unwrap();
            let expected = Container::LinearV2 {
                level: 1,
                newest: 77,
                grid,
                position,
                features,
            };
            assert_eq!(container, expected);
            assert_same(&region, &back);
        }
    }

    #[test]
    fn damage_is_an_error() {
        let region = sample(&[0]);
        let v1 = encode_v1(&region, 2, 1, 0).unwrap();
        let v2 = encode_v2(&region, 1, 0, 8, &[0; 8], &[]).unwrap();
        for file in [v1, v2] {
            assert!(decode(&file[..file.len() - 9]).is_err());
            let mut flipped = file.clone();
            let middle = file.len() / 2;
            flipped[middle] ^= 0xff;
            assert!(decode(&flipped).is_err());
            let mut longer = file;
            longer.push(0);
            assert!(decode(&longer).is_err());
        }
    }
}
