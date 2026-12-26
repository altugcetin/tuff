use std::io::Write;

use anyhow::{Context, Result, bail};

use crate::gzip;
use crate::id::Id;
use crate::region::Region;
use crate::region::group::{self, SLOTS};
use crate::store::Store;
use crate::tree::{Node, Packing};

pub fn region(
    store: &Store,
    groups: &[Option<Id>],
    wanted: impl Fn(usize) -> bool,
) -> Result<Region> {
    let mut region = Region::sized(groups.len() * SLOTS);
    for (index, id) in groups
        .iter()
        .enumerate()
        .filter(|&(index, _)| wanted(index))
    {
        if let Some(id) = id {
            group::unpack(store.load(id)?, index, &mut region)
                .with_context(|| format!("object {id}"))?;
        }
    }
    Ok(region)
}

pub fn write(store: &Store, node: &Node, out: &mut impl Write) -> Result<()> {
    match node {
        Node::File {
            packing: Packing::Plain,
            pieces,
            ..
        } => {
            for piece in pieces {
                out.write_all(&store.load(&piece.id)?)?;
            }
        }
        Node::File {
            packing: Packing::Gzip { os },
            pieces,
            ..
        } => {
            let mut raw = Vec::new();
            for piece in pieces {
                raw.extend_from_slice(&store.load(&piece.id)?);
            }
            out.write_all(&gzip::wrap(&raw, *os)?)?;
        }
        Node::Region {
            container, groups, ..
        } => {
            let region = region(store, groups, |_| true)?;
            out.write_all(&container.encode(&region)?)?;
        }
        Node::Dir(_) | Node::Link(_) => bail!("not a file"),
    }
    Ok(())
}
