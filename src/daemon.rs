use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use jiff::Timestamp;

use crate::backup::{Options, Outcome, Progress};
use crate::config::Config;
use crate::remote;
use crate::repo::{Access, Place, Repo};
use crate::snapshot::Size;
use crate::sync::Mode;
use crate::{gc, job, prune, verify};

const TICK: Duration = Duration::from_secs(1);

struct Daemon<'a> {
    place: &'a Place,
    config: Config,
    stop: Arc<AtomicBool>,
}

pub fn run(place: &Place, stop: Arc<AtomicBool>) -> Result<()> {
    let world = place.world()?;
    let lock = File::create(place.repo.join("daemon.lock"))?;
    ensure!(
        lock.try_lock().is_ok(),
        "a daemon is running for this repository already"
    );
    let repo = Repo::open(&place.repo, Access::Read)?;
    let newest = repo.snapshots()?.pop().map(|(_, snapshot)| snapshot.time);
    let mut daemon = Daemon {
        place,
        config: repo.config.clone(),
        stop,
    };
    drop(repo);

    let every = daemon.config.schedule.every;
    println!("backing up {} every {every}", world.display());
    daemon.step("resuming the server", |daemon| {
        job::recover(&daemon.config, &place.repo, world)
    });
    let mut next = match newest {
        Some(time) => time.saturating_add(every.0)?,
        None => Timestamp::now(),
    };
    while !daemon.stopped() {
        let now = Timestamp::now();
        let every = daemon.config.schedule.every.0;
        next = next.min(now.saturating_add(every)?);
        if now < next {
            thread::sleep(TICK);
            continue;
        }
        next = now.saturating_add(every)?;
        daemon.cycle();
    }
    Ok(())
}

impl Daemon<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn step(&self, name: &str, work: impl FnOnce(&Self) -> Result<()>) {
        if self.stopped() {
            return;
        }
        let Err(error) = work(self) else { return };
        if self.stopped() {
            return;
        }
        let error = format!("{name}: {error:#}");
        eprintln!("error: {error}");
        for command in &self.config.hooks.failed {
            if let Err(error) = job::hook(&self.place.root, command, &[("TUFF_ERROR", &error)]) {
                eprintln!("error: {error:#}");
            }
        }
    }

    fn cycle(&mut self) {
        let mut fresh = None;
        self.step("reading the settings", |daemon| {
            fresh = Some(Config::load(&daemon.place.repo.join("config.toml"))?);
            Ok(())
        });
        let Some(config) = fresh else { return };
        self.config = config;

        self.step("commit", Self::commit);
        for (name, remote) in &self.config.remotes {
            if remote.auto {
                let work = |daemon: &Self| daemon.push(name, &remote.url);
                self.step(&format!("push to {name}"), work);
            }
        }
        if self.config.schedule.prune {
            self.step("prune", Self::prune);
        }
        self.step("verify", Self::verify);
    }

    fn commit(&self) -> Result<()> {
        let repo = Repo::open(&self.place.repo, Access::Write)?;
        let progress = Progress {
            stop: Arc::clone(&self.stop),
            ..Progress::default()
        };
        let (outcome, notes) = job::commit(&repo, &self.place.root, Options::default(), &progress)?;
        for note in notes {
            eprintln!("warning: {note}");
        }
        match outcome {
            Outcome::Saved(id, snapshot) => {
                println!("saved {} {snapshot}", id.short());
                let unread = snapshot.unread.len();
                ensure!(unread == 0, "{unread} files could not be read");
            }
            Outcome::Unchanged(_) => println!("nothing changed"),
        }
        Ok(())
    }

    fn push(&self, name: &str, url: &str) -> Result<()> {
        let repo = Repo::open(&self.place.repo, Access::Read)?;
        let report = remote::connect(url, Mode::Write, &Arc::default(), |remote| {
            remote.push(&repo, false)
        })?;
        for note in &report.notes {
            eprintln!("warning: {note}");
        }
        if report.snapshots > 0 {
            println!("pushed {report} to {name}");
        }
        Ok(())
    }

    fn prune(&self) -> Result<()> {
        let repo = Repo::open(&self.place.repo, Access::Sweep)?;
        let deleted = prune::run(&repo)?;
        if deleted == 0 {
            return Ok(());
        }
        let report = gc::collect(&repo, gc::Options::default())?;
        println!("deleted {deleted} old snapshots, {}", Size(report.after));
        Ok(())
    }

    fn verify(&self) -> Result<()> {
        let every = self.config.schedule.verify.0;
        if every.is_zero() {
            return Ok(());
        }
        let path = self.place.repo.join("verified");
        let now = Timestamp::now();
        let Some(last) = job::read_time(&path) else {
            return job::write_time(&path, now);
        };
        if now < last.saturating_add(every)? {
            return Ok(());
        }
        let report = verify::run(&self.place.repo, false, false)?;
        job::write_time(&path, now)?;
        if let Some(problem) = report.problems.first() {
            let count = report.problems.len();
            bail!("{count} problems, the first is: {problem}");
        }
        println!("verified {} snapshots", report.snapshots);
        Ok(())
    }
}
