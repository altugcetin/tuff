use std::io::{IsTerminal, Write, stdout};
use std::path::{Component, Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;
use std::{fs, thread};

use anyhow::{Context, Result, bail, ensure};
use clap::{Args, Parser, Subcommand};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::backup::{self, Options, Outcome, Progress};
use crate::config::Ignore;
use crate::content;
use crate::diff::{self, Change, Trees};
use crate::gc;
use crate::prune;
use crate::region::Format;
use crate::repo::{Access, Place, Repo};
use crate::restore::{self, Area, Restore};
use crate::snapshot::{Size, Snapshot};
use crate::tree::{Entry, Node};
use crate::verify;

const INCOMPLETE: u8 = 3;

#[derive(Parser)]
#[command(version, about, max_term_width = 100)]
struct Cli {
    #[arg(
        help = "Run as if started in this folder",
        short = 'C',
        value_name = "DIR",
        default_value = ".",
        global = true
    )]
    dir: PathBuf,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    #[command(about = "Start tracking a server folder")]
    Init {
        #[arg(
            help = "Keep the repository in another folder, best on another disk",
            long
        )]
        repo: Option<PathBuf>,
    },
    #[command(about = "Save a snapshot")]
    Commit {
        #[arg(short, long, default_value = "")]
        message: String,
        #[arg(
            help = "Give the snapshot a name, tagged snapshots are never pruned",
            short,
            long
        )]
        tag: Option<String>,
        #[arg(help = "Read every file, even the ones that look untouched", long)]
        rescan: bool,
    },
    #[command(about = "Show what changed since a snapshot")]
    Status {
        #[arg(default_value = "HEAD")]
        revision: String,
        #[arg(help = "List the changed chunks", long)]
        chunks: bool,
    },
    #[command(about = "List snapshots")]
    Log {
        #[arg(short = 'n', long)]
        max: Option<usize>,
    },
    #[command(about = "Show what changed between two snapshots")]
    Diff {
        from: String,
        #[arg(default_value = "HEAD")]
        to: String,
        #[arg(help = "List the changed chunks", long)]
        chunks: bool,
    },
    #[command(about = "List the files of a snapshot")]
    Ls {
        revision: String,
        path: Option<PathBuf>,
    },
    #[command(about = "Print a file of a snapshot")]
    Cat { revision: String, path: PathBuf },
    #[command(about = "Bring files, folders or single chunks back")]
    Restore(RestoreArgs),
    #[command(about = "List, add or delete tags")]
    Tag {
        name: Option<String>,
        #[arg(default_value = "HEAD")]
        revision: String,
        #[arg(short, long, requires = "name")]
        delete: bool,
    },
    #[command(about = "Delete snapshots by name")]
    Forget {
        #[arg(required = true)]
        revisions: Vec<String>,
    },
    #[command(about = "Delete snapshots the keep rules no longer need and free their space")]
    Prune {
        #[arg(help = "Only show what would be deleted", short = 'n', long)]
        dry_run: bool,
    },
    #[command(about = "Free the space of deleted snapshots")]
    Gc {
        #[arg(help = "Rewrite every pack that holds any waste", long)]
        full: bool,
        #[arg(help = "Compress everything again, 19 is slow and small", long, value_parser = clap::value_parser!(i32).range(1..=22))]
        level: Option<i32>,
    },
    #[command(about = "Look for damage in the repository")]
    Verify {
        #[arg(help = "Unpack and check every object too", long)]
        data: bool,
        #[arg(help = "Set damaged files aside and save what is left", long)]
        repair: bool,
    },
    #[command(about = "Show how much space the snapshots take")]
    Stats,
}

#[derive(Args)]
struct RestoreArgs {
    revision: String,
    #[arg(help = "Files or folders to restore, everything when left out")]
    paths: Vec<PathBuf>,
    #[arg(
        help = "Write into an empty folder instead of the server folder",
        long,
        value_name = "DIR"
    )]
    to: Option<PathBuf>,
    #[arg(
        help = "Only these chunks, x1,z1..x2,z2 in chunk coordinates",
        long,
        value_name = "AREA",
        conflicts_with = "to",
        allow_hyphen_values = true
    )]
    chunks: Option<String>,
    #[arg(help = "Only the chunks touching these blocks, x1,z1..x2,z2", long, value_name = "AREA", conflicts_with_all = ["to", "chunks"], allow_hyphen_values = true)]
    blocks: Option<String>,
    #[arg(help = "Do not save the current state first", long)]
    no_snapshot: bool,
}

pub fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let dir = cli.dir;
    match cli.command {
        Command::Init { repo } => init(&dir, repo)?,
        Command::Commit {
            message,
            tag,
            rescan,
        } => return commit(&dir, message, tag, rescan),
        Command::Status { revision, chunks } => status(&dir, &revision, chunks)?,
        Command::Log { max } => log(&dir, max)?,
        Command::Diff { from, to, chunks } => {
            let repo = open(&dir, Access::Read)?.1;
            let (before, after) = (repo.resolve(&from)?.1.tree, repo.resolve(&to)?.1.tree);
            let changes = Trees::new(&repo).compare(Some(before), Some(after))?;
            print_changes(&changes, chunks, |change| {
                match (&change.before, &change.after) {
                    (Some(old), Some(new)) => {
                        diff::changed_chunks(&repo.store, &old.node, &new.node)
                    }
                    _ => Ok(None),
                }
            })?;
        }
        Command::Ls { revision, path } => list(&dir, &revision, path)?,
        Command::Cat { revision, path } => {
            let (place, repo) = open(&dir, Access::Read)?;
            let path = inside(&place, &dir, &path)?;
            let tree = repo.resolve(&revision)?.1.tree;
            let entry = restore::find(&repo, tree, &path)?
                .with_context(|| format!("no {} in {revision}", path.display()))?;
            content::write(&repo.store, &entry.node, &mut stdout().lock())?;
        }
        Command::Restore(args) => return restore(&dir, args),
        Command::Tag {
            name,
            revision,
            delete,
        } => tag(&dir, name, &revision, delete)?,
        Command::Forget { revisions } => forget(&dir, &revisions)?,
        Command::Prune { dry_run } => prune(&dir, dry_run)?,
        Command::Gc { full, level } => {
            let repo = open(&dir, Access::Sweep)?.1;
            collect(&repo, gc::Options { full, level })?;
        }
        Command::Verify { data, repair } => return verify(&dir, data, repair),
        Command::Stats => stats(&dir)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn open(dir: &Path, access: Access) -> Result<(Place, Repo)> {
    let place = Place::find(dir)?;
    let repo = Repo::open(&place.repo, access)?;
    Ok((place, repo))
}

fn init(dir: &Path, repo: Option<PathBuf>) -> Result<()> {
    let place = Place::create(dir, repo.as_deref())?;
    println!("tracking {}", place.root.display());
    println!(
        "settings are in {}",
        place.repo.join("config.toml").display()
    );
    Ok(())
}

fn commit(dir: &Path, message: String, tag: Option<String>, rescan: bool) -> Result<ExitCode> {
    if let Some(tag) = &tag {
        crate::repo::check_tag(tag)?;
    }
    let (place, repo) = open(dir, Access::Write)?;
    let progress = watch_signals()?;
    let options = Options { message, rescan };
    let (outcome, notes) = with_meter(&progress, || {
        backup::commit(&repo, &place.root, options, &progress)
    })?;
    for note in &notes {
        eprintln!("warning: {note}");
    }
    let (id, unread) = match &outcome {
        Outcome::Saved(id, snapshot) => {
            println!("{} {}", id.short(), describe(snapshot));
            (id, snapshot.unread.len())
        }
        Outcome::Unchanged(id) => {
            println!("nothing changed since {}", id.short());
            (id, 0)
        }
    };
    if let Some(tag) = tag {
        repo.tag(&tag, id)?;
    }
    if unread > 0 {
        eprintln!("{unread} files could not be read, the snapshot holds their last known version");
        return Ok(ExitCode::from(INCOMPLETE));
    }
    Ok(ExitCode::SUCCESS)
}

fn describe(snapshot: &Snapshot) -> String {
    format!(
        "{} files, {}, {} new",
        snapshot.files,
        Size(snapshot.size),
        Size(snapshot.added)
    )
}

fn watch_signals() -> Result<Arc<Progress>> {
    let progress = Arc::new(Progress::default());
    for signal in [SIGINT, SIGTERM] {
        let stop = Arc::clone(&progress.stop);
        signal_hook::flag::register_conditional_shutdown(signal, 130, Arc::clone(&stop))?;
        signal_hook::flag::register(signal, stop)?;
    }
    Ok(progress)
}

fn with_meter<T>(progress: &Progress, work: impl FnOnce() -> Result<T>) -> Result<T> {
    if !std::io::stderr().is_terminal() {
        return work();
    }
    let (done, finished) = std::sync::mpsc::channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            let tick = Duration::from_millis(200);
            while finished.recv_timeout(tick) == Err(std::sync::mpsc::RecvTimeoutError::Timeout) {
                let files = progress.files.load(Ordering::Relaxed);
                let size = Size(progress.size.load(Ordering::Relaxed));
                eprint!("\r\x1b[K{files} files, {size}");
            }
            eprint!("\r\x1b[K");
        });
        let result = work();
        drop(done);
        result
    })
}

fn status(dir: &Path, revision: &str, chunks: bool) -> Result<()> {
    let (place, repo) = open(dir, Access::Read)?;
    let (id, head) = repo.resolve(revision)?;
    let progress = Progress::default();
    let mut scan = with_meter(&progress, || {
        backup::scan(&repo, &place.root, Some(&head), false, true, &progress)
    })?;
    for note in &scan.notes {
        eprintln!("warning: {note}");
    }
    let root = scan.root;
    let changes = Trees::with_scan(&repo, &mut scan).compare(Some(head.tree), Some(root))?;
    if changes.is_empty() {
        println!("nothing changed since {}", id.short());
    }
    print_changes(&changes, chunks, |change| {
        let (Some(old), Some(_)) = (&change.before, &change.after) else {
            return Ok(None);
        };
        let (Node::Region { groups, .. }, Some(format)) = (&old.node, Format::of(&change.path))
        else {
            return Ok(None);
        };
        let Ok((_, now)) = format.decode(&fs::read(place.root.join(&change.path))?) else {
            return Ok(None);
        };
        let then = content::region(&repo.store, groups, |_| true)?;
        Ok(Some(diff::different(&then, &now)))
    })
}

fn print_changes(
    changes: &[Change],
    list: bool,
    chunks: impl Fn(&Change) -> Result<Option<Vec<usize>>>,
) -> Result<()> {
    let mut out = stdout().lock();
    for change in changes {
        let path = change.path.display();
        let kind = match (&change.before, &change.after) {
            (None, _) => 'A',
            (_, None) => 'D',
            _ => 'M',
        };
        let Some(chunks) = chunks(change)? else {
            writeln!(out, "{kind} {path}")?;
            continue;
        };
        let plural = if chunks.len() == 1 { "" } else { "s" };
        writeln!(out, "{kind} {path} ({} chunk{plural})", chunks.len())?;
        if list {
            let (x, z) =
                restore::position(change.path.file_name().unwrap_or_default()).unwrap_or_default();
            for index in chunks {
                let (dx, dz) = ((index % 32) as i32, (index / 32) as i32);
                writeln!(out, "    {} {}", x * 32 + dx, z * 32 + dz)?;
            }
        }
    }
    Ok(())
}

fn log(dir: &Path, max: Option<usize>) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let tags = repo.tags()?;
    let snapshots = repo.snapshots()?;
    let mut out = stdout().lock();
    for (id, snapshot) in snapshots.iter().rev().take(max.unwrap_or(usize::MAX)) {
        let names: Vec<_> = tags
            .iter()
            .filter(|(_, tagged)| tagged == id)
            .map(|(name, _)| format!(" [{name}]"))
            .collect();
        let mut line = format!(
            "{}  {}  {:>7}  +{:<7}{} {}",
            id.short(),
            local(snapshot.time),
            Size(snapshot.size).to_string(),
            Size(snapshot.added).to_string(),
            names.concat(),
            snapshot.message.lines().next().unwrap_or_default()
        );
        if !snapshot.unread.is_empty() {
            line += &format!(" ({} unread)", snapshot.unread.len());
        }
        writeln!(out, "{}", line.trim_end())?;
    }
    Ok(())
}

fn local(time: Timestamp) -> String {
    let time = time.to_zoned(TimeZone::system());
    time.strftime("%Y-%m-%d %H:%M").to_string()
}

fn list(dir: &Path, revision: &str, path: Option<PathBuf>) -> Result<()> {
    let (place, repo) = open(dir, Access::Read)?;
    let path = match path {
        Some(path) => inside(&place, dir, &path)?,
        None => PathBuf::new(),
    };
    let tree = repo.resolve(revision)?.1.tree;
    let found = restore::find(&repo, tree, &path)?
        .with_context(|| format!("no {} in {revision}", path.display()))?;
    let entries = match found.node {
        Node::Dir(id) => repo.tree(&id)?.entries,
        _ => vec![found],
    };
    let mut out = stdout().lock();
    for Entry { name, meta, node } in &entries {
        let time = local(Timestamp::from_nanosecond(meta.mtime.into())?);
        let (size, end) = match node {
            Node::Dir(_) => (String::from("-"), "/"),
            _ => (Size(node.size()).to_string(), ""),
        };
        writeln!(out, "{size:>8}  {time}  {}{end}", name.display())?;
    }
    Ok(())
}

fn tag(dir: &Path, name: Option<String>, revision: &str, delete: bool) -> Result<()> {
    let Some(name) = name else {
        let (_, repo) = open(dir, Access::Read)?;
        for (name, id) in repo.tags()? {
            println!("{}  {name}", id.short());
        }
        return Ok(());
    };
    let (_, repo) = open(dir, Access::Write)?;
    if delete {
        return repo.untag(&name);
    }
    let taken = repo.tags()?.iter().any(|(tag, _)| *tag == name);
    ensure!(
        !taken,
        "tag {name} exists, delete it first with `tuff tag -d {name}`"
    );
    repo.tag(&name, &repo.resolve(revision)?.0)
}

fn restore(dir: &Path, args: RestoreArgs) -> Result<ExitCode> {
    let area = match (&args.chunks, &args.blocks) {
        (Some(area), _) => Some(Area::chunks(area)?),
        (_, Some(area)) => Some(Area::blocks(area)?),
        _ => None,
    };
    let place = Place::find(dir)?;
    let mut paths = args
        .paths
        .iter()
        .map(|path| inside(&place, dir, path))
        .collect::<Result<Vec<_>>>()?;
    if paths.is_empty() {
        paths.push(PathBuf::new());
    }
    match args.to {
        Some(to) => {
            let repo = Repo::open(&place.repo, Access::Read)?;
            let tree = repo.resolve(&args.revision)?.1.tree;
            fs::create_dir_all(&to)?;
            let to = to.canonicalize()?;
            ensure!(
                fs::read_dir(&to)?.next().is_none(),
                "{} is not empty",
                to.display()
            );
            let restore = Restore {
                repo: &repo,
                ignore: Ignore::new(&[])?,
                root: &to,
                removing: false,
            };
            for path in &paths {
                let target = restore::find(&repo, tree, path)?
                    .with_context(|| format!("no {} in {}", path.display(), args.revision))?;
                report(&restore.run(path, Some(target), None)?);
            }
        }
        None => return restore_in_place(&place, &args.revision, &paths, area, args.no_snapshot),
    }
    Ok(ExitCode::SUCCESS)
}

fn restore_in_place(
    place: &Place,
    revision: &str,
    paths: &[PathBuf],
    area: Option<Area>,
    no_snapshot: bool,
) -> Result<ExitCode> {
    for path in paths {
        restore::ensure_stopped(&place.root.join(path))?;
        for lock in restore::worlds_around(&place.root, path) {
            restore::ensure_stopped(&lock)?;
        }
    }
    let repo = Repo::open(&place.repo, Access::Write)?;
    let (id, wanted) = repo.resolve(revision)?;
    for path in paths {
        if restore::find(&repo, wanted.tree, path)?.is_none() {
            bail!("no {} in {}", path.display(), id.short());
        }
    }

    let current = if no_snapshot && area.is_none() {
        None
    } else {
        let progress = watch_signals()?;
        let options = Options {
            message: format!("before restoring {}", id.short()),
            rescan: false,
        };
        let (outcome, notes) = with_meter(&progress, || {
            backup::commit(&repo, &place.root, options, &progress)
        })?;
        let unread = matches!(&outcome, Outcome::Saved(_, saved) if !saved.unread.is_empty());
        ensure!(
            !unread,
            "the current state could not be saved: {}",
            notes.join(", ")
        );
        match outcome {
            Outcome::Saved(id, saved) => {
                println!("saved the current state as {}", id.short());
                Some(saved.tree)
            }
            Outcome::Unchanged(id) => Some(repo.resolve(&id.to_string())?.1.tree),
        }
    };

    for path in paths {
        let target = restore::find(&repo, wanted.tree, path)?;
        let now = match current {
            Some(tree) => restore::find(&repo, tree, path)?,
            None => None,
        };
        if let Some(area) = area {
            let count = restore::restore_area(&repo, &place.root, path, target, now, area)?;
            println!("restored {count} chunks");
            continue;
        }
        let restore = Restore {
            repo: &repo,
            ignore: Ignore::new(&repo.config.exclude)?,
            root: &place.root,
            removing: true,
        };
        report(&restore.run(path, target, now)?);
    }
    Ok(ExitCode::SUCCESS)
}

fn report(counts: &restore::Counts) {
    let load = |count: &std::sync::atomic::AtomicU64| count.load(Ordering::Relaxed);
    let (written, removed) = (load(&counts.written), load(&counts.removed));
    println!(
        "restored {written} files, {}, removed {removed}",
        Size(load(&counts.size))
    );
}

fn forget(dir: &Path, revisions: &[String]) -> Result<()> {
    let (_, repo) = open(dir, Access::Sweep)?;
    let found = revisions
        .iter()
        .map(|revision| Ok(repo.resolve(revision)?.0))
        .collect::<Result<Vec<_>>>()?;
    for id in &found {
        for (name, _) in repo.tags()?.iter().filter(|(_, tagged)| tagged == id) {
            repo.untag(name)?;
        }
        repo.forget(id)?;
        println!("deleted {}", id.short());
    }
    Ok(())
}

fn prune(dir: &Path, dry_run: bool) -> Result<()> {
    let access = if dry_run { Access::Read } else { Access::Sweep };
    let (_, repo) = open(dir, access)?;
    let snapshots = repo.snapshots()?;
    let expired = prune::expired(
        &snapshots,
        &repo.tags()?,
        &repo.config.keep,
        &TimeZone::system(),
    );
    for (id, snapshot) in snapshots.iter().filter(|(id, _)| expired.contains(id)) {
        println!(
            "{}  {}  {}",
            id.short(),
            local(snapshot.time),
            snapshot.message
        );
    }
    let left = snapshots.len() - expired.len();
    if dry_run {
        println!("would delete {} snapshots and keep {left}", expired.len());
        return Ok(());
    }
    for id in &expired {
        repo.forget(id)?;
    }
    println!("deleted {} snapshots, {left} left", expired.len());
    collect(&repo, gc::Options::default())
}

fn collect(repo: &Repo, options: gc::Options) -> Result<()> {
    let report = gc::collect(repo, options)?;
    if report.rewritten == 0 {
        println!(
            "nothing to clean, the repository takes {}",
            Size(report.after)
        );
        return Ok(());
    }
    println!(
        "rewrote {} packs, dropped {} objects, {} -> {}",
        report.rewritten,
        report.dropped,
        Size(report.before),
        Size(report.after)
    );
    Ok(())
}

fn verify(dir: &Path, data: bool, repair: bool) -> Result<ExitCode> {
    let place = Place::find(dir)?;
    let report = verify::run(&place.repo, data, repair)?;
    for problem in &report.problems {
        println!("{problem}");
    }
    println!(
        "checked {} packs, {} objects, {} snapshots, {} problems",
        report.packs,
        report.objects,
        report.snapshots,
        report.problems.len()
    );
    if report.repaired {
        println!(
            "damaged files are in {}",
            place.repo.join("damaged").display()
        );
        println!("run `tuff commit --rescan` to store what the server still has");
    }
    if !report.incomplete.is_empty() {
        let ids: Vec<_> = report.incomplete.iter().map(|id| id.short()).collect();
        println!(
            "if they stay incomplete, drop them with `tuff forget {}`",
            ids.join(" ")
        );
    }
    Ok(match report.problems.len() {
        0 => ExitCode::SUCCESS,
        _ => ExitCode::FAILURE,
    })
}

fn stats(dir: &Path) -> Result<()> {
    let (_, repo) = open(dir, Access::Read)?;
    let snapshots = repo.snapshots()?;
    let total = snapshots.iter().map(|(_, snapshot)| snapshot.size).sum();
    let packs = repo.store.packs();
    let stored = packs.iter().map(|pack| pack.size).sum();
    println!("snapshots   {}", snapshots.len());
    if let (Some((_, first)), Some((_, last))) = (snapshots.first(), snapshots.last()) {
        println!("oldest      {}", local(first.time));
        println!("newest      {}, {}", local(last.time), Size(last.size));
    }
    println!("full copies {}", Size(total));
    println!(
        "repository  {} in {} packs, {} objects",
        Size(stored),
        packs.len(),
        repo.store.len()
    );
    Ok(())
}

fn inside(place: &Place, dir: &Path, path: &Path) -> Result<PathBuf> {
    let full = std::path::absolute(dir.canonicalize()?.join(path))?;
    let short = full.strip_prefix(&place.root).ok();
    let short = short.filter(|path| {
        path.components()
            .all(|part| matches!(part, Component::Normal(_)))
    });
    let short =
        short.with_context(|| format!("{} is outside {}", path.display(), place.root.display()))?;
    Ok(short.to_owned())
}
