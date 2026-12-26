use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use clap::Args;

use super::{inside, scanned, watched_progress, with_meter};
use crate::backup::{self, Options, Outcome};
use crate::config::Ignore;
use crate::repo::{Access, Place};
use crate::restore::{self, Area, Restore};
use crate::snapshot::Size;

#[derive(Args)]
pub struct RestoreArgs {
    revision: String,
    #[arg(help = "Files or folders to restore, everything when left out")]
    paths: Vec<PathBuf>,
    #[arg(
        help = "Write into an empty folder instead of the server folder",
        long,
        value_name = "DIR"
    )]
    to: Option<PathBuf>,
    #[arg(
        help = "Only these chunks, x1,z1..x2,z2 in chunk coordinates",
        long,
        value_name = "AREA",
        conflicts_with = "to",
        allow_hyphen_values = true
    )]
    chunks: Option<String>,
    #[arg(help = "Only the chunks touching these blocks, x1,z1..x2,z2", long, value_name = "AREA", conflicts_with_all = ["to", "chunks"], allow_hyphen_values = true)]
    blocks: Option<String>,
    #[arg(help = "Do not save the current state first", long)]
    no_snapshot: bool,
}

pub fn restore(dir: &Path, args: RestoreArgs) -> Result<()> {
    let area = match (&args.chunks, &args.blocks) {
        (Some(area), _) => Some(Area::chunks(area)?),
        (_, Some(area)) => Some(Area::blocks(area)?),
        _ => None,
    };
    let place = Place::find(dir)?;
    let mut paths = args
        .paths
        .iter()
        .map(|path| inside(&place, dir, path))
        .collect::<Result<Vec<_>>>()?;
    if paths.is_empty() {
        paths.push(PathBuf::new());
    }
    match args.to {
        Some(to) => {
            let repo = place.open(Access::Read)?;
            let tree = repo.resolve(&args.revision)?.1.tree;
            fs::create_dir_all(&to)?;
            let to = to.canonicalize()?;
            ensure!(
                fs::read_dir(&to)?.next().is_none(),
                "{} is not empty",
                to.display()
            );
            let restore = Restore {
                repo: &repo,
                ignore: Ignore::new(&[])?,
                root: &to,
                removing: false,
            };
            for path in &paths {
                let target = restore::find(&repo, tree, path)?
                    .with_context(|| format!("no {} in {}", path.display(), args.revision))?;
                report(&restore.run(path, Some(target), None)?);
            }
        }
        None => return restore_in_place(&place, &args.revision, &paths, area, args.no_snapshot),
    }
    Ok(())
}

fn restore_in_place(
    place: &Place,
    revision: &str,
    paths: &[PathBuf],
    area: Option<Area>,
    no_snapshot: bool,
) -> Result<()> {
    let world = place.world()?;
    for path in paths {
        restore::ensure_stopped(&world.join(path))?;
        for lock in restore::worlds_around(world, path) {
            restore::ensure_stopped(&lock)?;
        }
    }
    let repo = place.open(Access::Write)?;
    let (id, wanted) = repo.resolve(revision)?;
    if let Some(shard) = &wanted.shard {
        ensure!(
            wanted.shard == repo.shard,
            "{revision} is from shard {shard}, use --to to look at it"
        );
    }
    for path in paths {
        if restore::find(&repo, wanted.tree, path)?.is_none() {
            bail!("no {} in {}", path.display(), id.short());
        }
    }

    let current = if no_snapshot && area.is_none() {
        None
    } else {
        let progress = watched_progress()?;
        let options = Options {
            message: format!("before restoring {}", id.short()),
            ..Options::default()
        };
        let source = repo.source(world);
        let (outcome, notes) = with_meter(
            || scanned(&progress),
            || backup::commit(&repo, &source, &options, &progress),
        )?;
        let unread = matches!(&outcome, Outcome::Saved(_, saved) if !saved.unread.is_empty());
        ensure!(
            !unread,
            "the current state could not be saved: {}",
            notes.join(", ")
        );
        match outcome {
            Outcome::Saved(id, saved) => {
                println!("saved the current state as {}", id.short());
                Some(saved.tree)
            }
            Outcome::Unchanged(id) => Some(repo.resolve(&id.to_string())?.1.tree),
        }
    };

    for path in paths {
        let target = restore::find(&repo, wanted.tree, path)?;
        let now = match current {
            Some(tree) => restore::find(&repo, tree, path)?,
            None => None,
        };
        if let Some(area) = area {
            let count = restore::restore_area(&repo, world, path, target, now, area)?;
            println!("restored {count} chunks");
            continue;
        }
        let restore = Restore {
            repo: &repo,
            ignore: Ignore::new(&repo.config.exclude)?,
            root: world,
            removing: true,
        };
        report(&restore.run(path, target, now)?);
    }
    Ok(())
}

pub fn report(counts: &restore::Counts) {
    let load = |count: &AtomicU64| count.load(Ordering::Relaxed);
    let (written, removed) = (load(&counts.written), load(&counts.removed));
    println!(
        "restored {written} files, {}, removed {removed}",
        Size(load(&counts.size))
    );
}
