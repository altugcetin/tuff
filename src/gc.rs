use std::collections::HashSet;

use anyhow::{Result, ensure};
use rayon::prelude::*;

use crate::codec;
use crate::repo::Repo;
use crate::store::{Base, Member, Numbers, Objects, PackInfo, Store};
use crate::walk::Marks;

const WASTE: f64 = 0.2;
const SMALL_PACK: u64 = 32 << 20;
const MANY_SMALL: usize = 24;

#[derive(Clone, Copy, Default)]
pub struct Options {
    pub full: bool,
    pub level: Option<i32>,
}

#[derive(Default)]
pub struct Report {
    pub rewritten: usize,
    pub dropped: usize,
    pub before: u64,
    pub after: u64,
}

struct Move {
    member: Member,
    step: Step,
}

enum Step {
    Copy,
    Encode(Option<u32>),
}

pub fn collect(repo: &Repo, options: Options) -> Result<Report> {
    let store = &repo.store;
    let live = Marks::all(repo)?.into_set(repo);
    let packs = store.packs();
    let size = |packs: &[PackInfo]| packs.iter().map(|pack| pack.size).sum();
    let mut report = Report {
        before: size(&packs),
        after: size(&packs),
        ..Report::default()
    };
    let victims = choose(store, &live, &packs, options);
    if victims.is_empty() {
        return Ok(report);
    }

    let objects = store.len();
    let recode = options.level.is_some();
    let moves = store.objects(|objects| plan(objects, &live, &victims, recode))?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    let level = options.level.unwrap_or(repo.config.level);
    pool.install(|| {
        moves
            .par_chunk_by(|a, b| a.member.root == b.member.root)
            .try_for_each(|family| rewrite(store, family, level))
    })?;
    store.flush()?;
    store.drop_packs(&victims)?;
    report.rewritten = victims.len();
    report.dropped = objects - store.len();
    report.after = size(&store.packs());
    Ok(report)
}

fn choose(store: &Store, live: &Numbers, packs: &[PackInfo], options: Options) -> HashSet<u32> {
    let mut used = vec![0; packs.len()];
    store.objects(|objects| {
        for at in live.iter() {
            used[objects.pack(at) as usize] += u64::from(objects.entry(at).len);
        }
    });
    let small = |pack: &PackInfo| pack.size < SMALL_PACK;
    let enough = if options.full { 1 } else { MANY_SMALL };
    let merge = packs.iter().filter(|pack| small(pack)).count() > enough;
    let wanted = |(number, pack): (usize, &PackInfo)| {
        let waste = pack.size.saturating_sub(used[number] + pack.overhead);
        let wasteful = if options.full {
            waste > 0
        } else {
            waste as f64 > pack.size as f64 * WASTE
        };
        let chosen = options.level.is_some() || wasteful || merge && small(pack);
        chosen.then_some(number as u32)
    };
    packs.iter().enumerate().filter_map(wanted).collect()
}

fn plan(
    objects: &Objects,
    live: &Numbers,
    victims: &HashSet<u32>,
    recode: bool,
) -> Result<Vec<Move>> {
    let in_victim = |at: &u32| victims.contains(&objects.pack(*at));
    let mut moves = Vec::new();
    for member in objects.families(live.iter()) {
        let Member { root, at, .. } = member;
        let whole = !objects.entry(root).encoding.has_base();
        ensure!(whole, "{} has lost its base", objects.id(at));

        let mut skipped = false;
        let mut near = None;
        for ancestor in objects.chain(at).skip(1) {
            if live.contains(ancestor) {
                near = Some(ancestor);
                break;
            }
            skipped |= in_victim(&ancestor);
        }
        let step = if recode || skipped {
            Step::Encode(near)
        } else if in_victim(&at) {
            Step::Copy
        } else {
            continue;
        };
        moves.push(Move { member, step });
    }
    Ok(moves)
}

fn rewrite(store: &Store, family: &[Move], level: i32) -> Result<()> {
    let mut eldest: Option<Base> = None;
    for Move { member, step } in family {
        let id = store.id(member.at);
        let raw = store.load(&id)?;
        let (entry, data) = store.read(&id)?;
        let base = match step {
            Step::Copy => {
                store.replace(id, &entry, data)?;
                continue;
            }
            Step::Encode(Some(base)) => Some(store.exact_base(&store.id(*base))?),
            Step::Encode(None) => eldest.clone(),
        };
        let shape = entry.encoding.shape();
        let (base_id, packed) = Store::encode(&raw, shape, base.as_ref(), level)?;
        let against = base
            .as_ref()
            .filter(|_| base_id.is_some())
            .map(|base| base.raw.as_slice());
        let back = codec::unpack(packed.encoding, &packed.data, raw.len(), against)?;
        ensure!(back == *raw, "{id} does not survive packing");
        if eldest.is_none() && base_id.is_none() {
            eldest = Some(Base::new(id, raw.clone(), packed.data.len()));
        }
        store.append(id, base_id, raw.len(), &packed)?;
    }
    Ok(())
}
