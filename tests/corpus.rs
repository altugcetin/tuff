use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;

use tuff::region::group::{self, SLOTS};
use tuff::region::{Format, Region};

fn regions(dir: &Path, found: &mut Vec<PathBuf>) {
    for entry in fs::read_dir(dir).unwrap().map(Result::unwrap) {
        let path = entry.path();
        if entry.file_type().unwrap().is_dir() {
            regions(&path, found);
        } else if Format::of(&path).is_some() && entry.metadata().unwrap().len() > 0 {
            found.push(path);
        }
    }
}

fn same(a: &Region, b: &Region) -> bool {
    a.chunks().eq(b.chunks())
}

#[test]
#[ignore = "set TUFF_CORPUS to a folder with worlds"]
fn real_regions_round_trip() {
    let mut found = Vec::new();
    for dir in std::env::var("TUFF_CORPUS").unwrap().split(':') {
        regions(Path::new(dir), &mut found);
    }
    let next = AtomicUsize::new(0);
    let chunks = AtomicUsize::new(0);
    thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| {
                while let Some(path) = found.get(next.fetch_add(1, Ordering::Relaxed)) {
                    let data = fs::read(path).unwrap();
                    let format = Format::of(path).unwrap();
                    let (container, region) = format
                        .decode(&data)
                        .unwrap_or_else(|error| panic!("{}: {error:#}", path.display()));
                    let mut grouped = Region::sized(region.len());
                    for index in 0..region.len() / SLOTS {
                        if let Some(raw) = group::pack(&region, index) {
                            group::unpack(Arc::new(raw), index, &mut grouped).unwrap();
                        }
                    }
                    assert!(same(&region, &grouped), "{}", path.display());
                    let file = container.encode(&grouped).unwrap();
                    let (again, back) = format.decode(&file).unwrap();
                    assert_eq!(container, again);
                    assert!(same(&region, &back), "{}", path.display());
                    chunks.fetch_add(region.chunks().count(), Ordering::Relaxed);
                }
            });
        }
    });
    println!("{} regions, {} chunks", found.len(), chunks.into_inner());
    assert!(!found.is_empty());
}
