use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{stdin, stdout};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};

use super::{open, with_meter};
use crate::config::{Config, Ignore, Remote};
use crate::remote::{self, Report, normalize};
use crate::repo::{Access, Place, check_tag};
use crate::restore::{self, Restore};
use crate::shard::Share;
use crate::snapshot::Size;
use crate::sync::{self, Link, Mode};

pub fn list(dir: &Path) -> Result<()> {
    let place = Place::find(dir)?;
    for (name, remote) in Config::load(&place.repo.join("config.toml"))?.remotes {
        let auto = if remote.auto { "  auto" } else { "" };
        println!("{name}  {}{auto}", remote.url);
    }
    Ok(())
}

pub fn add(dir: &Path, name: &str, url: &str, auto: bool) -> Result<()> {
    check_tag(name).with_context(|| format!("{name:?} cannot be a remote"))?;
    let place = Place::find(dir)?;
    let url = normalize(url)?;
    let found = remote::connect(&url, Mode::Create, &Arc::default(), |remote| {
        Ok(remote.snapshots().len())
    })?;
    let config = place.repo.join("config.toml");
    Config::add_remote(&config, name, Remote { url, auto })?;
    println!("added {name}, it holds {found} snapshots");
    Ok(())
}

pub fn push(dir: &Path, name: Option<String>, all: bool) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let url = address(&repo.config, name)?;
    let report = transfer(&url, Mode::Write, |remote| remote.push(&repo, all))?;
    describe("pushed", &report);
    Ok(())
}

pub fn pull(dir: &Path, name: Option<String>, all: bool) -> Result<()> {
    let (_, repo) = open(dir, Access::Write)?;
    let url = address(&repo.config, name)?;
    let report = transfer(&url, Mode::Read, |remote| remote.pull(&repo, all))?;
    describe("pulled", &report);
    Ok(())
}

pub fn clone(dir: &Path, url: &str, keep: Option<PathBuf>, shard: Option<String>) -> Result<()> {
    let url = normalize(url)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    ensure!(
        fs::read_dir(dir)?.next().is_none(),
        "{} is not empty",
        dir.display()
    );
    let mut made = None;
    let pulled = transfer(&url, Mode::Read, |remote| {
        let share = share(remote, shard)?;
        let share = share
            .as_ref()
            .map(|(name, share)| (&name[..], share.clone()));
        let place = Place::create(dir, keep.as_deref(), share)?;
        let origin = Remote {
            url: url.clone(),
            auto: false,
        };
        Config::add_remote(&place.repo.join("config.toml"), "origin", origin)?;
        let repo = place.open(Access::Write)?;
        let report = remote.pull(&repo, true);
        made = Some((place, repo));
        report
    });
    let Some((place, repo)) = made else {
        return pulled.map(drop);
    };
    describe(
        "pulled",
        &pulled.context("run `tuff pull` in the new folder to go on")?,
    );
    if repo.snapshots()?.is_empty() {
        return Ok(());
    }
    let tree = repo.resolve("HEAD")?.1.tree;
    let restore = Restore {
        repo: &repo,
        ignore: Ignore::new(&[])?,
        root: &place.root,
        removing: false,
    };
    let target = restore::find(&repo, tree, Path::new(""))?;
    super::restore::report(&restore.run(Path::new(""), target, None)?);
    Ok(())
}

fn share(remote: &mut remote::Remote, wanted: Option<String>) -> Result<Option<(String, Share)>> {
    let names: BTreeSet<_> = remote
        .snapshots()
        .iter()
        .map(|snapshot| snapshot.shard.clone())
        .collect();
    let list = || {
        names
            .iter()
            .flatten()
            .cloned()
            .collect::<Vec<_>>()
            .join(", ")
    };
    let name = match wanted {
        Some(name) => {
            let known = names.contains(&Some(name.clone()));
            ensure!(known, "there is no shard {name}, only {}", list());
            name
        }
        None if names.is_empty() || names.contains(&None) => return Ok(None),
        None => {
            ensure!(names.len() == 1, "choose one with --shard: {}", list());
            list()
        }
    };
    let line = remote.snapshots().iter();
    let line = line.filter(|snapshot| snapshot.shard.as_ref() == Some(&name));
    let newest = line
        .max_by_key(|snapshot| snapshot.time)
        .map(|newest| newest.id);
    let newest = newest.context("the shard has no snapshots")?;
    let share = remote.read(&newest)?.0.share.unwrap_or_default();
    Ok(Some((name, share)))
}

pub fn serve(path: &Path) -> Result<()> {
    let input = File::from(stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(stdout().as_fd().try_clone_to_owned()?);
    sync::serve(path, Link::new(input, output))
}

fn transfer(
    url: &str,
    mode: Mode,
    work: impl FnOnce(&mut remote::Remote) -> Result<Report>,
) -> Result<Report> {
    let moved: Arc<AtomicU64> = Arc::default();
    let line = || Size(moved.load(Ordering::Relaxed)).to_string();
    with_meter(line, || remote::connect(url, mode, &moved, work))
}

fn address(config: &Config, name: Option<String>) -> Result<String> {
    let Some(name) = name else {
        let mut remotes = config.remotes.values();
        let only = remotes.next().filter(|_| config.remotes.len() == 1);
        let only = only.context("say which remote, `tuff remote` lists them")?;
        return Ok(only.url.clone());
    };
    if let Some(remote) = config.remotes.get(&name) {
        return Ok(remote.url.clone());
    }
    ensure!(name.contains(['/', ':']), "no remote {name}");
    normalize(&name)
}

fn describe(verb: &str, report: &Report) {
    for note in &report.notes {
        eprintln!("warning: {note}");
    }
    if report.snapshots == 0 {
        println!("nothing new");
    } else {
        println!("{verb} {report}");
    }
}
