mod common;

use std::fs;
use std::thread;
use std::time::Duration;

use common::*;
use tuff::region::Format;
use tuff::tree::Tree;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(0x5851_f42d_4c95_7f2d)
            .wrapping_add(0x1405_7b7e_f767_814f);
        (self.0 >> 33) as usize % limit
    }

    fn damage(&mut self, data: &[u8]) -> Vec<u8> {
        let mut data = data.to_vec();
        match self.below(4) {
            0 => data.truncate(self.below(data.len())),
            1 => {
                let at = self.below(data.len().min(9000));
                data[at] = self.below(256) as u8;
            }
            2 => {
                let at = self.below(data.len().saturating_sub(4).max(1));
                let end = data.len().min(at + 4);
                data[at..end].fill([0, 0x7f, 0xff][self.below(3)]);
            }
            _ => {
                for _ in 0..20 {
                    let at = self.below(data.len());
                    data[at] ^= 1 << self.below(8);
                }
            }
        }
        data
    }
}

#[test]
fn damaged_regions_never_crash() {
    let mut random = Random(7);
    for (name, container, scheme) in containers() {
        let format = Format::of(name).unwrap();
        let whole = container.encode(&region(scheme, 1)).unwrap();
        for _ in 0..400 {
            if let Ok((container, region)) = format.decode(&random.damage(&whole)) {
                let _ = container.encode(&region);
            }
        }
    }
}

#[test]
fn damaged_regions_are_backed_up_as_they_are() {
    let mut random = Random(11);
    let server = Server::new();
    for (name, container, scheme) in containers() {
        let whole = container.encode(&region(scheme, 1)).unwrap();
        for copy in 0..12 {
            let name = name.replace("r.0", &format!("r.{copy}"));
            server.write(&format!("world/region/{name}"), random.damage(&whole));
        }
    }
    server.commit();
    let out = tempfile::tempdir().unwrap();
    server.tuff(&["restore", "HEAD", "--to", out.path().to_str().unwrap()]);
    let restored = files(out.path());
    for (path, data) in files(&server.path("")) {
        let format = Format::of(&path).unwrap();
        match format.decode(&data) {
            Ok((_, region)) => {
                let back = format.decode(&restored[&path]).unwrap().1;
                assert!(same(&region, &back), "{}", path.display());
            }
            Err(_) => assert!(restored[&path] == data, "{}", path.display()),
        }
    }
}

#[test]
fn damaged_trees_never_crash() {
    let server = Server::new();
    server.region("world/region/r.0.0.b_linear", &BLINEAR, &region(0, 0));
    server.write("world/level.dat", noise(1, 5000));
    let place = tuff::repo::Place::find(&server.path("")).unwrap();
    server.commit();
    let repo = tuff::repo::Repo::open(&place.repo, tuff::repo::Access::Read).unwrap();
    let mut random = Random(3);
    let ids = |all: &tuff::store::Objects| all.iter().map(|at| all.id(at)).collect::<Vec<_>>();
    let trees = repo.store.objects(ids).into_iter().filter_map(|id| {
        repo.tree(&id).ok()?;
        repo.store.load(&id).ok()
    });
    let trees: Vec<_> = trees.collect();
    assert!(trees.len() >= 3);
    for tree in trees {
        for _ in 0..3000 {
            let _ = Tree::decode(&random.damage(&tree));
        }
    }
}

#[test]
fn killed_commands_leave_a_sound_repository() {
    let mut random = Random(5);
    let server = Server::new();
    let mut world = region(0, 0);
    server.write("plugins/x.db", noise(9, 2_000_000));
    for turn in 1..=40u32 {
        for _ in 0..30 {
            touch(&mut world, random.below(1024), 0, turn);
        }
        server.region("world/region/r.0.0.b_linear", &BLINEAR, &world);
        server.write("plugins/x.db", noise(u64::from(turn), 300_000));
        let args: &[&str] = match turn % 4 {
            3 => &["gc", "--full"],
            _ => &["commit"],
        };
        let mut child = server
            .command(args)
            .stdout(std::process::Stdio::null())
            .spawn()
            .unwrap();
        thread::sleep(Duration::from_millis(random.below(60) as u64));
        let _ = child.kill();
        child.wait().unwrap();
        assert!(server.tuff(&["verify", "--data"]).contains(" 0 problems"));
    }
    server.commit();
    let out = tempfile::tempdir().unwrap();
    server.tuff(&["restore", "HEAD", "--to", out.path().to_str().unwrap()]);
    let back = fs::read(out.path().join("world/region/r.0.0.b_linear")).unwrap();
    assert!(same(&Format::Linear.decode(&back).unwrap().1, &world));
    server.tuff(&["gc", "--full"]);
    let left = files(&server.path(".tuff/tmp"));
    assert!(left.is_empty(), "{:?}", left.keys());
}
