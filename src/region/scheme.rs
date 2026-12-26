use std::io::{Read, Write};

use anyhow::{Result, bail, ensure};
use flate2::Compression;
use flate2::read::{GzDecoder, ZlibDecoder};
use flate2::write::{GzEncoder, ZlibEncoder};

use super::{MAX_RAW, lz4block, unzstd};

pub const GZIP: u8 = 1;
pub const RAW: u8 = 3;
pub const EXTERNAL: u8 = 0x80;

pub fn unpack(scheme: u8, body: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(body.len() * 8);
    let limit = MAX_RAW as u64;
    match scheme {
        GZIP => GzDecoder::new(body).take(limit).read_to_end(&mut out)?,
        2 => ZlibDecoder::new(body).take(limit).read_to_end(&mut out)?,
        RAW => return Ok(body.to_vec()),
        4 => return lz4block::decode(body),
        5 => return unzstd(body),
        _ if scheme & EXTERNAL != 0 => return Ok(body.to_vec()),
        _ => bail!("unknown compression {scheme}"),
    };
    ensure!(out.len() < MAX_RAW, "unpacks to more than {MAX_RAW} bytes");
    Ok(out)
}

pub fn pack(scheme: u8, raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    pack_with(scheme, raw, Compression::default(), 0, out)
}

pub fn pack_within(limit: usize, scheme: u8, raw: &[u8], out: &mut Vec<u8>) -> Result<()> {
    let start = out.len();
    pack(scheme, raw, out)?;
    if out.len() - start > limit {
        out.truncate(start);
        pack_with(scheme, raw, Compression::best(), 19, out)?;
    }
    let len = out.len() - start;
    ensure!(len <= limit, "{len} bytes do not fit into {limit}");
    Ok(())
}

fn pack_with(
    scheme: u8,
    raw: &[u8],
    deflate: Compression,
    level: i32,
    out: &mut Vec<u8>,
) -> Result<()> {
    match scheme {
        GZIP => {
            let mut gzip = GzEncoder::new(out, deflate);
            gzip.write_all(raw)?;
            gzip.finish()?;
        }
        2 => {
            let mut zlib = ZlibEncoder::new(out, deflate);
            zlib.write_all(raw)?;
            zlib.finish()?;
        }
        4 => lz4block::encode(raw, out),
        5 => out.extend(zstd::bulk::compress(raw, level)?),
        _ => out.extend_from_slice(raw),
    }
    Ok(())
}
