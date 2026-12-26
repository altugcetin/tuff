use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result, ensure};
use rayon::prelude::*;

use crate::codec::{self, Shape};
use crate::id::{Id, IdSet};
use crate::repo::Repo;
use crate::store::{Base, PackInfo, Store};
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
    id: Id,
    shape: Shape,
    step: Step,
}

enum Step {
    Copy,
    Encode(Option<Id>),
}

pub fn collect(repo: &Repo, options: Options) -> Result<Report> {
    let store = &repo.store;
    let live = Marks::all(repo)?.into_set();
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
    let families = plan(store, &live, &victims, options)?;
    let pool = rayon::ThreadPoolBuilder::new()
        .num_threads(repo.config.threads())
        .build()?;
    let level = options.level.unwrap_or(repo.config.level);
    pool.install(|| {
        let mut families: Vec<_> = families.into_iter().collect();
        families.sort_unstable_by_key(|(root, _)| *root);
        families
            .par_iter()
            .try_for_each(|(_, family)| rewrite(store, family, level))
    })?;
    store.flush()?;
    store.drop_packs(&victims)?;
    report.rewritten = victims.len();
    report.dropped = objects - store.len();
    report.after = size(&store.packs());
    Ok(report)
}

fn choose(store: &Store, live: &IdSet, packs: &[PackInfo], options: Options) -> HashSet<u32> {
    let mut used = vec![0; packs.len()];
    for (id, at) in store.objects() {
        if live.contains(&id) {
            used[at.pack as usize] += u64::from(at.entry.len);
        }
    }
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
    store: &Store,
    live: &IdSet,
    victims: &HashSet<u32>,
    options: Options,
) -> Result<HashMap<Id, Vec<Move>>> {
    let mut families: HashMap<Id, Vec<(usize, Move)>> = HashMap::new();
    for &id in live {
        let chain = store.chain(&id);
        let (_, entry) = chain.first().with_context(|| format!("{id} is missing"))?;
        let (root, last) = chain[chain.len() - 1];
        ensure!(last.base.is_none(), "{id} has lost its base");

        let in_victim = |id: &Id| {
            store
                .locate(id)
                .is_some_and(|at| victims.contains(&at.pack))
        };
        let ancestors = &chain[1..];
        let near = ancestors.iter().position(|(id, _)| live.contains(id));
        let skipped = &ancestors[..near.unwrap_or(ancestors.len())];
        let step = if options.level.is_some() || skipped.iter().any(|(id, _)| in_victim(id)) {
            Step::Encode(near.map(|at| ancestors[at].0))
        } else if in_victim(&id) {
            Step::Copy
        } else {
            continue;
        };
        let shape = entry.encoding.shape();
        let family = families.entry(root).or_default();
        family.push((chain.len(), Move { id, shape, step }));
    }
    let sorted = families.into_iter().map(|(root, mut family)| {
        family.sort_by_key(|(depth, step)| (*depth, step.id));
        (root, family.into_iter().map(|(_, step)| step).collect())
    });
    Ok(sorted.collect())
}

fn rewrite(store: &Store, family: &[Move], level: i32) -> Result<()> {
    let mut eldest: Option<Base> = None;
    for Move { id, shape, step } in family {
        let raw = store.load(id)?;
        let base = match step {
            Step::Copy => {
                let (entry, data) = store.read(id)?;
                store.replace(*id, &entry, data)?;
                continue;
            }
            Step::Encode(Some(base)) => Some(store.exact_base(base)?),
            Step::Encode(None) => eldest.clone(),
        };
        let (base_id, packed) = Store::encode(&raw, *shape, base.as_ref(), level)?;
        let against = base
            .as_ref()
            .filter(|_| base_id.is_some())
            .map(|base| base.raw.as_slice());
        let back = codec::unpack(packed.encoding, &packed.data, raw.len(), against)?;
        ensure!(back == *raw, "{id} does not survive packing");
        if eldest.is_none() && base_id.is_none() {
            eldest = Some(Base::new(*id, raw.clone(), packed.data.len()));
        }
        store.append(*id, base_id, raw.len(), &packed)?;
    }
    Ok(())
}
