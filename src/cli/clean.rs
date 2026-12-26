use std::path::Path;
use std::process::ExitCode;

use anyhow::Result;
use jiff::tz::TimeZone;

use super::{local, open};
use crate::gc::{self, Options};
use crate::repo::{Access, Place, Repo, Snapshots};
use crate::snapshot::Size;
use crate::{prune, verify};

pub fn forget(dir: &Path, revisions: &[String]) -> Result<()> {
    let (_, repo) = open(dir, Access::Sweep)?;
    let found = revisions
        .iter()
        .map(|revision| Ok(repo.resolve(revision)?.0))
        .collect::<Result<Vec<_>>>()?;
    for id in &found {
        for (name, _) in repo.tags()?.iter().filter(|(_, tagged)| tagged == id) {
            repo.untag(name)?;
        }
        repo.forget(id)?;
        println!("deleted {}", id.short());
    }
    Ok(())
}

pub fn prune(dir: &Path, remote: Option<String>, dry_run: bool) -> Result<()> {
    if let Some(name) = remote {
        let (_, repo) = open(dir, Access::Read)?;
        let swept = super::remote::prune(&repo, name, dry_run)?;
        print_expired(&swept.snapshots, swept.left, dry_run);
        if swept.freed > 0 {
            println!("freed {}", Size(swept.freed));
        }
        return Ok(());
    }
    let access = if dry_run { Access::Read } else { Access::Sweep };
    let (_, repo) = open(dir, access)?;
    let mut snapshots = repo.snapshots()?;
    let expired = prune::expired(
        &snapshots,
        &repo.tags()?,
        &repo.config.keep,
        &TimeZone::system(),
    );
    let left = snapshots.len() - expired.len();
    snapshots.retain(|(id, _)| expired.contains(id));
    if !dry_run {
        for id in &expired {
            repo.forget(id)?;
        }
    }
    print_expired(&snapshots, left, dry_run);
    if dry_run {
        return Ok(());
    }
    collect(&repo, Options::default())
}

fn print_expired(expired: &Snapshots, left: usize, dry_run: bool) {
    for (id, snapshot) in expired {
        let time = local(snapshot.time);
        println!("{}  {time}  {}", id.short(), snapshot.message);
    }
    let count = expired.len();
    if dry_run {
        println!("would delete {count} snapshots and keep {left}");
    } else {
        println!("deleted {count} snapshots, {left} left");
    }
}

pub fn gc(dir: &Path, options: Options) -> Result<()> {
    let (_, repo) = open(dir, Access::Sweep)?;
    collect(&repo, options)
}

fn collect(repo: &Repo, options: Options) -> Result<()> {
    let report = gc::collect(repo, options)?;
    if report.rewritten == 0 {
        println!(
            "nothing to clean, the repository takes {}",
            Size(report.after)
        );
        return Ok(());
    }
    println!(
        "rewrote {} packs, dropped {} objects, {} -> {}",
        report.rewritten,
        report.dropped,
        Size(report.before),
        Size(report.after)
    );
    Ok(())
}

pub fn verify(dir: &Path, data: bool, repair: bool) -> Result<ExitCode> {
    let place = Place::find(dir)?;
    let report = verify::run(&place.repo, data, repair)?;
    for problem in &report.problems {
        println!("{problem}");
    }
    println!(
        "checked {} packs, {} objects, {} snapshots, {} problems",
        report.packs,
        report.objects,
        report.snapshots,
        report.problems.len()
    );
    if report.repaired {
        println!(
            "damaged files are in {}",
            place.repo.join("damaged").display()
        );
        println!("run `tuff commit --rescan` to store what the server still has");
    }
    if !report.incomplete.is_empty() {
        let ids: Vec<_> = report.incomplete.iter().map(|id| id.short()).collect();
        println!(
            "if they stay incomplete, drop them with `tuff forget {}`",
            ids.join(" ")
        );
    }
    Ok(match report.problems.len() {
        0 => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}
