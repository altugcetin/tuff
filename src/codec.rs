use std::cell::RefCell;

use anyhow::{Context, Result, bail, ensure};
use zstd::zstd_safe::{self, CCtx, CParameter, DCtx};

use crate::nbt;
use crate::region::group::{self, Group, HEAD};
use crate::wire::{Put, Reader};

pub const MAX_OBJECT: usize = 1 << 30;

const LONG_RANGE: usize = 1 << 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Shape {
    Bytes,
    Group,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Encoding {
    Raw = 0,
    Zstd = 1,
    Columns = 2,
    Delta = 3,
    Patch = 4,
}

impl Encoding {
    pub fn from_byte(byte: u8) -> Result<Self> {
        Ok(match byte {
            0 => Self::Raw,
            1 => Self::Zstd,
            2 => Self::Columns,
            3 => Self::Delta,
            4 => Self::Patch,
            _ => bail!("unknown encoding {byte}"),
        })
    }

    pub fn has_base(self) -> bool {
        matches!(self, Self::Delta | Self::Patch)
    }

    pub fn shape(self) -> Shape {
        match self {
            Self::Columns | Self::Patch => Shape::Group,
            Self::Raw | Self::Zstd | Self::Delta => Shape::Bytes,
        }
    }
}

pub struct Packed {
    pub encoding: Encoding,
    pub data: Vec<u8>,
}

pub fn pack(raw: &[u8], shape: Shape, level: i32) -> Result<Packed> {
    let packed = match shape {
        Shape::Group => match columns(raw) {
            Some(columns) => Packed {
                encoding: Encoding::Columns,
                data: squeeze(&columns, level)?,
            },
            None => pack(raw, Shape::Bytes, level)?,
        },
        Shape::Bytes => Packed {
            encoding: Encoding::Zstd,
            data: squeeze(raw, level)?,
        },
    };
    if packed.data.len() < raw.len() {
        return Ok(packed);
    }
    Ok(Packed {
        encoding: Encoding::Raw,
        data: raw.to_vec(),
    })
}

pub fn pack_against(raw: &[u8], base: &[u8], shape: Shape, level: i32) -> Result<Packed> {
    if shape == Shape::Group
        && let (Ok(new), Ok(old)) = (Group::parse(raw), Group::parse(base))
    {
        return Ok(Packed {
            encoding: Encoding::Patch,
            data: patch(&new, &old, level)?,
        });
    }
    Ok(Packed {
        encoding: Encoding::Delta,
        data: squeeze_against(raw, base, level)?,
    })
}

pub fn unpack(encoding: Encoding, data: &[u8], len: usize, base: Option<&[u8]>) -> Result<Vec<u8>> {
    let base = || base.context("object needs its base");
    let raw = match encoding {
        Encoding::Raw => data.to_vec(),
        Encoding::Zstd => expand(data, None)?,
        Encoding::Columns => join_columns(&expand(data, None)?, len)?,
        Encoding::Delta => expand(data, Some(base()?))?,
        Encoding::Patch => apply(data, &Group::parse(base()?)?)?,
    };
    ensure!(
        raw.len() == len,
        "unpacks to {} bytes instead of {len}",
        raw.len()
    );
    Ok(raw)
}

fn columns(raw: &[u8]) -> Option<Vec<u8>> {
    let group = Group::parse(raw).ok()?;
    let documents = group.0.iter().flatten().map(|chunk| chunk.data);
    let columns = nbt::split(documents.filter(|data| !data.is_empty())).ok()?;
    let out = [&raw[..HEAD], &columns].concat();
    (join_columns(&out, raw.len()).ok()? == raw).then_some(out)
}

fn join_columns(data: &[u8], len: usize) -> Result<Vec<u8>> {
    let (head, columns) = data.split_at_checked(HEAD).context("group is cut short")?;
    let lengths = group::lengths(head).filter(|&len| len > 0);
    let mut out = Vec::with_capacity(len.min(MAX_OBJECT));
    out.put(head);
    nbt::join(columns, lengths, &mut out)?;
    Ok(out)
}

fn patch(new: &Group, old: &Group, level: i32) -> Result<Vec<u8>> {
    let mut mask = 0u64;
    let (mut after, mut before) = (new.0, old.0);
    for (slot, (after, before)) in after.iter_mut().zip(&mut before).enumerate() {
        if after == before {
            (*after, *before) = (None, None);
        } else {
            mask |= 1 << slot;
        }
    }
    let mut out = Vec::new();
    out.put_u64(mask);
    out.put(&squeeze_against(
        &group::write(&after),
        &group::write(&before),
        level,
    )?);
    Ok(out)
}

fn apply(data: &[u8], old: &Group) -> Result<Vec<u8>> {
    let mut reader = Reader::new(data);
    let mask = reader.u64()?;
    let changed = |slot: usize| mask >> slot & 1 == 1;
    let mut before = old.0;
    for (slot, chunk) in before.iter_mut().enumerate() {
        if !changed(slot) {
            *chunk = None;
        }
    }
    let after = expand(reader.take(reader.left())?, Some(&group::write(&before)))?;
    let mut slots = Group::parse(&after)?.0;
    for (slot, chunk) in slots.iter_mut().enumerate() {
        if !changed(slot) {
            *chunk = old.0[slot];
        }
    }
    Ok(group::write(&slots))
}

thread_local! {
    static ZSTD: RefCell<CCtx<'static>> = RefCell::new(CCtx::create());
}

fn squeeze(raw: &[u8], level: i32) -> Result<Vec<u8>> {
    ZSTD.with_borrow_mut(|zstd| {
        tune(zstd, raw.len(), level)?;
        run(zstd, raw)
    })
}

fn squeeze_against(raw: &[u8], base: &[u8], level: i32) -> Result<Vec<u8>> {
    let span = raw.len() + base.len();
    let mut zstd = CCtx::create();
    tune(&mut zstd, span, level)?;
    zstd.set_parameter(CParameter::EnableLongDistanceMatching(span >= LONG_RANGE))
        .map_err(explain)?;
    zstd.ref_prefix(base).map_err(explain)?;
    run(&mut zstd, raw)
}

fn tune(zstd: &mut CCtx, span: usize, level: i32) -> Result<()> {
    let window = span.max(1).next_power_of_two().ilog2().clamp(10, 27);
    for parameter in [
        CParameter::CompressionLevel(level),
        CParameter::WindowLog(window),
    ] {
        zstd.set_parameter(parameter).map_err(explain)?;
    }
    Ok(())
}

fn run(zstd: &mut CCtx, raw: &[u8]) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(zstd_safe::compress_bound(raw.len()));
    zstd.compress2(&mut out, raw).map_err(explain)?;
    out.shrink_to_fit();
    Ok(out)
}

fn expand(data: &[u8], base: Option<&[u8]>) -> Result<Vec<u8>> {
    let len = zstd_safe::get_frame_content_size(data)
        .ok()
        .flatten()
        .context("not a sized zstd frame")?;
    let len = usize::try_from(len)?;
    ensure!(len <= 2 * MAX_OBJECT, "object of {len} bytes");
    let mut out = Vec::with_capacity(len);
    let mut zstd = DCtx::create();
    if let Some(base) = base {
        zstd.ref_prefix(base).map_err(explain)?;
    }
    zstd.decompress(&mut out, data).map_err(explain)?;
    Ok(out)
}

fn explain(code: usize) -> anyhow::Error {
    anyhow::anyhow!("zstd: {}", zstd_safe::get_error_name(code))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::{nbt, noise, sample};

    fn check(raw: &[u8], shape: Shape, encoding: Encoding) -> usize {
        let packed = pack(raw, shape, 3).unwrap();
        assert_eq!(packed.encoding, encoding);
        assert_eq!(
            unpack(encoding, &packed.data, raw.len(), None).unwrap(),
            raw
        );
        packed.data.len()
    }

    #[test]
    fn plain_objects_round_trip() {
        check(&[], Shape::Bytes, Encoding::Raw);
        check(b"tuff", Shape::Bytes, Encoding::Raw);
        check(&noise(5000), Shape::Bytes, Encoding::Raw);
        check(&b"tuff".repeat(1000), Shape::Bytes, Encoding::Zstd);
    }

    #[test]
    fn groups_use_columns_when_they_hold_nbt() {
        let mut region = sample(&[0]);
        let raw = group::pack(&region, 0).unwrap();
        let columns = check(&raw, Shape::Group, Encoding::Columns);
        assert!(columns < check(&raw, Shape::Bytes, Encoding::Zstd));

        region.insert(0, 0, 0, b"not nbt".to_vec());
        let raw = group::pack(&region, 0).unwrap();
        check(&raw, Shape::Group, Encoding::Zstd);
    }

    #[test]
    fn deltas_hold_only_the_change() {
        let old = b"a long line of text that never changes\n".repeat(500);
        let mut new = old.clone();
        new.splice(9000..9000, *b"inserted");
        let packed = pack_against(&new, &old, Shape::Bytes, 3).unwrap();
        assert_eq!(packed.encoding, Encoding::Delta);
        assert!(packed.data.len() < 60);
        let back = unpack(Encoding::Delta, &packed.data, new.len(), Some(&old)).unwrap();
        assert_eq!(back, new);
        assert!(unpack(Encoding::Delta, &packed.data, new.len(), None).is_err());
    }

    #[test]
    fn patches_add_change_and_remove_chunks() {
        let mut region = sample(&[0]);
        let old = group::pack(&region, 5).unwrap();
        region.remove(group::chunk_index(5, 1));
        region.insert(group::chunk_index(5, 2), 99, 0, nbt(77));
        let mut edited = region
            .chunk(group::chunk_index(5, 9))
            .unwrap()
            .data
            .to_vec();
        edited[13] ^= 1;
        region.insert(group::chunk_index(5, 9), 100, 0, edited);
        let new = group::pack(&region, 5).unwrap();

        let packed = pack_against(&new, &old, Shape::Group, 3).unwrap();
        assert_eq!(packed.encoding, Encoding::Patch);
        assert_eq!(
            packed.data[..8].iter().map(|b| b.count_ones()).sum::<u32>(),
            3
        );
        let back = unpack(Encoding::Patch, &packed.data, new.len(), Some(&old)).unwrap();
        assert_eq!(back, new);
    }

    #[test]
    fn damage_never_panics() {
        let region = sample(&[0]);
        let old = group::pack(&region, 1).unwrap();
        let new = group::pack(&region, 2).unwrap();
        for (packed, base) in [
            (pack(&new, Shape::Group, 1).unwrap(), None),
            (pack(&new, Shape::Bytes, 1).unwrap(), None),
            (
                pack_against(&new, &old, Shape::Group, 1).unwrap(),
                Some(&old[..]),
            ),
            (
                pack_against(&new, &old, Shape::Bytes, 1).unwrap(),
                Some(&old[..]),
            ),
        ] {
            for at in (0..packed.data.len()).step_by(41) {
                let mut data = packed.data.clone();
                data[at] ^= 0x55;
                if let Ok(raw) = unpack(packed.encoding, &data, new.len(), base) {
                    assert_eq!(raw.len(), new.len());
                }
                assert!(unpack(packed.encoding, &data[..at], new.len(), base).is_err());
            }
        }
    }
}
