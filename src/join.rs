use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::os::unix::fs::symlink;
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use crate::content;
use crate::id::Id;
use crate::region::group::SLOTS;
use crate::region::{Chunk, Format, Position, Region};
use crate::repo::Repo;
use crate::restore::{self, Counts, Output};
use crate::shard::Claim;
use crate::tree::{Entry, Node};

pub struct Part {
    pub name: String,
    pub claim: Claim,
    pub tree: Id,
}

pub struct Join<'a> {
    repo: &'a Repo,
    parts: &'a [Part],
    root: &'a Path,
    pub counts: Counts,
    pub unclaimed: AtomicU64,
    pub disputed: AtomicU64,
    pub notes: Mutex<Vec<String>>,
}

type Found = Vec<(usize, Entry)>;

impl<'a> Join<'a> {
    pub fn new(repo: &'a Repo, parts: &'a [Part], root: &'a Path) -> Self {
        Self {
            repo,
            parts,
            root,
            counts: Counts::default(),
            unclaimed: AtomicU64::new(0),
            disputed: AtomicU64::new(0),
            notes: Mutex::default(),
        }
    }

    pub fn run(&self, path: &Path) -> Result<()> {
        let mut found = Vec::new();
        for (at, part) in self.parts.iter().enumerate() {
            if let Some(entry) = restore::find(self.repo, part.tree, path)? {
                found.push((at, entry));
            }
        }
        ensure!(!found.is_empty(), "no shard has {}", path.display());
        if let Some(parent) = path.parent() {
            restore::create_dirs(self.root, parent)?;
        }
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.repo.config.threads())
            .build()?;
        pool.install(|| self.put(path, found))
    }

    fn put(&self, path: &Path, found: Found) -> Result<()> {
        let write = || {
            if found.iter().any(|(_, entry)| is_dir(entry)) {
                return self.dir(path, &found);
            }
            let region = |(_, entry): &(usize, Entry)| matches!(entry.node, Node::Region { .. });
            if let Some(position) = path.file_name().and_then(Position::of)
                && found.iter().any(region)
            {
                return self.region(path, position, &found);
            }
            let owners = self.owners(path);
            let chunk = restore::external(path);
            let holders = chunk.map(|chunk| self.holders(&owners, chunk));
            let from =
                |wanted: &[usize]| newest(found.iter().filter(|(at, _)| wanted.contains(at)));
            let chosen = match holders.filter(|holders| !holders.is_empty()) {
                Some(holders) => from(&holders),
                None => from(&owners).or_else(|| newest(found.iter())),
            };
            chosen.map_or(Ok(()), |(_, entry)| self.copy(path, entry))
        };
        write().with_context(|| format!("joining {}", path.display()))
    }

    fn dir(&self, path: &Path, found: &Found) -> Result<()> {
        let owners = self.owners(path);
        let mut names: BTreeMap<OsString, Found> = BTreeMap::new();
        let mut formats: Option<BTreeSet<OsString>> = None;
        for (at, entry) in found {
            let Node::Dir(id) = entry.node else { continue };
            let mut used = BTreeSet::new();
            for entry in self.repo.tree(&id)?.entries {
                if Format::of(&entry.name).is_some() {
                    used.extend(Path::new(&entry.name).extension().map(OsString::from));
                }
                let found = names.entry(entry.name.clone()).or_default();
                found.push((*at, entry));
            }
            if used.is_empty() || !owners.contains(at) {
                continue;
            }
            let shared = formats.is_none_or(|formats| !formats.is_disjoint(&used));
            ensure!(shared, "the shards use different region formats");
            formats = Some(used);
        }

        let full = self.root.join(path);
        if !full.is_dir() {
            fs::create_dir(&full)?;
        }
        names
            .into_par_iter()
            .try_for_each(|(name, found)| self.put(&path.join(name), found))?;
        let dirs = found.iter().filter(|(_, entry)| is_dir(entry));
        newest(dirs).map_or(Ok(()), |(_, entry)| restore::apply_meta(&full, entry))
    }

    fn owners(&self, path: &Path) -> Vec<usize> {
        let rank = |part: &Part| part.claim.rank(path);
        let highest = self.parts.iter().filter_map(rank).max();
        let all = 0..self.parts.len();
        all.filter(|&at| highest.is_none() || rank(&self.parts[at]) == highest)
            .collect()
    }

    fn holders(&self, owners: &[usize], chunk: (i64, i64)) -> Vec<usize> {
        let owners = owners.iter().copied();
        owners
            .filter(|&at| self.parts[at].claim.holds(chunk))
            .collect()
    }

    fn region(&self, path: &Path, position: Position, found: &Found) -> Result<()> {
        let owners = self.owners(path);
        let layers = found.iter().filter_map(|(_, entry)| match &entry.node {
            Node::Region { groups, .. } => Some(groups.len()),
            _ => None,
        });
        let len = layers.max().unwrap_or(0) * SLOTS;
        let holders: Vec<_> = (0..len)
            .map(|index| self.holders(&owners, position.chunk(index)))
            .collect();
        let free = holders.iter().any(Vec::is_empty);
        let mut regions = Vec::new();
        for (at, entry) in found {
            if !owners.contains(at) || !free && !holders.iter().any(|all| all.contains(at)) {
                continue;
            }
            if let Node::Region { groups, .. } = &entry.node {
                let region = content::region(&self.repo.store, groups, |_| true)?;
                regions.push((*at, entry, region));
            } else {
                let name = &self.parts[*at].name;
                let note = format!("{} of {name} is damaged, left out", path.display());
                self.notes.lock().unwrap().push(note);
            }
        }

        let mut joined = Region::sized(len);
        let mut used: Option<&Entry> = None;
        for (index, holders) in holders.iter().enumerate() {
            let mut best: Option<(&Entry, Chunk)> = None;
            let mut disputed = false;
            for (at, entry, region) in &regions {
                if !holders.is_empty() && !holders.contains(at) {
                    continue;
                }
                let Some(chunk) = region.chunk(index) else {
                    continue;
                };
                disputed |= best.is_some_and(|(_, best)| best.data != chunk.data);
                if best.is_none_or(|(_, best)| chunk.stamp > best.stamp) {
                    best = Some((entry, chunk));
                }
            }
            let Some((entry, chunk)) = best else { continue };
            if holders.is_empty() {
                self.unclaimed.fetch_add(1, Ordering::Relaxed);
            } else if disputed {
                self.disputed.fetch_add(1, Ordering::Relaxed);
            }
            joined.insert(index, chunk.stamp, chunk.scheme, chunk.data.to_vec());
            if used.is_none_or(|used| entry.meta.mtime > used.meta.mtime) {
                used = Some(entry);
            }
        }

        let Some(entry) = used else { return Ok(()) };
        let Node::Region { container, .. } = &entry.node else {
            return Ok(());
        };
        let file = container.encode(&joined)?;
        self.write(path, entry, |out| Ok(out.write_all(&file)?))
    }

    fn copy(&self, path: &Path, entry: &Entry) -> Result<()> {
        if let Node::Link(to) = &entry.node {
            let full = self.root.join(path);
            symlink(to, &full)?;
            return restore::apply_meta(&full, entry);
        }
        self.write(path, entry, |out| {
            content::write(&self.repo.store, &entry.node, out)
        })
    }

    fn write(
        &self,
        path: &Path,
        entry: &Entry,
        fill: impl FnOnce(&mut Output) -> Result<()>,
    ) -> Result<()> {
        let full = self.root.join(path);
        let size = restore::write_file(&full, fill)?;
        restore::apply_meta(&full, entry)?;
        self.counts.written.fetch_add(1, Ordering::Relaxed);
        self.counts.size.fetch_add(size, Ordering::Relaxed);
        Ok(())
    }
}

fn is_dir(entry: &Entry) -> bool {
    matches!(entry.node, Node::Dir(_))
}

fn newest<'a>(found: impl Iterator<Item = &'a (usize, Entry)>) -> Option<&'a (usize, Entry)> {
    found.reduce(|best, next| {
        if next.1.meta.mtime > best.1.meta.mtime {
            next
        } else {
            best
        }
    })
}
