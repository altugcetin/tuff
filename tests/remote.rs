mod common;

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use common::*;

const PATH: &str = "world/region/r.0.0.b_linear";

const CUTTER: &str = "import os, sys
left = int(sys.argv[1])
while left and (data := os.read(0, min(left, 65536))):
    left -= len(data)
    while data:
        data = data[os.write(1, data):]
";

struct Host {
    dir: tempfile::TempDir,
}

impl Host {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let bin = Path::new(env!("CARGO_BIN_EXE_tuff")).parent().unwrap();
        let script = format!(
            "#!/bin/sh\n\
             echo \"$@\" >> {0}/log\n\
             for last; do :; done\n\
             PATH={1}:$PATH\n\
             cd {0}\n\
             if [ -n \"$CUT\" ]; then python3 -c \"$CUTTER\" $CUT | sh -c \"$last\"; else exec sh -c \"$last\"; fi\n",
            dir.path().display(),
            bin.display()
        );
        let path = dir.path().join("ssh");
        fs::write(&path, script).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
        Self { dir }
    }

    fn command(&self, server: &Server, args: &[&str]) -> Command {
        let mut command = server.command(args);
        command.env("TUFF_SSH", self.dir.path().join("ssh"));
        command
    }

    fn tuff(&self, server: &Server, args: &[&str]) -> String {
        output(&mut self.command(server, args))
    }

    fn repo(&self) -> PathBuf {
        self.dir.path().join("smp")
    }

    fn bare(&self, args: &[&str]) -> String {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
        output(command.arg("-C").arg(self.repo()).args(args))
    }

    fn verify(&self) {
        assert!(self.bare(&["verify", "--data"]).contains(" 0 problems"));
    }

    fn at(&self) -> Server {
        let link = Server::untracked();
        fs::write(link.path(".tuff"), format!("repo = {:?}\n", self.repo())).unwrap();
        link
    }
}

fn grow(server: &Server, turn: u32) -> String {
    let mut region = if server.path(PATH).exists() {
        server.load(PATH)
    } else {
        region(0, 0)
    };
    touch(&mut region, turn as usize * 7 % 1024, 0, turn);
    touch(&mut region, turn as usize * 311 % 1024, 0, turn);
    server.region(PATH, &BLINEAR, &region);
    server.write("world/level.dat", turn.to_be_bytes());
    server.commit()
}

fn same_state(a: &Server, b: &Server, revision: &str) {
    let out = tempfile::tempdir().unwrap();
    let [left, right] = [out.path().join("a"), out.path().join("b")];
    a.tuff(&["restore", revision, "--to", left.to_str().unwrap()]);
    b.tuff(&["restore", revision, "--to", right.to_str().unwrap()]);
    assert!(files(&left) == files(&right), "{revision} differs");
}

#[test]
fn a_remote_gets_and_gives_everything() {
    let (server, remote) = (Server::new(), Host::new());
    for turn in 1..=5 {
        grow(&server, turn);
    }
    server.tuff(&["tag", "event", "HEAD~2"]);
    remote.tuff(&server, &["remote", "offsite", "me@box:smp"]);
    assert!(server.tuff(&["remote"]).contains("offsite  me@box:smp"));
    let out = remote.tuff(&server, &["push"]);
    assert!(out.starts_with("pushed 5 snapshots"), "{out}");
    assert_eq!(remote.tuff(&server, &["push"]), "nothing new\n");
    remote.verify();
    let log = fs::read_to_string(remote.dir.path().join("log")).unwrap();
    assert!(log.contains("-- me@box tuff serve -- 'smp'"), "{log}");

    grow(&server, 6);
    let before = size(&remote.repo());
    remote.tuff(&server, &["push", "offsite"]);
    let grown = size(&remote.repo()) - before;
    assert!(grown < 4000, "{grown} bytes for two chunks");

    let copy = Server::untracked();
    remote.tuff(&copy, &["clone", "me@box:smp", "new"]);
    assert_eq!(files(&copy.path("new")), files(&server.path("")));
    let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
    let log = output(command.arg("-C").arg(copy.path("new")).arg("log"));
    assert_eq!(log, server.tuff(&["log"]));
    assert!(log.contains("[event]"));
}

fn size(repo: &Path) -> u64 {
    files(&repo.join("packs"))
        .values()
        .map(|data| data.len() as u64)
        .sum()
}

#[test]
fn both_sides_clean_up_on_their_own() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    let mut ids: Vec<String> = Vec::new();
    for turn in 1..=24 {
        ids.push(grow(&server, turn));
        if turn % 3 == 0 {
            remote.tuff(&server, &["push"]);
        }
        if turn % 6 == 0 {
            let far = remote.at();
            let old = ids.len() - 5;
            far.tuff(&["forget", &ids[old], &ids[old + 2]]);
            far.tuff(&["gc", "--full"]);
            remote.verify();
        }
        if turn % 8 == 0 {
            let gone = ids.remove(ids.len() - 4);
            server.tuff(&["forget", &gone]);
            server.tuff(&["gc", "--full"]);
        }
    }
    remote.tuff(&server, &["push", "--all"]);
    remote.verify();
    for id in &ids {
        same_state(&server, &remote.at(), id);
    }
}

#[test]
fn deleted_snapshots_stay_deleted_on_the_remote() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    let first = grow(&server, 1);
    grow(&server, 2);
    remote.tuff(&server, &["push"]);
    remote.at().tuff(&["forget", &first]);
    assert_eq!(remote.tuff(&server, &["push"]), "nothing new\n");
    assert!(
        remote
            .tuff(&server, &["push", "--all"])
            .starts_with("pushed 1 snapshots")
    );
}

#[test]
fn a_cut_push_goes_on_later() {
    let (server, remote) = (Server::new(), Host::new());
    server.write("plugins/x.db", noise(1, 3_000_000));
    for turn in 1..=3 {
        grow(&server, turn);
    }
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    for cut in ["1", "3", "100", "20000", "1500000", "3000000"] {
        let mut command = remote.command(&server, &["push"]);
        let out = command
            .env("CUT", cut)
            .env("CUTTER", CUTTER)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "cut at {cut}");
        remote.verify();
        assert_eq!(remote.at().tuff(&["log"]), "");
    }
    let kept = size(&remote.repo());
    assert!(kept > 1_000_000, "{kept} bytes were kept");
    remote.tuff(&server, &["push"]);
    remote.verify();
    assert!(size(&remote.repo()) < server.repo_size() * 11 / 10);
    same_state(&server, &remote.at(), "HEAD");
}

#[test]
fn a_damaged_repository_does_not_spread() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    server.write("plugins/x.db", noise(1, 400_000));
    grow(&server, 1);
    let packs = server.path(".tuff/packs");
    let name = files(&packs).into_keys().next().unwrap();
    let mut data = fs::read(packs.join(&name)).unwrap();
    let healthy = data.clone();
    data[3000] ^= 1;
    fs::write(packs.join(&name), data).unwrap();
    let out = remote.command(&server, &["push"]).output().unwrap();
    assert!(!out.status.success());
    assert!(errors(&out).contains("arrived damaged"), "{}", errors(&out));
    remote.verify();
    fs::write(packs.join(&name), healthy).unwrap();
    remote.tuff(&server, &["push"]);
    remote.verify();
}

#[test]
fn a_push_fills_the_holes_of_the_remote() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    server.write("plugins/x.db", noise(1, 400_000));
    grow(&server, 1);
    remote.tuff(&server, &["push"]);
    let packs = remote.repo().join("packs");
    for name in files(&packs).into_keys() {
        fs::remove_file(packs.join(name)).unwrap();
    }
    grow(&server, 2);
    assert!(
        remote
            .tuff(&server, &["push"])
            .starts_with("pushed 1 snapshots")
    );
    same_state(&server, &remote.at(), "HEAD");
}

#[test]
fn pull_brings_snapshots_and_tags() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    grow(&server, 1);
    server.tuff(&["tag", "one"]);
    remote.tuff(&server, &["push"]);
    let copy = Server::untracked();
    remote.tuff(&copy, &["init"]);
    remote.tuff(&copy, &["pull", "box:smp"]);
    grow(&server, 2);
    server.tuff(&["tag", "-d", "one"]);
    server.tuff(&["tag", "one"]);
    server.tuff(&["tag", "two"]);
    let push = remote.command(&server, &["push"]).output().unwrap();
    assert!(errors(&push).contains("tag one is another snapshot"));
    let out = remote.tuff(&copy, &["pull", "box:smp"]);
    assert!(out.starts_with("pulled 1 snapshots"), "{out}");
    assert_eq!(copy.tuff(&["tag"]).lines().count(), 2);
    same_state(&server, &copy, "two");
    assert!(copy.tuff(&["verify", "--data"]).contains(" 0 problems"));
}

#[test]
fn a_bare_repository_takes_care_of_itself() {
    let (server, remote) = (Server::new(), Host::new());
    remote.tuff(&server, &["remote", "offsite", "box:smp"]);
    for turn in 1..=4 {
        grow(&server, turn);
    }
    remote.tuff(&server, &["push"]);
    let config = remote.repo().join("config.toml");
    let text = fs::read_to_string(&config).unwrap();
    let start = text.split_once("[keep]").unwrap().0;
    let keep = "[keep]\nlast = 2\nhourly = 0\ndaily = 0\nweekly = 0\nmonthly = 0\n";
    fs::write(&config, format!("{start}{keep}")).unwrap();
    assert!(
        remote
            .bare(&["prune"])
            .contains("deleted 2 snapshots, 2 left")
    );
    assert_eq!(remote.bare(&["log"]).lines().count(), 2);
    assert_eq!(
        remote.bare(&["cat", "HEAD", "world/level.dat"]),
        "\0\0\0\u{4}"
    );

    let out = tempfile::tempdir().unwrap();
    remote.bare(&["restore", "HEAD", "--to", out.path().to_str().unwrap()]);
    assert_eq!(files(out.path()), files(&server.path("")));
    for args in [
        &["commit"][..],
        &["status"],
        &["daemon"],
        &["restore", "HEAD"],
        &["init"],
    ] {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
        let out = command
            .arg("-C")
            .arg(remote.repo())
            .args(args)
            .output()
            .unwrap();
        assert!(
            !out.status.success() && errors(&out).contains("repository"),
            "{args:?}"
        );
    }
}

#[test]
fn wrong_remotes_fail_cleanly() {
    let (server, remote) = (Server::new(), Host::new());
    grow(&server, 1);
    let missing = remote.dir.path().join("nothing");
    let url = missing.to_str().unwrap();
    assert!(
        server
            .fails(&["push", url])
            .contains("not a tuff repository")
    );
    assert!(!missing.exists());
    assert!(server.fails(&["push"]).contains("say which remote"));
    assert!(server.fails(&["push", "nope"]).contains("no remote nope"));
    let mut command = server.command(&["push", "box:smp"]);
    let out = command.env("TUFF_SSH", "false").output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    server.tuff(&["remote", "disk", url]);
    assert!(
        server
            .fails(&["remote", "disk", url])
            .contains("exists already")
    );
    assert!(server.tuff(&["push"]).starts_with("pushed 1 snapshots"));
}

#[test]
fn a_reader_cannot_write() {
    let server = Server::new();
    grow(&server, 1);
    let send = |frames: &[&[u8]]| {
        let mut child = server
            .command(&["serve", ".tuff"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        for frame in frames {
            let _ = input.write_all(&(frame.len() as u32).to_le_bytes());
            let _ = input.write_all(frame);
        }
        drop(input);
        child.wait_with_output().unwrap()
    };
    let hello = b"\x00\x02\x00";
    assert!(send(&[hello]).status.success());
    let tag = [&[10u8][..], &[7; 32], b"evil"].concat();
    let out = send(&[hello, &tag]);
    assert!(errors(&out).contains("not allowed"), "{}", errors(&out));
    assert!(!send(&[b"\x00\x01\x00"]).status.success());
    assert!(!send(&[b"GET / HTTP/1.1"]).status.success());
    assert_eq!(server.tuff(&["tag"]), "");
}
