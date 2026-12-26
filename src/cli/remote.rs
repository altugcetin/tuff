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
use crate::repo::{Access, Place, Repo, check_tag};
use crate::restore::{self, Restore};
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
        Ok(remote.snapshots())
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

pub fn clone(dir: &Path, url: &str, repo: Option<PathBuf>) -> Result<()> {
    let url = normalize(url)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    ensure!(
        fs::read_dir(dir)?.next().is_none(),
        "{} is not empty",
        dir.display()
    );
    let place = Place::create(dir, repo.as_deref())?;
    let origin = Remote {
        url: url.clone(),
        auto: false,
    };
    Config::add_remote(&place.repo.join("config.toml"), "origin", origin)?;

    let repo = Repo::open(&place.repo, Access::Write)?;
    let report = transfer(&url, Mode::Read, |remote| remote.pull(&repo, true))
        .context("run `tuff pull` in the new folder to go on")?;
    describe("pulled", &report);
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
