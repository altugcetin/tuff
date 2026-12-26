mod clean;
mod remote;
mod restore;
mod shard;
mod show;

use std::io::{self, BufWriter, ErrorKind, IsTerminal, Stdout, Write, stderr, stdout};
use std::path::{Component, Path, PathBuf};
use std::process::{self, ExitCode};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use clap::{Parser, Subcommand};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use signal_hook::consts::{SIGINT, SIGTERM};

use crate::backup::{self, Outcome, Progress};
use crate::gc::Options;
use crate::repo::{Access, Place, Repo, check_tag};
use crate::snapshot::Size;
use crate::{daemon, job};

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
        #[command(flatten)]
        shard: shard::ShardArgs,
    },
    #[command(about = "Save a snapshot, in a shared repository one of every shard")]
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
    Restore(restore::RestoreArgs),
    #[command(about = "Put the shards of a split world back together")]
    Join(shard::JoinArgs),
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
        #[arg(help = "Clean up this S3 remote instead of the repository")]
        remote: Option<String>,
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
    #[command(about = "List remotes or add one, creating its repository if needed")]
    Remote {
        #[arg(requires = "url")]
        name: Option<String>,
        #[arg(help = "A folder, user@host:path, ssh://user@host:port/path or s3://bucket/folder")]
        url: Option<String>,
        #[arg(
            help = "Let the daemon push to it after every backup",
            long,
            requires = "name"
        )]
        auto: bool,
        #[arg(
            help = "Let the daemon delete old snapshots in the bucket once a day",
            long,
            requires = "name"
        )]
        prune: bool,
        #[command(flatten)]
        bucket: remote::BucketArgs,
    },
    #[command(about = "Copy new snapshots to a remote")]
    Push {
        #[arg(help = "Name or address, may be left out when there is one remote")]
        remote: Option<String>,
        #[arg(help = "Also send old snapshots the remote no longer has", long)]
        all: bool,
    },
    #[command(about = "Copy new snapshots from a remote")]
    Pull {
        #[arg(help = "Name or address, may be left out when there is one remote")]
        remote: Option<String>,
        #[arg(help = "Also fetch old snapshots deleted here", long)]
        all: bool,
    },
    #[command(about = "Fetch a repository and restore its newest snapshot")]
    Clone {
        url: String,
        #[arg(value_name = "DIR")]
        to: PathBuf,
        #[arg(help = "Keep the repository in another folder", long)]
        repo: Option<PathBuf>,
        #[arg(
            help = "Which shard, when there are several",
            long,
            value_name = "NAME"
        )]
        shard: Option<String>,
        #[command(flatten)]
        bucket: remote::BucketArgs,
    },
    #[command(about = "Answer a push or pull on standard input and output")]
    Serve { path: PathBuf },
    #[command(about = "Back up on a schedule until stopped")]
    Daemon,
}

pub fn run() -> Result<ExitCode> {
    let cli = Cli::parse();
    let dir = cli.dir.as_path();
    match cli.command {
        Command::Init { repo, shard } => init(dir, repo.as_deref(), &shard)?,
        Command::Commit {
            message,
            tag,
            rescan,
        } => return commit(dir, message, tag, rescan),
        Command::Status { revision, chunks } => show::status(dir, &revision, chunks)?,
        Command::Log { max } => show::log(dir, max)?,
        Command::Diff { from, to, chunks } => show::diff(dir, &from, &to, chunks)?,
        Command::Ls { revision, path } => show::list(dir, &revision, path)?,
        Command::Cat { revision, path } => show::cat(dir, &revision, &path)?,
        Command::Restore(args) => restore::restore(dir, args)?,
        Command::Join(args) => shard::join(dir, args)?,
        Command::Tag {
            name,
            revision,
            delete,
        } => tag(dir, name, &revision, delete)?,
        Command::Forget { revisions } => clean::forget(dir, &revisions)?,
        Command::Prune { remote, dry_run } => clean::prune(dir, remote, dry_run)?,
        Command::Gc { full, level } => clean::gc(dir, Options { full, level })?,
        Command::Verify { data, repair } => return clean::verify(dir, data, repair),
        Command::Stats => show::stats(dir)?,
        Command::Remote {
            name,
            url,
            auto,
            prune,
            bucket,
        } => match name.zip(url) {
            Some((name, url)) => remote::add(dir, &name, &url, auto, prune, bucket)?,
            None => remote::list(dir)?,
        },
        Command::Push { remote, all } => remote::push(dir, remote, all)?,
        Command::Pull { remote, all } => remote::pull(dir, remote, all)?,
        Command::Clone {
            url,
            to,
            repo,
            shard,
            bucket,
        } => remote::clone(&dir.join(to), &url, repo, shard, bucket)?,
        Command::Serve { path } => remote::serve(&dir.join(path))?,
        Command::Daemon => daemon::run(&Place::find(dir)?, watch_signals()?)?,
    }
    Ok(ExitCode::SUCCESS)
}

fn open(dir: &Path, access: Access) -> Result<(Place, Repo)> {
    let place = Place::find(dir)?;
    let repo = place.open(access)?;
    Ok((place, repo))
}

fn init(dir: &Path, repo: Option<&Path>, shard: &shard::ShardArgs) -> Result<()> {
    let place = Place::create(dir, repo, shard.share())?;
    println!("tracking {}", place.root.display());
    println!(
        "settings are in {}",
        place.repo.join("config.toml").display()
    );
    Ok(())
}

fn commit(dir: &Path, message: String, tag: Option<String>, rescan: bool) -> Result<ExitCode> {
    if let Some(tag) = &tag {
        check_tag(tag)?;
    }
    let (place, repo) = open(dir, Access::Write)?;
    let sources = place.sources(&repo.config)?;
    let progress = watched_progress()?;
    let options = backup::Options {
        message,
        rescan,
        time: None,
    };
    let results = with_meter(
        || scanned(&progress),
        || Ok(job::commit(&repo, &sources, options, &progress)),
    )?;
    let mut unread = 0;
    let mut failed = Vec::new();
    for (source, result) in sources.iter().zip(results) {
        let name = if sources.len() > 1 {
            source.label()
        } else {
            String::new()
        };
        let (outcome, notes) = match result {
            Ok(saved) => saved,
            Err(error) => {
                failed.push(error.context(source.root.display().to_string()));
                continue;
            }
        };
        for note in &notes {
            eprintln!("warning: {name}{note}");
        }
        let id = match &outcome {
            Outcome::Saved(id, snapshot) => {
                println!("{name}{} {}", id.short(), snapshot);
                unread += snapshot.unread.len();
                id
            }
            Outcome::Unchanged(id) => {
                println!("{name}nothing changed since {}", id.short());
                id
            }
        };
        match (&tag, &source.shard) {
            (Some(tag), Some(shard)) if sources.len() > 1 => {
                repo.tag(&format!("{tag}-{shard}"), id)?;
            }
            (Some(tag), _) => repo.tag(tag, id)?,
            (None, _) => {}
        }
    }
    if let Some(last) = failed.pop() {
        for error in failed {
            eprintln!("error: {error:#}");
        }
        return Err(last);
    }
    if unread > 0 {
        eprintln!("{unread} files could not be read, the snapshot holds their last known version");
        return Ok(ExitCode::from(INCOMPLETE));
    }
    Ok(ExitCode::SUCCESS)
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

fn watch_signals() -> Result<Arc<AtomicBool>> {
    let stop = Arc::new(AtomicBool::new(false));
    for signal in [SIGINT, SIGTERM] {
        signal_hook::flag::register_conditional_shutdown(signal, 130, Arc::clone(&stop))?;
        signal_hook::flag::register(signal, Arc::clone(&stop))?;
    }
    Ok(stop)
}

fn watched_progress() -> Result<Progress> {
    Ok(Progress {
        stop: watch_signals()?,
        ..Progress::default()
    })
}

fn with_meter<T>(line: impl Fn() -> String + Send, work: impl FnOnce() -> Result<T>) -> Result<T> {
    if !stderr().is_terminal() {
        return work();
    }
    let (done, finished) = mpsc::channel::<()>();
    thread::scope(|scope| {
        scope.spawn(move || {
            let tick = Duration::from_millis(200);
            while finished.recv_timeout(tick) == Err(RecvTimeoutError::Timeout) {
                eprint!("\r\x1b[K{}", line());
            }
            eprint!("\r\x1b[K");
        });
        let result = work();
        drop(done);
        result
    })
}

fn scanned(progress: &Progress) -> String {
    let files = progress.files.load(Ordering::Relaxed);
    let size = Size(progress.size.load(Ordering::Relaxed));
    format!("{files} files, {size}")
}

struct Screen(BufWriter<Stdout>);

impl Screen {
    fn open() -> Self {
        Self(BufWriter::new(stdout()))
    }

    fn check<T>(result: io::Result<T>) -> io::Result<T> {
        if let Err(error) = &result
            && error.kind() == ErrorKind::BrokenPipe
        {
            process::exit(0);
        }
        result
    }
}

impl Write for Screen {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        Self::check(self.0.write(data))
    }

    fn flush(&mut self) -> io::Result<()> {
        Self::check(self.0.flush())
    }
}

fn local(time: Timestamp) -> String {
    let time = time.to_zoned(TimeZone::system());
    time.strftime("%Y-%m-%d %H:%M").to_string()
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
