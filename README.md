# tuff

Version control for Minecraft worlds. It works like git, but it knows what a region file is, so a
backup every hour costs kilobytes instead of another copy of the world.

```
$ tuff commit -m "before the update"
9192249222 420 files, 100 MB, 80.9 MB new
$ tuff commit
f4f409b9cd 499 files, 158 MB, 239 B new
```

Region files are taken apart into chunks. Chunks are stored as differences to their last version,
and a chunk nobody touched is never stored twice. It does not matter which format the server uses,
and a world can even change its format without being stored again.

| format | |
|---|---|
| `.mca`, `.mcr` | gzip, zlib, lz4 and uncompressed chunks, `.mcc` files next to them |
| `.linear` | versions 1 and 2 |
| `.b_linear`, `.o_linear` | versions 2 and 3 |
| `.pump` | Pumpkin |
| `.sf` | Paper's sector files, `.sfe` files next to them |
| `.2dr`, `.3dr` | CubicChunks, `.ext` folders next to them |

Everything else, such as player data, plugin databases and configs, is stored too, in pieces that
only change where the file changed. A region file tuff cannot read is kept byte for byte.

## Numbers

The worlds of a busy network, 1944 files, most of them `.b_linear`, two copies taken 48 minutes
apart. In between the servers had written 1.5 GB of these files again.

| | first backup | 48 minutes later |
|---|---|---|
| copy | 3.4 GB | 3.1 GB |
| `tar` with zstd | 2.9 GB | 2.6 GB |
| tuff | 1.6 GB | 3.6 MB |

The first backup took 38 seconds, the second one 4, both with 6 threads and about 700 MB of
memory. `threads = 2` needs about half of that memory and more than twice the time.
`tuff gc --level 19` makes a repository about 15 percent smaller, but it is slow.

Large worlds are fine too. With 130,000 files and six million stored objects a commit takes three
to four seconds when little has changed. Every million objects needs another 90 MB of memory.

## Install

You need Linux, Rust 1.91 or newer and a C compiler.

```
cargo install --git https://github.com/altugcetin/tuff
```

Put the binary in `/usr/local/bin` if you want to use the service or push over ssh.

## Start

```
cd /srv/smp
tuff init --repo /mnt/backup/smp
tuff commit
```

Without `--repo` the repository is the `.tuff` folder inside the server. That is fine for undoing
mistakes, but it dies with the disk. Use one repository per server, unless they are
[parts of one world](#split-worlds).

```
tuff status              what changed since the last snapshot
tuff log                 all snapshots
tuff diff HEAD~3         what changed in the last three, --chunks lists the chunks
tuff ls HEAD world       files of a snapshot
tuff cat HEAD ops.json   one file of a snapshot
tuff tag event           name a snapshot, tagged ones are never pruned
```

A snapshot is written as `HEAD`, `HEAD~2`, the start of its id, a tag, or a time: `@2h` is the
newest one that is at least two hours old, `@2026-12-25T14:00` works too.

## Getting things back

```
tuff restore HEAD~2                                       the whole server
tuff restore @1d world/level.dat plugins/LuckPerms        some files and folders
tuff restore event world --blocks -200,40..150,300        only the chunks in this area
tuff restore HEAD --to /tmp/old                           somewhere else
```

Stop the server first. tuff refuses to touch a world that is in use. It also saves the current
state before it writes anything, so a restore can be undone with another restore. Files the
snapshot does not have are deleted, except for the excluded ones.

`--blocks` takes `x1,z1..x2,z2`, and `--chunks` takes the same in chunk coordinates. Terrain,
entities and points of interest in that area go back together.

Region files come back chunk for chunk with the same content, timestamps and compression type, but
the file itself is packed again and may differ in size. All other files come back byte for byte,
with their owner, mode and modification time. Extended attributes and hard links are not kept, and
the top folder itself is not part of a snapshot, so check its owner when you restore to a new place.

A link is saved as a link. If your world folder is a link to another disk, tuff warns about it, and
you should run `tuff init` in the real folder.

## Running servers

You can back up a server while it runs. A region file that changes while it is being read is read
again. What tuff cannot see is what the server still has in memory, so let it ask over rcon:

```toml
[rcon]
address = "127.0.0.1:25575"
password-file = "/srv/smp/rcon-password"
```

It then runs `save-off` and `save-all` before a snapshot and `save-on` after it, even when the
backup fails. `before` and `after` change these commands. `wait` is the time the server gets to
write everything to the disk, `10s` unless you change it. Keep it above the flush delay of your
server, which is 3 seconds for `.b_linear`. A chunk that is still not written by then, because the
server is busy generating terrain for example, is in the next snapshot. `save-all flush` leaves
nothing behind, but it freezes the server until the disk is done.

Without rcon a snapshot is as old as the last autosave, which is every 5 minutes on most servers.
The same goes for Folia and its forks, which may not have `save-all`. tuff warns about it. Lophine
has a `save_all_command` setting to turn it on.

Databases that are being written, like the SQLite files of some plugins, need a proper dump:

```toml
[hooks]
before = ["sqlite3 plugins/Shop/shop.db '.backup shop-backup.db'"]
after = ["rm -f shop-backup.db"]
failed = ["curl -s -d \"$TUFF_ERROR\" https://ntfy.sh/my-server"]
```

Hooks run in the server folder. If a `before` hook fails there is no snapshot. `failed` is used by
the daemon.

## Running it all the time

```
tuff daemon
```

It takes snapshots, pushes them, deletes old ones and checks the repository once a week. There is
a unit in `systemd/tuff@.service` for servers in `/srv`. Change the user in it to one that can read
the whole server folder, copy it to `/etc/systemd/system` and run `systemctl enable --now tuff@smp`.
It gives way to the game server when the machine is busy.

The settings are in `config.toml` in the repository. The daemon reads them again before every
backup.

```toml
level = 6
threads = 0
exclude = ["session.lock", "*.tmp", "/logs", "/cache"]

[keep]
last = 24
hourly = 48
daily = 14
weekly = 8
monthly = 12
yearly = 0

[schedule]
every = "1h"
verify = "7d"
prune = true
```

`threads = 0` uses half of the cores and at most 8. In `exclude`, a name without a slash matches
everywhere and one with a slash starts at the server folder.

`tuff prune` applies the keep rules by hand and `--dry-run` shows what would go. `tuff forget`
deletes single snapshots, `tuff gc` frees their space.

## Split worlds

Some setups run one world on several servers, each with its own part of the map. Every server has a
full world folder, and what lies beyond its border is only a copy. Tell tuff who owns what:

```
cd /srv/west
tuff init --shard west --x ..-1 --repo /mnt/backup/smp
cd /srv/east
tuff init --shard east --x 0.. --repo /mnt/backup/smp
cd /srv/nether
tuff init --shard nether --world the_nether --repo /mnt/backup/smp
```

`--x` and `--z` are ranges of blocks, both ends belong to the shard. `--world` is the folder of a
world and can be given more than once. A shard that names a world wins over one that names none.

Every shard has its own history in the same repository. In the folder of a server `HEAD` is the
last snapshot of that server, `east:HEAD~2` is one of another. The keep rules count for each shard.

```
tuff -C /mnt/backup/smp commit           one snapshot of every shard, all paused at once
tuff -C /mnt/backup/smp daemon           the same on a schedule
tuff -C /mnt/backup/smp join @1d --to /tmp/whole
```

`join` builds the whole world again. It takes every chunk from the shard that owns it and every
other file from the shard that wrote it last, and says so when it had to guess. The result is an
ordinary world for a single server.

Servers on the same machine should share a repository, so that they are read one after another and
not all at once. When they are on different machines, leave out `--repo` and let all of them push
to the same remote. Their daemons take the snapshots at the same moment, on the full hour with
`every = "1h"`, so the clocks should agree. `join` works in the remote repository, and
`tuff clone ... --shard west` brings back a single server.

Each shard has a table in `config.toml`, where the area can be changed later:

```toml
[shards.west]
folder = "/srv/west"
x = "..-1"
trim = true

[shards.west.rcon]
address = "127.0.0.1:25575"
password-file = "/srv/west/rcon-password"
```

With `trim` the chunks outside of the area are not saved at all. That saves space, but the server
has to generate them again after a restore. Hooks find the name of the shard in `TUFF_SHARD`.

## Another machine

```
tuff remote offsite backup@box:/backup/smp --auto
tuff push
```

This creates the repository on the other side, where tuff has to be installed as well. `--auto`
lets the daemon push after every backup. An address can also be a folder, or
`ssh://user@host:port/path`. Set `TUFF_SSH` to use another ssh command.

Only what is missing is sent, and a push that breaks off goes on where it stopped. The other side
checks every object before it keeps it and does not accept incomplete snapshots.

There is no way to delete anything through a push. If the key of the game server can only run
tuff, a stolen server cannot destroy its backups:

```
command="tuff serve /backup/smp",restrict ssh-ed25519 AAAA...
```

The other side has its own keep rules and cleans up by itself, for example with a daily
`tuff -C /backup/smp prune`.

### S3

```
export AWS_ACCESS_KEY_ID=... AWS_SECRET_ACCESS_KEY=...
tuff remote offsite s3://my-bucket/smp --endpoint https://s3.example.com --region eu --auto --prune
tuff push
```

A bucket works like any other remote, for Amazon and for everything that speaks the same protocol,
like MinIO, R2 or B2. Leave out `--endpoint` for Amazon. Nothing has to be installed on the other
side, and several shards can push into the same bucket at once.

The keys come from the environment or from `~/.aws/credentials`, where `--profile` picks a section.
They are never written to `config.toml`. The systemd unit reads them from `/etc/tuff/smp.env`.

As nobody cleans up in a bucket, `--prune` lets the daemon do it once a day, and
`tuff prune offsite` does it by hand. The keep rules are the ones of the repository unless the
remote has its own:

```toml
[remotes.offsite.keep]
last = 24
daily = 30
monthly = 24
```

Space is freed a day after the snapshots are gone, so a push from another server that is still
running never loses anything. A key that can write to the bucket can also ruin it, so turn on
versioning there if a stolen server worries you.

When the server is gone:

```
tuff clone backup@box:/backup/smp /srv/smp
tuff clone s3://my-bucket/smp /srv/smp --endpoint https://s3.example.com --region eu
```

## When something breaks

`tuff verify` reads the whole repository and compares checksums, `--data` also unpacks everything.
If it finds damage, it lists the affected files. `tuff verify --repair` moves damaged packs aside
and keeps what is still good. After that `tuff commit --rescan` stores again what the server still
has, and a `tuff push` does the same for a damaged remote.

A crash or a full disk during a backup leaves the older snapshots alone.

`tuff commit` exits with 0 when all is well, with 3 when it saved a snapshot but could not read
some files, and with 1 when there is no snapshot.

## Building

```
cargo test
TUFF_CORPUS=/path/to/worlds cargo test --release --test corpus -- --ignored
```

The second one reads every region file below a folder, packs it, unpacks it and compares.

## License

[PolyForm Shield 1.0.0](LICENSE.md). You can run tuff on your own servers, also when they make
money, and you can change and share it. You cannot use it to offer something that competes with
tuff.
