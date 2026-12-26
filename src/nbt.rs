use std::collections::HashMap;
use std::hash::BuildHasherDefault;

use anyhow::{Context, Result, bail, ensure};

use crate::id::Prehashed;
use crate::wire::{Put, Reader};

const SHAPE: u64 = 0;
const ROOT: u64 = 1;
const COMPOUND: u8 = 10;
const MAX_DEPTH: u32 = 512;

type Columns = HashMap<u64, usize, BuildHasherDefault<Prehashed>>;

pub fn split<'a>(documents: impl Iterator<Item = &'a [u8]>) -> Result<Vec<u8>> {
    let mut split = Split {
        source: Reader::new(&[]),
        order: Columns::default(),
        columns: vec![Vec::new()],
    };
    for document in documents {
        split.source = Reader::new(document);
        walk(&mut split)?;
        ensure!(split.source.is_empty(), "data after the root tag");
    }

    let size: usize = split.columns.iter().map(|column| column.len() + 4).sum();
    let mut out = Vec::with_capacity(size + 4);
    out.put_varint(split.columns.len() as u64);
    for column in &split.columns {
        out.put_varint(column.len() as u64);
    }
    for column in &split.columns {
        out.put(column);
    }
    Ok(out)
}

pub fn join(data: &[u8], lengths: impl Iterator<Item = usize>, out: &mut Vec<u8>) -> Result<()> {
    let mut reader = Reader::new(data);
    let count: usize = reader.narrow()?;
    ensure!(count <= reader.left(), "too many columns");
    let sizes = (0..count)
        .map(|_| reader.narrow())
        .collect::<Result<Vec<usize>>>()?;
    let columns = sizes
        .into_iter()
        .map(|size| Ok(Reader::new(reader.take(size)?)))
        .collect::<Result<Vec<_>>>()?;
    ensure!(reader.is_empty(), "data after the last column");

    let mut join = Join {
        order: Columns::default(),
        columns,
        out,
    };
    for length in lengths {
        let start = join.out.len();
        walk(&mut join)?;
        ensure!(join.out.len() - start == length, "chunk has a wrong length");
    }
    Ok(())
}

trait Flow {
    fn pass(&mut self, column: u64, len: usize) -> Result<&[u8]>;

    fn number<const N: usize>(&mut self, column: u64) -> Result<usize> {
        let bytes = self.pass(column, N)?;
        Ok(bytes
            .iter()
            .fold(0, |value, &byte| value << 8 | usize::from(byte)))
    }
}

struct Split<'a> {
    source: Reader<'a>,
    order: Columns,
    columns: Vec<Vec<u8>>,
}

impl Flow for Split<'_> {
    fn pass(&mut self, column: u64, len: usize) -> Result<&[u8]> {
        let bytes = self.source.take(len)?;
        let next = self.columns.len();
        let index = match column {
            SHAPE => 0,
            _ => *self.order.entry(column).or_insert(next),
        };
        if index == next {
            self.columns.push(Vec::new());
        }
        self.columns[index].extend_from_slice(bytes);
        Ok(bytes)
    }
}

struct Join<'a, 'b> {
    order: Columns,
    columns: Vec<Reader<'a>>,
    out: &'b mut Vec<u8>,
}

impl Flow for Join<'_, '_> {
    fn pass(&mut self, column: u64, len: usize) -> Result<&[u8]> {
        let next = self.order.len() + 1;
        let index = match column {
            SHAPE => 0,
            _ => *self.order.entry(column).or_insert(next),
        };
        let bytes = self.columns.get_mut(index).context("column is missing")?;
        let bytes = bytes.take(len)?;
        self.out.extend_from_slice(bytes);
        Ok(bytes)
    }
}

fn walk(flow: &mut impl Flow) -> Result<()> {
    let tag = flow.number::<1>(SHAPE)? as u8;
    ensure!(tag == COMPOUND, "root tag is {tag}");
    let name = flow.number::<2>(SHAPE)?;
    flow.pass(SHAPE, name)?;
    value(flow, tag, ROOT, 0)
}

fn value(flow: &mut impl Flow, tag: u8, column: u64, depth: u32) -> Result<()> {
    ensure!(depth < MAX_DEPTH, "nested too deep");
    match tag {
        1 => flow.pass(column, 1)?,
        2 => flow.pass(column, 2)?,
        3 | 5 => flow.pass(column, 4)?,
        4 | 6 => flow.pass(column, 8)?,
        7 => {
            let len = flow.number::<4>(SHAPE)?;
            flow.pass(column, len)?
        }
        8 => {
            let len = flow.number::<2>(column)?;
            flow.pass(column, len)?
        }
        11 => {
            let len = flow.number::<4>(SHAPE)?;
            flow.pass(column, len * 4)?
        }
        12 => {
            let len = flow.number::<4>(SHAPE)?;
            flow.pass(column, len * 8)?
        }
        9 => {
            let inner = flow.number::<1>(SHAPE)? as u8;
            let len = flow.number::<4>(SHAPE)?;
            ensure!(inner != 0 || len == 0, "list of nothing has {len} items");
            let column = mix(column, &[inner]);
            for _ in 0..len {
                value(flow, inner, column, depth + 1)?;
            }
            return Ok(());
        }
        COMPOUND => loop {
            let tag = flow.number::<1>(SHAPE)? as u8;
            if tag == 0 {
                return Ok(());
            }
            let len = flow.number::<2>(SHAPE)?;
            let name = flow.pass(SHAPE, len)?;
            let column = mix(column ^ u64::from(tag), name);
            value(flow, tag, column, depth + 1)?;
        },
        _ => bail!("unknown tag {tag}"),
    };
    Ok(())
}

fn mix(column: u64, bytes: &[u8]) -> u64 {
    let hash = bytes.iter().fold(column, |hash, &byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    (hash.rotate_left(17).wrapping_mul(0x9e37_79b9_7f4a_7c15)).max(ROOT + 1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::region::testing::nbt;

    #[test]
    fn documents_round_trip() {
        let documents: Vec<_> = (0..20).map(nbt).collect();
        let packed = split(documents.iter().map(Vec::as_slice)).unwrap();
        let mut out = Vec::new();
        join(&packed, documents.iter().map(Vec::len), &mut out).unwrap();
        assert_eq!(out, documents.concat());
    }

    #[test]
    fn values_of_one_field_end_up_together() {
        let documents: Vec<_> = (0..4).map(nbt).collect();
        let packed = split(documents.iter().map(Vec::as_slice)).unwrap();
        let positions: Vec<u8> = (0..4u32).flat_map(u32::to_be_bytes).collect();
        assert!(packed.windows(16).any(|window| window == positions));
    }

    #[test]
    fn anything_else_is_refused() {
        let good = nbt(1);
        let deep = [[10, 0, 0].repeat(600), vec![0; 600]].concat();
        for bad in [&b""[..], b"text", &good[..good.len() - 1], &deep] {
            assert!(split([bad].into_iter()).is_err());
        }
        assert!(split([&[&good[..], &[0]].concat()[..]].into_iter()).is_err());

        let packed = split([&good[..]].into_iter()).unwrap();
        for len in 0..packed.len() {
            let lengths = [good.len()].into_iter();
            assert!(join(&packed[..len], lengths, &mut Vec::new()).is_err());
        }
    }
}
