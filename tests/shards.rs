mod common;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use common::*;
use tuff::region::Region;

const WORLD: &str = "world/dimensions/minecraft/overworld/region";
const NETHER: &str = "world/dimensions/minecraft/the_nether/region";

struct Cluster {
    disk: tempfile::TempDir,
    shards: Vec<(&'static str, Server)>,
}

impl Cluster {
    fn new(shards: &[(&'static str, &[&str])]) -> Self {
        let disk = tempfile::tempdir().unwrap();
        let repo = disk.path().join("smp");
        let add = |(name, area): &(&'static str, &[&str])| {
            let server = Server::untracked();
            let mut args = vec!["init", "--repo", repo.to_str().unwrap(), "--shard", *name];
            args.extend(*area);
            server.tuff(&args);
            (*name, server)
        };
        let shards = shards.iter().map(add).collect();
        Self { disk, shards }
    }

    fn halves() -> Self {
        Self::new(&[("west", &["--x", "..-1"]), ("east", &["--x", "0.."])])
    }

    fn repo(&self) -> PathBuf {
        self.disk.path().join("smp")
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
        command.arg("-C").arg(self.repo()).args(args);
        command
    }

    fn tuff(&self, args: &[&str]) -> String {
        output(&mut self.command(args))
    }

    fn fails(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
        errors(&output)
    }

    fn shard(&self, name: &str) -> &Server {
        &self
            .shards
            .iter()
            .find(|(known, _)| *known == name)
            .unwrap()
            .1
    }

    fn config(&self, old: &str, new: &str) {
        let path = self.repo().join("config.toml");
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains(old), "{text}");
        fs::write(path, text.replacen(old, new, 1)).unwrap();
    }

    fn join(&self, args: &[&str]) -> (Server, String) {
        let to = Server::untracked();
        let target = to.path("");
        let mut command = self.command(&["join", "--to", target.to_str().unwrap()]);
        let output = command.args(args).output().unwrap();
        let notes = errors(&output);
        assert!(output.status.success(), "{notes}");
        (to, notes)
    }
}

fn filled(turn: u32, chunks: std::ops::Range<usize>) -> Region {
    let mut region = Region::new();
    for index in chunks {
        touch(&mut region, index, 0, turn);
    }
    region
}

fn path(folder: &str, name: &str) -> String {
    format!("{folder}/{name}")
}

#[test]
fn shards_share_a_repository() {
    let cluster = Cluster::halves();
    let (west, east) = (cluster.shard("west"), cluster.shard("east"));
    let file = path(WORLD, "r.0.0.b_linear");
    for (_, server) in &cluster.shards {
        server.region(&file, &BLINEAR, &region(0, 1));
        server.write("server.properties", "motd=hi");
    }
    west.commit();
    west.write("server.properties", "motd=west");
    let second = west.commit();
    let other = east.commit();

    assert_eq!(west.tuff(&["log"]).lines().count(), 2);
    assert_eq!(east.tuff(&["log"]).lines().count(), 1);
    let log = cluster.tuff(&["log"]);
    assert_eq!(log.lines().count(), 3);
    assert_eq!(log.matches(" west:").count(), 2, "{log}");

    let cat = |server: &Server, revision| server.tuff(&["cat", revision, "server.properties"]);
    assert_eq!(cat(west, "HEAD"), "motd=west");
    assert_eq!(cat(west, "HEAD~"), "motd=hi");
    assert_eq!(cat(east, "HEAD"), "motd=hi");
    assert_eq!(cat(east, "west:HEAD"), "motd=west");
    assert_eq!(cat(east, &second), "motd=west");
    assert_eq!(cat(west, &other), "motd=hi");
    let error = cluster.fails(&["ls", "HEAD"]);
    assert!(error.contains("east, west"), "{error}");

    let error = east.fails(&["restore", "west:HEAD"]);
    assert!(error.contains("from shard west"), "{error}");
    assert_eq!(east.read("server.properties"), b"motd=hi");
    west.tuff(&["restore", "HEAD~", "server.properties"]);
    assert_eq!(west.read("server.properties"), b"motd=hi");
    assert!(cluster.tuff(&["verify", "--data"]).contains(" 0 problems"));
}

#[test]
fn one_commit_saves_every_shard() {
    let cluster = Cluster::halves();
    for (name, server) in &cluster.shards {
        server.write("name", name);
    }
    let out = cluster.tuff(&["commit", "-m", "both", "--tag", "event"]);
    assert!(out.contains("east: ") && out.contains("west: "), "{out}");
    let log = cluster.tuff(&["log"]);
    assert!(
        log.contains("[event-east]") && log.contains("[event-west]"),
        "{log}"
    );
    let times: Vec<_> = snapshots(&cluster.repo(), "time = ");
    assert!(times.len() == 2 && times[0] == times[1], "{times:?}");
    assert_eq!(cluster.tuff(&["cat", "event-west", "name"]), "west");

    fs::remove_dir_all(cluster.shard("west").path("")).unwrap();
    cluster.shard("east").write("name", "still east");
    let error = cluster.fails(&["commit"]);
    assert!(error.contains("error"), "{error}");
    assert_eq!(cluster.tuff(&["cat", "east:HEAD", "name"]), "still east");
    fs::create_dir_all(cluster.shard("west").path("")).unwrap();
}

fn snapshots(repo: &Path, key: &str) -> Vec<String> {
    let files = files(&repo.join("snapshots"));
    let texts = files.values().map(|data| String::from_utf8_lossy(data));
    let line = |text: std::borrow::Cow<str>| {
        let line = text.lines().find(|line| line.starts_with(key));
        line.unwrap_or_default().to_owned()
    };
    texts.map(line).collect()
}

#[test]
fn every_shard_is_pruned_on_its_own() {
    let cluster = Cluster::halves();
    for turn in 0..3 {
        cluster.shard("west").write("turn", [turn]);
        cluster.shard("west").commit();
    }
    cluster.shard("east").write("turn", "x");
    cluster.shard("east").commit();
    let path = cluster.repo().join("config.toml");
    let text = fs::read_to_string(&path).unwrap();
    let keep = text.lines().map(|line| match line.split_once(" = ") {
        Some(("last", _)) => "last = 1".to_owned(),
        Some((key @ ("hourly" | "daily" | "weekly" | "monthly" | "yearly"), _)) => {
            format!("{key} = 0")
        }
        _ => line.to_owned(),
    });
    fs::write(&path, keep.collect::<Vec<_>>().join("\n")).unwrap();
    cluster.tuff(&["prune"]);
    let log = cluster.tuff(&["log"]);
    assert_eq!(log.lines().count(), 2, "{log}");
    assert!(log.contains(" west:") && log.contains(" east:"), "{log}");
}

#[test]
fn join_takes_every_chunk_from_its_owner() {
    let cluster = Cluster::new(&[
        ("west", &["--x", "..-1"]),
        ("east", &["--x", "0..255"]),
        ("far", &["--x", "256.."]),
        ("nether", &["--world", "the_nether"]),
    ]);
    let left = path(WORLD, "r.-1.0.b_linear");
    let shared = path(WORLD, "r.0.0.b_linear");
    let nether = path(NETHER, "r.0.0.b_linear");
    for (turn, (_, server)) in (1..).zip(&cluster.shards) {
        server.region(&left, &BLINEAR, &filled(turn, 0..40));
        server.region(&shared, &BLINEAR, &filled(turn, 0..100));
        server.region(&nether, &BLINEAR, &filled(turn, 0..50));
    }
    cluster
        .shard("far")
        .region(&shared, &BLINEAR, &filled(3, 0..90));
    cluster.shard("far").write("plugins/far.yml", "far");
    cluster.shard("nether").write(&path(WORLD, "r.7.7.mca"), "");
    cluster.tuff(&["commit"]);

    let (whole, notes) = cluster.join(&["HEAD"]);
    assert_eq!(notes, "");
    let turn = |region: &Region, index| region.chunk(index).unwrap().stamp - 1_700_000_000;
    assert!(same(&whole.load(&left), &filled(1, 0..40)));
    let region = whole.load(&shared);
    for index in 0..100 {
        let owner = if index % 32 < 16 { 2 } else { 3 };
        if index < 90 || owner == 2 {
            assert_eq!(turn(&region, index), owner, "{index}");
        }
    }
    assert_eq!(region.chunks().count(), 94);
    assert!(same(&whole.load(&nether), &filled(4, 0..50)));
    assert_eq!(whole.read("plugins/far.yml"), b"far");

    let (part, _) = cluster.join(&["@0s", NETHER]);
    assert_eq!(files(&part.path("")).len(), 1);
    assert!(part.path(&nether).exists());
    let target = whole.path("");
    let error = cluster.fails(&["join", "HEAD", "--to", target.to_str().unwrap()]);
    assert!(error.contains("not empty"), "{error}");
}

#[test]
fn join_says_what_it_had_to_guess() {
    let cluster = Cluster::new(&[
        ("west", &["--x", "..-1"]),
        ("east", &["--x", "256.."]),
        ("copy", &["--x", "..-1"]),
    ]);
    let (gap, both) = (
        path(WORLD, "r.0.0.b_linear"),
        path(WORLD, "r.-1.0.b_linear"),
    );
    for (turn, (_, server)) in (1..).zip(&cluster.shards) {
        server.region(&gap, &BLINEAR, &filled(turn, 0..3));
        server.region(&both, &BLINEAR, &filled(turn, 0..5));
    }
    cluster.tuff(&["commit"]);
    let (whole, notes) = cluster.join(&["HEAD"]);
    assert!(notes.contains("3 chunks belong to no shard"), "{notes}");
    assert!(notes.contains("5 chunks belong to several"), "{notes}");
    assert!(same(&whole.load(&both), &filled(3, 0..5)));
    assert!(same(&whole.load(&gap), &filled(3, 0..3)));
}

#[test]
fn trim_leaves_the_neighbours_out() {
    let cluster = Cluster::halves();
    let file = path(WORLD, "r.0.0.b_linear");
    let away = path(WORLD, "r.-2.0.b_linear");
    let east = cluster.shard("east");
    east.region(&file, &BLINEAR, &region(0, 1));
    east.region(&away, &BLINEAR, &region(0, 1));
    cluster.config("[shards.east]", "[shards.east]\ntrim = true");
    let output = east.command(&["commit"]).output().unwrap();
    let notes = errors(&output);
    assert!(notes.contains("819 chunks outside of the shard"), "{notes}");
    let clean = east.tuff(&["status"]);
    assert!(!clean.contains("r.-2.0"), "{clean}");

    let to = Server::untracked();
    east.tuff(&["restore", "HEAD", "--to", to.path("").to_str().unwrap()]);
    assert!(same(&to.load(&file), &region(0, 1)));
    assert_eq!(to.load(&away).chunks().count(), 0);
}

#[test]
fn machines_push_into_one_repository() {
    let backup = tempfile::tempdir().unwrap();
    let url = backup.path().join("smp");
    let url = url.to_str().unwrap();
    let file = path(WORLD, "r.0.0.b_linear");
    let areas = [("west", "..255"), ("east", "256..")];
    let servers = areas.map(|(name, x)| {
        let server = Server::untracked();
        server.tuff(&["init", "--shard", name, "--x", x]);
        server.write("name", name);
        server
    });
    for (turn, server) in (1..).zip(&servers) {
        server.region(&file, &BLINEAR, &filled(turn, 0..64));
        server.commit();
        server.tuff(&["remote", "backup", url]);
        server.tuff(&["push"]);
    }
    servers[0].write("name", "west again");
    servers[0].commit();
    let out = servers[0].tuff(&["push"]);
    assert!(out.starts_with("pushed 1 snapshots"), "{out}");
    assert_eq!(servers[0].tuff(&["pull"]), "nothing new\n");

    let new = Server::untracked();
    let error = new.fails(&["clone", url, "any"]);
    assert!(error.contains("--shard: east, west"), "{error}");
    let error = new.fails(&["clone", url, "any", "--shard", "north"]);
    assert!(error.contains("no shard north"), "{error}");
    new.tuff(&["clone", url, "west", "--shard", "west"]);
    assert_eq!(new.read("west/name"), b"west again");
    let run = |dir: PathBuf, args: &[&str]| {
        output(
            Command::new(env!("CARGO_BIN_EXE_tuff"))
                .arg("-C")
                .arg(dir)
                .args(args),
        )
    };
    assert_eq!(run(new.path("west"), &["log"]).lines().count(), 2);
    assert!(run(new.path("west"), &["commit"]).starts_with("nothing changed"));

    let whole = new.path("whole");
    run(
        url.into(),
        &["join", "HEAD", "--to", whole.to_str().unwrap()],
    );
    let region = new.load(&format!("whole/{file}"));
    let stamp = |index| region.chunk(index).unwrap().stamp - 1_700_000_000;
    assert_eq!((stamp(15), stamp(16), stamp(47), stamp(48)), (1, 2, 1, 2));
}

#[test]
fn wrong_shards_are_refused() {
    let server = Server::untracked();
    for args in [
        &["init", "--x", "0.."][..],
        &["init", "--shard", "a b"],
        &["init", "--shard", "a", "--x", "5"],
        &["init", "--shard", "a", "--x", "9..5"],
        &["init", "--shard", "a", "--world", "a["],
    ] {
        server.fails(args);
        assert!(!server.path(".tuff").exists(), "{args:?}");
    }
    let cluster = Cluster::halves();
    let repo = cluster.repo();
    let error = server.fails(&["init", "--shard", "west", "--repo", repo.to_str().unwrap()]);
    assert!(error.contains("another folder"), "{error}");
    assert!(!server.path(".tuff").exists());
    let error = cluster.fails(&["join", "HEAD", "--to", "/nonexistent/x"]);
    assert!(error.contains("no snapshots of shards"), "{error}");
}
