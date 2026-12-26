mod common;

use std::fs;
use std::process::Command;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use common::bucket::{Bucket, Fault};
use common::*;
use jiff::Timestamp;

const PATH: &str = "world/region/r.0.0.b_linear";
const URL: &str = "s3://worlds/smp";

fn server(bucket: &Bucket) -> Server {
    let server = Server::new();
    grow(&server, 1);
    bucket.tuff(&server, &["remote", "s3", URL]);
    server
}

fn grow(server: &Server, turn: u32) {
    let mut region = if server.path(PATH).exists() {
        server.load(PATH)
    } else {
        region(0, 0)
    };
    touch(&mut region, turn as usize * 7 % 1024, 0, turn);
    server.region(PATH, &BLINEAR, &region);
    server.write("world/level.dat", turn.to_be_bytes());
    server.commit();
}

fn clone(bucket: &Bucket) -> Server {
    let copy = Server::untracked();
    bucket.tuff(&copy, &["clone", URL, "new"]);
    copy
}

fn inside(copy: &Server, args: &[&str]) -> String {
    let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
    output(command.arg("-C").arg(copy.path("new")).args(args))
}

fn same_as(bucket: &Bucket, server: &Server) {
    let copy = clone(bucket);
    assert_eq!(files(&copy.path("new")), files(&server.path("")));
    assert_eq!(inside(&copy, &["log"]), server.tuff(&["log"]));
    assert!(inside(&copy, &["verify", "--data"]).contains(" 0 problems"));
}

fn keep(server: &Server, last: &str) {
    server.set("last", last);
    for name in ["hourly", "daily", "weekly", "monthly", "yearly"] {
        server.set(name, "0");
    }
}

#[test]
fn a_bucket_gets_and_gives_everything() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    for turn in 2..=5 {
        grow(&server, turn);
    }
    server.tuff(&["tag", "event", "HEAD~2"]);
    let out = bucket.tuff(&server, &["push"]);
    assert!(out.starts_with("pushed 5 snapshots"), "{out}");
    assert_eq!(bucket.tuff(&server, &["push"]), "nothing new\n");
    same_as(&bucket, &server);

    let copy = clone(&bucket);
    grow(&server, 6);
    let old = bucket.names("packs/");
    bucket.tuff(&server, &["push", "s3"]);
    let state = bucket.state.lock().unwrap();
    let new = state
        .files
        .iter()
        .filter(|(name, _)| name.contains("packs/") && !old.iter().any(|old| name.ends_with(old)));
    let grown: usize = new.map(|(_, (data, _))| data.len()).sum();
    assert!((1..4000).contains(&grown), "{grown} bytes for a chunk");
    drop(state);

    let link = Server::untracked();
    let repo = copy.path("new/.tuff");
    fs::write(link.path(".tuff"), format!("repo = {repo:?}\n")).unwrap();
    let out = bucket.tuff(&link, &["pull"]);
    assert!(out.starts_with("pulled 1 snapshots"), "{out}");
    assert_eq!(inside(&copy, &["log"]), server.tuff(&["log"]));
}

#[test]
fn a_quiet_push_asks_little() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    bucket.tuff(&server, &["push"]);
    grow(&server, 2);
    bucket.requests("GET");
    bucket.tuff(&server, &["push"]);
    let asked = bucket.requests("GET");
    assert!(asked <= 8, "{asked} requests");
}

#[test]
fn a_flaky_server_is_asked_again() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    let faults = |start: usize| {
        let turn = |at: usize| if at < 6 { Fault::Busy } else { Fault::Cut };
        (0..12).map(move |at| (start + at * 3, turn(at)))
    };
    bucket.fail(faults(1));
    bucket.tuff(&server, &["push"]);
    bucket.fail(faults(2));
    same_as(&bucket, &server);

    grow(&server, 2);
    bucket.fail((1..100).map(|at| (at, Fault::Busy)));
    let out = bucket.command(&server, &["push"]).output().unwrap();
    assert!(!out.status.success() && errors(&out).contains("SlowDown"));
}

#[test]
fn a_broken_push_goes_on_later() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    bucket.tuff(&server, &["push"]);
    bucket
        .state
        .lock()
        .unwrap()
        .files
        .retain(|name, _| !name.contains("snapshots/"));
    bucket.requests("PUT");
    let out = bucket.tuff(&server, &["push"]);
    assert!(out.starts_with("pushed 1 snapshots, 0 objects"), "{out}");
    assert_eq!(bucket.requests("PUT"), 1);
    same_as(&bucket, &server);
}

#[test]
fn damage_does_not_travel() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    bucket.tuff(&server, &["push"]);
    let mut state = bucket.state.lock().unwrap();
    let pack = state
        .files
        .iter_mut()
        .find(|(name, _)| name.contains("packs/"));
    let data = &mut pack.unwrap().1.0;
    data[5000] ^= 1;
    drop(state);
    let copy = Server::untracked();
    let out = bucket
        .command(&copy, &["clone", URL, "new"])
        .output()
        .unwrap();
    assert!(
        !out.status.success() && errors(&out).contains("damaged"),
        "{}",
        errors(&out)
    );

    let packs = files(&server.path(".tuff/packs"));
    let (name, mut data) = packs.into_iter().next().unwrap();
    data[5000] ^= 1;
    fs::write(server.path(".tuff/packs").join(name), data).unwrap();
    bucket
        .state
        .lock()
        .unwrap()
        .files
        .retain(|name, _| name.ends_with("version"));
    let out = bucket.command(&server, &["push"]).output().unwrap();
    assert!(!out.status.success());
    assert!(bucket.names("snapshots/").is_empty());
}

#[test]
fn old_snapshots_leave_the_bucket() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    for turn in 2..=30 {
        server.write("noise", noise(turn, 200_000));
        server.commit();
        bucket.tuff(&server, &["push"]);
    }
    keep(&server, "3");
    let size = || {
        let state = bucket.state.lock().unwrap();
        state
            .files
            .values()
            .map(|(data, _)| data.len())
            .sum::<usize>()
    };
    let before = size();
    let out = bucket.tuff(&server, &["prune", "s3", "--dry-run"]);
    assert!(
        out.contains("would delete 27 snapshots and keep 3"),
        "{out}"
    );
    assert_eq!(bucket.names("snapshots/").len(), 30);

    bucket.pass(30);
    let out = bucket.tuff(&server, &["prune", "s3"]);
    assert!(out.contains("deleted 27 snapshots, 3 left"), "{out}");
    assert_eq!(bucket.names("packs/").len(), 30);
    assert_eq!(bucket.names("retired/").len(), 29);
    bucket.pass(12);
    bucket.tuff(&server, &["prune", "s3"]);
    assert_eq!(bucket.names("packs/").len(), 30);

    bucket.pass(30);
    let out = bucket.tuff(&server, &["prune", "s3"]);
    assert!(out.contains("freed "), "{out}");
    assert_eq!(bucket.names("packs/").len(), 1);
    assert!(bucket.names("retired/").is_empty());
    assert!(size() < before / 3, "{before} to {}", size());
    bucket.pass(30);
    let out = bucket.tuff(&server, &["prune", "s3"]);
    assert!(!out.contains("freed "), "{out}");

    server.tuff(&["prune"]);
    same_as(&bucket, &server);
    grow(&server, 31);
    bucket.tuff(&server, &["push"]);
    same_as(&bucket, &server);
}

#[test]
fn a_push_during_the_cleanup_is_safe() {
    let bucket = Bucket::new();
    let (mine, other) = (server(&bucket), Server::new());
    mine.write("noise", noise(1, 300_000));
    mine.commit();
    bucket.tuff(&mine, &["push"]);
    mine.write("noise", "gone");
    mine.commit();
    bucket.tuff(&mine, &["push"]);
    keep(&mine, "1");
    bucket.pass(30);
    bucket.tuff(&mine, &["prune", "s3"]);
    assert!(!bucket.names("retired/").is_empty());

    bucket.tuff(&other, &["remote", "s3", URL]);
    other.write("noise", noise(1, 300_000));
    other.commit();
    bucket.tuff(&other, &["push"]);
    bucket.pass(30);
    bucket.tuff(&mine, &["prune", "s3"]);
    let out = Server::untracked();
    let copy = clone(&bucket);
    inside(
        &copy,
        &["restore", "HEAD", "--to", out.path("").to_str().unwrap()],
    );
    assert_eq!(out.read("noise"), noise(1, 300_000));
}

#[test]
fn a_needed_pack_is_rescued() {
    let bucket = Bucket::new();
    let server = server(&bucket);
    bucket.tuff(&server, &["push"]);
    let state = Arc::clone(&bucket.state);
    let mut files = state.lock().unwrap();
    let packs: Vec<_> = files
        .files
        .keys()
        .filter(|name| name.contains("packs/"))
        .cloned()
        .collect();
    for pack in &packs {
        let marker = pack.replace("packs/", "retired/").replace(".pack", "");
        let now = Timestamp::now();
        files.files.insert(marker, (Vec::new(), now));
    }
    drop(files);
    bucket.pass(30);
    bucket.tuff(&server, &["prune", "s3"]);
    let left = bucket.names("packs/");
    assert!(left.len() == 1 && !packs[0].ends_with(&left[0]), "{left:?}");
    same_as(&bucket, &server);
}

#[test]
fn shards_meet_in_a_bucket() {
    let bucket = Bucket::new();
    let servers = [("west", "..-1"), ("east", "0..")].map(|(name, x)| {
        let server = Server::untracked();
        server.tuff(&["init", "--shard", name, "--x", x]);
        server.write("name", name);
        server.commit();
        bucket.tuff(&server, &["remote", "s3", URL, "--auto", "--prune"]);
        bucket.tuff(&server, &["push"]);
        server
    });
    let config = fs::read_to_string(servers[0].path(".tuff/config.toml")).unwrap();
    assert!(config.contains("prune = true") && config.contains("region = \"eu-test-1\""));
    let copy = Server::untracked();
    bucket.tuff(&copy, &["clone", URL, "new", "--shard", "west"]);
    assert_eq!(copy.read("new/name"), b"west");
    assert_eq!(inside(&copy, &["log"]).lines().count(), 1);

    keep(&servers[0], "1");
    servers[0].write("name", "west again");
    servers[0].commit();
    bucket.tuff(&servers[0], &["push"]);
    let out = bucket.tuff(&servers[0], &["prune", "s3"]);
    assert!(out.contains("deleted 1 snapshots, 2 left"), "{out}");
}

#[test]
fn the_daemon_keeps_the_bucket_small() {
    let bucket = Bucket::new();
    let server = Server::new();
    server.set("every", "\"1s\"");
    bucket.tuff(&server, &["remote", "s3", URL, "--auto", "--prune"]);
    server.append_config(
        "[remotes.s3.keep]\nlast = 1\nhourly = 0\ndaily = 0\nweekly = 0\nmonthly = 0",
    );
    for turn in 1..=3 {
        server.write("turn", [turn]);
        server.commit();
    }
    bucket.tuff(&server, &["push"]);
    assert_eq!(bucket.names("snapshots/").len(), 3);
    server.write(".tuff/pruned-s3", "2026-01-01T00:00:00Z\n");
    let mut daemon = bucket.command(&server, &["daemon"]).spawn().unwrap();
    let start = Instant::now();
    while bucket.names("snapshots/").len() != 1 && start.elapsed() < Duration::from_secs(20) {
        thread::sleep(Duration::from_millis(50));
    }
    let id = daemon.id().to_string();
    output(Command::new("kill").args(["-s", "TERM", &id]));
    assert!(daemon.wait().unwrap().success());
    assert_eq!(bucket.names("snapshots/").len(), 1);
    assert_eq!(server.tuff(&["log"]).lines().count(), 3);
    let marker = String::from_utf8(server.read(".tuff/pruned-s3")).unwrap();
    assert!(!marker.starts_with("2026-01-01"), "{marker}");
}

#[test]
fn wrong_buckets_fail_cleanly() {
    let bucket = Bucket::new();
    let server = Server::new();
    server.commit();
    let fails = |args: &[&str]| {
        let out = bucket.command(&server, args).output().unwrap();
        assert!(!out.status.success(), "{args:?}");
        errors(&out)
    };
    assert!(fails(&["push", URL]).contains("no repository"));
    assert!(fails(&["remote", "a", "s3://other/smp"]).contains("NoSuchBucket"));
    assert!(fails(&["remote", "a", "s3://"]).contains("no bucket"));
    assert!(fails(&["remote", "a", URL, "--endpoint", "nope"]).contains("not an address"));
    assert!(fails(&["remote", "a", "/tmp", "--region", "x"]).contains("only s3://"));
    assert!(fails(&["remote", "a", URL, "--region", "x"]).contains("SignatureDoesNotMatch"));
    assert!(fails(&["remote", "a", URL, "--profile", "x"]).contains("no keys for S3"));
    let config = fs::read_to_string(server.path(".tuff/config.toml")).unwrap();
    assert!(!config.contains("remotes"));

    let keys = server.path("keys");
    let text = "[x]\naws_access_key_id = tester\naws_secret_access_key = not/very+secret\n";
    fs::write(&keys, text).unwrap();
    let mut command = bucket.command(&server, &["remote", "a", URL, "--profile", "x"]);
    output(command.env("AWS_SHARED_CREDENTIALS_FILE", keys));
}
