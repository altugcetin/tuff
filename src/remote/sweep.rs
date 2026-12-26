use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use jiff::SignedDuration;
use jiff::tz::TimeZone;
use rayon::prelude::*;

use super::bucket::{At, Bucket, Shelf, pack_name};
use super::{Remote, Report};
use crate::config::Keep;
use crate::id::{Id, IdSet};
use crate::prune::expired;
use crate::repo::{Repo, Snapshots};
use crate::store::{PackWriter, Store};
use crate::tree::{Node, Tree};

const GRACE: SignedDuration = SignedDuration::from_hours(24);
const WASTE: f64 = 0.2;
const SMALL_PACK: u64 = 8 << 20;
const MANY_SMALL: usize = 24;
const PACK_SIZE: u64 = 32 << 20;

#[derive(Default)]
pub struct Swept {
    pub snapshots: Snapshots,
    pub left: usize,
    pub freed: u64,
}

struct Scratch(PathBuf);

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

impl Bucket {
    pub fn sweep(&mut self, repo: &Repo, keep: &Keep, dry_run: bool) -> Result<Swept> {
        let tags = &self.listing().tags;
        let expired = expired(&self.snapshots, tags, keep, &TimeZone::system());
        let expired: IdSet = expired.into_iter().collect();
        let (gone, left): (Snapshots, Snapshots) = std::mem::take(&mut self.snapshots)
            .into_iter()
            .partition(|(id, _)| expired.contains(id));
        self.snapshots = left;
        let mut swept = Swept {
            snapshots: gone,
            left: self.snapshots.len(),
            freed: 0,
        };
        if dry_run {
            return Ok(swept);
        }

        self.refresh()?;
        let live = self.live(repo)?;
        for (id, _) in &swept.snapshots {
            self.client.delete(&format!("snapshots/{id}"))?;
        }

        let shelf = self.shelf()?;
        let victims = choose(shelf, &live);
        let mut moved: BTreeMap<usize, Vec<(Id, At)>> = BTreeMap::new();
        for id in live {
            let at = shelf.objects[&id];
            if victims.contains(&at.pack) || shelf.packs[at.pack].retired.is_some() {
                moved.entry(at.pack).or_default().push((id, at));
            }
        }
        self.rewrite(moved)?;

        let shelf = self.shelf()?;
        let retire: Vec<_> = victims.iter().map(|&at| shelf.packs[at].id).collect();
        let old = shelf.packs.iter().filter(|pack| {
            let retired = pack.retired;
            retired.is_some_and(|time| shelf.now.duration_since(time) >= GRACE)
        });
        let old: Vec<_> = old.map(|pack| (pack.id, pack.size)).collect();
        let leftovers = shelf.leftovers.clone();
        for id in &retire {
            self.client.put(&format!("retired/{id}"), b"")?;
        }
        for (id, size) in &old {
            self.client.delete(&pack_name(id))?;
            swept.freed += size;
        }
        for id in old.iter().map(|(id, _)| id).chain(&leftovers) {
            self.client.delete(&format!("retired/{id}"))?;
        }
        Ok(swept)
    }

    fn live(&mut self, repo: &Repo) -> Result<IdSet> {
        let cache = self.cache.clone().context("no folder for the trees")?;
        let scratch = Scratch(cache.join(format!("trees-{}", std::process::id())));
        Store::create(&scratch.0)?;
        let away = Store::open(&scratch.0, repo.config.level)?;
        let load = |id: &Id| {
            let near = repo.store.contains(id);
            let raw = if near {
                repo.store.load(id)
            } else {
                away.load(id)
            };
            Tree::decode(&raw?).with_context(|| format!("tree {id}"))
        };

        let mut live = IdSet::default();
        let mut next: Vec<_> = self.snapshots.iter().map(|(_, one)| one.tree).collect();
        loop {
            next.retain(|id| live.insert(*id));
            if next.is_empty() {
                break;
            }
            let missing = next.iter().filter(|id| !repo.store.contains(id));
            let missing: Vec<_> = missing.copied().collect();
            self.fetch(&away, &missing, &mut Report::default())?;
            let trees: Vec<Tree> = next.par_iter().map(load).collect::<Result<_>>()?;
            next.clear();
            for entry in trees.iter().flat_map(|tree| &tree.entries) {
                match &entry.node {
                    Node::Dir(id) => next.push(*id),
                    node => live.extend(node.objects()),
                }
            }
        }

        let shelf = self.shelf()?;
        let mut bases = Vec::new();
        let mut lost = 0;
        for id in &live {
            let mut next = Some(*id);
            while let Some(id) = next {
                let Some(at) = shelf.objects.get(&id) else {
                    lost += 1;
                    break;
                };
                next = at.entry.base.filter(|base| !live.contains(base));
                bases.extend(next);
            }
        }
        ensure!(lost == 0, "the bucket lacks {lost} objects");
        live.extend(bases);
        Ok(live)
    }

    fn rewrite(&mut self, moved: BTreeMap<usize, Vec<(Id, At)>>) -> Result<()> {
        let shelf = self.shelf()?;
        let mut sequence = shelf.next_sequence();
        let sources: Vec<_> = moved
            .into_iter()
            .map(|(pack, objects)| (shelf.packs[pack].id, objects))
            .collect();
        let mut writer = PackWriter::new(Vec::new())?;
        let mut sent = Vec::new();
        for (pack, mut objects) in sources {
            let name = pack_name(&pack);
            let data = self.client.get(&name)?;
            let data = data.with_context(|| format!("{name} is gone"))?;
            ensure!(Id::of(&data) == pack, "{name} is damaged");
            objects.sort_unstable_by_key(|(_, at)| at.entry.offset);
            for (id, At { entry, .. }) in objects {
                let start = entry.offset as usize;
                writer.append(id, &entry, &data[start..start + entry.len as usize])?;
            }
            if writer.size() >= PACK_SIZE {
                let full = std::mem::replace(&mut writer, PackWriter::new(Vec::new())?);
                sent.push(self.upload(full.seal(sequence)?)?);
                sequence += 1;
            }
        }
        if !writer.is_empty() {
            sent.push(self.upload(writer.seal(sequence)?)?);
        }
        self.learn(sent);
        Ok(())
    }
}

fn choose(shelf: &Shelf, live: &IdSet) -> HashSet<usize> {
    let mut used = vec![0; shelf.packs.len()];
    for id in live {
        let at = &shelf.objects[id];
        used[at.pack] += u64::from(at.entry.len);
    }
    let settled = shelf.packs.iter().enumerate().filter(|(_, pack)| {
        pack.retired.is_none() && shelf.now.duration_since(pack.modified) >= GRACE
    });
    let settled: Vec<_> = settled.collect();
    let small = settled.iter().filter(|(_, pack)| pack.size < SMALL_PACK);
    let merge = small.count() > MANY_SMALL;
    let chosen = settled.into_iter().filter(|(at, pack)| {
        let entries = pack.index.entries.iter();
        let stored: u64 = entries.map(|(_, entry)| u64::from(entry.len)).sum();
        let waste = stored - used[*at];
        waste as f64 > stored as f64 * WASTE || merge && pack.size < SMALL_PACK
    });
    chosen.map(|(at, _)| at).collect()
}
