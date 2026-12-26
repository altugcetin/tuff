mod common;

use common::{Server, chunk, same};
use tuff::region::{Container, Format, Region};

const CASES: [(&str, usize, u8); 6] = [
    ("world/region/r.0.0.b_linear", 1024, 0),
    ("world/region/r.0.0.o_linear", 1024, 0),
    ("world/region/r.0.0.pump", 1024, 0),
    ("world/sectors/0.0.sf", 3072, 5),
    ("world/region2d/0.0.2dr", 1024, 1),
    ("world/region3d/0.2.0.3dr", 4096, 1),
];

fn container(name: &str) -> Container {
    match name.rsplit_once('.').unwrap().1 {
        "b_linear" => Container::BLinearV2 {
            level: 1,
            newest: 9,
        },
        "o_linear" => Container::BLinear { level: 1 },
        "pump" => Container::Pump { position: [0; 8] },
        "sf" => Container::Sector,
        _ => Container::Cubic,
    }
}

fn world(len: usize, scheme: u8, turn: u32) -> Region {
    let mut region = Region::sized(len);
    for index in (0..len).filter(|index| index % 5 != 0) {
        region.insert(index, 0, scheme, chunk(index, turn));
    }
    region
}

#[test]
fn files_written_by_the_servers_are_read() {
    let files: [(&str, &[u8], usize); 5] = [
        ("old.b_linear", include_bytes!("data/old.b_linear"), 14),
        ("paper.sf", include_bytes!("data/paper.sf"), 16),
        ("pumpkin.pump", include_bytes!("data/pumpkin.pump"), 8),
        ("columns.2dr", include_bytes!("data/columns.2dr"), 10),
        ("cubes.3dr", include_bytes!("data/cubes.3dr"), 20),
    ];
    for (name, data, count) in files {
        let format = Format::of(name).unwrap();
        let (container, region) = format.decode(data).unwrap();
        assert_eq!(region.chunks().count(), count, "{name}");
        let file = container.encode(&region).unwrap();
        let (again, back) = format.decode(&file).unwrap();
        assert_eq!(container, again);
        assert!(same(&region, &back), "{name}");
    }
}

#[test]
fn every_format_is_saved_by_chunk() {
    let server = Server::new();
    for (path, len, scheme) in CASES {
        server.region(path, &container(path), &world(len, scheme, 0));
    }
    let first = server.commit();
    let small = server.repo_size();

    let mut edited = Vec::new();
    for (path, len, scheme) in CASES {
        let mut region = world(len, scheme, 0);
        region.insert(33, 0, scheme, chunk(33, 1));
        region.remove(len - 3);
        server.region(path, &container(path), &region);
        edited.push(region);
    }
    let status = server.tuff(&["status"]);
    for (path, _, _) in CASES {
        assert!(status.contains(&format!("M {path} (2 chunks)")), "{status}");
    }
    let output = server.command(&["commit"]).output().unwrap();
    assert!(output.stderr.is_empty(), "{}", common::errors(&output));
    let grown = server.repo_size() - small;
    assert!(grown < small / 10, "{grown} after {small}");

    server.tuff(&["restore", &first]);
    for (path, len, scheme) in CASES {
        assert!(same(&server.load(path), &world(len, scheme, 0)), "{path}");
    }
    server.tuff(&["restore", "HEAD"]);
    for ((path, _, _), region) in CASES.iter().zip(&edited) {
        assert!(same(&server.load(path), region), "{path}");
    }
    assert_eq!(server.tuff(&["verify", "--data"]).lines().count(), 1);
}

#[test]
fn single_chunks_come_back_in_every_format() {
    let server = Server::new();
    for (path, len, scheme) in CASES {
        server.region(path, &container(path), &world(len, scheme, 0));
    }
    server.commit();
    for (path, len, scheme) in CASES {
        server.region(path, &container(path), &world(len, scheme, 7));
    }
    let out = server.tuff(&["restore", "HEAD", "--chunks", "1,1"]);
    assert!(out.contains("restored 20 chunks"), "{out}");
    for (path, len, scheme) in CASES {
        let (old, new) = (world(len, scheme, 0), world(len, scheme, 7));
        let back = server.load(path);
        for index in 0..len {
            let inside = match path.rsplit_once('.').unwrap().1 {
                "2dr" => index == 33,
                "3dr" => index / 256 == 1 && index % 16 == 1,
                _ => index % 1024 == 33,
            };
            let expected = if inside { &old } else { &new };
            assert!(back.chunk(index) == expected.chunk(index), "{path} {index}");
        }
    }
}

#[test]
fn large_chunks_outside_the_region_come_back_too() {
    let server = Server::new();
    let mut region = Region::sized(1024);
    region.insert(65, 0, 0x80, Vec::new());
    server.region("world/sectors/0.0.sf", &Container::Sector, &region);
    server.write("world/sectors/1.2-0.sfe", "old");
    server.write("world/sectors/2.2-0.sfe", "old");
    server.write("world/region3d/0.0.0.3dr.ext/258", "old");
    server.commit();
    server.write("world/sectors/1.2-0.sfe", "new");
    server.write("world/sectors/2.2-0.sfe", "new");
    server.write("world/region3d/0.0.0.3dr.ext/258", "new");
    server.tuff(&["restore", "HEAD", "--blocks", "16,32"]);
    assert_eq!(server.read("world/sectors/1.2-0.sfe"), b"old");
    assert_eq!(server.read("world/sectors/2.2-0.sfe"), b"new");
    assert_eq!(server.read("world/region3d/0.0.0.3dr.ext/258"), b"old");
}
