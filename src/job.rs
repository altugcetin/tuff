use std::fs::{self, File};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, ensure};

use crate::backup::{self, Options, Outcome, Progress};
use crate::config::{Config, Rcon};
use crate::fsutil::remove_if_exists;
use crate::rcon::Console;
use crate::repo::Repo;

const MARKER: &str = "paused";

struct Pause<'a> {
    config: &'a Config,
    root: &'a Path,
    marker: PathBuf,
    notes: Vec<String>,
}

pub fn commit(
    repo: &Repo,
    root: &Path,
    options: Options,
    progress: &Progress,
) -> Result<(Outcome, Vec<String>)> {
    let mut pause = Pause::new(&repo.config, &repo.dir, root);
    let saved = pause
        .begin(progress)
        .and_then(|()| backup::commit(repo, root, options, progress));
    let ended = pause.end();
    let (outcome, mut notes) = saved?;
    pause.notes.append(&mut notes);
    if let Err(error) = ended {
        pause.notes.push(format!("{error:#}"));
    }
    Ok((outcome, pause.notes))
}

pub fn recover(config: &Config, repo: &Path, root: &Path) -> Result<()> {
    let mut pause = Pause::new(config, repo, root);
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
    fn new(config: &'a Config, repo: &Path, root: &'a Path) -> Self {
        Self {
            config,
            root,
            marker: repo.join(MARKER),
            notes: Vec::new(),
        }
    }

    fn begin(&mut self, progress: &Progress) -> Result<()> {
        let hooks = &self.config.hooks;
        if self.config.rcon.is_some() || !hooks.before.is_empty() || !hooks.after.is_empty() {
            File::create(&self.marker)?.sync_all()?;
        }
        for command in &hooks.before {
            hook(self.root, command, &[])?;
        }
        if let Some(rcon) = &self.config.rcon
            && self.console(rcon, &rcon.before, progress)
        {
            progress.sleep(rcon.wait.0);
        }
        Ok(())
    }

    fn end(&mut self) -> Result<()> {
        if let Some(rcon) = &self.config.rcon {
            self.console(rcon, &rcon.after, &Progress::default());
        }
        let hooks = self.config.hooks.after.iter();
        let results: Vec<_> = hooks.map(|command| hook(self.root, command, &[])).collect();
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

pub fn read_time(path: &Path) -> Option<jiff::Timestamp> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

pub fn write_time(path: &Path, time: jiff::Timestamp) -> Result<()> {
    crate::fsutil::write_atomic(path, format!("{time}\n").as_bytes())
        .with_context(|| format!("writing {}", path.display()))
}
