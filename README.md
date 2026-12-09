<div align="center">

<img src="assets/icon-dark.png" alt="xdis" width="128" height="128">

# xdis

**Distributed, resumable batch runs across your own machines, over plain ssh.**

[![License: MIT](https://img.shields.io/badge/license-MIT-DC143C?style=flat-square)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable%20·%202021-DC143C?style=flat-square&logo=rust&logoColor=white)](https://www.rust-lang.org)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20·%20macOS-2b2d33?style=flat-square&logo=linux&logoColor=white)](#requirements)
[![Transport](https://img.shields.io/badge/transport-ssh%20%2B%20xs--rs-2b2d33?style=flat-square&logo=gnubash&logoColor=white)](#how-bytes-move)
[![State](https://img.shields.io/badge/state-SQLite%20WAL-2b2d33?style=flat-square&logo=sqlite&logoColor=white)](#fault-tolerance)
[![TUI](https://img.shields.io/badge/TUI-ratatui-2b2d33?style=flat-square)](https://ratatui.rs)
[![Status](https://img.shields.io/badge/status-in%20production-8cff2e?style=flat-square)](#status)

<img src="assets/demo.gif" alt="The xdis live view: a run's progress, and a btop-like panel for each machine with per-core load, clocks, temperatures, memory, network and disk" width="100%">

</div>

---

xdis spreads a large batch job over every machine you own. One machine runs the **coordinator**: it
holds the files and the run's state. Every machine, the coordinator's own included, runs **workers**
that do the work. A run can be stopped at any moment and continued later, and no input is ever left
half-replaced. Remote workers need only ssh access: no daemon, no open port, no shared filesystem.

Its first job converts comic archives (CBZ/ZIP) from JPEG and PNG pages to AVIF. It also runs any
per-file command, such as ffmpeg, through a job file. And `xd` is a distributed work-alike of
`fd -x`.

## Why

A 28,858-archive manga library needed converting to AVIF in place. The first tool,
[`czbtoavif`](czbtoavif.rs), ran on one 16-core machine, and it worked. But it had limits:

- **A second machine sat idle.** A 12-core box one switch away did nothing for days.
- **The archive was the unit of work.** One 1,200-page book occupied a single job while the other
  cores finished their small books and waited.
- **An interruption cost work.** A reboot, a dropped ssh session or a Ctrl-C threw away pages that
  had already been encoded.
- **Nothing to look at.** There was no clear view of what each machine was doing, how hot it ran or
  how much was left.

The output also had to stay byte-identical to czbtoavif's, whichever machine encoded a page. Two
hosts with slightly different encoder builds would otherwise produce a library that differs from
book to book, with no record of which is which.

xdis was built to fix all four limits and keep that guarantee.

## How work is distributed

```text
                     coordinator (holds the library)                                 other machines
┌──────────────────────────────────────────────────────────────────────┐        ┌───────────────────────┐
│ xdis run …                                                            │  ssh   │ xdis worker --stdio   │
│                                                                       │◄──────►│   slots × N           │
│   scan ─► ledger (SQLite) ◄─► scheduler ─► live view                  │ NDJSON │   avifenc / ffmpeg …  │
│              ▲                  │                                     │        │   private scratch     │
│              │        plan: archive → page chunks (tasks)             │ xs-rs  │                       │
│              │                  │                                     ├───────►│   in/  (pushed tasks) │
│      finalize: pack, verify,    ▼                                     │◄───────┤   out/ (results)      │
│      atomic commit ◄── pull ◄── leases to workers                     │        └───────────────────────┘
│                                 │                                     │        ┌───────────────────────┐
│                                 └─► local worker (child process) ─────┼───────►│ … as many as you list │
└──────────────────────────────────────────────────────────────────────┘        └───────────────────────┘
```

### Units, tasks and slots

- A **unit** is what gets published: one archive, or one media file.
- A **task** is what a worker runs. A comic archive is split into chunks of pages (12 by default,
  `--chunk-pages`), so the pages of a single large book spread over every machine at once. A per-file
  job is one task per file.
- A **slot** is one task running on a worker. Each encoder runs single-threaded, so a worker with 24
  slots runs 24 encoders side by side. By default a remote worker has one slot per CPU thread, and
  the coordinator's own worker has two fewer, to leave room for packing and verification.

### The scheduler

The coordinator is the only process that reads or writes the library. Workers only ever touch their
own scratch directory. Between them:

1. **Opening units.** Archives are opened (planned, and their pages extracted into task
   directories) ahead of the encoders: until there is enough work to fill every worker's queue plus
   two more tasks per slot, and never more than `--open-units` archives at once. Planning reads whole
   archives from the library's disks, so it runs well ahead. Staging stays bounded however large the
   library is.
2. **Handing out tasks.** Tasks go out earliest unit first, so the oldest open archive finishes, and
   is published, first. Work is pulled by free slots, not pushed by a fixed split. A fast machine
   simply takes more tasks, and a machine that joins late or comes back from a reboot starts taking
   work at once. When tasks are scarce, remote workers are filled to their slots first, since a push
   takes seconds and the local worker can start a task at once.
3. **Prefetching.** Each remote worker keeps a queue on its own disk: 3 × its slots of tasks pushed
   or queued (24 running and 48 waiting on a 24-slot machine), so its encoders never wait for the
   network or for the next archive to be planned. A task's deadline starts when it starts running. Ready tasks are batched, up to 32 per transfer, with at most
   two pushes and two pulls in flight per worker.
4. **Leases.** Every task a worker holds is a lease: task, session and epoch. Workers heartbeat
   every 5 s. A worker that misses three heartbeats, or whose channel closes, loses its leases, and
   those tasks go straight back to the queue for the others. A late reply carrying an old epoch is
   ignored, so no task is ever counted twice.
5. **Retries.**
   - A *transient* failure, such as a full disk or a deadline, is retried up to 5 times with
     backoff.
   - A *deterministic* failure, such as a bad page, is retried once, on a different worker if there is
     one.
   - A *capability* failure, such as a missing tool, routes the task only to workers that have that
     tool.
   - A lost session never counts as an attempt.
6. **Reconnecting.** A dead ssh worker is restarted with backoff, from 5 s up to 60 s. Its fingerprint
   is checked again before it gets new work.

The machines are listed in one config file. Two machines or ten, it works the same way: add a
`[[worker]]` block.

```toml
# ~/.config/xdis/xdis.toml
[coordinator]
xs_rs_path = "~/.local/bin/xs-rs"
cores = 8                 # keep xdis to 8 physical cores here; the rest stays free for you

[[worker]]
name = "local"
kind = "local"            # slots: automatic (CPU threads − 2)

[[worker]]
name = "apollo"
kind = "ssh"
host = "apollo"           # an address or an ~/.ssh/config alias; slots: automatic

[[worker]]
name = "mac"
kind = "ssh"
host = "192.168.2.1"
scratch = "~/.cache/xdis"
```

`cores` pins the coordinator, its local encoders, packing and transfers to whole physical cores, one
L3 cache group (CCD) at a time. A desktop can convert a library and stay responsive.

### How bytes move

- **Control** runs over `ssh <host> xdis worker --stdio`: newline-delimited JSON on the ssh
  channel. The coordinator's own worker is the same binary, started as a child process with pipes.
- **Data** moves with [xs-rs](https://github.com/s4njee/xsyncv4), an rsync work-alike, one process per batch
  of files. Every transfer starts on the coordinator, which pushes task inputs and pulls results. The
  local worker reads and writes staging directly, with no copy.
- Each ssh worker gets a private ssh config with its own control master, `BatchMode` and strict
  host keys. Connections are reused, and nothing ever prompts.
- Every pulled file is checked against the worker's manifest (size and xxh3-128) before it is
  trusted. A mismatch is retried and never published.

### Identical output on every machine

Each worker reports a **fingerprint** when it connects: the xdis build, the path, version and build
of every tool, and the hash of a calibration encode. If a worker differs from the run's baseline, the
coordinator stops and asks before giving it work. Other workers keep running while it waits. Answer
in the live view, or pass `--accept-mismatch <ID>` or `--exclude-worker <NAME>`. A library converted
by three machines is as consistent as one converted by one.

## Fault tolerance

| Event | What happens |
|---|---|
| **Ctrl-C** once | Drain: no new work starts, tasks in flight finish, and finished archives are published. |
| **Ctrl-C** twice | Abort within 5 s: transfers and encoders stop on every machine. |
| **Ctrl-C** three times | Exit at once with code 130. The ledger is consistent at every instant. |
| Coordinator crash or reboot | Rerun the same command. Every finished chunk was kept on disk, so nothing is encoded twice. |
| A worker vanishes | Its leases expire after 15 s and its tasks go to the other machines. |
| Crash mid-publish | Every replacement goes through a commit intent: fsync the new file, record it, recheck the source, rename, fsync the directory. On restart, each intent is either completed or rolled back. |
| Source changes mid-run | The source is rechecked before the rename. A changed source is never overwritten. |
| A file that cannot convert | Its archive fails as a whole, and is recorded by xxh3 in `xdis failures`. Later runs skip it unless you pass `--retry-failures`. |

The run's identity is its job, input, output and options. Run the same command again, and it
resumes.

## The live view

Run in a terminal, xdis draws a full-screen view with [ratatui](https://ratatui.rs): shades
of grey on black, crimson pip-style bars for progress and activity, and temperatures on a green
to red scale. It shows:

- **The run.** Elapsed time, ETA, a progress bar, archives settled and failed, pages encoded, and
  bytes before and after.
- **A btop-like panel per machine:**
  - CPU history, green when light to red when full, with package power (where RAPL is
    readable), load averages and pressure stall for CPU, memory and I/O;
  - a meter and clock for every core, with the cores xdis may use in green;
  - temperatures for the CPU and its dies, GPU, NVMe drives, memory and NIC;
  - memory, page cache, ZFS ARC and swap;
  - network and disk rates, with the busiest interface and disk;
  - xdis's own load: busy slots, the cores it may use of the machine's, pages per minute, push
    and pull rates.
- **The open archives**, each with its encoding progress, a green packing bar, how much smaller
  its pages have come out so far, and its phase; and a scrolling log, where each converted archive
  says how much it saved.

**Keys.** ← and → (or Tab, or 1 to 9) choose a machine; ↑ and ↓ (or + and −) give it a physical
core more or fewer. The worker moves itself and its running encoders to the cores chosen, and its
slots follow (its threads, less what it kept free at the start). On this machine the coordinator,
packing and transfers move too. Running encodes are not stopped when slots shrink; the change
lasts for this invocation, and is given again to a worker that reconnects. Ctrl-C still drains.

On a pipe or under systemd, it prints one summary line every 10 s instead. Every run also writes a
timestamped log to `~/.local/state/xdis/logs/`.

## Quick start

```sh
# Build
cargo build --release
install -m755 target/release/xdis target/release/xd ~/.local/bin/

# Check every worker: reachability, tools, fingerprints, a push and pull over ssh
xdis doctor

# Convert a library in place, on every machine in the config
xdis run comics-avif --in-place ~/comics

# …or write the converted archives somewhere else
xdis run comics-avif --output /srv/comics-avif ~/comics

# Any per-file command, from a job file (see docs/job.example.toml)
xdis run command --job av1.toml --output /srv/av1 ~/videos

# A distributed fd -x: fd finds the files here, and the commands run everywhere
xd -e mkv -x ffmpeg -i {} -c:v libsvtav1 -crf 30 {.}.av1.mkv
```

| Command | Purpose |
|---|---|
| `xdis run comics-avif` | Convert the JPEG and PNG pages of CBZ/ZIP archives to AVIF, byte-identical to czbtoavif. |
| `xdis run command` | Run a command from a job file on every matching file, one task per file. |
| `xdis runs` / `xdis status` | List runs, or show a run's progress from the ledger, also while it runs. |
| `xdis failures` | List files that failed, with their xxh3, kept for processing later. |
| `xdis doctor` | Reach every worker: fingerprints, differences, and a test transfer. |
| `xdis clean` | Remove a finished or abandoned run's staging, and its scratch on remote workers. |
| `xd` | `fd -x`, with the commands spread across every machine. |

## Requirements

- **Coordinator:** Linux. The library can sit on any local filesystem; the original deployment uses
  ZFS.
- **Workers:** Linux or macOS, reachable with passwordless ssh, with the job's tools installed. For
  `comics-avif`, that means `avifenc`, `avifdec` and ImageMagick.
- **xs-rs** on every machine, for transfers.
- Rust stable to build.

## Workspace

| Crate | Purpose |
|---|---|
| `xdis` | The CLI: coordinator, scheduler, worker, signals, live view, and `xd` |
| `xdis-proto` | Control-plane message types and the protocol version |
| `xdis-ledger` | The SQLite ledger: runs, units, tasks, attempts, sessions, commit intents |
| `xdis-jobs` | The job trait, `comics-avif` and per-file commands, and cancellable process groups |
| `xdis-zip` | ZIP planning, extraction, packing and verification for comics |
| `xdis-transport` | The transport trait, local staging, and xs-rs |

`scripts/check.sh` runs `cargo fmt --check`, `cargo clippy -D warnings` and the tests. The tests
include randomized Ctrl-C trials and fault injection at every step of a commit.

## Status

xdis is converting the 28,858-archive library across two Zen 4 machines (16 + 12 cores) as this is
written. Planned next:

- chunked, scene-split ffmpeg encoding, so that one long video also spreads across machines;
- queuing several jobs per run.

## License

[MIT](LICENSE)
