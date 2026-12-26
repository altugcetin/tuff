use std::sync::Arc;

use anyhow::{Result, ensure};

use super::{CHUNKS, Chunk, Region};
use crate::wire::{Put, Reader};

pub const GROUPS: usize = 16;
pub const SLOTS: usize = CHUNKS / GROUPS;
pub const HEAD: usize = SLOTS * (4 + 8 + 1);

const ORDER: [u16; CHUNKS] = order();

const fn order() -> [u16; CHUNKS] {
    let mut order = [0; CHUNKS];
    let mut at = 0;
    while at < CHUNKS {
        let (group, slot) = (at / SLOTS, at % SLOTS);
        let x = group % 4 * 8 + ((slot & 1) | (slot >> 1 & 2) | (slot >> 2 & 4));
        let z = group / 4 * 8 + ((slot >> 1 & 1) | (slot >> 2 & 2) | (slot >> 3 & 4));
        order[at] = (x + z * 32) as u16;
        at += 1;
    }
    order
}

pub fn chunk_index(group: usize, slot: usize) -> usize {
    let layer = group / GROUPS * CHUNKS;
    layer + usize::from(ORDER[group % GROUPS * SLOTS + slot])
}

pub fn pack(region: &Region, group: usize) -> Option<Vec<u8>> {
    let slots: [_; SLOTS] = std::array::from_fn(|slot| region.chunk(chunk_index(group, slot)));
    slots.iter().any(Option::is_some).then(|| write(&slots))
}

pub fn unpack(raw: Arc<Vec<u8>>, group: usize, region: &mut Region) -> Result<()> {
    let buffer = region.buffers.len();
    let slots = Group::parse(&raw)?.0;
    for (slot, chunk) in slots.iter().enumerate() {
        if let Some(chunk) = chunk {
            let start = chunk.data.as_ptr() as usize - raw.as_ptr() as usize;
            let at = start..start + chunk.data.len();
            region.point(
                chunk_index(group, slot),
                chunk.stamp,
                chunk.scheme,
                buffer,
                at,
            );
        }
    }
    region.buffers.push(raw);
    Ok(())
}

pub fn write(slots: &[Option<Chunk>; SLOTS]) -> Vec<u8> {
    let data: usize = slots.iter().flatten().map(|chunk| chunk.data.len()).sum();
    let mut out = Vec::with_capacity(HEAD + data);
    for slot in slots {
        out.put_u32(slot.map_or(0, |chunk| chunk.data.len() as u32 + 1));
    }
    for slot in slots {
        out.put_u64(slot.map_or(0, |chunk| chunk.stamp));
    }
    for slot in slots {
        out.put_u8(slot.map_or(0, |chunk| chunk.scheme));
    }
    for chunk in slots.iter().flatten() {
        out.put(chunk.data);
    }
    out
}

pub fn lengths(head: &[u8]) -> impl Iterator<Item = usize> {
    let lengths = head[..SLOTS * 4].as_chunks().0;
    lengths
        .iter()
        .map(|&len| (u32::from_be_bytes(len) as usize).saturating_sub(1))
}

pub struct Group<'a>(pub [Option<Chunk<'a>>; SLOTS]);

impl<'a> Group<'a> {
    pub fn parse(raw: &'a [u8]) -> Result<Self> {
        let mut data = Reader::new(raw);
        let mut lengths = Reader::new(data.take(SLOTS * 4)?);
        let mut stamps = Reader::new(data.take(SLOTS * 8)?);
        let mut schemes = Reader::new(data.take(SLOTS)?);
        let mut slots = [None; SLOTS];
        for slot in &mut slots {
            let len = lengths.u32()?;
            let stamp = stamps.u64()?;
            let scheme = schemes.u8()?;
            if len > 0 {
                let data = data.take(len as usize - 1)?;
                *slot = Some(Chunk {
                    stamp,
                    scheme,
                    data,
                });
            }
        }
        ensure!(data.is_empty(), "data after the last chunk");
        Ok(Self(slots))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{assert_same, sample};

    #[test]
    fn order_covers_every_chunk_in_squares() {
        let mut seen = [false; CHUNKS];
        for group in 0..GROUPS {
            for slot in 0..SLOTS {
                let index = chunk_index(group, slot);
                assert_eq!(index % 32 / 8 + index / 32 / 8 * 4, group);
                assert!(!std::mem::replace(&mut seen[index], true));
            }
        }
    }

    #[test]
    fn groups_round_trip() {
        let mut region = sample(&[0, 2]);
        (0..SLOTS).for_each(|slot| region.remove(chunk_index(3, slot)));
        region.insert(0, 5, 0x82, Vec::new());
        let mut back = Region::new();
        for group in 0..GROUPS {
            match pack(&region, group) {
                Some(raw) => unpack(Arc::new(raw), group, &mut back).unwrap(),
                None => assert_eq!(group, 3),
            }
        }
        assert_same(&region, &back);
    }

    #[test]
    fn damage_is_an_error() {
        let raw = pack(&sample(&[0]), 0).unwrap();
        assert!(Group::parse(&raw[..HEAD - 1]).is_err());
        assert!(Group::parse(&raw[..raw.len() - 1]).is_err());
        assert!(Group::parse(&[&raw[..], &[0]].concat()).is_err());
    }
}
