mod common;

use std::fs::{self, File};
use std::process::{Command, Stdio};

use common::*;

const PATH: &str = "world/region/r.0.0.b_linear";

#[test]
fn a_restore_brings_the_exact_state_back() {
    let server = Server::new();
    server.region(PATH, &BLINEAR, &region(0, 0));
    server.write("world/level.dat", b"old");
    server.write("world/data/raids.dat", b"raids");
    server.write("ops.json", b"[]");
    server.commit();
    let before = files(&server.path(""));

    server.region("world/region/r.5.5.b_linear", &BLINEAR, &region(0, 1));
    server.region(PATH, &BLINEAR, &region(0, 2));
    server.write("world/level.dat", b"new");
    server.write("world/session.lock", b"lock");
    server.write("world/new/deep/file", b"new");
    fs::remove_dir_all(server.path("world/data")).unwrap();
    fs::remove_file(server.path("ops.json")).unwrap();
    fs::create_dir(server.path("ops.json")).unwrap();
    server.write("ops.json/x", b"x");

    let out = server.tuff(&["restore", "HEAD"]);
    assert!(out.contains("saved the current state"));
    assert!(server.path("world/session.lock").exists());
    fs::remove_file(server.path("world/session.lock")).unwrap();
    assert!(!server.path("world/new").exists());
    assert_eq!(files(&server.path("")), before);

    server.tuff(&["restore", "HEAD"]);
    assert_eq!(server.read("world/level.dat"), b"new");
    assert_eq!(server.read("ops.json/x"), b"x");
}

#[test]
fn only_the_given_path_is_touched() {
    let server = Server::new();
    for path in ["world/a", "world/b", "world_nether/a"] {
        server.write(path, b"1");
    }
    server.commit();
    for path in ["world/a", "world/b", "world_nether/a", "world/c"] {
        server.write(path, b"22");
    }
    server.tuff(&["restore", "HEAD", "world/a"]);
    let read = |path| server.read(path);
    assert_eq!(
        (read("world/a"), read("world/b")),
        (b"1".into(), b"22".into())
    );
    server.tuff(&["restore", "HEAD~1", "world"]);
    assert_eq!(
        (read("world/b"), read("world_nether/a")),
        (b"1".into(), b"22".into())
    );
    assert!(!server.path("world/c").exists());

    assert!(
        server
            .fails(&["restore", "HEAD", "../x"])
            .contains("outside")
    );
    assert!(
        server
            .fails(&["restore", "HEAD", "/etc"])
            .contains("outside")
    );
    assert!(
        server
            .fails(&["restore", "HEAD", "nothing"])
            .contains("no nothing in")
    );
}

#[test]
fn a_running_server_is_not_overwritten() {
    let server = Server::new();
    server.write("world/level.dat", b"1");
    server.write("world/session.lock", b"x");
    server.commit();
    server.write("world/level.dat", b"22");
    let script = "import fcntl,sys\n\
                  f=open(sys.argv[1],'r+')\n\
                  fcntl.lockf(f,fcntl.LOCK_EX|fcntl.LOCK_NB)\n\
                  print('held',flush=True)\n\
                  sys.stdin.read()";
    let mut holder = Command::new("python3")
        .args(["-c", script])
        .arg(server.path("world/session.lock"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut line = String::new();
    let mut stdout = std::io::BufReader::new(holder.stdout.take().unwrap());
    std::io::BufRead::read_line(&mut stdout, &mut line).unwrap();
    for args in [
        &["restore", "HEAD"][..],
        &["restore", "HEAD", "world/level.dat"],
    ] {
        assert!(server.fails(args).contains("stop the server first"));
    }
    assert_eq!(server.read("world/level.dat"), b"22");
    drop(holder.stdin.take());
    holder.wait().unwrap();
    server.tuff(&["restore", "HEAD"]);
    assert_eq!(server.read("world/level.dat"), b"1");
}

#[test]
fn single_chunks_can_be_rolled_back() {
    for (name, container, scheme) in containers() {
        let server = Server::new();
        let z: i32 = name.split('.').nth(2).unwrap().parse().unwrap();
        let path = format!("world/region/{name}");
        let old = region(scheme, 0);
        server.region(&path, &container, &old);
        server.commit();
        let mut new = region(scheme, 0);
        for index in [1, 2, 33, 34, 500] {
            touch(&mut new, index, scheme, 9);
        }
        touch(&mut new, 0, scheme, 9);
        new.remove(3);
        server.region(&path, &container, &new);
        server.write("world/level.dat", b"later");

        let area = format!("0,{}..3,{}", z * 32, z * 32);
        let out = server.tuff(&["restore", "HEAD", "world", "--chunks", &area]);
        assert!(out.contains("restored 4 chunks"), "{out}");
        let back = server.load(&path);
        for index in 0..1024 {
            let wanted = if index < 4 { &old } else { &new };
            assert!(
                back.chunk(index) == wanted.chunk(index),
                "{name} chunk {index}"
            );
        }
        assert_eq!(server.read("world/level.dat"), b"later");
    }
}

#[test]
fn chunks_come_back_by_block_position_in_missing_regions() {
    let server = Server::new();
    let path = "world/region/r.-1.-1.b_linear";
    let old = region(0, 0);
    server.region(path, &BLINEAR, &old);
    server.commit();
    fs::remove_file(server.path(path)).unwrap();
    server.region("world/region/r.0.0.b_linear", &BLINEAR, &old);
    server.tuff(&["restore", "HEAD", "--blocks", "-32,-16..31,15"]);
    let back = server.load(path);
    let found: Vec<_> = back.chunks().map(|(index, _)| index).collect();
    assert_eq!(found, [1022, 1023]);
    let now = server.load("world/region/r.0.0.b_linear");
    assert!(now.chunk(1).is_none() && now.chunk(2).is_some());
}

#[test]
fn a_target_folder_must_be_empty() {
    let server = Server::new();
    server.write("a", b"1");
    server.commit();
    let out = tempfile::tempdir().unwrap();
    File::create(out.path().join("x")).unwrap();
    let to = out.path().to_str().unwrap();
    assert!(
        server
            .fails(&["restore", "HEAD", "--to", to])
            .contains("is not empty")
    );
    let below = out.path().join("new/folder");
    server.tuff(&["restore", "HEAD", "a", "--to", below.to_str().unwrap()]);
    assert_eq!(fs::read(below.join("a")).unwrap(), b"1");
}

#[test]
fn status_and_diff_count_chunks() {
    let server = Server::new();
    let mut region = region(0, 0);
    server.region(PATH, &BLINEAR, &region);
    server.write("world/gone", b"1");
    server.write("world/same", b"1");
    server.commit();
    assert!(server.tuff(&["status"]).starts_with("nothing changed"));

    touch(&mut region, 33, 0, 1);
    touch(&mut region, 5, 0, 1);
    server.region(PATH, &BLINEAR, &region);
    fs::remove_file(server.path("world/gone")).unwrap();
    server.write("world/new", b"1");
    let size = server.repo_size();
    let expected = "D world/gone\nA world/new\nM world/region/r.0.0.b_linear (2 chunks)\n";
    assert_eq!(server.tuff(&["status"]), expected);
    assert_eq!(server.repo_size(), size);
    server.commit();
    assert_eq!(server.tuff(&["diff", "HEAD~1"]), expected);
    let listed = server.tuff(&["diff", "HEAD~1", "HEAD", "--chunks"]);
    assert!(listed.ends_with("(2 chunks)\n    5 0\n    1 1\n"));
    let back = server.tuff(&["diff", "HEAD", "HEAD~1"]);
    assert!(back.starts_with("A world/gone\nD world/new\n"));
}

#[test]
fn ls_and_cat_read_a_snapshot() {
    let server = Server::new();
    server.region(PATH, &BLINEAR, &region(0, 0));
    server.write("ops.json", b"[]");
    server.commit();
    let list = server.tuff(&["ls", "HEAD"]);
    assert!(list.contains("ops.json\n") && list.contains("world/\n"));
    assert!(
        server
            .tuff(&["ls", "HEAD", "world/region"])
            .contains("r.0.0.b_linear")
    );
    assert_eq!(server.tuff(&["cat", "HEAD", "ops.json"]), "[]");
    let region = server
        .command(&["cat", "HEAD", PATH])
        .output()
        .unwrap()
        .stdout;
    assert_eq!(region, server.read(PATH));
    assert!(
        server
            .fails(&["cat", "HEAD", "world"])
            .contains("not a file")
    );
    assert!(
        server
            .fails(&["cat", "HEAD", "nope"])
            .contains("no nope in HEAD")
    );
}
