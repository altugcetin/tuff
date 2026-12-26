use anyhow::Result;
use jiff::tz::TimeZone;

use crate::config::Keep;
use crate::id::{Id, IdSet};
use crate::repo::{Repo, Snapshots, shards};
use crate::snapshot::Snapshot;

pub fn run(repo: &Repo) -> Result<usize> {
    let keep = &repo.config.keep;
    let expired = expired(&repo.snapshots()?, &repo.tags()?, keep, &TimeZone::system());
    for id in &expired {
        repo.forget(id)?;
    }
    Ok(expired.len())
}

pub fn expired(
    snapshots: &Snapshots,
    tags: &[(String, Id)],
    keep: &Keep,
    zone: &TimeZone,
) -> Vec<Id> {
    let mut kept: IdSet = tags.iter().map(|(_, id)| *id).collect();
    for shard in shards(snapshots) {
        let line = snapshots.iter().rev();
        let line = line.filter(|(_, snapshot)| snapshot.shard.as_deref() == shard);
        choose(line, keep, zone, &mut kept);
    }
    let ids = snapshots.iter().map(|(id, _)| *id);
    ids.filter(|id| !kept.contains(id)).collect()
}

fn choose<'a>(
    line: impl Iterator<Item = &'a (Id, Snapshot)> + Clone,
    keep: &Keep,
    zone: &TimeZone,
    kept: &mut IdSet,
) {
    kept.extend(line.clone().take(keep.last.max(1)).map(|(id, _)| *id));
    let rules = [
        (keep.hourly, "%Y-%m-%d %H %z"),
        (keep.daily, "%Y-%m-%d"),
        (keep.weekly, "%G-%V"),
        (keep.monthly, "%Y-%m"),
        (keep.yearly, "%Y"),
    ];
    for (count, format) in rules {
        let mut seen = 0;
        let mut last = String::new();
        for (id, snapshot) in line.clone() {
            let time = snapshot.time.to_zoned(zone.clone());
            let period = time.strftime(format).to_string();
            if period == last {
                continue;
            }
            if seen == count {
                break;
            }
            seen += 1;
            last = period;
            kept.insert(*id);
        }
    }
}

#[cfg(test)]
mod tests {
    use jiff::{SignedDuration, Timestamp};

    use super::*;

    fn every(minutes: i64, count: i64) -> Snapshots {
        let end: Timestamp = "2026-12-26T12:30:00Z".parse().unwrap();
        (0..count)
            .rev()
            .map(|back| {
                let time = end - SignedDuration::from_mins(back * minutes);
                let snapshot = Snapshot {
                    tree: Id::of(b""),
                    parent: None,
                    time,
                    shard: None,
                    host: String::new(),
                    message: String::new(),
                    files: 0,
                    size: 0,
                    added: 0,
                    unread: Vec::new(),
                    share: None,
                };
                (Id::of(time.to_string().as_bytes()), snapshot)
            })
            .collect()
    }

    fn kept(snapshots: &Snapshots, tags: &[(String, Id)], keep: &Keep) -> Vec<String> {
        let expired = expired(snapshots, tags, keep, &TimeZone::UTC);
        let left = snapshots.iter().filter(|(id, _)| !expired.contains(id));
        left.map(|(_, snapshot)| snapshot.time.strftime("%m-%d %H:%M").to_string())
            .collect()
    }

    const NONE: Keep = Keep {
        last: 0,
        hourly: 0,
        daily: 0,
        weekly: 0,
        monthly: 0,
        yearly: 0,
    };

    #[test]
    fn the_newest_snapshot_always_stays() {
        assert_eq!(kept(&every(10, 50), &[], &NONE), ["12-26 12:30"]);
        assert!(kept(&Vec::new(), &[], &NONE).is_empty());
    }

    #[test]
    fn each_period_keeps_its_newest() {
        let snapshots = every(20, 1000);
        let hourly = Keep { hourly: 3, ..NONE };
        assert_eq!(
            kept(&snapshots, &[], &hourly),
            ["12-26 10:50", "12-26 11:50", "12-26 12:30"]
        );
        let daily = Keep {
            daily: 3,
            last: 2,
            ..NONE
        };
        let expected = ["12-24 23:50", "12-25 23:50", "12-26 12:10", "12-26 12:30"];
        assert_eq!(kept(&snapshots, &[], &daily), expected);
        let weekly = Keep { weekly: 2, ..NONE };
        assert_eq!(
            kept(&snapshots, &[], &weekly),
            ["12-20 23:50", "12-26 12:30"]
        );
    }

    #[test]
    fn tagged_snapshots_stay() {
        let snapshots = every(60, 100);
        let tags = [("event".to_owned(), snapshots[7].0)];
        assert_eq!(kept(&snapshots, &tags, &NONE).len(), 2);
    }

    #[test]
    fn every_shard_has_its_own_history() {
        let mut snapshots = every(60, 40);
        for (at, (_, snapshot)) in snapshots.iter_mut().enumerate() {
            snapshot.shard = (at < 30).then(|| "north".to_owned());
        }
        let keep = Keep { last: 2, ..NONE };
        let expected = ["12-26 01:30", "12-26 02:30", "12-26 11:30", "12-26 12:30"];
        assert_eq!(kept(&snapshots, &[], &keep), expected);
    }

    #[test]
    fn pruning_twice_changes_nothing() {
        let mut snapshots = every(30, 5000);
        let keep = Keep::default();
        let first = expired(&snapshots, &[], &keep, &TimeZone::UTC);
        assert!(!first.is_empty());
        snapshots.retain(|(id, _)| !first.contains(id));
        assert!(expired(&snapshots, &[], &keep, &TimeZone::UTC).is_empty());
    }
}
