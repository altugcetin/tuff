use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::PathBuf;

use anyhow::{Context, Result, ensure};
use jiff::SignedDuration;
use jiff::tz::TimeZone;
use rayon::prelude::*;

use super::bucket::{Bucket, Shelf, pack_name};
use super::{Remote, Report};
use crate::config::Keep;
use crate::id::{Id, IdSet};
use crate::prune::expired;
use crate::repo::{Repo, Snapshots};
use crate::store::{Numbers, PackWriter, Store};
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

        let shelf = self.shelf.as_ref().context("the packs are not listed")?;
        let victims = choose(shelf, &live);
        let mut moved: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
        for at in live.iter() {
            let pack = shelf.objects.pack(at);
            if victims.contains(&pack) || shelf.pack(at).retired.is_some() {
                moved.entry(pack).or_default().push(at);
            }
        }
        self.rewrite(shelf, moved)?;

        let retire: Vec<_> = victims
            .iter()
            .map(|&at| shelf.packs[at as usize].id)
            .collect();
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

    fn live(&mut self, repo: &Repo) -> Result<Numbers> {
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

        let mut live = Numbers::default();
        let mut lost = 0;
        let mut note = |shelf: &Shelf, id: &Id| match shelf.objects.find(id) {
            Some(at) => live.insert(at),
            None => {
                lost += 1;
                false
            }
        };
        let mut next: Vec<_> = self.snapshots.iter().map(|(_, one)| one.tree).collect();
        loop {
            let shelf = self.shelf()?;
            next.retain(|id| note(shelf, id));
            if next.is_empty() {
                break;
            }
            let missing = next.iter().filter(|id| !repo.store.contains(id));
            let missing: Vec<_> = missing.copied().collect();
            self.fetch(&away, &missing, &mut Report::default())?;
            let trees: Vec<Tree> = next.par_iter().map(load).collect::<Result<_>>()?;
            next.clear();
            let shelf = self.shelf()?;
            for entry in trees.iter().flat_map(|tree| &tree.entries) {
                match &entry.node {
                    Node::Dir(id) => next.push(*id),
                    node => node.objects().for_each(|id| {
                        note(shelf, &id);
                    }),
                }
            }
        }
        ensure!(lost == 0, "the bucket lacks {lost} objects");
        Ok(self.shelf()?.objects.with_bases(live.iter()))
    }

    fn rewrite(&self, shelf: &Shelf, moved: BTreeMap<u32, Vec<u32>>) -> Result<()> {
        let all = &shelf.objects;
        let mut sequence = shelf.next_sequence();
        let mut writer = PackWriter::new(Vec::new())?;
        for (pack, mut objects) in moved {
            let pack = shelf.packs[pack as usize].id;
            let name = pack_name(&pack);
            let data = self.client.get(&name)?;
            let data = data.with_context(|| format!("{name} is gone"))?;
            ensure!(Id::of(&data) == pack, "{name} is damaged");
            objects.sort_unstable_by_key(|&at| all.entry(at).offset);
            for at in objects {
                let entry = all.entry(at);
                let start = entry.offset as usize;
                writer.append(all.id(at), &entry, &data[start..start + entry.len as usize])?;
            }
            if writer.size() >= PACK_SIZE {
                let full = std::mem::replace(&mut writer, PackWriter::new(Vec::new())?);
                self.upload(full.seal(sequence)?)?;
                sequence += 1;
            }
        }
        if !writer.is_empty() {
            self.upload(writer.seal(sequence)?)?;
        }
        Ok(())
    }
}

fn choose(shelf: &Shelf, live: &Numbers) -> HashSet<u32> {
    let mut used = vec![0; shelf.packs.len()];
    for at in live.iter() {
        used[shelf.objects.pack(at) as usize] += u64::from(shelf.objects.entry(at).len);
    }
    let settled = shelf.packs.iter().enumerate().filter(|(_, pack)| {
        pack.retired.is_none() && shelf.now.duration_since(pack.modified) >= GRACE
    });
    let settled: Vec<_> = settled.collect();
    let small = settled.iter().filter(|(_, pack)| pack.size < SMALL_PACK);
    let merge = small.count() > MANY_SMALL;
    let chosen = settled.into_iter().filter(|(at, pack)| {
        let waste = pack.stored - used[*at];
        waste as f64 > pack.stored as f64 * WASTE || merge && pack.size < SMALL_PACK
    });
    chosen.map(|(at, _)| at as u32).collect()
}
