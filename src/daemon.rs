use std::fs::File;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use anyhow::{Result, bail, ensure};
use jiff::Timestamp;

use crate::backup::{Options, Outcome, Progress};
use crate::config::{Config, Remote};
use crate::remote;
use crate::repo::{Access, Place, Repo, Source};
use crate::snapshot::Size;
use crate::sync::Mode;
use crate::{gc, job, prune, verify};

const TICK: Duration = Duration::from_secs(1);
const DAY: Duration = Duration::from_hours(24);

struct Daemon<'a> {
    place: &'a Place,
    sources: Vec<Source>,
    config: Config,
    stop: Arc<AtomicBool>,
}

pub fn run(place: &Place, stop: Arc<AtomicBool>) -> Result<()> {
    let name = match &place.shard {
        Some(shard) => format!("daemon-{shard}.lock"),
        None => "daemon.lock".to_owned(),
    };
    let lock = File::create(place.repo.join(name))?;
    ensure!(lock.try_lock().is_ok(), "a daemon is running here already");
    let repo = place.open(Access::Read)?;
    let sources = place.sources(&repo.config)?;
    let mut newest = Vec::new();
    for source in &sources {
        let last = repo.history(source.shard.as_deref())?.pop();
        newest.push(last.map(|(_, snapshot)| snapshot.time));
    }
    let mut daemon = Daemon {
        place,
        sources,
        config: repo.config.clone(),
        stop,
    };
    drop(repo);

    let every = daemon.config.schedule.every;
    for source in &daemon.sources {
        println!("backing up {} every {every}", source.root.display());
        daemon.step("resuming the server", |daemon| {
            job::recover(&daemon.config, &place.repo, source)
        });
    }
    let mut next = match newest.into_iter().min().flatten() {
        Some(time) => daemon.after(time)?,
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
        next = daemon.after(now)?;
        daemon.cycle();
    }
    Ok(())
}

impl Daemon<'_> {
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    fn after(&self, time: Timestamp) -> Result<Timestamp> {
        let every = self.config.schedule.every.0;
        if self.sources.iter().all(|source| source.shard.is_none()) {
            return Ok(time.saturating_add(every)?);
        }
        let every = i64::try_from(every.as_secs())?;
        let turns = time.as_second().div_euclid(every) + 1;
        Ok(Timestamp::from_second(turns.saturating_mul(every))?)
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
            let config = Config::load(&daemon.place.repo.join("config.toml"))?;
            fresh = Some((daemon.place.sources(&config)?, config));
            Ok(())
        });
        let Some((sources, config)) = fresh else {
            return;
        };
        (self.sources, self.config) = (sources, config);

        self.step("commit", Self::commit);
        for (name, remote) in &self.config.remotes {
            if remote.auto {
                let work = |daemon: &Self| daemon.push(name, remote);
                self.step(&format!("push to {name}"), work);
            }
            if remote.prune {
                let work = |daemon: &Self| daemon.sweep(name, remote);
                self.step(&format!("prune {name}"), work);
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
        let mut failed = Vec::new();
        let results = job::commit(&repo, &self.sources, Options::default(), &progress);
        for (source, result) in self.sources.iter().zip(results) {
            let name = source.label();
            match result {
                Ok((outcome, notes)) => {
                    for note in notes {
                        eprintln!("warning: {name}{note}");
                    }
                    let Outcome::Saved(id, snapshot) = outcome else {
                        println!("{name}nothing changed");
                        continue;
                    };
                    println!("{name}saved {} {snapshot}", id.short());
                    if !snapshot.unread.is_empty() {
                        let unread = snapshot.unread.len();
                        failed.push(format!("{name}{unread} files could not be read"));
                    }
                }
                Err(error) => failed.push(format!("{name}{error:#}")),
            }
        }
        ensure!(failed.is_empty(), "{}", failed.join(", "));
        Ok(())
    }

    fn push(&self, name: &str, settings: &Remote) -> Result<()> {
        let repo = Repo::open(&self.place.repo, Access::Read)?;
        let push = |remote: &mut dyn remote::Remote| remote::push(remote, &repo, false);
        let home = Some(repo.dir.as_path());
        let report = remote::connect(settings, Mode::Write, home, &Arc::default(), push)?;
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

    fn sweep(&self, name: &str, settings: &Remote) -> Result<()> {
        let marker = format!("pruned-{name}");
        if !self.due(&marker, DAY)? {
            return Ok(());
        }
        let repo = Repo::open(&self.place.repo, Access::Read)?;
        let swept = remote::sweep(settings, &repo, false, &Arc::default())?;
        self.did(&marker)?;
        let deleted = swept.snapshots.len();
        if deleted > 0 || swept.freed > 0 {
            let freed = Size(swept.freed);
            println!("deleted {deleted} old snapshots in {name}, freed {freed}");
        }
        Ok(())
    }

    fn due(&self, marker: &str, every: Duration) -> Result<bool> {
        let Some(last) = job::read_time(&self.place.repo.join(marker)) else {
            self.did(marker)?;
            return Ok(false);
        };
        Ok(Timestamp::now() >= last.saturating_add(every)?)
    }

    fn did(&self, marker: &str) -> Result<()> {
        job::write_time(&self.place.repo.join(marker), Timestamp::now())
    }

    fn verify(&self) -> Result<()> {
        let every = self.config.schedule.verify.0;
        if every.is_zero() || !self.due("verified", every)? {
            return Ok(());
        }
        let report = verify::run(&self.place.repo, false, false)?;
        self.did("verified")?;
        if let Some(problem) = report.problems.first() {
            let count = report.problems.len();
            bail!("{count} problems, the first is: {problem}");
        }
        println!("verified {} snapshots", report.snapshots);
        Ok(())
    }
}
