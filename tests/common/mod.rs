#![allow(dead_code)]

pub mod bucket;

use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use tempfile::TempDir;
use tuff::region::{Container, Format, Region};

pub struct Server {
    dir: TempDir,
}

pub fn output(command: &mut Command) -> String {
    let output = command.output().unwrap();
    let text = String::from_utf8(output.stdout.clone()).unwrap();
    assert!(output.status.success(), "{text}{}", errors(&output));
    text
}

pub fn errors(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

impl Server {
    pub fn new() -> Self {
        let server = Self::untracked();
        server.tuff(&["init"]);
        server
    }

    pub fn untracked() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
        }
    }

    pub fn path(&self, path: &str) -> PathBuf {
        self.dir.path().join(path)
    }

    pub fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_tuff"));
        command.arg("-C").arg(self.dir.path()).args(args);
        command
    }

    pub fn tuff(&self, args: &[&str]) -> String {
        output(&mut self.command(args))
    }

    pub fn fails(&self, args: &[&str]) -> String {
        let output = self.command(args).output().unwrap();
        assert!(!output.status.success(), "{args:?} should fail");
        errors(&output)
    }

    pub fn commit(&self) -> String {
        let out = self.tuff(&["commit"]);
        out.split_whitespace().next().unwrap().to_owned()
    }

    pub fn write(&self, path: &str, data: impl AsRef<[u8]>) {
        let path = self.path(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }

    pub fn read(&self, path: &str) -> Vec<u8> {
        fs::read(self.path(path)).unwrap()
    }

    pub fn region(&self, path: &str, container: &Container, region: &Region) {
        self.write(path, container.encode(region).unwrap());
    }

    pub fn load(&self, path: &str) -> Region {
        let format = Format::of(path).unwrap();
        format.decode(&self.read(path)).unwrap().1
    }

    pub fn set(&self, key: &str, value: &str) {
        let path = self.path(".tuff/config.toml");
        let text = fs::read_to_string(&path).unwrap();
        let lines = text.lines().map(|line| match line.split_once(" = ") {
            Some((name, _)) if name == key => format!("{key} = {value}"),
            _ => line.to_owned(),
        });
        fs::write(&path, lines.collect::<Vec<_>>().join("\n")).unwrap();
    }

    pub fn append_config(&self, text: &str) {
        let path = self.path(".tuff/config.toml");
        let old = fs::read_to_string(&path).unwrap();
        fs::write(&path, old + "\n" + text).unwrap();
    }

    pub fn repo_size(&self) -> u64 {
        files(&self.path(".tuff/packs"))
            .values()
            .map(|data| data.len() as u64)
            .sum()
    }
}

pub fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut left = vec![dir.to_owned()];
    while let Some(dir) = left.pop() {
        for file in fs::read_dir(dir).unwrap().map(Result::unwrap) {
            let path = file.path();
            if file.file_name() == ".tuff" {
                continue;
            }
            if path.is_dir() {
                left.push(path);
            } else {
                let data = fs::read(&path).unwrap();
                found.insert(path, data);
            }
        }
    }
    let strip = |(path, data): (PathBuf, _)| (path.strip_prefix(dir).unwrap().to_owned(), data);
    found.into_iter().map(strip).collect()
}

pub fn noise(seed: u64, len: usize) -> Vec<u8> {
    let mut state = seed;
    std::iter::repeat_with(|| {
        state = state
            .wrapping_mul(0x5851_f42d_4c95_7f2d)
            .wrapping_add(0x1405_7b7e_f767_814f);
        (state >> 56) as u8
    })
    .take(len)
    .collect()
}

pub fn chunk(index: usize, turn: u32) -> Vec<u8> {
    let mut out = b"\x0a\x00\x00\x03\x00\x04turn".to_vec();
    out.extend(turn.to_be_bytes());
    out.extend(b"\x07\x00\x06blocks");
    let blocks = noise(index as u64 + 1, 600).repeat(3);
    out.extend((blocks.len() as u32).to_be_bytes());
    out.extend(blocks);
    out.push(0);
    out
}

pub fn region(scheme: u8, turn: u32) -> Region {
    let mut region = Region::new();
    for index in (0..1024).filter(|index| index % 5 != 0) {
        region.insert(index, 1_700_000_000, scheme, chunk(index, turn));
    }
    region
}

pub fn touch(region: &mut Region, index: usize, scheme: u8, turn: u32) {
    region.insert(
        index,
        1_700_000_000 + u64::from(turn),
        scheme,
        chunk(index, turn),
    );
}

pub fn same(a: &Region, b: &Region) -> bool {
    a.chunks().eq(b.chunks())
}

pub const BLINEAR: Container = Container::BLinear { level: 1 };

pub fn containers() -> [(&'static str, Container, u8); 5] {
    let linear = Container::LinearV2 {
        level: 1,
        newest: 5,
        grid: 8,
        position: [0; 8],
        features: Vec::new(),
    };
    let old = Container::LinearV1 {
        version: 2,
        level: 1,
        newest: 5,
    };
    [
        ("r.0.0.mca", Container::Anvil, 2),
        ("r.0.1.mca", Container::Anvil, 4),
        ("r.0.2.linear", linear, 0),
        ("r.0.3.linear", old, 0),
        ("r.0.4.b_linear", BLINEAR, 0),
    ]
}
