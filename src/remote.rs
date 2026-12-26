use std::collections::HashMap;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;

use crate::id::{Id, IdSet};
use crate::repo::{self, Repo};
use crate::snapshot::{Size, Snapshot};
use crate::sync::{self, IDS, Link, Listed, Listing, Message, Mode};
use crate::walk::Marks;

#[derive(Debug, PartialEq, Eq)]
enum Address {
    Local(PathBuf),
    Ssh {
        host: String,
        port: Option<u16>,
        path: String,
    },
}

#[derive(Default)]
pub struct Report {
    pub snapshots: usize,
    pub objects: usize,
    pub size: u64,
    pub notes: Vec<String>,
}

pub struct Remote {
    link: Link,
    child: Child,
    theirs: Listing,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let size = Size(self.size);
        write!(
            f,
            "{} snapshots, {} objects, {size}",
            self.snapshots, self.objects
        )
    }
}

impl Address {
    fn parse(url: &str) -> Result<Self> {
        if let Some(rest) = url.strip_prefix("ssh://") {
            let (host, path) = rest.split_once('/').context("the address has no path")?;
            let (host, port) = match host.rsplit_once(':') {
                Some((host, port)) => (host, Some(port.parse().context("bad port")?)),
                None => (host, None),
            };
            return Self::ssh(host, port, &format!("/{path}"));
        }
        ensure!(
            !url.contains("://"),
            "only ssh:// addresses and folders work"
        );
        match url.split_once(':') {
            Some((host, path)) if !host.contains('/') => Self::ssh(host, None, path),
            _ => Ok(Self::Local(PathBuf::from(url))),
        }
    }

    fn ssh(host: &str, port: Option<u16>, path: &str) -> Result<Self> {
        ensure!(
            !host.is_empty() && !host.starts_with('-'),
            "bad host {host:?}"
        );
        let path = path.strip_prefix("~/").unwrap_or(path);
        ensure!(!path.is_empty(), "the address has no path");
        Ok(Self::Ssh {
            host: host.to_owned(),
            port,
            path: path.to_owned(),
        })
    }

    fn command(&self) -> Result<Command> {
        let (host, port, path) = match self {
            Self::Local(path) => {
                let mut command = Command::new(std::env::current_exe()?);
                command.arg("serve").arg(path);
                return Ok(command);
            }
            Self::Ssh { host, port, path } => (host, port, path),
        };
        let ssh = std::env::var("TUFF_SSH").unwrap_or_else(|_| "ssh".into());
        let mut words = ssh.split_whitespace();
        let mut command = Command::new(words.next().context("TUFF_SSH is empty")?);
        command.args(words);
        command.args([
            "-o",
            "ServerAliveInterval=15",
            "-o",
            "ServerAliveCountMax=8",
        ]);
        if let Some(port) = port {
            command.arg("-p").arg(port.to_string());
        }
        command.arg("--").arg(host);
        command.arg(format!("tuff serve -- '{}'", path.replace('\'', r"'\''")));
        Ok(command)
    }
}

pub fn connect<T>(
    url: &str,
    mode: Mode,
    moved: &Arc<AtomicU64>,
    work: impl FnOnce(&mut Remote) -> Result<T>,
) -> Result<T> {
    let mut remote = Remote::open(url, mode, moved)?;
    let result = work(&mut remote);
    let closed = remote.close();
    let value = result?;
    closed?;
    Ok(value)
}

pub fn normalize(url: &str) -> Result<String> {
    match Address::parse(url)? {
        Address::Local(path) => {
            let path = std::path::absolute(path)?;
            let path = path.to_str().context("the path is not valid UTF-8")?;
            Ok(path.to_owned())
        }
        Address::Ssh { .. } => Ok(url.to_owned()),
    }
}

impl Remote {
    fn open(url: &str, mode: Mode, moved: &Arc<AtomicU64>) -> Result<Self> {
        let mut command = Address::parse(url)?.command()?;
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting {}", Path::new(command.get_program()).display()))?;
        let pipes = child.stdout.take().zip(child.stdin.take());
        let (output, input) = pipes.context("the remote has no pipes")?;
        let mut link = Link::counted(output, input, Arc::clone(moved));
        let greeted = link.ask(&Message::Hello(mode));
        let theirs = match greeted.with_context(|| format!("connecting to {url}")) {
            Ok(Message::Listing(listing)) => listing,
            Ok(_) => bail!("{url} answers strangely"),
            Err(error) => {
                drop(link);
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            link,
            child,
            theirs,
        })
    }

    pub fn snapshots(&self) -> &[Listed] {
        &self.theirs.snapshots
    }

    pub fn read(&mut self, id: &Id) -> Result<(Snapshot, String)> {
        let Message::Snapshot(text) = self.link.ask(&Message::Read(*id))? else {
            bail!("the remote answers strangely");
        };
        ensure!(
            Id::of(text.as_bytes()) == *id,
            "snapshot {id} arrived damaged"
        );
        Ok((repo::parse_snapshot(&text)?, text))
    }

    fn close(self) -> Result<()> {
        let Self {
            link, mut child, ..
        } = self;
        drop(link);
        let status = child.wait()?;
        ensure!(status.success(), "the remote ended with {status}");
        Ok(())
    }

    pub fn push(&mut self, repo: &Repo, all: bool) -> Result<Report> {
        let ours = Listing::of(repo)?;
        let chosen = choose(&ours, &self.theirs, all);
        let mut report = Report::default();
        if !chosen.is_empty() {
            let shared = self.theirs.ids();
            let mut marks = Marks::default();
            let mut known = Marks::default();
            for (id, snapshot) in repo.snapshots()? {
                if shared.contains(&id) {
                    known.add(repo, snapshot.tree, Path::new(""));
                } else if chosen.contains(&id) {
                    marks.add(repo, snapshot.tree, Path::new(""));
                }
            }
            let lost = marks.missing.len();
            ensure!(
                lost == 0,
                "{lost} objects are missing or damaged, run `tuff verify --repair`"
            );
            let known = known.into_set();
            let new = marks
                .into_set()
                .into_iter()
                .filter(|id| !known.contains(id));
            self.send(repo, new.collect(), &mut report)?;
            for Listed { id, .. } in &ours.snapshots {
                if chosen.contains(id) {
                    self.send_snapshot(repo, id, &mut report)?;
                }
            }
        }

        let mut there = self.theirs.ids();
        there.extend(&chosen);
        for (name, id) in ours.tags.iter().filter(|(_, id)| there.contains(id)) {
            match self.theirs.tags.iter().find(|(tag, _)| tag == name) {
                None => self.done(&Message::Tag(name.clone(), *id))?,
                Some((_, taken)) if taken != id => {
                    let note = format!("tag {name} is another snapshot on the remote, left alone");
                    report.notes.push(note);
                }
                Some(_) => {}
            }
        }
        Ok(report)
    }

    fn send(&mut self, repo: &Repo, ids: Vec<Id>, report: &mut Report) -> Result<()> {
        let all = sync::family(&repo.store, ids);
        let mut missing = Vec::new();
        for ids in all.chunks(IDS) {
            match self.link.ask(&Message::Missing(ids.to_vec()))? {
                Message::Ids(ids) => missing.extend(ids),
                _ => bail!("the remote answers strangely"),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        report.objects += missing.len();
        let sizes = missing.iter().filter_map(|id| repo.store.locate(id));
        report.size += sizes.map(|at| u64::from(at.entry.len)).sum::<u64>();
        self.link.send_objects(&repo.store, &missing)?;
        self.expect_done()
    }

    fn send_snapshot(&mut self, repo: &Repo, id: &Id, report: &mut Report) -> Result<()> {
        let message = Message::Snapshot(repo.snapshot_text(id)?);
        let mut asked = Vec::new();
        loop {
            match self.link.ask(&message)? {
                Message::Done => break,
                Message::Ids(ids) if ids != asked => {
                    self.send(repo, ids.clone(), report)?;
                    asked = ids;
                }
                _ => bail!("the remote does not accept snapshot {}", id.short()),
            }
        }
        report.snapshots += 1;
        Ok(())
    }

    fn done(&mut self, message: &Message) -> Result<()> {
        self.link.send(message)?;
        self.expect_done()
    }

    fn expect_done(&mut self) -> Result<()> {
        match self.link.answer()? {
            Message::Done => Ok(()),
            _ => bail!("the remote answers strangely"),
        }
    }

    pub fn pull(&mut self, repo: &Repo, all: bool) -> Result<Report> {
        let ours = Listing::of(repo)?;
        let mut chosen = choose(&self.theirs, &ours, all);
        let mut wanted = Vec::new();
        for Listed { id, shard, .. } in &self.theirs.snapshots {
            if repo.shard.is_some() && repo.shard != *shard {
                chosen.remove(id);
            } else if chosen.contains(id) {
                wanted.push(*id);
            }
        }
        let mut report = Report::default();
        let mut texts = Vec::new();
        for id in &wanted {
            let (snapshot, text) = self.read(id)?;
            texts.push((snapshot.tree, text));
        }

        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(repo.config.threads())
            .build()?;
        let mut marks = Marks::default();
        let mut asked = Vec::new();
        loop {
            let gaps: IdSet = texts
                .iter()
                .flat_map(|(tree, _)| marks.gaps(repo, *tree))
                .collect();
            let mut gaps: Vec<_> = gaps.into_iter().collect();
            if gaps.is_empty() {
                break;
            }
            gaps.par_sort_unstable();
            ensure!(gaps != asked, "the remote lacks {} objects", gaps.len());
            for ids in gaps.chunks(IDS) {
                self.fetch(repo, &pool, ids, &mut report)?;
            }
            asked = gaps;
        }
        for (_, text) in &texts {
            repo.save_text(text)?;
            report.snapshots += 1;
        }

        let mut here = ours.ids();
        here.extend(&chosen);
        for (name, id) in self.theirs.tags.iter().filter(|(_, id)| here.contains(id)) {
            match ours.tags.iter().find(|(tag, _)| tag == name) {
                None => repo.tag(name, id)?,
                Some((_, taken)) if taken != id => {
                    let note = format!("tag {name} is another snapshot on the remote, left alone");
                    report.notes.push(note);
                }
                Some(_) => {}
            }
        }
        Ok(report)
    }

    fn fetch(
        &mut self,
        repo: &Repo,
        pool: &rayon::ThreadPool,
        ids: &[Id],
        report: &mut Report,
    ) -> Result<()> {
        let Message::Ids(mut family) = self.link.ask(&Message::Family(ids.to_vec()))? else {
            bail!("the remote answers strangely");
        };
        family.retain(|id| !repo.store.contains(id));
        for ids in family.chunks(IDS) {
            self.link.send(&Message::Want(ids.to_vec()))?;
            report.size += pool.install(|| self.link.receive_objects(&repo.store, None))?;
            report.objects += ids.len();
        }
        Ok(())
    }
}

fn choose(from: &Listing, to: &Listing, all: bool) -> IdSet {
    let there = to.ids();
    let (shared, mut missing): (Vec<_>, Vec<_>) = from
        .snapshots
        .iter()
        .partition(|snapshot| there.contains(&snapshot.id));
    let mut newest = HashMap::new();
    for Listed { time, shard, .. } in shared {
        let newest = newest.entry(shard).or_insert(*time);
        *newest = (*newest).max(*time);
    }
    let tagged: IdSet = from.tags.iter().map(|(_, id)| *id).collect();
    missing.retain(|Listed { id, time, shard }| {
        let newer = newest.get(shard).is_none_or(|newest| time > newest);
        all || newer || tagged.contains(id)
    });
    missing.into_iter().map(|snapshot| snapshot.id).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses() {
        let ssh = |host: &str, port, path: &str| Address::Ssh {
            host: host.into(),
            port,
            path: path.into(),
        };
        let good = [
            ("/mnt/backup", Address::Local("/mnt/backup".into())),
            ("./a:b", Address::Local("./a:b".into())),
            ("me@box:/srv/smp", ssh("me@box", None, "/srv/smp")),
            ("box:~/smp", ssh("box", None, "smp")),
            (
                "ssh://me@box:2222/srv/smp",
                ssh("me@box", Some(2222), "/srv/smp"),
            ),
            ("ssh://box/smp", ssh("box", None, "/smp")),
        ];
        for (url, address) in good {
            assert_eq!(Address::parse(url).unwrap(), address);
        }
        for url in [
            "http://a/b",
            "-oProxyCommand=x:/a",
            "ssh://-x/a",
            "box:",
            "ssh://box",
            "ssh://b:x/a",
        ] {
            assert!(Address::parse(url).is_err(), "{url}");
        }
    }

    #[test]
    fn only_newer_and_tagged_snapshots_travel() {
        let snapshot = |number: i64| Listed {
            id: Id::of(&number.to_be_bytes()),
            time: jiff::Timestamp::from_second(number).unwrap(),
            shard: (number > 100).then(|| "north".to_owned()),
        };
        let from = Listing {
            snapshots: (1..=6).map(snapshot).collect(),
            tags: vec![("event".into(), snapshot(2).id)],
        };
        let to = Listing {
            snapshots: vec![snapshot(4)],
            tags: Vec::new(),
        };
        let ids = |numbers: &[i64]| numbers.iter().map(|n| snapshot(*n).id).collect::<IdSet>();
        assert!(choose(&from, &to, false) == ids(&[2, 5, 6]));
        assert!(choose(&from, &to, true) == ids(&[1, 2, 3, 5, 6]));
        assert!(choose(&from, &Listing::default(), false).len() == 6);

        let from = Listing {
            snapshots: [1, 2, 101, 102].map(snapshot).to_vec(),
            tags: Vec::new(),
        };
        let to = Listing {
            snapshots: vec![snapshot(101)],
            tags: Vec::new(),
        };
        assert!(choose(&from, &to, false) == ids(&[1, 2, 102]));
    }
}
