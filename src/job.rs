use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use jiff::Timestamp;

use crate::backup::{self, Options, Outcome, Progress};
use crate::config::{Config, Rcon};
use crate::fsutil::remove_if_exists;
use crate::rcon::Console;
use crate::repo::{Repo, Source};

const MARKER: &str = "paused";

struct Pause<'a> {
    config: &'a Config,
    source: &'a Source,
    marker: PathBuf,
    notes: Vec<String>,
}

pub type Saved = Result<(Outcome, Vec<String>)>;

pub fn commit(
    repo: &Repo,
    sources: &[Source],
    mut options: Options,
    progress: &Progress,
) -> Vec<Saved> {
    let mut pauses: Vec<_> = sources
        .iter()
        .map(|source| Pause::new(&repo.config, &repo.dir, source))
        .collect();
    let begun: Vec<_> = thread::scope(|scope| {
        let threads: Vec<_> = pauses
            .iter_mut()
            .map(|pause| scope.spawn(move || pause.begin(progress)))
            .collect();
        let results = threads.into_iter().map(|thread| thread.join().unwrap());
        results.collect()
    });
    let waits = begun.iter().flatten().max();
    progress.sleep(waits.copied().unwrap_or_default());
    if sources.len() > 1 {
        options.time = Some(Timestamp::now());
    }

    let finish = |(mut pause, begun): (Pause, Result<Duration>)| {
        let saved = begun.and_then(|_| backup::commit(repo, pause.source, &options, progress));
        let ended = pause.end();
        let (outcome, mut notes) = saved?;
        pause.notes.append(&mut notes);
        if let Err(error) = ended {
            pause.notes.push(format!("{error:#}"));
        }
        Ok((outcome, pause.notes))
    };
    pauses.into_iter().zip(begun).map(finish).collect()
}

pub fn recover(config: &Config, repo: &Path, source: &Source) -> Result<()> {
    let mut pause = Pause::new(config, repo, source);
    if pause.marker.exists() {
        pause.end()?;
    }
    Ok(())
}

pub fn hook(root: &Path, command: &str, vars: &[(&str, &str)]) -> Result<()> {
    let status = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(root)
        .envs(vars.iter().copied())
        .stdout(io::stderr())
        .status()?;
    ensure!(status.success(), "hook {command:?} ended with {status}");
    Ok(())
}

impl<'a> Pause<'a> {
    fn new(config: &'a Config, repo: &Path, source: &'a Source) -> Self {
        let marker = match &source.shard {
            Some(shard) => format!("{MARKER}-{shard}"),
            None => MARKER.to_owned(),
        };
        Self {
            config,
            source,
            marker: repo.join(marker),
            notes: Vec::new(),
        }
    }

    fn rcon(&self) -> Option<&'a Rcon> {
        self.config.rcon(self.source.shard.as_deref())
    }

    fn hook(&self, command: &str) -> Result<()> {
        let shard = self.source.shard.as_deref().unwrap_or_default();
        hook(&self.source.root, command, &[("TUFF_SHARD", shard)])
    }

    fn begin(&mut self, progress: &Progress) -> Result<Duration> {
        let hooks = &self.config.hooks;
        if self.rcon().is_some() || !hooks.before.is_empty() || !hooks.after.is_empty() {
            File::create(&self.marker)?.sync_all()?;
        }
        for command in &hooks.before {
            self.hook(command)?;
        }
        if let Some(rcon) = self.rcon()
            && self.console(rcon, &rcon.before, progress)
        {
            return Ok(rcon.wait.0);
        }
        Ok(Duration::ZERO)
    }

    fn end(&mut self) -> Result<()> {
        if let Some(rcon) = self.rcon() {
            self.console(rcon, &rcon.after, &Progress::default());
        }
        let hooks = self.config.hooks.after.iter();
        let results: Vec<_> = hooks.map(|command| self.hook(command)).collect();
        remove_if_exists(&self.marker)?;
        results.into_iter().collect()
    }

    fn console(&mut self, rcon: &Rcon, commands: &[String], progress: &Progress) -> bool {
        let mut console = match Console::open(rcon) {
            Ok(console) => console,
            Err(error) => {
                let refused = error
                    .downcast_ref::<io::Error>()
                    .is_some_and(|error| error.kind() == ErrorKind::ConnectionRefused);
                if !refused {
                    self.notes.push(format!("rcon {}: {error:#}", rcon.address));
                }
                return false;
            }
        };
        for command in commands {
            match console.run(command, &progress.stop) {
                Ok(answer) if answer.starts_with("Unknown") => {
                    let mut note = format!("the server does not know {command:?}");
                    if command.starts_with("save-all") {
                        note += ", the snapshot only holds what it saved on its own";
                    }
                    self.notes.push(note);
                }
                Ok(_) => {}
                Err(error) => self.notes.push(format!("rcon {}: {error:#}", rcon.address)),
            }
        }
        true
    }
}

pub fn read_time(path: &Path) -> Option<Timestamp> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn write_time(path: &Path, time: Timestamp) -> Result<()> {
    crate::fsutil::write_atomic(path, format!("{time}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}
