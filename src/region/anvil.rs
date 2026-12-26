use std::io::{Read, Write};

use anyhow::{Context, Result, bail, ensure};
use flate2::Compression;
use flate2::read::{GzDecoder, ZlibDecoder};
use flate2::write::{GzEncoder, ZlibEncoder};

use super::{CHUNKS, MAX_RAW, Region, lz4block};
use crate::wire::Reader;

const SECTOR: usize = 4096;
const HEADER: usize = 2 * SECTOR;
const EXTERNAL: u8 = 0x80;

pub fn decode(data: &[u8]) -> Result<Region> {
    ensure!(data.len() >= HEADER, "shorter than its header");
    let mut places = Reader::new(&data[..SECTOR]);
    let mut stamps = Reader::new(&data[SECTOR..HEADER]);
    let mut region = Region::new();
    for index in 0..CHUNKS {
        let place = places.u32()?;
        let stamp = stamps.u32()?;
        if place == 0 {
            continue;
        }
        let start = (place >> 8) as usize * SECTOR;
        ensure!(start >= HEADER, "chunk {index} points into the header");
        let mut sectors = Reader::new(data.get(start..).unwrap_or_default());
        let len = sectors.u32().with_context(|| format!("chunk {index}"))?;
        ensure!(len > 0, "chunk {index} has no data");
        let mut body = Reader::new(
            sectors
                .take(len as usize)
                .with_context(|| format!("chunk {index}"))?,
        );
        let scheme = body.u8()?;
        let body = body.take(body.left())?;
        let raw = unpack(scheme, body).with_context(|| format!("chunk {index}"))?;
        region.insert(index, stamp.into(), scheme, raw);
    }
    Ok(region)
}

pub fn encode(region: &Region) -> Result<Vec<u8>> {
    let mut out = vec![0; HEADER];
    for (index, chunk) in region.chunks() {
        let start = out.len();
        out.extend([0; 4]);
        out.push(chunk.scheme);
        pack(chunk.scheme, chunk.data, &mut out)?;
        let len = u32::try_from(out.len() - start - 4)?;
        out[start..start + 4].copy_from_slice(&len.to_be_bytes());
        out.resize(out.len().next_multiple_of(SECTOR), 0);

        let sectors = ((out.len() - start) / SECTOR).min(255);
        let place = (start / SECTOR) << 8 | sectors;
        let place = u32::try_from(place).context("region is too large for its header")?;
        let stamp = u32::try_from(chunk.stamp).context("timestamp does not fit")?;
        out[index * 4..][..4].copy_from_slice(&place.to_be_bytes());
        out[SECTOR + index * 4..][..4].copy_from_slice(&stamp.to_be_bytes());
    }
    Ok(out)
}

fn unpack(scheme: u8, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() * 8);
    let limit = MAX_RAW as u64;
    match scheme {
        1 => GzDecoder::new(body).take(limit).read_to_end(&mut out)?,
        2 => ZlibDecoder::new(body).take(limit).read_to_end(&mut out)?,
        3 => return Ok(body.to_vec()),
        4 => return lz4block::decode(body),
        _ if scheme & EXTERNAL != 0 => return Ok(body.to_vec()),
        _ => bail!("unknown compression {scheme}"),
    };
    ensure!(out.len() < MAX_RAW, "unpacks to more than {MAX_RAW} bytes");
    Ok(out)
}

fn pack(scheme: u8, raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    match scheme {
        1 => {
            let mut gzip = GzEncoder::new(out, Compression::default());
            gzip.write_all(raw)?;
            gzip.finish()?;
        }
        2 => {
            let mut zlib = ZlibEncoder::new(out, Compression::default());
            zlib.write_all(raw)?;
            zlib.finish()?;
        }
        4 => lz4block::encode(raw, out),
        _ => out.extend_from_slice(raw),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, nbt, sample};

    #[test]
    fn every_scheme_round_trips() {
        let region = sample(&[1, 2, 3, 4]);
        let file = encode(&region).unwrap();
        assert_eq!(file.len() % SECTOR, 0);
        assert_same(&region, &decode(&file).unwrap());
    }

    #[test]
    fn last_chunk_may_end_without_padding() {
        let mut region = Region::new();
        region.insert(5, 9, 2, nbt(5));
        let mut file = encode(&region).unwrap();
        while file.last() == Some(&0) {
            file.pop();
        }
        assert_same(&region, &decode(&file).unwrap());
    }

    #[test]
    fn chunks_over_a_megabyte_stay_inline() {
        let mut region = Region::new();
        region.insert(0, 1, 3, vec![7; 2 << 20]);
        region.insert(1, 1, 3, nbt(1));
        let file = encode(&region).unwrap();
        assert_eq!(file[3], 255);
        assert_same(&region, &decode(&file).unwrap());
    }

    #[test]
    fn external_chunks_keep_their_marker() {
        let mut region = Region::new();
        region.insert(8, 3, EXTERNAL | 2, Vec::new());
        let file = encode(&region).unwrap();
        assert_eq!(file[HEADER..HEADER + 5], [0, 0, 0, 1, EXTERNAL | 2]);
        assert_same(&region, &decode(&file).unwrap());
    }

    #[test]
    fn damage_is_an_error() {
        let file = encode(&sample(&[2])).unwrap();
        assert!(decode(&file[..100]).is_err());
        assert!(decode(&file[..file.len() / 2]).is_err());

        let mut header = file.clone();
        header[2] = 1;
        assert!(decode(&header).is_err());

        let mut scheme = file.clone();
        scheme[HEADER + 4] = 77;
        assert!(decode(&scheme).is_err());

        let mut body = file;
        body[HEADER + 40] ^= 0xff;
        assert!(decode(&body).is_err());
    }
}
