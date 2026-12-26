use std::ffi::{OsStr, OsString};
use std::os::unix::ffi::{OsStrExt, OsStringExt};

use anyhow::{Result, bail, ensure};

use crate::id::Id;
use crate::region::Container;
use crate::region::group::GROUPS;
use crate::wire::{Put, Reader};

const VERSION: u8 = 1;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Tree {
    pub entries: Vec<Entry>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub name: OsString,
    pub meta: Meta,
    pub node: Node,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Meta {
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub mtime: i64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Node {
    Dir(Id),
    Link(OsString),
    File {
        size: u64,
        packing: Packing,
        pieces: Vec<Piece>,
    },
    Region {
        size: u64,
        container: Container,
        groups: Box<[Option<Id>]>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Packing {
    Plain,
    Gzip { os: u8 },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Piece {
    pub id: Id,
    pub len: u32,
}

impl Node {
    pub fn size(&self) -> u64 {
        match self {
            Self::File { size, .. } | Self::Region { size, .. } => *size,
            Self::Dir(_) | Self::Link(_) => 0,
        }
    }

    pub fn objects(&self) -> impl Iterator<Item = Id> {
        let (pieces, groups) = match self {
            Self::File { pieces, .. } => (&pieces[..], &[][..]),
            Self::Region { groups, .. } => (&[][..], &groups[..]),
            Self::Dir(_) | Self::Link(_) => (&[][..], &[][..]),
        };
        let pieces = pieces.iter().map(|piece| piece.id);
        pieces.chain(groups.iter().flatten().copied())
    }

    pub fn same_content(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::File { pieces: a, .. }, Self::File { pieces: b, .. }) => a == b,
            (Self::Region { groups: a, .. }, Self::Region { groups: b, .. }) => a == b,
            _ => self == other,
        }
    }
}

impl Tree {
    pub fn find(&self, name: &OsStr) -> Option<&Entry> {
        let at = self
            .entries
            .binary_search_by(|entry| entry.name.as_os_str().cmp(name));
        at.ok().map(|at| &self.entries[at])
    }

    pub fn encode(&self) -> Vec<u8> {
        let mut out = vec![VERSION];
        for entry in &self.entries {
            let kind = match &entry.node {
                Node::Dir(_) => 0,
                Node::Link(_) => 1,
                Node::File { packing, .. } => match packing {
                    Packing::Plain => 2,
                    Packing::Gzip { .. } => 3,
                },
                Node::Region { groups, .. } if groups.len() == GROUPS => 4,
                Node::Region { .. } => 5,
            };
            out.put_u8(kind);
            out.put_bytes(entry.name.as_bytes());
            out.put_varint(entry.meta.mode.into());
            out.put_varint(entry.meta.uid.into());
            out.put_varint(entry.meta.gid.into());
            out.put_signed(entry.meta.mtime);
            match &entry.node {
                Node::Dir(id) => out.put_id(id),
                Node::Link(target) => out.put_bytes(target.as_bytes()),
                Node::File {
                    size,
                    packing,
                    pieces,
                } => {
                    if let Packing::Gzip { os } = packing {
                        out.put_u8(*os);
                    }
                    out.put_varint(*size);
                    out.put_varint(pieces.len() as u64);
                    for piece in pieces {
                        out.put_varint(piece.len.into());
                        out.put_id(&piece.id);
                    }
                }
                Node::Region {
                    size,
                    container,
                    groups,
                } => {
                    out.put_varint(*size);
                    container.write(&mut out);
                    if kind == 5 {
                        out.put_u8((groups.len() / GROUPS) as u8);
                    }
                    let used = |(at, group): (usize, &Option<Id>)| u16::from(group.is_some()) << at;
                    for layer in groups.chunks(GROUPS) {
                        out.put_u16(layer.iter().enumerate().map(used).sum());
                        layer.iter().flatten().for_each(|id| out.put_id(id));
                    }
                }
            }
        }
        out
    }

    pub fn decode(data: &[u8]) -> Result<Self> {
        let mut reader = Reader::new(data);
        let version = reader.u8()?;
        ensure!(version == VERSION, "tree version {version}");
        let mut entries: Vec<Entry> = Vec::new();
        while !reader.is_empty() {
            let entry = read_entry(&mut reader)?;
            let name = entry.name.as_bytes();
            let odd =
                matches!(name, b"" | b"." | b"..") || name.contains(&b'/') || name.contains(&0);
            ensure!(!odd, "{:?} is not a file name", entry.name);
            let ordered = entries.last().is_none_or(|last| last.name < entry.name);
            ensure!(ordered, "{:?} is out of order", entry.name);
            entries.push(entry);
        }
        Ok(Self { entries })
    }
}

fn read_entry(reader: &mut Reader) -> Result<Entry> {
    let kind = reader.u8()?;
    let name = OsString::from_vec(reader.bytes()?.to_vec());
    let meta = Meta {
        mode: reader.narrow()?,
        uid: reader.narrow()?,
        gid: reader.narrow()?,
        mtime: reader.signed()?,
    };
    let node = match kind {
        0 => Node::Dir(reader.id()?),
        1 => Node::Link(OsString::from_vec(reader.bytes()?.to_vec())),
        2 | 3 => {
            let packing = match kind {
                2 => Packing::Plain,
                _ => Packing::Gzip { os: reader.u8()? },
            };
            let size = reader.varint()?;
            let count = reader.varint()?;
            let pieces = (0..count)
                .map(|_| {
                    let len = reader.narrow()?;
                    let id = reader.id()?;
                    Ok(Piece { id, len })
                })
                .collect::<Result<_>>()?;
            Node::File {
                size,
                packing,
                pieces,
            }
        }
        4 | 5 => {
            let size = reader.varint()?;
            let container = Container::read(reader)?;
            let layers = if kind == 4 { 1 } else { reader.u8()?.into() };
            let mut groups = vec![None; layers * GROUPS].into_boxed_slice();
            for layer in groups.chunks_mut(GROUPS) {
                let used = reader.u16()?;
                for (at, group) in layer.iter_mut().enumerate() {
                    if used >> at & 1 == 1 {
                        *group = Some(reader.id()?);
                    }
                }
            }
            Node::Region {
                size,
                container,
                groups,
            }
        }
        _ => bail!("unknown entry kind {kind}"),
    };
    Ok(Entry { name, meta, node })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(name: &str, node: Node) -> Entry {
        let meta = Meta {
            mode: 0o644,
            uid: 1000,
            gid: 100,
            mtime: -1_700_000_000_123_456_789,
        };
        Entry {
            name: name.into(),
            meta,
            node,
        }
    }

    fn sample() -> Tree {
        let mut groups = [None; GROUPS];
        groups[0] = Some(Id::of(b"0"));
        groups[15] = Some(Id::of(b"15"));
        let piece = Piece {
            id: Id::of(b"piece"),
            len: 5,
        };
        let file = |packing| Node::File {
            size: 10,
            packing,
            pieces: vec![piece; 2],
        };
        let region = Node::Region {
            size: 1 << 40,
            container: Container::BLinear { level: 6 },
            groups: Box::new(groups),
        };
        let mut layers = vec![None; 3 * GROUPS];
        layers[GROUPS] = Some(Id::of(b"poi"));
        layers[3 * GROUPS - 1] = Some(Id::of(b"entities"));
        let sectors = Node::Region {
            size: 1,
            container: Container::Sector,
            groups: layers.into(),
        };
        Tree {
            entries: vec![
                entry("a", Node::Dir(Id::of(b"dir"))),
                entry("b", Node::Link("../a".into())),
                entry("c", file(Packing::Plain)),
                entry("d", file(Packing::Gzip { os: 255 })),
                entry("r.0.0.b_linear", region),
                entry("r.0.0.sf", sectors),
            ],
        }
    }

    #[test]
    fn trees_round_trip() {
        let tree = sample();
        assert_eq!(Tree::decode(&tree.encode()).unwrap(), tree);
        assert_eq!(tree.find("c".as_ref()), Some(&tree.entries[2]));
        assert_eq!(tree.find("x".as_ref()), None);
        assert_eq!(tree.entries[4].node.objects().count(), 2);
        assert_eq!(tree.entries[5].node.objects().count(), 2);
    }

    #[test]
    fn damage_never_panics() {
        let data = sample().encode();
        for at in 0..data.len() {
            let mut bad = data.clone();
            bad[at] ^= 0x81;
            let _ = Tree::decode(&bad);
        }
    }

    #[test]
    fn names_cannot_escape_their_folder() {
        for name in ["", ".", "..", "a/b", "/etc", "a\0"] {
            let tree = Tree {
                entries: vec![entry(name, Node::Dir(Id::of(b"")))],
            };
            assert!(Tree::decode(&tree.encode()).is_err());
        }
        let mut unsorted = sample();
        unsorted.entries.swap(0, 1);
        assert!(Tree::decode(&unsorted.encode()).is_err());
    }
}
