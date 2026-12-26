use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use jiff::Timestamp;

use super::{Screen, inside, local, open, scanned, with_meter};
use crate::backup::{self, Progress};
use crate::content;
use crate::diff::{self, Change, Trees};
use crate::region::{Format, Position};
use crate::repo::Access;
use crate::restore;
use crate::snapshot::Size;
use crate::tree::{Entry, Node};

pub fn status(dir: &Path, revision: &str, chunks: bool) -> Result<()> {
    let (place, repo) = open(dir, Access::Read)?;
    let world = place.world()?;
    let source = repo.source(world);
    let (id, head) = repo.resolve(revision)?;
    let progress = Progress::default();
    let mut scan = with_meter(
        || scanned(&progress),
        || backup::scan(&repo, &source, Some(&head), false, true, &progress),
    )?;
    for note in &scan.notes {
        eprintln!("warning: {note}");
    }
    let root = scan.root;
    let changes = Trees::with_scan(&repo, &mut scan).compare(Some(head.tree), Some(root))?;
    if changes.is_empty() {
        println!("nothing changed since {}", id.short());
    }
    print_changes(&changes, chunks, |change| {
        let (Some(old), Some(_)) = (&change.before, &change.after) else {
            return Ok(None);
        };
        let (Node::Region { groups, .. }, Some(format)) = (&old.node, Format::of(&change.path))
        else {
            return Ok(None);
        };
        let Ok((_, now)) = format.decode(&fs::read(world.join(&change.path))?) else {
            return Ok(None);
        };
        let then = content::region(&repo.store, groups, |_| true)?;
        Ok(Some(diff::different(&then, &now)))
    })
}

pub fn diff(dir: &Path, from: &str, to: &str, chunks: bool) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let (before, after) = (repo.resolve(from)?.1.tree, repo.resolve(to)?.1.tree);
    let changes = Trees::new(&repo).compare(Some(before), Some(after))?;
    print_changes(&changes, chunks, |change| {
        match (&change.before, &change.after) {
            (Some(old), Some(new)) => diff::changed_chunks(&repo.store, &old.node, &new.node),
            _ => Ok(None),
        }
    })
}

fn print_changes(
    changes: &[Change],
    list: bool,
    chunks: impl Fn(&Change) -> Result<Option<Vec<usize>>>,
) -> Result<()> {
    let mut out = Screen::open();
    for change in changes {
        let path = change.path.display();
        let kind = match (&change.before, &change.after) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ => 'M',
        };
        let Some(chunks) = chunks(change)? else {
            writeln!(out, "{kind} {path}")?;
            continue;
        };
        let place = |&index: &usize| match change.path.file_name().and_then(Position::of) {
            Some(position) => position.chunk(index),
            None => ((index % 32) as i64, (index / 32) as i64),
        };
        let mut chunks: Vec<_> = chunks.iter().map(place).collect();
        chunks.sort_by_key(|&(x, z)| (z, x));
        chunks.dedup();
        let plural = if chunks.len() == 1 { "" } else { "s" };
        writeln!(out, "{kind} {path} ({} chunk{plural})", chunks.len())?;
        if list {
            for (x, z) in chunks {
                writeln!(out, "    {x} {z}")?;
            }
        }
    }
    out.flush()?;
    Ok(())
}

pub fn log(dir: &Path, max: Option<usize>) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let tags = repo.tags()?;
    let snapshots = match &repo.shard {
        Some(shard) => repo.history(Some(shard))?,
        None => repo.snapshots()?,
    };
    let mut out = Screen::open();
    for (id, snapshot) in snapshots.iter().rev().take(max.unwrap_or(usize::MAX)) {
        let names: Vec<_> = tags
            .iter()
            .filter(|(_, tagged)| tagged == id)
            .map(|(name, _)| format!(" [{name}]"))
            .collect();
        let shard = snapshot.shard.as_ref().filter(|_| repo.shard.is_none());
        let shard = shard.map(|name| format!(" {name}:")).unwrap_or_default();
        let mut line = format!(
            "{}  {}  {:>7}  +{:<7}{shard}{} {}",
            id.short(),
            local(snapshot.time),
            Size(snapshot.size).to_string(),
            Size(snapshot.added).to_string(),
            names.concat(),
            snapshot.message.lines().next().unwrap_or_default()
        );
        if !snapshot.unread.is_empty() {
            line += &format!(" ({} unread)", snapshot.unread.len());
        }
        writeln!(out, "{}", line.trim_end())?;
    }
    out.flush()?;
    Ok(())
}

pub fn list(dir: &Path, revision: &str, path: Option<PathBuf>) -> Result<()> {
    let (place, repo) = open(dir, Access::Read)?;
    let path = match path {
        Some(path) => inside(&place, dir, &path)?,
        None => PathBuf::new(),
    };
    let tree = repo.resolve(revision)?.1.tree;
    let found = restore::find(&repo, tree, &path)?
        .with_context(|| format!("no {} in {revision}", path.display()))?;
    let entries = match found.node {
        Node::Dir(id) => repo.tree(&id)?.entries,
        _ => vec![found],
    };
    let mut out = Screen::open();
    for Entry { name, meta, node } in &entries {
        let time = local(Timestamp::from_nanosecond(meta.mtime.into())?);
        let (size, end) = match node {
            Node::Dir(_) => (String::from("-"), "/"),
            _ => (Size(node.size()).to_string(), ""),
        };
        writeln!(out, "{size:>8}  {time}  {}{end}", name.display())?;
    }
    out.flush()?;
    Ok(())
}

pub fn cat(dir: &Path, revision: &str, path: &Path) -> Result<()> {
    let (place, repo) = open(dir, Access::Read)?;
    let path = inside(&place, dir, path)?;
    let tree = repo.resolve(revision)?.1.tree;
    let entry = restore::find(&repo, tree, &path)?
        .with_context(|| format!("no {} in {revision}", path.display()))?;
    let mut out = Screen::open();
    content::write(&repo.store, &entry.node, &mut out)?;
    out.flush()?;
    Ok(())
}

pub fn stats(dir: &Path) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let snapshots = repo.snapshots()?;
    let total = snapshots.iter().map(|(_, snapshot)| snapshot.size).sum();
    let packs = repo.store.packs();
    let stored = packs.iter().map(|pack| pack.size).sum();
    println!("snapshots   {}", snapshots.len());
    if let (Some((_, first)), Some((_, last))) = (snapshots.first(), snapshots.last()) {
        println!("oldest      {}", local(first.time));
        println!("newest      {}, {}", local(last.time), Size(last.size));
    }
    println!("full copies {}", Size(total));
    println!(
        "repository  {} in {} packs, {} objects",
        Size(stored),
        packs.len(),
        repo.store.len()
    );
    Ok(())
}
