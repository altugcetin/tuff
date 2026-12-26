use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, bail, ensure};
use jiff::Timestamp;
use jiff::civil::DateTime;
use jiff::tz::TimeZone;
use serde::{Deserialize, Serialize};

use crate::config::{Config, duration};
use crate::fsutil::{remove_if_exists, write_atomic};
use crate::id::Id;
use crate::snapshot::Snapshot;
use crate::store::Store;
use crate::tree::Tree;

pub const DIR: &str = ".tuff";

const VERSION: &str = "1\n";

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Read,
    Write,
    Sweep,
}

pub struct Repo {
    pub dir: PathBuf,
    pub config: Config,
    pub store: Store,
    _locks: [Option<File>; 2],
}

pub struct Place {
    pub root: PathBuf,
    pub repo: PathBuf,
}

#[derive(Serialize, Deserialize)]
struct Link {
    repo: PathBuf,
}

pub type Snapshots = Vec<(Id, Snapshot)>;

impl Place {
    pub fn find(start: &Path) -> Result<Self> {
        let start = start
            .canonicalize()
            .with_context(|| format!("opening {}", start.display()))?;
        for root in start.ancestors() {
            let dir = root.join(DIR);
            let repo = if dir.is_dir() {
                dir
            } else if dir.is_file() {
                let link: Link = toml::from_str(&fs::read_to_string(&dir)?)
                    .with_context(|| format!("reading {}", dir.display()))?;
                root.join(link.repo)
            } else if Repo::exists(root) {
                root.to_owned()
            } else {
                continue;
            };
            return Ok(Self {
                root: root.to_owned(),
                repo,
            });
        }
        bail!(
            "no {DIR} in {} or above, run `tuff init` first",
            start.display()
        )
    }

    pub fn world(&self) -> Result<&Path> {
        let dir = self.repo.display();
        ensure!(
            self.root != self.repo,
            "{dir} is only a repository, there is no server in it"
        );
        Ok(&self.root)
    }

    pub fn create(root: &Path, repo: Option<&Path>) -> Result<Self> {
        let root = root
            .canonicalize()
            .with_context(|| format!("opening {}", root.display()))?;
        let dir = root.join(DIR);
        ensure!(!dir.exists(), "{} exists already", dir.display());
        ensure!(!Repo::exists(&root), "{} is a repository", root.display());
        let Some(repo) = repo else {
            Repo::init(&dir)?;
            return Ok(Self { root, repo: dir });
        };
        let repo = std::path::absolute(repo)?;
        if !Repo::exists(&repo) {
            Repo::init(&repo)?;
        }
        let link = Link { repo };
        write_atomic(&dir, toml::to_string(&link)?.as_bytes())?;
        Ok(Self {
            root,
            repo: link.repo,
        })
    }
}

impl Repo {
    pub fn exists(dir: &Path) -> bool {
        dir.join("version").is_file() && dir.join("packs").is_dir()
    }

    pub fn init(dir: &Path) -> Result<()> {
        ensure!(
            !Self::exists(dir),
            "{} is a repository already",
            dir.display()
        );
        fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        ensure!(
            fs::read_dir(dir)?.next().is_none(),
            "{} is not empty",
            dir.display()
        );
        Store::create(dir)?;
        fs::create_dir(dir.join("snapshots"))?;
        fs::create_dir(dir.join("tags"))?;
        let config = toml::to_string(&Config::default())?;
        write_atomic(&dir.join("config.toml"), config.as_bytes())?;
        write_atomic(&dir.join("version"), VERSION.as_bytes())
    }

    pub fn open(dir: &Path, access: Access) -> Result<Self> {
        let (config, locks) = Self::prepare(dir, access)?;
        let store = Store::open(dir, config.level)?;
        Self::with_store(dir, access, config, store, locks)
    }

    pub fn open_damaged(dir: &Path, access: Access) -> Result<(Self, Vec<anyhow::Error>)> {
        let (config, locks) = Self::prepare(dir, access)?;
        let (store, broken) = Store::open_damaged(dir, config.level)?;
        Ok((Self::with_store(dir, access, config, store, locks)?, broken))
    }

    fn prepare(dir: &Path, access: Access) -> Result<(Config, [Option<File>; 2])> {
        let version = fs::read_to_string(dir.join("version"))
            .with_context(|| format!("{} is not a tuff repository", dir.display()))?;
        ensure!(version == VERSION, "repository version {}", version.trim());
        let config = Config::load(&dir.join("config.toml"))?;
        let write = match access {
            Access::Read => None,
            Access::Write | Access::Sweep => Some(lock(&dir.join("write.lock"), true)?),
        };
        let sweep = lock(&dir.join("sweep.lock"), access == Access::Sweep)?;
        Ok((config, [write, Some(sweep)]))
    }

    fn with_store(
        dir: &Path,
        access: Access,
        config: Config,
        store: Store,
        locks: [Option<File>; 2],
    ) -> Result<Self> {
        if access != Access::Read {
            store.clean()?;
        }
        Ok(Self {
            dir: dir.to_owned(),
            config,
            store,
            _locks: locks,
        })
    }

    pub fn tree(&self, id: &Id) -> Result<Tree> {
        Tree::decode(&self.store.load(id)?).with_context(|| format!("tree {id}"))
    }

    pub fn snapshots(&self) -> Result<Snapshots> {
        let (snapshots, broken) = self.scan_snapshots()?;
        match broken.into_iter().next() {
            Some(error) => Err(error),
            None => Ok(snapshots),
        }
    }

    pub fn scan_snapshots(&self) -> Result<(Snapshots, Vec<anyhow::Error>)> {
        let mut snapshots = Vec::new();
        let mut broken = Vec::new();
        for file in fs::read_dir(self.dir.join("snapshots"))? {
            let path = file?.path();
            if path.extension().is_some() {
                continue;
            }
            match read_snapshot(&path) {
                Ok(found) => snapshots.push(found),
                Err(error) => broken.push(error.context(format!("snapshot {}", path.display()))),
            }
        }
        snapshots.sort_by_key(|(id, snapshot): &(Id, Snapshot)| (snapshot.time, *id));
        Ok((snapshots, broken))
    }

    pub fn save(&self, snapshot: &Snapshot) -> Result<Id> {
        self.save_text(&snapshot.encode()?)
    }

    pub fn save_text(&self, text: &str) -> Result<Id> {
        let id = Id::of(text.as_bytes());
        write_atomic(&self.snapshot_path(&id), text.as_bytes())?;
        Ok(id)
    }

    pub fn snapshot_text(&self, id: &Id) -> Result<String> {
        let path = self.snapshot_path(id);
        fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))
    }

    pub fn forget(&self, id: &Id) -> Result<()> {
        remove_if_exists(&self.snapshot_path(id))?;
        Ok(())
    }

    pub fn snapshot_path(&self, id: &Id) -> PathBuf {
        self.dir.join("snapshots").join(id.to_string())
    }

    pub fn tags(&self) -> Result<Vec<(String, Id)>> {
        let mut tags = Vec::new();
        for file in fs::read_dir(self.dir.join("tags"))? {
            let file = file?;
            let name = file.file_name().to_string_lossy().into_owned();
            if check_tag(&name).is_ok() {
                let id = fs::read_to_string(file.path())?;
                let id = id.trim().parse().with_context(|| format!("tag {name}"))?;
                tags.push((name, id));
            }
        }
        tags.sort();
        Ok(tags)
    }

    pub fn tag(&self, name: &str, id: &Id) -> Result<()> {
        check_tag(name)?;
        write_atomic(
            &self.dir.join("tags").join(name),
            format!("{id}\n").as_bytes(),
        )
    }

    pub fn untag(&self, name: &str) -> Result<()> {
        check_tag(name)?;
        let removed = remove_if_exists(&self.dir.join("tags").join(name))?;
        ensure!(removed, "no tag {name}");
        Ok(())
    }

    pub fn resolve(&self, revision: &str) -> Result<(Id, Snapshot)> {
        let snapshots = self.snapshots()?;
        ensure!(!snapshots.is_empty(), "there are no snapshots yet");
        let (name, back) = match revision.split_once('~') {
            Some((name, "")) => (name, 1),
            Some((name, back)) => {
                let back = back
                    .parse()
                    .with_context(|| format!("bad revision {revision}"))?;
                (name, back)
            }
            None => (revision, 0),
        };
        let at = self.position(&snapshots, name)?;
        let at = at
            .checked_sub(back)
            .with_context(|| format!("{revision} is before the first snapshot"))?;
        Ok(snapshots[at].clone())
    }

    fn position(&self, snapshots: &Snapshots, name: &str) -> Result<usize> {
        if name.is_empty() || name == "HEAD" {
            return Ok(snapshots.len() - 1);
        }
        if let Some(when) = name.strip_prefix('@') {
            let when = moment(when)?;
            let count = snapshots.partition_point(|(_, snapshot)| snapshot.time <= when);
            return count
                .checked_sub(1)
                .with_context(|| format!("no snapshot is as old as {name}"));
        }
        if let Some((_, tagged)) = self.tags()?.iter().find(|(tag, _)| tag == name) {
            let at = snapshots.iter().position(|(id, _)| id == tagged);
            return at.with_context(|| format!("tag {name} points to a missing snapshot"));
        }
        let mut matches = snapshots
            .iter()
            .enumerate()
            .filter(|(_, (id, _))| name.len() >= 4 && id.to_string().starts_with(name));
        let (at, _) = matches
            .next()
            .with_context(|| format!("no snapshot {name}"))?;
        ensure!(
            matches.next().is_none(),
            "{name} matches more than one snapshot"
        );
        Ok(at)
    }
}

pub fn locate(path: &Path) -> Result<PathBuf> {
    if !Repo::exists(path) && path.join(DIR).exists() {
        return Ok(Place::find(path)?.repo);
    }
    Ok(path.to_owned())
}

pub fn parse_snapshot(text: &str) -> Result<Snapshot> {
    Snapshot::decode(text).context("snapshot is damaged")
}

pub fn check_tag(name: &str) -> Result<()> {
    let plain = |c: char| c.is_alphanumeric() || matches!(c, '-' | '_' | '.');
    let good = !name.is_empty() && name.len() <= 200 && name.chars().all(plain);
    let taken = name == "HEAD" || name.starts_with('.') || name.ends_with(".tmp");
    ensure!(good && !taken, "{name:?} cannot be a tag");
    Ok(())
}

pub fn read_snapshot(path: &Path) -> Result<(Id, Snapshot)> {
    let name = path.file_name().and_then(|name| name.to_str());
    let id: Id = name.context("odd file name")?.parse()?;
    let text = fs::read_to_string(path)?;
    ensure!(
        Id::of(text.as_bytes()) == id,
        "content does not match its id"
    );
    Ok((id, Snapshot::decode(&text)?))
}

fn moment(text: &str) -> Result<Timestamp> {
    if let Ok(ago) = duration(text) {
        return Ok(Timestamp::try_from(SystemTime::now() - ago)?);
    }
    if let Ok(time) = text.parse::<Timestamp>() {
        return Ok(time);
    }
    let local: DateTime = text
        .parse()
        .ok()
        .with_context(|| format!("{text:?} is neither a time nor a duration"))?;
    Ok(local.to_zoned(TimeZone::system())?.timestamp())
}

fn lock(path: &Path, exclusive: bool) -> Result<File> {
    let open = || -> Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)?;
        let tried = if exclusive {
            file.try_lock()
        } else {
            file.try_lock_shared()
        };
        match tried {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => {
                eprintln!("waiting for another tuff to finish");
                if exclusive {
                    file.lock()?;
                } else {
                    file.lock_shared()?;
                }
            }
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        Ok(file)
    };
    open().with_context(|| format!("locking {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, Repo) {
        let dir = tempfile::tempdir().unwrap();
        let place = Place::create(dir.path(), None).unwrap();
        let repo = Repo::open(&place.repo, Access::Write).unwrap();
        (dir, repo)
    }

    fn save(repo: &Repo, time: &str) -> Id {
        let snapshot = Snapshot {
            tree: Id::of(time.as_bytes()),
            parent: None,
            time: time.parse().unwrap(),
            host: String::new(),
            message: String::new(),
            files: 0,
            size: 0,
            added: 0,
            unread: Vec::new(),
        };
        repo.save(&snapshot).unwrap()
    }

    #[test]
    fn a_repo_is_found_from_below() {
        let (dir, _repo) = repo();
        let below = dir.path().join("world/region");
        fs::create_dir_all(&below).unwrap();
        let place = Place::find(&below).unwrap();
        assert_eq!(place.root, dir.path().canonicalize().unwrap());
        assert!(Place::create(dir.path(), None).is_err());
        assert!(Place::find(Path::new("/")).is_err());
    }

    #[test]
    fn a_repo_can_live_elsewhere() {
        let (world, disk) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let target = disk.path().join("smp");
        Place::create(world.path(), Some(&target)).unwrap();
        assert_eq!(Place::find(world.path()).unwrap().repo, target);
        assert!(Repo::exists(&target));
        assert!(Repo::init(&target).is_err());
    }

    #[test]
    fn revisions_resolve() {
        let (_dir, repo) = repo();
        assert!(repo.resolve("HEAD").is_err());
        let a = save(&repo, "2026-01-01T10:00:00Z");
        let b = save(&repo, "2026-01-02T10:00:00Z");
        let c = save(&repo, "2026-01-03T10:00:00Z");
        repo.tag("event", &b).unwrap();
        let resolve = |revision: &str| repo.resolve(revision).map(|(id, _)| id);
        for (revision, id) in [
            ("", c),
            ("HEAD", c),
            ("HEAD~", b),
            ("HEAD~2", a),
            ("event", b),
            ("event~1", a),
            (&a.to_string()[..8], a),
            (&c.to_string(), c),
            ("@2026-01-02T10:00:00Z", b),
            ("@2026-01-02T09:59:59Z", a),
            ("@1h", c),
        ] {
            assert_eq!(resolve(revision).unwrap(), id, "{revision}");
        }
        for revision in ["HEAD~3", "HEAD~x", "nothing", "@2025-01-01", "@soon", "ab"] {
            assert!(resolve(revision).is_err(), "{revision}");
        }
        repo.untag("event").unwrap();
        assert!(resolve("event").is_err());
        assert!(repo.untag("event").is_err());
    }

    #[test]
    fn tags_are_plain_names() {
        for name in ["", "HEAD", "../up", "a/b", ".hidden", "a b", "x.tmp"] {
            assert!(check_tag(name).is_err(), "{name}");
        }
        for name in ["v1.0", "etkinlik-öncesi", "before_reset"] {
            check_tag(name).unwrap();
        }
    }

    #[test]
    fn an_edited_snapshot_is_refused() {
        let (_dir, repo) = repo();
        let id = save(&repo, "2026-01-01T10:00:00Z");
        let path = repo.snapshot_path(&id);
        let text = fs::read_to_string(&path).unwrap();
        fs::write(&path, text.replace("files = 0", "files = 1")).unwrap();
        assert!(repo.snapshots().is_err());
    }
}
