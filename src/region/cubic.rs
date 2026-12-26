use anyhow::{Context, Result, ensure};

use super::Region;
use super::scheme::{self, GZIP, RAW};
use crate::wire::Reader;

const SECTOR: usize = 512;
const MAX_SECTORS: usize = 255;

pub fn decode(data: &[u8], entries: usize) -> Result<Region> {
    let header = entries * 4;
    ensure!(data.len() >= header, "shorter than its header");
    let mut table = Reader::new(&data[..header]);
    let mut region = Region::sized(entries);
    for index in 0..entries {
        let place = table.u32()? as usize;
        if place == 0 {
            continue;
        }
        let (start, sectors) = ((place >> 8) * SECTOR, place & 0xff);
        ensure!(start >= header, "entry {index} points into the header");
        let mut body = Reader::new(data.get(start..).unwrap_or_default());
        let len = body.u32().with_context(|| format!("entry {index}"))? as usize;
        ensure!(len + 4 <= sectors * SECTOR, "entry {index} is too long");
        let body = body.take(len).with_context(|| format!("entry {index}"))?;
        let packing = if body.starts_with(&[0x1f, 0x8b]) {
            GZIP
        } else {
            RAW
        };
        let raw = scheme::unpack(packing, body).with_context(|| format!("entry {index}"))?;
        region.insert(index, 0, packing, raw);
    }
    Ok(region)
}

pub fn encode(region: &Region) -> Result<Vec<u8>> {
    let mut out = vec![0; region.len() * 4];
    for (index, entry) in region.chunks() {
        let start = out.len();
        out.extend([0; 4]);
        scheme::pack_within(MAX_SECTORS * SECTOR - 4, entry.scheme, entry.data, &mut out)
            .with_context(|| format!("entry {index}"))?;
        let len = (out.len() - start - 4) as u32;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
        out.resize(out.len().next_multiple_of(SECTOR), 0);
        let sectors = (out.len() - start) / SECTOR;
        let place = (start / SECTOR) << 8 | sectors;
        let place = u32::try_from(place).context("region is too large for its header")?;
        out[index * 4..][..4].copy_from_slice(&place.to_be_bytes());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, nbt, noise};

    fn sample(entries: usize) -> Region {
        let mut region = Region::sized(entries);
        for index in (0..entries).filter(|index| index % 9 != 4) {
            let packing = if index % 5 == 0 { RAW } else { GZIP };
            region.insert(index, 0, packing, nbt(index));
        }
        region
    }

    #[test]
    fn round_trips() {
        for entries in [1024, 4096] {
            let region = sample(entries);
            let file = encode(&region).unwrap();
            assert_eq!(file.len() % SECTOR, 0);
            assert_same(&region, &decode(&file, entries).unwrap());
        }
    }

    #[test]
    fn entries_must_fit_their_sectors() {
        let mut region = Region::sized(1024);
        region.insert(3, 0, RAW, noise(MAX_SECTORS * SECTOR - 4));
        assert_same(&region, &decode(&encode(&region).unwrap(), 1024).unwrap());
        region.insert(3, 0, RAW, noise(MAX_SECTORS * SECTOR - 3));
        assert!(encode(&region).is_err());
    }

    #[test]
    fn damage_is_an_error() {
        let file = encode(&sample(4096)).unwrap();
        let header = 4096 * 4;
        assert!(decode(&file[..header - 1], 4096).is_err());
        assert!(decode(&file[..header + SECTOR], 4096).is_err());
        for (at, value) in [(0, 1), (header, 9), (header + SECTOR + 30, 0xee)] {
            let mut bad = file.clone();
            bad[at] ^= value;
            assert!(decode(&bad, 4096).is_err(), "byte {at}");
        }
    }
}
