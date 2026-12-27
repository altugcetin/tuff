mod bucket;
mod pipe;
mod sweep;

use std::collections::HashMap;
use std::fmt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use self::bucket::Bucket;
use self::pipe::{Address, Pipe};
pub use self::sweep::Swept;
use crate::config;
use crate::id::{Id, IdSet};
use crate::repo::{self, Repo};
use crate::s3;
use crate::snapshot::{Size, Snapshot};
use crate::store::Store;
use crate::sync::{Listed, Listing, Mode};
use crate::walk::Marks;

const GAPS: usize = 1 << 19;

#[derive(Default)]
pub struct Report {
    pub snapshots: usize,
    pub objects: usize,
    pub size: u64,
    pub notes: Vec<String>,
}

pub trait Remote: Send {
    fn listing(&self) -> &Listing;
    fn read(&mut self, id: &Id) -> Result<String>;
    fn fetch(&mut self, store: &Store, ids: &[Id], report: &mut Report) -> Result<()>;
    fn send(&mut self, repo: &Repo, marks: Marks, report: &mut Report) -> Result<()>;
    fn send_snapshot(&mut self, repo: &Repo, id: &Id, report: &mut Report) -> Result<()>;
    fn send_tag(&mut self, name: &str, id: &Id) -> Result<()>;
    fn close(self: Box<Self>) -> Result<()>;
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = Size(self.size);
        write!(
            f,
            "{} snapshots, {} objects, {size}",
            self.snapshots, self.objects
        )
    }
}

impl Report {
    fn count(&mut self, repo: &Repo, sent: &[u32]) {
        self.size += repo.store.objects(|objects| {
            let sizes = sent.iter().map(|&at| u64::from(objects.entry(at).len));
            sizes.sum::<u64>()
        });
        self.objects += sent.len();
    }
}

pub fn connect<T>(
    settings: &config::Remote,
    mode: Mode,
    repo: Option<&Path>,
    moved: &Arc<AtomicU64>,
    work: impl FnOnce(&mut dyn Remote) -> Result<T>,
) -> Result<T> {
    let mut remote: Box<dyn Remote> = if s3::split(&settings.url).is_some() {
        Box::new(Bucket::open(settings, mode, repo, moved)?)
    } else {
        Box::new(Pipe::open(&settings.url, mode, moved)?)
    };
    let result = work(&mut *remote);
    let closed = remote.close();
    let value = result?;
    closed?;
    Ok(value)
}

pub fn sweep(
    settings: &config::Remote,
    repo: &Repo,
    dry_run: bool,
    moved: &Arc<AtomicU64>,
) -> Result<Swept> {
    let bucket = s3::split(&settings.url).is_some();
    ensure!(
        bucket,
        "this remote cleans up on its own side, with `tuff -C ... prune`"
    );
    let keep = settings.keep.as_ref().unwrap_or(&repo.config.keep);
    Bucket::open(settings, Mode::Write, Some(&repo.dir), moved)?.sweep(repo, keep, dry_run)
}

pub fn normalize(url: &str) -> Result<String> {
    if let Some((bucket, folder)) = s3::split(url) {
        ensure!(!bucket.is_empty(), "the address has no bucket");
        let url = format!("s3://{bucket}/{folder}");
        return Ok(url.trim_end_matches('/').to_owned());
    }
    match Address::parse(url)? {
        Address::Local(path) => {
            let path = std::path::absolute(path)?;
            let path = path.to_str().context("the path is not valid UTF-8")?;
            Ok(path.to_owned())
        }
        Address::Ssh { .. } => Ok(url.to_owned()),
    }
}

pub fn read(remote: &mut dyn Remote, id: &Id) -> Result<(Snapshot, String)> {
    let text = remote.read(id)?;
    ensure!(
        Id::of(text.as_bytes()) == *id,
        "snapshot {id} arrived damaged"
    );
    Ok((repo::parse_snapshot(&text)?, text))
}

pub fn push(remote: &mut dyn Remote, repo: &Repo, all: bool) -> Result<Report> {
    let ours = Listing::of(repo)?;
    let chosen = choose(&ours, remote.listing(), all);
    let mut report = Report::default();
    if !chosen.is_empty() {
        let mut marks = Marks::default();
        for (id, snapshot) in repo.snapshots()? {
            if chosen.contains(&id) {
                marks.add(repo, snapshot.tree, Path::new(""));
            }
        }
        let lost = marks.missing.len();
        ensure!(
            lost == 0,
            "{lost} objects are missing or damaged, run `tuff verify --repair`"
        );
        remote.send(repo, marks, &mut report)?;
        for Listed { id, .. } in &ours.snapshots {
            if chosen.contains(id) {
                remote.send_snapshot(repo, id, &mut report)?;
                report.snapshots += 1;
            }
        }
    }

    let mut there = remote.listing().ids();
    there.extend(&chosen);
    for (name, id) in ours.tags.iter().filter(|(_, id)| there.contains(id)) {
        let taken = remote.listing().tags.iter().find(|(tag, _)| tag == name);
        match taken.map(|(_, taken)| taken == id) {
            None => remote.send_tag(name, id)?,
            Some(true) => {}
            Some(false) => {
                let note = format!("tag {name} is another snapshot on the remote, left alone");
                report.notes.push(note);
            }
        }
    }
    Ok(report)
}

pub fn pull(remote: &mut dyn Remote, repo: &Repo, all: bool) -> Result<Report> {
    let ours = Listing::of(repo)?;
    let mut chosen = choose(remote.listing(), &ours, all);
    let mut wanted = Vec::new();
    for Listed { id, shard, .. } in &remote.listing().snapshots {
        if repo.shard.is_some() && repo.shard != *shard {
            chosen.remove(id);
        } else if chosen.contains(id) {
            wanted.push(*id);
        }
    }
    let mut report = Report::default();
    let mut texts = Vec::new();
    for id in &wanted {
        let (snapshot, text) = read(remote, id)?;
        texts.push((snapshot.tree, text));
    }

    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    let mut marks = Marks::default();
    let mut asked = Vec::new();
    loop {
        let mut gaps = IdSet::default();
        for (tree, _) in &texts {
            gaps.extend(marks.gaps(repo, *tree));
            if gaps.len() >= GAPS {
                break;
            }
        }
        let mut gaps: Vec<_> = gaps.into_iter().collect();
        if gaps.is_empty() {
            break;
        }
        gaps.par_sort_unstable();
        ensure!(gaps != asked, "the remote lacks {} objects", gaps.len());
        pool.install(|| remote.fetch(&repo.store, &gaps, &mut report))?;
        asked = gaps;
    }
    for (_, text) in &texts {
        repo.save_text(text)?;
        report.snapshots += 1;
    }

    let mut here = ours.ids();
    here.extend(&chosen);
    let tags = &remote.listing().tags;
    for (name, id) in tags.iter().filter(|(_, id)| here.contains(id)) {
        match ours.tags.iter().find(|(tag, _)| tag == name) {
            None => repo.tag(name, id)?,
            Some((_, taken)) if taken != id => {
                let note = format!("tag {name} is another snapshot on the remote, left alone");
                report.notes.push(note);
            }
            Some(_) => {}
        }
    }
    Ok(report)
}

fn choose(from: &Listing, to: &Listing, all: bool) -> IdSet {
    let there = to.ids();
    let (shared, mut missing): (Vec<_>, Vec<_>) = from
        .snapshots
        .iter()
        .partition(|snapshot| there.contains(&snapshot.id));
    let mut newest = HashMap::new();
    for Listed { time, shard, .. } in shared {
        let newest = newest.entry(shard).or_insert(*time);
        *newest = (*newest).max(*time);
    }
    let tagged: IdSet = from.tags.iter().map(|(_, id)| *id).collect();
    missing.retain(|Listed { id, time, shard }| {
        let newer = newest.get(shard).is_none_or(|newest| time > newest);
        all || newer || tagged.contains(id)
    });
    missing.into_iter().map(|snapshot| snapshot.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_newer_and_tagged_snapshots_travel() {
        let snapshot = |number: i64| Listed {
            id: Id::of(&number.to_be_bytes()),
            time: jiff::Timestamp::from_second(number).unwrap(),
            shard: (number > 100).then(|| "north".to_owned()),
        };
        let from = Listing {
            snapshots: (1..=6).map(snapshot).collect(),
            tags: vec![("event".into(), snapshot(2).id)],
        };
        let to = Listing {
            snapshots: vec![snapshot(4)],
            tags: Vec::new(),
        };
        let ids = |numbers: &[i64]| numbers.iter().map(|n| snapshot(*n).id).collect::<IdSet>();
        assert!(choose(&from, &to, false) == ids(&[2, 5, 6]));
        assert!(choose(&from, &to, true) == ids(&[1, 2, 3, 5, 6]));
        assert!(choose(&from, &Listing::default(), false).len() == 6);

        let from = Listing {
            snapshots: [1, 2, 101, 102].map(snapshot).to_vec(),
            tags: Vec::new(),
        };
        let to = Listing {
            snapshots: vec![snapshot(101)],
            tags: Vec::new(),
        };
        assert!(choose(&from, &to, false) == ids(&[1, 2, 102]));
    }
}
