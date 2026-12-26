use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use anyhow::{Context, Result, ensure};
use clap::Args;
use jiff::SignedDuration;

use super::{inside, local};
use crate::join::{Join, Part};
use crate::repo::{Access, Place, Repo, shards};
use crate::shard::{Share, Span};
use crate::snapshot::Snapshot;

const APART: SignedDuration = SignedDuration::from_mins(5);

#[derive(Args)]
pub struct ShardArgs {
    #[arg(
        help = "The folder is one part of a world split over several servers, under this name",
        long,
        value_name = "NAME"
    )]
    shard: Option<String>,
    #[arg(
        help = "Blocks the shard owns, 0.. or ..-1 or -500..499",
        long,
        value_name = "RANGE",
        requires = "shard",
        allow_hyphen_values = true
    )]
    x: Option<Span>,
    #[arg(
        help = "The same for the other axis",
        long,
        value_name = "RANGE",
        requires = "shard",
        allow_hyphen_values = true
    )]
    z: Option<Span>,
    #[arg(
        help = "World folders the shard owns, all when left out",
        long = "world",
        value_name = "FOLDER",
        requires = "shard"
    )]
    worlds: Vec<String>,
}

#[derive(Args)]
pub struct JoinArgs {
    #[arg(help = "HEAD, a time like @2h or a tag, looked up in every shard")]
    revision: String,
    #[arg(help = "Files or folders to join, everything when left out")]
    paths: Vec<PathBuf>,
    #[arg(help = "An empty folder to write to", long, value_name = "DIR")]
    to: PathBuf,
}

impl ShardArgs {
    pub fn share(&self) -> Option<(&str, Share)> {
        let share = Share {
            x: self.x.unwrap_or_default(),
            z: self.z.unwrap_or_default(),
            worlds: self.worlds.clone(),
        };
        Some((self.shard.as_deref()?, share))
    }
}

pub fn join(dir: &Path, args: JoinArgs) -> Result<()> {
    let place = Place::find(dir)?;
    let repo = place.open(Access::Read)?;
    let mut paths = args
        .paths
        .iter()
        .map(|path| inside(&place, dir, path))
        .collect::<Result<Vec<_>>>()?;
    if paths.is_empty() {
        paths.push(PathBuf::new());
    }
    let found = pick(&repo, &args.revision)?;
    for (name, snapshot) in &found {
        println!("{name}  {}", local(snapshot.time));
    }
    let times = || found.iter().map(|(_, snapshot)| snapshot.time);
    let (first, last) = (times().min(), times().max());
    if let (Some(first), Some(last)) = (first, last)
        && last.duration_since(first) > APART
    {
        eprintln!("warning: the snapshots are not from the same moment");
    }

    let part = |(name, snapshot): (String, Snapshot)| {
        let share = snapshot.share.or_else(|| repo.config.share(Some(&name)));
        Ok(Part {
            claim: share.unwrap_or_default().claim()?,
            tree: snapshot.tree,
            name,
        })
    };
    let parts = found.into_iter().map(part).collect::<Result<Vec<_>>>()?;
    fs::create_dir_all(&args.to)?;
    let to = args.to.canonicalize()?;
    ensure!(
        fs::read_dir(&to)?.next().is_none(),
        "{} is not empty",
        to.display()
    );
    let join = Join::new(&repo, &parts, &to);
    for path in &paths {
        join.run(path)?;
    }
    for note in join.notes.lock().unwrap().iter() {
        eprintln!("warning: {note}");
    }
    let unclaimed = join.unclaimed.load(Ordering::Relaxed);
    if unclaimed > 0 {
        eprintln!("warning: {unclaimed} chunks belong to no shard, their newest copy was taken");
    }
    let disputed = join.disputed.load(Ordering::Relaxed);
    if disputed > 0 {
        eprintln!("warning: {disputed} chunks belong to several shards, the newest copy was taken");
    }
    super::restore::report(&join.counts);
    Ok(())
}

fn pick(repo: &Repo, revision: &str) -> Result<Vec<(String, Snapshot)>> {
    let snapshots = repo.snapshots()?;
    let tags = repo.tags()?;
    let names = shards(&snapshots).into_iter().flatten();
    let found = names.map(|name| {
        let tag = format!("{revision}-{name}");
        let revision = if tags.iter().any(|(known, _)| *known == tag) {
            tag
        } else {
            format!("{name}:{revision}")
        };
        let (_, snapshot) = repo
            .resolve(&revision)
            .with_context(|| format!("shard {name}"))?;
        Ok((name.to_owned(), snapshot))
    });
    let found = found.collect::<Result<Vec<_>>>()?;
    ensure!(!found.is_empty(), "there are no snapshots of shards");
    Ok(found)
}
