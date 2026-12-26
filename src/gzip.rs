use std::io::{Read, Write};

use anyhow::Result;
use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::GzEncoder;

const HEADER: [u8; 9] = [0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0];
const MAX_RAW: u64 = 256 << 20;

pub fn unwrap(data: &[u8]) -> Option<(u8, Vec<u8>)> {
    let (header, rest) = data.split_first_chunk::<10>()?;
    if header[..9] != HEADER {
        return None;
    }
    let mut raw = Vec::with_capacity(rest.len().saturating_mul(4));
    let mut deflate = DeflateDecoder::new(rest).take(MAX_RAW);
    deflate.read_to_end(&mut raw).ok()?;
    let os = header[9];
    (wrap(&raw, os).ok()? == data).then_some((os, raw))
}

pub fn wrap(raw: &[u8], os: u8) -> Result<Vec<u8>> {
    let mut gzip = GzEncoder::new(Vec::new(), Compression::default());
    gzip.write_all(raw)?;
    let mut out = gzip.finish()?;
    out[9] = os;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::nbt;

    #[test]
    fn files_written_by_java_unwrap() {
        let raw = nbt(9);
        for os in [0, 255] {
            let file = wrap(&raw, os).unwrap();
            assert_eq!(unwrap(&file), Some((os, raw.clone())));
        }
    }

    #[test]
    fn files_that_would_change_are_left_alone() {
        let mut fast = GzEncoder::new(Vec::new(), Compression::fast());
        fast.write_all(&nbt(9).repeat(20)).unwrap();
        assert_eq!(unwrap(&fast.finish().unwrap()), None);

        let mut longer = wrap(b"level", 255).unwrap();
        longer.push(0);
        assert_eq!(unwrap(&longer), None);
        assert_eq!(unwrap(&longer[..12]), None);
        assert_eq!(unwrap(b"level"), None);
    }
}
