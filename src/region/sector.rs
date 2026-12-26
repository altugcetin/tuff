use anyhow::{Context, Result, ensure};
use xxhash_rust::xxh64::xxh64;

use super::scheme::{self, EXTERNAL};
use super::{CHUNKS, Region};
use crate::wire::{Put, Reader};

const TYPES: usize = 42;
const SECTOR: usize = 512;
const LENGTH_BITS: u32 = 10;
const MAX_SECTORS: usize = (1 << LENGTH_BITS) - 1;
const OUTSIDE: u32 = u32::MAX << LENGTH_BITS;
const HEAD: usize = 32;

pub const HEADER: usize = 8 + TYPES * 12;

pub fn decode(data: &[u8]) -> Result<Region> {
    ensure!(data.len() >= HEADER, "shorter than its header");
    let (sum, header) = data[..HEADER].split_at(8);
    ensure!(sum == hash(header), "header has a wrong checksum");
    let (sums, offsets) = header.split_at(TYPES * 8);
    let (sums, offsets) = (sums.as_chunks::<8>().0, offsets.as_chunks::<4>().0);
    let used = offsets.iter().rposition(|offset| *offset != [0; 4]);
    let mut region = Region::sized(used.map_or(1, |last| last + 1) * CHUNKS);
    for (kind, (sum, offset)) in sums.iter().zip(offsets).enumerate() {
        let start = u32::from_be_bytes(*offset) as usize * SECTOR;
        if start == 0 {
            continue;
        }
        let table = data.get(start..start + CHUNKS * 4);
        let table = table.with_context(|| format!("table {kind} is cut short"))?;
        ensure!(*sum == hash(table), "table {kind} has a wrong checksum");
        let mut table = Reader::new(table);
        for index in 0..CHUNKS {
            let place = table.u32()?;
            if place == OUTSIDE {
                region.insert(kind * CHUNKS + index, 0, EXTERNAL, Vec::new());
            } else if place != 0 {
                load(&mut region, data, place, kind, index)
                    .with_context(|| format!("chunk {index} of type {kind}"))?;
            }
        }
    }
    Ok(region)
}

fn load(region: &mut Region, data: &[u8], place: u32, kind: usize, index: usize) -> Result<()> {
    let start = (place >> LENGTH_BITS) as usize * SECTOR;
    let sectors = place as usize & MAX_SECTORS;
    let mut entry = Reader::new(data.get(start..).unwrap_or_default());
    let mut head = Reader::new(entry.take(HEAD)?);
    let sum = head.array()?;
    let rest = &data[start + 8..start + HEAD];
    ensure!(hash(rest) == sum, "wrong header checksum");
    let body_sum = head.array()?;
    let stamp = head.u64()?;
    let len = head.u32()? as usize;
    let place = (head.u16()?, head.u8()?);
    ensure!(place == (index as u16, kind as u8), "belongs elsewhere");
    let packing = head.u8()?;
    ensure!(HEAD + len <= sectors * SECTOR, "too long");
    let body = entry.take(len)?;
    ensure!(hash(body) == body_sum, "wrong checksum");
    let raw = scheme::unpack(packing, body)?;
    region.insert(kind * CHUNKS + index, stamp, packing, raw);
    Ok(())
}

pub fn encode(region: &Region) -> Result<Vec<u8>> {
    let mut tables: Vec<Option<Vec<u32>>> = vec![None; region.len() / CHUNKS];
    ensure!(tables.len() <= TYPES, "{} types", tables.len());
    for (index, _) in region.chunks() {
        tables[index / CHUNKS].get_or_insert_with(|| vec![0; CHUNKS]);
    }
    let count = tables.iter().flatten().count();
    let mut out = vec![0; HEADER + count * CHUNKS * 4];
    for (index, chunk) in region.chunks() {
        let (kind, index) = (index / CHUNKS, index % CHUNKS);
        let place = if chunk.scheme == EXTERNAL {
            OUTSIDE
        } else {
            let start = out.len();
            out.resize(start + HEAD, 0);
            scheme::pack_within(
                MAX_SECTORS * SECTOR - HEAD,
                chunk.scheme,
                chunk.data,
                &mut out,
            )
            .with_context(|| format!("chunk {index} of type {kind}"))?;
            let body = &out[start + HEAD..];
            let mut head = hash(body).to_vec();
            head.put_u64(chunk.stamp);
            head.put_u32(body.len() as u32);
            head.put_u16(index as u16);
            head.put(&[kind as u8, chunk.scheme]);
            out[start..start + 8].copy_from_slice(&hash(&head));
            out[start + 8..start + HEAD].copy_from_slice(&head);
            out.resize(out.len().next_multiple_of(SECTOR), 0);
            let first = u32::try_from(start / SECTOR)?;
            ensure!(first < OUTSIDE >> LENGTH_BITS, "region is too large");
            first << LENGTH_BITS | ((out.len() - start) / SECTOR) as u32
        };
        if let Some(table) = &mut tables[kind] {
            table[index] = place;
        }
    }

    let mut at = HEADER;
    for (kind, table) in tables.iter().enumerate() {
        let Some(table) = table else { continue };
        let table: Vec<u8> = table.iter().flat_map(|place| place.to_be_bytes()).collect();
        out[8 + kind * 8..][..8].copy_from_slice(&hash(&table));
        let offset = (at / SECTOR) as u32;
        out[8 + TYPES * 8 + kind * 4..][..4].copy_from_slice(&offset.to_be_bytes());
        out[at..at + table.len()].copy_from_slice(&table);
        at += table.len();
    }
    let sum = hash(&out[8..HEADER]);
    out[..8].copy_from_slice(&sum);
    Ok(out)
}

fn hash(data: &[u8]) -> [u8; 8] {
    xxh64(data, 0).to_be_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, nbt};

    fn sample() -> Region {
        let mut region = Region::sized(3 * CHUNKS);
        for index in (0..3 * CHUNKS).filter(|index| index % 3 != 1) {
            let packing = [1, 2, 3, 4, 5][index % 5];
            region.insert(index, 1_700_000_000_123 + index as u64, packing, nbt(index));
        }
        region
    }

    #[test]
    fn every_type_round_trips() {
        let mut region = sample();
        region.insert(7, 0, EXTERNAL, Vec::new());
        let file = encode(&region).unwrap();
        assert_eq!(file.len() % SECTOR, 0);
        assert_same(&region, &decode(&file).unwrap());
    }

    #[test]
    fn missing_types_have_no_table() {
        let mut region = Region::sized(3 * CHUNKS);
        region.insert(2 * CHUNKS + 5, 1, 5, nbt(1));
        let file = encode(&region).unwrap();
        assert_eq!(file.len(), HEADER + CHUNKS * 4 + SECTOR);
        assert_same(&region, &decode(&file).unwrap());
        assert_eq!(encode(&Region::new()).unwrap().len(), HEADER);
    }

    #[test]
    fn damage_is_an_error() {
        let file = encode(&sample()).unwrap();
        let first = HEADER + 3 * CHUNKS * 4;
        assert!(decode(&file[..HEADER - 1]).is_err());
        assert!(decode(&file[..first + 100]).is_err());
        for at in [0, 9, 400, HEADER + 5, first, first + 20, first + 60] {
            let mut bad = file.clone();
            bad[at] ^= 0x41;
            assert!(decode(&bad).is_err(), "byte {at}");
        }
    }
}
