mod common;

use std::fs::{self, File};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::net::UnixListener;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, SystemTime};

use common::*;

fn out_of(server: &Server, revision: &str) -> tempfile::TempDir {
    let out = tempfile::tempdir().unwrap();
    server.tuff(&["restore", revision, "--to", out.path().to_str().unwrap()]);
    out
}

#[test]
fn every_kind_of_file_comes_back() {
    let server = Server::new();
    for (name, container, scheme) in containers() {
        server.region(
            &format!("world/region/{name}"),
            &container,
            &region(scheme, 0),
        );
    }
    let nbt = tuff::gzip::wrap(&chunk(1, 1), 255).unwrap();
    server.write("world/level.dat", &nbt);
    server.write("world/playerdata/a.dat", &nbt);
    server.write("world/empty.mca", b"");
    server.write("world/region/r.9.9.mca", b"not a region at all");
    server.write("ops.json", b"[]");
    server.write("plugins/big.db", noise(3, 9 << 20));
    server.write("plugins/x/empty", b"");
    fs::create_dir_all(server.path("datapacks/none")).unwrap();
    symlink("ops.json", server.path("link.json")).unwrap();
    fs::set_permissions(server.path("ops.json"), fs::Permissions::from_mode(0o600)).unwrap();
    let old = SystemTime::UNIX_EPOCH + Duration::new(1_000_000_000, 123_456_789);
    File::open(server.path("ops.json"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    server.commit();

    let out = out_of(&server, "HEAD");
    let (before, after) = (files(&server.path("")), files(out.path()));
    assert!(before.keys().eq(after.keys()));
    for (path, data) in &before {
        let name = path.to_str().unwrap();
        if name.contains("region/r.0.") {
            let format = tuff::region::Format::of(path).unwrap();
            let (container, region) = format.decode(data).unwrap();
            let (restored, back) = format.decode(&after[path]).unwrap();
            assert!(container == restored && same(&region, &back), "{name}");
        } else {
            assert!(data == &after[path], "{name}");
        }
    }
    assert!(out.path().join("datapacks/none").is_dir());
    assert_eq!(
        fs::read_link(out.path().join("link.json"))
            .unwrap()
            .to_str(),
        Some("ops.json")
    );
    let stat = fs::metadata(out.path().join("ops.json")).unwrap();
    assert_eq!(stat.permissions().mode() & 0o777, 0o600);
    assert_eq!(stat.modified().unwrap(), old);
}

#[test]
fn an_untouched_server_makes_no_snapshot() {
    let server = Server::new();
    server.region("world/region/r.0.0.b_linear", &BLINEAR, &region(0, 0));
    server.commit();
    let size = server.repo_size();
    for args in [&["commit"][..], &["commit", "--rescan"]] {
        assert!(server.tuff(args).starts_with("nothing changed"));
    }
    assert_eq!(server.tuff(&["log"]).lines().count(), 1);
    assert_eq!(server.repo_size(), size);
}

#[test]
fn a_changed_chunk_costs_almost_nothing() {
    for (name, container, scheme) in containers() {
        let server = Server::new();
        let path = format!("world/region/{name}");
        let mut region = region(scheme, 0);
        server.region(&path, &container, &region);
        server.commit();
        let first = server.repo_size();
        for turn in 1..=10 {
            touch(&mut region, 33, scheme, turn);
            touch(&mut region, 700, scheme, turn);
            server.region(&path, &container, &region);
            server.commit();
        }
        let grown = server.repo_size() - first;
        assert!(grown < 10 * 1500, "{name}: {grown} bytes for 10 snapshots");
        for turn in 0..=10u32 {
            let out = out_of(&server, &format!("HEAD~{}", 10 - turn));
            let format = tuff::region::Format::of(name).unwrap();
            let back = format
                .decode(&fs::read(out.path().join(&path)).unwrap())
                .unwrap()
                .1;
            assert_eq!(back.chunk(33).unwrap().data, chunk(33, turn));
        }
    }
}

#[test]
fn a_new_region_format_does_not_store_the_world_again() {
    let server = Server::new();
    let region = region(0, 0);
    let mut anvil = tuff::region::Region::new();
    region
        .chunks()
        .for_each(|(index, chunk)| anvil.insert(index, 5, 2, chunk.data.to_vec()));
    server.region("world/region/r.0.0.mca", &containers()[0].1, &anvil);
    server.commit();
    let first = server.repo_size();
    fs::remove_file(server.path("world/region/r.0.0.mca")).unwrap();
    server.region("world/region/r.0.0.b_linear", &BLINEAR, &region);
    server.commit();
    let grown = server.repo_size() - first;
    assert!(grown < first / 20, "{grown} of {first} bytes");
}

#[test]
fn similar_small_files_share_their_content() {
    let server = Server::new();
    let common = noise(1, 3000);
    for player in 0..50u32 {
        let data = [&common[..], &player.to_be_bytes()].concat();
        server.write(&format!("world/stats/{player}.json"), data);
    }
    server.commit();
    assert!(server.repo_size() < 12_000, "{} bytes", server.repo_size());
    let out = out_of(&server, "HEAD");
    assert_eq!(files(out.path()), files(&server.path("")));
}

#[test]
fn an_edit_in_a_large_file_is_a_delta() {
    let server = Server::new();
    let mut data = noise(8, 20 << 20);
    server.write("plugins/core.db", &data);
    server.commit();
    let first = server.repo_size();
    data[9_000_000..9_004_096].fill(7);
    data.extend(noise(9, 5000));
    server.write("plugins/core.db", &data);
    server.commit();
    let grown = server.repo_size() - first;
    assert!(grown < 20_000, "{grown} bytes");
    let out = out_of(&server, "HEAD");
    assert!(fs::read(out.path().join("plugins/core.db")).unwrap() == data);
}

#[test]
fn excluded_and_special_files_are_left_out() {
    let server = Server::new();
    server.write("world/session.lock", b"x");
    server.write("world/region/r.0.0.b_linear.swp", b"x");
    server.write("world/region/r.0.0.b_linear.tmp", b"x");
    server.write("logs/latest.log", b"x");
    server.write("world/logs/kept", b"x");
    let _socket = UnixListener::bind(server.path("socket")).unwrap();
    server.commit();
    let out = out_of(&server, "HEAD");
    let kept: Vec<_> = files(out.path()).into_keys().collect();
    assert_eq!(kept, [std::path::Path::new("world/logs/kept")]);
}

#[test]
fn unreadable_files_keep_their_last_version() {
    let server = Server::new();
    server.write("a.txt", b"first");
    server.write("b.txt", b"first");
    server.commit();
    server.write("a.txt", b"second");
    server.write("b.txt", b"second");
    let path = server.path("a.txt");
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    if File::open(&path).is_ok() {
        return;
    }
    let output = server.command(&["commit"]).output().unwrap();
    assert_eq!(output.status.code(), Some(3));
    assert!(errors(&output).contains("a.txt: Permission denied"));
    assert!(server.tuff(&["log"]).contains("(1 unread)"));
    assert_eq!(server.tuff(&["cat", "HEAD", "a.txt"]), "first");
    assert_eq!(server.tuff(&["cat", "HEAD", "b.txt"]), "second");
}

#[test]
fn a_repo_on_another_disk_works_the_same() {
    let server = Server::untracked();
    let disk = tempfile::tempdir().unwrap();
    server.tuff(&["init", "--repo", disk.path().join("smp").to_str().unwrap()]);
    server.write("a.txt", b"hello");
    server.commit();
    assert!(server.path(".tuff").is_file());
    assert_eq!(server.tuff(&["cat", "HEAD", "a.txt"]), "hello");
}

#[test]
fn a_region_written_during_the_backup_stays_whole() {
    let server = Server::new();
    let path = server.path("world/region/r.0.0.mca");
    server.region("world/region/r.0.0.mca", &containers()[0].1, &region(3, 0));
    let stop = AtomicBool::new(false);
    thread::scope(|scope| {
        scope.spawn(|| {
            use std::os::unix::fs::FileExt;
            let file = File::options().read(true).write(true).open(&path).unwrap();
            let mut free = file.metadata().unwrap().len() / 4096;
            let mut places = [0u8; 4096];
            file.read_exact_at(&mut places, 0).unwrap();
            let mut turn = 1;
            while !stop.load(Ordering::Relaxed) {
                for index in [1usize, 2, 3] {
                    let body = chunk(index, turn);
                    let mut sector = (body.len() as u32 + 1).to_be_bytes().to_vec();
                    sector.push(3);
                    sector.extend(body);
                    file.write_all_at(&sector, free * 4096).unwrap();
                    let old = u32::from_be_bytes(places[index * 4..][..4].try_into().unwrap());
                    let place = (free as u32) << 8 | 1;
                    places[index * 4..][..4].copy_from_slice(&place.to_be_bytes());
                    file.write_all_at(&places, 0).unwrap();
                    free = u64::from(old >> 8);
                }
                turn += 1;
                thread::sleep(Duration::from_millis(15));
            }
        });
        for _ in 0..8 {
            server.commit();
        }
        stop.store(true, Ordering::Relaxed);
    });
    for revision in ["HEAD", "HEAD~1", "HEAD~2", "HEAD~3"] {
        let out = out_of(&server, revision);
        let data = fs::read(out.path().join("world/region/r.0.0.mca")).unwrap();
        let back = tuff::region::Format::Anvil.decode(&data).unwrap().1;
        for (index, found) in back.chunks() {
            let turn = u32::from_be_bytes(found.data[10..14].try_into().unwrap());
            assert!(found.data == chunk(index, turn), "chunk {index}");
        }
    }
}

#[test]
fn log_and_tags() {
    let server = Server::new();
    assert_eq!(server.tuff(&["log"]), "");
    assert!(
        server
            .fails(&["cat", "HEAD", "a"])
            .contains("no snapshots yet")
    );
    server.write("a", b"1");
    server.tuff(&["commit", "-m", "before the event", "-t", "event"]);
    server.write("a", b"22");
    let second = server.commit();
    let log = server.tuff(&["log"]);
    assert!(log.lines().next().unwrap().starts_with(&second));
    assert!(log.contains("[event] before the event"));
    assert_eq!(server.tuff(&["log", "-n", "1"]).lines().count(), 1);
    assert_eq!(server.tuff(&["cat", "event", "a"]), "1");
    assert!(server.fails(&["tag", "event"]).contains("exists"));
    server.tuff(&["tag", "-d", "event"]);
    server.tuff(&["tag", "event"]);
    assert_eq!(server.tuff(&["cat", "event", "a"]), "22");
    assert!(server.fails(&["tag", "a/b"]).contains("cannot be a tag"));
}
