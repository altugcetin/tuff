use std::ffi::{OsStr, OsString};
use std::fs::{self, File};
use std::io::{BufWriter, ErrorKind, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, lchown, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use anyhow::{Context, Result, bail, ensure};
use rayon::prelude::*;
use rustix::fs::{AtFlags, CWD, Timespec, Timestamps, utimensat};
use rustix::process::{Flock, FlockType, fcntl_getlk, geteuid};

use crate::config::Ignore;
use crate::content;
use crate::fsutil::{remove_if_exists, write_atomic};
use crate::id::Id;
use crate::region::group::SLOTS;
use crate::region::{CHUNKS, Container, Position, Region};
use crate::repo::{DIR, Repo};
use crate::tree::{Entry, Meta, Node, Tree};

pub struct Restore<'a> {
    pub repo: &'a Repo,
    pub ignore: Ignore,
    pub root: &'a Path,
    pub removing: bool,
}

#[derive(Default)]
pub struct Counts {
    pub written: AtomicU64,
    pub removed: AtomicU64,
    pub size: AtomicU64,
}

impl Restore<'_> {
    pub fn run(
        &self,
        path: &Path,
        target: Option<Entry>,
        current: Option<Entry>,
    ) -> Result<Counts> {
        let counts = Counts::default();
        let pool = rayon::ThreadPoolBuilder::new()
            .num_threads(self.repo.config.threads())
            .build()?;
        pool.install(|| match &target {
            Some(target) => {
                if let Some(parent) = path.parent() {
                    create_dirs(self.root, parent)?;
                }
                self.put(path, target, current.as_ref(), &counts)
            }
            None => self.remove(path, &counts),
        })?;
        if let Ok(root) = File::open(self.root) {
            rustix::fs::syncfs(&root)?;
        }
        Ok(counts)
    }

    fn put(
        &self,
        path: &Path,
        target: &Entry,
        current: Option<&Entry>,
        counts: &Counts,
    ) -> Result<()> {
        let full = self.root.join(path);
        let write = || -> Result<()> {
            match &target.node {
                Node::Dir(id) => {
                    let current = match current.map(|entry| &entry.node) {
                        Some(Node::Dir(id)) => Some(*id),
                        _ => None,
                    };
                    self.dir(path, *id, current, counts)
                }
                _ if current.is_some_and(|now| now.node.same_content(&target.node)) => Ok(()),
                Node::Link(to) => {
                    self.clear(path, counts)?;
                    counts.written.fetch_add(1, Ordering::Relaxed);
                    Ok(symlink(to, &full)?)
                }
                Node::File { .. } | Node::Region { .. } => {
                    if fs::symlink_metadata(&full).is_ok_and(|stat| !stat.is_file()) {
                        self.clear(path, counts)?;
                    }
                    counts.written.fetch_add(1, Ordering::Relaxed);
                    counts.size.fetch_add(target.node.size(), Ordering::Relaxed);
                    write_file(&full, |out| {
                        content::write(&self.repo.store, &target.node, out)
                    })?;
                    Ok(())
                }
            }
        };
        write()
            .and_then(|()| apply_meta(&full, target))
            .with_context(|| format!("restoring {}", path.display()))
    }

    fn dir(&self, path: &Path, id: Id, current: Option<Id>, counts: &Counts) -> Result<()> {
        let full = self.root.join(path);
        match fs::symlink_metadata(&full) {
            Ok(stat) if stat.is_dir() => {}
            Ok(_) => {
                self.clear(path, counts)?;
                fs::create_dir(&full)?;
            }
            Err(error) if error.kind() == ErrorKind::NotFound => fs::create_dir(&full)?,
            Err(error) => return Err(error.into()),
        }
        let target = self.repo.tree(&id)?;
        let current = match current {
            Some(id) => self.repo.tree(&id)?,
            None => Tree::default(),
        };
        if self.removing {
            for file in fs::read_dir(&full)? {
                let name = file?.file_name();
                if target.find(&name).is_none() {
                    self.remove(&path.join(name), counts)?;
                }
            }
        }
        target.entries.par_iter().try_for_each(|entry| {
            self.put(
                &path.join(&entry.name),
                entry,
                current.find(&entry.name),
                counts,
            )
        })
    }

    fn remove(&self, path: &Path, counts: &Counts) -> Result<()> {
        if self.kept(path) {
            return Ok(());
        }
        self.clear(path, counts)
            .with_context(|| format!("removing {}", path.display()))
    }

    fn clear(&self, path: &Path, counts: &Counts) -> Result<()> {
        let full = self.root.join(path);
        let kind = match fs::symlink_metadata(&full) {
            Ok(stat) => stat.file_type(),
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(error.into()),
        };
        if !kind.is_dir() {
            if kind.is_file() || kind.is_symlink() {
                fs::remove_file(&full)?;
                counts.removed.fetch_add(1, Ordering::Relaxed);
            }
            return Ok(());
        }
        for file in fs::read_dir(&full)? {
            self.remove(&path.join(file?.file_name()), counts)?;
        }
        match fs::remove_dir(&full) {
            Err(error) if error.kind() == ErrorKind::DirectoryNotEmpty => Ok(()),
            done => Ok(done?),
        }
    }

    fn kept(&self, path: &Path) -> bool {
        path == Path::new(DIR) || self.root.join(path) == self.repo.dir || self.ignore.matches(path)
    }
}

pub fn find(repo: &Repo, tree: Id, path: &Path) -> Result<Option<Entry>> {
    let mut entry = Entry {
        name: Default::default(),
        meta: Meta {
            mode: 0o755,
            ..Meta::default()
        },
        node: Node::Dir(tree),
    };
    for name in path {
        let Node::Dir(id) = entry.node else {
            return Ok(None);
        };
        match repo.tree(&id)?.find(name) {
            Some(found) => entry = found.clone(),
            None => return Ok(None),
        }
    }
    Ok(Some(entry))
}

pub type Output = BufWriter<File>;

pub fn write_file(path: &Path, fill: impl FnOnce(&mut Output) -> Result<()>) -> Result<u64> {
    let tmp = path.with_added_extension("tuff.tmp");
    let write = || -> Result<u64> {
        let mut out = BufWriter::with_capacity(1 << 20, File::create(&tmp)?);
        fill(&mut out)?;
        out.flush()?;
        fs::rename(&tmp, path)?;
        Ok(out.get_ref().metadata()?.len())
    };
    write().inspect_err(|_| {
        let _ = fs::remove_file(&tmp);
    })
}

pub fn create_dirs(root: &Path, path: &Path) -> Result<()> {
    let full = root.join(path);
    if full.is_dir() {
        return Ok(());
    }
    let parent = path.parent().context("no parent folder")?;
    create_dirs(root, parent)?;
    fs::create_dir(&full).with_context(|| format!("creating {}", full.display()))?;
    let above = fs::metadata(root.join(parent))?;
    apply_owner(&full, above.uid(), above.gid())
}

fn apply_owner(path: &Path, uid: u32, gid: u32) -> Result<()> {
    if geteuid().is_root() {
        lchown(path, Some(uid), Some(gid))?;
    }
    Ok(())
}

pub fn apply_meta(path: &Path, entry: &Entry) -> Result<()> {
    if entry.name.is_empty() {
        return Ok(());
    }
    apply_owner(path, entry.meta.uid, entry.meta.gid)?;
    if !matches!(entry.node, Node::Link(_)) {
        fs::set_permissions(path, fs::Permissions::from_mode(entry.meta.mode))?;
    }
    let time = Timespec {
        tv_sec: entry.meta.mtime.div_euclid(1_000_000_000),
        tv_nsec: entry.meta.mtime.rem_euclid(1_000_000_000) as _,
    };
    let times = Timestamps {
        last_access: time,
        last_modification: time,
    };
    utimensat(CWD, path, &times, AtFlags::SYMLINK_NOFOLLOW)?;
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Area {
    pub from: (i32, i32),
    pub to: (i32, i32),
}

impl Area {
    pub fn chunks(text: &str) -> Result<Self> {
        let parse = || {
            let (from, to) = text.split_once("..").unwrap_or((text, text));
            let corner = |text: &str| -> Option<(i32, i32)> {
                let (x, z) = text.split_once(',')?;
                Some((x.trim().parse().ok()?, z.trim().parse().ok()?))
            };
            Some((corner(from)?, corner(to)?))
        };
        let (a, b) = parse().with_context(|| format!("{text:?} is not an area like -4,0..12,8"))?;
        Ok(Self {
            from: (a.0.min(b.0), a.1.min(b.1)),
            to: (a.0.max(b.0), a.1.max(b.1)),
        })
    }

    pub fn blocks(text: &str) -> Result<Self> {
        let Self { from, to } = Self::chunks(text)?;
        Ok(Self {
            from: (from.0 >> 4, from.1 >> 4),
            to: (to.0 >> 4, to.1 >> 4),
        })
    }

    fn contains(&self, (x, z): (i64, i64)) -> bool {
        (i64::from(self.from.0)..=i64::from(self.to.0)).contains(&x)
            && (i64::from(self.from.1)..=i64::from(self.to.1)).contains(&z)
    }

    fn within(&self, name: &OsStr, len: usize) -> Vec<usize> {
        let Some(position) = Position::of(name) else {
            return Vec::new();
        };
        let inside = |index: &usize| self.contains(position.chunk(*index));
        (0..len).filter(inside).collect()
    }

    fn holds_external(&self, path: &Path) -> bool {
        external(path).is_some_and(|chunk| self.contains(chunk))
    }
}

pub fn external(path: &Path) -> Option<(i64, i64)> {
    let name = path.file_name()?.to_str()?;
    let place = if let Some(name) = name.strip_suffix(".mcc") {
        name.strip_prefix("c.")?
    } else if let Some(name) = name.strip_suffix(".sfe") {
        name.rsplit_once('-')?.0
    } else {
        let region = path.parent()?.file_name()?.to_str()?.strip_suffix(".ext")?;
        return Some(Position::of(region.as_ref())?.chunk(name.parse().ok()?));
    };
    let (x, z) = place.split_once('.')?;
    Some((x.parse().ok()?, z.parse().ok()?))
}

pub fn restore_area(
    repo: &Repo,
    root: &Path,
    path: &Path,
    target: Option<Entry>,
    current: Option<Entry>,
    area: Area,
) -> Result<usize> {
    let dir = |entry: &Option<Entry>| match entry.as_ref().map(|entry| &entry.node) {
        Some(Node::Dir(id)) => Some(*id),
        _ => None,
    };
    let (old_dir, now_dir) = (dir(&target), dir(&current));
    if old_dir.is_some() || now_dir.is_some() {
        let load = |id: Option<Id>| id.map_or(Ok(Tree::default()), |id| repo.tree(&id));
        let (old, now) = (load(old_dir)?, load(now_dir)?);
        let mut names: Vec<_> = [&old, &now]
            .into_iter()
            .flat_map(|tree| tree.entries.iter().map(|entry| &entry.name))
            .collect();
        names.sort();
        names.dedup();
        let restore = |name: &OsString| {
            let (old, now) = (old.find(name).cloned(), now.find(name).cloned());
            restore_area(repo, root, &path.join(name), old, now, area)
        };
        return names
            .into_par_iter()
            .map(restore)
            .try_reduce(|| 0, |a, b| Ok(a + b));
    }

    if area.holds_external(path) {
        let full = root.join(path);
        match &target {
            Some(entry) => {
                create_dirs(root, path.parent().unwrap_or(path))?;
                write_file(&full, |out| content::write(&repo.store, &entry.node, out))?;
                apply_meta(&full, entry)?;
            }
            None => {
                remove_if_exists(&full)?;
            }
        }
        return Ok(0);
    }
    let name = path.file_name().unwrap_or_default();
    let len = |entry: &Option<Entry>| match entry.as_ref().map(|entry| &entry.node) {
        Some(Node::Region { groups, .. }) => groups.len() * SLOTS,
        _ => CHUNKS,
    };
    let wanted = area.within(name, len(&target).max(len(&current)));
    if wanted.is_empty() {
        return Ok(0);
    }
    let meta = current.as_ref().or(target.as_ref()).map(|entry| entry.meta);
    let restore = || -> Result<usize> {
        let load = |entry: Option<Entry>| -> Result<Option<(Container, Region)>> {
            match entry.map(|entry| entry.node) {
                Some(Node::Region {
                    container, groups, ..
                }) => Ok(Some((
                    container,
                    content::region(&repo.store, &groups, |_| true)?,
                ))),
                Some(_) => bail!("not a readable region"),
                None => Ok(None),
            }
        };
        let (old, now) = (load(target)?, load(current)?);
        if let (Some((old, _)), Some((now, _))) = (&old, &now) {
            ensure!(old.same_kind(now), "region format changed since then");
        }
        let container = now
            .as_ref()
            .or(old.as_ref())
            .map(|(container, _)| container.clone());
        let old = old.map(|(_, region)| region).unwrap_or_default();
        let mut now = now.map(|(_, region)| region).unwrap_or_default();
        let mut changed = 0;
        for &index in &wanted {
            let (then, today) = (old.chunk(index), now.chunk(index));
            if then == today {
                continue;
            }
            changed += 1;
            match then {
                Some(chunk) => now.insert(index, chunk.stamp, chunk.scheme, chunk.data.to_vec()),
                None => now.remove(index),
            }
        }
        if changed > 0
            && let Some(container) = container
            && let Some(meta) = meta
        {
            let full = root.join(path);
            create_dirs(root, path.parent().unwrap_or(path))?;
            write_atomic(&full, &container.encode(&now)?)?;
            apply_owner(&full, meta.uid, meta.gid)?;
            fs::set_permissions(&full, fs::Permissions::from_mode(meta.mode))?;
        }
        Ok(changed)
    };
    restore().with_context(|| format!("restoring {}", path.display()))
}

pub fn ensure_stopped(path: &Path) -> Result<()> {
    let mut left = vec![path.to_owned()];
    while let Some(path) = left.pop() {
        if path.file_name().is_some_and(|name| name == "session.lock") {
            if let Some(process) = holder(&path)? {
                let world = path.parent().unwrap_or(&path).display();
                bail!("{world} is in use by process {process}, stop the server first");
            }
        } else if path.is_dir() && !path.is_symlink() {
            for file in fs::read_dir(&path)? {
                let file = file?;
                if file.file_type()?.is_dir() || file.file_name() == "session.lock" {
                    left.push(file.path());
                }
            }
        }
    }
    Ok(())
}

pub fn worlds_around(root: &Path, path: &Path) -> Vec<PathBuf> {
    let above = path
        .ancestors()
        .skip(1)
        .map(|dir| root.join(dir).join("session.lock"));
    above.filter(|lock| lock.is_file()).collect()
}

fn holder(lock: &Path) -> Result<Option<i32>> {
    let file = File::open(lock).with_context(|| format!("opening {}", lock.display()))?;
    let held = fcntl_getlk(&file, &Flock::from(FlockType::WriteLock))?;
    Ok(held.map(|held| held.pid.map_or(0, |pid| pid.as_raw_nonzero().get())))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn areas_parse_in_any_order() {
        let area = Area::chunks("12,-3..-4,8").unwrap();
        assert_eq!((area.from, area.to), ((-4, -3), (12, 8)));
        assert_eq!(Area::chunks("5,6").unwrap().to, (5, 6));
        let area = Area::blocks("-1,0..16,31").unwrap();
        assert_eq!((area.from, area.to), ((-1, 0), (1, 1)));
        for text in ["", "1", "1,2..3", "a,b", "1,2,3"] {
            assert!(Area::chunks(text).is_err(), "{text}");
        }
    }

    #[test]
    fn areas_pick_chunks_of_a_region() {
        let area = Area::chunks("-1,-1..0,0").unwrap();
        assert_eq!(area.within("r.0.0.mca".as_ref(), CHUNKS), [0]);
        assert_eq!(area.within("r.-1.-1.b_linear".as_ref(), CHUNKS), [1023]);
        assert_eq!(area.within("r.-1.0.linear".as_ref(), CHUNKS), [31]);
        assert_eq!(area.within("0.0.sf".as_ref(), 3 * CHUNKS), [0, 1024, 2048]);
        let cubes = area.within("0.7.0.3dr".as_ref(), 4 * CHUNKS);
        assert!(cubes.into_iter().eq((0..256).step_by(16)));
        assert!(area.within("r.5.5.mca".as_ref(), CHUNKS).is_empty());
        assert!(area.within("level.dat".as_ref(), CHUNKS).is_empty());
        for (name, held) in [
            ("c.-1.0.mcc", true),
            ("c.1.0.mcc", false),
            ("c.0.mcc", false),
            ("-1.0-2.sfe", true),
            ("0.1-0.sfe", false),
            ("region2d/0.0.2dr.ext/0", true),
            ("region2d/0.0.2dr.ext/1", false),
            ("region3d/-1.4.-1.3dr.ext/4095", true),
        ] {
            assert_eq!(area.holds_external(name.as_ref()), held);
        }
        assert_eq!(
            area.within("r.2147483647.0.mca".as_ref(), CHUNKS),
            Vec::<usize>::new()
        );
    }
}
