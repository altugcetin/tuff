use anyhow::{Result, ensure};
use xxhash_rust::xxh32::xxh32;

use super::MAX_RAW;

const MAGIC: &[u8; 8] = b"LZ4Block";
const SEED: u32 = 0x9747_b28c;
const BLOCK: usize = 64 * 1024;
const RAW: u8 = 0x10;
const LZ4: u8 = 0x20;
const LEVEL: u8 = 6;

pub fn decode(mut data: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(data.len() * 4);
    loop {
        ensure!(data.len() >= 21, "lz4 stream is cut short");
        let (head, rest) = data.split_at(21);
        ensure!(&head[..8] == MAGIC, "lz4 block has a wrong magic");
        let field =
            |at: usize| u32::from_le_bytes([head[at], head[at + 1], head[at + 2], head[at + 3]]);
        let (method, packed, raw, sum) = (
            head[8] & 0xf0,
            field(9) as usize,
            field(13) as usize,
            field(17),
        );
        if raw == 0 {
            return Ok(out);
        }
        ensure!(packed <= rest.len(), "lz4 block is cut short");
        ensure!(
            raw <= 32 << 20 && out.len() + raw <= MAX_RAW,
            "lz4 block is too large"
        );
        let (block, rest) = rest.split_at(packed);
        let start = out.len();
        match method {
            RAW => out.extend_from_slice(block),
            LZ4 => {
                out.resize(start + raw, 0);
                let len = lz4_flex::block::decompress_into(block, &mut out[start..])?;
                out.truncate(start + len);
            }
            _ => anyhow::bail!("unknown lz4 method {method}"),
        }
        ensure!(out.len() - start == raw, "lz4 block has a wrong length");
        ensure!(
            checksum(&out[start..]) == sum,
            "lz4 block has a wrong checksum"
        );
        data = rest;
    }
}

pub fn encode(raw: &[u8], out: &mut Vec<u8>) {
    let mut put = |method: u8, block: &[u8], raw: &[u8], sum: u32| {
        out.extend_from_slice(MAGIC);
        out.push(method | LEVEL);
        out.extend((block.len() as u32).to_le_bytes());
        out.extend((raw.len() as u32).to_le_bytes());
        out.extend(sum.to_le_bytes());
        out.extend_from_slice(block);
    };
    for block in raw.chunks(BLOCK) {
        let packed = lz4_flex::block::compress(block);
        if packed.len() < block.len() {
            put(LZ4, &packed, block, checksum(block));
        } else {
            put(RAW, block, block, checksum(block));
        }
    }
    put(RAW, &[], &[], 0);
}

fn checksum(data: &[u8]) -> u32 {
    xxh32(data, SEED) & 0x0fff_ffff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_what_java_wrote() {
        let raw: String = (0..9000)
            .map(|i| format!("chunk {} stone ", i % 97))
            .collect();
        let file = include_bytes!("../../tests/data/java.lz4");
        assert_eq!(decode(file).unwrap(), raw.as_bytes());
    }

    #[test]
    fn round_trips() {
        let noise: Vec<u8> = (0..70_000u32)
            .map(|i| (i.wrapping_mul(0x9e37_79b9) >> 13) as u8)
            .collect();
        for raw in [&[][..], b"tuff", &[3; 200_000], &noise] {
            let mut file = Vec::new();
            encode(raw, &mut file);
            assert_eq!(decode(&file).unwrap(), raw);
            assert!(decode(&file[..file.len() - 1]).is_err());
        }
    }
}
