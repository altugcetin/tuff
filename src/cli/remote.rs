use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io::{stdin, stdout};
use std::os::fd::AsFd;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, ensure};
use clap::Args;

use super::{open, with_meter};
use crate::config::{Config, Ignore, Remote};
use crate::remote::{self, Report, Swept, normalize};
use crate::repo::{Access, Place, Repo, check_tag};
use crate::restore::{self, Restore};
use crate::s3;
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

#[derive(Args)]
pub struct BucketArgs {
    #[arg(
        help = "Address of the S3 server, Amazon when left out",
        long,
        value_name = "URL"
    )]
    endpoint: Option<String>,
    #[arg(help = "Region of the bucket", long)]
    region: Option<String>,
    #[arg(
        help = "Take the keys from this profile in ~/.aws/credentials",
        long,
        value_name = "NAME"
    )]
    profile: Option<String>,
}

impl BucketArgs {
    fn settings(self, url: &str) -> Result<Remote> {
        let mut remote = Remote::new(normalize(url)?);
        let given = self.endpoint.is_some() || self.region.is_some() || self.profile.is_some();
        if s3::split(&remote.url).is_none() {
            ensure!(!given, "only s3:// addresses take these options");
            return Ok(remote);
        }
        (remote.endpoint, remote.region) = (self.endpoint, self.region);
        remote.profile = self.profile;
        s3::complete(&mut remote);
        Ok(remote)
    }
}

pub fn add(
    dir: &Path,
    name: &str,
    url: &str,
    auto: bool,
    prune: bool,
    bucket: BucketArgs,
) -> Result<()> {
    check_tag(name).with_context(|| format!("{name:?} cannot be a remote"))?;
    let place = Place::find(dir)?;
    let mut settings = bucket.settings(url)?;
    (settings.auto, settings.prune) = (auto, prune);
    let bucket = s3::split(&settings.url).is_some();
    ensure!(bucket || !prune, "only s3:// remotes are pruned from here");
    let repo = Some(place.repo.as_path());
    let found = remote::connect(&settings, Mode::Create, repo, &Arc::default(), |remote| {
        Ok(remote.listing().snapshots.len())
    })?;
    let config = place.repo.join("config.toml");
    Config::add_remote(&config, name, settings)?;
    println!("added {name}, it holds {found} snapshots");
    Ok(())
}

pub fn push(dir: &Path, name: Option<String>, all: bool) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let settings = find(&repo.config, name)?;
    let report = transfer(&settings, Mode::Write, Some(&repo.dir), |remote| {
        remote::push(remote, &repo, all)
    })?;
    describe("pushed", &report);
    Ok(())
}

pub fn pull(dir: &Path, name: Option<String>, all: bool) -> Result<()> {
    let (_, repo) = open(dir, Access::Write)?;
    let settings = find(&repo.config, name)?;
    let report = transfer(&settings, Mode::Read, Some(&repo.dir), |remote| {
        remote::pull(remote, &repo, all)
    })?;
    describe("pulled", &report);
    Ok(())
}

pub fn clone(
    dir: &Path,
    url: &str,
    keep: Option<PathBuf>,
    shard: Option<String>,
    bucket: BucketArgs,
) -> Result<()> {
    let settings = bucket.settings(url)?;
    fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    ensure!(
        fs::read_dir(dir)?.next().is_none(),
        "{} is not empty",
        dir.display()
    );
    let mut made = None;
    let pulled = transfer(&settings, Mode::Read, None, |remote| {
        let share = share(remote, shard)?;
        let share = share
            .as_ref()
            .map(|(name, share)| (&name[..], share.clone()));
        let place = Place::create(dir, keep.as_deref(), share)?;
        let config = place.repo.join("config.toml");
        Config::add_remote(&config, "origin", settings.clone())?;
        let repo = place.open(Access::Write)?;
        let report = remote::pull(remote, &repo, true);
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

fn share(
    remote: &mut dyn remote::Remote,
    wanted: Option<String>,
) -> Result<Option<(String, Share)>> {
    let snapshots = &remote.listing().snapshots;
    let names: BTreeSet<_> = snapshots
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
    let line = snapshots.iter();
    let line = line.filter(|snapshot| snapshot.shard.as_ref() == Some(&name));
    let newest = line
        .max_by_key(|snapshot| snapshot.time)
        .map(|newest| newest.id);
    let newest = newest.context("the shard has no snapshots")?;
    let share = remote::read(remote, &newest)?.0.share.unwrap_or_default();
    Ok(Some((name, share)))
}

pub fn serve(path: &Path) -> Result<()> {
    let input = File::from(stdin().as_fd().try_clone_to_owned()?);
    let output = File::from(stdout().as_fd().try_clone_to_owned()?);
    sync::serve(path, Link::new(input, output))
}

fn transfer(
    settings: &Remote,
    mode: Mode,
    repo: Option<&Path>,
    work: impl FnOnce(&mut dyn remote::Remote) -> Result<Report>,
) -> Result<Report> {
    let moved: Arc<AtomicU64> = Arc::default();
    let line = || Size(moved.load(Ordering::Relaxed)).to_string();
    with_meter(line, || remote::connect(settings, mode, repo, &moved, work))
}

fn find(config: &Config, name: Option<String>) -> Result<Remote> {
    let Some(name) = name else {
        let mut remotes = config.remotes.values();
        let only = remotes.next().filter(|_| config.remotes.len() == 1);
        return only
            .cloned()
            .context("say which remote, `tuff remote` lists them");
    };
    if let Some(remote) = config.remotes.get(&name) {
        return Ok(remote.clone());
    }
    ensure!(name.contains(['/', ':']), "no remote {name}");
    Ok(Remote::new(normalize(&name)?))
}

pub fn prune(repo: &Repo, name: String, dry_run: bool) -> Result<Swept> {
    let settings = find(&repo.config, Some(name))?;
    let moved: Arc<AtomicU64> = Arc::default();
    let line = || Size(moved.load(Ordering::Relaxed)).to_string();
    with_meter(line, || remote::sweep(&settings, repo, dry_run, &moved))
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
