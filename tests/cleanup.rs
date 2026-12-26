mod common;

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use common::*;

type Files = BTreeMap<PathBuf, Vec<u8>>;

struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(0x5851_f42d_4c95_7f2d)
            .wrapping_add(0x1405_7b7e_f767_814f);
        (self.0 >> 33) as usize % limit
    }
}

fn check(server: &Server, history: &[(String, Files)]) {
    for (id, files) in history {
        let out = tempfile::tempdir().unwrap();
        server.tuff(&["restore", id, "--to", out.path().to_str().unwrap()]);
        assert!(common::files(out.path()) == *files, "{id} differs");
    }
}

fn play(server: &Server, random: &mut Random, turn: u32) {
    for (name, container, scheme) in containers() {
        let path = format!("world/region/{name}");
        if !server.path(&path).exists() {
            server.region(&path, &container, &region(scheme, 0));
        }
        if random.below(3) > 0 {
            let mut region = server.load(&path);
            for _ in 0..random.below(20) {
                touch(&mut region, random.below(1024), scheme, turn);
            }
            region.remove(random.below(1024));
            server.region(&path, &container, &region);
        }
    }
    for _ in 0..3 {
        let player = random.below(12);
        let data = [&noise(2, 2000)[..], &turn.to_be_bytes()].concat();
        let nbt = tuff::gzip::wrap(&chunk(player, turn), 255).unwrap();
        server.write(&format!("world/stats/{player}.json"), data);
        server.write(&format!("world/playerdata/{player}.dat"), nbt);
    }
    if random.below(4) == 0 {
        let _ = fs::remove_file(server.path(&format!("world/stats/{}.json", random.below(12))));
    }
}

fn history(server: &Server, random: &mut Random, turns: u32) -> Vec<(String, Files)> {
    let mut history = Vec::new();
    for turn in 1..=turns {
        play(server, random, turn);
        let id = server.commit();
        let mut saved = files(&server.path(""));
        for (path, data) in &mut saved {
            if let Some(format) = tuff::region::Format::of(path) {
                let (container, region) = format.decode(data).unwrap();
                *data = container.encode(&region).unwrap();
            }
        }
        history.push((id, saved));
    }
    history
}

fn survive(seed: u64) {
    let server = Server::new();
    let mut random = Random(seed);
    let mut history = history(&server, &mut random, 24);
    while history.len() > 1 {
        for _ in 0..history.len().div_ceil(3) {
            let (id, _) = history.remove(random.below(history.len()));
            server.tuff(&["forget", &id]);
            if history.len() == 1 {
                break;
            }
        }
        let full = random.below(2) == 0;
        let args: &[&str] = if full { &["gc", "--full"] } else { &["gc"] };
        server.tuff(args);
        assert!(server.tuff(&["verify", "--data"]).contains(" 0 problems"));
        check(&server, &history);
    }
    server.tuff(&["gc", "--full"]);
    server.tuff(&["gc", "--full"]);
    assert!(
        server
            .tuff(&["gc", "--full"])
            .starts_with("nothing to clean")
    );

    let fresh = Server::new();
    for (path, data) in &history[0].1 {
        fresh.write(path.to_str().unwrap(), data);
    }
    fresh.commit();
    let (left, best) = (server.repo_size(), fresh.repo_size());
    assert!(left < best * 11 / 10, "{left} bytes left, {best} would do");
}

#[test]
fn what_is_kept_survives_every_cleanup_a() {
    survive(1);
}

#[test]
fn what_is_kept_survives_every_cleanup_b() {
    survive(2);
}

#[test]
fn what_is_kept_survives_every_cleanup_c() {
    survive(3);
}

#[test]
fn packs_left_by_an_interrupted_gc_do_no_harm() {
    let server = Server::new();
    let mut random = Random(9);
    let mut history = history(&server, &mut random, 12);
    let packs = server.path(".tuff/packs");
    let old = files(&packs);
    for at in [9, 7, 6, 3, 1, 0] {
        server.tuff(&["forget", &history.remove(at).0]);
    }
    server.tuff(&["gc", "--full"]);
    for (number, (name, data)) in old.iter().enumerate() {
        if number % 2 == 0 {
            fs::write(packs.join(name), data).unwrap();
        }
    }
    check(&server, &history);
    server.tuff(&["gc", "--full"]);
    assert!(server.tuff(&["verify", "--data"]).contains(" 0 problems"));
    check(&server, &history);
}

#[test]
fn content_that_returns_after_gc_is_stored_again() {
    let server = Server::new();
    let path = "world/region/r.0.0.b_linear";
    let mut region = region(0, 0);
    server.region(path, &BLINEAR, &region);
    let first = server.commit();
    touch(&mut region, 33, 0, 1);
    server.region(path, &BLINEAR, &region);
    server.write("plugins/x.db", noise(5, 700_000));
    let second = server.commit();
    fs::remove_file(server.path(path)).unwrap();
    server.commit();
    server.tuff(&["forget", &first, &second]);
    server.tuff(&["gc"]);

    server.region(path, &BLINEAR, &region);
    server.commit();
    server.tuff(&["verify", "--data"]);
    let out = tempfile::tempdir().unwrap();
    server.tuff(&["restore", "HEAD", "--to", out.path().to_str().unwrap()]);
    assert!(files(out.path()) == files(&server.path("")));
}

#[test]
fn recompressing_keeps_every_byte() {
    let server = Server::new();
    let history = history(&server, &mut Random(4), 6);
    let before = server.repo_size();
    server.tuff(&["gc", "--level", "19"]);
    assert!(server.repo_size() < before);
    assert_eq!(files(&server.path(".tuff/packs")).len(), 1);
    check(&server, &history);
    assert!(
        !server
            .command(&["gc", "--level", "23"])
            .output()
            .unwrap()
            .status
            .success()
    );
}

#[test]
fn prune_follows_the_keep_rules() {
    let server = Server::new();
    for turn in 0..6u8 {
        server.write("a", vec![turn; turn as usize + 1]);
        let tag = format!("t{turn}");
        let args = ["commit", "-t", &tag];
        server.tuff(if turn == 1 { &args } else { &args[..1] });
    }
    for rule in ["hourly", "daily", "weekly", "monthly", "yearly"] {
        server.set(rule, "0");
    }
    server.set("last", "2");
    let plan = server.tuff(&["prune", "--dry-run"]);
    assert!(
        plan.contains("would delete 3 snapshots and keep 3"),
        "{plan}"
    );
    assert_eq!(server.tuff(&["log"]).lines().count(), 6);
    server.tuff(&["prune"]);
    assert_eq!(server.tuff(&["log"]).lines().count(), 3);
    assert_eq!(server.read("a").len(), 6);
    assert_eq!(server.tuff(&["cat", "t1", "a"]), "\u{1}\u{1}");
    assert!(server.tuff(&["stats"]).contains("snapshots   3"));
}

fn packs(server: &Server) -> Vec<PathBuf> {
    let dir = server.path(".tuff/packs");
    files(&dir).into_keys().map(|name| dir.join(name)).collect()
}

fn flip(path: &PathBuf, at: usize) {
    let mut data = fs::read(path).unwrap();
    let at = at.min(data.len() - 1);
    data[at] ^= 0x10;
    fs::write(path, data).unwrap();
}

#[test]
fn damage_is_found_and_healed_from_the_server() {
    let breakers: [fn(&PathBuf); 4] = [
        |path| flip(path, 5000),
        |path| flip(path, usize::MAX),
        |path| fs::write(path, &fs::read(path).unwrap()[..9000]).unwrap(),
        |path| fs::remove_file(path).unwrap(),
    ];
    for (number, damage) in breakers.into_iter().enumerate() {
        let server = Server::new();
        for (name, container, scheme) in containers() {
            server.region(
                &format!("world/region/{name}"),
                &container,
                &region(scheme, 0),
            );
        }
        server.write("plugins/x.db", noise(5, 700_000));
        let old = server.commit();
        server.write("world/level.dat", b"later");
        let head = server.commit();
        assert!(server.tuff(&["verify"]).contains(" 0 problems"));

        let biggest = packs(&server)
            .into_iter()
            .max_by_key(|path| fs::metadata(path).unwrap().len());
        damage(&biggest.unwrap());
        assert!(
            !server
                .command(&["verify"])
                .output()
                .unwrap()
                .status
                .success(),
            "{number}"
        );
        assert!(
            !server
                .command(&["gc", "--full"])
                .output()
                .unwrap()
                .status
                .success(),
            "{number}"
        );
        let out = server.command(&["verify", "--repair"]).output().unwrap();
        let out = String::from_utf8(out.stdout).unwrap();
        assert!(
            out.contains("in 2 snapshots") || out.contains("of 2 snapshots"),
            "{out}"
        );

        server.tuff(&["commit", "--rescan"]);
        if number > 0 {
            let left = server.command(&["verify"]).output().unwrap();
            let left = String::from_utf8(left.stdout).unwrap();
            assert!(
                left.contains(&old) && !left.contains(&head),
                "{number}: {left}"
            );
            server.tuff(&["forget", &old]);
        }
        let healed = server.tuff(&["verify", "--data"]);
        assert!(healed.contains(" 0 problems"), "{number}: {healed}");
        let out = tempfile::tempdir().unwrap();
        server.tuff(&["restore", "HEAD", "--to", out.path().to_str().unwrap()]);
        assert_eq!(files(out.path()), files(&server.path("")));
        server.tuff(&["gc", "--full"]);
    }
}

#[test]
fn a_broken_snapshot_file_is_set_aside() {
    let server = Server::new();
    server.write("a", b"1");
    let first = server.commit();
    server.write("a", b"22");
    server.commit();
    let dir = server.path(".tuff/snapshots");
    let name = files(&dir)
        .into_keys()
        .find(|name| name.to_str().unwrap().starts_with(&first));
    fs::write(dir.join(name.unwrap()), b"junk").unwrap();
    server.fails(&["log"]);
    server.fails(&["verify"]);
    server.command(&["verify", "--repair"]).output().unwrap();
    assert!(server.tuff(&["verify"]).contains("1 snapshots, 0 problems"));
    assert_eq!(server.tuff(&["cat", "HEAD", "a"]), "22");
}
