use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};

use crate::id::{Id, IdSet};
use crate::repo::Repo;
use crate::store::Numbers;
use crate::tree::{Entry, Node};

#[derive(Default)]
pub struct Marks {
    pub trees: IdSet,
    pub objects: Numbers,
    pub lost: IdSet,
    pub missing: Vec<(PathBuf, Id)>,
}

impl Marks {
    pub fn all(repo: &Repo) -> Result<Self> {
        let mut marks = Self::default();
        for (_, snapshot) in repo.snapshots()? {
            marks.add(repo, snapshot.tree, Path::new(""));
        }
        let lost = marks.missing.len();
        ensure!(
            lost == 0,
            "{lost} objects are missing or damaged, run `tuff verify --repair`"
        );
        Ok(marks)
    }

    pub fn add(&mut self, repo: &Repo, tree: Id, path: &Path) {
        if !self.trees.insert(tree) {
            return;
        }
        let before = self.missing.len();
        match repo.tree(&tree) {
            Ok(tree) => self.entries(repo, &tree.entries, path),
            Err(_) => self.missing.push((path.to_owned(), tree)),
        }
        if self.missing.len() > before {
            self.trees.remove(&tree);
        }
    }

    fn entries(&mut self, repo: &Repo, entries: &[Entry], path: &Path) {
        for entry in entries {
            if let Node::Dir(id) = entry.node {
                self.add(repo, id, &path.join(&entry.name));
                continue;
            }
            for id in entry.node.objects() {
                match repo.store.find(&id).filter(|_| !self.lost.contains(&id)) {
                    Some(at) => {
                        self.objects.insert(at);
                    }
                    None => self.missing.push((path.join(&entry.name), id)),
                }
            }
        }
    }

    pub fn gaps(&mut self, repo: &Repo, tree: Id) -> Vec<Id> {
        self.add(repo, tree, Path::new(""));
        self.missing.drain(..).map(|(_, id)| id).collect()
    }

    pub fn trees(&self, repo: &Repo) -> Vec<u32> {
        self.trees
            .iter()
            .filter_map(|id| repo.store.find(id))
            .collect()
    }

    pub fn into_set(mut self, repo: &Repo) -> Numbers {
        for at in self.trees(repo) {
            self.objects.insert(at);
        }
        self.objects
    }
}
