use std::borrow::Cow;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::backup::Scan;
use crate::content;
use crate::id::{Id, IdMap};
use crate::region::Region;
use crate::repo::Repo;
use crate::store::Store;
use crate::tree::{Entry, Node, Tree};

pub struct Trees<'a> {
    repo: &'a Repo,
    scanned: IdMap<Tree>,
}

pub struct Change {
    pub path: PathBuf,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
}

impl<'a> Trees<'a> {
    pub fn new(repo: &'a Repo) -> Self {
        Self {
            repo,
            scanned: IdMap::default(),
        }
    }

    pub fn with_scan(repo: &'a Repo, scan: &mut Scan) -> Self {
        Self {
            repo,
            scanned: std::mem::take(&mut scan.trees),
        }
    }

    fn get(&self, id: &Id) -> Result<Cow<'_, Tree>> {
        match self.scanned.get(id) {
            Some(tree) => Ok(Cow::Borrowed(tree)),
            None => Ok(Cow::Owned(self.repo.tree(id)?)),
        }
    }

    pub fn compare(&self, before: Option<Id>, after: Option<Id>) -> Result<Vec<Change>> {
        let mut changes = Vec::new();
        self.walk(Path::new(""), before, after, &mut changes)?;
        Ok(changes)
    }

    fn walk(
        &self,
        path: &Path,
        before: Option<Id>,
        after: Option<Id>,
        changes: &mut Vec<Change>,
    ) -> Result<()> {
        if before == after {
            return Ok(());
        }
        let load = |id: Option<Id>| id.map_or(Ok(Cow::default()), |id| self.get(&id));
        let (before, after) = (load(before)?, load(after)?);
        let mut names: Vec<_> = [&before, &after]
            .into_iter()
            .flat_map(|tree| tree.entries.iter().map(|entry| &entry.name))
            .collect();
        names.sort();
        names.dedup();
        for name in names {
            let path = path.join(name);
            let (old, new) = (before.find(name), after.find(name));
            let dir = |entry: Option<&Entry>| match entry?.node {
                Node::Dir(id) => Some(id),
                _ => None,
            };
            let (old_dir, new_dir) = (dir(old), dir(new));
            if old_dir.is_some() || new_dir.is_some() {
                self.walk(&path, old_dir, new_dir, changes)?;
            }
            let old = old.filter(|_| old_dir.is_none());
            let new = new.filter(|_| new_dir.is_none());
            let same = match (old, new) {
                (Some(old), Some(new)) => old.node.same_content(&new.node),
                (old, new) => old.is_none() && new.is_none(),
            };
            if !same {
                changes.push(Change {
                    path,
                    before: old.cloned(),
                    after: new.cloned(),
                });
            }
        }
        Ok(())
    }
}

pub fn changed_chunks(store: &Store, old: &Node, new: &Node) -> Result<Option<Vec<usize>>> {
    let (Node::Region { groups: old, .. }, Node::Region { groups: new, .. }) = (old, new) else {
        return Ok(None);
    };
    let group = |groups: &[Option<Id>], index| groups.get(index).copied().flatten();
    let differs = |index| group(old, index) != group(new, index);
    let old = content::region(store, old, differs)?;
    let new = content::region(store, new, differs)?;
    Ok(Some(different(&old, &new)))
}

pub fn different(old: &Region, new: &Region) -> Vec<usize> {
    let same = |&index: &usize| match (old.chunk(index), new.chunk(index)) {
        (Some(old), Some(new)) => old.data == new.data,
        (old, new) => old.is_none() && new.is_none(),
    };
    (0..old.len().max(new.len()))
        .filter(|index| !same(index))
        .collect()
}
