use std::collections::{BTreeMap, HashSet};
use std::fs::{self, File};
use std::io::{ErrorKind, Read};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rayon::prelude::*;

use crate::fsutil::sync_dir;
use crate::id::{Id, IdSet};
use crate::repo::{Access, Repo};
use crate::store::PackInfo;
use crate::walk::Marks;

const DAMAGED: &str = "damaged";

#[derive(Default)]
pub struct Report {
    pub problems: Vec<String>,
    pub packs: usize,
    pub objects: usize,
    pub snapshots: usize,
    pub incomplete: Vec<Id>,
    pub repaired: bool,
}

pub fn run(dir: &Path, data: bool, repair: bool) -> Result<Report> {
    let access = if repair { Access::Sweep } else { Access::Read };
    let (repo, broken) = Repo::open_damaged(dir, access)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    pool.install(|| check(&repo, &broken, data, repair))
}

fn check(repo: &Repo, broken: &[anyhow::Error], data: bool, repair: bool) -> Result<Report> {
    let store = &repo.store;
    let packs = store.packs();
    let mut report = Report {
        problems: broken.iter().map(|error| format!("{error:#}")).collect(),
        packs: packs.len() + broken.len(),
        ..Report::default()
    };

    let rotten: HashSet<u32> = packs
        .par_iter()
        .enumerate()
        .filter_map(|(number, pack)| match hash(&pack.path) {
            Ok(id) if id == pack.id => None,
            _ => Some(number as u32),
        })
        .collect();
    for &number in &rotten {
        let path = packs[number as usize].path.display();
        report
            .problems
            .push(format!("pack {path}: content is damaged"));
    }

    let suspects = store.objects(|objects| {
        let hit = |at: u32| rotten.contains(&objects.pack(at));
        let suspect = |at: &u32| data || !rotten.is_empty() && objects.chain(*at).any(hit);
        objects.families(objects.iter().filter(suspect))
    });
    let lost: IdSet = suspects
        .par_chunk_by(|a, b| a.root == b.root)
        .flat_map_iter(|family| family.iter().map(|member| store.id(member.at)))
        .filter(|id| store.load(id).is_err())
        .collect();
    if !lost.is_empty() {
        report
            .problems
            .push(format!("{} objects are damaged", lost.len()));
    }

    let (snapshots, unreadable) = repo.scan_snapshots()?;
    report
        .problems
        .extend(unreadable.iter().map(|error| format!("{error:#}")));
    report.snapshots = snapshots.len();
    if repair {
        salvage(repo, &packs, rotten, &lost)?;
        quarantine(repo)?;
        report.repaired = !report.problems.is_empty();
    }

    let mut marks = Marks {
        lost,
        ..Marks::default()
    };
    let mut damaged: BTreeMap<PathBuf, Vec<Id>> = BTreeMap::new();
    for (id, snapshot) in snapshots.iter().rev() {
        marks.add(repo, snapshot.tree, Path::new(""));
        if !marks.missing.is_empty() {
            report.incomplete.push(*id);
        }
        for (path, _) in marks.missing.drain(..) {
            let holders = damaged.entry(path).or_default();
            if holders.last() != Some(id) {
                holders.push(*id);
            }
        }
    }
    for (path, holders) in &damaged {
        let newest = holders[0].short();
        let (path, count) = (path.display(), holders.len());
        report.problems.push(match path.to_string().as_str() {
            "" => format!("the file list of {count} snapshots is lost, newest {newest}"),
            path => format!("{path} is incomplete in {count} snapshots, newest {newest}"),
        });
    }
    report.objects = store.len();
    Ok(report)
}

fn salvage(repo: &Repo, packs: &[PackInfo], mut bad: HashSet<u32>, lost: &IdSet) -> Result<()> {
    let store = &repo.store;
    let homes = lost.iter().filter_map(|id| store.locate(id));
    bad.extend(homes.map(|at| at.pack));
    if bad.is_empty() {
        return Ok(());
    }
    let homeless = store.objects(|objects| {
        let good = |at: &u32| bad.contains(&objects.pack(*at));
        objects
            .iter()
            .filter(good)
            .map(|at| objects.id(at))
            .collect::<Vec<_>>()
    });
    for id in homeless.iter().filter(|id| !lost.contains(id)) {
        let (entry, data) = store.read(id)?;
        store.replace(*id, &entry, data)?;
    }
    store.flush()?;
    for &number in &bad {
        set_aside(repo, &packs[number as usize].path)?;
    }
    store.drop_packs(&bad)
}

fn quarantine(repo: &Repo) -> Result<()> {
    for file in fs::read_dir(repo.dir.join("packs"))? {
        let path = file?.path();
        let used = repo
            .store
            .packs()
            .iter()
            .any(|pack| pack.size > 0 && pack.path == path);
        if !used {
            set_aside(repo, &path)?;
        }
    }
    for file in fs::read_dir(repo.dir.join("snapshots"))? {
        let path = file?.path();
        if crate::repo::read_snapshot(&path).is_err() {
            set_aside(repo, &path)?;
        }
    }
    Ok(())
}

fn set_aside(repo: &Repo, path: &Path) -> Result<()> {
    let dir = repo.dir.join(DAMAGED);
    fs::create_dir_all(&dir)?;
    let name = path.file_name().context("odd file name")?;
    match fs::rename(path, dir.join(name)) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            Err(error).with_context(|| format!("moving {}", path.display()))
        }
        _ => sync_dir(&dir),
    }
}

fn hash(path: &Path) -> Result<Id> {
    let mut file = File::open(path)?;
    let mut hasher = blake3::Hasher::new();
    let mut buffer = vec![0; 1 << 20];
    loop {
        let read = file.read(&mut buffer)?;
        if read == 0 {
            return Ok(Id(*hasher.finalize().as_bytes()));
        }
        hasher.update(&buffer[..read]);
    }
}
