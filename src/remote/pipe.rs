use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;

use anyhow::{Context, Result, bail, ensure};

use super::{Remote, Report};
use crate::id::Id;
use crate::repo::Repo;
use crate::store::Store;
use crate::sync::{self, IDS, Link, Listing, Message, Mode};
use crate::walk::Marks;

#[derive(Debug, PartialEq, Eq)]
pub enum Address {
    Local(PathBuf),
    Ssh {
        host: String,
        port: Option<u16>,
        path: String,
    },
}

pub struct Pipe {
    link: Link,
    child: Child,
    theirs: Listing,
}

impl Address {
    pub fn parse(url: &str) -> Result<Self> {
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

impl Pipe {
    pub fn open(url: &str, mode: Mode, moved: &Arc<AtomicU64>) -> Result<Self> {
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

    fn send_objects(
        &mut self,
        repo: &Repo,
        picked: impl IntoIterator<Item = u32>,
        report: &mut Report,
    ) -> Result<()> {
        let store = &repo.store;
        let mut missing = Vec::new();
        for part in sync::family(store, picked).chunks(IDS) {
            let ids = part.iter().map(|&at| store.id(at)).collect();
            match self.link.ask(&Message::Missing(ids))? {
                Message::Ids(ids) => missing.extend(ids.iter().filter_map(|id| store.find(id))),
                _ => bail!("the remote answers strangely"),
            }
        }
        if missing.is_empty() {
            return Ok(());
        }
        report.count(repo, &missing);
        let missing = missing.iter().map(|&at| store.id(at));
        self.link.send_objects(store, missing)?;
        self.expect_done()
    }

    fn expect_done(&mut self) -> Result<()> {
        match self.link.answer()? {
            Message::Done => Ok(()),
            _ => bail!("the remote answers strangely"),
        }
    }
}

impl Remote for Pipe {
    fn listing(&self) -> &Listing {
        &self.theirs
    }

    fn read(&mut self, id: &Id) -> Result<String> {
        match self.link.ask(&Message::Read(*id))? {
            Message::Snapshot(text) => Ok(text),
            _ => bail!("the remote answers strangely"),
        }
    }

    fn fetch(&mut self, store: &Store, ids: &[Id], report: &mut Report) -> Result<()> {
        for ids in ids.chunks(IDS) {
            let Message::Ids(mut family) = self.link.ask(&Message::Family(ids.to_vec()))? else {
                bail!("the remote answers strangely");
            };
            family.retain(|id| !store.contains(id));
            for ids in family.chunks(IDS) {
                self.link.send(&Message::Want(ids.to_vec()))?;
                report.size += self.link.receive_objects(store, None)?;
                report.objects += ids.len();
            }
        }
        Ok(())
    }

    fn send(&mut self, repo: &Repo, marks: Marks, report: &mut Report) -> Result<()> {
        let shared = self.theirs.ids();
        let mut known = Marks::default();
        for (id, snapshot) in repo.snapshots()? {
            if shared.contains(&id) {
                known.add(repo, snapshot.tree, Path::new(""));
            }
        }
        let (known, all) = (known.into_set(repo), marks.into_set(repo));
        let new = all.iter().filter(|&at| !known.contains(at));
        self.send_objects(repo, new, report)
    }

    fn send_snapshot(&mut self, repo: &Repo, id: &Id, report: &mut Report) -> Result<()> {
        let message = Message::Snapshot(repo.snapshot_text(id)?);
        let mut asked = Vec::new();
        loop {
            match self.link.ask(&message)? {
                Message::Done => return Ok(()),
                Message::Ids(ids) if ids != asked => {
                    let missing = ids.iter().filter_map(|id| repo.store.find(id));
                    self.send_objects(repo, missing, report)?;
                    asked = ids;
                }
                _ => bail!("the remote does not accept snapshot {}", id.short()),
            }
        }
    }

    fn send_tag(&mut self, name: &str, id: &Id) -> Result<()> {
        self.link.send(&Message::Tag(name.to_owned(), *id))?;
        self.expect_done()
    }

    fn close(self: Box<Self>) -> Result<()> {
        let Self {
            link, mut child, ..
        } = *self;
        drop(link);
        let status = child.wait()?;
        ensure!(status.success(), "the remote ended with {status}");
        Ok(())
    }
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
}
